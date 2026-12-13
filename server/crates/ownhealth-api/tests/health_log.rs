//! HTTP API tests for health log records: doses taken or skipped (core-data-28).

use axum::body::Body;
use http::{Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use tower::ServiceExt;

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

async fn grant(a: &App, who: &str, role: &str, categories: &[&str]) -> R {
    let mut c = a.rt.pool.acquire().await?;
    sqlx::query(
        "insert into profile_grant (user_id, profile_id, role, categories, granted_by) values ($1, $2, $3, $4, $5) \
         on conflict (user_id, profile_id) do update set role = $3, categories = $4",
    )
    .bind(a.family.user(who))
    .bind(a.family.profile("alex"))
    .bind(role)
    .bind(categories.iter().map(ToString::to_string).collect::<Vec<_>>())
    .bind(a.family.user("alex"))
    .execute(&mut *c)
    .await?;
    Ok(())
}

fn id(v: &Value) -> String {
    v["id"].as_str().expect("id").to_string()
}

#[tokio::test]
async fn doses_log_a_partial_dose_and_a_skip_and_correct_as_a_patch() -> R {
    let a = app().await?;
    let (st, course) = post(
        &a,
        "alex",
        "/profiles/alex/records/medication",
        json!({"kind": "medication", "name": "Synthetic ibuprofen", "strength": "400 mg",
               "med_status": "active", "started": "2026-03-01"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{course}");
    let course = id(&course);

    let (st, half) = post(
        &a,
        "alex",
        "/profiles/alex/dose-events",
        json!({"course_id": course, "dose_state": "taken", "scheduled_at": "2026-03-02T08:00:00+01:00",
               "occurred_at": "2026-03-02T08:20:00+01:00", "dose": 0.5, "unit": "tablet"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{half}");
    assert_eq!(half["kind"], "dose_event");
    assert_eq!(half["medicine"], "Synthetic ibuprofen");
    assert_eq!(half["course_id"], course);
    assert_eq!(half["dose"], json!(0.5));
    let (st, skip) = post(
        &a,
        "alex",
        "/profiles/alex/dose-events",
        json!({"course_id": course, "dose_state": "skipped", "scheduled_at": "2026-03-02T20:00:00+01:00",
               "reason": "felt fine"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{skip}");
    assert_eq!(skip["reason"], "felt fine");

    let (st, list) = get(&a, "alex", "/profiles/alex/dose-events").await?;
    assert_eq!(st, StatusCode::OK, "{list}");
    let items = list["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], id(&skip));

    // A correction names only what changes.
    let (st, fixed) = post(
        &a,
        "alex",
        &format!("/profiles/alex/dose-events/{}/correct", id(&half)),
        json!({"dose": 1, "reason": "with food", "correction_reason": "it was a whole tablet"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{fixed}");
    assert_eq!(fixed["dose"], json!(1));
    assert_eq!(fixed["unit"], "tablet");
    assert_eq!(fixed["reason"], "with food");
    assert_eq!(fixed["course_id"], course);
    assert_eq!(fixed["supersedes"], id(&half));

    let (st, all) = get(&a, "alex", "/profiles/alex/dose-events?history=1").await?;
    assert_eq!(st, StatusCode::OK);
    let all = all["items"].as_array().expect("items");
    assert_eq!(all.len(), 3);
    assert!(
        all.iter()
            .any(|r| r["status"] == "superseded" && r["status_reason"] == "it was a whole tablet")
    );

    let (st, gone) = post(
        &a,
        "alex",
        &format!("/profiles/alex/dose-events/{}/retract", id(&skip)),
        json!({"reason": "logged twice"}),
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{gone}");
    assert_eq!(gone["status"], "retracted");
    let (st, missing) = post(
        &a,
        "alex",
        &format!("/profiles/alex/dose-events/{}/retract", id(&fixed)),
        json!({}),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{missing}");

    // Errors name the field and the allowed values.
    let (st, bad) = post(
        &a,
        "alex",
        "/profiles/alex/dose-events",
        json!({"medicine": "Synthetic ibuprofen", "dose_state": "maybe", "occurred_at": "2026-03-02T08:00:00Z"}),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let message = bad["detail"]["message"].as_str().unwrap_or_default().to_string();
    assert!(
        message.contains("dose_state") && message.contains("taken, skipped, unknown"),
        "{bad}"
    );
    let (st, bad) = post(
        &a,
        "alex",
        "/profiles/alex/dose-events",
        json!({"medicine": "Synthetic ibuprofen", "dose_state": "taken", "scheduled_at": "2026-03-02T08:00:00Z"}),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    Ok(())
}

#[tokio::test]
async fn a_dose_of_a_private_course_stays_private_and_tokens_cannot_write() -> R {
    let a = app().await?;
    let (st, course) = post(
        &a,
        "alex",
        "/profiles/alex/records/medication",
        json!({"kind": "medication", "name": "Synthetic sertraline", "med_status": "active",
               "sensitivity": ["mental_health"]}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{course}");
    let (st, dose) = post(
        &a,
        "alex",
        "/profiles/alex/dose-events",
        json!({"course_id": id(&course), "dose_state": "taken", "occurred_at": "2026-03-02T08:00:00Z"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{dose}");
    assert_eq!(
        dose["sensitivity"],
        json!(["mental_health"]),
        "the course's label carries over"
    );

    // Sam reads records without read:sensitive: the dose does not exist for Sam.
    grant(&a, "sam", "viewer", &["read:records"]).await?;
    let (st, list) = get(&a, "sam", "/profiles/alex/dose-events").await?;
    assert_eq!(st, StatusCode::OK, "{list}");
    assert!(list["items"].as_array().expect("items").is_empty());
    let (st, _) = get(&a, "sam", &format!("/profiles/alex/dose-events/{}", id(&dose))).await?;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // A writer without read:sensitive who links nothing can log, but cannot add a label.
    grant(&a, "sam", "caregiver", &["read:records"]).await?;
    let (st, own) = post(
        &a,
        "sam",
        "/profiles/alex/dose-events",
        json!({"medicine": "Synthetic paracetamol", "dose_state": "taken", "occurred_at": "2026-03-03T08:00:00Z"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{own}");
    let (st, labelled) = post(
        &a,
        "sam",
        "/profiles/alex/dose-events",
        json!({"medicine": "Synthetic paracetamol", "dose_state": "taken", "occurred_at": "2026-03-03T08:00:00Z",
               "sensitivity": ["mental_health"]}),
    )
    .await?;
    assert_eq!(st, StatusCode::FORBIDDEN, "{labelled}");
    let (st, relink) = post(
        &a,
        "sam",
        &format!("/profiles/alex/dose-events/{}/correct", id(&own)),
        json!({"course_id": id(&course)}),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{relink}");
    assert_eq!(relink["detail"]["code"], "link_read_only", "{relink}");

    // Tokens read nothing here and write nothing: an agent proposes through MCP.
    let pat = {
        let mut c = a.rt.pool.acquire().await?;
        create_token(
            &mut c,
            &TokenIn {
                user_id: a.family.user("alex"),
                label: "assistant",
                scopes: vec!["read:records".into(), "write:propose".into()],
                profile_ids: vec![a.family.profile("alex")],
                default_profile: Some(a.family.profile("alex")),
                days: 7,
                identity_mode: "full",
                lang: "en",
                units: "si",
            },
        )
        .await?
        .plaintext
    };
    let req = Request::post("/profiles/alex/dose-events")
        .header(header::AUTHORIZATION, format!("Bearer {pat}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"medicine": "Synthetic paracetamol", "dose_state": "taken", "occurred_at": "2026-03-03T08:00:00Z"})
                .to_string(),
        ))?;
    let (st, _) = send(&a, req).await?;
    assert_eq!(st, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn pregnancies_keep_an_uncertain_start_and_only_readers_of_sensitive_records_see_them() -> R {
    let a = app().await?;
    let (st, episode) = post(
        &a,
        "alex",
        "/profiles/alex/pregnancy-episodes",
        json!({"start_on": "2026-03-01", "start_precision": "month", "estimated_due_on": "2026-12-05",
               "dating_source": "lmp"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{episode}");
    assert_eq!(episode["kind"], "pregnancy_episode");
    assert_eq!(
        episode["sensitivity"],
        json!(["reproductive"]),
        "always labelled, though none was sent"
    );
    assert_eq!(episode["start_precision"], "month");

    // A month-precision start is the first of the month: the error names the field.
    let (st, bad) = post(
        &a,
        "alex",
        "/profiles/alex/pregnancy-episodes",
        json!({"start_on": "2026-03-17", "start_precision": "month"}),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    assert!(
        bad["detail"]["message"]
            .as_str()
            .unwrap_or_default()
            .starts_with("start_on:"),
        "{bad}"
    );
    let (st, bad) = post(
        &a,
        "alex",
        "/profiles/alex/pregnancy-episodes",
        json!({"estimated_due_on": "2026-12-05", "outcome": "sometimes"}),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    assert!(
        bad["detail"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("live_birth, miscarriage, termination, stillbirth, ectopic, other, unknown"),
        "{bad}"
    );

    let (st, ended) = post(
        &a,
        "alex",
        &format!("/profiles/alex/pregnancy-episodes/{}/correct", id(&episode)),
        json!({"ended_on": "2026-11-30", "outcome": "live_birth", "sensitivity": [],
               "correction_reason": "born"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{ended}");
    assert_eq!(ended["estimated_due_on"], "2026-12-05", "kept");
    assert_eq!(
        ended["sensitivity"],
        json!(["reproductive"]),
        "a label is never dropped"
    );
    let (st, all) = get(&a, "alex", "/profiles/alex/pregnancy-episodes?history=1").await?;
    assert_eq!(st, StatusCode::OK, "{all}");
    assert_eq!(all["items"].as_array().map(Vec::len), Some(2));

    // Without read:sensitive the reader is refused outright, never shown an empty list.
    grant(&a, "sam", "viewer", &["read:records"]).await?;
    let (st, refused) = get(&a, "sam", "/profiles/alex/pregnancy-episodes").await?;
    assert_eq!(st, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["detail"]["code"], "insufficient_scope", "{refused}");
    assert_eq!(refused["detail"]["message"], "This needs read:sensitive.", "{refused}");
    assert!(!refused.to_string().contains("2026-"), "{refused}");
    let (st, _) = get(&a, "sam", &format!("/profiles/alex/pregnancy-episodes/{}", id(&ended))).await?;
    assert_eq!(st, StatusCode::FORBIDDEN);
    grant(&a, "sam", "caregiver", &["read:records"]).await?;
    let (st, _) = post(
        &a,
        "sam",
        "/profiles/alex/pregnancy-episodes",
        json!({"estimated_due_on": "2027-01-01"}),
    )
    .await?;
    assert_eq!(st, StatusCode::FORBIDDEN, "writing one needs read:sensitive too");
    // The dose list for the same reader is unchanged: an ordinary kind still lists.
    let (st, _) = get(&a, "sam", "/profiles/alex/dose-events").await?;
    assert_eq!(st, StatusCode::OK);

    grant(&a, "sam", "viewer", &["read:records", "read:sensitive"]).await?;
    let (st, list) = get(&a, "sam", "/profiles/alex/pregnancy-episodes").await?;
    assert_eq!(st, StatusCode::OK, "{list}");
    let items = list["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["outcome"], "live_birth");
    Ok(())
}

#[tokio::test]
async fn labelling_a_course_protects_earlier_doses_and_their_review_queue() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::records::{RecordIn, supersede_record};
    use ownhealth_core::review::{ReviewItemIn, create_item};
    let a = app().await?;
    let pid = a.family.profile("alex");
    let (_, course) = post(
        &a,
        "alex",
        "/profiles/alex/records/medication",
        json!({"kind":"medication","name":"Synthetic medicine"}),
    )
    .await?;
    let (status, dose) = post(
        &a,
        "alex",
        "/profiles/alex/dose-events",
        json!({"course_id":id(&course),"dose_state":"taken","occurred_at":"2026-03-02T08:00:00Z"}),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{dose}");
    let mut c = a.rt.pool.acquire().await?;
    let held = create_item(
        &mut c,
        &ReviewItemIn {
            kind: "fhir_unmapped".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(pid),
            payload: json!({"projection":"health_log","record_kind":"dose_event","supersedes":id(&dose),
            "record":{"medicine":"Synthetic medicine","sensitivity":[]}}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    grant(&a, "sam", "caregiver", &["read:records"]).await?;
    let user = ownhealth_core::access::Principal::session(a.family.user("sam"), a.family.household_id);
    let permission = ownhealth_core::access::effective_permission(&mut c, &user, pid).await?;
    let item = ownhealth_core::review::get_item(&mut c, held).await?.expect("held");
    assert!(ownhealth_mcp::review_shown::opens_document(&mut c, &item, &permission).await?);
    let replacement = RecordIn::from_json(
        "medication",
        json!({"profile_id":pid,"name":"Synthetic medicine","sensitivity":["mental_health"]}),
    )?;
    supersede_record(
        &mut c,
        id(&course).parse()?,
        &replacement,
        &SrcRef::New(SrcIn::manual(Some(a.family.user("alex")))),
        "person",
        "private",
    )
    .await?;
    let path = format!("/profiles/alex/dose-events/{}", id(&dose));
    assert_eq!(get(&a, "sam", &path).await?.0, StatusCode::NOT_FOUND);
    assert_eq!(
        get(&a, "sam", "/profiles/alex/dose-events?history=1").await?.1["items"],
        json!([])
    );
    assert_eq!(get(&a, "alex", &path).await?.1["sensitivity"], json!(["mental_health"]));
    assert!(!ownhealth_mcp::review_shown::opens_document(&mut c, &item, &permission).await?);
    assert_eq!(
        ownhealth_mcp::review_shown::count_shown_on_profile(&mut c, &permission).await?,
        0
    );
    Ok(())
}
