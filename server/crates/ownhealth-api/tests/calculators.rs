//! REST: `GET /api/profiles/{p}/calculators`, the ownhealth.calculators/v1 document in one language.
//! Alex calls over HTTP through dev auth; Sam (a viewer of Alex, read:summary only) is refused.

#[path = "../../ownhealth-rules/tests/common/mod.rs"]
mod common;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use ownhealth_api::routes::calculators;
use ownhealth_core::Runtime;
use ownhealth_core::access::Principal;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

async fn env() -> anyhow::Result<(common::Seeded, tempfile::TempDir, Runtime, Router)> {
    common::install_fake_genome();
    let s = common::seeded().await?;
    let dir = tempfile::tempdir()?;
    let mut settings = s.db.settings(dir.path())?;
    settings.dev_auth = true;
    let rt = Runtime::with_pool(settings, s.pool().clone())?;
    let app = Router::new()
        .nest("/api", ownhealth_api::router())
        .with_state(rt.clone());
    Ok((s, dir, rt, app))
}

async fn get(app: &Router, uri: &str) -> anyhow::Result<(StatusCode, Value)> {
    let res = app.clone().oneshot(Request::get(uri).body(Body::empty())?).await?;
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await?;
    Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
}

#[tokio::test]
async fn the_owner_reads_results_with_their_inputs_in_both_languages() -> R {
    let (s, _dir, _rt, app) = env().await?;
    let (st, en) = get(&app, "/api/profiles/alex/calculators?as_of=2026-11-07&lang=en").await?;
    assert_eq!(st, StatusCode::OK, "{en}");
    let (_, es) = get(&app, "/api/profiles/alex/calculators?as_of=2026-11-07&lang=es").await?;
    assert_eq!(en["calculators_hash"], es["calculators_hash"]);
    let egfr: Vec<&Value> = en["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["id"] == "ckd_epi_2021_cr")
        .collect();
    let last = egfr.last().copied().cloned().unwrap_or_default();
    assert_eq!(last["status"], "ok");
    assert_eq!(last["name"], "eGFR (CKD-EPI 2021, creatinine)");
    assert_eq!(last["inputs"][0]["group"], "creatinine");
    assert!(last["inputs"][0]["src"].as_str().is_some_and(|s| s.starts_with("src_")));
    let es_cys = es["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i["id"] == "ckd_epi_2021_cr_cys")
        .cloned()
        .unwrap_or_default();
    assert_eq!(es_cys["text"], "Sin calcular: el registro no tiene cistatina C.");
    let audits: i64 = sqlx::query_scalar(
        "select count(*) from audit_event where tool = 'GET /api/profiles/{p}/calculators' and resource_type = 'calculators' \
         and resource_ids[1] = $1",
    )
    .bind(en["calculators_hash"].as_str().unwrap_or_default())
    .fetch_one(s.pool())
    .await?;
    assert_eq!(audits, 2);
    let (bad, _) = get(&app, "/api/profiles/alex/calculators?as_of=yesterday").await?;
    assert_eq!(bad, StatusCode::UNPROCESSABLE_ENTITY);
    Ok(())
}

#[tokio::test]
async fn a_viewer_without_read_labs_is_refused() -> R {
    let (s, _dir, rt, _app) = env().await?;
    let user = s.user("sam");
    let household: Uuid = sqlx::query_scalar("select household_id from app_user where id = $1")
        .bind(user)
        .fetch_one(s.pool())
        .await?;
    let sam = Principal::session(user, household);
    let refused = calculators::calculators(&rt, &sam, "alex", None, None).await;
    let res = axum::response::IntoResponse::into_response(refused.err().ok_or_else(|| anyhow::anyhow!("allowed"))?);
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    Ok(())
}

/// SCORE2 and PREVENT read conditions, medicines and vitals: a token with read:labs and read:vitals
/// but no read:records sees each as not assessed for its scope, and no statin, condition or src of
/// them anywhere in the body. The same call with read:records shows the statin, so the check can fail.
#[tokio::test]
async fn a_token_without_read_records_sees_no_condition_or_medicine_in_a_risk_result() -> R {
    let (s, _dir, rt, _app) = env().await?;
    let user = s.user("alex");
    let household: Uuid = sqlx::query_scalar("select household_id from app_user where id = $1")
        .bind(user)
        .fetch_one(s.pool())
        .await?;
    let token = |scopes: &[&str]| {
        let mut p = Principal::session(user, household);
        p.kind = ownhealth_core::access::PrincipalKind::Token;
        p.scopes = ownhealth_core::access::scope_set(scopes);
        p
    };
    let read = |p: Principal| {
        let rt = rt.clone();
        async move {
            calculators::calculators(&rt, &p, "alex", None, Some("en"))
                .await
                .map_err(|_| anyhow::anyhow!("refused"))
        }
    };
    let all = read(token(&["read:summary", "read:labs", "read:vitals", "read:records"])).await?;
    assert!(all.to_string().contains("src_m02"), "the control sees the statin");
    let doc = read(token(&["read:summary", "read:labs", "read:vitals"])).await?;
    let body = doc.to_string();
    for hidden in [
        "src_m02",
        "\"statin\"",
        "antihypertensive",
        "\"diabetes\"",
        "smoking_status",
    ] {
        assert!(!body.contains(hidden), "{hidden} in {body}");
    }
    let risk: Vec<&Value> = doc["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| {
            ["score2", "score2_op", "prevent_cvd", "prevent_ascvd"].contains(&i["id"].as_str().unwrap_or_default())
        })
        .collect();
    assert!(!risk.is_empty());
    for it in risk {
        assert_eq!(
            (it["status"].as_str(), it["reason_code"].as_str()),
            (Some("not_assessed"), Some("scope_missing")),
            "{it}"
        );
        assert_eq!(it["reason"]["scopes"], serde_json::json!(["read:records"]));
        assert_eq!(it["inputs"], serde_json::json!([]));
        assert_eq!(
            it["text"],
            "Not computed: this access does not include read:records, and the risk equation reads conditions, medicines and vital signs."
        );
    }
    // the lab calculators are unchanged
    assert!(
        doc["items"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|i| i["id"] == "ckd_epi_2021_cr" && i["status"] == "ok")
    );
    Ok(())
}

/// A `lang` the registry does not hold is refused; an empty one counts as absent, as on every REST
/// route.
#[tokio::test]
async fn a_lang_outside_the_registry_is_refused_and_an_empty_one_reads_the_default() -> R {
    let (_s, _dir, _rt, app) = env().await?;
    let (st, b) = get(&app, "/api/profiles/alex/calculators?as_of=2026-11-07&lang=xx").await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{b}");
    assert_eq!(b["detail"][0]["type"], "literal_error", "{b}");
    assert_eq!(b["detail"][0]["loc"], serde_json::json!(["query", "lang"]), "{b}");
    let (st, b) = get(&app, "/api/profiles/alex/calculators?as_of=2026-11-07&lang=").await?;
    assert_eq!((st, &b["lang"]), (StatusCode::OK, &serde_json::json!("es")), "{b}");
    Ok(())
}

/// Complete Alex's synthetic lab draw and record the two vital inputs for risk calculations.
async fn seed_risk_inputs(s: &common::Seeded) -> R {
    let alex = s.pid("alex");
    let (document, src): (Option<Uuid>, String) =
        sqlx::query_as("select document_id, src_id from observation where profile_id = $1 limit 1")
            .bind(alex)
            .fetch_one(s.pool())
            .await?;
    sqlx::query(
        "insert into observation (profile_id, category, document_id, source_kind, printed_name, printed_value, \
         printed_unit, value_num, value_code, alias_group, unit_ucum, derivation_version, effective_at, src_id, accepted_by, fhir) \
         select $1, 'vital-signs', $2, 'clinical', group_name, printed, unit, num, code, group_name, unit, \
         'test', '2026-09-14T08:00:00Z', $3, 'import', '{}' from (values \
           ('total_cholesterol', '212', 'mg/dL', 212::numeric, null::text), \
           ('hdl_c', '52', 'mg/dL', 52, null), \
           ('bp_systolic', '131', 'mm[Hg]', 131, null), \
           ('smoking_status', 'Never smoked', null, null, '266919005') \
         ) as inputs(group_name, printed, unit, num, code)",
    )
    .bind(alex)
    .bind(document)
    .bind(src)
    .execute(s.pool())
    .await?;
    Ok(())
}

async fn create_condition(app: &Router, condition: Value) -> R {
    let request = Request::post("/api/profiles/alex/records/condition")
        .header("content-type", "application/json")
        .body(Body::from(condition.to_string()))?;
    let response = app.clone().oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::CREATED, "{condition}");
    Ok(())
}

fn risk(doc: &Value, id: &str) -> Value {
    doc["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["id"] == id)
        .unwrap_or_else(|| panic!("{id} missing"))
        .clone()
}

fn risk_input<'a>(item: &'a Value, group: &str) -> &'a Value {
    item["inputs"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|input| input["group"] == group)
        .unwrap_or_else(|| panic!("{group} missing in {item}"))
}

#[tokio::test]
async fn cardiovascular_regression_diabetes_in_remission_still_changes_risk() -> R {
    let (s, _dir, _rt, app) = env().await?;
    seed_risk_inputs(&s).await?;
    let url = "/api/profiles/alex/calculators?as_of=2026-11-07&lang=en";
    let (status, baseline) = get(&app, url).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(risk(&baseline, "score2")["status"], "ok");

    let mut diabetes = json!({
        "text": "Type 2 diabetes", "clinical_status": "remission", "verification_status": "confirmed",
        "onset": "2020-01-01"
    });
    create_condition(&app, diabetes.clone()).await?;
    let (status, remission) = get(&app, url).await?;
    assert_eq!(status, StatusCode::OK);

    diabetes["clinical_status"] = json!("active");
    create_condition(&app, diabetes).await?;
    let (status, active) = get(&app, url).await?;
    assert_eq!(status, StatusCode::OK);
    for id in ["prevent_cvd", "prevent_ascvd"] {
        let before = risk(&baseline, id);
        let in_remission = risk(&remission, id);
        assert_eq!(risk_input(&before, "diabetes")["value"], "not_recorded");
        assert_eq!(in_remission["status"], "ok", "{in_remission}");
        assert_eq!(risk_input(&in_remission, "diabetes")["value"], "recorded", "{id}");
        assert_ne!(in_remission["value"], before["value"], "{id}");
        assert_eq!(in_remission["value"], risk(&active, id)["value"], "{id}");
    }
    let score2 = risk(&remission, "score2");
    assert_eq!(score2["reason_code"], "outside_score2_scope", "{score2}");
    assert_eq!(score2["reason"]["condition"], "diabetes");
    assert!(score2.get("value").is_none());
    Ok(())
}

#[tokio::test]
async fn cardiovascular_regression_historical_score2_respects_ckd_end() -> R {
    let (s, _dir, _rt, app) = env().await?;
    seed_risk_inputs(&s).await?;
    create_condition(
        &app,
        json!({
            "text": "Chronic kidney disease", "clinical_status": "resolved", "verification_status": "confirmed",
            "onset": "2020-01-01", "abatement": "2026-11-10"
        }),
    )
    .await?;

    for (date, input) in [("2026-11-07", "recorded"), ("2026-11-11", "not_recorded")] {
        let (status, doc) = get(&app, &format!("/api/profiles/alex/calculators?as_of={date}&lang=en")).await?;
        assert_eq!(status, StatusCode::OK);
        let score2 = risk(&doc, "score2");
        assert_eq!(risk_input(&score2, "ckd")["value"], input, "CKD on {date}");
        if input == "recorded" {
            assert_eq!(score2["reason_code"], "outside_score2_scope", "{score2}");
            assert_eq!(score2["reason"]["condition"], "ckd");
            assert!(score2.get("value").is_none());
        } else {
            assert_eq!(score2["status"], "ok", "{score2}");
            assert!(score2.get("value").is_some());
        }
    }
    Ok(())
}
