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

/// A value typed by hand can name its lab (#416): the trend shows it as it shows an imported value's,
/// a correction that names none keeps it, and one that names another changes it. A lab longer than
/// 120 characters is refused.
#[tokio::test]
async fn a_hand_entered_value_shows_the_lab_it_names() -> R {
    let a = app().await?;
    let uri = "/profiles/alex/manual-observations";
    let body = json!({"name": "Ácido úrico", "value": "5.0", "unit": "mg/dL", "date": "2021-03-01", "lab": "  Synthetic Lab North  "});
    let (s, first) = post(&a, "alex", uri, body).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let group = first["alias_group"].as_str().unwrap_or_default().to_string();
    let trend_labs = async || -> anyhow::Result<Vec<Value>> {
        let (s, trend) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}&window=all")).await?;
        anyhow::ensure!(s == StatusCode::OK, "{trend}");
        Ok(trend["points"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|p| p["lab"].clone())
            .collect())
    };
    assert_eq!(trend_labs().await?, [json!("Synthetic Lab North")]);

    let fix = |extra: Value, id: &Value| {
        let mut b = json!({"name": "Ácido úrico", "value": "5.1", "unit": "mg/dL", "date": "2021-03-01", "corrects": id, "reason": "typo"});
        b.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        b
    };
    let (s, kept) = post(&a, "alex", uri, fix(json!({}), &first["id"])).await?;
    assert_eq!(s, StatusCode::CREATED, "{kept}");
    assert_eq!(trend_labs().await?, [json!("Synthetic Lab North")]);
    let (s, moved) = post(
        &a,
        "alex",
        uri,
        fix(json!({"value": "5.2", "lab": "Synthetic Lab South"}), &kept["id"]),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{moved}");
    assert_eq!(trend_labs().await?, [json!("Synthetic Lab South")]);

    // no lab: none shown
    let (s, plain) = post(
        &a,
        "alex",
        uri,
        json!({"name": "Ácido úrico", "value": "4.8", "unit": "mg/dL", "date": "2021-04-01"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{plain}");
    assert_eq!(trend_labs().await?, [json!("Synthetic Lab South"), Value::Null]);

    let long = "L".repeat(121);
    let (s, refused) = post(
        &a,
        "alex",
        uri,
        json!({"name": "Ácido úrico", "value": "4.9", "date": "2021-05-01", "lab": long}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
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
    // with its range, so the rules judge the one value (a lone value with no range or flag is unassessed)
    let body = json!({"name": "Glucose", "loinc": "2345-7", "value": "141.7", "unit": "mg/dL",
                      "ref_low": "70", "ref_high": "99", "effective_at": "2026-11-06T08:00:00+01:00"});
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

/// Issue 397: a code a person types is the row's own. A later correction that only changes the unit
/// keeps it and the method it names, where a method the unit note gave would be read again.
#[tokio::test]
async fn a_typed_code_survives_a_unit_only_correction() -> R {
    let a = app().await?;
    let (s, first) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "LDL", "value": "100", "unit": "mg/dL (calc)", "loinc": "13457-7", "date": "2026-03-02"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let entry = get_observation(
        &mut *a.rt.pool.acquire().await?,
        Uuid::parse_str(first["id"].as_str().unwrap_or_default())?,
    )
    .await?
    .expect("the entry");
    assert_eq!(
        (entry.loinc.as_deref(), entry.method.as_deref()),
        (Some("13457-7"), Some("calculated"))
    );
    assert!(
        entry.ref_basis.as_ref().is_some_and(|b| b.keep_identity),
        "{:?}",
        entry.ref_basis
    );
    let (s, fixed) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "LDL", "value": "100", "unit": "mg/dL", "date": "2026-03-02",
               "corrects": first["id"], "reason": "unit"}),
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
        (row.loinc.as_deref(), row.method.as_deref()),
        (Some("13457-7"), Some("calculated"))
    );
    Ok(())
}

/// Issue 397: the correction form sends the row's code back with every correction. That echo is not a
/// code the person typed: a code an alias gave stays unpinned, so a later alias change still reaches
/// the row on rederive, and a code the person typed stays pinned.
#[tokio::test]
async fn an_echoed_code_pins_only_a_row_that_was_pinned() -> R {
    let a = app().await?;
    let row_of = |v: &Value| Uuid::parse_str(v["id"].as_str().unwrap_or_default());
    for (typed, day) in [(false, "2026-03-02"), (true, "2026-03-03")] {
        let mut body = json!({"name": "Glucosa", "value": "92", "unit": "mg/dL", "date": day});
        if typed {
            body["loinc"] = json!("2345-7");
        }
        let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
        assert_eq!(s, StatusCode::CREATED, "{first}");
        let entry = get_observation(&mut *a.rt.pool.acquire().await?, row_of(&first)?)
            .await?
            .expect("the entry");
        let pinned =
            |o: &ownhealth_core::observations::Observation| o.ref_basis.as_ref().is_some_and(|b| b.keep_identity);
        assert!(entry.loinc.is_some(), "the name gives a code: {:?}", entry.loinc);
        assert_eq!(pinned(&entry), typed, "{:?}", entry.ref_basis);
        let (s, fixed) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({"name": "Glucosa", "value": "93", "unit": "mg/dL", "date": day, "loinc": entry.loinc,
                   "corrects": first["id"], "reason": "typo"}),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{fixed}");
        let row = get_observation(&mut *a.rt.pool.acquire().await?, row_of(&fixed)?)
            .await?
            .expect("the correction");
        assert_eq!(row.loinc, entry.loinc);
        assert_eq!(
            pinned(&row),
            typed,
            "an echoed code changes no pin: {:?}",
            row.ref_basis
        );
    }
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
            timing: ownhealth_core::observations::EffectiveTiming::exact(effective_at),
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
                timing: ownhealth_core::observations::EffectiveTiming::exact(effective_at),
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
                timing: ownhealth_core::observations::EffectiveTiming::exact(effective_at),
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
            timing: ownhealth_core::observations::EffectiveTiming::exact(effective_at),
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
    // the bound is received, and FHIR bounds are inclusive whatever the text says: 1234 is normal,
    // as rederive and MCP corrections read it (CodeRabbit round 4)
    assert_eq!(corrected.interpretation.as_deref(), Some("N"));
    let mut tx = a.rt.pool.begin().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(profile_id), None).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_hand_correction_that_clears_the_unit_is_unassessed_like_rederive() -> R {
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
    // no unit in the correction: the received `/uL` bound stays stored but judges no value without
    // a unit, as rederive reads it; restoring `/uL` judges it again, as an inclusive received bound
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
    assert_eq!(corrected.ref_high, Some(rust_decimal::Decimal::from(1234)));
    assert_eq!(corrected.interpretation, None);
    let mut tx = a.rt.pool.begin().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(profile_id), None).await?, 0);
    tx.commit().await?;
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic count", "value": "1234", "unit": "/uL", "date": "2026-03-01",
            "corrects": corrected.id, "reason": "Synthetic correction"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_value(body["id"].clone())?;
    let restored = get_observation(&mut conn, id).await?.expect("HTTP correction");
    // received bounds are inclusive (FHIR), so 1234 is normal
    assert_eq!(restored.interpretation.as_deref(), Some("N"));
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

/// A correction can say a value has no reference range (#421): a wrong range (a printed interval
/// taken for a normal range) and the flag it gave go, and a later correction that names no range
/// keeps none. Only a correction can clear, and never together with a new range.
#[tokio::test]
async fn a_correction_can_clear_a_wrong_reference_range_and_its_flag() -> R {
    let a = app().await?;
    let uri = "/profiles/alex/manual-observations";
    let (s, orig) = post(
        &a,
        "alex",
        uri,
        json!({"name": "Synthetic interval", "value": "45", "unit": "U/L", "ref_text": "0 - 40", "date": "2026-03-05"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{orig}");
    let mut conn = a.rt.pool.acquire().await?;
    let row = async |conn: &mut sqlx::PgConnection,
                     body: &Value|
           -> anyhow::Result<ownhealth_core::observations::Observation> {
        let id: uuid::Uuid = serde_json::from_value(body["id"].clone())?;
        ownhealth_core::observations::get_observation(conn, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("observation {id}"))
    };
    let first = row(&mut *conn, &orig).await?;
    assert_eq!(first.interpretation.as_deref(), Some("H"));

    let fix = |extra: Value, corrects: &Value| {
        let mut body = json!({"name": "Synthetic interval", "value": "45", "unit": "U/L", "date": "2026-03-05",
                              "corrects": corrects, "reason": "not a normal range"});
        body.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        body
    };
    // only a correction clears, and never beside a new range
    for bad in [
        json!({"name": "Synthetic interval", "value": "45", "date": "2026-03-05", "clear_range": true}),
        fix(json!({"clear_range": true, "ref_text": "0 - 50"}), &orig["id"]),
        fix(json!({"clear_range": true, "ref_high": "50"}), &orig["id"]),
        fix(json!({"clear_range": "yes"}), &orig["id"]),
    ] {
        let (s, out) = post(&a, "alex", uri, bad.clone()).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "expected 422 for {bad}: {out}");
    }

    let (s, cleared) = post(&a, "alex", uri, fix(json!({"clear_range": true}), &orig["id"])).await?;
    assert_eq!(s, StatusCode::CREATED, "{cleared}");
    let cleared_row = row(&mut *conn, &cleared).await?;
    assert_eq!(cleared_row.printed_ref_range, None);
    assert_eq!((cleared_row.ref_low, cleared_row.ref_high), (None, None));
    assert_eq!(cleared_row.interpretation, None);

    // a later correction with no range keeps none
    let (s, again) = post(&a, "alex", uri, fix(json!({"value": "46"}), &cleared["id"])).await?;
    assert_eq!(s, StatusCode::CREATED, "{again}");
    let again_row = row(&mut *conn, &again).await?;
    assert_eq!(again_row.printed_ref_range, None);
    assert_eq!(again_row.interpretation, None);
    Ok(())
}

/// Clearing the range of a FHIR reading keeps the unit code it was sent with (#421): the cleared
/// correction keeps the printed unit, so its basis still carries `[IU]/L` and the export still
/// sends that code, as a correction that keeps the range does. The answer confirms the clear.
#[tokio::test]
async fn clearing_the_range_of_a_fhir_reading_keeps_its_carried_unit_code() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    import_and_accept_fhir(
        &a,
        pid,
        "clear-range-carried",
        vec![json!({
            "resource": {
                "resourceType": "Observation",
                "id": "fhir-alt-clear-range",
                "status": "final",
                "category": [{"coding": [{"code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "1742-6"}], "text": "ALT Cleared"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": AT18,
                "valueQuantity": {"value": 65, "unit": "U/L", "system": "http://unitsofmeasure.org", "code": "[IU]/L"},
                "referenceRange": [{
                    "low": {"value": 0, "unit": "U/L", "system": "http://unitsofmeasure.org", "code": "[IU]/L"},
                    "high": {"value": 41, "unit": "U/L", "system": "http://unitsofmeasure.org", "code": "[IU]/L"}
                }]
            }
        })],
    )
    .await?;
    let orig = fixpoint_row(&a, pid, "ALT Cleared").await?;
    assert_eq!(orig.basis().and_then(|b| b.carried_ucum.as_deref()), Some("[IU]/L"));
    assert_eq!(orig.interpretation.as_deref(), Some("H"));

    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "ALT Cleared",
            "value": "65",
            "unit": "U/L",
            "effective_at": AT18,
            "corrects": orig.id,
            "clear_range": true,
            "reason": "not a normal range"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{out}");
    assert_eq!(out["range_cleared"], json!(true), "{out}");
    let cleared = fixpoint_row(&a, pid, "ALT Cleared").await?;
    assert_ne!(cleared.id, orig.id);
    assert_eq!(
        (cleared.ref_low, cleared.ref_high, cleared.interpretation.as_deref()),
        (None, None, None)
    );
    assert_eq!(
        cleared.basis().and_then(|b| b.carried_ucum.as_deref()),
        Some("[IU]/L"),
        "a cleared range keeps the unit code the reading was sent with"
    );
    assert_eq!(
        cleared.fhir["valueQuantity"]["code"],
        json!("[IU]/L"),
        "{}",
        cleared.fhir
    );
    Ok(())
}

#[tokio::test]
async fn a_correction_on_the_biomarkers_page_keeps_the_values_notes() -> R {
    let a = app().await?;
    let (s, first) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic noted marker", "value": "4,2", "unit": "mg/dL",
            "effective_at": "2026-03-02T08:30:00+01:00", "note": "synthetic note kept through a correction"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let (s, fixed) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic noted marker", "value": "4,3", "unit": "mg/dL",
            "effective_at": "2026-03-02", "corrects": first["id"], "reason": "typo"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{fixed}");
    let attached: Vec<String> = sqlx::query_scalar(
        "select attach_to from note where body = 'synthetic note kept through a correction' \
         and status = 'current' and kind = 'journal'",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    let new_src = fixed["src"].as_str().unwrap_or_default().to_string();
    assert!(!new_src.is_empty(), "{fixed}");
    assert_eq!(attached, [new_src], "one current note, on the corrected value");

    // a second correction moves it again, and its history still reaches the note as first written
    let (s, again) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic noted marker", "value": "4,4", "unit": "mg/dL",
            "effective_at": "2026-03-02", "corrects": fixed["id"], "reason": "typo"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{again}");
    let history: Vec<(Option<String>, String)> = sqlx::query_as(
        "with recursive version as ( \
           select id, supersedes, attach_to, status, 0 as depth from note \
           where body = 'synthetic note kept through a correction' and status = 'current' \
           union all select n.id, n.supersedes, n.attach_to, n.status, v.depth + 1 \
           from note n join version v on n.id = v.supersedes) \
         select attach_to, status from version order by depth",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    let on = |value: &Value| value["src"].as_str().map(str::to_owned);
    assert_eq!(
        history,
        [
            (on(&again), "current".to_owned()),
            (on(&fixed), "superseded".to_owned()),
            (on(&first), "superseded".to_owned()),
        ]
    );
    Ok(())
}

/// The note a corrected value keeps is the whole note: its title, its links to a visit, an appointment and
/// relatives, what it cites and what it quotes.
#[tokio::test]
async fn a_correction_keeps_the_title_links_citations_and_quotes_of_a_note() -> R {
    let a = app().await?;
    let pid = a.family.profile("alex");
    let relative = a.family.profile("carmen");
    let (s, first) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic linked marker", "value": "4,2", "unit": "mg/dL",
            "effective_at": "2026-03-02T08:30:00+01:00", "note": "synthetic linked note"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let first_src = first["src"].as_str().unwrap_or_default().to_string();
    let pool = &a.rt.pool;
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, flags) \
         values ($1, $2, decode($3, 'hex'), 'informe.pdf', 'application/pdf', 3, '{}') returning id",
    )
    .bind(a.family.household_id)
    .bind(pid)
    .bind(ownhealth_core::ids::token_hex(32))
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, page_no, actor_kind) \
         values ('src_synthetic_page', $1, 'document_region', $2, 1, 'system')",
    )
    .bind(pid)
    .bind(doc)
    .execute(pool)
    .await?;
    let visit: Uuid = sqlx::query_scalar(
        "insert into encounter (profile_id, src_id, fhir) values ($1, 'src_synthetic_page', '{}') returning id",
    )
    .bind(pid)
    .fetch_one(pool)
    .await?;
    let appointment: Uuid = sqlx::query_scalar(
        "insert into appointment (profile_id, title, starts_at, src_id) \
         values ($1, 'Synthetic check', '2026-04-01T09:00:00Z', 'src_synthetic_page') returning id",
    )
    .bind(pid)
    .fetch_one(pool)
    .await?;
    let note: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, title, author_kind, author_id, attach_to, body, visit_id, relative_ids, \
         appointment_id, src_id) \
         select profile_id, kind, 'Synthetic title', author_kind, author_id, attach_to, 'synthetic full note', $1, \
         array[$2], $3, src_id from note where body = 'synthetic linked note' returning id",
    )
    .bind(visit)
    .bind(relative)
    .bind(appointment)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "insert into note_source (note_id, position, src_id) values ($1, 0, 'src_synthetic_page'), ($1, 1, $2)",
    )
    .bind(note)
    .bind(&first_src)
    .execute(pool)
    .await?;
    sqlx::query(
        "insert into note_quote (note_id, position, src_id, document_id, page_no, bbox, quoted_text, clipped) \
         values ($1, 0, 'src_synthetic_page', $2, 1, array[1, 2, 3, 4]::real[], 'synthetic excerpt', true)",
    )
    .bind(note)
    .bind(doc)
    .execute(pool)
    .await?;

    let (s, fixed) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic linked marker", "value": "4,3", "unit": "mg/dL",
            "effective_at": "2026-03-02", "corrects": first["id"], "reason": "typo"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{fixed}");
    let whole = "select jsonb_build_object('title', n.title, 'visit', n.visit_id, 'appointment', n.appointment_id, \
         'relatives', n.relative_ids, \
         'cites', (select jsonb_agg(jsonb_build_array(c.position, c.src_id) order by c.position) \
                   from note_source c where c.note_id = n.id), \
         'quotes', (select jsonb_agg(to_jsonb(q) - 'id' - 'note_id' - 'created_at' order by q.position) \
                    from note_quote q where q.note_id = n.id)) \
         from note n where n.body = 'synthetic full note' and n.attach_to = $1";
    let original: Value = sqlx::query_scalar(whole).bind(&first_src).fetch_one(pool).await?;
    let kept: Value = sqlx::query_scalar(whole)
        .bind(fixed["src"].as_str())
        .fetch_one(pool)
        .await?;
    assert_eq!(original["title"], "Synthetic title");
    assert_eq!(original["cites"].as_array().map(Vec::len), Some(2), "{original}");
    assert_eq!(original["quotes"][0]["quoted_text"], "synthetic excerpt", "{original}");
    assert_eq!(kept, original, "the corrected value keeps the whole note");
    let current: Vec<Option<String>> =
        sqlx::query_scalar("select attach_to from note where body = 'synthetic full note' and status = 'current'")
            .fetch_all(pool)
            .await?;
    assert_eq!(current, [fixed["src"].as_str().map(str::to_owned)]);
    Ok(())
}

#[tokio::test]
async fn a_same_day_correction_leaves_a_value_with_no_stated_time_undated() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let mut conn = a.rt.pool.acquire().await?;
    // a value whose source gave no time (a FHIR month, a report with no collection date)
    let old = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": pid, "category": "laboratory", "source_kind": "clinical",
            "printed_name": "Synthetic undated marker", "printed_value": "60", "value_num": "60",
            "alias_group": "synthetic_undated_marker", "derivation_version": "test",
            "effective_at": "2026-03-01T00:00:00Z",
        }))?,
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;
    drop(conn);
    let before = fixpoint_row(&a, pid, "Synthetic undated marker").await?;
    assert_eq!(before.id, old.id);
    assert_eq!(before.effective_precision, "unspecified");

    // the biomarkers page sends the day it shows with the corrected value
    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic undated marker", "value": "61",
            "effective_at": "2026-03-01", "corrects": old.id, "reason": "typo"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{out}");
    let after = fixpoint_row(&a, pid, "Synthetic undated marker").await?;
    assert_ne!(after.id, old.id);
    assert_eq!(
        (after.effective_precision.as_str(), after.effective_at),
        ("unspecified", before.effective_at),
        "a value with no stated time is not given one"
    );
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
            timing: ownhealth_core::observations::EffectiveTiming::exact(eff),
            category: None,
            loinc: None,
            value_code: None,
            previous: None,
            reproductive_facts: true,
            clear_range: false,
        },
    )
    .await?
    .observation;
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

/// The same value typed for two labs is two readings, each shown with its lab; typed again for the
/// same lab (in other case and spacing) it is linked to that lab's row.
#[tokio::test]
async fn the_same_result_typed_for_another_lab_is_stored_as_its_own_reading() -> R {
    let a = app().await?;
    let uri = "/profiles/alex/manual-observations";
    let body = |lab: &str| {
        json!({
            "name": "Synthetic marker", "value": "4,2", "unit": "mg/dL",
            "effective_at": "2026-03-02T08:30:00+01:00", "lab": lab
        })
    };
    let (s, north) = post(&a, "alex", uri, body("Synthetic Lab North")).await?;
    assert_eq!(s, StatusCode::CREATED, "{north}");
    let (s, south) = post(&a, "alex", uri, body("Synthetic Lab South")).await?;
    assert_eq!(s, StatusCode::CREATED, "another lab is another reading: {south}");
    assert!(south.get("linked").is_none(), "{south}");
    assert_ne!(south["id"], north["id"]);
    let (s, again) = post(&a, "alex", uri, body("  synthetic lab north ")).await?;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_eq!(again["linked"], true, "{again}");
    assert_eq!(again["id"], north["id"]);
    let group = north["alias_group"].as_str().unwrap_or_default().to_string();
    let (s, trend) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}&window=all")).await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    let mut labs: Vec<String> = trend["points"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|p| p["lab"].as_str().map(str::to_string))
        .collect();
    labs.sort();
    assert_eq!(labs, ["Synthetic Lab North", "Synthetic Lab South"], "{trend}");
    Ok(())
}

/// A value read from a report shows the report's issuer as its lab, so a lab typed on its correction
/// would be stored and never shown: it is refused, and the same correction without a lab is saved.
#[tokio::test]
async fn a_correction_of_a_report_value_cannot_name_a_lab() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let document: uuid::Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, language) \
         values ($1, $2, $3, 'informe.pdf', 'application/pdf', 10, 'lab_report', 'es') returning id",
    )
    .bind(a.family.household_id)
    .bind(profile_id)
    .bind(vec![9u8; 32])
    .fetch_one(&mut *conn)
    .await?;
    let original = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": profile_id, "category": "laboratory", "source_kind": "clinical",
            "document_id": document, "printed_name": "Synthetic marker", "printed_value": "4.2",
            "value_num": "4.2", "printed_unit": "mg/dL", "alias_group": "synthetic",
            "derivation_version": "test", "effective_at": "2026-03-01T00:00:00Z"
        }))?,
        &SrcRef::New(SrcIn {
            import_ref: Some("synthetic-import:report-lab".into()),
            ..SrcIn::new("fhir_import")
        }),
        CommitOptions::new("import"),
    )
    .await?;
    let fix = |extra: Value| {
        let mut b = json!({
            "name": "Synthetic marker", "value": "4.3", "unit": "mg/dL", "date": "2026-03-01",
            "corrects": original.id, "reason": "Synthetic correction"
        });
        b.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        b
    };
    let uri = "/profiles/alex/manual-observations";
    let (s, refused) = post(&a, "alex", uri, fix(json!({"lab": "Synthetic Lab South"}))).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let current: i64 = sqlx::query_scalar("select count(*) from observation where id = $1 and status = 'current'")
        .bind(original.id)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(current, 1, "the refused correction left the value as it was");
    let (s, saved) = post(&a, "alex", uri, fix(json!({}))).await?;
    assert_eq!(s, StatusCode::CREATED, "{saved}");
    Ok(())
}

/// Values typed by hand are compared by the lab they name, as imported ones are by their report's
/// issuer: inside one lab the last change is judged against the RCV; a switch to another lab is marked
/// and not judged, on the chart and in the rules engine alike.
#[tokio::test]
async fn a_lab_switch_between_hand_typed_values_is_not_judged_as_a_change() -> R {
    let a = app().await?;
    let uri = "/profiles/alex/manual-observations";
    let ldl = |value: &str, date: &str, lab: &str| {
        json!({"name": "LDL cholesterol", "loinc": "13457-7", "unit": "mg/dL", "value": value,
               "effective_at": format!("{date}T08:00:00+00:00"), "lab": lab})
    };
    for (date, v) in [
        ("2026-01-10", "100"),
        ("2026-03-10", "102"),
        ("2026-05-10", "101"),
        ("2026-07-10", "140"),
    ] {
        let (s, out) = post(&a, "alex", uri, ldl(v, date, "Synthetic Lab North")).await?;
        assert_eq!(s, StatusCode::CREATED, "{out}");
        assert_eq!(out["alias_group"], "ldl_c", "{out}");
    }
    let (s, t) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&window=all&lang=en").await?;
    assert_eq!(s, StatusCode::OK, "{t}");
    // the positive control: one lab, so the last change is judged
    assert_eq!(
        (&t["stats"]["exceeds_rcv"], &t["stats"]["method_change"]),
        (&json!(true), &json!(false)),
        "{t}"
    );
    let (s, out) = post(&a, "alex", uri, ldl("104", "2026-09-10", "Synthetic Lab South")).await?;
    assert_eq!(s, StatusCode::CREATED, "{out}");
    let (s, t) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c&window=all&lang=en").await?;
    assert_eq!(s, StatusCode::OK, "{t}");
    assert_eq!(
        (&t["stats"]["exceeds_rcv"], &t["stats"]["method_change"]),
        (&Value::Null, &json!(true)),
        "{t}"
    );
    assert!(t["stats"]["baseline"].is_null(), "{t}");
    let last = t["points"]
        .as_array()
        .and_then(|p| p.last())
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        (&last["lab"], &last["method_change"]),
        (&json!("Synthetic Lab South"), &json!(true)),
        "{t}"
    );
    // the rules engine reads the same labs
    let mut conn = a.rt.pool.acquire().await?;
    let pack = ownhealth_rules::load_pack()?;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 9, 30).expect("date");
    let ev =
        ownhealth_rules::engine::evaluate(&mut conn, a.family.profile("alex"), day, &pack, None, Some("ldl_c")).await?;
    let labs: Vec<Option<String>> = ev
        .marker("ldl_c")
        .map(|m| m.points.iter().map(|p| p.lab.clone()).collect())
        .unwrap_or_default();
    assert_eq!(labs.last(), Some(&Some("Synthetic Lab South".to_string())), "{labs:?}");
    assert_eq!(labs.first(), Some(&Some("Synthetic Lab North".to_string())), "{labs:?}");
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

/// Issue 432: a writer who may not read reproductive facts (Alex on Carmen: no read:sensitive) is
/// judged as if no pregnancy were recorded, so a correction dated inside a recorded pregnancy gets
/// the same warnings as one dated outside it, never "a recorded pregnancy covers this date". The
/// stored row says it assumed no pregnancy, as every stored row does (issue 517).
#[tokio::test]
async fn a_writer_without_reproductive_read_gets_no_warning_a_pregnancy_decides() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut conn = a.rt.pool.acquire().await?;
    let mut stored = Vec::new();
    for at in ["2025-06-15T12:00:00Z", "2025-06-16T12:00:00Z"] {
        let row = commit_observation(
            &mut conn,
            &ObservationIn::from_json(json!({
                "profile_id": carmen, "category": "laboratory", "source_kind": "clinical",
                "printed_name": "Synthetic banded marker", "printed_value": "18", "printed_unit": "mg/dL",
                "printed_ref_range": "Women: 15 - 25; Pregnancy: 12 - 20",
                "alias_group": "synthetic_banded_marker", "derivation_version": "test", "effective_at": at
            }))?,
            &SrcRef::New(SrcIn::manual(None)),
            CommitOptions::new("import"),
        )
        .await?;
        stored.push(row.id);
    }
    log::add(
        &mut conn,
        kinds::PREGNANCY_EPISODE,
        carmen,
        json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"})
            .as_object()
            .unwrap_or_else(|| panic!("object")),
        &[],
        &SrcRef::New(SrcIn::manual(None)),
        &WriteOptions::new("person", true),
    )
    .await?;
    drop(conn);
    let correct = async |id: Uuid, at: &str| -> anyhow::Result<Value> {
        let (s, out) = post(
            &a,
            "alex",
            "/profiles/carmen/manual-observations",
            json!({"name": "Synthetic banded marker", "value": "18", "unit": "mg/dL",
                   "effective_at": at, "corrects": id}),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{out}");
        Ok(out)
    };
    let reasons = |out: &Value| -> Vec<String> {
        out["warnings"]
            .as_array()
            .map(|w| {
                w.iter()
                    .map(|c| c["reason"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    // the control: a date no pregnancy covers is judged on the band for women, the assumption said
    let outside = correct(stored[0], "2025-06-20T12:00:00Z").await?;
    assert_eq!(reasons(&outside), ["assumed_not_pregnant"], "{outside}");
    let inside = correct(stored[1], "2026-04-10T12:00:00Z").await?;
    assert_eq!(
        reasons(&inside),
        reasons(&outside),
        "a warning tells the pregnancy apart: {inside}"
    );
    // what is stored never depends on the pregnancy
    let assumed: Option<bool> =
        sqlx::query_scalar("select (ref_basis->>'assumed_not_pregnant')::boolean from observation where id = $1")
            .bind(serde_json::from_value::<Uuid>(inside["id"].clone())?)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(assumed, Some(true));
    Ok(())
}

/// `text`, a JSON answer, with what must differ between two databases for the same data replaced,
/// and nothing else: each UUID (row ids) becomes `<uuid>`, and each value of a `src` field (the
/// source id, `src_` and 8 random characters) becomes `<src>` wherever it appears. Field names,
/// counts, order and every other value are compared as sent.
fn ids_normalized(text: &str) -> anyhow::Result<String> {
    let mut srcs = BTreeSet::new();
    field_values(&serde_json::from_str(text)?, "src", "src_", &mut srcs);
    let mut text = text.to_owned();
    for src in srcs {
        text = text.replace(&src, "<src>");
    }
    let uuid = regex::Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")?;
    Ok(uuid.replace_all(&text, "<uuid>").into_owned())
}

/// Every string value of a `key` field anywhere in `v` that starts with `prefix`.
fn field_values(v: &Value, key: &str, prefix: &str, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(m) => {
            for (k, child) in m {
                match child {
                    Value::String(s) if k == key && s.starts_with(prefix) => {
                        out.insert(s.clone());
                    }
                    _ => field_values(child, key, prefix, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|child| field_values(child, key, prefix, out)),
        _ => {}
    }
}

/// An answer's status and body exactly as sent.
async fn get_text(a: &App, who: &str, uri: &str) -> anyhow::Result<(StatusCode, String)> {
    let req = Request::get(uri)
        .header(header::COOKIE, cookie(a, who).await?)
        .body(Body::empty())?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    Ok((status, String::from_utf8(bytes.to_vec())?))
}

/// What one pregnancy scenario of [`a_correction_stores_the_same_row_whatever_the_pregnancy`]
/// gave: the writer's answer, its reads of Carmen's results (the list and the trend, as sent, with
/// only ids normalized), the stored row, and the flag a reader with `read:sensitive` reads.
struct CorrectedInPregnancy {
    answer: Value,
    list: String,
    trend: String,
    row: (Option<String>, Option<bool>, Vec<String>),
    sensitive_flag: Value,
}

/// The same data for Carmen in both scenarios, inserted in the same order; `pregnant` adds only a
/// pregnancy covering the result's date.
async fn correct_in_pregnancy(pregnant: bool) -> anyhow::Result<CorrectedInPregnancy> {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut conn = a.rt.pool.acquire().await?;
    let stored = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": carmen, "category": "laboratory", "source_kind": "clinical",
            "printed_name": "Synthetic banded marker", "printed_value": "18", "printed_unit": "mg/dL",
            "printed_ref_range": "Women: 15 - 25; Pregnancy: 12 - 20",
            "alias_group": "synthetic_banded_marker", "derivation_version": "test",
            "effective_at": "2026-04-10T12:00:00Z"
        }))?,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("import"),
    )
    .await?;
    if pregnant {
        log::add(
            &mut conn,
            kinds::PREGNANCY_EPISODE,
            carmen,
            json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"})
                .as_object()
                .unwrap_or_else(|| panic!("object")),
            &[],
            &SrcRef::New(SrcIn::manual(None)),
            &WriteOptions::new("person", true),
        )
        .await?;
    }
    drop(conn);
    // Alex, a caregiver without read:sensitive, corrects it to 22: inside the band for women and
    // outside the band for pregnancy; the report's range is kept
    let (s, mut answer) = post(
        &a,
        "alex",
        "/profiles/carmen/manual-observations",
        json!({"name": "Synthetic banded marker", "value": "22", "unit": "mg/dL",
               "effective_at": "2026-04-10T12:00:00Z", "corrects": stored.id}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{answer}");
    let id: Uuid = serde_json::from_value(answer["id"].clone())?;
    if let Some(answer) = answer.as_object_mut() {
        for key in ["id", "src", "supersedes"] {
            answer.shift_remove(key);
        }
    }
    // read straight after the save: no re-derivation job has run
    let row: (Option<String>, Option<bool>, Vec<String>) = sqlx::query_as(
        "select interpretation, (ref_basis->>'assumed_not_pregnant')::boolean, sensitivity \
         from observation where id = $1",
    )
    .bind(id)
    .fetch_one(&a.rt.pool)
    .await?;
    let group: String = sqlx::query_scalar("select alias_group from observation where id = $1")
        .bind(id)
        .fetch_one(&a.rt.pool)
        .await?;
    // Alex reads Carmen's results, and the result's trend
    let (s, list) = get_text(&a, "alex", "/profiles/carmen/observations").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let (s, trend) = get_text(&a, "alex", &format!("/profiles/carmen/trend?code={group}&window=all")).await?;
    assert_eq!(s, StatusCode::OK, "{trend}");
    // the same caregiver once granted read:sensitive reads the rows with the pregnancy applied
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(carmen)
        .bind(&["read:summary", "read:labs", "read:sensitive"][..])
        .execute(&a.rt.pool)
        .await?;
    let (s, full) = get(&a, "alex", "/profiles/carmen/observations").await?;
    assert_eq!(s, StatusCode::OK, "{full}");
    let sensitive_flag = full["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["id"] == json!(id))
        .map(|item| item["interpretation"].clone())
        .unwrap_or_else(|| panic!("the row is listed: {full}"));
    Ok(CorrectedInPregnancy {
        answer,
        list: ids_normalized(&list)?,
        trend: ids_normalized(&trend)?,
        row,
        sensitive_flag,
    })
}

/// Issues 432 and 517: a writer without `read:sensitive` is answered as if no pregnancy were recorded,
/// and the row it saves is judged that way too. The two scenarios differ only by that pregnancy. The
/// writer's answer is the same, and so are its reads of the results list and the trend, byte for byte
/// once ids are normalized: it reads the row unassessed in both. A reader with `read:sensitive` reads
/// the row unassessed where the pregnancy covers it.
#[tokio::test]
async fn a_correction_stores_the_same_row_whatever_the_pregnancy() -> R {
    let pregnant = correct_in_pregnancy(true).await?;
    let control = correct_in_pregnancy(false).await?;
    // what the writer is shown does not depend on the pregnancy
    assert_eq!(pregnant.answer, control.answer, "the answer tells the pregnancy apart");
    // the control is judged on the band for women and says what it assumed
    assert_eq!(control.row.0.as_deref(), Some("N"), "{:?}", control.row);
    assert_eq!(control.row.1, Some(true), "{:?}", control.row);
    // and the pregnancy changes nothing that is stored
    assert_eq!(pregnant.row, control.row, "the stored row depends on the pregnancy");
    // neither row gains a label: no row is hidden because a pregnancy judged it
    assert!(
        pregnant.row.2.is_empty() && control.row.2.is_empty(),
        "{:?} {:?}",
        pregnant.row,
        control.row
    );
    // the writer's reads are the same, byte for byte
    assert_eq!(
        pregnant.list, control.list,
        "the results list tells the pregnancy apart"
    );
    assert_eq!(pregnant.trend, control.trend, "the trend tells the pregnancy apart");
    // and they show the row unassessed: its value, no flag
    let listed: Value = serde_json::from_str(&control.list)?;
    let rows: Vec<&Value> = listed["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["printed"]["name"] == "Synthetic banded marker")
        .collect();
    assert_eq!(rows.len(), 1, "{listed}");
    assert_eq!(rows[0]["interpretation"], Value::Null, "{listed}");
    assert_eq!(rows[0]["printed"]["value"], "22", "{listed}");
    // a reader with read:sensitive reads the pregnancy's row unassessed, and the other as stored
    assert_eq!(control.sensitive_flag, json!("N"));
    assert_eq!(pregnant.sensitive_flag, Value::Null);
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
async fn single_exact_lab_result_is_unassessed_on_both_chart_and_rules() -> R {
    let a = app().await?;
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "LDL cholesterol", "loinc": "13457-7", "unit": "mg/dL", "value": "99", "date": "2026-03-02"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, trend) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c").await?;
    assert_eq!(status, StatusCode::OK, "{trend}");
    assert_eq!(trend["points"][0].get("status"), Some(&Value::Null), "{trend}");

    let mut conn = a.rt.pool.acquire().await?;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 2).expect("date");
    let word = ownhealth_rules::status_word(&mut conn, a.family.profile("alex"), "ldl_c", day).await?;
    assert_eq!(
        word, "nodata",
        "rules engine must agree with chart on a lone exact lab result"
    );

    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "LDL cholesterol", "loinc": "13457-7", "unit": "mg/dL", "value": "101", "date": "2026-03-03"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let day2 = chrono::NaiveDate::from_ymd_opt(2026, 3, 3).expect("date");
    let word2 = ownhealth_rules::status_word(&mut conn, a.family.profile("alex"), "ldl_c", day2).await?;
    // with no range and no flag a second reading is not in range either (issue 402): chart and
    // rules still agree
    assert_eq!(word2, "nodata", "a value with nothing to judge it on stays unassessed");
    let (status, trend2) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c").await?;
    assert_eq!(status, StatusCode::OK, "{trend2}");
    assert_eq!(trend2["points"][0].get("status"), Some(&Value::Null), "{trend2}");
    assert_eq!(trend2["points"][1].get("status"), Some(&json!("nodata")), "{trend2}");
    Ok(())
}

#[tokio::test]
async fn a_chart_point_takes_its_own_status_not_a_later_reading_of_its_day() -> R {
    let a = app().await?;
    // 08:00: a bounded glucose in mg/dL. 12:00: an unbounded glucose in IU/L the chart cannot draw and
    // the engine cannot judge, so the day's final status is unassessed.
    for entry in [
        json!({"name": "Glucose", "loinc": "2345-7", "unit": "mg/dL", "value": "95", "ref_text": "70 - 110",
               "effective_at": "2026-03-02T08:00:00+00:00"}),
        json!({"name": "Glucose", "loinc": "2345-7", "unit": "IU/L", "value": "100",
               "effective_at": "2026-03-02T12:00:00+00:00"}),
    ] {
        let (status, body) = post(&a, "alex", "/profiles/alex/manual-observations", entry).await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let mut conn = a.rt.pool.acquire().await?;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 2).expect("date");
    let word = ownhealth_rules::status_word(&mut conn, a.family.profile("alex"), "glucose", day).await?;
    assert_eq!(word, "nodata", "the day ends on the unassessed reading");

    let (status, trend) = get(&a, "alex", "/profiles/alex/trend?code=glucose").await?;
    assert_eq!(status, StatusCode::OK, "{trend}");
    let points = trend["points"].as_array().expect("points");
    assert_eq!(points.len(), 1, "only the mg/dL reading is drawn: {trend}");
    assert_eq!(points[0]["value"], json!(95.0), "{trend}");
    assert_eq!(
        points[0]["status"],
        json!("ok"),
        "the 08:00 point is judged as of itself: {trend}"
    );
    Ok(())
}

#[tokio::test]
async fn lone_value_after_unconvertible_earlier_value_is_unassessed_on_both() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use rust_decimal::Decimal;

    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let mut conn = a.rt.pool.acquire().await?;

    // Earlier glucose reading in an unconvertible unit (IU/L -> value_canonical is None).
    commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Glucose".into(),
            printed_value: "100".into(),
            printed_unit: Some("IU/L".into()),
            printed_ref_range: None,
            printed_flag: None,
            value_num: Some(Decimal::from(100)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: Some("2345-7".into()),
            alias_group: "glucose".into(),
            unit_ucum: Some("[IU]/L".into()),
            value_canonical: None,
            unit_canonical: None,
            interpretation: None,
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2025-02-01T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;

    // Later lone convertible glucose reading with no reference range or flag.
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Glucose", "loinc": "2345-7", "unit": "mg/dL", "value": "95", "date": "2026-03-02"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, trend) = get(&a, "alex", "/profiles/alex/trend?code=glucose").await?;
    assert_eq!(status, StatusCode::OK, "{trend}");
    let pts = trend["points"].as_array().expect("points");
    assert_eq!(pts.len(), 1, "unconvertible earlier value is skipped: {trend}");
    assert_eq!(
        pts[0].get("status"),
        Some(&Value::Null),
        "chart must leave lone convertible point unassessed: {trend}"
    );

    let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 2).expect("date");
    let word = ownhealth_rules::status_word(&mut conn, pid, "glucose", day).await?;
    assert_eq!(
        word, "nodata",
        "rules engine must agree with chart when only an unconvertible earlier value exists"
    );
    Ok(())
}

#[tokio::test]
async fn range_resolution_agrees_across_hand_entry_structured_mcp_and_rederive() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation, get_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation};
    use ownhealth_normalize::{RowIn, normalize_correction, rederive};
    use rust_decimal::Decimal;
    use std::str::FromStr;

    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    sqlx::query("update profile set birth_date = date '2006-03-03' where id = $1")
        .bind(pid)
        .execute(&a.rt.pool)
        .await?;

    let es_doc = {
        use ownhealth_core::documents::{NewDocument, create_document};
        let mut c = a.rt.pool.acquire().await?;
        let sha = format!("{:064x}", 0x256u32);
        let mut d = NewDocument::upload(a.family.household_id, Some(pid), &sha, "application/pdf", 1);
        d.filename = Some("es.pdf");
        let id = create_document(&mut c, &d).await?.id;
        sqlx::query("update document set language = 'es' where id = $1")
            .bind(id)
            .execute(&mut *c)
            .await?;
        id
    };

    // Case 1 (#256): hand-entered 6 with <1,234 -> corrected to Negativo -> corrected back to 6.
    let (s, c1) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic c1", "value": "6", "ref_text": "<1,234", "date": "2026-03-01"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{c1}");
    let c1_id: Uuid = serde_json::from_value(c1["id"].clone())?;
    let (s, c1_txt) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic c1", "value": "Negativo", "date": "2026-03-01", "corrects": c1_id}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{c1_txt}");
    let c1_txt_id: Uuid = serde_json::from_value(c1_txt["id"].clone())?;
    let (s, c1_back) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic c1", "value": "6", "date": "2026-03-01", "corrects": c1_txt_id}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{c1_back}");
    let c1_back_id: Uuid = serde_json::from_value(c1_back["id"].clone())?;

    // Case 2 (#256): hand-entered titre 1/160 with "<1/\n80".
    let (s, c2) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic c2", "value": "1/160", "ref_text": "<1/\n80", "date": "2026-03-01"}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "{c2}");
    let c2_id: Uuid = serde_json::from_value(c2["id"].clone())?;

    // Case 3 (#256): adult, value 5, range "Adults: 5-5", no stored bounds.
    let mut conn = a.rt.pool.acquire().await?;
    let c3 = commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic c3".into(),
            printed_value: "5".into(),
            printed_unit: None,
            printed_ref_range: Some("Adults: 5-5".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(5)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_c3".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("N".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-03-01T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;

    // Case 4 (#256): Spanish report, value 1234, unit /uL, stored high 1234, range "<1.234; <=2.234",
    // unit cleared: read again with no unit, no band can be picked, so the row is unassessed.
    let c4 = commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic c4".into(),
            printed_value: "1234".into(),
            printed_unit: Some("/uL".into()),
            printed_ref_range: Some("<1.234; <=2.234".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(1234)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: Some(Decimal::from(1234)),
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_c4".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("H".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-03-01T12:00:00Z")?,
            document_id: Some(es_doc),
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;

    // Case 5 & 6 (#256): Spanish report row, value 5, unit /uL, range "<1.234", no stored bounds.
    let c5 = commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic c5".into(),
            printed_value: "5".into(),
            printed_unit: Some("/uL".into()),
            printed_ref_range: Some("<1.234".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(5)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_c5".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("N".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-03-01T12:00:00Z")?,
            document_id: Some(es_doc),
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;

    // Case 7 (#261): PDF age-banded row (Children: <40; Adults: <80), value 60 at age 17 -> moved to age 18.
    let c7 = commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic c7".into(),
            printed_value: "60".into(),
            printed_unit: None,
            printed_ref_range: Some("Children: <40; Adults: <80".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(60)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: Some(Decimal::from(40)),
            ref_applies: Some(json!({"age_max": 17})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_c7".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("H".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2023-03-03T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;

    // Case 8 (Finding 1): Spanish sex-banded row with /uL cleared: read again with no unit.
    let c8 = commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Leucocitos".into(),
            printed_value: "1000".into(),
            printed_unit: Some("/uL".into()),
            printed_ref_range: Some("Hombres: <1.234 Mujeres: <2.234".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(1000)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: Some(Decimal::from(1234)),
            ref_applies: Some(json!({"sex": "male"})),
            ref_basis: None,
            specimen: None,
            loinc: Some("6690-2".into()),
            alias_group: "wbc".into(),
            unit_ucum: Some("/uL".into()),
            value_canonical: Some(Decimal::from(1)),
            unit_canonical: Some("10*3/uL".into()),
            interpretation: Some("N".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-03-01T12:00:00Z")?,
            document_id: Some(es_doc),
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;

    // Case 9 (Finding 1): FHIR row whose stored bounds are received truth must never be re-picked.
    let c9 = commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic c9".into(),
            printed_value: "60".into(),
            printed_unit: None,
            printed_ref_range: Some("Children: 20 - 50; Adults: 30 - 80".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(60)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: Some(Decimal::from(20)),
            ref_high: Some(Decimal::from(50)),
            ref_applies: Some(json!({"age_max": 17})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_c9".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("H".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2024-03-03T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn {
            profile_id: Some(pid),
            import_ref: Some("fhir:Observation/c9".into()),
            ..SrcIn::new("fhir_import")
        }),
        CommitOptions::new("import"),
    )
    .await?;

    // Verify Case 5 & 6 via add_manual_observation twice (6 then 7) + rederive.
    let step1 = add_manual_observation(
        &mut conn,
        &ManualObservation {
            profile_id: pid,
            user_id: uid,
            name: "Synthetic c5",
            value: "6",
            unit: Some("/uL"),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-03-01T12:00:00Z")?,
            category: None,
            loinc: None,
            value_code: None,
            note: None,
            corrects: Some(c5.id),
            reason: Some("typo"),
        },
    )
    .await?;
    let r_step1 = get_observation(&mut conn, step1.id).await?.expect("step1");
    assert_eq!(
        r_step1.document_id,
        Some(es_doc),
        "structured writer must keep document link"
    );
    assert_eq!(
        r_step1.source_kind, "clinical",
        "structured writer must keep source_kind"
    );
    assert_eq!(r_step1.interpretation.as_deref(), Some("N"));
    let step2 = add_manual_observation(
        &mut conn,
        &ManualObservation {
            profile_id: pid,
            user_id: uid,
            name: "Synthetic c5",
            value: "7",
            unit: Some("/uL"),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-03-01T12:00:00Z")?,
            category: None,
            loinc: None,
            value_code: None,
            note: None,
            corrects: Some(step1.id),
            reason: Some("typo2"),
        },
    )
    .await?;
    let r_step2 = get_observation(&mut conn, step2.id).await?.expect("step2");
    assert_eq!(
        r_step2.interpretation.as_deref(),
        Some("N"),
        "second structured correction must still use report parser"
    );

    struct Case<'a> {
        label: &'a str,
        id: Uuid,
        name: &'a str,
        value: &'a str,
        unit: Option<&'a str>,
        date: &'a str,
        want_flag: Option<&'a str>,
        want_high: Option<&'a str>,
        want_applies: Option<Value>,
    }
    let cases = [
        Case {
            label: "c1_manual_decimal_after_text",
            id: c1_back_id,
            name: "Synthetic c1",
            value: "6",
            unit: None,
            date: "2026-03-01",
            want_flag: Some("H"),
            want_high: None,
            want_applies: None,
        },
        Case {
            label: "c2_manual_multiline_titre",
            id: c2_id,
            name: "Synthetic c2",
            value: "1/160",
            unit: None,
            date: "2026-03-01",
            want_flag: Some("A"),
            want_high: None,
            want_applies: None,
        },
        Case {
            label: "c3_low_ge_high_dropped",
            id: c3.id,
            name: "Synthetic c3",
            value: "5",
            unit: None,
            date: "2026-03-01",
            want_flag: None,
            want_high: None,
            want_applies: None,
        },
        Case {
            // a Spanish report: with no unit `<1.234; <=2.234` reads as two unlabelled bands, 1.234
            // and 2.234, and neither can be picked; the stored `/uL` cutoff 1234 is no band of that
            // reading, so it goes, and the row is unassessed
            label: "c4_es_clear_unit_is_unassessed",
            id: c4.id,
            name: "Synthetic c4",
            value: "1234",
            unit: None,
            date: "2026-03-01",
            want_flag: None,
            want_high: None,
            want_applies: None,
        },
        Case {
            label: "c7_age_band_date_move",
            id: c7.id,
            name: "Synthetic c7",
            value: "60",
            unit: None,
            date: "2024-03-03",
            want_flag: Some("N"),
            want_high: Some("80"),
            want_applies: Some(json!({"age_min": 18})),
        },
        Case {
            // a banded `/uL` range read again with no unit: the `/uL` cutoff never stays
            label: "c8_es_banded_clear_unit_reads_again",
            id: c8.id,
            name: "Leucocitos",
            value: "1000",
            unit: None,
            date: "2026-03-01",
            want_flag: Some("H"),
            want_high: Some("1.234"),
            want_applies: Some(json!({"sex": "male"})),
        },
        Case {
            label: "c9_fhir_received_bounds_not_repicked",
            id: c9.id,
            name: "Synthetic c9",
            value: "60",
            unit: None,
            date: "2024-03-03",
            want_flag: Some("H"),
            want_high: Some("50"),
            want_applies: Some(json!({"age_max": 17})),
        },
    ];

    for tc in cases {
        let old = get_observation(&mut conn, tc.id).await?.expect("old row");
        let at = chrono::DateTime::parse_from_rfc3339(&format!("{}T12:00:00Z", tc.date))?;
        let want_high = tc.want_high.map(|s| Decimal::from_str(s).expect("dec"));

        let mcp_out = normalize_correction(
            &mut conn,
            &RowIn {
                profile_id: pid,
                printed_name: tc.name,
                printed_value: tc.value,
                printed_unit: tc.unit,
                printed_range: old.printed_ref_range.as_deref(),
                printed_flag: old.printed_flag.as_deref(),
                timing: ownhealth_core::observations::EffectiveTiming::exact(at),
                lang: "en",
                specimen: old.specimen.as_deref(),
                provider: None,
                loinc: old.loinc.as_deref(),
                method: old.method.as_deref(),
                document_id: old.document_id,
            },
            &old,
            None,
        )
        .await?
        .observation;
        assert_eq!(mcp_out.interpretation.as_deref(), tc.want_flag, "{} mcp flag", tc.label);
        assert_eq!(mcp_out.ref_high, want_high, "{} mcp ref_high", tc.label);
        assert_eq!(mcp_out.ref_applies, tc.want_applies, "{} mcp ref_applies", tc.label);

        let (s, http_out) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": tc.name, "value": tc.value, "unit": tc.unit,
                "date": tc.date, "corrects": tc.id
            }),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "{} http: {http_out}", tc.label);
        if tc.label == "c3_low_ge_high_dropped" {
            // the profile is 19 on 2026-03-01, so the adult band applies and is rejected as 5 >= 5
            assert!(
                http_out["warnings"]
                    .as_array()
                    .is_some_and(|w| w.iter().any(|w| w["reason"] == "range_parse")),
                "equal bounds must be reported: {http_out}"
            );
        }
        let http_id: Uuid = serde_json::from_value(http_out["id"].clone())?;
        let http_row = get_observation(&mut conn, http_id).await?.expect("http row");
        assert_eq!(
            http_row.interpretation.as_deref(),
            tc.want_flag,
            "{} http flag",
            tc.label
        );
        assert_eq!(http_row.ref_high, want_high, "{} http ref_high", tc.label);
        assert_eq!(http_row.ref_applies, tc.want_applies, "{} http ref_applies", tc.label);
    }

    // Also commit an uncorrected raw FHIR row (effective_at >=18, stored <18 received bounds)
    // so rederive checks both raw fhir_import and superseded-from-fhir_import rows.
    commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic c9 raw".into(),
            printed_value: "60".into(),
            printed_unit: None,
            printed_ref_range: Some("Children: 20 - 50; Adults: 30 - 80".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(60)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: Some(Decimal::from(20)),
            ref_high: Some(Decimal::from(50)),
            ref_applies: Some(json!({"age_max": 17})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_c9_raw".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("H".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2024-03-03T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn {
            profile_id: Some(pid),
            import_ref: Some("fhir:Observation/c9-raw".into()),
            ..SrcIn::new("fhir_import")
        }),
        CommitOptions::new("import"),
    )
    .await?;

    let changed = rederive(&mut conn, Some(pid), None).await?;
    // the two results a FHIR source sent before rows said where their limits came from: limits for a
    // child stay as sent, never re-picked from the text, and no longer judge an adult (issue 532)
    let sent: Vec<Uuid> = sqlx::query_scalar(
        "select id from observation where profile_id = $1 and status = 'current' and printed_name like 'Synthetic c9%'",
    )
    .bind(pid)
    .fetch_all(&mut *conn)
    .await?;
    assert_eq!(sent.len(), 2);
    for id in sent {
        let row = get_observation(&mut conn, id).await?.expect("c9");
        assert_eq!(row.ref_high, Some(Decimal::from(50)), "{}", row.printed_name);
        assert_eq!(row.ref_applies, Some(json!({"age_max": 17})), "{}", row.printed_name);
        assert_eq!(row.interpretation, None, "{}", row.printed_name);
        assert!(row.basis().is_some_and(|basis| basis.unfit), "{}", row.printed_name);
    }
    assert_eq!(
        changed, 2,
        "rederive must agree with hand-entry and MCP on every other case"
    );
    assert_eq!(
        rederive(&mut conn, Some(pid), None).await?,
        0,
        "a second pass changes nothing"
    );
    Ok(())
}

/// One stored row as each writer judges it: the bounds, applicability and flag saved, and whether a
/// `range_parse` warning was shown.
#[derive(Debug, PartialEq)]
struct Judged {
    ref_low: Option<rust_decimal::Decimal>,
    ref_high: Option<rust_decimal::Decimal>,
    ref_applies: Option<Value>,
    interpretation: Option<String>,
    range_warning: bool,
}

impl Judged {
    fn of(row: &ownhealth_core::observations::Observation, range_warning: bool) -> Self {
        Judged {
            ref_low: row.ref_low,
            ref_high: row.ref_high,
            ref_applies: row.ref_applies.clone(),
            interpretation: row.interpretation.clone(),
            range_warning,
        }
    }
}

/// One `tools/call` on the MCP router as it ships, with a PAT; the structured content of a
/// successful call. A call the token's rate limit refuses is sent again after the wait it names.
async fn mcp_tool(a: &App, token: &str, name: &str, args: Value) -> anyhow::Result<Value> {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": args,
                   "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                             "io.modelcontextprotocol/clientCapabilities": {}}}});
    for _ in 0..50 {
        let req = Request::post("/mcp")
            .header("host", "127.0.0.1:8080")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", name)
            .body(Body::from(call.to_string()))?;
        let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
        let body: Value = serde_json::from_slice(&bytes)?;
        let content = &body["result"]["structuredContent"];
        if content["code"] == "rate_limited" {
            let wait = content["retry_after_s"].as_f64().unwrap_or(0.2);
            tokio::time::sleep(std::time::Duration::from_secs_f64(wait.clamp(0.05, 2.0))).await;
            continue;
        }
        anyhow::ensure!(
            status == StatusCode::OK && body["result"]["isError"] == json!(false),
            "{name}: {status} {body}"
        );
        return Ok(content.clone());
    }
    anyhow::bail!("{name}: still rate limited")
}

#[tokio::test]
async fn every_writer_judges_a_row_on_the_date_and_sex_it_stores() -> R {
    use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime};
    use ownhealth_auth::tokens::{TokenIn, create_token};
    use ownhealth_core::acceptance::Check;
    use ownhealth_core::access::all_scopes;
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, Observation, ObservationIn, commit_observation,
    };
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation_with_warnings};
    use ownhealth_normalize::rederive;
    use rust_decimal::Decimal;

    // The judging path reads these inputs, each through one rule: the date, offset and precision
    // (`EffectiveTiming`), the sex and the age on the stored date (`JudgingContext`), and the unit,
    // the value kind and the source of the bounds (`RangeInput`). The cases below cross them with
    // every writer: FHIR ingest (with its review accept), hand entry over HTTP, the structured
    // writer, the MCP tools, and rederive.
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    // 18 on 2026-12-07 local time; the stored sex value `unknown` is a missing sex
    sqlx::query("update profile set birth_date = date '2008-12-07', sex_at_birth = 'unknown' where id = $1")
        .bind(pid)
        .execute(&a.rt.pool)
        .await?;
    let warned = |checks: &[Check]| {
        checks
            .iter()
            .any(|c| !c.ok && c.reason.as_deref() == Some("range_parse"))
    };
    let token = {
        let mut c = a.rt.pool.acquire().await?;
        create_token(
            &mut c,
            &TokenIn {
                user_id: uid,
                label: "Claude Code · test",
                profile_ids: vec![pid],
                scopes: all_scopes().into_iter().collect(),
                default_profile: None,
                days: 90,
                identity_mode: "full",
                lang: "en",
                units: "si",
            },
        )
        .await?
        .plaintext
    };
    let mut conn = a.rt.pool.acquire().await?;
    let document = |mime: &'static str, language: Option<&'static str>, fill: u8| {
        let pool = a.rt.pool.clone();
        let household = a.family.household_id;
        async move {
            let id: Uuid = sqlx::query_scalar(
                "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, language) \
                 values ($1, $2, $3, 'synthetic', $4, 10, $5) returning id",
            )
            .bind(household)
            .bind(pid)
            .bind(vec![fill; 32])
            .bind(mime)
            .bind(language)
            .fetch_one(&pool)
            .await?;
            anyhow::Ok(id)
        }
    };
    // a Spanish report, where `2.234` printed with a count unit is 2234
    let spanish_report = document("application/pdf", Some("es"), 0x51).await?;

    /// The same case with bounds received from a FHIR source: the source's `referenceRange.high`
    /// (none for a text-only range), the imported row, and the corrected row.
    struct ReceivedCase {
        high: Option<i64>,
        kept: Judged,
        want: Judged,
    }
    struct Case {
        label: &'static str,
        range: &'static str,
        /// the value every copy is stored with first, with this unit, bound and applicability
        seeded: &'static str,
        unit: Option<&'static str>,
        ref_high: Option<i64>,
        applies: Option<Value>,
        /// stored instant, and the local date stored with it for a date-only row
        at: &'static str,
        date: Option<&'static str>,
        /// stored on the Spanish report rather than on no report
        spanish: bool,
        corrected: &'static str,
        corrected_unit: Option<&'static str>,
        /// the date the correction moves the row to, else it resubmits the row's own date
        moved_to: Option<&'static str>,
        /// the seeded value as rederive judges it
        kept: Judged,
        /// the corrected value as every writer judges it
        want: Judged,
        received: Option<ReceivedCase>,
    }
    let judged = |ref_high: Option<i64>, applies: Value, interpretation: Option<&str>, range_warning: bool| Judged {
        ref_low: None,
        ref_high: ref_high.map(Decimal::from),
        ref_applies: (!applies.is_null()).then_some(applies),
        interpretation: interpretation.map(String::from),
        range_warning,
    };
    let none = Value::Null;
    let cases = [
        Case {
            // date-only row of the 18th birthday whose instant is still the 17th year in UTC; the
            // structured writer resubmits that instant at another offset. From FHIR the instant
            // arrives at +01:00: its local date is the birthday.
            label: "birthday_local_date",
            range: "Children: <40; Adults: <80",
            seeded: "50",
            unit: None,
            ref_high: Some(80),
            applies: Some(json!({"age_min": 18})),
            at: "2026-12-07T00:30:00+01:00",
            date: Some("2026-12-07"),
            spanish: false,
            corrected: "61",
            corrected_unit: None,
            moved_to: None,
            kept: judged(Some(80), json!({"age_min": 18}), Some("N"), false),
            want: judged(Some(80), json!({"age_min": 18}), Some("N"), false),
            received: Some(ReceivedCase {
                high: None,
                kept: judged(None, json!({"age_min": 18}), Some("N"), false),
                want: judged(None, json!({"age_min": 18}), Some("N"), false),
            }),
        },
        Case {
            // a male cutoff with the profile's sex now `unknown`: the stored cutoff stays and judges
            label: "unknown_sex_keeps_cutoff",
            range: "<200; Men: <170",
            seeded: "50",
            unit: None,
            ref_high: Some(170),
            applies: Some(json!({"sex": "male"})),
            at: "2026-03-01T12:00:00+00:00",
            date: None,
            spanish: false,
            corrected: "186",
            corrected_unit: None,
            moved_to: None,
            kept: judged(Some(170), json!({"sex": "male"}), Some("N"), false),
            want: judged(Some(170), json!({"sex": "male"}), Some("H"), false),
            received: Some(ReceivedCase {
                high: Some(170),
                kept: judged(Some(170), none.clone(), Some("N"), false),
                want: judged(Some(170), none.clone(), Some("H"), false),
            }),
        },
        Case {
            // the only band applying is inverted: it is rejected and never judges
            label: "rejected_band_never_judges",
            range: "Adults: 80 - 30",
            seeded: "50",
            unit: None,
            ref_high: None,
            applies: Some(json!({"age_min": 18})),
            at: "2026-12-07T12:00:00+00:00",
            date: Some("2026-12-07"),
            spanish: false,
            corrected: "51",
            corrected_unit: None,
            moved_to: None,
            kept: judged(None, json!({"age_min": 18}), None, false),
            want: judged(None, json!({"age_min": 18}), None, true),
            received: Some(ReceivedCase {
                high: None,
                kept: judged(None, none.clone(), None, false),
                want: judged(None, none.clone(), None, true),
            }),
        },
        Case {
            // the adult band is text only: the stored numeric bound keeps judging the number
            label: "text_band_keeps_numeric_judgement",
            range: "Children: <40; Adults: Negative",
            seeded: "50",
            unit: None,
            ref_high: Some(40),
            applies: Some(json!({"age_max": 17})),
            at: "2026-12-07T12:00:00+00:00",
            date: Some("2026-12-07"),
            spanish: false,
            corrected: "51",
            corrected_unit: None,
            moved_to: None,
            kept: judged(Some(40), json!({"age_max": 17}), Some("H"), false),
            want: judged(Some(40), json!({"age_max": 17}), Some("H"), false),
            received: Some(ReceivedCase {
                high: Some(40),
                kept: judged(Some(40), none.clone(), Some("H"), false),
                want: judged(Some(40), none.clone(), Some("H"), false),
            }),
        },
        Case {
            // a number corrected to text: a printed bound goes and the adult text band judges; a
            // received bound stays as received and never judges the text
            label: "numeric_to_text",
            range: "Children: <40; Adults: Negative",
            seeded: "50",
            unit: None,
            ref_high: Some(40),
            applies: Some(json!({"age_max": 17})),
            at: "2026-12-07T12:00:00+00:00",
            date: Some("2026-12-07"),
            spanish: false,
            corrected: "Negative",
            corrected_unit: None,
            moved_to: None,
            kept: judged(Some(40), json!({"age_max": 17}), Some("H"), false),
            want: judged(None, json!({"age_min": 18}), Some("N"), false),
            received: Some(ReceivedCase {
                high: Some(40),
                kept: judged(Some(40), none.clone(), Some("H"), false),
                want: judged(Some(40), none.clone(), Some("N"), false),
            }),
        },
        Case {
            // text stored with a printed bound (a legacy row): rederive drops the bound a text value
            // never carries and the adult text band judges; the number it is corrected to has no
            // numeric band at 18. A received bound stays as received and judges the number
            label: "text_to_numeric",
            range: "Children: <40; Adults: Negative",
            seeded: "Negative",
            unit: None,
            ref_high: Some(40),
            applies: Some(json!({"age_max": 17})),
            at: "2026-12-07T12:00:00+00:00",
            date: Some("2026-12-07"),
            spanish: false,
            corrected: "51",
            corrected_unit: None,
            moved_to: None,
            kept: judged(None, json!({"age_min": 18}), Some("N"), false),
            want: judged(None, json!({"age_min": 18}), None, false),
            received: Some(ReceivedCase {
                high: Some(40),
                kept: judged(Some(40), none.clone(), Some("N"), false),
                want: judged(Some(40), none.clone(), Some("H"), false),
            }),
        },
        Case {
            // moved to the 18th birthday with the unit cleared: the range text reads differently with
            // no unit (`<2.234` is 2.234), so it is read again without one and the `/uL` cutoff goes
            label: "cleared_unit_reads_again",
            range: "Niños: <1234; Adultos: <2.234",
            seeded: "1000",
            unit: Some("/uL"),
            ref_high: Some(1234),
            applies: Some(json!({"age_max": 17})),
            at: "2026-12-06T12:00:00+00:00",
            date: Some("2026-12-06"),
            spanish: true,
            corrected: "1001",
            corrected_unit: None,
            moved_to: Some("2026-12-07"),
            kept: judged(Some(1234), json!({"age_max": 17}), Some("N"), false),
            want: Judged {
                ref_high: Some(Decimal::new(2234, 3)),
                ..judged(None, json!({"age_min": 18}), Some("H"), false)
            },
            received: None,
        },
        Case {
            // the same move with `/uL` kept: the adult cutoff reads 2234 on the same scale and replaces it
            label: "kept_unit_repicks",
            range: "Niños: <1234; Adultos: <2.234",
            seeded: "1000",
            unit: Some("/uL"),
            ref_high: Some(1234),
            applies: Some(json!({"age_max": 17})),
            at: "2026-12-06T12:00:00+00:00",
            date: Some("2026-12-06"),
            spanish: true,
            corrected: "1001",
            corrected_unit: Some("/uL"),
            moved_to: Some("2026-12-07"),
            kept: judged(Some(1234), json!({"age_max": 17}), Some("N"), false),
            want: judged(Some(2234), json!({"age_min": 18}), Some("N"), false),
            received: None,
        },
    ];

    let current = |name: String| {
        let pool = a.rt.pool.clone();
        async move {
            let row: Observation = sqlx::query_as(
                "select * from observation where profile_id = $1 and printed_name = $2 \
                 and superseded_at is null and status = 'current'",
            )
            .bind(pid)
            .bind(name)
            .fetch_one(&pool)
            .await?;
            anyhow::Ok(row)
        }
    };
    let writers = ["http", "structured", "mcp", "rederive"];
    for (n, tc) in cases.iter().enumerate() {
        let at = DateTime::parse_from_rfc3339(tc.at)?;
        let precision = if tc.date.is_some() {
            EffectivePrecision::Date
        } else {
            EffectivePrecision::Exact
        };
        let seeded_num: Option<Decimal> = tc.seeded.parse().ok();
        let name = |writer: &str, received: bool| {
            format!(
                "Synthetic {} {writer}{}",
                tc.label,
                if received { " received" } else { "" }
            )
        };
        // one copy of the row per writer, each under its own name
        for writer in writers {
            commit_observation(
                &mut conn,
                &ObservationIn {
                    profile_id: pid,
                    category: "laboratory".into(),
                    source_kind: "clinical".into(),
                    printed_name: name(writer, false),
                    printed_value: tc.seeded.into(),
                    printed_unit: tc.unit.map(String::from),
                    printed_ref_range: Some(tc.range.into()),
                    printed_flag: None,
                    value_num: seeded_num,
                    value_cmp: None,
                    value_text: seeded_num.is_none().then(|| tc.seeded.into()),
                    value_code: seeded_num.is_none().then(|| "negative".into()),
                    method: None,
                    ref_low: None,
                    ref_high: tc.ref_high.map(Decimal::from),
                    ref_applies: tc.applies.clone(),
                    ref_basis: None,
                    specimen: None,
                    loinc: None,
                    alias_group: "synthetic".into(),
                    unit_ucum: None,
                    value_canonical: None,
                    unit_canonical: None,
                    interpretation: Some("H".into()),
                    derivation_version: "test".into(),
                    effective_at: at,
                    document_id: tc.spanish.then_some(spanish_report),
                    candidate_row_id: None,
                    report_key: None,
                    sensitivity: Vec::new(),
                    fhir: None,
                },
                &SrcRef::New(SrcIn::manual(Some(uid))),
                CommitOptions {
                    effective_precision: precision,
                    effective_date: tc.date.map(|d| d.parse()).transpose()?,
                    ..CommitOptions::new("person")
                },
            )
            .await?;
        }

        // FHIR ingest: the same row from a FHIR bundle, dated with the instant and offset it was
        // sent with, its bounds as received; each row is accepted from review where it waits there
        let mut ingested: Vec<(&str, Observation)> = Vec::new();
        if let Some(rc) = &tc.received {
            let profile = ownhealth_core::access::get_profile(&mut conn, pid)
                .await?
                .ok_or_else(|| anyhow::anyhow!("profile"))?;
            let mut entries = vec![json!({"resource": {
                "resourceType": "Patient", "id": "alex-rivera", "name": [{"text": profile.display_name}],
                "birthDate": "2008-12-07"
            }})];
            for writer in writers {
                let value = match seeded_num {
                    Some(v) => json!({"valueQuantity": {"value": v}}),
                    None => json!({"valueString": tc.seeded}),
                };
                let mut range = json!({"text": tc.range});
                if let Some(h) = rc.high {
                    range["high"] = json!({"value": h});
                }
                let mut resource = json!({
                    "resourceType": "Observation", "id": format!("synthetic-{n}-{writer}"), "status": "final",
                    "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                               "code": "laboratory"}]}],
                    "code": {"text": name(writer, true)},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": tc.at,
                    "referenceRange": [range],
                });
                if let (Value::Object(r), Value::Object(v)) = (&mut resource, value) {
                    r.extend(v);
                }
                entries.push(json!({"resource": resource}));
            }
            let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": entries});
            let doc = document("application/fhir+json", None, 0x60 + n as u8).await?;
            let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
            // an import takes its review-order locks inside a transaction
            let mut tx = sqlx::Connection::begin(&mut *conn).await?;
            ownhealth_ingest_structured::fhir::import_read(
                &mut tx,
                &file,
                &profile,
                doc,
                &format!("synthetic-bundle-{n}"),
                "FHIR",
            )
            .await?;
            tx.commit().await?;
            for writer in writers {
                let item: Option<Uuid> = sqlx::query_scalar(
                    "select id from review_item where profile_id = $1 and status = 'open' \
                     and kind = 'candidate_row' and payload->'observation'->>'printed_name' = $2",
                )
                .bind(pid)
                .bind(name(writer, true))
                .fetch_optional(&a.rt.pool)
                .await?;
                if let Some(item) = item {
                    let (s, out) = post(&a, "alex", &format!("/review/{item}/accept"), json!({})).await?;
                    assert_eq!(s, StatusCode::OK, "{} fhir accept: {out}", tc.label);
                }
                let row = current(name(writer, true)).await?;
                // the instant and the offset as sent, each on its own (two offsets can give one
                // local date), and the local date the band is picked on
                assert_eq!(row.effective_at, at, "{} fhir: the instant sent", tc.label);
                assert_eq!(
                    row.effective_offset_minutes,
                    i16::try_from(at.offset().local_minus_utc() / 60).ok(),
                    "{} fhir: the offset sent",
                    tc.label
                );
                assert_eq!(
                    (row.precision(), row.local_date()),
                    (EffectivePrecision::Exact, at.date_naive()),
                    "{} fhir: stored with the offset it was sent with",
                    tc.label
                );
                assert_eq!(Judged::of(&row, false), rc.kept, "{} fhir ingest", tc.label);
                ingested.push((writer, row));
            }
        }

        // rederive judges the seeded copies first, so each writer corrects a row rederive agrees with
        rederive(&mut conn, Some(pid), None).await?;
        assert_eq!(
            Judged::of(&current(name("rederive", false)).await?, false),
            tc.kept,
            "{} rederive",
            tc.label
        );
        for (writer, row) in &ingested {
            let after = current(name(writer, true)).await?;
            assert_eq!(
                after.id, row.id,
                "{} fhir {writer}: rederive superseded the imported row",
                tc.label
            );
        }

        // Each writer's row is read right after that writer stores it: nothing else has touched it.
        let mut written: Vec<(String, &str, Observation, Observation, bool, &Judged)> = Vec::new();
        let mut sources: Vec<(bool, &Judged)> = vec![(false, &tc.want)];
        if let Some(rc) = &tc.received {
            sources.push((true, &rc.want));
        }
        for (received, want) in sources {
            // hand entry over HTTP, resubmitting the row's own date or instant
            let old = current(name("http", received)).await?;
            let when = match (tc.moved_to, old.precision()) {
                (Some(d), _) => json!({"date": d}),
                (None, EffectivePrecision::Date) => json!({"date": old.local_date()}),
                (None, _) => json!({"effective_at": old.preserved_effective_at().to_rfc3339()}),
            };
            let mut body = json!({"name": name("http", received), "value": tc.corrected, "corrects": old.id});
            if let Some(u) = tc.corrected_unit {
                body["unit"] = json!(u);
            }
            if let (Value::Object(b), Value::Object(w)) = (&mut body, when) {
                b.extend(w);
            }
            let (s, out) = post(&a, "alex", "/profiles/alex/manual-observations", body).await?;
            assert_eq!(s, StatusCode::CREATED, "{} http: {out}", tc.label);
            let http_warned = out["warnings"]
                .as_array()
                .is_some_and(|w| w.iter().any(|w| w["reason"] == "range_parse"));
            let row = current(name("http", received)).await?;
            written.push((name("http", received), "http", old, row, http_warned, want));

            // the structured writer: a moved row at noon UTC of its new date; else the row's own
            // instant, which a date-only row may resubmit at any offset
            let old = current(name("structured", received)).await?;
            let own = old.preserved_effective_at();
            let effective_at = match tc.moved_to {
                Some(d) => d
                    .parse::<NaiveDate>()?
                    .and_time(NaiveTime::from_hms_opt(12, 0, 0).unwrap_or(NaiveTime::MIN))
                    .and_utc()
                    .fixed_offset(),
                None if old.precision() == EffectivePrecision::Exact => own,
                None => own.with_timezone(&FixedOffset::west_opt(5 * 3_600).ok_or_else(|| anyhow::anyhow!("offset"))?),
            };
            let structured = add_manual_observation_with_warnings(
                &mut conn,
                &ManualObservation {
                    profile_id: pid,
                    user_id: uid,
                    name: &name("structured", received),
                    value: tc.corrected,
                    unit: tc.corrected_unit,
                    effective_at,
                    category: None,
                    loinc: None,
                    value_code: None,
                    note: None,
                    corrects: Some(old.id),
                    reason: Some("typo"),
                },
            )
            .await?;
            let structured_warned = warned(&structured.warnings);
            let row = current(name("structured", received)).await?;
            written.push((
                name("structured", received),
                "structured",
                old,
                row,
                structured_warned,
                want,
            ));

            // the MCP tools as they ship: `propose_change`, accepted from the review queue
            let old = current(name("mcp", received)).await?;
            let listed = mcp_tool(
                &a,
                &token,
                "list_records",
                json!({"profile": "alex", "kind": "observation", "id": old.id}),
            )
            .await?;
            let mut fields = json!({"value": tc.corrected, "unit": tc.corrected_unit});
            if let Some(d) = tc.moved_to {
                fields["timing"] = json!({"date": d});
            }
            let queued = mcp_tool(
                &a,
                &token,
                "propose_change",
                json!({
                    "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
                    "target": {"id": old.id, "version": listed["data"]["records"][0]["version"]},
                    "reason": "Synthetic correction", "fields": fields,
                }),
            )
            .await?;
            let mcp_warned = queued["data"]["checks"]
                .as_array()
                .is_some_and(|c| c.iter().any(|c| c["code"] == "range_parse"));
            let proposal = queued["data"]["proposal_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("{} proposal: {queued}", tc.label))?;
            let (s, out) = post(&a, "alex", &format!("/review/{proposal}/accept"), json!({})).await?;
            assert_eq!(s, StatusCode::OK, "{} mcp: {out}", tc.label);
            let row = current(name("mcp", received)).await?;
            written.push((name("mcp", received), "mcp", old, row, mcp_warned, want));
        }

        for (label, writer, old, row, range_warning, want) in &written {
            assert_ne!(row.id, old.id, "{label} {writer}: the correction stored a new row");
            let date = match tc.moved_to {
                Some(d) => d.parse::<NaiveDate>()?,
                None => old.local_date(),
            };
            assert_eq!(
                row.local_date(),
                date,
                "{label} {writer}: stored on the date it was given"
            );
            // the timing each request asked for: a moved row is date-only (every moved case is a
            // date-only row, and the structured writer keeps the corrected row's precision); an unmoved
            // row keeps its precision, instant and offset (a date-only row resubmitted at another
            // offset keeps its date)
            match tc.moved_to {
                Some(_) => {
                    assert_eq!(row.precision(), EffectivePrecision::Date, "{label} {writer}: precision");
                }
                None => {
                    // a date-only row has no instant of its own to keep: its date is checked above
                    assert_eq!(row.precision(), old.precision(), "{label} {writer}: precision");
                    if old.precision() == EffectivePrecision::Exact {
                        assert_eq!(row.effective_at, old.effective_at, "{label} {writer}: instant");
                        assert_eq!(
                            row.effective_offset_minutes, old.effective_offset_minutes,
                            "{label} {writer}: offset"
                        );
                    }
                }
            }
            assert_eq!(Judged::of(row, *range_warning), **want, "{label} {writer}");
        }

        // Every corrected row is already what rederive stores: it changes nothing, and each row stays
        // the one its writer stored.
        let changed = rederive(&mut conn, Some(pid), None).await?;
        assert_eq!(changed, 0, "{}: rederive changed a corrected row", tc.label);
        for (label, writer, _, row, _, _) in &written {
            let after = current(label.clone()).await?;
            assert_eq!(after.id, row.id, "{label} {writer}: rederive superseded the row");
            assert_eq!(Judged::of(&after, false), Judged::of(row, false), "{label} {writer}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_correction_to_text_keeps_the_bounds_a_fhir_source_sent() -> R {
    use ownhealth_auth::tokens::{TokenIn, create_token};
    use ownhealth_core::access::all_scopes;
    use ownhealth_core::observations::{CommitOptions, Observation, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation};
    use ownhealth_normalize::rederive;
    use rust_decimal::Decimal;

    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let token = create_token(
        &mut conn,
        &TokenIn {
            user_id: uid,
            label: "Claude Code · test",
            profile_ids: vec![pid],
            scopes: all_scopes().into_iter().collect(),
            default_profile: None,
            days: 90,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .plaintext;
    let name = |writer: &str| format!("Synthetic received bounds {writer}");
    for writer in ["http", "structured", "mcp"] {
        commit_observation(
            &mut conn,
            &ObservationIn::from_json(json!({
                "profile_id": pid, "category": "laboratory", "source_kind": "clinical",
                "printed_name": name(writer), "printed_value": "15", "value_num": "15",
                "printed_ref_range": "10 - 20", "ref_low": "10", "ref_high": "20", "interpretation": "N",
                "alias_group": "synthetic_received_bounds", "derivation_version": "test",
                "effective_at": "2026-03-01T12:00:00Z",
            }))?,
            &SrcRef::New(SrcIn {
                profile_id: Some(pid),
                import_ref: Some(format!("fhir:Observation/received-bounds-{writer}")),
                ..SrcIn::new("fhir_import")
            }),
            CommitOptions::new("import"),
        )
        .await?;
    }
    let current = |writer: &'static str| {
        let pool = a.rt.pool.clone();
        let printed = name(writer);
        async move {
            let row: Observation = sqlx::query_as(
                "select * from observation where profile_id = $1 and printed_name = $2 \
                 and superseded_at is null and status = 'current'",
            )
            .bind(pid)
            .bind(printed)
            .fetch_one(&pool)
            .await?;
            anyhow::Ok(row)
        }
    };

    let old = current("http").await?;
    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": name("http"), "value": "Negative", "effective_at": "2026-03-01T12:00:00Z", "corrects": old.id}),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "http: {out}");

    let old = current("structured").await?;
    add_manual_observation(
        &mut conn,
        &ManualObservation {
            profile_id: pid,
            user_id: uid,
            name: &name("structured"),
            value: "Negative",
            unit: None,
            effective_at: old.preserved_effective_at(),
            category: None,
            loinc: None,
            value_code: None,
            note: None,
            corrects: Some(old.id),
            reason: Some("typo"),
        },
    )
    .await?;

    let old = current("mcp").await?;
    let listed = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": old.id}),
    )
    .await?;
    let queued = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
            "target": {"id": old.id, "version": listed["data"]["records"][0]["version"]},
            "reason": "Synthetic correction", "fields": {"value": "Negative"},
        }),
    )
    .await?;
    let proposal = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{proposal}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "mcp: {out}");

    // the request changed the value only: the bounds the source sent stay, and they never judge text
    for writer in ["http", "structured", "mcp"] {
        let row = current(writer).await?;
        assert_eq!(row.value_code.as_deref(), Some("negative"), "{writer}");
        assert_eq!(
            (row.ref_low, row.ref_high),
            (Some(Decimal::from(10)), Some(Decimal::from(20))),
            "{writer}: the received bounds stay"
        );
        assert_eq!(row.interpretation, None, "{writer}: numeric bounds never judge text");
    }
    assert_eq!(rederive(&mut conn, Some(pid), None).await?, 0, "rederive agrees");
    Ok(())
}

/// A date-only correction is stored as a new row even when its instant is the old row's. Naming a day
/// the row shows (its local day or the UTC day the trend dates it by) keeps the stored time; another
/// day is stored as that date.
#[tokio::test]
async fn a_corrected_date_is_stored_and_keeps_the_time_only_on_a_day_the_row_shows() -> R {
    use ownhealth_core::observations::{CommitOptions, EffectivePrecision, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let pid = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    // 2025-06-16T01:00+13:00 is 2025-06-15T12:00Z, the very instant a date-only 2025-06-15 is kept at
    let old = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": pid, "category": "laboratory", "source_kind": "self_reported",
            "printed_name": "Synthetic dated", "printed_value": "5", "value_num": "5",
            "alias_group": "synthetic_dated", "derivation_version": "test",
            "effective_at": "2025-06-16T01:00:00+13:00",
        }))?,
        &SrcRef::New(SrcIn::manual(Some(a.family.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Exact,
            ..CommitOptions::new("person")
        },
    )
    .await?;
    drop(conn);
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic dated", "value": "5", "date": "2025-06-15", "corrects": old.id}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id: Uuid = serde_json::from_value(body["id"].clone())?;
    assert_ne!(id, old.id, "the correction is a new row");
    let saved = get_observation(&mut *a.rt.pool.acquire().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("saved"))?;
    // 2025-06-15 is the UTC day the trend shows for the old row: its stored time stays
    assert_eq!(saved.effective_precision, "exact");
    assert_eq!(saved.effective_at.to_rfc3339(), "2025-06-15T12:00:00+00:00");
    assert_eq!(saved.local_date().to_string(), "2025-06-16");
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Synthetic dated", "value": "5", "date": "2025-06-14", "corrects": id}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id: Uuid = serde_json::from_value(body["id"].clone())?;
    let saved = get_observation(&mut *a.rt.pool.acquire().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("saved"))?;
    assert_eq!(saved.effective_precision, "date");
    assert_eq!(saved.local_date().to_string(), "2025-06-14", "another day wins");
    assert_eq!(saved.fhir["effectiveDateTime"], json!("2025-06-14"));
    Ok(())
}

#[tokio::test]
async fn a_structured_correction_judges_the_utc_date_an_unspecified_row_stores() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation, get_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation};
    use ownhealth_normalize::rederive;
    use rust_decimal::Decimal;

    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let mut conn = a.rt.pool.acquire().await?;
    sqlx::query("update profile set birth_date = date '2006-03-03' where id = $1")
        .bind(pid)
        .execute(&mut *conn)
        .await?;
    // a legacy row of unspecified precision: readers and rederive see its UTC date
    let old = commit_observation(
        &mut conn,
        &ObservationIn::from_json(json!({
            "profile_id": pid, "category": "laboratory", "source_kind": "clinical",
            "printed_name": "Synthetic unspecified band", "printed_value": "60", "value_num": "60",
            "printed_ref_range": "Children: <40; Adults: <80", "ref_high": "40", "ref_applies": {"age_max": 17},
            "interpretation": "H", "alias_group": "synthetic_unspecified_band", "derivation_version": "test",
            "effective_at": "2024-03-01T12:00:00Z",
        }))?,
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;
    // moved to 00:30 on the 18th birthday at +01:00, which is still 2 March in UTC: the row keeps its
    // unspecified precision, so it is stored, and judged, on 2 March (age 17)
    let saved = add_manual_observation(
        &mut conn,
        &ManualObservation {
            profile_id: pid,
            user_id: uid,
            name: "Synthetic unspecified band",
            value: "61",
            unit: None,
            effective_at: chrono::DateTime::parse_from_rfc3339("2024-03-03T00:30:00+01:00")?,
            category: None,
            loinc: None,
            value_code: None,
            note: None,
            corrects: Some(old.id),
            reason: Some("moved"),
        },
    )
    .await?;
    let row = get_observation(&mut conn, saved.id).await?.expect("saved");
    assert_eq!(row.effective_precision, "unspecified");
    assert_eq!(row.local_date().to_string(), "2024-03-02");
    assert_eq!(row.ref_high, Some(Decimal::from(40)), "the children's band of 2 March");
    assert_eq!(row.ref_applies, Some(json!({"age_max": 17})));
    assert_eq!(row.interpretation.as_deref(), Some("H"));
    assert_eq!(
        rederive(&mut conn, Some(pid), None).await?,
        0,
        "rederive agrees with the correction"
    );
    Ok(())
}

#[tokio::test]
async fn received_bounds_kept_on_a_text_result_assess_nothing() -> R {
    // CodeRabbit round 5: a received creatinine of 0.9 against unitless bounds 0.6 - 1.2 corrected
    // to the text `Negative` keeps its received bounds (on the same scale, so the scale check keeps
    // them), but numeric bounds never assess a text result: the marker stays unassessed, as the
    // trend leaves the point unassessed
    use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let profile = ownhealth_core::access::get_profile(&mut conn, pid)
        .await?
        .ok_or_else(|| anyhow::anyhow!("profile"))?;
    let name = "Synthetic received creatinine";
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"resource": {"resourceType": "Patient", "id": "p", "name": [{"text": profile.display_name}]}},
        {"resource": {
            "resourceType": "Observation", "id": "text-creatinine", "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                       "code": "laboratory"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": "2160-0"}], "text": name},
            "subject": {"reference": "Patient/p"},
            "effectiveDateTime": "2026-03-02T12:00:00+00:00",
            "valueQuantity": {"value": 0.9},
            "referenceRange": [{"low": {"value": 0.6}, "high": {"value": 1.2}}],
        }},
    ]});
    let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
    // an import takes its review-order locks inside a transaction
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, "synthetic-text", "FHIR").await?;
    tx.commit().await?;
    let queued: Option<Uuid> = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and status = 'open' and kind = 'candidate_row'",
    )
    .bind(pid)
    .fetch_optional(&a.rt.pool)
    .await?;
    if let Some(item) = queued {
        let (s, out) = post(&a, "alex", &format!("/review/{item}/accept"), json!({"edits": {}})).await?;
        assert_eq!(s, StatusCode::OK, "{out}");
    }
    let old = current_by_name(&a, name).await?;
    let pack = ownhealth_rules::load_pack()?;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 2).expect("date");
    let marker = |ev: &ownhealth_rules::engine::Evaluation| {
        ev.markers
            .iter()
            .find(|m| m.key == "creatinine")
            .map(|m| m.status)
            .unwrap_or("missing")
    };
    // the positive control: the number is assessed by the received bounds
    let ev = ownhealth_rules::engine::evaluate(&mut conn, pid, day, &pack, None, None).await?;
    assert_eq!(marker(&ev), "ok", "0.9 against 0.6 - 1.2");
    let saved = add_manual_observation(
        &mut conn,
        &ManualObservation {
            profile_id: pid,
            user_id: uid,
            name,
            value: "Negative",
            unit: None,
            effective_at: old.preserved_effective_at(),
            category: None,
            loinc: Some("2160-0"),
            value_code: None,
            note: None,
            corrects: Some(old.id),
            reason: Some("typo"),
        },
    )
    .await?;
    let row = get_observation(&mut conn, saved.id).await?.expect("saved");
    assert_eq!(row.value_num, None);
    assert!(row.ref_low.is_some(), "the received bounds stay stored: {row:?}");
    assert_eq!(row.alias_group, "creatinine");
    let ev = ownhealth_rules::engine::evaluate(&mut conn, pid, day, &pack, None, None).await?;
    assert_eq!(marker(&ev), "nodata", "a text result is not assessed by numeric bounds");
    Ok(())
}

#[tokio::test]
async fn lone_unassessed_result_stays_visible_in_system_glance_and_summary() -> R {
    use ownhealth_core::access::all_scopes;

    let a = app().await?;
    let pid = a.family.profile("alex");
    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({"name": "Creatinine", "loinc": "2160-0", "unit": "mg/dL", "value": "0.9", "date": "2026-03-02"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let mut conn = a.rt.pool.acquire().await?;
    let pack = ownhealth_rules::load_pack()?;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 2).expect("date");
    let ev = ownhealth_rules::engine::evaluate(&mut conn, pid, day, &pack, None, None).await?;
    let state_body = ownhealth_rules::build_state(&mut conn, pid, day, None).await?;

    // 1. System card: kidney must have newest date set and stay unassessed (not ok, not stale).
    let kidney_sys = ev.systems.iter().find(|s| s.key == "kidney").expect("kidney system");
    assert_eq!(
        kidney_sys.newest,
        Some(day),
        "system card must keep newest date for lone unassessed result"
    );
    assert_eq!(
        kidney_sys.status, "nodata",
        "system card must stay unassessed, not ok or stale"
    );

    // 2. Glance card: kidney card must include the creatinine marker row and newest date.
    let glance =
        ownhealth_rules::glance::build_dashboard(&mut conn, &ev, &state_body, &pack, "en", &all_scopes()).await?;
    let kidney_card = glance["systems"]
        .as_array()
        .and_then(|arr| arr.iter().find(|s| s["key"] == "kidney"))
        .expect("kidney glance card");
    assert_eq!(kidney_card["newest"], json!("2026-03-02"), "{kidney_card}");
    assert_eq!(kidney_card["status"], json!("nodata"), "{kidney_card}");
    let markers = kidney_card["markers"].as_array().expect("markers array");
    let cr_card = markers
        .iter()
        .find(|m| m["alias_group"] == "creatinine")
        .expect("creatinine must remain visible on glance card");
    assert_eq!(cr_card["status"], json!("nodata"), "{cr_card}");

    // 3. Doctor summary: creatinine must show as Unassessed, never "No data" or "In range".
    let summary_en = ownhealth_rules::summary::build(
        &mut conn,
        pid,
        &all_scopes(),
        &ownhealth_rules::summary::Options {
            lang: "en".into(),
            specialty: "gp".into(),
            sensitive_open: false,
            as_of: day,
        },
    )
    .await?;
    let cr_sum = summary_en["markers"]
        .as_array()
        .and_then(|arr| arr.iter().find(|m| m["group"] == "creatinine"))
        .expect("creatinine in gp summary");
    assert!(
        cr_sum.get("not_measured").is_none(),
        "measured row must not be not_measured: {cr_sum}"
    );
    assert_eq!(cr_sum["status"], json!("nodata"), "{cr_sum}");
    assert_eq!(cr_sum["status_text"], json!("Unassessed"), "{cr_sum}");

    let summary_es = ownhealth_rules::summary::build(
        &mut conn,
        pid,
        &all_scopes(),
        &ownhealth_rules::summary::Options {
            lang: "es".into(),
            specialty: "gp".into(),
            sensitive_open: false,
            as_of: day,
        },
    )
    .await?;
    let cr_sum_es = summary_es["markers"]
        .as_array()
        .and_then(|arr| arr.iter().find(|m| m["group"] == "creatinine"))
        .expect("creatinine in es gp summary");
    assert_eq!(cr_sum_es["status_text"], json!("Sin evaluar"), "{cr_sum_es}");
    Ok(())
}

#[tokio::test]
async fn unassessed_markers_never_take_an_assessed_markers_glance_slot() -> R {
    use ownhealth_core::access::all_scopes;

    let a = app().await?;
    let pid = a.family.profile("alex");
    // The cardiometabolic card lists ldl_c, lpa, apob, hba1c, glucose and shows three rows. The first
    // three get a censored reading with no flag (unassessed); HbA1c is out of its printed range.
    for entry in [
        json!({"name": "LDL cholesterol", "loinc": "13457-7", "unit": "mg/dL", "value": "<100", "date": "2026-03-02"}),
        json!({"name": "Lipoprotein (a)", "loinc": "43583-4", "unit": "nmol/L", "value": "<10", "date": "2026-03-02"}),
        json!({"name": "Apolipoprotein B", "loinc": "1884-6", "unit": "mg/dL", "value": "<50", "date": "2026-03-02"}),
        json!({"name": "HbA1c", "loinc": "4548-4", "unit": "%", "value": "9.0", "ref_text": "4.0 - 5.6", "date": "2026-03-02"}),
    ] {
        let (status, body) = post(&a, "alex", "/profiles/alex/manual-observations", entry).await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    let mut conn = a.rt.pool.acquire().await?;
    let pack = ownhealth_rules::load_pack()?;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 2).expect("date");
    let ev = ownhealth_rules::engine::evaluate(&mut conn, pid, day, &pack, None, None).await?;
    let state_body = ownhealth_rules::build_state(&mut conn, pid, day, None).await?;
    let glance =
        ownhealth_rules::glance::build_dashboard(&mut conn, &ev, &state_body, &pack, "en", &all_scopes()).await?;
    let card = glance["systems"]
        .as_array()
        .and_then(|arr| arr.iter().find(|s| s["key"] == "cardiometabolic"))
        .expect("cardiometabolic glance card");
    assert_eq!(card["status"], json!("out"), "{card}");
    let groups: Vec<&str> = card["markers"]
        .as_array()
        .expect("markers")
        .iter()
        .filter_map(|m| m["alias_group"].as_str())
        .collect();
    // the out HbA1c the card's status counts is shown; two unassessed rows fill the other slots, in
    // the pack's order
    assert_eq!(groups, ["ldl_c", "lpa", "hba1c"], "{card}");
    Ok(())
}

#[tokio::test]
async fn chart_and_engine_agree_on_whitespace_printed_flag_and_group_rule() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use rust_decimal::Decimal;

    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let mut conn = a.rt.pool.acquire().await?;

    // Earlier row belongs to pack analyte `glucose` (even though its LOINC is an ldl_c code):
    // must NOT count as a prior comparable exact reading for `ldl_c`.
    commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Glucose".into(),
            printed_value: "95".into(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: None,
            printed_flag: None,
            value_num: Some(Decimal::from(95)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: Some("13457-7".into()),
            alias_group: "glucose".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(Decimal::from(95)),
            unit_canonical: Some("mg/dL".into()),
            interpretation: None,
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2025-02-01T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;

    // Lone ldl_c row with whitespace-only printed_flag and no bounds/interpretation.
    commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "LDL cholesterol".into(),
            printed_value: "110".into(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: None,
            printed_flag: Some("   ".into()),
            value_num: Some(Decimal::from(110)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: Some("13457-7".into()),
            alias_group: "ldl_c".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(Decimal::from(110)),
            unit_canonical: Some("mg/dL".into()),
            interpretation: None,
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-03-02T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;

    let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 2).expect("date");
    let word = ownhealth_rules::status_word(&mut conn, pid, "ldl_c", day).await?;
    assert_eq!(
        word, "nodata",
        "engine must treat whitespace flag and cross-group LOINC as unassessed"
    );

    let (status, trend) = get(&a, "alex", "/profiles/alex/trend?code=ldl_c").await?;
    assert_eq!(status, StatusCode::OK, "{trend}");
    let points = trend["points"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("points array"))?;
    assert_eq!(
        points.len(),
        1,
        "chart must include only the March 2 LDL point: {trend}"
    );
    assert_eq!(points[0]["date"], "2026-03-02", "expected March 2 LDL point: {trend}");
    assert_eq!(
        points[0]["value"].as_f64(),
        Some(110.0),
        "expected LDL value 110: {trend}"
    );
    assert_eq!(
        points[0].get("status"),
        Some(&Value::Null),
        "chart must agree with engine on whitespace printed_flag and group rule: {trend}"
    );
    Ok(())
}

#[tokio::test]
async fn trend_hides_prior_vital_sign_from_labs_only_caller() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use rust_decimal::Decimal;

    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let sam_uid = a.family.user("sam");
    let mut conn = a.rt.pool.acquire().await?;

    // Earlier vital-signs glucose (exact, mg/dL, no bounds/flag) + later laboratory glucose.
    let make = |category: &str, at: &str, val: i64| -> anyhow::Result<ObservationIn> {
        Ok(ObservationIn {
            profile_id: pid,
            category: category.into(),
            source_kind: "self_reported".into(),
            printed_name: "Glucose".into(),
            printed_value: val.to_string(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: None,
            printed_flag: None,
            value_num: Some(Decimal::from(val)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: Some("2345-7".into()),
            alias_group: "glucose".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(Decimal::from(val)),
            unit_canonical: Some("mg/dL".into()),
            interpretation: None,
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339(at)?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        })
    };
    commit_observation(
        &mut conn,
        &make("vital-signs", "2026-03-01T12:00:00Z", 92)?,
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;
    commit_observation(
        &mut conn,
        &make("laboratory", "2026-03-02T12:00:00Z", 95)?,
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions::new("person"),
    )
    .await?;

    sqlx::query("update profile_grant set role = 'viewer', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(sam_uid)
        .bind(pid)
        .bind(&["read:labs"][..])
        .execute(&mut *conn)
        .await?;
    drop(conn);

    // read:labs-only caller must not infer the hidden vital-signs prior through status.
    let (status, labs_trend) = get(&a, "sam", "/profiles/alex/trend?code=glucose").await?;
    assert_eq!(status, StatusCode::OK, "{labs_trend}");
    let pts = labs_trend["points"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("points array"))?;
    assert_eq!(pts.len(), 1, "only lab point should appear: {labs_trend}");
    // the one point is the laboratory reading, not the hidden vital sign
    assert_eq!(pts[0]["date"], json!("2026-03-02"), "{labs_trend}");
    assert_eq!(pts[0]["value"], json!(95.0), "{labs_trend}");
    assert_eq!(
        pts[0].get("status"),
        Some(&Value::Null),
        "vital-signs prior must not turn lab point from unassessed to ok: {labs_trend}"
    );

    // Full-access caller sees both readings. With no range and no flag the second point is
    // unassessed whatever its prior (issue 402), so status can leak nothing about the hidden one.
    let (status_full, full_trend) = get(&a, "alex", "/profiles/alex/trend?code=glucose").await?;
    assert_eq!(status_full, StatusCode::OK, "{full_trend}");
    let full_pts = full_trend["points"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("full points array"))?;
    assert_eq!(full_pts.len(), 2, "full caller sees both points: {full_trend}");
    assert_eq!(
        full_pts[1]["status"], "nodata",
        "a value with nothing to judge it on stays unassessed: {full_trend}"
    );
    Ok(())
}

#[tokio::test]
async fn manual_correction_surfaces_failed_range_check_as_warning() -> R {
    use ownhealth_core::observations::{CommitOptions, EffectivePrecision, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use rust_decimal::Decimal;

    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let mut conn = a.rt.pool.acquire().await?;
    sqlx::query("update profile set sex_at_birth = null where id = $1")
        .bind(pid)
        .execute(&mut *conn)
        .await?;
    let orig = commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic sexed marker".into(),
            printed_value: "18".into(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: Some("Men: 10 - 20; Women: 15 - 25".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(18)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: Some(Decimal::from(10)),
            ref_high: Some(Decimal::from(20)),
            ref_applies: Some(json!({"sex": "male"})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_sexed_marker".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(Decimal::from(18)),
            unit_canonical: Some("mg/dL".into()),
            interpretation: Some("N".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2025-06-15T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(uid))),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;
    drop(conn);

    let (status, body) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Synthetic sexed marker",
            "value": "19",
            "unit": "mg/dL",
            "effective_at": "2025-06-15",
            "corrects": orig.id,
            "reason": "typo"
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let warnings = body["warnings"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected warnings array in {body}"))?;
    assert!(
        warnings
            .iter()
            .any(|w| w["reason"] == "range_parse" && w["ok"] == false),
        "expected range_parse warning: {body}"
    );
    let new_id: Uuid = body["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("id string"))?
        .parse()?;
    let saved = get_observation(&mut *a.rt.pool.acquire().await?, new_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("saved observation"))?;
    assert_eq!(saved.ref_low, Some(Decimal::from(10)));
    assert_eq!(saved.ref_high, Some(Decimal::from(20)));
    Ok(())
}

// ------------------------------------------------------------- the fixpoint ----

/// A writer that corrects a stored lab row.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fixer {
    Http,
    Structured,
    Mcp,
}

/// How the first row of a case is written.
enum Seed {
    /// read from a printed report through the PDF normalizer, on a document in `lang`
    Printed {
        lang: &'static str,
        range: &'static str,
        value: &'static str,
        unit: Option<&'static str>,
    },
    /// like `Printed`, with an explicit analyte name (for example "Glucose")
    PrintedNamed {
        name: &'static str,
        lang: &'static str,
        range: &'static str,
        value: &'static str,
        unit: Option<&'static str>,
    },
    /// a FHIR Observation with the resource language, range text and bounds it sends
    Received {
        language: Option<&'static str>,
        range: Option<&'static str>,
        low: Option<i64>,
        high: Option<i64>,
        value: &'static str,
        unit: Option<&'static str>,
    },
    /// a FHIR Observation with these `referenceRange` entries as sent (endpoint units, ages, sexes)
    /// and, when given, this `effectiveDateTime` instead of the case's instant (a date-only one)
    Fhir {
        references: Value,
        effective: Option<&'static str>,
        value: &'static str,
        unit: Option<&'static str>,
        /// the UCUM code the value is sent with (its `unit` is then only the display)
        code: Option<&'static str>,
        /// the `interpretation` code the source sends with the value
        interpretation: Option<&'static str>,
    },
    /// rows an agent proposed from a report (`propose` kind `observations`), accepted from the queue
    McpProposal {
        range: &'static str,
        value: &'static str,
        unit: Option<&'static str>,
    },
    /// a result an agent proposed with `propose_change` op `add`, accepted from the queue
    McpAdd {
        value: &'static str,
        unit: Option<&'static str>,
    },
    /// typed by hand over HTTP with a range
    Typed {
        range: &'static str,
        value: &'static str,
        unit: Option<&'static str>,
    },
}

/// How a printed seed reaches the store: committed as an import commits it, accepted from the review
/// queue with these edits, or accepted as an amended report (with these edits) of a committed row.
enum Via {
    Commit,
    Queue(Value),
    Amended(Value),
    /// these edits are refused (400) on the queue, then the row is accepted as it came
    QueueRefused(Value),
    /// these edits are refused (400) on the amended report, then it is accepted as it came
    AmendedRefused(Value),
    /// committed, then stored as before migration 1803: its basis is cleared
    Legacy,
}

/// One correction. `fixer` overrides the writer under test (a typed range is HTTP only).
struct Fix {
    fixer: Option<Fixer>,
    sex: Option<&'static str>,
    value: &'static str,
    unit: Option<&'static str>,
    at: Option<&'static str>,
    ref_high: Option<i64>,
    /// the stored flag and high bound after this step, when the case pins them
    want_flag: Option<Option<&'static str>>,
    want_high: Option<Option<i64>>,
}

const FIX: Fix = Fix {
    fixer: None,
    sex: None,
    value: "",
    unit: None,
    at: None,
    ref_high: None,
    want_flag: None,
    want_high: None,
};

struct FixpointCase {
    label: &'static str,
    sex: &'static str,
    seed: Seed,
    via: Via,
    at: &'static str,
    seed_flag: Option<Option<&'static str>>,
    /// the birth date when not 2008-12-07
    born: Option<&'static str>,
    /// what else the seeded row must hold
    check: Option<fn(&ownhealth_core::observations::Observation) -> Option<String>>,
    fixes: [Fix; 2],
}

/// 17 on 2026-12-06, 18 on 2026-12-07 (born 2008-12-07)
const AT17: &str = "2026-12-06T12:00:00+00:00";
const AT18: &str = "2026-12-07T12:00:00+00:00";

fn fixpoint_cases() -> Vec<FixpointCase> {
    let es_ul = || Seed::Printed {
        lang: "es",
        range: "Niños: <1234; Adultos: <2.234",
        value: "1000",
        unit: Some("/uL"),
    };
    let adult_band = || Seed::Printed {
        lang: "en",
        range: "Children: <40; Adults: <80",
        value: "50",
        unit: None,
    };
    let spanish_fhir = |language: Option<&'static str>| Seed::Received {
        language,
        range: Some("Niños: <1.234; Adultos: <2.234"),
        low: None,
        high: None,
        value: "1000",
        unit: Some("/uL"),
    };
    vec![
        FixpointCase {
            // the unit is cleared on the 18th birthday, then `/uL` is restored (Gemini recheck 2)
            label: "es_unit_cleared_then_restored",
            sex: "female",
            seed: es_ul(),
            via: Via::Commit,
            at: AT17,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "1000",
                    unit: None,
                    at: Some(AT18),
                    ..FIX
                },
                Fix {
                    value: "1000",
                    unit: Some("/uL"),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a value on the 10^3 scale reads the range as /uL does, so no /uL cutoff judges it; with
            // the unit cleared the range reads again with no unit (`<2.234` is 2.234)
            label: "es_value_on_another_scale",
            sex: "female",
            seed: es_ul(),
            via: Via::Commit,
            at: AT17,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "3.0",
                    unit: Some("10^3/uL"),
                    at: Some(AT18),
                    want_flag: Some(None),
                    ..FIX
                },
                Fix {
                    value: "3.0",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a mg/dL range with the unit cleared and a value of another scale, then mg/dL again
            label: "en_mgdl_cleared_other_scale",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "70 - 100",
                value: "180",
                unit: Some("mg/dL"),
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "10.0",
                    unit: None,
                    want_flag: Some(None),
                    ..FIX
                },
                Fix {
                    value: "180",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a Spanish report with no unit, corrected to `/uL` on the 18th birthday (CodeRabbit round 3)
            label: "es_unitless_report_gets_ul",
            sex: "female",
            seed: Seed::Printed {
                lang: "es",
                range: "Niños: <1234; Adultos: <2.234",
                value: "1000",
                unit: None,
            },
            via: Via::Commit,
            at: AT17,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "1500",
                    unit: Some("/uL"),
                    at: Some(AT18),
                    ..FIX
                },
                Fix {
                    value: "1500",
                    unit: Some("/uL"),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a Spanish FHIR resource with a text-only range: `<2.234` is 2234 per µL
            label: "fhir_spanish_range_text",
            sex: "female",
            seed: spanish_fhir(Some("es")),
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "1001",
                    unit: Some("/uL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "3000",
                    unit: Some("/uL"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // the same resource without a language reads as English: `<2.234` is 2.234
            label: "fhir_no_language",
            sex: "female",
            seed: spanish_fhir(None),
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "1001",
                    unit: Some("/uL"),
                    ..FIX
                },
                Fix {
                    value: "1",
                    unit: Some("/uL"),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // inverted received bounds never judge; the printed range does (CodeRabbit round 3)
            label: "fhir_inverted_bounds",
            sex: "female",
            seed: Seed::Received {
                language: None,
                range: Some("10 - 20"),
                low: Some(80),
                high: Some(30),
                value: "15",
                unit: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "25",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "Negative",
                    unit: None,
                    want_flag: Some(None),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a hand-typed bound over received ones is typed: text drops it (CodeRabbit round 3)
            label: "typed_over_received_then_text",
            sex: "female",
            seed: Seed::Received {
                language: None,
                range: Some("10 - 20"),
                low: Some(10),
                high: Some(20),
                value: "15",
                unit: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    fixer: Some(Fixer::Http),
                    value: "15",
                    ref_high: Some(25),
                    want_high: Some(Some(25)),
                    ..FIX
                },
                Fix {
                    value: "Negative",
                    unit: None,
                    want_high: Some(None),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a number to text across the 18th birthday, then a number again
            label: "text_band_across_age",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "Children: <40; Adults: Negative",
                value: "50",
                unit: None,
            },
            via: Via::Commit,
            at: AT17,
            seed_flag: Some(Some("H")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "Negative",
                    unit: None,
                    at: Some(AT18),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "51",
                    unit: None,
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // the sex is corrected, then the row is corrected on its own date (Gemini recheck 2)
            label: "sex_change_same_date",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "Women: <150; Men: <170",
                value: "160",
                unit: None,
            },
            via: Via::Commit,
            at: "2026-03-01T10:00:00+00:00",
            seed_flag: Some(Some("H")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    sex: Some("male"),
                    value: "160",
                    unit: None,
                    at: Some("2026-03-01T11:00:00+00:00"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "175",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a reviewer moves a queued row past the 18th birthday (pre-existing: never judged again)
            label: "queued_edit_crosses_age",
            sex: "female",
            seed: adult_band(),
            via: Via::Queue(json!({"effective_at": AT18})),
            at: AT17,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "60",
                    unit: None,
                    ..FIX
                },
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // an amended report accepted with a new value on the 18th birthday
            label: "amended_edit_crosses_age",
            sex: "female",
            seed: adult_band(),
            via: Via::Amended(json!({"effective_at": AT18, "printed_value": "55", "value_num": "55"})),
            at: AT17,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "60",
                    unit: None,
                    ..FIX
                },
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a range typed for mg/dL never judges mmol/L; mg/dL again reads it again
            label: "typed_range_unit_changed",
            sex: "female",
            seed: Seed::Typed {
                range: "70 - 100",
                value: "120",
                unit: Some("mg/dL"),
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "6.5",
                    unit: Some("mmol/L"),
                    want_flag: Some(None),
                    ..FIX
                },
                Fix {
                    value: "90",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            label: "same_date_english",
            sex: "female",
            seed: adult_band(),
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "70",
                    unit: None,
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // an amended report accepted with a unit and a bound the reviewer typed: the bound is a
            // typed range for that unit, never dropped (CodeRabbit round 4)
            label: "amended_edit_types_unit_and_bound",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "< 2000",
                value: "1000",
                unit: None,
            },
            via: Via::Amended(json!({"printed_unit": "/uL", "ref_high": "1234"})),
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "1500",
                    unit: Some("/uL"),
                    want_flag: Some(Some("H")),
                    want_high: Some(Some(1234)),
                    ..FIX
                },
                Fix {
                    value: "1500",
                    unit: None,
                    want_flag: Some(None),
                    want_high: Some(None),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // the unit cleared at 17: only the adults' cutoff reads differently with no unit, so the
            // children's band, which applies, gives no reading and the row is unassessed; at 18 the
            // adults' band applies and is read again (CodeRabbit round 4)
            label: "es_unit_cleared_while_its_band_reads_the_same",
            sex: "female",
            seed: es_ul(),
            via: Via::Commit,
            at: AT17,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "1000",
                    unit: None,
                    want_flag: Some(None),
                    want_high: Some(None),
                    ..FIX
                },
                Fix {
                    value: "1000",
                    unit: None,
                    at: Some(AT18),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // the children's `/uL` cutoff 2234 is also the adults' cutoff with no unit: clearing the
            // unit at 17 picks the children's 2.234, never keeps 2234 (CodeRabbit round 4)
            label: "es_child_cutoff_equals_another_band_on_the_new_scale",
            sex: "female",
            seed: Seed::Printed {
                lang: "es",
                range: "Niños: <2.234; Adultos: <2234",
                value: "1000",
                unit: Some("/uL"),
            },
            via: Via::Commit,
            at: AT17,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "1000",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "1000",
                    unit: Some("/uL"),
                    want_flag: Some(Some("N")),
                    want_high: Some(Some(2234)),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // FHIR endpoints are inclusive: a received upper bound of 5 with no text never becomes
            // a strict `< 5` (CodeRabbit round 4)
            label: "fhir_received_bounds_are_inclusive",
            sex: "female",
            seed: Seed::Received {
                language: None,
                range: None,
                low: None,
                high: Some(5),
                value: "5",
                unit: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "5",
                    unit: None,
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "6",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // bounds sent in mmol/L for a value in mg/dL never judge it; a value in mmol/L is
            // judged by them (CodeRabbit round 4)
            label: "fhir_bounds_in_another_unit",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{
                    "low": {"value": 3.9, "unit": "mmol/L"},
                    "high": {"value": 5.6, "unit": "mmol/L"},
                    "text": "70 - 100",
                }]),
                effective: None,
                value: "90",
                unit: Some("mg/dL"),
                code: None,
                interpretation: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(None),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "120",
                    unit: Some("mg/dL"),
                    want_flag: Some(None),
                    ..FIX
                },
                Fix {
                    value: "6",
                    unit: Some("mmol/L"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // several FHIR ranges with structured ages: the adults' range is picked at 18 and stored
            // with its applicability; received bounds are never picked again (CodeRabbit round 4)
            label: "fhir_structured_age_ranges",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([
                    {"high": {"value": 40}, "age": {"high": {"value": 17, "unit": "a"}}},
                    {"high": {"value": 80}, "age": {"low": {"value": 18, "unit": "a"}}},
                ]),
                effective: None,
                value: "60",
                unit: None,
                code: None,
                interpretation: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "85",
                    unit: None,
                    want_flag: Some(Some("H")),
                    want_high: Some(Some(80)),
                    ..FIX
                },
                Fix {
                    value: "60",
                    unit: None,
                    at: Some(AT17),
                    want_flag: Some(Some("N")),
                    want_high: Some(Some(80)),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a date-only FHIR result accepted with the same instant at another offset keeps its
            // date, the 18th birthday (CodeRabbit round 4)
            label: "fhir_date_only_same_instant_edit",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{"text": "Children: <40; Adults: <80"}]),
                effective: Some("2026-12-07"),
                value: "50",
                unit: None,
                code: None,
                interpretation: None,
            },
            via: Via::Queue(json!({"effective_at": "2026-12-06T19:00:00-05:00"})),
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: Some(|row| {
                (row.precision() != ownhealth_core::observations::EffectivePrecision::Date
                    || row.fhir["effectiveDateTime"] != "2026-12-07")
                    .then(|| {
                        format!(
                            "date-only edit: precision {}, effectiveDateTime {}",
                            row.effective_precision, row.fhir["effectiveDateTime"]
                        )
                    })
            }),
            fixes: [
                Fix {
                    value: "50",
                    unit: None,
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // `<2.234; <2234` in a Spanish `/uL` report is one cutoff, 2234; with the unit cleared it
            // reads as two unlabelled bands that disagree, so no band applies and no cutoff is kept
            // from the reading before (CodeRabbit round 5)
            label: "es_ambiguous_reread_keeps_no_cutoff",
            sex: "female",
            seed: Seed::Printed {
                lang: "es",
                range: "<2.234; <2234",
                value: "1000",
                unit: Some("/uL"),
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "1000",
                    unit: None,
                    want_flag: Some(None),
                    want_high: Some(None),
                    ..FIX
                },
                Fix {
                    value: "3000",
                    unit: Some("/uL"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        // ---- round 5: the unit identity of a value and of each bound (CodeRabbit round 5)
        FixpointCase {
            // the value is sent with a display the parser cannot read and a UCUM code it can: the
            // code is the unit, so bounds in mg/dL judge it
            label: "fhir_display_unit_with_ucum_code",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{
                    "low": {"value": 70, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
                    "high": {"value": 100, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
                }]),
                effective: None,
                value: "120",
                unit: Some("milligram per decilitre"),
                code: Some("mg/dL"),
                interpretation: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: Some(|row| {
                (row.ref_high != Some(rust_decimal::Decimal::from(100)))
                    .then(|| format!("ucum-coded bounds: ref_high {:?}", row.ref_high))
            }),
            fixes: [
                Fix {
                    value: "90",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "6",
                    unit: Some("mmol/L"),
                    want_flag: Some(None),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // M1: printed "m/uL" is read as display synonym 10*6/uL on both value and range basis
            label: "printed_m_per_ul_rbc_above_range",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "4.2 - 5.4",
                value: "6.0",
                unit: Some("m/uL"),
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: Some(|row| {
                if row.basis().and_then(|b| b.unit.as_deref()) != Some("10*6/uL") {
                    return Some(format!("expected 10*6/uL printed basis, got {:?}", row.basis()));
                }
                None
            }),
            fixes: [
                Fix {
                    value: "4.8",
                    unit: Some("m/uL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "3.5",
                    unit: Some("m/uL"),
                    want_flag: Some(Some("L")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // the two endpoints are on two scales: no numeric bound is read, the range text with
            // its explicit mg/dL unit judges
            label: "fhir_endpoints_on_two_scales",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{
                    "low": {"value": 3.9, "unit": "mmol/L"},
                    "high": {"value": 100, "unit": "mg/dL"},
                    "text": "70 - 100 mg/dL",
                }]),
                effective: None,
                value: "120",
                unit: Some("mg/dL"),
                code: None,
                interpretation: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: Some(|row| {
                if row.ref_low.is_some() || row.ref_high.is_some() {
                    return Some(format!(
                        "conflicting endpoints stored bounds: {:?}..{:?}",
                        row.ref_low, row.ref_high
                    ));
                }
                None
            }),
            fixes: [
                Fix {
                    value: "90",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "50",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("L")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // M5: two endpoints on incompatible scales whose range text has NO unit against a
            // mmol/L value: do not fall back to the value unit (mark basis inactive -> no flag)
            label: "fhir_endpoints_on_two_scales_unitless_text_inactive",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{
                    "low": {"value": 70, "unit": "mg/dL"},
                    "high": {"value": 5.6, "unit": "mmol/L"},
                    "text": "70 - 100",
                }]),
                effective: None,
                value: "5",
                unit: Some("mmol/L"),
                code: None,
                interpretation: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(None),
            born: None,
            check: Some(|row| {
                if row.ref_low.is_some() || row.ref_high.is_some() {
                    return Some(format!(
                        "conflicting endpoints stored bounds: {:?}..{:?}",
                        row.ref_low, row.ref_high
                    ));
                }
                if !row.basis().is_some_and(|b| b.inactive) {
                    return Some(format!("expected inactive basis, got {:?}", row.basis()));
                }
                None
            }),
            fixes: [
                Fix {
                    value: "5.1",
                    unit: Some("mmol/L"),
                    want_flag: Some(None),
                    ..FIX
                },
                Fix {
                    value: "4.5",
                    unit: Some("mmol/L"),
                    want_flag: Some(None),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // two endpoints on incompatible scales whose range text names mg/dL against a mmol/L
            // value: stays off-scale and preserves the received flag rather than judging 5 as L
            label: "fhir_endpoints_on_two_scales_text_unit_off_scale",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{
                    "low": {"value": 70, "unit": "mg/dL"},
                    "high": {"value": 5.6, "unit": "mmol/L"},
                    "text": "70 - 100 mg/dL",
                }]),
                effective: None,
                value: "5",
                unit: Some("mmol/L"),
                code: None,
                interpretation: Some("N"),
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: Some(|row| {
                if row.ref_low.is_some() || row.ref_high.is_some() {
                    return Some(format!(
                        "conflicting endpoints stored bounds: {:?}..{:?}",
                        row.ref_low, row.ref_high
                    ));
                }
                if row.basis().and_then(|b| b.unit.as_deref()) != Some("mg/dL") {
                    return Some(format!("expected mg/dL text-unit basis, got {:?}", row.basis()));
                }
                None
            }),
            fixes: [
                Fix {
                    value: "5.1",
                    unit: Some("mmol/L"),
                    // every writer drops the flag printed beside the old value, MCP too (#370)
                    want_flag: Some(None),
                    want_high: Some(None),
                    ..FIX
                },
                Fix {
                    value: "120",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        // ---- round 5: typed review edits (Gemini recheck 3, CodeRabbit round 5)
        FixpointCase {
            // a reviewer names only the UCUM code: it is the row's unit, never overwritten
            label: "queue_ucum_only_edit",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "70 - 100",
                value: "120",
                unit: None,
            },
            via: Via::Queue(json!({"unit_ucum": "mg/dL"})),
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: Some(|row| {
                (row.unit_ucum.as_deref() != Some("mg/dL") || row.printed_unit.as_deref() != Some("mg/dL")).then(|| {
                    format!(
                        "ucum-only edit: unit_ucum {:?}, printed_unit {:?}",
                        row.unit_ucum, row.printed_unit
                    )
                })
            }),
            fixes: [
                Fix {
                    value: "90",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "6",
                    unit: Some("mmol/L"),
                    want_flag: Some(None),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a reviewer corrects the printed range on the queue: 55 against 70 - 100 is L, never
            // the H of the range it replaced (Gemini recheck 3)
            label: "queue_printed_range_edit",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "< 50",
                value: "55",
                unit: None,
            },
            via: Via::Queue(json!({"printed_ref_range": "70 - 100"})),
            at: AT18,
            seed_flag: Some(Some("L")),
            born: None,
            check: Some(|row| {
                (row.ref_low != Some(rust_decimal::Decimal::from(70))
                    || row.ref_high != Some(rust_decimal::Decimal::from(100)))
                .then(|| format!("edited range: bounds {:?} - {:?}", row.ref_low, row.ref_high))
            }),
            fixes: [
                Fix {
                    value: "120",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("N")),
                    want_high: Some(Some(100)),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            label: "amended_printed_range_edit",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "< 50",
                value: "55",
                unit: None,
            },
            via: Via::Amended(json!({"printed_ref_range": "70 - 100"})),
            at: AT18,
            seed_flag: Some(Some("L")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "120",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("N")),
                    want_high: Some(Some(100)),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a reviewer reads the unit off the report: the range printed beside it is in that unit
            label: "amended_unit_only_edit",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "70 - 100",
                value: "120",
                unit: None,
            },
            via: Via::Amended(json!({"printed_unit": "mg/dL"})),
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: Some(|row| {
                (row.basis().and_then(|b| b.unit.as_deref()) != Some("mg/dL"))
                    .then(|| format!("unit-only edit: basis {:?}", row.basis()))
            }),
            fixes: [
                Fix {
                    value: "6",
                    unit: Some("mmol/L"),
                    want_flag: Some(None),
                    ..FIX
                },
                Fix {
                    value: "90",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // an exact result moved to another offset at the same instant keeps the reviewer's offset
            // (CodeRabbit round 5)
            label: "queue_offset_only_edit",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{"text": "Children: <40; Adults: <80"}]),
                effective: Some("2026-12-07T12:00:00+00:00"),
                value: "50",
                unit: None,
                code: None,
                interpretation: None,
            },
            via: Via::Queue(json!({"effective_at": "2026-12-07T13:00:00+01:00"})),
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: Some(|row| {
                (row.precision() != ownhealth_core::observations::EffectivePrecision::Exact
                    || row.effective_offset_minutes != Some(60))
                .then(|| {
                    format!(
                        "offset-only edit: precision {}, offset {:?}",
                        row.effective_precision, row.effective_offset_minutes
                    )
                })
            }),
            fixes: [
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "50",
                    unit: None,
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // the range basis is not an edit a reviewer can make: 400, then the row as it came
            label: "queue_ref_basis_refused",
            sex: "female",
            seed: adult_band(),
            via: Via::QueueRefused(json!({"ref_basis": {"source": "typed", "unit": "mg/dL", "lang": "es"}})),
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "70",
                    unit: None,
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            label: "amended_internal_columns_refused",
            sex: "female",
            seed: adult_band(),
            via: Via::AmendedRefused(json!({"ref_basis": null, "interpretation": "H", "ref_applies": {}})),
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "70",
                    unit: None,
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        // ---- round 5: ages in months (CodeRabbit round 5)
        FixpointCase {
            // nine months old: the 6 - 12 month range applies, never the 0 - 6 month one
            label: "fhir_age_bands_in_months",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([
                    {"high": {"value": 40}, "age": {"high": {"value": 6, "unit": "mo", "system": "http://unitsofmeasure.org", "code": "mo"}}},
                    {"high": {"value": 80}, "age": {
                        "low": {"value": 6, "unit": "mo", "system": "http://unitsofmeasure.org", "code": "mo"},
                        "high": {"value": 12, "unit": "mo", "system": "http://unitsofmeasure.org", "code": "mo"},
                    }},
                ]),
                effective: None,
                value: "60",
                unit: None,
                code: None,
                interpretation: None,
            },
            via: Via::Commit,
            at: "2026-10-01T12:00:00+00:00",
            seed_flag: Some(Some("N")),
            born: Some("2026-01-01"),
            check: Some(|row| {
                (row.ref_high != Some(rust_decimal::Decimal::from(80)))
                    .then(|| format!("months band: ref_high {:?}", row.ref_high))
            }),
            fixes: [
                Fix {
                    value: "85",
                    unit: None,
                    want_flag: Some(Some("H")),
                    want_high: Some(Some(80)),
                    ..FIX
                },
                Fix {
                    value: "60",
                    unit: None,
                    want_flag: Some(Some("N")),
                    want_high: Some(Some(80)),
                    ..FIX
                },
            ],
        },
        // ---- round 5: more writers, regional language tags, titres and comparators (Gemini recheck 3)
        FixpointCase {
            label: "fhir_regional_language_tag",
            sex: "female",
            seed: spanish_fhir(Some("es-419")),
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "1001",
                    unit: Some("/uL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "3000",
                    unit: Some("/uL"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            label: "printed_regional_language_tag",
            sex: "female",
            seed: Seed::Printed {
                lang: "es-ES",
                range: "Niños: <1234; Adultos: <2.234",
                value: "1000",
                unit: Some("/uL"),
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "3000",
                    unit: Some("/uL"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "1000",
                    unit: None,
                    ..FIX
                },
            ],
        },
        FixpointCase {
            label: "printed_titre",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "< 1:40",
                value: "1:80",
                unit: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: None,
            born: None,
            check: None,
            // the MCP tools take no titre (`bad_input`), so the titre corrections are typed by hand
            fixes: [
                Fix {
                    fixer: Some(Fixer::Structured),
                    value: "1:20",
                    unit: None,
                    ..FIX
                },
                Fix {
                    fixer: Some(Fixer::Http),
                    value: "1:160",
                    unit: None,
                    ..FIX
                },
            ],
        },
        FixpointCase {
            label: "printed_comparator_value",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "< 10",
                value: "<5",
                unit: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: ">20",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "<5",
                    unit: None,
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            label: "mcp_proposal_accept",
            sex: "female",
            seed: Seed::McpProposal {
                range: "70 - 100",
                value: "120",
                unit: Some("mg/dL"),
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "90",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "6",
                    unit: Some("mmol/L"),
                    want_flag: Some(None),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            label: "mcp_fresh_add",
            sex: "female",
            seed: Seed::McpAdd {
                value: "120",
                unit: Some("mg/dL"),
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: None,
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "90",
                    unit: Some("mg/dL"),
                    ..FIX
                },
                Fix {
                    value: "6",
                    unit: Some("mmol/L"),
                    ..FIX
                },
            ],
        },
        // ---- round 6: exact ages, results dated before birth, legacy rows, derived FHIR (Gemini recheck 4)
        FixpointCase {
            // day 28 of life: `0–28 d` and `>= 29 d` meet exactly at day 28
            label: "fhir_neonatal_day_28",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([
                    {"high": {"value": 10}, "age": {"high": {"value": 28, "unit": "d", "system": "http://unitsofmeasure.org", "code": "d"}}},
                    {"high": {"value": 20}, "age": {"low": {"value": 29, "unit": "d", "system": "http://unitsofmeasure.org", "code": "d"}}},
                ]),
                effective: None,
                value: "15",
                unit: None,
                code: None,
                interpretation: None,
            },
            via: Via::Commit,
            at: "2026-02-28T12:00:00+00:00",
            seed_flag: Some(Some("H")),
            born: Some("2026-01-31"),
            check: Some(|row| {
                (row.ref_high != Some(rust_decimal::Decimal::from(10)))
                    .then(|| format!("day 28: ref_high {:?}", row.ref_high))
            }),
            fixes: [
                Fix {
                    value: "8",
                    unit: None,
                    want_flag: Some(Some("N")),
                    want_high: Some(Some(10)),
                    ..FIX
                },
                Fix {
                    value: "15",
                    unit: None,
                    want_flag: Some(Some("H")),
                    want_high: Some(Some(10)),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // day 14 of life against a band given in weeks: `<= 2 wk` holds on day 14
            label: "fhir_neonatal_weeks",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([
                    {"high": {"value": 10}, "age": {"high": {"value": 2, "unit": "wk", "system": "http://unitsofmeasure.org", "code": "wk"}}},
                    {"high": {"value": 20}, "age": {"low": {"value": 15, "unit": "d", "system": "http://unitsofmeasure.org", "code": "d"}}},
                ]),
                effective: None,
                value: "15",
                unit: None,
                code: None,
                interpretation: None,
            },
            via: Via::Commit,
            at: "2026-01-15T12:00:00+00:00",
            seed_flag: Some(Some("H")),
            born: Some("2026-01-01"),
            check: Some(|row| {
                (row.ref_high != Some(rust_decimal::Decimal::from(10)))
                    .then(|| format!("day 14: ref_high {:?}", row.ref_high))
            }),
            fixes: [
                Fix {
                    value: "8",
                    unit: None,
                    want_flag: Some(Some("N")),
                    want_high: Some(Some(10)),
                    ..FIX
                },
                Fix {
                    value: "15",
                    unit: None,
                    want_flag: Some(Some("H")),
                    want_high: Some(Some(10)),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // the birth date is after the result's date: the age is unknown, so no age band applies
            label: "printed_result_before_birth",
            sex: "female",
            seed: adult_band(),
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(None),
            born: Some("2027-01-01"),
            check: Some(|row| {
                (row.ref_high.is_some() || row.ref_low.is_some())
                    .then(|| format!("before birth: bounds {:?} - {:?}", row.ref_low, row.ref_high))
            }),
            fixes: [
                Fix {
                    value: "55",
                    unit: None,
                    want_flag: Some(None),
                    want_high: Some(None),
                    ..FIX
                },
                Fix {
                    value: "30",
                    unit: None,
                    want_flag: Some(None),
                    want_high: Some(None),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // stored before migration 1803 (no basis), sent with a display unit that is not its UCUM
            // code: rederive reads its unit as every writer does and keeps its flag
            label: "fhir_legacy_display_unit_with_ucum_code",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{
                    "low": {"value": 70, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
                    "high": {"value": 100, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
                }]),
                effective: None,
                value: "120",
                unit: Some("milligram per decilitre"),
                code: Some("mg/dL"),
                interpretation: None,
            },
            via: Via::Legacy,
            at: AT18,
            seed_flag: Some(Some("H")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "90",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
                Fix {
                    value: "120",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // a FHIR candidate sent with its own flag, accepted with an edited range: the stored
            // resource carries the flag the row is judged with, not the one received
            label: "fhir_queue_range_edit_with_received_flag",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{"text": "Children: <40; Adults: <80"}]),
                effective: None,
                value: "50",
                unit: None,
                code: None,
                interpretation: Some("H"),
            },
            via: Via::Queue(json!({"printed_ref_range": "70 - 100"})),
            at: AT18,
            seed_flag: Some(Some("L")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "120",
                    unit: None,
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "90",
                    unit: None,
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // received bounds sent with no unit stay unitless when the value is corrected to a unit
            label: "fhir_unitless_bounds_unit_correction",
            sex: "female",
            seed: Seed::Fhir {
                references: json!([{"low": {"value": 0.6}, "high": {"value": 1.2}}]),
                effective: None,
                value: "0.9",
                unit: None,
                code: None,
                interpretation: None,
            },
            via: Via::Commit,
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: None,
            fixes: [
                Fix {
                    value: "0.9",
                    unit: Some("mg/dL"),
                    ..FIX
                },
                Fix {
                    value: "1.5",
                    unit: Some("mg/dL"),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // queue unit correction on a row seeded with a misread unit: the printed range beside
            // the value is in the corrected unit and is re-read, not converted from the misread unit
            label: "queue_unit_correction_rereads_printed_range",
            sex: "female",
            seed: Seed::PrintedNamed {
                name: "Glucose",
                lang: "en",
                range: "3.9 - 6.1",
                value: "5.1",
                unit: Some("mg/dL"),
            },
            via: Via::Queue(json!({"unit_ucum": "mmol/L"})),
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: Some(|row| {
                let lo = rust_decimal::Decimal::new(39, 1);
                let hi = rust_decimal::Decimal::new(61, 1);
                (row.ref_low != Some(lo)
                    || row.ref_high != Some(hi)
                    || row.basis().and_then(|b| b.unit.as_deref()) != Some("mmol/L"))
                .then(|| {
                    format!(
                        "queue unit correction: bounds {:?} - {:?}, basis {:?}",
                        row.ref_low,
                        row.ref_high,
                        row.basis()
                    )
                })
            }),
            fixes: [
                Fix {
                    value: "6.5",
                    unit: Some("mmol/L"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "5.1",
                    unit: Some("mmol/L"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // amended report unit correction on a row seeded with a misread unit: same re-read rule
            label: "amended_unit_correction_rereads_printed_range",
            sex: "female",
            seed: Seed::PrintedNamed {
                name: "Glucose",
                lang: "en",
                range: "3.9 - 6.1",
                value: "5.1",
                unit: Some("mg/dL"),
            },
            via: Via::Amended(json!({"printed_unit": "mmol/L", "unit_ucum": "mmol/L"})),
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: Some(|row| {
                let lo = rust_decimal::Decimal::new(39, 1);
                let hi = rust_decimal::Decimal::new(61, 1);
                (row.ref_low != Some(lo)
                    || row.ref_high != Some(hi)
                    || row.basis().and_then(|b| b.unit.as_deref()) != Some("mmol/L"))
                .then(|| {
                    format!(
                        "amended unit correction: bounds {:?} - {:?}, basis {:?}",
                        row.ref_low,
                        row.ref_high,
                        row.basis()
                    )
                })
            }),
            fixes: [
                Fix {
                    value: "6.5",
                    unit: Some("mmol/L"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "5.1",
                    unit: Some("mmol/L"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
        FixpointCase {
            // queue identity edit on an unmapped analyte stays stable under rederive and keeps its valid printed range
            label: "queue_alias_group_edit_rederive_fixpoint",
            sex: "female",
            seed: Seed::Printed {
                lang: "en",
                range: "70 - 110",
                value: "95",
                unit: Some("mg/dL"),
            },
            via: Via::Queue(json!({"loinc": "2345-7", "alias_group": "glucose"})),
            at: AT18,
            seed_flag: Some(Some("N")),
            born: None,
            check: Some(|row| {
                (row.alias_group != "glucose"
                    || row.loinc.as_deref() != Some("2345-7")
                    || row.ref_low != Some(rust_decimal::Decimal::from(70))
                    || row.ref_high != Some(rust_decimal::Decimal::from(110)))
                .then(|| {
                    format!(
                        "queue identity edit: group {}, loinc {:?}, bounds {:?} - {:?}",
                        row.alias_group, row.loinc, row.ref_low, row.ref_high
                    )
                })
            }),
            fixes: [
                Fix {
                    value: "120",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("H")),
                    ..FIX
                },
                Fix {
                    value: "95",
                    unit: Some("mg/dL"),
                    want_flag: Some(Some("N")),
                    ..FIX
                },
            ],
        },
    ]
}

/// The stored row is the row rederive stores: rederive changes nothing. On a change, what it changed.
async fn fixpoint_failure(a: &App, pid: Uuid, what: &str) -> anyhow::Result<Option<String>> {
    let mut conn = a.rt.pool.acquire().await?;
    let changed = ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?;
    if changed == 0 {
        return Ok(None);
    }
    let diff: Option<Value> = sqlx::query_scalar(
        "select payload->'rows' from review_item where profile_id = $1 and kind = 'rederive_diff' \
         order by created_at desc limit 1",
    )
    .bind(pid)
    .fetch_optional(&mut *conn)
    .await?;
    let changes: Vec<Value> = diff
        .and_then(|d| d.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .map(|r| r["changed"].clone())
        .collect();
    Ok(Some(format!(
        "{what}: rederive changed {changed} row(s): {}",
        Value::Array(changes)
    )))
}

const FIXPOINT_NAME: &str = "Synthetic fixpoint";

impl FixpointCase {
    fn printed_name(&self) -> &'static str {
        match &self.seed {
            Seed::PrintedNamed { name, .. } => name,
            _ => FIXPOINT_NAME,
        }
    }
}

async fn fixpoint_row(a: &App, pid: Uuid, name: &str) -> anyhow::Result<ownhealth_core::observations::Observation> {
    Ok(sqlx::query_as(
        "select * from observation where profile_id = $1 and printed_name = $2 \
         and superseded_at is null and status = 'current'",
    )
    .bind(pid)
    .bind(name)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// Accept review item `item` the way `via` says: with its edits, or after its refused edits are
/// answered 400 (an internal column, or a key a reviewer cannot set), with none.
async fn fixpoint_accept(a: &App, item: Uuid, via: &Via, what: &str) -> R {
    let path = format!("/review/{item}/accept");
    let edits = match via {
        Via::Commit | Via::Legacy => json!({}),
        Via::Queue(e) | Via::Amended(e) => e.clone(),
        Via::QueueRefused(refused) | Via::AmendedRefused(refused) => {
            let (s, out) = post(a, "alex", &path, json!({"edits": refused})).await?;
            anyhow::ensure!(
                s == StatusCode::BAD_REQUEST && out["detail"]["code"] == "bad_request",
                "{what}: refused edits answered {s}: {out}"
            );
            json!({})
        }
    };
    let (s, out) = post(a, "alex", &path, json!({"edits": edits})).await?;
    anyhow::ensure!(s == StatusCode::OK, "{what}: {out}");
    Ok(())
}

async fn fixpoint_seed(a: &App, token: &str, pid: Uuid, tc: &FixpointCase) -> anyhow::Result<()> {
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::review::{ReviewItemIn, RouteFact, create_item, route_fact};

    let at = chrono::DateTime::parse_from_rfc3339(tc.at)?;
    let mut conn = a.rt.pool.acquire().await?;
    let document = |language: Option<&'static str>, mime: &'static str| {
        let pool = a.rt.pool.clone();
        let household = a.family.household_id;
        async move {
            let id: Uuid = sqlx::query_scalar(
                "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, language) \
                 values ($1, $2, $3, 'synthetic', $4, 10, $5) returning id",
            )
            .bind(household)
            .bind(pid)
            .bind(Uuid::new_v4().as_bytes().repeat(2))
            .bind(mime)
            .bind(language)
            .fetch_one(&pool)
            .await?;
            anyhow::Ok(id)
        }
    };
    match &tc.seed {
        Seed::Printed {
            lang,
            range,
            value,
            unit,
        }
        | Seed::PrintedNamed {
            lang,
            range,
            value,
            unit,
            ..
        } => {
            let doc = document(Some(lang), "application/pdf").await?;
            let normalized = ownhealth_normalize::normalize_pdf_row(
                &mut conn,
                &ownhealth_normalize::RowIn {
                    profile_id: pid,
                    printed_name: tc.printed_name(),
                    printed_value: value,
                    printed_unit: *unit,
                    printed_range: Some(range),
                    printed_flag: None,
                    timing: EffectiveTiming::unspecified(at),
                    lang,
                    specimen: None,
                    provider: None,
                    loinc: None,
                    method: None,
                    document_id: Some(doc),
                },
            )
            .await?;
            let mut obs = normalized.observation;
            obs.document_id = Some(doc);
            obs.report_key = Some(format!("synthetic-{doc}"));
            let src = SrcIn {
                profile_id: Some(pid),
                document_id: Some(doc),
                page_no: Some(1),
                bbox: Some([0.0, 0.0, 1.0, 1.0]),
                ..SrcIn::new("document_region")
            };
            match &tc.via {
                Via::Commit | Via::Legacy => {
                    commit_observation(&mut conn, &obs, &SrcRef::New(src), CommitOptions::new("auto")).await?;
                }
                Via::Queue(_) | Via::QueueRefused(_) => {
                    let routed = route_fact(
                        &mut conn,
                        RouteFact {
                            threshold: 2.0,
                            ..RouteFact::new(
                                &obs,
                                ownhealth_core::observations::EffectivePrecision::Unspecified,
                                &src,
                                &normalized.checks,
                                1.0,
                                "template_text",
                                "matched",
                            )
                        },
                    )
                    .await?;
                    let item = routed.review_item_id.ok_or_else(|| anyhow::anyhow!("not queued"))?;
                    fixpoint_accept(a, item, &tc.via, "queued accept").await?;
                }
                Via::Amended(_) | Via::AmendedRefused(_) => {
                    let old =
                        commit_observation(&mut conn, &obs, &SrcRef::New(src.clone()), CommitOptions::new("auto"))
                            .await?;
                    let item = create_item(
                        &mut conn,
                        &ReviewItemIn {
                            kind: "amended_report".into(),
                            household_id: Some(a.family.household_id),
                            profile_id: Some(pid),
                            payload: json!({
                                "observation": serde_json::to_value(&obs)?,
                                "src": serde_json::to_value(&src)?,
                                "checks": [],
                                "old_observation_id": old.id.to_string(),
                                "provisional": false,
                            }),
                            reasons: vec!["amended_value".into()],
                            document_id: obs.document_id,
                            observation_id: Some(old.id),
                            ..ReviewItemIn::default()
                        },
                    )
                    .await?;
                    fixpoint_accept(a, item, &tc.via, "amended accept").await?;
                }
            }
        }
        Seed::Received { .. } | Seed::Fhir { .. } => {
            let (language, references, effective, value, unit, code, interpretation) = match &tc.seed {
                Seed::Received {
                    language,
                    range,
                    low,
                    high,
                    value,
                    unit,
                } => {
                    let mut reference = json!({});
                    if let Some(t) = range {
                        reference["text"] = json!(t);
                    }
                    if let Some(l) = low {
                        reference["low"] = json!({"value": l});
                    }
                    if let Some(h) = high {
                        reference["high"] = json!({"value": h});
                    }
                    (*language, json!([reference]), tc.at, value, unit, &None, &None)
                }
                Seed::Fhir {
                    references,
                    effective,
                    value,
                    unit,
                    code,
                    interpretation,
                } => (
                    None,
                    references.clone(),
                    effective.unwrap_or(tc.at),
                    value,
                    unit,
                    code,
                    interpretation,
                ),
                _ => unreachable!("a FHIR seed"),
            };
            let profile = ownhealth_core::access::get_profile(&mut conn, pid)
                .await?
                .ok_or_else(|| anyhow::anyhow!("profile"))?;
            let mut resource = json!({
                "resourceType": "Observation", "id": "synthetic-fixpoint", "status": "final",
                "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                           "code": "laboratory"}]}],
                "code": {"text": FIXPOINT_NAME},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": effective,
                "referenceRange": references,
            });
            match value.parse::<f64>() {
                Ok(v) => {
                    let mut q = json!({"value": v});
                    if let Some(u) = unit {
                        q["unit"] = json!(u);
                    }
                    if let Some(c) = code {
                        q["system"] = json!("http://unitsofmeasure.org");
                        q["code"] = json!(c);
                    }
                    resource["valueQuantity"] = q;
                }
                Err(_) => resource["valueString"] = json!(value),
            }
            if let Some(l) = language {
                resource["language"] = json!(l);
            }
            if let Some(i) = interpretation {
                resource["interpretation"] = json!([{"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/v3-ObservationInterpretation", "code": i,
                }]}]);
            }
            let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [
                {"resource": {"resourceType": "Patient", "id": "alex-rivera", "name": [{"text": profile.display_name}],
                              "birthDate": tc.born.unwrap_or("2008-12-07")}},
                {"resource": resource},
            ]});
            let doc = document(None, "application/fhir+json").await?;
            let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
            // an import takes its review-order locks inside a transaction
            let mut tx = sqlx::Connection::begin(&mut *conn).await?;
            ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, "synthetic-fixpoint", "FHIR")
                .await?;
            tx.commit().await?;
            let queued: Option<Uuid> = sqlx::query_scalar(
                "select id from review_item where profile_id = $1 and status = 'open' and kind = 'candidate_row'",
            )
            .bind(pid)
            .fetch_optional(&a.rt.pool)
            .await?;
            match (queued, &tc.via) {
                (Some(item), via) => fixpoint_accept(a, item, via, "fhir accept").await?,
                (None, Via::Commit | Via::Legacy) => {}
                (None, _) => anyhow::bail!("the FHIR seed was not queued, so its edits never applied"),
            }
        }
        Seed::McpProposal { range, value, unit } => {
            use ownhealth_core::review::{ReviewItemIn, create_item};
            let item = create_item(
                &mut conn,
                &ReviewItemIn {
                    household_id: Some(a.family.household_id),
                    profile_id: Some(pid),
                    kind: "agent_proposal".into(),
                    payload: json!({
                        "kind": "observations",
                        "payload": {},
                        "rows": [{"input": {"page": 1}, "observation": {
                            "profile_id": pid, "printed_name": FIXPOINT_NAME, "printed_value": value,
                            "value_num": value, "printed_unit": unit, "printed_ref_range": range,
                            "alias_group": "synthetic", "derivation_version": "synthetic", "effective_at": tc.at,
                        }}],
                    }),
                    ..Default::default()
                },
            )
            .await?;
            fixpoint_accept(a, item, &tc.via, "mcp proposal accept").await?;
        }
        Seed::McpAdd { value, unit } => {
            let queued = mcp_tool(
                a,
                token,
                "propose_change",
                json!({
                    "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "add",
                    "fields": {"name": FIXPOINT_NAME, "value": value, "unit": unit, "category": "lab",
                               "timing": {"effective_at": tc.at}},
                }),
            )
            .await?;
            let proposal = queued["data"]["proposal_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
            fixpoint_accept(a, proposal.parse()?, &tc.via, "mcp add accept").await?;
        }
        Seed::Typed { range, value, unit } => {
            let mut body = json!({"name": FIXPOINT_NAME, "value": value, "effective_at": tc.at, "ref_text": range});
            if let Some(u) = unit {
                body["unit"] = json!(u);
            }
            let (s, out) = post(a, "alex", "/profiles/alex/manual-observations", body).await?;
            anyhow::ensure!(s == StatusCode::CREATED, "typed seed: {out}");
        }
    }
    if matches!(tc.via, Via::Legacy) {
        // the row as a writer before migration 1803 stored it: no basis, and the resource it was
        // sent with stored as its `fhir` (from 1804 that copy is `source_fhir`). Rows are immutable,
        // so the test bypasses the trigger to plant it.
        let mut tx = a.rt.pool.begin().await?;
        sqlx::query("set local session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "update observation set ref_basis = null where profile_id = $1 and printed_name = $2 \
             and superseded_at is null and status = 'current'",
        )
        .bind(pid)
        .bind(FIXPOINT_NAME)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "do $$ begin \
               if exists (select 1 from information_schema.columns \
                          where table_name = 'observation' and column_name = 'source_fhir') then \
                 execute 'update observation set fhir = source_fhir, source_fhir = null \
                          where printed_name = ''Synthetic fixpoint'' and superseded_at is null \
                          and status = ''current'' and source_fhir is not null'; \
               end if; \
             end $$",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

/// The stored resource is the one its row derives (`fhir::rederived_observation`), so the parts a
/// reader takes the row's judgment from say what the row says: its interpretation, and no unit on
/// the endpoints of a range whose basis has none.
async fn fixpoint_fhir_failure(
    a: &App,
    row: &ownhealth_core::observations::Observation,
) -> anyhow::Result<Option<String>> {
    // the stored resource is the one its row derives: every judged part built from the columns, on
    // the part of the resource its import reference names; a resource the check cannot read fails
    let import_ref: Option<String> = sqlx::query_scalar("select import_ref from src where id = $1")
        .bind(&row.src_id)
        .fetch_one(&a.rt.pool)
        .await?;
    Ok(fhir_fixpoint_failure(row, import_ref.as_deref()))
}

fn fhir_fixpoint_failure(row: &ownhealth_core::observations::Observation, import_ref: Option<&str>) -> Option<String> {
    let derived = match ownhealth_core::fhir::rederived_observation(row, import_ref) {
        Ok(derived) => derived,
        Err(why) => return Some(format!("stored fhir {} cannot be rederived: {why}", row.fhir)),
    };
    if derived != row.fhir {
        return Some(format!("stored fhir {} is not the row's {derived}", row.fhir));
    }
    let flag = row.fhir["interpretation"][0]["coding"][0]["code"].as_str();
    if flag != row.interpretation.as_deref() {
        return Some(format!("fhir interpretation {flag:?}, row {:?}", row.interpretation));
    }
    if row.basis().is_some_and(|b| b.unit.is_none()) {
        let range = &row.fhir["referenceRange"][0];
        if range["low"].get("unit").is_some() || range["high"].get("unit").is_some() {
            return Some(format!("unitless bounds exported with a unit: {range}"));
        }
    }
    None
}

async fn fixpoint_fix(a: &App, token: &str, pid: Uuid, uid: Uuid, name: &str, fixer: Fixer, fix: &Fix) -> R {
    use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation_with_warnings};
    let old = fixpoint_row(a, pid, name).await?;
    let at = match fix.at {
        Some(at) => chrono::DateTime::parse_from_rfc3339(at)?,
        None => old.preserved_effective_at(),
    };
    match fixer {
        Fixer::Http => {
            let mut body =
                json!({"name": name, "value": fix.value, "effective_at": at.to_rfc3339(), "corrects": old.id});
            if let Some(u) = fix.unit {
                body["unit"] = json!(u);
            }
            if let Some(h) = fix.ref_high {
                body["ref_high"] = json!(h.to_string());
            }
            let (s, out) = post(a, "alex", "/profiles/alex/manual-observations", body).await?;
            anyhow::ensure!(s == StatusCode::CREATED, "http: {out}");
        }
        Fixer::Structured => {
            let mut conn = a.rt.pool.acquire().await?;
            add_manual_observation_with_warnings(
                &mut conn,
                &ManualObservation {
                    profile_id: pid,
                    user_id: uid,
                    name,
                    value: fix.value,
                    unit: fix.unit,
                    effective_at: at,
                    category: None,
                    loinc: None,
                    value_code: None,
                    note: None,
                    corrects: Some(old.id),
                    reason: Some("typo"),
                },
            )
            .await?;
        }
        Fixer::Mcp => {
            let listed = mcp_tool(
                a,
                token,
                "list_records",
                json!({"profile": "alex", "kind": "observation", "id": old.id}),
            )
            .await?;
            let mut fields = json!({"value": fix.value, "unit": fix.unit});
            if fix.at.is_some() {
                fields["timing"] = json!({"effective_at": at.to_rfc3339()});
            }
            let queued = mcp_tool(
                a,
                token,
                "propose_change",
                json!({
                    "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
                    "target": {"id": old.id, "version": listed["data"]["records"][0]["version"]},
                    "reason": "Synthetic correction", "fields": fields,
                }),
            )
            .await?;
            let proposal = queued["data"]["proposal_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
            let (s, out) = post(a, "alex", &format!("/review/{proposal}/accept"), json!({})).await?;
            anyhow::ensure!(s == StatusCode::OK, "mcp accept: {out}");
        }
    }
    Ok(())
}

/// Every writer stores a lab row exactly as rederive would store it: after each step of every case
/// (seed, correct, correct), rederive changes nothing. The cases cross received, typed and printed
/// bounds, inverted bounds, number and text, a unit kept, cleared, changed and restored (also with a
/// value on another scale), an age boundary, a sex change, the same date, Spanish and English range
/// text, and FHIR with and without a resource language. Seeds go through the PDF normalizer, FHIR
/// import, hand entry, the review queue with edits and an amended report; corrections through hand
/// entry over HTTP, the structured writer and the MCP tools.
#[tokio::test]
async fn every_writer_stores_the_row_rederive_would_store() -> R {
    use ownhealth_auth::tokens::{TokenIn, create_token};
    use ownhealth_core::access::all_scopes;

    ownhealth_ingest_structured::register_judge();
    ownhealth_ingest_pdf::register();
    // the accept handler of agent proposals
    ownhealth_mcp::register();
    let mut failures: Vec<String> = Vec::new();
    for tc in fixpoint_cases() {
        for fixer in [Fixer::Http, Fixer::Structured, Fixer::Mcp] {
            let what = format!("{} {fixer:?}", tc.label);
            let a = app().await?;
            let pid = a.family.profile("alex");
            let uid = a.family.user("alex");
            sqlx::query("update profile set birth_date = $3::date, sex_at_birth = $2 where id = $1")
                .bind(pid)
                .bind(tc.sex)
                .bind(tc.born.unwrap_or("2008-12-07"))
                .execute(&a.rt.pool)
                .await?;
            let token = {
                let mut c = a.rt.pool.acquire().await?;
                create_token(
                    &mut c,
                    &TokenIn {
                        user_id: uid,
                        label: "Claude Code · test",
                        profile_ids: vec![pid],
                        scopes: all_scopes().into_iter().collect(),
                        default_profile: None,
                        days: 90,
                        identity_mode: "full",
                        lang: "en",
                        units: "si",
                    },
                )
                .await?
                .plaintext
            };
            if let Err(e) = fixpoint_seed(&a, &token, pid, &tc).await {
                failures.push(format!("{what} seed: {e:#}"));
                continue;
            }
            let row = fixpoint_row(&a, pid, tc.printed_name()).await?;
            if let Some(check) = tc.check {
                failures.extend(check(&row).map(|f| format!("{what} seed: {f}")));
            }
            if let Some(flag) = tc.seed_flag
                && row.interpretation.as_deref() != flag
            {
                failures.push(format!("{what} seed: flag {:?}, want {flag:?}", row.interpretation));
            }
            if row.basis().is_none() && !matches!(tc.via, Via::Legacy) {
                failures.push(format!("{what} seed: no stored basis"));
            }
            // a row stored before migration 1804 keeps the resource it was stored with until a
            // writer stores it again
            if !matches!(tc.via, Via::Legacy) {
                failures.extend(
                    fixpoint_fhir_failure(&a, &row)
                        .await?
                        .map(|f| format!("{what} seed: {f}")),
                );
            }
            failures.extend(fixpoint_failure(&a, pid, &format!("{what} seed")).await?);
            for (n, fix) in tc.fixes.iter().enumerate() {
                if let Some(sex) = fix.sex {
                    sqlx::query("update profile set sex_at_birth = $2 where id = $1")
                        .bind(pid)
                        .bind(sex)
                        .execute(&a.rt.pool)
                        .await?;
                }
                let actual_fixer = fix.fixer.unwrap_or(fixer);
                if let Err(e) = fixpoint_fix(&a, &token, pid, uid, tc.printed_name(), actual_fixer, fix).await {
                    failures.push(format!("{what} fix {n}: {e:#}"));
                    break;
                }
                let row = fixpoint_row(&a, pid, tc.printed_name()).await?;
                if let Some(flag) = fix.want_flag
                    && row.interpretation.as_deref() != flag
                {
                    failures.push(format!("{what} fix {n}: flag {:?}, want {flag:?}", row.interpretation));
                }
                if let Some(high) = fix.want_high
                    && row.ref_high != high.map(rust_decimal::Decimal::from)
                {
                    failures.push(format!("{what} fix {n}: ref_high {:?}, want {high:?}", row.ref_high));
                }
                if row.basis().is_none() {
                    failures.push(format!("{what} fix {n}: no stored basis"));
                }
                failures.extend(
                    fixpoint_fhir_failure(&a, &row)
                        .await?
                        .map(|f| format!("{what} fix {n}: {f}")),
                );
                failures.extend(fixpoint_failure(&a, pid, &format!("{what} fix {n}")).await?);
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
    Ok(())
}

/// A synthetic document of the `alex` profile, in `language`.
async fn synthetic_doc(a: &App, language: &str, mime: &str) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, language) \
         values ($1, $2, $3, 'synthetic', $4, 10, $5) returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .bind(Uuid::new_v4().as_bytes().repeat(2))
    .bind(mime)
    .bind(language)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// The current row the review item `item` committed, and the open candidate it came from.
async fn current_by_name(a: &App, name: &str) -> anyhow::Result<ownhealth_core::observations::Observation> {
    Ok(sqlx::query_as(
        "select * from observation where profile_id = $1 and printed_name = $2 \
         and superseded_at is null and status = 'current'",
    )
    .bind(a.family.profile("alex"))
    .bind(name)
    .fetch_one(&a.rt.pool)
    .await?)
}

#[tokio::test]
async fn an_edited_fhir_flag_is_exported_as_the_flag_the_row_stores() -> R {
    // CodeRabbit round 4: a FHIR candidate whose flag a reviewer tried to edit to H; the judge
    // stores N (15 against 10-20), and the resource the export reads says N too (round 6: the
    // stored resource is built from the row)
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let profile = ownhealth_core::access::get_profile(&mut conn, pid)
        .await?
        .ok_or_else(|| anyhow::anyhow!("profile"))?;
    let name = "Synthetic export flag";
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"resource": {"resourceType": "Patient", "id": "p", "name": [{"text": profile.display_name}]}},
        {"resource": {
            "resourceType": "Observation", "id": "export-flag", "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                       "code": "laboratory"}]}],
            "code": {"text": name}, "subject": {"reference": "Patient/p"},
            "effectiveDateTime": "2026-03-01T12:00:00+00:00",
            "valueQuantity": {"value": 15},
            "referenceRange": [{"low": {"value": 10}, "high": {"value": 20}}],
        }},
    ]});
    let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
    // an import takes its review-order locks inside a transaction
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, "synthetic-export", "FHIR").await?;
    tx.commit().await?;
    let item: Uuid = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and status = 'open' and kind = 'candidate_row'",
    )
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?;
    // the flag is the judge's: an edit of it is refused (round 5, typed edits), and the row is
    // accepted as it came
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item}/accept"),
        json!({"edits": {"interpretation": "H"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{out}");
    assert_eq!(out["detail"]["code"], "bad_request", "{out}");
    let (s, out) = post(&a, "alex", &format!("/review/{item}/accept"), json!({"edits": {}})).await?;
    assert_eq!(s, StatusCode::OK, "{out}");
    let row = current_by_name(&a, name).await?;
    assert_eq!(row.interpretation.as_deref(), Some("N"), "the judged flag");
    let codes: Vec<&str> = row.fhir["interpretation"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|cc| cc["coding"].as_array().into_iter().flatten())
        .filter_map(|c| c["code"].as_str())
        .collect();
    // the stored resource says the row's flag, never the refused H; the resource as sent keeps no flag
    assert_eq!(codes, ["N"], "the exported resource says the row's flag: {}", row.fhir);
    assert!(
        row.source_resource().get("interpretation").is_none(),
        "the resource as sent: {}",
        row.source_resource()
    );
    Ok(())
}

#[tokio::test]
async fn a_fhir_value_sent_with_a_ucum_code_draws_its_bounds() -> R {
    // CodeRabbit round 5: a value sent as "nanogram per millilitre" with the UCUM code ng/mL is in
    // ng/mL, so its ng/mL bounds are drawn on the trend, never dropped as another scale
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let profile = ownhealth_core::access::get_profile(&mut conn, pid)
        .await?
        .ok_or_else(|| anyhow::anyhow!("profile"))?;
    let name = "Synthetic coded ferritin";
    let ucum = "http://unitsofmeasure.org";
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"resource": {"resourceType": "Patient", "id": "p", "name": [{"text": profile.display_name}]}},
        {"resource": {
            "resourceType": "Observation", "id": "coded-unit", "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                       "code": "laboratory"}]}],
            "code": {"text": name}, "subject": {"reference": "Patient/p"},
            "effectiveDateTime": "2026-03-01T12:00:00+00:00",
            "valueQuantity": {"value": 300, "unit": "nanogram per millilitre", "system": ucum, "code": "ng/mL"},
            "referenceRange": [{"low": {"value": 15, "unit": "ng/mL", "system": ucum, "code": "ng/mL"},
                                "high": {"value": 150, "unit": "ng/mL", "system": ucum, "code": "ng/mL"}}],
        }},
    ]});
    let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
    // an import takes its review-order locks inside a transaction
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, "synthetic-coded", "FHIR").await?;
    tx.commit().await?;
    let queued: Option<Uuid> = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and status = 'open' and kind = 'candidate_row'",
    )
    .bind(pid)
    .fetch_optional(&a.rt.pool)
    .await?;
    if let Some(item) = queued {
        let (s, out) = post(&a, "alex", &format!("/review/{item}/accept"), json!({"edits": {}})).await?;
        assert_eq!(s, StatusCode::OK, "{out}");
    }
    let row = current_by_name(&a, name).await?;
    assert_eq!(row.interpretation.as_deref(), Some("H"), "300 against 15 - 150 ng/mL");
    let (s, t) = get(
        &a,
        "alex",
        &format!("/profiles/alex/trend?code={}&window=all", row.alias_group),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{t}");
    let point = &t["points"][0];
    assert_eq!(
        (point["ref_low"].as_f64(), point["ref_high"].as_f64()),
        (Some(15.0), Some(150.0)),
        "{t}"
    );
    Ok(())
}

#[tokio::test]
async fn an_amended_value_edit_stores_the_derived_layer_rederive_stores() -> R {
    // CodeRabbit round 4: an amended glucose accepted with 125 instead of 95 stores the canonical
    // value of 125, so rederive finds nothing to change
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_structured::register_judge();
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?;
    let doc = synthetic_doc(&a, "en", "application/pdf").await?;
    let at = chrono::DateTime::parse_from_rfc3339("2026-03-01T12:00:00+00:00")?;
    let normalized = ownhealth_normalize::normalize_pdf_row(
        &mut conn,
        &ownhealth_normalize::RowIn {
            profile_id: pid,
            printed_name: "Glucose",
            printed_value: "95",
            printed_unit: Some("mg/dL"),
            printed_range: Some("70 - 110"),
            printed_flag: None,
            timing: EffectiveTiming::unspecified(at),
            lang: "en",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: Some(doc),
        },
    )
    .await?;
    let mut obs = normalized.observation;
    obs.document_id = Some(doc);
    obs.report_key = Some(format!("synthetic-{doc}"));
    let src = SrcIn {
        profile_id: Some(pid),
        document_id: Some(doc),
        page_no: Some(1),
        bbox: Some([0.0, 0.0, 1.0, 1.0]),
        ..SrcIn::new("document_region")
    };
    let old = commit_observation(&mut conn, &obs, &SrcRef::New(src.clone()), CommitOptions::new("auto")).await?;
    let before: Option<rust_decimal::Decimal> =
        sqlx::query_scalar("select value_canonical from observation where id = $1")
            .bind(old.id)
            .fetch_one(&a.rt.pool)
            .await?;
    assert!(before.is_some(), "glucose in mg/dL has a canonical value");
    let item = create_item(
        &mut conn,
        &ReviewItemIn {
            kind: "amended_report".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(pid),
            payload: json!({
                "observation": serde_json::to_value(&obs)?,
                "src": serde_json::to_value(&src)?,
                "checks": [],
                "old_observation_id": old.id.to_string(),
                "provisional": false,
            }),
            reasons: vec!["amended_value".into()],
            document_id: Some(doc),
            observation_id: Some(old.id),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item}/accept"),
        json!({"edits": {"value_num": "125", "printed_value": "125"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "{out}");
    let (value, canonical, flag): (
        Option<rust_decimal::Decimal>,
        Option<rust_decimal::Decimal>,
        Option<String>,
    ) = sqlx::query_as(
        "select value_num, value_canonical, interpretation from observation \
             where supersedes = $1 and superseded_at is null",
    )
    .bind(old.id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(value, Some(rust_decimal::Decimal::from(125)));
    assert_eq!(flag.as_deref(), Some("H"));
    assert_ne!(canonical, before, "the canonical value follows the accepted value");
    assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_correction_warns_on_a_range_derive_cannot_judge() -> R {
    // CodeRabbit round 4: correcting a titre whose printed range is a positive titre cutoff saves,
    // and warns that the cutoff needs review
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation_with_warnings};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let doc = synthetic_doc(&a, "es", "application/pdf").await?;
    let at = chrono::DateTime::parse_from_rfc3339("2026-03-01T12:00:00+00:00")?;
    let name = "Synthetic titre cutoff";
    let normalized = ownhealth_normalize::normalize_pdf_row(
        &mut conn,
        &ownhealth_normalize::RowIn {
            profile_id: pid,
            printed_name: name,
            printed_value: "1/80",
            printed_unit: None,
            printed_range: Some("Positivo 1/320"),
            printed_flag: None,
            timing: EffectiveTiming::unspecified(at),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: Some(doc),
        },
    )
    .await?;
    let mut obs = normalized.observation;
    obs.document_id = Some(doc);
    let src = SrcIn {
        profile_id: Some(pid),
        document_id: Some(doc),
        page_no: Some(1),
        bbox: Some([0.0, 0.0, 1.0, 1.0]),
        ..SrcIn::new("document_region")
    };
    let old = commit_observation(&mut conn, &obs, &SrcRef::New(src), CommitOptions::new("auto")).await?;
    let previous = current_by_name(&a, name).await?;
    assert_eq!(previous.id, old.id);
    let out = add_manual_observation_with_warnings(
        &mut conn,
        &ManualObservation {
            profile_id: pid,
            user_id: a.family.user("alex"),
            name,
            value: "1/160",
            unit: None,
            effective_at: at,
            category: None,
            loinc: None,
            value_code: None,
            note: None,
            corrects: Some(old.id),
            reason: Some("typo"),
        },
    )
    .await?;
    assert!(
        out.warnings.iter().any(|w| w.reason.as_deref() == Some("range_parse")),
        "{:?}",
        out.warnings
    );
    Ok(())
}

#[tokio::test]
async fn the_stored_basis_must_name_its_source_and_language() -> R {
    // CodeRabbit round 4: a basis missing `lang` or `source` is refused by the column check. Rows
    // are immutable, so the check is copied onto a scratch table and tried there.
    let a = app().await?;
    let mut conn = a.rt.pool.acquire().await?;
    let def: String = sqlx::query_scalar(
        "select pg_get_constraintdef(oid) from pg_constraint \
         where conrelid = 'observation'::regclass and contype = 'c' and pg_get_constraintdef(oid) like '%ref_basis%'",
    )
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create temp table basis_check (ref_basis jsonb, constraint basis {def})"
    )))
    .execute(&mut *conn)
    .await?;
    let insert = |v: Option<Value>| sqlx::query("insert into basis_check (ref_basis) values ($1)").bind(v);
    for bad in [
        json!({"source": "printed"}),
        json!({"lang": "en"}),
        json!({"source": "printed", "lang": 1}),
    ] {
        let r = insert(Some(bad.clone())).execute(&mut *conn).await;
        assert!(r.is_err(), "{bad} was accepted");
    }
    // the positive controls: a complete basis and a legacy null are stored
    insert(Some(json!({"source": "printed", "lang": "en"})))
        .execute(&mut *conn)
        .await?;
    insert(Some(json!({"source": "received", "unit": "/uL", "lang": "es"})))
        .execute(&mut *conn)
        .await?;
    insert(None).execute(&mut *conn).await?;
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

#[tokio::test]
async fn queue_accept_refuses_analyte_edits_that_derived_layer_would_override() -> R {
    use ownhealth_core::observations::{EffectivePrecision, EffectiveTiming};
    use ownhealth_core::provenance::SrcIn;
    use ownhealth_core::review::{RouteFact, route_fact};

    let a = app().await?;
    let pid = a.family.profile("alex");
    let at = chrono::DateTime::parse_from_rfc3339(AT18)?;
    let mut conn = a.rt.pool.acquire().await?;
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, language) \
         values ($1, $2, $3, 'synthetic', 'application/pdf', 10, 'en') returning id",
    )
    .bind(a.family.household_id)
    .bind(pid)
    .bind(Uuid::new_v4().as_bytes().repeat(2))
    .fetch_one(&mut *conn)
    .await?;
    let normalized = ownhealth_normalize::normalize_pdf_row(
        &mut conn,
        &ownhealth_normalize::RowIn {
            profile_id: pid,
            printed_name: "Glucose",
            printed_value: "92",
            printed_unit: Some("mg/dL"),
            printed_range: Some("70 - 110"),
            printed_flag: None,
            timing: EffectiveTiming::unspecified(at),
            lang: "en",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: Some(doc),
        },
    )
    .await?;
    let mut obs = normalized.observation;
    obs.document_id = Some(doc);
    obs.report_key = Some(format!("synthetic-{doc}"));
    let src = SrcIn {
        profile_id: Some(pid),
        document_id: Some(doc),
        page_no: Some(1),
        bbox: Some([0.0, 0.0, 1.0, 1.0]),
        ..SrcIn::new("document_region")
    };
    let routed = route_fact(
        &mut conn,
        RouteFact {
            threshold: 2.0,
            ..RouteFact::new(
                &obs,
                EffectivePrecision::Unspecified,
                &src,
                &normalized.checks,
                1.0,
                "template_text",
                "matched",
            )
        },
    )
    .await?;
    let item = routed.review_item_id.ok_or_else(|| anyhow::anyhow!("not queued"))?;
    drop(conn);

    for (edits, field) in [
        (json!({"alias_group": "ldl_c"}), "alias_group"),
        (json!({"loinc": "13457-7"}), "loinc"),
        (json!({"loinc": "13457-7", "alias_group": "glucose"}), "loinc"),
    ] {
        let (status, body) = post(&a, "alex", &format!("/review/{item}/accept"), json!({"edits": edits})).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{edits}: {body}");
        assert!(
            body.to_string().contains(field),
            "expected refusal naming {field} for {edits}, got {body}"
        );
    }

    let status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(status, "open");
    let count: i64 = sqlx::query_scalar("select count(*) from observation where document_id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

/// Unitless groups (INR, urine pH) store canonical UCUM codes (`{INR}`, `[pH]`) even when the
/// report printed no unit: their unitless reference ranges must still judge on commit, in the
/// rules engine, and across `rederive` without creating spurious superseding rows.
#[tokio::test]
async fn inr_and_ph_without_printed_unit_judge_and_survive_rederive() -> R {
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let pid = a.family.profile("alex");
    let at = chrono::DateTime::parse_from_rfc3339(AT18)?;
    let mut conn = a.rt.pool.acquire().await?;

    for (name, value, range, want_flag) in [("INR", "1.5", "0.8 - 1.2", "H"), ("Urine pH", "8.5", "5.0 - 8.0", "H")] {
        let normalized = ownhealth_normalize::normalize_pdf_row(
            &mut conn,
            &ownhealth_normalize::RowIn {
                profile_id: pid,
                printed_name: name,
                printed_value: value,
                printed_unit: None,
                printed_range: Some(range),
                printed_flag: None,
                timing: EffectiveTiming::unspecified(at),
                lang: "en",
                specimen: None,
                provider: None,
                loinc: None,
                method: None,
                document_id: None,
            },
        )
        .await?;
        let obs = normalized.observation;
        assert_eq!(obs.printed_unit, None, "{name}");
        assert_eq!(obs.interpretation.as_deref(), Some(want_flag), "{name}");
        let src = SrcIn {
            profile_id: Some(pid),
            ..SrcIn::new("manual")
        };
        commit_observation(&mut conn, &obs, &SrcRef::New(src), CommitOptions::new("auto")).await?;
    }

    let changed = ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?;
    assert_eq!(changed, 0, "rederive must not supersede unitless INR/pH rows");

    // M4: export -> import round trip for unitless INR and pH must NOT emit
    // REF_BASIS_UNITLESS_EXTENSION, so re-imported rows keep judging as H.
    let exported_rows: Vec<ownhealth_core::observations::Observation> = sqlx::query_as(
        "select * from observation where profile_id = $1 and superseded_at is null order by printed_name",
    )
    .bind(pid)
    .fetch_all(&mut *conn)
    .await?;
    assert_eq!(exported_rows.len(), 2);
    let mut entries = vec![json!({
        "resource": {
            "resourceType": "Patient",
            "id": "alex-rivera",
            "name": [{"text": "Alex Rivera"}],
            "birthDate": "2008-12-07",
        }
    })];
    for row in &exported_rows {
        let mut r = row.fhir.clone();
        assert!(
            r["referenceRange"][0].get("extension").is_none(),
            "unitless {} must not emit REF_BASIS_UNITLESS_EXTENSION: {r}",
            row.printed_name
        );
        r["subject"] = json!({"reference": "Patient/alex-rivera"});
        r["id"] = json!(format!("rt-{}", row.id));
        entries.push(json!({"resource": r}));
    }
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": entries});
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
    let profile = ownhealth_core::access::get_profile(&mut conn, pid)
        .await?
        .ok_or_else(|| anyhow::anyhow!("profile"))?;
    let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, "inr-ph-rt", "FHIR").await?;
    tx.commit().await?;
    // Accept any queued candidate rows from the re-import, then verify both kept H and exact bounds.
    let open_items: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and status = 'open' and kind = 'candidate_row'",
    )
    .bind(pid)
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);
    for item in open_items {
        let (s, out) = post(&a, "alex", &format!("/review/{item}/accept"), json!({})).await?;
        assert_eq!(s, StatusCode::OK, "re-import accept: {out}");
    }
    type RtRow = (
        Uuid,
        String,
        String,
        Option<String>,
        Option<rust_decimal::Decimal>,
        Option<rust_decimal::Decimal>,
    );
    let rt_rows: Vec<RtRow> = sqlx::query_as(
        "select id, printed_name, alias_group, interpretation, ref_low, ref_high
         from observation where document_id = $1 and superseded_at is null order by printed_name",
    )
    .bind(doc)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(rt_rows.len(), 2, "expected 2 re-imported rows: {rt_rows:?}");
    for ((rt_id, name, group, flag, rt_low, rt_high), orig) in rt_rows.iter().zip(&exported_rows) {
        assert_eq!(flag.as_deref(), Some("H"), "round-trip flag for {name}");
        assert_eq!(*rt_low, orig.ref_low, "round-trip ref_low for {name}");
        assert_eq!(*rt_high, orig.ref_high, "round-trip ref_high for {name}");
        let (status, trend) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}&window=all")).await?;
        assert_eq!(status, StatusCode::OK, "{name}: {trend}");
        let pts = trend["points"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("points: {trend}"))?;
        let rt_id_s = rt_id.to_string();
        let rt_pt = pts
            .iter()
            .find(|p| p["id"].as_str() == Some(rt_id_s.as_str()))
            .ok_or_else(|| anyhow::anyhow!("re-imported point {rt_id} missing from trend for {name}: {trend}"))?;
        assert_eq!(rt_pt["flag"], "H", "trend flag for re-imported {name}: {rt_pt}");
        assert!(
            rt_pt["ref_high"].is_number(),
            "trend ref_high for re-imported {name}: {rt_pt}"
        );
    }
    Ok(())
}

async fn mcp_token(a: &App, pid: Uuid, uid: Uuid) -> anyhow::Result<String> {
    let mut c = a.rt.pool.acquire().await?;
    Ok(ownhealth_auth::tokens::create_token(
        &mut c,
        &ownhealth_auth::tokens::TokenIn {
            user_id: uid,
            label: "Claude Code · test",
            profile_ids: vec![pid],
            scopes: ownhealth_core::access::all_scopes().into_iter().collect(),
            default_profile: None,
            days: 90,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .plaintext)
}

/// Opus M2: through `propose` (kind=observations):
/// - if a household alias remaps a queued row before acceptance, accepting returns 409 Conflict;
/// - when unchanged, accepting succeeds with `keep_identity: false` (not pinned forever), so later
///   alias-table fixes reach both previously-mapped and previously-unmapped rows on `rederive`.
#[tokio::test]
async fn mcp_proposal_refuses_remapped_analyte_with_409_and_allows_rederive() -> R {
    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;
    let doc_id = synthetic_doc(&a, "es", "application/pdf").await?;

    // Seed a household alias mapping "Synthetic chemistry R6" -> glucose before proposing.
    {
        let mut conn = a.rt.pool.acquire().await?;
        sqlx::query(
            "insert into analyte_alias (household_id, alias, alias_norm, lang, alias_group, loinc, added_by)
             values ($1, 'Synthetic chemistry R6', 'synthetic chemistry r6', null, 'glucose', '2345-7', $2)",
        )
        .bind(a.family.household_id)
        .bind(uid)
        .execute(&mut *conn)
        .await?;
    }

    let propose_rows = |rows: Value| {
        let a = &a;
        let token = &token;
        async move {
            let proposed = mcp_tool(
                a,
                token,
                "propose",
                json!({
                    "profile": "alex",
                    "kind": "observations",
                    "based_on": [doc_id],
                    "payload": {
                        "doc_id": doc_id,
                        "rows": rows
                    }
                }),
            )
            .await?;
            let _prop_id = proposed["data"]["proposal_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("proposal_id: {proposed}"))?;
            let item_id: Uuid = sqlx::query_scalar(
                "select id from review_item where profile_id = $1 and kind = 'agent_proposal' and status = 'open' order by created_at desc limit 1",
            )
            .bind(pid)
            .fetch_one(&a.rt.pool)
            .await?;
            Ok::<Uuid, anyhow::Error>(item_id)
        }
    };

    // 1. Propose a mapped row, then remap the household alias before acceptance -> 409 Conflict.
    let stale_item = propose_rows(json!([{
        "name": "Synthetic chemistry R6",
        "value": 95,
        "unit": "mg/dL",
        "range": "70 - 110",
        "date": "2026-09-14",
        "page": 1
    }]))
    .await?;
    {
        let mut conn = a.rt.pool.acquire().await?;
        sqlx::query(
            "update analyte_alias set alias_group = 'total_cholesterol', loinc = '2093-3'
             where household_id = $1 and alias_norm = 'synthetic chemistry r6'",
        )
        .bind(a.family.household_id)
        .execute(&mut *conn)
        .await?;
    }
    let (s, out) = post(&a, "alex", &format!("/review/{stale_item}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::CONFLICT, "remapped proposal must return 409: {out}");

    // 2. Refresh the proposal (now mapped to total_cholesterol) + an unmapped row -> 200 OK,
    //    neither row pins `keep_identity`, so a later alias update reaches both on `rederive`.
    let fresh_item = propose_rows(json!([
        {
            "name": "Ferritina Sintetica R5",
            "value": 45,
            "unit": "ng/mL",
            "range": "15 - 150",
            "date": "2026-09-14",
            "page": 1
        },
        {
            "name": "Synthetic chemistry R6",
            "value": 95,
            "unit": "mg/dL",
            "range": "70 - 110",
            "date": "2026-09-14",
            "page": 1
        }
    ]))
    .await?;
    let (s, out) = post(&a, "alex", &format!("/review/{fresh_item}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "fresh proposal accept: {out}");

    let mapped_at_propose = fixpoint_row(&a, pid, "Synthetic chemistry R6").await?;
    assert_eq!(mapped_at_propose.alias_group, "total_cholesterol");
    assert_eq!(mapped_at_propose.loinc.as_deref(), Some("2093-3"));
    assert!(
        !mapped_at_propose.basis().is_some_and(|b| b.keep_identity),
        "mapped MCP proposal must not pin keep_identity forever"
    );

    let unmapped_row = fixpoint_row(&a, pid, "Ferritina Sintetica R5").await?;
    assert_eq!(unmapped_row.alias_group, "ferritina_sintetica_r5");
    assert_eq!(unmapped_row.loinc, None);
    assert!(!unmapped_row.basis().is_some_and(|b| b.keep_identity));

    let mut conn = a.rt.pool.acquire().await?;
    sqlx::query(
        "insert into analyte_alias (household_id, alias, alias_norm, lang, alias_group, loinc, added_by)
         values ($1, 'Ferritina Sintetica R5', 'ferritina sintetica r5', null, 'ferritin', '2276-4', $2)",
    )
    .bind(a.family.household_id)
    .bind(uid)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "update analyte_alias set alias_group = 'glucose', loinc = '2345-7'
         where household_id = $1 and alias_norm = 'synthetic chemistry r6'",
    )
    .bind(a.family.household_id)
    .execute(&mut *conn)
    .await?;
    let changed = ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?;
    assert!(changed >= 2, "rederive must update both proposal rows");
    drop(conn);
    let mapped_row = fixpoint_row(&a, pid, "Ferritina Sintetica R5").await?;
    assert_eq!(mapped_row.alias_group, "ferritin");
    assert_eq!(mapped_row.loinc.as_deref(), Some("2276-4"));
    let updated_mapped = fixpoint_row(&a, pid, "Synthetic chemistry R6").await?;
    assert_eq!(updated_mapped.alias_group, "glucose");
    assert_eq!(updated_mapped.loinc.as_deref(), Some("2345-7"));
    Ok(())
}

/// 4898313859 + Opus m4 (4944598046): a legacy queued FHIR item with no `ref_basis` and no units
/// on value or range refuses a partial bound edit with "cannot be told", accepts typing both
/// bounds, and accepts partial bound edits on a known unitless analyte (INR) or a range carrying
/// `REF_BASIS_UNITLESS_EXTENSION`.
#[tokio::test]
async fn legacy_fhir_partial_bound_edit_refuses_unknown_unit_and_accepts_known_unitless() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;

    let queue_legacy = |name: &str, group: &str, val: &str, lo: i64, hi: i64, id: &str, unitless_ext: bool| {
        let mut rr = json!({"low": {"value": lo}, "high": {"value": hi}});
        if unitless_ext {
            rr["extension"] = json!([{
                "url": ownhealth_core::fhir::local::REF_BASIS_UNITLESS_EXTENSION,
                "valueBoolean": true
            }]);
        }
        json!({
            "observation": {
                "profile_id": pid,
                "category": "laboratory",
                "source_kind": "clinical",
                "printed_name": name,
                "printed_value": val,
                "value_num": val,
                "printed_ref_range": format!("{lo} - {hi}"),
                "ref_low": lo.to_string(),
                "ref_high": hi.to_string(),
                "alias_group": group,
                "derivation_version": "legacy",
                "effective_at": AT18,
                "fhir": {
                    "resourceType": "Observation",
                    "id": id,
                    "status": "final",
                    "code": {"text": name},
                    "valueQuantity": {"value": val.parse::<f64>().expect("numeric test value")},
                    "referenceRange": [rr]
                }
            },
            "src": {"kind": "fhir_import", "profile_id": pid, "import_ref": format!("fhir:Observation/{id}")},
            "effective_precision": "exact",
        })
    };

    let unknown_item = create_item(
        &mut conn,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(pid),
            kind: "candidate_row".into(),
            payload: queue_legacy("Glucose", "glucose", "92", 70, 100, "legacy-unknown-unit", false),
            ..Default::default()
        },
    )
    .await?;
    let unitless_item = create_item(
        &mut conn,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(pid),
            kind: "candidate_row".into(),
            payload: queue_legacy("INR", "inr", "1", 1, 2, "legacy-inr-unitless", false),
            ..Default::default()
        },
    )
    .await?;
    let ext_unitless_item = create_item(
        &mut conn,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(pid),
            kind: "candidate_row".into(),
            payload: queue_legacy("Glucose Ext", "glucose", "92", 70, 100, "legacy-ext-unitless", true),
            ..Default::default()
        },
    )
    .await?;
    drop(conn);

    // 1. Legacy item with unknown source unit: partial bound edit is refused with 422 "cannot be told".
    let (status, body) = post(
        &a,
        "alex",
        &format!("/review/{unknown_item}/accept"),
        json!({"edits": {"ref_high": "110"}}),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "unknown unit partial edit: {body}"
    );
    assert!(
        body.to_string().contains("cannot be told"),
        "expected 'cannot be told' message, got: {body}"
    );

    // 2. Same legacy item: typing both bounds succeeds.
    let (status, body) = post(
        &a,
        "alex",
        &format!("/review/{unknown_item}/accept"),
        json!({"edits": {"ref_low": "70", "ref_high": "110"}}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "both bounds typed: {body}");

    // 3. Known unitless analyte (INR) accepts the partial bound edit.
    let (status, body) = post(
        &a,
        "alex",
        &format!("/review/{unitless_item}/accept"),
        json!({"edits": {"ref_high": "3"}}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "known unitless INR partial edit: {body}");

    // 4. 4944598046: row carrying REF_BASIS_UNITLESS_EXTENSION accepts the partial bound edit.
    let (status, body) = post(
        &a,
        "alex",
        &format!("/review/{ext_unitless_item}/accept"),
        json!({"edits": {"ref_high": "110"}}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "unitless extension partial edit: {body}");
    Ok(())
}

/// CR 4944597917 + m3 nit: conflicting printed_unit + unit_ucum is refused (422); code-only
/// `unit_ucum: "m/uL"` is accepted.
#[tokio::test]
async fn review_unit_ucum_mismatch_refused_and_code_only_accepted() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let unit_item = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(pid),
                kind: "candidate_row".into(),
                payload: json!({
                    "src": serde_json::to_value(ownhealth_core::provenance::SrcIn {
                        profile_id: Some(pid),
                        ..ownhealth_core::provenance::SrcIn::new("manual")
                    })?,
                    "observation": {
                        "profile_id": pid,
                        "printed_name": "Glucose",
                        "printed_value": "92",
                        "value_num": "92",
                        "printed_unit": "mg/dL",
                        "unit_ucum": "mg/dL",
                        "printed_ref_range": "70 - 110",
                        "ref_low": "70",
                        "ref_high": "110",
                        "alias_group": "glucose",
                        "loinc": "2345-7",
                        "derivation_version": "test",
                        "effective_at": AT18,
                    }
                }),
                ..Default::default()
            },
        )
        .await?
    };
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{unit_item}/accept"),
        json!({"edits": {"printed_unit": "mg/dL", "unit_ucum": "mmol/L"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "4944597917 mismatch: {out}");

    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{unit_item}/accept"),
        json!({"edits": {"unit_ucum": "m/uL"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "m3 code-only m/uL edit: {out}");
    Ok(())
}

/// CR 4944597936 + Opus m5: vital-signs rejects mismatched printed_ref_range + bounds, accepts
/// matching bounds, and accepts range text carrying a unit tail (`100 - 130 mmHg`).
#[tokio::test]
async fn vital_signs_typed_bounds_validate_text_and_allow_unit_tail() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let queue_vital = |name: &'static str, range: &'static str, lo: &'static str, hi: &'static str| {
        let a = &a;
        async move {
            let mut conn = a.rt.pool.acquire().await?;
            create_item(
                &mut conn,
                &ReviewItemIn {
                    household_id: Some(a.family.household_id),
                    profile_id: Some(pid),
                    kind: "candidate_row".into(),
                    payload: json!({
                        "src": serde_json::to_value(ownhealth_core::provenance::SrcIn {
                            profile_id: Some(pid),
                            ..ownhealth_core::provenance::SrcIn::new("manual")
                        })?,
                        "observation": {
                            "profile_id": pid,
                            "category": "vital-signs",
                            "printed_name": name,
                            "printed_value": "115",
                            "value_num": "115",
                            "printed_unit": "mmHg",
                            "printed_ref_range": range,
                            "ref_low": lo,
                            "ref_high": hi,
                            "alias_group": "systolic_bp",
                            "derivation_version": "test",
                            "effective_at": AT18,
                        }
                    }),
                    ..Default::default()
                },
            )
            .await
        }
    };

    let vital_item = queue_vital("Heart rate", "55 - 105", "60", "100").await?;
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{vital_item}/accept"),
        json!({"edits": {"printed_ref_range": "50 - 90", "ref_high": "105"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "4944597936 vital mismatch: {out}");

    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{vital_item}/accept"),
        json!({"edits": {"printed_ref_range": "60 - 100", "ref_low": "60", "ref_high": "100"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "non-lab resubmit matching bounds: {out}");

    // Opus m5: vital-sign range text with a unit tail (`100 - 130 mmHg`) resent unchanged with
    // matching typed bounds must succeed, while mismatched bounds still get 422.
    let bp_item = queue_vital("Blood pressure", "100 - 130 mmHg", "90", "130").await?;
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{bp_item}/accept"),
        json!({"edits": {"printed_ref_range": "100 - 130 mmHg", "ref_low": "95", "ref_high": "130"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "unit-tail mismatch: {out}");
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{bp_item}/accept"),
        json!({"edits": {"printed_ref_range": "100 - 130 mmHg", "ref_low": "100", "ref_high": "130"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "Opus m5 unit-tail matching bounds: {out}");
    Ok(())
}

/// Helper: import a FHIR bundle containing `entries` for Alex and accept all queued candidate rows.
async fn import_and_accept_fhir(a: &App, pid: Uuid, tag: &str, entries: Vec<Value>) -> R {
    let mut all_entries = vec![json!({
        "resource": {
            "resourceType": "Patient",
            "id": "alex-rivera",
            "name": [{"text": "Alex Rivera"}],
            "birthDate": "2008-12-07"
        }
    })];
    all_entries.extend(entries);
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": all_entries
    });
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
    let mut conn = a.rt.pool.acquire().await?;
    let profile = ownhealth_core::access::get_profile(&mut conn, pid)
        .await?
        .ok_or_else(|| anyhow::anyhow!("profile"))?;
    let doc = synthetic_doc(a, "en", "application/fhir+json").await?;
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, tag, "FHIR").await?;
    tx.commit().await?;
    drop(conn);
    let open_items: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and status = 'open' and kind = 'candidate_row'",
    )
    .bind(pid)
    .fetch_all(&a.rt.pool)
    .await?;
    for item in open_items {
        let (s, out) = post(a, "alex", &format!("/review/{item}/accept"), json!({})).await?;
        assert_eq!(s, StatusCode::OK, "{tag} accept: {out}");
    }
    Ok(())
}

/// Coverage: a `mg/dL` value with an explicitly unitless range (`REF_BASIS_UNITLESS_EXTENSION`)
/// stays unflagged.
#[tokio::test]
async fn mgdl_value_with_explicit_unitless_range_is_unflagged() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    import_and_accept_fhir(
        &a,
        pid,
        "r7-unitless-range",
        vec![json!({
            "resource": {
                "resourceType": "Observation",
                "id": "mgdl-unitless-range-no-flag",
                "status": "final",
                "category": [{"coding": [{"code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}], "text": "Mgdl Unitless Range"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": AT18,
                "valueQuantity": {
                    "value": 120,
                    "unit": "mg/dL",
                    "system": "http://unitsofmeasure.org",
                    "code": "mg/dL"
                },
                "referenceRange": [{
                    "low": {"value": 70},
                    "high": {"value": 100},
                    "text": "70 - 100",
                    "extension": [{"url": ownhealth_core::fhir::local::REF_BASIS_UNITLESS_EXTENSION, "valueBoolean": true}]
                }]
            }
        })],
    )
    .await?;
    let row = fixpoint_row(&a, pid, "Mgdl Unitless Range").await?;
    assert_eq!(row.interpretation, None);
    Ok(())
}

/// CR 4944597959 + 4944598020: FHIR UCUM `mg/dL` with unreadable display `"mg per deciliter"`
/// keeps `mg/dL` and flag `H` across HTTP correction, MCP correction, and `rederive`.
#[tokio::test]
async fn fhir_unreadable_display_ucum_survives_two_corrections_and_rederive() -> R {
    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;

    import_and_accept_fhir(
        &a,
        pid,
        "r7-unreadable-display",
        vec![json!({
            "resource": {
                "resourceType": "Observation",
                "id": "unreadable-display-ucum",
                "status": "final",
                "category": [{"coding": [{"code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}], "text": "Unreadable Display Glucose"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": AT18,
                "valueQuantity": {
                    "value": 120,
                    "unit": "mg per deciliter",
                    "system": "http://unitsofmeasure.org",
                    "code": "mg/dL"
                },
                "referenceRange": [{
                    "low": {"value": 70, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
                    "high": {"value": 100, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"}
                }]
            }
        })],
    )
    .await?;

    let orig = fixpoint_row(&a, pid, "Unreadable Display Glucose").await?;
    assert_eq!(orig.interpretation.as_deref(), Some("H"));
    assert_eq!(orig.unit_ucum.as_deref(), Some("mg/dL"));

    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Unreadable Display Glucose",
            "value": "125",
            "unit": "mg per deciliter",
            "effective_at": AT18,
            "corrects": orig.id,
            "reason": "1st correction via HTTP"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "4944597959 HTTP fix: {out}");
    let after_http = fixpoint_row(&a, pid, "Unreadable Display Glucose").await?;
    assert_eq!(after_http.interpretation.as_deref(), Some("H"));
    assert_eq!(after_http.unit_ucum.as_deref(), Some("mg/dL"));

    let listed = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": after_http.id}),
    )
    .await?;
    let queued = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": after_http.id, "version": listed["data"]["records"][0]["version"]},
            "reason": "2nd correction via MCP",
            "fields": {"value": "130"}
        }),
    )
    .await?;
    let prop_id = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{prop_id}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "4944598020 MCP 2nd fix: {out}");
    let after_mcp = fixpoint_row(&a, pid, "Unreadable Display Glucose").await?;
    assert_eq!(after_mcp.interpretation.as_deref(), Some("H"));
    assert_eq!(after_mcp.unit_ucum.as_deref(), Some("mg/dL"));

    let mut conn = a.rt.pool.acquire().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    Ok(())
}

/// Lead Rule A + M3 (4950292144 / 4944598007 / 4944598020): two consecutive note-only corrections
/// plus `rederive` on a FHIR `m/uL` RBC row with NO reference range keep `unit_ucum = "m/uL"`,
/// and on a `mg/dL` row with a bound keep `H`.
#[tokio::test]
async fn fhir_m_per_ul_no_range_survives_two_note_only_corrections_and_rederive() -> R {
    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;

    import_and_accept_fhir(
        &a,
        pid,
        "r7-m-per-ul-no-range",
        vec![
            json!({
                "resource": {
                    "resourceType": "Observation",
                    "id": "rbc-m-per-ul-no-range",
                    "status": "final",
                    "category": [{"coding": [{"code": "laboratory"}]}],
                    "code": {"coding": [{"system": "http://loinc.org", "code": "789-8"}], "text": "RBC No Range"},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": AT18,
                    "valueQuantity": {
                        "value": 4.5,
                        "unit": "m/uL",
                        "system": "http://unitsofmeasure.org",
                        "code": "m/uL"
                    }
                }
            }),
            json!({
                "resource": {
                    "resourceType": "Observation",
                    "id": "glucose-mgdl-with-bound",
                    "status": "final",
                    "category": [{"coding": [{"code": "laboratory"}]}],
                    "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}], "text": "Glucose Bound H"},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": AT18,
                    "valueQuantity": {
                        "value": 120,
                        "unit": "mg/dL",
                        "system": "http://unitsofmeasure.org",
                        "code": "mg/dL"
                    },
                    "referenceRange": [{
                        "low": {"value": 70, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
                        "high": {"value": 100, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"}
                    }]
                }
            }),
        ],
    )
    .await?;

    // RBC row with NO reference range: 2 consecutive note-only corrections (HTTP + MCP,
    // measurement unchanged) + rederive keep `unit_ucum = "m/uL"`.
    let rbc0 = fixpoint_row(&a, pid, "RBC No Range").await?;
    assert_eq!(rbc0.unit_ucum.as_deref(), Some("m/uL"));
    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "RBC No Range",
            "value": "4.5",
            "unit": "m/uL",
            "effective_at": AT18,
            "corrects": rbc0.id,
            "reason": "1st note-only correction",
            "note": "1st RBC note"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "1st note-only HTTP fix: {out}");
    let rbc1 = fixpoint_row(&a, pid, "RBC No Range").await?;
    assert_eq!(rbc1.value_num, rbc0.value_num);
    assert_eq!(rbc1.unit_ucum.as_deref(), Some("m/uL"));

    let listed = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": rbc1.id}),
    )
    .await?;
    let queued = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": rbc1.id, "version": listed["data"]["records"][0]["version"]},
            "reason": "2nd note-only correction",
            "fields": {
                "note": "2nd RBC note",
                "note_id": listed["data"]["records"][0]["fields"]["note_id"]
            }
        }),
    )
    .await?;
    let prop_id = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{prop_id}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "2nd MCP fix: {out}");
    let rbc2 = fixpoint_row(&a, pid, "RBC No Range").await?;
    assert_eq!(rbc2.value_num, rbc0.value_num);
    assert_eq!(rbc2.unit_ucum.as_deref(), Some("m/uL"));

    // Glucose row with bound: 2 consecutive note-only corrections (HTTP + MCP, measurement
    // unchanged) + rederive keep `H`.
    let g0 = fixpoint_row(&a, pid, "Glucose Bound H").await?;
    assert_eq!(g0.interpretation.as_deref(), Some("H"));
    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Glucose Bound H",
            "value": "120",
            "unit": "mg/dL",
            "effective_at": AT18,
            "corrects": g0.id,
            "reason": "1st note-only",
            "note": "1st glucose note"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "glucose 1st fix: {out}");
    let g1 = fixpoint_row(&a, pid, "Glucose Bound H").await?;
    assert_eq!(g1.value_num, g0.value_num);
    assert_eq!(g1.interpretation.as_deref(), Some("H"));

    let g_listed = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": g1.id}),
    )
    .await?;
    let g_queued = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": g1.id, "version": g_listed["data"]["records"][0]["version"]},
            "reason": "2nd note-only",
            "fields": {
                "note": "2nd glucose note",
                "note_id": g_listed["data"]["records"][0]["fields"]["note_id"]
            }
        }),
    )
    .await?;
    let g_prop_id = g_queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("glucose proposal: {g_queued}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{g_prop_id}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "glucose 2nd MCP fix: {out}");
    let g2 = fixpoint_row(&a, pid, "Glucose Bound H").await?;
    assert_eq!(g2.value_num, g0.value_num);
    assert_eq!(g2.interpretation.as_deref(), Some("H"));

    let mut conn = a.rt.pool.acquire().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    drop(conn);
    let rbc_final = fixpoint_row(&a, pid, "RBC No Range").await?;
    assert_eq!(rbc_final.unit_ucum.as_deref(), Some("m/uL"));
    let g_final = fixpoint_row(&a, pid, "Glucose Bound H").await?;
    assert_eq!(g_final.interpretation.as_deref(), Some("H"));
    Ok(())
}

/// Round 9 item D: value-change MCP correction (4.5 -> 4.8) on a FHIR `m/uL` RBC row with no
/// reference range keeps `unit_ucum = "m/uL"` and survives `rederive`.
#[tokio::test]
async fn fhir_m_per_ul_no_range_survives_value_change_mcp_correction_and_rederive() -> R {
    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;

    import_and_accept_fhir(
        &a,
        pid,
        "r9-m-per-ul-val-change",
        vec![json!({
            "resource": {
                "resourceType": "Observation",
                "id": "rbc-m-per-ul-val-change",
                "status": "final",
                "category": [{"coding": [{"code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "789-8"}], "text": "RBC Val Change"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": AT18,
                "valueQuantity": {
                    "value": 4.5,
                    "unit": "m/uL",
                    "system": "http://unitsofmeasure.org",
                    "code": "m/uL"
                }
            }
        })],
    )
    .await?;

    let rbc0 = fixpoint_row(&a, pid, "RBC Val Change").await?;
    assert_eq!(rbc0.unit_ucum.as_deref(), Some("m/uL"));
    let listed = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": rbc0.id}),
    )
    .await?;
    let queued = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": rbc0.id, "version": listed["data"]["records"][0]["version"]},
            "reason": "value-change correction",
            "fields": {"value": "4.8"}
        }),
    )
    .await?;
    let prop_id = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{prop_id}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "value-change MCP fix: {out}");
    let rbc1 = fixpoint_row(&a, pid, "RBC Val Change").await?;
    assert_eq!(rbc1.value_num, Some(rust_decimal::Decimal::new(48, 1)));
    assert_eq!(rbc1.unit_ucum.as_deref(), Some("m/uL"));
    let mut conn = a.rt.pool.acquire().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    drop(conn);
    let rbc_final = fixpoint_row(&a, pid, "RBC Val Change").await?;
    assert_eq!(rbc_final.unit_ucum.as_deref(), Some("m/uL"));
    Ok(())
}

/// CR 4944597905 + Round 8 items 12 & 13: export an evidence-only (inactive) range through the
/// production FHIR exporter, assert no `referenceRange.text` or numeric endpoints leak to older
/// importers, then reimport that exported resource and confirm the inactive range + evidence text
/// survive intact.
#[tokio::test]
async fn inactive_range_stays_inactive_across_fhir_roundtrip() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    import_and_accept_fhir(
        &a,
        pid,
        "r7-inactive-src",
        vec![json!({
            "resource": {
                "resourceType": "Observation",
                "id": "scale-conflict-rt-src",
                "status": "final",
                "category": [{"coding": [{"code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}], "text": "Scale Conflict Src"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": AT18,
                "valueQuantity": {
                    "value": 5,
                    "unit": "mmol/L",
                    "system": "http://unitsofmeasure.org",
                    "code": "mmol/L"
                },
                "referenceRange": [{
                    "low": {"value": 70, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
                    "high": {"value": 5.6, "unit": "mmol/L", "system": "http://unitsofmeasure.org", "code": "mmol/L"},
                    "text": "70 - 100"
                }]
            }
        })],
    )
    .await?;
    let conflict = fixpoint_row(&a, pid, "Scale Conflict Src").await?;
    assert!(conflict.basis().is_some_and(|b| b.inactive));
    assert_eq!(conflict.interpretation, None);

    // Export through the production FHIR exporter (`POST /profiles/alex/export`).
    let req = Request::post("/profiles/alex/export")
        .header(header::COOKIE, cookie(&a, "alex").await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"fmt":"zip"}"#))?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK, "export zip");
    let body = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let entries = ownhealth_auth::testing::unzip(&body)?;
    let ndjson = std::str::from_utf8(&entries["fhir/Observation.ndjson"])?;
    let mut rt_res = ndjson
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .find(|v| v["code"]["text"] == "Scale Conflict Src")
        .ok_or_else(|| anyhow::anyhow!("exported Scale Conflict Src not found in fhir/Observation.ndjson"))?;

    let rr = &rt_res["referenceRange"][0];
    assert!(
        rr.get("text").is_none(),
        "exported evidence-only range must not emit referenceRange.text: {rr}"
    );
    assert!(
        rr.get("low").is_none() && rr.get("high").is_none(),
        "exported evidence-only range must not emit numeric endpoints: {rr}"
    );
    let exts = rr["extension"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected extensions on exported referenceRange: {rr}"))?;
    assert!(
        exts.iter().any(|e| {
            e["url"] == ownhealth_core::fhir::local::REF_BASIS_INACTIVE_EXTENSION && e["valueBoolean"] == json!(true)
        }),
        "exported referenceRange must keep REF_BASIS_INACTIVE_EXTENSION: {rr}"
    );
    assert!(
        exts.iter().any(|e| {
            e["url"] == ownhealth_core::fhir::local::REF_BASIS_INACTIVE_TEXT_EXTENSION
                && e["valueString"] == json!("70 - 100")
        }),
        "exported referenceRange must carry evidence text in REF_BASIS_INACTIVE_TEXT_EXTENSION: {rr}"
    );

    rt_res["subject"] = json!({"reference": "Patient/alex-rivera"});
    rt_res["id"] = json!("scale-conflict-rt");
    rt_res["code"]["text"] = json!("Scale Conflict RT");
    import_and_accept_fhir(&a, pid, "r7-inactive-rt", vec![json!({"resource": rt_res})]).await?;
    let rt_conflict = fixpoint_row(&a, pid, "Scale Conflict RT").await?;
    assert!(
        rt_conflict.basis().is_some_and(|b| b.inactive),
        "4944597905: inactive range must stay inactive after FHIR export->reimport"
    );
    assert_eq!(rt_conflict.printed_ref_range.as_deref(), Some("70 - 100"));
    assert_eq!(rt_conflict.ref_low, None);
    assert_eq!(rt_conflict.ref_high, None);
    assert_eq!(rt_conflict.interpretation, None);
    Ok(())
}

/// O1 (CR 4944597997): renaming a scale-conflict row via MCP correction keeps the range inactive.
#[tokio::test]
async fn scale_conflict_rename_keeps_range_inactive() -> R {
    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;

    import_and_accept_fhir(
        &a,
        pid,
        "r7-o1-rename",
        vec![json!({
            "resource": {
                "resourceType": "Observation",
                "id": "scale-conflict-o1",
                "status": "final",
                "category": [{"coding": [{"code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}], "text": "Scale Conflict O1"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": AT18,
                "valueQuantity": {
                    "value": 5,
                    "unit": "mmol/L",
                    "system": "http://unitsofmeasure.org",
                    "code": "mmol/L"
                },
                "referenceRange": [{
                    "low": {"value": 70, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
                    "high": {"value": 5.6, "unit": "mmol/L", "system": "http://unitsofmeasure.org", "code": "mmol/L"},
                    "text": "70 - 100"
                }]
            }
        })],
    )
    .await?;
    let conflict = fixpoint_row(&a, pid, "Scale Conflict O1").await?;
    let listed = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": conflict.id}),
    )
    .await?;
    let queued = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": conflict.id, "version": listed["data"]["records"][0]["version"]},
            "reason": "O1 rename",
            "fields": {"name": "Scale Conflict O1 Renamed"}
        }),
    )
    .await?;
    let prop_id = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{prop_id}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "O1 rename accept: {out}");
    let renamed_conflict = fixpoint_row(&a, pid, "Scale Conflict O1 Renamed").await?;
    assert!(renamed_conflict.basis().is_some_and(|b| b.inactive));
    assert_eq!(renamed_conflict.interpretation, None);
    Ok(())
}

/// Items 1 (4950292118), 10 (Opus m2), O4, O5, O8:
/// - accent/case/whitespace-only name edit (`"Hemoglobína"` -> `" hemoglobina "`) and range edit
///   preserve `keep_identity`;
/// - clearing `printed_ref_range: null` on a pinned candidate preserves `keep_identity`;
/// - clearing a pinned LOINC (`loinc: null` via MCP) drops `keep_identity` and re-derives.
#[tokio::test]
async fn pinned_identity_survives_accent_fold_range_clear_and_drops_on_loinc_clear() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;

    let queue_pinned = |name: &'static str| {
        let a = &a;
        async move {
            let mut conn = a.rt.pool.acquire().await?;
            create_item(
                &mut conn,
                &ReviewItemIn {
                    household_id: Some(a.family.household_id),
                    profile_id: Some(pid),
                    kind: "candidate_row".into(),
                    payload: json!({
                        "src": serde_json::to_value(ownhealth_core::provenance::SrcIn {
                            profile_id: Some(pid),
                            ..ownhealth_core::provenance::SrcIn::new("manual")
                        })?,
                        "observation": {
                            "profile_id": pid,
                            "printed_name": name,
                            "printed_value": "95",
                            "value_num": "95",
                            "printed_unit": "mg/dL",
                            "printed_ref_range": "70 - 110",
                            "ref_low": "70",
                            "ref_high": "110",
                            "ref_basis": {
                                "source": "printed",
                                "unit": "mg/dL",
                                "lang": "en",
                                "keep_identity": true
                            },
                            "alias_group": "ldl_c",
                            "loinc": "13457-7",
                            "derivation_version": "test",
                            "effective_at": AT18,
                        }
                    }),
                    ..Default::default()
                },
            )
            .await
        }
    };

    // 1. Item 10 (Opus m2) + O5 + O8: accent/case/whitespace-only name edit + range edit keeps pin.
    let item1 = queue_pinned("Hemoglobína").await?;
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item1}/accept"),
        json!({"edits": {"printed_name": " hemoglobina ", "printed_ref_range": "60 - 130"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "Opus m2 + O8 accept: {out}");
    let row1 = fixpoint_row(&a, pid, " hemoglobina ").await?;
    assert_eq!(
        row1.alias_group, "ldl_c",
        "accent-fold name edit must keep pinned alias_group"
    );
    assert!(
        row1.basis().is_some_and(|b| b.keep_identity),
        "accent-fold name edit + range edit must preserve keep_identity"
    );

    // 2. O4: clearing the pinned LOINC via MCP (`loinc: null`) drops `keep_identity` and re-derives.
    let item3 = queue_pinned("Glucose").await?;
    let (s, out) = post(&a, "alex", &format!("/review/{item3}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "item3 accept: {out}");
    let row3 = fixpoint_row(&a, pid, "Glucose").await?;
    let listed = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": row3.id}),
    )
    .await?;
    let queued = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": row3.id, "version": listed["data"]["records"][0]["version"]},
            "reason": "O4 clear pinned LOINC",
            "fields": {"loinc": null}
        }),
    )
    .await?;
    let prop_id = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{prop_id}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "O4 clear loinc accept: {out}");
    let unpinned = fixpoint_row(&a, pid, "Glucose").await?;
    assert!(
        !unpinned.basis().is_some_and(|b| b.keep_identity),
        "O4 clearing pinned LOINC must drop keep_identity"
    );
    assert_eq!(
        unpinned.alias_group, "glucose",
        "O4 must re-derive after clearing LOINC"
    );
    Ok(())
}

/// Item 1 (CR 4950292118): clearing `printed_ref_range: null` on a pinned candidate preserves
/// `keep_identity` instead of dropping it when `clear_reference_range()` clears `ref_basis`.
#[tokio::test]
async fn pinned_identity_survives_null_range_clear() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let item = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(pid),
                kind: "candidate_row".into(),
                payload: json!({
                    "src": serde_json::to_value(ownhealth_core::provenance::SrcIn {
                        profile_id: Some(pid),
                        ..ownhealth_core::provenance::SrcIn::new("manual")
                    })?,
                    "observation": {
                        "profile_id": pid,
                        "printed_name": "Glucose Clear Range",
                        "printed_value": "95",
                        "value_num": "95",
                        "printed_unit": "mg/dL",
                        "printed_ref_range": "70 - 110",
                        "ref_low": "70",
                        "ref_high": "110",
                        "ref_basis": {
                            "source": "printed",
                            "unit": "mg/dL",
                            "lang": "en",
                            "keep_identity": true
                        },
                        "alias_group": "ldl_c",
                        "loinc": "13457-7",
                        "derivation_version": "test",
                        "effective_at": AT18,
                    }
                }),
                ..Default::default()
            },
        )
        .await?
    };
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item}/accept"),
        json!({"edits": {"printed_ref_range": null}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "4950292118 null range clear: {out}");
    let row = fixpoint_row(&a, pid, "Glucose Clear Range").await?;
    assert_eq!(row.alias_group, "ldl_c");
    assert!(
        row.basis().is_some_and(|b| b.keep_identity),
        "4950292118: clearing printed_ref_range to null must preserve keep_identity"
    );
    Ok(())
}

/// Item 3 (CR 4950292175): a legacy non-FHIR queued row with no `ref_basis` checks a retained
/// bound against the PRE-edit unit and refuses a partial bound edit when the unit changed scale.
#[tokio::test]
async fn legacy_pdf_partial_bound_edit_refuses_cross_scale_unit_change() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let item = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(pid),
                kind: "candidate_row".into(),
                payload: json!({
                    "src": serde_json::to_value(ownhealth_core::provenance::SrcIn {
                        profile_id: Some(pid),
                        ..ownhealth_core::provenance::SrcIn::new("manual")
                    })?,
                    "observation": {
                        "profile_id": pid,
                        "category": "laboratory",
                        "source_kind": "clinical",
                        "printed_name": "Glucose",
                        "printed_value": "5.1",
                        "value_num": "5.1",
                        "printed_unit": "mmol/L",
                        "unit_ucum": "mmol/L",
                        "printed_ref_range": "3.9 - 6.1",
                        "ref_low": "3.9",
                        "ref_high": "6.1",
                        "alias_group": "glucose",
                        "derivation_version": "legacy",
                        "effective_at": AT18,
                    }
                }),
                ..Default::default()
            },
        )
        .await?
    };

    // Editing unit from mmol/L -> mg/dL while keeping ref_low=3.9 (mmol/L) and typing ref_high=110
    // (3.9 < 110 so order check passes) must be refused (422) by the pre-edit unit check.
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item}/accept"),
        json!({"edits": {"printed_unit": "mg/dL", "ref_high": "110"}}),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "4950292175 cross-scale partial edit must be refused: {out}"
    );
    assert!(
        out.to_string().contains("not in the value's unit"),
        "expected unit mismatch error, got: {out}"
    );
    Ok(())
}

/// Helper for Round 8 item 1: commit a normalized PDF lab row via `normalize_row` +
/// `commit_observation` and assert its `"H"` / `"out"` status on the trend route, in the rules
/// engine, and after `rederive`.
async fn assert_pdf_derived_ucum_stays_assessed(
    name: &str,
    value: &str,
    unit: &str,
    range: &str,
    lang: &str,
    expected_group: &str,
    expected_bounds: (f64, f64),
) -> R {
    let (expected_low, expected_high) = expected_bounds;
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::{RowIn, normalize_row};

    let a = app().await?;
    let pid = a.family.profile("alex");
    let doc_id = synthetic_doc(&a, lang, "application/pdf").await?;
    let at = chrono::DateTime::parse_from_rfc3339(AT18)?;
    let day = at.date_naive();
    {
        let mut conn = a.rt.pool.acquire().await?;
        let norm = normalize_row(
            &mut conn,
            &RowIn {
                profile_id: pid,
                printed_name: name,
                printed_value: value,
                printed_unit: Some(unit),
                printed_range: Some(range),
                printed_flag: None,
                timing: EffectiveTiming::exact(at),
                lang,
                specimen: None,
                provider: None,
                loinc: None,
                method: None,
                document_id: Some(doc_id),
            },
        )
        .await?;
        let mut src = SrcIn::new("document_region");
        src.profile_id = Some(pid);
        src.document_id = Some(doc_id);
        src.page_no = Some(1);
        src.bbox = Some([0.0, 0.0, 1.0, 1.0]);
        commit_observation(
            &mut conn,
            &norm.observation,
            &SrcRef::New(src),
            CommitOptions::new("person"),
        )
        .await?;
    }

    // 1. Trend route: point keeps flag "H" and status "out".
    let (s, trend) = get(
        &a,
        "alex",
        &format!("/profiles/alex/trend?code={expected_group}&window=all"),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "trend {name}: {trend}");
    let pts = trend["points"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("points: {trend}"))?;
    assert_eq!(pts.len(), 1, "trend {name}: {trend}");
    assert_eq!(pts[0]["flag"], json!("H"), "trend flag {name}: {trend}");
    assert_eq!(pts[0]["status"], json!("out"), "trend status {name}: {trend}");
    assert_eq!(pts[0]["ref_low"], json!(expected_low), "trend ref_low {name}: {trend}");
    assert_eq!(
        pts[0]["ref_high"],
        json!(expected_high),
        "trend ref_high {name}: {trend}"
    );

    // 2. Rules engine: status_word is "out".
    {
        let mut conn = a.rt.pool.acquire().await?;
        let word = ownhealth_rules::status_word(&mut conn, pid, expected_group, day).await?;
        assert_eq!(word, "out", "rules status_word {name}");
        // 3. Rederive: fixpoint (0 changes) and row still has interpretation "H".
        let changed = ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?;
        assert_eq!(changed, 0, "rederive must be fixpoint for {name}");
    }
    let after = fixpoint_row(&a, pid, name).await?;
    assert_eq!(after.interpretation.as_deref(), Some("H"), "after rederive {name}");
    Ok(())
}

/// Round 8 item 1a + Round 9 item C: PDF TSH `mU/L` (derived `unit_ucum = m[IU]/L`, basis `mU/L`)
/// keeps H/out and ref_low/ref_high on trend, rules engine, and after `rederive`.
#[tokio::test]
async fn pdf_tsh_mu_per_l_keeps_high_status_in_trend_rules_and_rederive() -> R {
    assert_pdf_derived_ucum_stays_assessed("TSH", "8.5", "mU/L", "0.4 - 4.0", "en", "tsh", (0.4, 4.0)).await
}

/// Round 8 item 1b + Round 9 item C: Spanish PDF `ALT 45 UI/L 0 - 41` keeps H/out and
/// ref_low/ref_high on trend, rules engine, and after `rederive`.
#[tokio::test]
async fn spanish_pdf_alt_ui_per_l_keeps_high_status_in_trend_rules_and_rederive() -> R {
    assert_pdf_derived_ucum_stays_assessed("ALT", "45", "UI/L", "0 - 41", "es", "alt", (0.0, 41.0)).await
}

/// Round 8 item 1c + Round 9 item C: CA 125 `U/mL` (derived `unit_ucum = [arb'U]/mL`) stays
/// assessed (H/out) with ref_low/ref_high on trend, rules engine, and after `rederive`.
#[tokio::test]
async fn ca_125_u_per_ml_stays_assessed_in_trend_rules_and_rederive() -> R {
    assert_pdf_derived_ucum_stays_assessed("CA 125", "50", "U/mL", "0 - 35", "en", "ca125", (0.0, 35.0)).await
}

/// Round 9 item C: rederive-first and corrected-row variants for PDF TSH (`mU/L`) and CA 125
/// (`U/mL`), asserting trend flag/status/ref_low/ref_high and rules `status_word` after each.
#[tokio::test]
async fn pdf_tsh_and_ca_125_rederive_first_and_corrected_row_keep_trend_and_rules_assessed() -> R {
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::{RowIn, normalize_row};

    for (name, val1, val2, unit, range, group, exp_lo, exp_hi) in [
        ("TSH", "8.5", "9.0", "mU/L", "0.4 - 4.0", "tsh", 0.4_f64, 4.0_f64),
        ("CA 125", "50", "60", "U/mL", "0 - 35", "ca125", 0.0_f64, 35.0_f64),
    ] {
        let a = app().await?;
        let pid = a.family.profile("alex");
        let at = chrono::DateTime::parse_from_rfc3339(AT18)?;
        let day = at.date_naive();
        let orig_id = {
            let doc_id = synthetic_doc(&a, "en", "application/pdf").await?;
            let mut conn = a.rt.pool.acquire().await?;
            let norm = normalize_row(
                &mut conn,
                &RowIn {
                    profile_id: pid,
                    printed_name: name,
                    printed_value: val1,
                    printed_unit: Some(unit),
                    printed_range: Some(range),
                    printed_flag: None,
                    timing: EffectiveTiming::exact(at),
                    lang: "en",
                    specimen: None,
                    provider: None,
                    loinc: None,
                    method: None,
                    document_id: Some(doc_id),
                },
            )
            .await?;
            let mut src = SrcIn::new("document_region");
            src.profile_id = Some(pid);
            src.document_id = Some(doc_id);
            src.page_no = Some(1);
            src.bbox = Some([0.0, 0.0, 1.0, 1.0]);
            commit_observation(
                &mut conn,
                &norm.observation,
                &SrcRef::New(src),
                CommitOptions::new("person"),
            )
            .await?
        };

        // Variant 1: run rederive FIRST, then assert trend flag/status/bounds and rules status_word.
        {
            let mut conn = a.rt.pool.acquire().await?;
            let _ = ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?;
        }
        let (s, trend) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}&window=all")).await?;
        assert_eq!(s, StatusCode::OK, "rederive-first trend {name}: {trend}");
        let pt = &trend["points"][0];
        assert_eq!(pt["flag"], json!("H"), "rederive-first trend flag {name}: {trend}");
        assert_eq!(
            pt["status"],
            json!("out"),
            "rederive-first trend status {name}: {trend}"
        );
        assert_eq!(pt["ref_low"], json!(exp_lo), "rederive-first ref_low {name}: {trend}");
        assert_eq!(pt["ref_high"], json!(exp_hi), "rederive-first ref_high {name}: {trend}");
        {
            let mut conn = a.rt.pool.acquire().await?;
            let word = ownhealth_rules::status_word(&mut conn, pid, group, day).await?;
            assert_eq!(word, "out", "rederive-first rules status_word {name}");
        }

        // Variant 2: correct value (8.5 -> 9.0 / 50 -> 60) with unit unchanged, then assert trend & rules.
        let current_id = fixpoint_row(&a, pid, name).await?.id;
        let _ = orig_id;
        let (s, out) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": name,
                "value": val2,
                "unit": unit,
                "effective_at": AT18,
                "corrects": current_id,
                "reason": "value correction with unit unchanged"
            }),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "corrected {name}: {out}");
        let (s, trend) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}&window=all")).await?;
        assert_eq!(s, StatusCode::OK, "corrected trend {name}: {trend}");
        let pt = &trend["points"][0];
        assert_eq!(pt["flag"], json!("H"), "corrected trend flag {name}: {trend}");
        assert_eq!(pt["status"], json!("out"), "corrected trend status {name}: {trend}");
        assert_eq!(pt["ref_low"], json!(exp_lo), "corrected ref_low {name}: {trend}");
        assert_eq!(pt["ref_high"], json!(exp_hi), "corrected ref_high {name}: {trend}");
        {
            let mut conn = a.rt.pool.acquire().await?;
            let word = ownhealth_rules::status_word(&mut conn, pid, group, day).await?;
            assert_eq!(word, "out", "corrected rules status_word {name}");
        }
    }
    Ok(())
}

/// Round 8 item 2: renaming a CA 125 row (`U/mL`, stored `unit_ucum = [arb'U]/mL`) to an enzyme
/// derives the new row's unit from the printed `"U/mL"`, never carrying `[arb'U]/mL`.
#[tokio::test]
async fn renaming_ca_125_to_enzyme_derives_unit_from_printed_u_per_ml() -> R {
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::{RowIn, normalize_row};

    let a = app().await?;
    let pid = a.family.profile("alex");
    let at = chrono::DateTime::parse_from_rfc3339(AT18)?;
    let orig_id = {
        let mut conn = a.rt.pool.acquire().await?;
        let norm = normalize_row(
            &mut conn,
            &RowIn {
                profile_id: pid,
                printed_name: "CA 125",
                printed_value: "50",
                printed_unit: Some("U/mL"),
                printed_range: Some("0 - 35"),
                printed_flag: None,
                timing: EffectiveTiming::exact(at),
                lang: "en",
                specimen: None,
                provider: None,
                loinc: None,
                method: None,
                document_id: None,
            },
        )
        .await?;
        assert_eq!(norm.observation.unit_ucum.as_deref(), Some("[arb'U]/mL"));
        let mut src = SrcIn::new("manual");
        src.profile_id = Some(pid);
        commit_observation(
            &mut conn,
            &norm.observation,
            &SrcRef::New(src),
            CommitOptions::new("person"),
        )
        .await?
        .id
    };

    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "ALT",
            "value": "50",
            "unit": "U/mL",
            "effective_at": AT18,
            "corrects": orig_id,
            "reason": "wrong analyte name"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "rename CA 125 -> ALT: {out}");
    let renamed = fixpoint_row(&a, pid, "ALT").await?;
    assert_eq!(renamed.alias_group, "alt");
    assert_eq!(
        renamed.unit_ucum.as_deref(),
        Some("U/mL"),
        "renaming CA 125 to ALT must derive U/mL from printed unit, not carry [arb'U]/mL"
    );
    Ok(())
}

/// Round 8 item 3: `rederive` on a non-FHIR row derives from `printed_unit` (never feeding back
/// a stale derived `r.unit_ucum`), so a row derived under an old synonym table picks up the
/// current table's UCUM code.
#[tokio::test]
async fn rederive_refreshes_stale_derived_unit_ucum_from_printed_unit() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let a = app().await?;
    let pid = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    let obs = ObservationIn::from_json(json!({
        "profile_id": pid,
        "category": "laboratory",
        "source_kind": "clinical",
        "printed_name": "Glucose",
        "printed_value": "95",
        "value_num": "95",
        "printed_unit": "mg/dl",
        "unit_ucum": "mmol/L",
        "printed_ref_range": "70 - 110",
        "ref_low": "70",
        "ref_high": "110",
        "ref_basis": {"source": "printed", "unit": "mg/dL", "lang": "en"},
        "alias_group": "glucose",
        "loinc": "2345-7",
        "derivation_version": "old-table",
        "effective_at": AT18,
    }))?;
    let mut src = SrcIn::new("manual");
    src.profile_id = Some(pid);
    commit_observation(&mut conn, &obs, &SrcRef::New(src), CommitOptions::new("person")).await?;
    let changed = ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?;
    assert!(changed >= 1, "rederive must refresh stale derived unit_ucum");
    drop(conn);
    let refreshed = fixpoint_row(&a, pid, "Glucose").await?;
    assert_eq!(
        refreshed.unit_ucum.as_deref(),
        Some("mg/dL"),
        "rederive must compute mg/dL from printed_unit instead of preserving stale mmol/L"
    );
    Ok(())
}

/// Round 8 item 5: `same_printed_name` uses `tables::fold` (trailing punctuation `:` folded),
/// so `"Glucosa:"` -> `"Glucosa"` preserves `keep_identity`.
#[tokio::test]
async fn punctuation_only_name_edit_preserves_keep_identity() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let item = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(pid),
                kind: "candidate_row".into(),
                payload: json!({
                    "src": serde_json::to_value(ownhealth_core::provenance::SrcIn {
                        profile_id: Some(pid),
                        ..ownhealth_core::provenance::SrcIn::new("manual")
                    })?,
                    "observation": {
                        "profile_id": pid,
                        "printed_name": "Glucosa:",
                        "printed_value": "95",
                        "value_num": "95",
                        "printed_unit": "mg/dL",
                        "printed_ref_range": "70 - 110",
                        "ref_low": "70",
                        "ref_high": "110",
                        "ref_basis": {
                            "source": "printed",
                            "unit": "mg/dL",
                            "lang": "es",
                            "keep_identity": true
                        },
                        "alias_group": "ldl_c",
                        "loinc": "13457-7",
                        "derivation_version": "test",
                        "effective_at": AT18,
                    }
                }),
                ..Default::default()
            },
        )
        .await?
    };
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item}/accept"),
        json!({"edits": {"printed_name": "Glucosa"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "Glucosa: -> Glucosa accept: {out}");
    let row = fixpoint_row(&a, pid, "Glucosa").await?;
    assert_eq!(
        row.alias_group, "ldl_c",
        "Glucosa: -> Glucosa must keep pinned alias_group"
    );
    assert!(
        row.basis().is_some_and(|b| b.keep_identity),
        "Glucosa: -> Glucosa must preserve keep_identity"
    );
    Ok(())
}

/// Round 8 item 6a: a queued MCP proposal whose `ref_basis` carries `keep_identity: true` still
/// returns 409 Conflict when the household alias was remapped before acceptance.
#[tokio::test]
async fn mcp_proposal_strips_keep_identity_on_fresh_remap_check() -> R {
    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;
    let doc_id = synthetic_doc(&a, "es", "application/pdf").await?;
    {
        let mut conn = a.rt.pool.acquire().await?;
        sqlx::query(
            "insert into analyte_alias (household_id, alias, alias_norm, lang, alias_group, loinc, added_by)
             values ($1, 'Synthetic Pin R8', 'synthetic pin r8', null, 'glucose', '2345-7', $2)",
        )
        .bind(a.family.household_id)
        .bind(uid)
        .execute(&mut *conn)
        .await?;
    }
    let _proposed = mcp_tool(
        &a,
        &token,
        "propose",
        json!({
            "profile": "alex",
            "kind": "observations",
            "based_on": [doc_id],
            "payload": {
                "doc_id": doc_id,
                "rows": [{
                    "name": "Synthetic Pin R8",
                    "value": 95,
                    "unit": "mg/dL",
                    "range": "70 - 110",
                    "date": "2026-09-14",
                    "page": 1
                }]
            }
        }),
    )
    .await?;
    let item_id: Uuid = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and kind = 'agent_proposal' and status = 'open' order by created_at desc limit 1",
    )
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?;
    // Set `keep_identity: true` inside the queued proposal payload AND remap the alias.
    {
        let mut conn = a.rt.pool.acquire().await?;
        sqlx::query(
            "update review_item
             set payload = jsonb_set(payload, '{rows,0,observation,ref_basis,keep_identity}', 'true'::jsonb)
             where id = $1",
        )
        .bind(item_id)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "update analyte_alias set alias_group = 'total_cholesterol', loinc = '2093-3'
             where household_id = $1 and alias_norm = 'synthetic pin r8'",
        )
        .bind(a.family.household_id)
        .execute(&mut *conn)
        .await?;
    }
    let (s, out) = post(&a, "alex", &format!("/review/{item_id}/accept"), json!({})).await?;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "queued keep_identity must be stripped before fresh remap check: {out}"
    );
    Ok(())
}

/// Round 8 item 6b: a queued mapped MCP proposal whose household alias was deleted (so the current
/// table derives NO LOINC) returns 409 Conflict instead of silently keeping the stale LOINC.
#[tokio::test]
async fn mcp_proposal_refuses_with_409_when_current_table_derives_no_loinc() -> R {
    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;
    let doc_id = synthetic_doc(&a, "es", "application/pdf").await?;
    {
        let mut conn = a.rt.pool.acquire().await?;
        sqlx::query(
            "insert into analyte_alias (household_id, alias, alias_norm, lang, alias_group, loinc, added_by)
             values ($1, 'Synthetic Deleted R8', 'synthetic deleted r8', null, 'glucose', '2345-7', $2)",
        )
        .bind(a.family.household_id)
        .bind(uid)
        .execute(&mut *conn)
        .await?;
    }
    let _proposed = mcp_tool(
        &a,
        &token,
        "propose",
        json!({
            "profile": "alex",
            "kind": "observations",
            "based_on": [doc_id],
            "payload": {
                "doc_id": doc_id,
                "rows": [{
                    "name": "Synthetic Deleted R8",
                    "value": 95,
                    "unit": "mg/dL",
                    "range": "70 - 110",
                    "date": "2026-09-14",
                    "page": 1
                }]
            }
        }),
    )
    .await?;
    let item_id: Uuid = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and kind = 'agent_proposal' and status = 'open' order by created_at desc limit 1",
    )
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?;
    // Delete the household alias so the current table derives no LOINC.
    {
        let mut conn = a.rt.pool.acquire().await?;
        sqlx::query("delete from analyte_alias where household_id = $1 and alias_norm = 'synthetic deleted r8'")
            .bind(a.family.household_id)
            .execute(&mut *conn)
            .await?;
    }
    let (s, out) = post(&a, "alex", &format!("/review/{item_id}/accept"), json!({})).await?;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "deleting the alias so current table derives no LOINC must return 409: {out}"
    );
    Ok(())
}

/// Round 8 item 7: a legacy non-FHIR queued row with `unit_ucum: null` and `printed_unit: "m/uL"`
/// reads its pre-edit unit as Display (`10*6/uL`), NOT UCUM metre per microlitre (`m/uL`), so a
/// partial bound edit changing `printed_unit` to `"10*6/uL"` (same scale) succeeds.
#[tokio::test]
async fn legacy_row_null_unit_ucum_printed_m_per_ul_reads_as_display_in_pre_edit_check() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let item = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(pid),
                kind: "candidate_row".into(),
                payload: json!({
                    "src": serde_json::to_value(ownhealth_core::provenance::SrcIn {
                        profile_id: Some(pid),
                        ..ownhealth_core::provenance::SrcIn::new("manual")
                    })?,
                    "observation": {
                        "profile_id": pid,
                        "category": "laboratory",
                        "source_kind": "clinical",
                        "printed_name": "RBC",
                        "printed_value": "4.8",
                        "value_num": "4.8",
                        "printed_unit": "m/uL",
                        "unit_ucum": null,
                        "printed_ref_range": "4.0 - 5.5",
                        "ref_low": "4.0",
                        "ref_high": "5.5",
                        "alias_group": "rbc",
                        "derivation_version": "legacy",
                        "effective_at": AT18,
                    }
                }),
                ..Default::default()
            },
        )
        .await?
    };
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item}/accept"),
        json!({"edits": {"printed_unit": "10*6/uL", "ref_high": "6.0"}}),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::OK,
        "legacy null unit_ucum + printed m/uL must read as Display 10*6/uL in pre-edit check: {out}"
    );
    Ok(())
}

/// CR 4956430944 + 4956430949 (Round 8 item 9): ONE typed-range reader across validate_typed_bounds,
/// decide, reread_basis and rederive. Typed `1.2 - 2.2` with text `"1,200 - 2,200 mg/dL"` is stored
/// as `1.2 - 2.2` (never 1000x off as `1200 - 2200`) and survives rederive; conflicting tail
/// `"70 - 100 mmol/L"` on a `mg/dL` row is refused with 422; `"100 - 130 mmHg"` on a `mmHg` vital
/// succeeds.
#[tokio::test]
async fn typed_bounds_with_comma_decimal_and_unit_tail_stored_as_validated_and_rederive_fixpoint() -> R {
    use ownhealth_core::review::{ReviewItemIn, create_item};
    use rust_decimal::Decimal;

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let queue_obs = |obs: Value| {
        let src = serde_json::to_value(ownhealth_core::provenance::SrcIn {
            profile_id: Some(pid),
            ..ownhealth_core::provenance::SrcIn::new("manual")
        })
        .expect("serialize SrcIn");
        ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(pid),
            kind: "candidate_row".into(),
            payload: json!({"src": src, "observation": obs}),
            ..Default::default()
        }
    };
    let item_ok = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &queue_obs(json!({
                "profile_id": pid,
                "category": "laboratory",
                "source_kind": "clinical",
                "printed_name": "Comma Tail Lab",
                "printed_value": "1.5",
                "value_num": "1.5",
                "printed_unit": "mg/dL",
                "unit_ucum": "mg/dL",
                "alias_group": "glucose",
                "derivation_version": "r8",
                "effective_at": AT18,
            })),
        )
        .await?
    };
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item_ok}/accept"),
        json!({"edits": {"ref_low": "1.2", "ref_high": "2.2", "printed_ref_range": "1,200 - 2,200 mg/dL"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "comma decimal + same-scale tail: {out}");
    let row = fixpoint_row(&a, pid, "Comma Tail Lab").await?;
    assert_eq!(
        row.ref_low,
        Some(Decimal::new(12, 1)),
        "ref_low must stay 1.2, never 1200"
    );
    assert_eq!(
        row.ref_high,
        Some(Decimal::new(22, 1)),
        "ref_high must stay 2.2, never 2200"
    );
    let mut conn = a.rt.pool.acquire().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    drop(conn);
    let after = fixpoint_row(&a, pid, "Comma Tail Lab").await?;
    assert_eq!(after.ref_low, Some(Decimal::new(12, 1)));
    assert_eq!(after.ref_high, Some(Decimal::new(22, 1)));

    // Round 9 item G: typed 1200 - 2200 with the same text `"1,200 - 2,200 mg/dL"` is accepted as
    // the thousands-comma reading, stored as 1200 - 2200, and survives rederive; typed 5 - 9 -> 422.
    let item_thousands = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &queue_obs(json!({
                "profile_id": pid,
                "category": "laboratory",
                "source_kind": "clinical",
                "printed_name": "Thousands Tail Lab",
                "printed_value": "1500",
                "value_num": "1500",
                "printed_unit": "mg/dL",
                "unit_ucum": "mg/dL",
                "alias_group": "glucose",
                "derivation_version": "r9",
                "effective_at": AT18,
            })),
        )
        .await?
    };
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item_thousands}/accept"),
        json!({"edits": {"ref_low": "1200", "ref_high": "2200", "printed_ref_range": "1,200 - 2,200 mg/dL"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "thousands-comma + same-scale tail: {out}");
    let row_t = fixpoint_row(&a, pid, "Thousands Tail Lab").await?;
    assert_eq!(row_t.ref_low, Some(Decimal::from(1200)), "ref_low must store 1200");
    assert_eq!(row_t.ref_high, Some(Decimal::from(2200)), "ref_high must store 2200");
    let mut conn = a.rt.pool.acquire().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    drop(conn);
    let after_t = fixpoint_row(&a, pid, "Thousands Tail Lab").await?;
    assert_eq!(after_t.ref_low, Some(Decimal::from(1200)));
    assert_eq!(after_t.ref_high, Some(Decimal::from(2200)));

    let item_mismatch = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &queue_obs(json!({
                "profile_id": pid,
                "category": "laboratory",
                "source_kind": "clinical",
                "printed_name": "Mismatch Tail Lab",
                "printed_value": "7",
                "value_num": "7",
                "printed_unit": "mg/dL",
                "unit_ucum": "mg/dL",
                "alias_group": "glucose",
                "derivation_version": "r9",
                "effective_at": AT18,
            })),
        )
        .await?
    };
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item_mismatch}/accept"),
        json!({"edits": {"ref_low": "5", "ref_high": "9", "printed_ref_range": "1,200 - 2,200 mg/dL"}}),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "typed 5 - 9 disagrees with both readings of 1,200 - 2,200 mg/dL: {out}"
    );

    let item_bad = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &queue_obs(json!({
                "profile_id": pid,
                "category": "laboratory",
                "source_kind": "clinical",
                "printed_name": "Bad Tail Lab",
                "printed_value": "90",
                "value_num": "90",
                "printed_unit": "mg/dL",
                "unit_ucum": "mg/dL",
                "alias_group": "glucose",
                "derivation_version": "r8",
                "effective_at": AT18,
            })),
        )
        .await?
    };
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item_bad}/accept"),
        json!({"edits": {"ref_low": "70", "ref_high": "100", "printed_ref_range": "70 - 100 mmol/L"}}),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "cross-scale tail mmol/L on mg/dL must be 422: {out}"
    );

    let item_vital = {
        let mut conn = a.rt.pool.acquire().await?;
        create_item(
            &mut conn,
            &queue_obs(json!({
                "profile_id": pid,
                "category": "vital-signs",
                "source_kind": "clinical",
                "printed_name": "Systolic BP",
                "printed_value": "118",
                "value_num": "118",
                "printed_unit": "mmHg",
                "unit_ucum": "mm[Hg]",
                "alias_group": "systolic_bp",
                "derivation_version": "r8",
                "effective_at": AT18,
            })),
        )
        .await?
    };
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item_vital}/accept"),
        json!({"edits": {"ref_low": "100", "ref_high": "130", "printed_ref_range": "100 - 130 mmHg"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "matching mmHg tail on mmHg vital: {out}");
    Ok(())
}

/// Round 9 item A: FHIR TSH sent as `mU/L` (range 0.4-4.0, value 8.5) and FHIR ALT sent as
/// `[IU]/L` (range 0-41, value 65) keep trend ref_low/ref_high, rules `status_word == "out"`, and
/// `rederive == 0` because `explicit_ucum` never mistakes derived `unit_ucum` for a reviewer edit.
#[tokio::test]
async fn fhir_tsh_mu_per_l_and_alt_iu_per_l_keep_trend_bounds_rules_out_and_rederive_fixpoint() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let day = chrono::DateTime::parse_from_rfc3339(AT18)?.date_naive();

    import_and_accept_fhir(
        &a,
        pid,
        "r9-fhir-tsh-alt",
        vec![
            json!({
                "resource": {
                    "resourceType": "Observation",
                    "id": "fhir-tsh-mu-l",
                    "status": "final",
                    "category": [{"coding": [{"code": "laboratory"}]}],
                    "code": {"coding": [{"system": "http://loinc.org", "code": "3016-3"}], "text": "TSH"},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": AT18,
                    "valueQuantity": {
                        "value": 8.5,
                        "unit": "mU/L",
                        "system": "http://unitsofmeasure.org",
                        "code": "mU/L"
                    },
                    "referenceRange": [{
                        "low": {"value": 0.4, "unit": "mU/L", "system": "http://unitsofmeasure.org", "code": "mU/L"},
                        "high": {"value": 4.0, "unit": "mU/L", "system": "http://unitsofmeasure.org", "code": "mU/L"}
                    }]
                }
            }),
            json!({
                "resource": {
                    "resourceType": "Observation",
                    "id": "fhir-alt-iu-l",
                    "status": "final",
                    "category": [{"coding": [{"code": "laboratory"}]}],
                    "code": {"coding": [{"system": "http://loinc.org", "code": "1742-6"}], "text": "ALT"},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": AT18,
                    "valueQuantity": {
                        "value": 65,
                        "unit": "U/L",
                        "system": "http://unitsofmeasure.org",
                        "code": "[IU]/L"
                    },
                    "referenceRange": [{
                        "low": {"value": 0, "unit": "U/L", "system": "http://unitsofmeasure.org", "code": "[IU]/L"},
                        "high": {"value": 41, "unit": "U/L", "system": "http://unitsofmeasure.org", "code": "[IU]/L"}
                    }]
                }
            }),
        ],
    )
    .await?;

    for (group, exp_lo, exp_hi) in [("tsh", 0.4_f64, 4.0_f64), ("alt", 0.0_f64, 41.0_f64)] {
        let (s, trend) = get(&a, "alex", &format!("/profiles/alex/trend?code={group}&window=all")).await?;
        assert_eq!(s, StatusCode::OK, "trend {group}: {trend}");
        let pt = &trend["points"][0];
        assert_eq!(pt["ref_low"], json!(exp_lo), "trend ref_low {group}: {trend}");
        assert_eq!(pt["ref_high"], json!(exp_hi), "trend ref_high {group}: {trend}");
        assert_eq!(pt["status"], json!("out"), "trend status {group}: {trend}");
        let mut conn = a.rt.pool.acquire().await?;
        let word = ownhealth_rules::status_word(&mut conn, pid, group, day).await?;
        assert_eq!(word, "out", "rules status_word {group}");
    }
    let mut conn = a.rt.pool.acquire().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    Ok(())
}

/// Round 9 item A: archive re-expression of a PDF CA 125 (`printed_unit: "U/mL"`, derived
/// `unit_ucum: "[arb'U]/mL"`) to `"kU/L"` keeps converted/same-scale bounds because
/// `Edited.previous_unit_ucum` is never seeded from derived `obs.unit_ucum`.
#[tokio::test]
async fn archive_reexpression_of_pdf_ca_125_to_ku_per_l_keeps_converted_bounds() -> R {
    use ownhealth_core::observations::{EffectiveTiming, ObservationEdit, ObservationIn, judged};
    use ownhealth_normalize::{BoundsSource, RefBasis};
    use rust_decimal::Decimal;

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let at = chrono::DateTime::parse_from_rfc3339(AT18)?;
    let obs = ObservationIn::from_json(json!({
        "profile_id": pid,
        "category": "laboratory",
        "source_kind": "clinical",
        "printed_name": "CA 125",
        "printed_value": "50",
        "value_num": "50",
        "printed_unit": "U/mL",
        "unit_ucum": "[arb'U]/mL",
        "printed_ref_range": "0 - 35",
        "ref_low": "0",
        "ref_high": "35",
        "ref_basis": RefBasis {
            source: BoundsSource::Printed,
            unit: Some("U/mL".into()),
            lang: "en".into(),
            inactive: false,
            unfit: false,
            assumed_not_pregnant: false,
            pregnancy_range_sent: false,
            keep_identity: false,
            carried_ucum: None,
            reexpressed: false,
            unit_cleared: false,
            unit_display_only: false,
            keep_method: false,
            method_derived: false,
        },
        "alias_group": "ca125",
        "derivation_version": "r9",
        "effective_at": AT18,
    }))?;
    let edit: ObservationEdit = serde_json::from_value(json!({"unit_ucum": "kU/L"}))?;
    let timing = EffectiveTiming::exact(at);
    let (mut edited_obs, _, edited) = edit.apply_with_archive(obs, timing.precision(), true)?;
    let mut conn = a.rt.pool.acquire().await?;
    edited_obs = judged(&mut conn, edited_obs, timing, None, &edited).await?;
    assert_eq!(
        edited_obs.ref_low,
        Some(Decimal::from(0)),
        "archive re-expression CA 125 U/mL -> kU/L must keep ref_low (not clear bounds via [arb'U]/mL)"
    );
    assert_eq!(
        edited_obs.ref_high,
        Some(Decimal::from(35)),
        "archive re-expression CA 125 U/mL -> kU/L must keep ref_high"
    );
    assert_eq!(edited_obs.unit_ucum.as_deref(), Some("k[arb'U]/L"));
    assert_eq!(
        edited_obs.ref_basis.as_ref().and_then(|b| b.carried_ucum.as_deref()),
        Some("kU/L")
    );
    assert_eq!(
        edited_obs.ref_basis.as_ref().map(|b| b.reexpressed),
        Some(true),
        "archive re-expression must set basis.reexpressed = true"
    );
    assert_eq!(edited_obs.printed_unit.as_deref(), Some("U/mL"));
    Ok(())
}

/// Round 9 items B & H: renaming a received FHIR row (`display: "U/L"`, `code: "[IU]/L"`) in both
/// the manual path and the review/MCP path keeps `[IU]/L`, canonical values, the judging range,
/// and `rederive == 0`.
#[tokio::test]
async fn fhir_iu_per_l_rename_keeps_code_canonical_range_and_rederive_in_manual_and_review_paths() -> R {
    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;

    import_and_accept_fhir(
        &a,
        pid,
        "r9-fhir-iu-rename",
        vec![json!({
            "resource": {
                "resourceType": "Observation",
                "id": "fhir-alt-iu-rename",
                "status": "final",
                "category": [{"coding": [{"code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "1742-6"}], "text": "ALT Original"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": AT18,
                "valueQuantity": {
                    "value": 65,
                    "unit": "U/L",
                    "system": "http://unitsofmeasure.org",
                    "code": "[IU]/L"
                },
                "referenceRange": [{
                    "low": {"value": 0, "unit": "U/L", "system": "http://unitsofmeasure.org", "code": "[IU]/L"},
                    "high": {"value": 41, "unit": "U/L", "system": "http://unitsofmeasure.org", "code": "[IU]/L"}
                }]
            }
        })],
    )
    .await?;

    let orig = fixpoint_row(&a, pid, "ALT Original").await?;
    assert_eq!(orig.basis().and_then(|b| b.carried_ucum.as_deref()), Some("[IU]/L"));
    assert_eq!(orig.interpretation.as_deref(), Some("H"));

    // 1. Manual path rename with printed unit unchanged.
    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "SGPT",
            "value": "65",
            "unit": "U/L",
            "effective_at": AT18,
            "corrects": orig.id,
            "reason": "manual label rename"
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "manual rename: {out}");
    let after_manual = fixpoint_row(&a, pid, "SGPT").await?;
    assert_eq!(
        after_manual.basis().and_then(|b| b.carried_ucum.as_deref()),
        Some("[IU]/L"),
        "manual rename of FHIR [IU]/L row must keep carried_ucum [IU]/L"
    );
    assert_eq!(after_manual.unit_ucum, orig.unit_ucum);
    assert_eq!(after_manual.value_canonical, orig.value_canonical);
    assert_eq!(after_manual.unit_canonical, orig.unit_canonical);
    assert_eq!(after_manual.interpretation.as_deref(), Some("H"));
    {
        let mut conn = a.rt.pool.acquire().await?;
        assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    }

    // 2. Review/MCP path rename with printed unit unchanged.
    let listed = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": after_manual.id}),
    )
    .await?;
    let queued = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": after_manual.id, "version": listed["data"]["records"][0]["version"]},
            "reason": "review label rename",
            "fields": {"name": "ALT (SGPT)"}
        }),
    )
    .await?;
    let prop_id = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{prop_id}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "review rename: {out}");
    let after_review = fixpoint_row(&a, pid, "ALT (SGPT)").await?;
    assert_eq!(
        after_review.basis().and_then(|b| b.carried_ucum.as_deref()),
        Some("[IU]/L"),
        "review rename of FHIR [IU]/L row must keep carried_ucum [IU]/L"
    );
    assert_eq!(after_review.unit_ucum, orig.unit_ucum);
    assert_eq!(after_review.value_canonical, orig.value_canonical);
    assert_eq!(after_review.unit_canonical, orig.unit_canonical);
    assert_eq!(after_review.interpretation.as_deref(), Some("H"));
    {
        let mut conn = a.rt.pool.acquire().await?;
        assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    }

    // 3. Round 10 test (d): rename to an UNCURATED name keeps carried_ucum [IU]/L, flag H, and rederive == 0.
    let listed2 = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": after_review.id}),
    )
    .await?;
    let queued2 = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": after_review.id, "version": listed2["data"]["records"][0]["version"]},
            "reason": "uncurated label rename",
            "fields": {"name": "My Custom Liver Enzyme"}
        }),
    )
    .await?;
    let prop_id2 = queued2["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal2: {queued2}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{prop_id2}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "uncurated review rename: {out}");
    let after_uncurated = fixpoint_row(&a, pid, "My Custom Liver Enzyme").await?;
    assert_eq!(
        after_uncurated.basis().and_then(|b| b.carried_ucum.as_deref()),
        Some("[IU]/L"),
        "uncurated rename of FHIR [IU]/L row must keep carried_ucum [IU]/L"
    );
    assert_eq!(after_uncurated.interpretation.as_deref(), Some("H"));
    {
        let mut conn = a.rt.pool.acquire().await?;
        assert_eq!(ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?, 0);
    }
    Ok(())
}

/// Round 9 item E: `displayed_unit` and `quantity_unit` show `carried_ucum` ONLY for an explicit
/// archive re-expression (`basis.reexpressed == true`); a FHIR `ng/mL (FEU)` / `ng/mL{FEU}` row
/// still displays and exports `"ng/mL (FEU)"`.
#[tokio::test]
async fn fhir_feu_display_unit_preserved_on_display_and_export() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    import_and_accept_fhir(
        &a,
        pid,
        "r9-fhir-feu",
        vec![json!({
            "resource": {
                "resourceType": "Observation",
                "id": "fhir-ddimer-feu",
                "status": "final",
                "category": [{"coding": [{"code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "48065-7"}], "text": "D-Dimer FEU"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": AT18,
                "valueQuantity": {
                    "value": 300,
                    "unit": "ng/mL (FEU)",
                    "system": "http://unitsofmeasure.org",
                    "code": "ng/mL{FEU}"
                }
            }
        })],
    )
    .await?;

    let (s, list) = get(&a, "alex", "/profiles/alex/observations?units=as_reported").await?;
    assert_eq!(s, StatusCode::OK, "list observations: {list}");
    let row = list["items"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["printed"]["name"] == "D-Dimer FEU"))
        .ok_or_else(|| anyhow::anyhow!("D-Dimer FEU not in list: {list}"))?;
    assert_eq!(
        row["unit"],
        json!("ng/mL (FEU)"),
        "non-reexpressed FHIR row must display printed_unit ng/mL (FEU): {row}"
    );

    let req = Request::post("/profiles/alex/export")
        .header(header::COOKIE, cookie(&a, "alex").await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"fmt":"zip"}"#))?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK, "export zip");
    let body = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let entries = ownhealth_auth::testing::unzip(&body)?;
    let ndjson = std::str::from_utf8(&entries["fhir/Observation.ndjson"])?;
    let exported = ndjson
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .find(|v| v["code"]["text"] == "D-Dimer FEU")
        .ok_or_else(|| anyhow::anyhow!("exported D-Dimer FEU not found"))?;
    assert_eq!(
        exported["valueQuantity"]["unit"],
        json!("ng/mL (FEU)"),
        "non-reexpressed FHIR row must export valueQuantity.unit ng/mL (FEU): {exported}"
    );
    assert_eq!(exported["valueQuantity"]["code"], json!("ng/mL{FEU}"));
    Ok(())
}

/// Round 9 item F: `manual.rs` uses the shared typed-range reader (`parse_typed_bounds_text`), so
/// same-scale unit tails pass and cross-scale unit tails fail with 422.
#[tokio::test]
async fn manual_entry_uses_shared_typed_range_reader_for_unit_tails() -> R {
    use rust_decimal::Decimal;

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");

    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Manual Tail OK",
            "value": "95",
            "unit": "mg/dL",
            "ref_text": "70 - 110 mg/dL",
            "effective_at": AT18
        }),
    )
    .await?;
    assert_eq!(s, StatusCode::CREATED, "same-scale manual ref_text tail: {out}");
    let ok_row = fixpoint_row(&a, pid, "Manual Tail OK").await?;
    assert_eq!(ok_row.ref_low, Some(Decimal::from(70)));
    assert_eq!(ok_row.ref_high, Some(Decimal::from(110)));

    let (s, out) = post(
        &a,
        "alex",
        "/profiles/alex/manual-observations",
        json!({
            "name": "Manual Tail Bad",
            "value": "95",
            "unit": "mg/dL",
            "ref_text": "70 - 100 mmol/L",
            "effective_at": AT18
        }),
    )
    .await?;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "cross-scale manual ref_text tail must be 422: {out}"
    );
    Ok(())
}

/// Round 9 item I (pure-panel branch): ZIP export of a multi-part panel Observation whose root has
/// no value exports one deterministic UUID v5 wrapper Observation carrying the original FHIR id in
/// `identifier` (`urn:ownhealth:fhir-id`) and `hasMember` pointing at each split component UUID.
/// Re-exporting produces the exact same wrapper UUID.
#[tokio::test]
async fn zip_export_keeps_addressable_panel_observation_with_has_member_for_references() -> R {
    use std::collections::BTreeSet;

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");

    import_and_accept_fhir(
        &a,
        pid,
        "r9-panel-zip-refs",
        vec![json!({
            "resource": {
                "resourceType": "Observation",
                "id": "bp-panel-orig",
                "status": "final",
                "category": [{"coding": [{"code": "vital-signs"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9"}], "text": "Blood pressure panel"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": AT18,
                "component": [
                    {
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}], "text": "Systolic BP"},
                        "valueQuantity": {"value": 120, "unit": "mmHg", "system": "http://unitsofmeasure.org", "code": "mm[Hg]"}
                    },
                    {
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8462-4"}], "text": "Diastolic BP"},
                        "valueQuantity": {"value": 80, "unit": "mmHg", "system": "http://unitsofmeasure.org", "code": "mm[Hg]"}
                    }
                ]
            }
        })],
    )
    .await?;

    let export_observations = || async {
        let req = Request::post("/profiles/alex/export")
            .header(header::COOKIE, cookie(&a, "alex").await?)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"fmt":"zip"}"#))?;
        let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK, "export zip");
        let body = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
        let entries = ownhealth_auth::testing::unzip(&body)?;
        let text = std::str::from_utf8(&entries["fhir/Observation.ndjson"])?;
        let rows: Vec<Value> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        Ok::<Vec<Value>, anyhow::Error>(rows)
    };

    let obs_first = export_observations().await?;
    assert_eq!(obs_first.len(), 3, "2 split components + 1 wrapper: {obs_first:?}");
    let all_ids: BTreeSet<String> = obs_first
        .iter()
        .filter_map(|v| v["id"].as_str().map(|id| format!("Observation/{id}")))
        .collect();
    assert_eq!(
        all_ids.len(),
        3,
        "every exported Observation id must be unique: {obs_first:?}"
    );
    let wrapper = obs_first
        .iter()
        .find(|v| {
            v["identifier"].as_array().is_some_and(|ids| {
                ids.iter()
                    .any(|i| i["system"] == "urn:ownhealth:fhir-id" && i["value"] == "bp-panel-orig")
            })
        })
        .ok_or_else(|| anyhow::anyhow!("wrapper Observation with urn:ownhealth:fhir-id missing: {obs_first:?}"))?;
    let wrapper_id = wrapper["id"].as_str().expect("wrapper id");
    assert_ne!(
        wrapper_id, "bp-panel-orig",
        "wrapper id must be a deterministic UUID v5, never the raw original FHIR id"
    );
    let parsed_uuid = Uuid::parse_str(wrapper_id)?;
    assert_eq!(parsed_uuid.get_version_num(), 5, "wrapper id must be UUID v5");
    let members = wrapper["hasMember"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("wrapper Observation missing hasMember: {wrapper}"))?;
    assert_eq!(
        members.len(),
        2,
        "wrapper must list both split component rows: {wrapper}"
    );
    for m in members {
        let rf = m["reference"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("hasMember missing reference: {m}"))?;
        assert!(
            all_ids.contains(rf),
            "wrapper hasMember reference {rf} must resolve inside the ZIP; present: {all_ids:?}"
        );
    }

    // Re-exporting the same data must yield the exact same deterministic wrapper UUID.
    let obs_second = export_observations().await?;
    let wrapper2 = obs_second
        .iter()
        .find(|v| {
            v["identifier"].as_array().is_some_and(|ids| {
                ids.iter()
                    .any(|i| i["system"] == "urn:ownhealth:fhir-id" && i["value"] == "bp-panel-orig")
            })
        })
        .ok_or_else(|| anyhow::anyhow!("wrapper missing on second export"))?;
    assert_eq!(
        wrapper2["id"].as_str(),
        Some(wrapper_id),
        "re-exporting must produce the same deterministic wrapper UUID"
    );
    Ok(())
}

/// Round 9 item I (uniqueness across repeated imports): importing the same panel bundle twice into
/// one profile exports unique Observation IDs in `fhir/Observation.ndjson` (including distinct
/// wrapper UUIDs for each import).
#[tokio::test]
async fn importing_same_panel_bundle_twice_exports_unique_observation_ids() -> R {
    use std::collections::BTreeSet;

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");

    let panel_entry = |at: &str| {
        json!({
            "resource": {
                "resourceType": "Observation",
                "id": "bp-panel-dup",
                "status": "final",
                "category": [{"coding": [{"code": "vital-signs"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9"}], "text": "Blood pressure panel"},
                "subject": {"reference": "Patient/alex-rivera"},
                "effectiveDateTime": at,
                "component": [
                    {
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}], "text": "Systolic BP"},
                        "valueQuantity": {"value": 122, "unit": "mmHg", "system": "http://unitsofmeasure.org", "code": "mm[Hg]"}
                    },
                    {
                        "code": {"coding": [{"system": "http://loinc.org", "code": "8462-4"}], "text": "Diastolic BP"},
                        "valueQuantity": {"value": 82, "unit": "mmHg", "system": "http://unitsofmeasure.org", "code": "mm[Hg]"}
                    }
                ]
            }
        })
    };

    import_and_accept_fhir(&a, pid, "r9-panel-dup-1", vec![panel_entry(AT18)]).await?;
    import_and_accept_fhir(&a, pid, "r9-panel-dup-2", vec![panel_entry("2026-12-08T10:00:00Z")]).await?;

    let req = Request::post("/profiles/alex/export")
        .header(header::COOKIE, cookie(&a, "alex").await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"fmt":"zip"}"#))?;
    let res = ownhealth_api::router().with_state(a.rt.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK, "export zip");
    let body = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let entries = ownhealth_auth::testing::unzip(&body)?;
    let text = std::str::from_utf8(&entries["fhir/Observation.ndjson"])?;
    let rows: Vec<Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let wrappers: Vec<&Value> = rows
        .iter()
        .filter(|v| {
            v["identifier"].as_array().is_some_and(|ids| {
                ids.iter()
                    .any(|i| i["system"] == "urn:ownhealth:fhir-id" && i["value"] == "bp-panel-dup")
            })
        })
        .collect();
    assert_eq!(
        wrappers.len(),
        2,
        "each import of the panel bundle must export its own wrapper Observation: {rows:?}"
    );
    let unique_ids: BTreeSet<&str> = rows.iter().filter_map(|v| v["id"].as_str()).collect();
    assert_eq!(
        unique_ids.len(),
        rows.len(),
        "every exported Observation id in Observation.ndjson must be unique: {rows:?}"
    );
    assert_eq!(rows.len(), 6, "4 split component rows + 2 distinct panel wrappers");
    Ok(())
}

/// Round 10 M2: after an archive re-expression (`92 mg/dL` -> `5.1 mmol/L`, `reexpressed = true`),
/// a subsequent correction that changes the range text (running `normalize_with_previous` with a
/// fresh `read_basis`) must preserve `basis.reexpressed == true` so `displayed_unit`,
/// `quantity_unit`, and the exported FHIR `valueQuantity.unit` all stay `"mmol/L"`.
#[tokio::test]
async fn archive_reexpression_range_text_correction_keeps_reexpressed_display_and_fhir_unit() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectiveTiming, ObservationEdit, ObservationIn, commit_observation, judged,
    };
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::{BoundsSource, RefBasis};

    ownhealth_ingest_structured::register_judge();
    ownhealth_mcp::register();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let uid = a.family.user("alex");
    let token = mcp_token(&a, pid, uid).await?;
    let at = chrono::DateTime::parse_from_rfc3339(AT18)?;
    let timing = EffectiveTiming::exact(at);

    // 1. Archive re-expression: PDF printed `92 mg/dL`, reviewer re-expresses to `5.1 mmol/L`.
    let obs = ObservationIn::from_json(json!({
        "profile_id": pid,
        "category": "laboratory",
        "source_kind": "clinical",
        "printed_name": "Glucose Archive Reexp",
        "printed_value": "92",
        "value_num": "92",
        "printed_unit": "mg/dL",
        "unit_ucum": "mg/dL",
        "printed_ref_range": "70 - 100",
        "ref_low": "70",
        "ref_high": "100",
        "ref_basis": RefBasis {
            source: BoundsSource::Printed,
            unit: Some("mg/dL".into()),
            lang: "en".into(),
            inactive: false,
            unfit: false,
            assumed_not_pregnant: false,
            pregnancy_range_sent: false,
            keep_identity: false,
            carried_ucum: None,
            reexpressed: false,
            unit_cleared: false,
            unit_display_only: false,
            keep_method: false,
            method_derived: false,
        },
        "alias_group": "glucose",
        "loinc": "2345-7",
        "derivation_version": "r10",
        "effective_at": AT18,
    }))?;
    let edit: ObservationEdit = serde_json::from_value(json!({
        "value_num": "5.1",
        "unit_ucum": "mmol/L"
    }))?;
    let (edited_obs, _, edited) = edit.apply_with_archive(obs, timing.precision(), true)?;
    let doc = synthetic_doc(&a, "en", "application/pdf").await?;
    let committed_id = {
        let mut conn = a.rt.pool.acquire().await?;
        let mut judged_obs = judged(&mut conn, edited_obs, timing, None, &edited).await?;
        judged_obs.document_id = Some(doc);
        assert_eq!(judged_obs.ref_basis.as_ref().map(|b| b.reexpressed), Some(true));
        let src = SrcIn {
            profile_id: Some(pid),
            document_id: Some(doc),
            page_no: Some(1),
            bbox: Some([0.0, 0.0, 1.0, 1.0]),
            ..SrcIn::new("document_region")
        };
        commit_observation(&mut conn, &judged_obs, &SrcRef::New(src), CommitOptions::new("person"))
            .await?
            .id
    };

    // 2. Follow-up correction changing ONLY the range text (triggers `normalize_with_previous`
    //    with `kept_with_basis == None` and a fresh `read_basis`).
    let listed = mcp_tool(
        &a,
        &token,
        "list_records",
        json!({"profile": "alex", "kind": "observation", "id": committed_id}),
    )
    .await?;
    let queued = mcp_tool(
        &a,
        &token,
        "propose_change",
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "observation",
            "op": "correct",
            "target": {"id": committed_id, "version": listed["data"]["records"][0]["version"]},
            "reason": "update printed range text after re-expression",
            "fields": {"range": "3.9 - 5.6"}
        }),
    )
    .await?;
    let prop_id = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal: {queued}"))?;
    let (s, out) = post(&a, "alex", &format!("/review/{prop_id}/accept"), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "accept range correction: {out}");

    // 3. Stored basis keeps `reexpressed == true`, `displayed_unit` is `mmol/L`, and FHIR export
    //    (`quantity_unit`) is `mmol/L`.
    let after = fixpoint_row(&a, pid, "Glucose Archive Reexp").await?;
    assert_eq!(
        after.basis().map(|b| b.reexpressed),
        Some(true),
        "range text correction must preserve basis.reexpressed == true: {:?}",
        after.basis()
    );
    assert_eq!(after.basis().and_then(|b| b.carried_ucum.as_deref()), Some("mmol/L"));

    let (s, list) = get(&a, "alex", "/profiles/alex/observations").await?;
    assert_eq!(s, StatusCode::OK);
    let shown = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|r| r["printed"]["name"] == "Glucose Archive Reexp")
        .expect("corrected archive row in observations list");
    assert_eq!(
        shown["unit"],
        json!("mmol/L"),
        "displayed_unit must stay mmol/L after range-text correction: {shown}"
    );

    let fhir_export = Value::Object(
        ownhealth_core::fhir::Judged::of_stored(&after).apply(after.fhir.as_object().cloned().unwrap_or_default()),
    );
    assert_eq!(
        fhir_export["valueQuantity"]["unit"],
        json!("mmol/L"),
        "quantity_unit / FHIR export unit must stay mmol/L after range-text correction: {fhir_export:?}"
    );
    Ok(())
}

/// Round 10 m6: driving a display-only unit edit (`edits.printed_unit`, no `unit_ucum`) on a
/// received FHIR observation through the real `/review/{id}/accept` path overrides the received
/// FHIR UCUM code so the trend reads the bounds on the reviewer's unit scale.
#[tokio::test]
async fn fhir_display_only_unit_edit_through_accept_path_keeps_trend_bounds() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");

    // Seed a FHIR Observation whose value was mistakenly coded `mg/dL` while its value (5.1) and
    // referenceRange (3.9 - 5.6 mmol/L) are in mmol/L, and whose code text is unmapped so it lands
    // in the real review queue.
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {
                "resource": {
                    "resourceType": "Patient",
                    "id": "alex-rivera",
                    "name": [{"text": "Alex Rivera"}],
                    "birthDate": "2008-12-07"
                }
            },
            {
                "resource": {
                    "resourceType": "Observation",
                    "id": "fhir-display-unit-edit",
                    "status": "final",
                    "category": [{"coding": [{"code": "laboratory"}]}],
                    "code": {"text": "Unmapped Fasting Sugar"},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": AT18,
                    "valueQuantity": {
                        "value": 5.1,
                        "unit": "mg/dL",
                        "system": "http://unitsofmeasure.org",
                        "code": "mg/dL"
                    },
                    "referenceRange": [{
                        "low": {
                            "value": 3.9,
                            "unit": "mmol/L",
                            "system": "http://unitsofmeasure.org",
                            "code": "mmol/L"
                        },
                        "high": {
                            "value": 5.6,
                            "unit": "mmol/L",
                            "system": "http://unitsofmeasure.org",
                            "code": "mmol/L"
                        }
                    }]
                }
            }
        ]
    });
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
    let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
    {
        let mut conn = a.rt.pool.acquire().await?;
        let profile = ownhealth_core::access::get_profile(&mut conn, pid)
            .await?
            .ok_or_else(|| anyhow::anyhow!("profile"))?;
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, "r10-m6-display-edit", "FHIR")
            .await?;
        tx.commit().await?;
    }
    let item_id: Uuid = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and status = 'open' order by created_at desc limit 1",
    )
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?;

    // Reviewer accepts with a display-only unit edit (`printed_unit: "mmol/L"`, no `unit_ucum`) and
    // maps it to glucose.
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item_id}/accept"),
        json!({"edits": {"printed_unit": "mmol/L", "loinc": "2345-7"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "display-only unit edit accept: {out}");

    let (s, trend) = get(
        &a,
        "alex",
        "/profiles/alex/trend?code=glucose&units=as_reported&window=all",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "trend: {trend}");
    let pt = trend["points"]
        .as_array()
        .and_then(|pts| pts.first())
        .expect("trend point");
    assert_eq!(pt["ref_low"], json!(3.9), "trend ref_low on mmol/L scale: {trend}");
    assert_eq!(pt["ref_high"], json!(5.6), "trend ref_high on mmol/L scale: {trend}");
    assert_eq!(
        pt["flag"],
        json!("N"),
        "trend flag must be N (5.1 in 3.9..5.6 mmol/L): {trend}"
    );
    assert_eq!(pt["status"], json!("ok"), "trend status must be ok: {trend}");
    Ok(())
}

/// CR 4964162955: clearing both `printed_unit` and `unit_ucum` on a received FHIR row sets
/// `basis.unit_cleared = true` so `explicit_ucum` returns `None`, `source_fhir` stays untouched,
/// nothing is judged against the old bounds, and `rederive` makes 0 changes.
#[tokio::test]
async fn clearing_unit_on_fhir_row_stays_cleared_through_rederive_and_does_not_judge_old_bounds() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");

    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {
                "resource": {
                    "resourceType": "Patient",
                    "id": "alex-rivera",
                    "name": [{"text": "Alex Rivera"}],
                    "birthDate": "2008-12-07"
                }
            },
            {
                "resource": {
                    "resourceType": "Observation",
                    "id": "fhir-clear-unit-cr",
                    "status": "final",
                    "category": [{"coding": [{"code": "laboratory"}]}],
                    "code": {"text": "Unmapped Glucose Clear Unit"},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": AT18,
                    "valueQuantity": {
                        "value": 150,
                        "unit": "mg/dL",
                        "system": "http://unitsofmeasure.org",
                        "code": "mg/dL"
                    },
                    "referenceRange": [{
                        "low": {"value": 70, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
                        "high": {"value": 100, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"}
                    }]
                }
            }
        ]
    });
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
    let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
    {
        let mut conn = a.rt.pool.acquire().await?;
        let profile = ownhealth_core::access::get_profile(&mut conn, pid)
            .await?
            .ok_or_else(|| anyhow::anyhow!("profile"))?;
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, "r10-cr-clear-unit", "FHIR")
            .await?;
        tx.commit().await?;
    }
    let item_id: Uuid = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and status = 'open' order by created_at desc limit 1",
    )
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?;

    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item_id}/accept"),
        json!({"edits": {"printed_unit": null, "unit_ucum": null, "loinc": "2345-7"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "clear unit accept: {out}");

    let row = fixpoint_row(&a, pid, "Unmapped Glucose Clear Unit").await?;
    assert_eq!(row.printed_unit, None);
    assert_eq!(row.unit_ucum, None);
    assert_eq!(
        row.basis().map(|b| b.unit_cleared),
        Some(true),
        "clearing unit on FHIR row must set basis.unit_cleared = true: {:?}",
        row.basis()
    );
    assert_eq!(
        row.interpretation, None,
        "cleared-unit row must not be judged against old mg/dL bounds"
    );
    assert_eq!(
        row.source_resource()["valueQuantity"]["code"],
        json!("mg/dL"),
        "source_fhir must stay untouched"
    );
    {
        let mut conn = a.rt.pool.acquire().await?;
        assert_eq!(
            ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?,
            0,
            "rederive must not revive the cleared FHIR unit"
        );
    }
    Ok(())
}

/// CR 4964162870: a reviewer's unit correction on a non-lab FHIR observation (`70000 g` -> `70 kg`)
/// records `carried_ucum` on `ref_basis` so `value_ucum` and the trend view read the corrected
/// unit instead of the original `g` code from `source_fhir`.
#[tokio::test]
async fn non_lab_fhir_unit_correction_records_carried_ucum_for_trend_bounds() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");

    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {
                "resource": {
                    "resourceType": "Patient",
                    "id": "alex-rivera",
                    "name": [{"text": "Alex Rivera"}],
                    "birthDate": "2008-12-07"
                }
            },
            {
                "resource": {
                    "resourceType": "Observation",
                    "id": "fhir-weight-g-to-kg",
                    "status": "final",
                    "category": [{"coding": [{"code": "vital-signs"}]}],
                    "code": {"text": "Unmapped Weight Vital"},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": AT18,
                    "valueQuantity": {
                        "value": 70000,
                        "unit": "g",
                        "system": "http://unitsofmeasure.org",
                        "code": "g"
                    },
                    "referenceRange": [{
                        "low": {"value": 60000, "unit": "g", "system": "http://unitsofmeasure.org", "code": "g"},
                        "high": {"value": 80000, "unit": "g", "system": "http://unitsofmeasure.org", "code": "g"}
                    }]
                }
            }
        ]
    });
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
    let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
    {
        let mut conn = a.rt.pool.acquire().await?;
        let profile = ownhealth_core::access::get_profile(&mut conn, pid)
            .await?
            .ok_or_else(|| anyhow::anyhow!("profile"))?;
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, "r10-cr-nonlab-unit", "FHIR")
            .await?;
        tx.commit().await?;
    }
    let item_id: Uuid = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and status = 'open' order by created_at desc limit 1",
    )
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?;

    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item_id}/accept"),
        json!({"edits": {"value_num": "70", "printed_unit": "kg", "unit_ucum": "kg", "loinc": "29463-7", "alias_group": "body_weight"}}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "non-lab unit edit accept: {out}");

    let row = fixpoint_row(&a, pid, "Unmapped Weight Vital").await?;
    assert_eq!(
        row.basis().and_then(|b| b.carried_ucum.as_deref()),
        Some("kg"),
        "non-lab FHIR unit correction must record carried_ucum kg: {:?}",
        row.basis()
    );
    let stored_ucum = ownhealth_normalize::value_ucum(
        ownhealth_normalize::ValueSource::stored(true, &row, None),
        ownhealth_normalize::ReviewedUnit::Stored,
    );
    assert_eq!(stored_ucum.as_deref(), Some("kg"));
    let (s, trend) = get(
        &a,
        "alex",
        "/profiles/alex/trend?code=body_weight&units=as_reported&window=all",
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "weight trend: {trend}");
    let pt = trend["points"]
        .as_array()
        .and_then(|pts| pts.first())
        .expect("weight trend point");
    assert_eq!(
        pt["ref_low"],
        json!(60.0),
        "weight trend ref_low must be 60 kg: {trend}"
    );
    assert_eq!(
        pt["ref_high"],
        json!(80.0),
        "weight trend ref_high must be 80 kg: {trend}"
    );

    // CR 4978580733: when the reviewer changes 70000 g -> 70 kg AND supplies replacement bounds
    // 60 - 80 kg, the judge must store a typed basis in kg (not g) so trend and FHIR both read kg.
    let bundle2 = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {
                "resource": {
                    "resourceType": "Patient",
                    "id": "alex-rivera",
                    "name": [{"text": "Alex Rivera"}],
                    "birthDate": "2008-12-07"
                }
            },
            {
                "resource": {
                    "resourceType": "Observation",
                    "id": "weight-g-replaced-bounds",
                    "status": "final",
                    "category": [{"coding": [{"code": "vital-signs"}]}],
                    "code": {"text": "Unmapped Weight Replaced Bounds"},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": AT18,
                    "valueQuantity": {
                        "value": 70000,
                        "unit": "g",
                        "system": "http://unitsofmeasure.org",
                        "code": "g"
                    },
                    "referenceRange": [{
                        "low": {"value": 60000, "unit": "g", "system": "http://unitsofmeasure.org", "code": "g"},
                        "high": {"value": 80000, "unit": "g", "system": "http://unitsofmeasure.org", "code": "g"}
                    }]
                }
            }
        ]
    });
    let file2 = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle2)?, false)?;
    let doc2 = synthetic_doc(&a, "en", "application/fhir+json").await?;
    {
        let mut conn = a.rt.pool.acquire().await?;
        let profile = ownhealth_core::access::get_profile(&mut conn, pid)
            .await?
            .ok_or_else(|| anyhow::anyhow!("profile"))?;
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        ownhealth_ingest_structured::fhir::import_read(
            &mut tx,
            &file2,
            &profile,
            doc2,
            "r12-cr-nonlab-replaced-bounds",
            "FHIR",
        )
        .await?;
        tx.commit().await?;
    }
    let item_id2: Uuid = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and status = 'open' order by created_at desc limit 1",
    )
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?;
    let (s, out) = post(
        &a,
        "alex",
        &format!("/review/{item_id2}/accept"),
        json!({"edits": {
            "value_num": "70",
            "printed_unit": "kg",
            "unit_ucum": "kg",
            "ref_low": "60",
            "ref_high": "80",
            "printed_ref_range": "60 - 80",
            "loinc": "29463-7",
            "alias_group": "body_weight"
        }}),
    )
    .await?;
    assert_eq!(s, StatusCode::OK, "non-lab replaced bounds accept: {out}");
    let row2 = fixpoint_row(&a, pid, "Unmapped Weight Replaced Bounds").await?;
    assert_eq!(
        row2.basis()
            .map(|b| (b.source, b.unit.as_deref(), b.carried_ucum.as_deref())),
        Some((
            ownhealth_core::observations::BoundsSource::Typed,
            Some("kg"),
            Some("kg")
        )),
        "replacement vital-sign bounds must store a Typed basis in kg: {:?}",
        row2.basis()
    );
    Ok(())
}

/// CR 4964162945: vital-sign range text with an `mmHg` suffix is validated against the
/// authoritative UCUM code `mm[Hg]` (reviewer edit or strict-UCUM received code), not an
/// unreadable display string like `"custom pressure"`.
#[tokio::test]
async fn vital_sign_range_text_with_mmhg_tail_validates_against_authoritative_ucum_code() -> R {
    use ownhealth_core::fhir::{Received, ValuePart};
    use ownhealth_core::observations::{Edited, EffectiveTiming, ObservationIn, judged};

    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let at = chrono::DateTime::parse_from_rfc3339(AT18)?;
    let timing = EffectiveTiming::exact(at);
    let mut conn = a.rt.pool.acquire().await?;

    let mut obs = ObservationIn::from_json(json!({
        "profile_id": pid,
        "category": "vital-signs",
        "source_kind": "clinical",
        "printed_name": "Systolic BP",
        "printed_value": "118",
        "value_num": "118",
        "printed_unit": "custom pressure",
        "printed_ref_range": "100 - 130 mmHg",
        "ref_low": "100",
        "ref_high": "130",
        "alias_group": "bp_systolic",
        "derivation_version": "r10",
        "effective_at": AT18,
    }))?;
    obs.fhir = Some(Received::new(json!({
        "resourceType": "Observation",
        "valueQuantity": {
            "value": 118,
            "unit": "custom pressure",
            "system": "http://unitsofmeasure.org",
            "code": "mm[Hg]"
        }
    })));
    let edited = Edited {
        bounds: true,
        ..Edited::default()
    };
    let ok = judged(
        &mut conn,
        obs.clone(),
        timing,
        Some(ValuePart::of_import_ref(None)),
        &edited,
    )
    .await;
    assert!(
        ok.is_ok(),
        "vital-sign 100 - 130 mmHg must validate against strict-UCUM received code mm[Hg]: {ok:?}"
    );

    // Non-strict-UCUM code ("custom") must still be refused when display is unreadable.
    obs.fhir = Some(Received::new(json!({
        "resourceType": "Observation",
        "valueQuantity": {
            "value": 118,
            "unit": "custom pressure",
            "system": "http://unitsofmeasure.org",
            "code": "custom"
        }
    })));
    let bad = judged(&mut conn, obs, timing, Some(ValuePart::of_import_ref(None)), &edited).await;
    assert!(
        bad.is_err(),
        "vital-sign 100 - 130 mmHg must be rejected when received code fails strict parse_ucum"
    );
    Ok(())
}

/// Round 11 Major A: an unreadable received FHIR code beside a readable display unit
/// (`103/uL` + `10³/uL`, and `Mil/mcL` + `M/uL`) must NEVER fall back to the display unit on
/// review accept, rederive, or manual correction: `value_canonical` stays `None` (no silent
/// conversion) and `rederive` makes 0 diffs.
#[tokio::test]
async fn unreadable_received_code_beside_readable_display_never_silently_converts() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");

    for (tag, id, loinc, name, value, code, display, forbidden_ucum) in [
        (
            "r11-ma-wbc",
            "obs-103-ul",
            "6690-2",
            "WBC Unreadable Code",
            7.5,
            "103/uL",
            "10³/uL",
            "10*3/uL",
        ),
        (
            "r11-ma-rbc",
            "obs-mil-mcl",
            "789-8",
            "RBC Unreadable Code",
            4.8,
            "Mil/mcL",
            "M/uL",
            "10*6/uL",
        ),
    ] {
        let bundle = json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [
                {
                    "resource": {
                        "resourceType": "Patient",
                        "id": "alex-rivera",
                        "name": [{"text": "Alex Rivera"}],
                        "birthDate": "2008-12-07"
                    }
                },
                {
                    "resource": {
                        "resourceType": "Observation",
                        "id": id,
                        "status": "final",
                        "category": [{"coding": [{"code": "laboratory"}]}],
                        "code": {"coding": [{"system": "http://loinc.org", "code": loinc}], "text": name},
                        "subject": {"reference": "Patient/alex-rivera"},
                        "effectiveDateTime": AT18,
                        "valueQuantity": {
                            "value": value,
                            "unit": display,
                            "system": "http://unitsofmeasure.org",
                            "code": code
                        }
                    }
                }
            ]
        });
        let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
        let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
        {
            let mut conn = a.rt.pool.acquire().await?;
            let profile = ownhealth_core::access::get_profile(&mut conn, pid)
                .await?
                .ok_or_else(|| anyhow::anyhow!("profile"))?;
            let mut tx = sqlx::Connection::begin(&mut *conn).await?;
            ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, tag, "FHIR").await?;
            tx.commit().await?;
        }
        let item_id: Uuid = sqlx::query_scalar(
            "select id from review_item where profile_id = $1 and status = 'open' order by created_at desc limit 1",
        )
        .bind(pid)
        .fetch_one(&a.rt.pool)
        .await?;

        // 1. Review accept unedited: must NOT silently convert display unit into forbidden_ucum.
        let (s, out) = post(&a, "alex", &format!("/review/{item_id}/accept"), json!({})).await?;
        assert_eq!(s, StatusCode::OK, "accept {tag}: {out}");
        let accepted = fixpoint_row(&a, pid, name).await?;
        assert_ne!(
            accepted.unit_ucum.as_deref(),
            Some(forbidden_ucum),
            "{tag}: review accept must not replace unreadable code {code} with display {display}"
        );
        assert_eq!(
            accepted.value_canonical, None,
            "{tag}: review accept must not silently convert unreadable code {code}"
        );

        // 2. Rederive: must produce 0 diffs and keep value_canonical == None.
        {
            let mut conn = a.rt.pool.acquire().await?;
            assert_eq!(
                ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?,
                0,
                "{tag}: rederive must produce 0 diffs for unreadable code {code}"
            );
        }

        // 3. Manual correction keeping printed unit unchanged: must NOT silently convert display.
        let manual_name = format!("{name} Note");
        let (s, out) = post(
            &a,
            "alex",
            "/profiles/alex/manual-observations",
            json!({
                "name": manual_name,
                "value": value.to_string(),
                "unit": display,
                "effective_at": AT18,
                "corrects": accepted.id,
                "reason": "note-only manual edit"
            }),
        )
        .await?;
        assert_eq!(s, StatusCode::CREATED, "manual edit {tag}: {out}");
        let after_manual = fixpoint_row(&a, pid, &manual_name).await?;
        assert_ne!(
            after_manual.unit_ucum.as_deref(),
            Some(forbidden_ucum),
            "{tag}: manual correction must not replace unreadable code {code} with display {display}"
        );
        assert_eq!(
            after_manual.value_canonical, None,
            "{tag}: manual correction must not silently convert unreadable code {code}"
        );
    }

    // CR 4978580701: a whitespace-only received FHIR `valueQuantity.code` ("   ") beside a
    // readable display ("mg/dL") must be treated as absent during initial derivation so import
    // derives "mg/dL" and rederive produces 0 diffs.
    let blank_code_bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {
                "resource": {
                    "resourceType": "Patient",
                    "id": "alex-rivera",
                    "name": [{"text": "Alex Rivera"}],
                    "birthDate": "2008-12-07"
                }
            },
            {
                "resource": {
                    "resourceType": "Observation",
                    "id": "obs-blank-code",
                    "status": "final",
                    "category": [{"coding": [{"code": "laboratory"}]}],
                    "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}], "text": "Glucose Blank Code"},
                    "subject": {"reference": "Patient/alex-rivera"},
                    "effectiveDateTime": AT18,
                    "valueQuantity": {
                        "value": 92,
                        "unit": "mg/dL",
                        "system": "http://unitsofmeasure.org",
                        "code": "   "
                    }
                }
            }
        ]
    });
    let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&blank_code_bundle)?, false)?;
    let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
    {
        let mut conn = a.rt.pool.acquire().await?;
        let profile = ownhealth_core::access::get_profile(&mut conn, pid)
            .await?
            .ok_or_else(|| anyhow::anyhow!("profile"))?;
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, "r12-blank-code", "FHIR").await?;
        tx.commit().await?;
    }
    let blank_item: (Uuid, Value) = sqlx::query_as(
        "select id, payload from review_item where profile_id = $1 and status = 'open' order by created_at desc limit 1",
    )
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(
        blank_item.1["observation"]["unit_ucum"].as_str(),
        Some("mg/dL"),
        "whitespace-only received code must fall back to display mg/dL on initial derivation: {}",
        blank_item.1
    );
    assert!(
        blank_item.1["observation"]["value_canonical"].is_string(),
        "whitespace-only received code must derive canonical value on initial derivation: {}",
        blank_item.1
    );
    let (s, out) = post(&a, "alex", &format!("/review/{}/accept", blank_item.0), json!({})).await?;
    assert_eq!(s, StatusCode::OK, "accept blank-code: {out}");
    let blank_row = fixpoint_row(&a, pid, "Glucose Blank Code").await?;
    assert_eq!(
        blank_row.unit_ucum.as_deref(),
        Some("mg/dL"),
        "whitespace-only received code must keep display mg/dL after accept"
    );
    assert!(
        blank_row.value_canonical.is_some(),
        "whitespace-only received code must keep canonical value after accept"
    );
    {
        let mut conn = a.rt.pool.acquire().await?;
        assert_eq!(
            ownhealth_normalize::rederive(&mut conn, Some(pid), None).await?,
            0,
            "rederive must produce 0 diffs for whitespace-only received code"
        );
    }
    Ok(())
}

#[tokio::test]
async fn only_a_planned_visit_can_start_on_a_future_day() -> R {
    let a = app().await?;
    let path = "/profiles/alex/records/visit";
    let tomorrow = chrono::Utc::now().date_naive().succ_opt().expect("tomorrow");
    let start = format!("{tomorrow}T12:00:00Z");
    for status in [Value::Null, json!("completed"), json!("cancelled")] {
        let body = json!({"period_start": start, "visit_status": status});
        let (s, refused) = post(&a, "alex", path, body).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    }
    let planned = json!({"period_start": start, "visit_status": "planned"});
    let (s, saved) = post(&a, "alex", path, planned).await?;
    assert_eq!(s, StatusCode::CREATED, "{saved}");
    let uri = format!("{path}/{}/correct", saved["id"].as_str().expect("id"));
    let (s, refused) = post(&a, "alex", &uri, json!({"period_start": start, "visit_status": null})).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    Ok(())
}

/// A visit later today can already fall on tomorrow in UTC, which is how its stored start comes back.
/// Correcting another field keeps the start, so the day is not checked again; a new start still is.
#[tokio::test]
async fn a_correction_that_keeps_the_start_of_a_visit_does_not_check_its_day_again() -> R {
    use chrono::Timelike;
    // 23:59 today, one minute west of UTC, is midnight UTC tomorrow: stay clear of both midnights
    let second = chrono::Utc::now().num_seconds_from_midnight();
    if !(120..86_280).contains(&second) {
        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
    }
    let a = app().await?;
    let path = "/profiles/alex/records/visit";
    let today = chrono::Utc::now().date_naive();
    let tonight = format!("{today}T23:59:00-00:01");
    let body = json!({"period_start": tonight, "visit_status": "completed"});
    let (s, saved) = post(&a, "alex", path, body).await?;
    assert_eq!(s, StatusCode::CREATED, "{saved}");
    let stored = saved["detail"]["period_start"].clone();
    let tomorrow = today.succ_opt().expect("tomorrow");
    assert!(
        stored
            .as_str()
            .is_some_and(|start| start.starts_with(&tomorrow.to_string())),
        "the stored start reads as tomorrow in UTC: {saved}"
    );

    let uri = format!("{path}/{}/correct", saved["id"].as_str().expect("id"));
    let same_start = json!({"period_start": stored, "visit_status": "completed", "provider_name": "Synthetic clinic"});
    let (s, corrected) = post(&a, "alex", &uri, same_start).await?;
    assert_eq!(s, StatusCode::CREATED, "a correction that keeps the start: {corrected}");
    assert_eq!(corrected["detail"]["provider_name"], "Synthetic clinic");
    assert_eq!(corrected["detail"]["period_start"], stored);

    let uri = format!("{path}/{}/correct", corrected["id"].as_str().expect("id"));
    let moved = json!({"period_start": format!("{tomorrow}T09:00:00Z"), "visit_status": "completed"});
    let (s, refused) = post(&a, "alex", &uri, moved).await?;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a new start on a future day: {refused}"
    );
    Ok(())
}

/// The same rule for a change an agent proposes. The day of a planned visit, or of one saved before
/// visits had a status, was never checked as a day it took place, so neither becomes completed by
/// keeping its start.
#[test]
fn a_visit_patch_checks_the_day_only_of_a_new_start_or_a_planned_visit() {
    use ownhealth_core::records::prepare_record_patch;
    let ahead = chrono::Utc::now().date_naive() + chrono::Days::new(2);
    let patch = |status: Option<&str>, fields: Value| {
        let previous = json!({"period_start": format!("{ahead}T00:00:00+00:00"), "visit_status": status});
        prepare_record_patch(
            "visit",
            Uuid::from_u128(1),
            previous.as_object(),
            fields.as_object().expect("fields"),
        )
    };
    let kept = patch(Some("completed"), json!({"provider_name": "Synthetic clinic"}));
    assert!(kept.is_ok(), "a patch that keeps the start: {kept:?}");
    assert!(patch(Some("completed"), json!({"period_start": format!("{ahead}T10:00:00Z")})).is_err());
    assert!(patch(Some("planned"), json!({"visit_status": "completed"})).is_err());
    let kept = patch(None, json!({"provider_name": "Synthetic clinic"}));
    assert!(kept.is_ok(), "a visit with no status keeps its start: {kept:?}");
    for status in ["completed", "cancelled"] {
        let settled = patch(None, json!({"visit_status": status}));
        assert!(settled.is_err(), "no status to {status} on a future day: {settled:?}");
    }
}

#[tokio::test]
async fn a_visit_correction_keeps_omitted_plan_fields_but_honours_explicit_nulls() -> R {
    let a = app().await?;
    let path = "/profiles/alex/records/visit";
    let start = "2025-02-03T09:30:00Z";
    let visit = json!({
        "period_start": start, "prep": "Bring notes", "visit_status": "cancelled", "outcome": "Rescheduled"
    });
    let (s, first) = post(&a, "alex", path, visit).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    let uri = format!("{path}/{}/correct", first["id"].as_str().expect("id"));
    let correction = json!({"period_start": start, "provider_name": "Synthetic clinic"});
    let (s, second) = post(&a, "alex", &uri, correction).await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    for field in ["prep", "visit_status", "outcome"] {
        assert_eq!(second["detail"][field], first["detail"][field], "{second}");
    }
    let id = second["id"].as_str().expect("id");
    assert_eq!(encounter_status(&a, id).await?, "cancelled");
    let clear = json!({"period_start": start, "prep": null, "visit_status": null, "outcome": null});
    let (s, third) = post(&a, "alex", &format!("{path}/{id}/correct"), clear).await?;
    assert_eq!(s, StatusCode::CREATED, "{third}");
    for field in ["prep", "visit_status", "outcome"] {
        assert!(third["detail"][field].is_null(), "{third}");
    }
    assert_eq!(
        encounter_status(&a, third["id"].as_str().expect("id")).await?,
        "finished"
    );
    Ok(())
}

/// A visit keeps what to prepare, whether it took place and what came of it (#419). A planned visit
/// exports as a planned FHIR Encounter, a completed one as finished. A status outside planned,
/// completed and cancelled is refused, and a visit with none of the three reads as before.
#[tokio::test]
async fn a_visit_holds_its_preparation_status_and_outcome() -> R {
    let a = app().await?;
    let planned = json!({
        "period_start": "2025-02-03T09:30:00+01:00", "provider_name": "Synthetic clinic",
        "reason_text": "Yearly check", "prep": "Bring the last lab report", "visit_status": "planned"
    });
    let (s, first) = post(&a, "alex", "/profiles/alex/records/visit", planned.clone()).await?;
    assert_eq!(s, StatusCode::CREATED, "{first}");
    assert_eq!(first["detail"]["prep"], "Bring the last lab report", "{first}");
    assert_eq!(first["detail"]["visit_status"], "planned");
    assert_eq!(first["detail"]["outcome"], Value::Null);
    let id = first["id"].as_str().unwrap_or_default().to_string();
    assert_eq!(encounter_status(&a, &id).await?, "planned");

    let mut done = planned.clone();
    done["visit_status"] = json!("completed");
    done["outcome"] = json!("Repeat the blood test in six months");
    done["reason"] = json!("the visit took place");
    let uri = format!("/profiles/alex/records/visit/{id}/correct");
    let (s, second) = post(&a, "alex", &uri, done).await?;
    assert_eq!(s, StatusCode::CREATED, "{second}");
    assert_eq!(second["detail"]["visit_status"], "completed");
    assert_eq!(second["detail"]["outcome"], "Repeat the blood test in six months");
    assert_eq!(second["detail"]["prep"], "Bring the last lab report");
    assert_eq!(
        encounter_status(&a, second["id"].as_str().unwrap_or_default()).await?,
        "finished"
    );

    let mut wrong = planned.clone();
    wrong["visit_status"] = json!("missed");
    let (s, refused) = post(&a, "alex", "/profiles/alex/records/visit", wrong).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");

    let plain = json!({"period_start": "2026-05-12T10:00:00+00:00", "reason_text": "Knee pain"});
    let (s, old) = post(&a, "alex", "/profiles/alex/records/visit", plain).await?;
    assert_eq!(s, StatusCode::CREATED, "{old}");
    assert_eq!(old["detail"]["visit_status"], Value::Null);
    assert_eq!(
        encounter_status(&a, old["id"].as_str().unwrap_or_default()).await?,
        "finished"
    );
    Ok(())
}

/// The status of the FHIR Encounter stored with visit `id`.
async fn encounter_status(a: &App, id: &str) -> anyhow::Result<String> {
    let id: uuid::Uuid = id.parse()?;
    Ok(
        sqlx::query_scalar("select fhir->>'status' from encounter where id = $1")
            .bind(id)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

/// Issue 593: the texts that print no unit, as every other reader takes them.
const NO_UNIT: [&str; 3] = ["-", "--", "."];

/// Queue `name` of `category`, 70 in `printed` with the code `ucum`, for a person to review.
async fn queue_typed_unit(
    a: &App,
    category: &str,
    name: &str,
    printed: Option<&str>,
    ucum: Option<&str>,
) -> anyhow::Result<Uuid> {
    use ownhealth_core::review::{ReviewItemIn, create_item};
    let pid = a.family.profile("alex");
    let mut conn = a.rt.pool.acquire().await?;
    Ok(create_item(
        &mut conn,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(pid),
            kind: "candidate_row".into(),
            payload: json!({
                "src": serde_json::to_value(ownhealth_core::provenance::SrcIn {
                    profile_id: Some(pid),
                    ..ownhealth_core::provenance::SrcIn::new("manual")
                })?,
                "observation": {
                    "profile_id": pid, "category": category, "printed_name": name, "printed_value": "70",
                    "value_num": "70", "printed_unit": printed, "unit_ucum": ucum,
                    "alias_group": "synthetic_593", "derivation_version": "test", "effective_at": AT18,
                }
            }),
            ..Default::default()
        },
    )
    .await?)
}

/// What is wrong with the unit `row` stored after a placeholder was typed as its code.
fn placeholder_faults(what: &str, row: &ownhealth_core::observations::Observation, printed: &str) -> Vec<String> {
    let absent = |u: Option<&str>| u.is_some_and(|u| NO_UNIT.contains(&u.trim()));
    let carried = row.basis().and_then(|b| b.carried_ucum.clone());
    let mut faults = Vec::new();
    if absent(row.unit_ucum.as_deref()) {
        faults.push(format!("{what}: unit_ucum is {:?}", row.unit_ucum));
    }
    if absent(carried.as_deref()) {
        faults.push(format!("{what}: carried_ucum is {carried:?}"));
    }
    if row.printed_unit.as_deref() != Some(printed) {
        faults.push(format!(
            "{what}: printed_unit {printed:?} became {:?}",
            row.printed_unit
        ));
    }
    faults
}

/// Accept `item` with `edits`: the stored row, or the refusal as a fault.
async fn accept_typed_unit(
    a: &App,
    item: Uuid,
    name: &str,
    edits: Value,
) -> anyhow::Result<Result<ownhealth_core::observations::Observation, String>> {
    let (s, out) = post(a, "alex", &format!("/review/{item}/accept"), json!({"edits": edits})).await?;
    if s != StatusCode::OK {
        return Ok(Err(format!("{name}: answered {s}: {out}")));
    }
    Ok(Ok(current_by_name(a, name).await?))
}

#[tokio::test]
async fn i593_a_placeholder_typed_alone_is_no_unit() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let mut faults = Vec::new();
    for (i, code) in NO_UNIT.iter().enumerate() {
        let name = format!("Synthetic alone {i}");
        let item = queue_typed_unit(&a, "vital-signs", &name, Some("kg"), Some("kg")).await?;
        match accept_typed_unit(&a, item, &name, json!({"unit_ucum": code})).await? {
            Ok(row) => faults.extend(placeholder_faults(&format!("alone {code}"), &row, "kg")),
            Err(refused) => faults.push(refused),
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
    Ok(())
}

#[tokio::test]
async fn i593_a_placeholder_typed_beside_a_display_unit_is_no_code() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let mut faults = Vec::new();
    for (i, code) in NO_UNIT.iter().enumerate() {
        let name = format!("Synthetic beside {i}");
        let item = queue_typed_unit(&a, "vital-signs", &name, Some("g"), Some("g")).await?;
        match accept_typed_unit(&a, item, &name, json!({"printed_unit": "kg", "unit_ucum": code})).await? {
            Ok(row) => faults.extend(placeholder_faults(&format!("beside {code}"), &row, "kg")),
            Err(refused) => faults.push(refused),
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
    Ok(())
}

#[tokio::test]
async fn i593_a_placeholder_typed_on_a_received_result_keeps_its_unit() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let pid = a.family.profile("alex");
    let mut faults = Vec::new();
    for (i, code) in NO_UNIT.iter().enumerate() {
        let name = format!("Synthetic received {i}");
        let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [
            {"resource": {"resourceType": "Patient", "id": "alex-rivera", "name": [{"text": "Alex Rivera"}],
                          "birthDate": "2008-12-07"}},
            {"resource": {"resourceType": "Observation", "id": format!("i593-{i}"), "status": "final",
                "category": [{"coding": [{"code": "vital-signs"}]}], "code": {"text": name},
                "subject": {"reference": "Patient/alex-rivera"}, "effectiveDateTime": AT18,
                "valueQuantity": {"value": 70, "unit": "kg", "system": "http://unitsofmeasure.org", "code": "kg"}}}
        ]});
        let file = ownhealth_ingest_structured::fhir::read(&serde_json::to_vec(&bundle)?, false)?;
        let doc = synthetic_doc(&a, "en", "application/fhir+json").await?;
        {
            let mut conn = a.rt.pool.acquire().await?;
            let profile = ownhealth_core::access::get_profile(&mut conn, pid)
                .await?
                .ok_or_else(|| anyhow::anyhow!("profile"))?;
            let mut tx = sqlx::Connection::begin(&mut *conn).await?;
            ownhealth_ingest_structured::fhir::import_read(&mut tx, &file, &profile, doc, &format!("i593-{i}"), "FHIR")
                .await?;
            tx.commit().await?;
        }
        let item: Uuid = sqlx::query_scalar(
            "select id from review_item where profile_id = $1 and status = 'open' \
             and payload->'observation'->>'printed_name' = $2",
        )
        .bind(pid)
        .bind(&name)
        .fetch_one(&a.rt.pool)
        .await?;
        match accept_typed_unit(&a, item, &name, json!({"unit_ucum": code})).await? {
            Ok(row) => faults.extend(placeholder_faults(&format!("received {code}"), &row, "kg")),
            Err(refused) => faults.push(refused),
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
    Ok(())
}

/// The hand correction has a display unit only: whatever it stores as printed, the code is never one.
#[tokio::test]
async fn i593_a_placeholder_in_a_hand_correction_is_no_code() -> R {
    let a = app().await?;
    let mut faults = Vec::new();
    for (i, code) in NO_UNIT.iter().enumerate() {
        let name = format!("Synthetic corrected {i}");
        let body = json!({"name": name, "value": "70", "unit": "kg", "date": "2026-03-01", "category": "vital-signs"});
        let (s, first) = post(&a, "alex", "/profiles/alex/manual-observations", body.clone()).await?;
        assert_eq!(s, StatusCode::CREATED, "{first}");
        let edit = merge(&body, json!({"unit": code, "corrects": first["id"], "reason": "typo"}));
        let (s, out) = post(&a, "alex", "/profiles/alex/manual-observations", edit).await?;
        assert_eq!(s, StatusCode::CREATED, "{out}");
        let row = current_by_name(&a, &name).await?;
        // the person typed this text as the printed unit: only the codes are checked
        faults.extend(placeholder_faults(&format!("corrected {code}"), &row, code));
    }
    assert!(faults.is_empty(), "{faults:#?}");
    Ok(())
}

/// A valid code typed on a vital sign is stored, an explicit null clears the unit, and a laboratory
/// result refuses a placeholder as a code it cannot read.
#[tokio::test]
async fn i593_a_valid_code_a_null_and_a_lab_result_are_read_as_before() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let mut stored = Vec::new();
    for (name, code) in [("Synthetic valid", json!("kg")), ("Synthetic cleared", Value::Null)] {
        let item = queue_typed_unit(&a, "vital-signs", name, Some("g"), Some("g")).await?;
        let row = accept_typed_unit(&a, item, name, json!({"unit_ucum": code}))
            .await?
            .map_err(anyhow::Error::msg)?;
        stored.push((row.unit_ucum, row.printed_unit));
    }
    assert_eq!(stored, [(Some("kg".into()), Some("kg".into())), (None, None)]);
    for (i, code) in NO_UNIT.iter().enumerate() {
        let name = format!("Synthetic lab {i}");
        let item = queue_typed_unit(&a, "laboratory", &name, Some("mg/dL"), Some("mg/dL")).await?;
        let (s, out) = post(
            &a,
            "alex",
            &format!("/review/{item}/accept"),
            json!({"edits": {"unit_ucum": code}}),
        )
        .await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{code}: {out}");
        assert!(out.to_string().contains("is not a UCUM unit we read"), "{code}: {out}");
    }
    Ok(())
}

/// An item queued with a placeholder as its code, before the import read one as no code: however it
/// is accepted, it stores what an item queued with no code stores.
#[tokio::test]
async fn i593_an_item_queued_with_a_placeholder_code_is_stored_as_one_with_none() -> R {
    ownhealth_ingest_structured::register_judge();
    let a = app().await?;
    let edits = [
        json!({}),
        json!({"unit_ucum": "-"}),
        json!({"unit_ucum": null}),
        json!({"unit_ucum": ""}),
        json!({"printed_unit": "g", "unit_ucum": "-"}),
    ];
    let mut faults = Vec::new();
    for (i, edit) in edits.into_iter().enumerate() {
        let mut rows = Vec::new();
        for (queued, code) in [("placeholder", Some("-")), ("no code", None)] {
            let name = format!("Synthetic queued {i} {queued}");
            let item = queue_typed_unit(&a, "vital-signs", &name, Some("kg"), code).await?;
            let row = accept_typed_unit(&a, item, &name, edit.clone())
                .await?
                .map_err(anyhow::Error::msg)?;
            rows.push((
                row.printed_unit,
                row.unit_ucum,
                row.ref_basis,
                row.fhir["valueQuantity"].clone(),
            ));
        }
        let printed = edit["printed_unit"].as_str().unwrap_or("kg");
        if rows[0] != rows[1] || rows[0].0.as_deref() != Some(printed) || rows[0].1.is_some() {
            faults.push(format!("{edit}: {rows:?}"));
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
    Ok(())
}

/// A row stored with a placeholder as its code: a correction that keeps its value and unit does not
/// copy the placeholder to the new version.
#[tokio::test]
async fn i593_a_correction_does_not_copy_a_stored_placeholder_code() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let mut faults = Vec::new();
    for (i, code) in NO_UNIT.iter().enumerate() {
        let name = format!("Synthetic stored {i}");
        let old = commit_observation(
            &mut *a.rt.pool.acquire().await?,
            &ObservationIn::from_json(json!({
                "profile_id": a.family.profile("alex"), "category": "vital-signs", "printed_name": name,
                "printed_value": "70", "value_num": "70", "printed_unit": "kg", "unit_ucum": code,
                "alias_group": ownhealth_normalize::resolve::unmapped_group(&ownhealth_normalize::tables::fold(&name), None),
                "derivation_version": "test", "effective_at": AT18
            }))?,
            &SrcRef::New(SrcIn::manual(None)),
            CommitOptions::new("person"),
        )
        .await?;
        let edit = json!({"name": name, "value": "70", "unit": "kg", "date": "2026-03-01",
                          "category": "vital-signs", "corrects": old.id, "reason": "typo"});
        let (s, out) = post(&a, "alex", "/profiles/alex/manual-observations", edit).await?;
        assert_eq!(s, StatusCode::CREATED, "{out}");
        let row = current_by_name(&a, &name).await?;
        assert_ne!(row.id, old.id);
        faults.extend(placeholder_faults(&format!("stored {code}"), &row, "kg"));
        if row.fhir["valueQuantity"]["code"] == json!(code) {
            faults.push(format!("stored {code}: exported as {}", row.fhir["valueQuantity"]));
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
    Ok(())
}
