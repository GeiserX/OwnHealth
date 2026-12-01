//! HTTP API tests for appointments and supplement plans (MCP v2 lane J).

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

#[tokio::test]
async fn appointments_crud_history_and_visit_link() -> R {
    let a = app().await?;

    // Create a visit on Alex's profile to link on completion.
    let (st, visit) = post(
        &a,
        "alex",
        "/profiles/alex/records/visit",
        json!({
            "period_start": "2027-02-12T10:30:00+01:00",
            "period_end": "2027-02-12T11:15:00+01:00",
            "provider_name": "Dr. Rivera",
            "reason_text": "Annual review"
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{visit}");
    let visit_id = visit["id"].as_str().expect("id string").to_string();

    // Add a planned appointment.
    let (st, created) = post(
        &a,
        "alex",
        "/profiles/alex/appointments",
        json!({
            "title": "Review with Dr. Rivera",
            "starts_at": "2027-02-12T10:30:00+01:00",
            "ends_at": "2027-02-12T11:15:00+01:00",
            "provider": "Dr. Rivera",
            "location": "North Clinic",
            "prep": "Bring the April report."
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    assert_eq!(created["kind"], "appointment");
    assert_eq!(created["appointment_status"], "planned");
    assert_eq!(created["status"], "current");
    assert_eq!(created["prep"], "Bring the April report.");
    let v1_id = created["id"].as_str().expect("id string").to_string();

    // Read by ID.
    let (st, fetched) = get(&a, "alex", &format!("/profiles/alex/appointments/{v1_id}")).await?;
    assert_eq!(st, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["id"], v1_id);

    // Correct to completed and link the visit.
    let (st, v2) = post(
        &a,
        "alex",
        &format!("/profiles/alex/appointments/{v1_id}/correct"),
        json!({
            "title": "Review with Dr. Rivera",
            "starts_at": "2027-02-12T10:30:00+01:00",
            "ends_at": "2027-02-12T11:15:00+01:00",
            "appointment_status": "completed",
            "provider": "Dr. Rivera",
            "location": "North Clinic",
            "prep": "Bring the April report.",
            "visit_id": visit_id,
            "reason": "visit completed"
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{v2}");
    assert_eq!(v2["appointment_status"], "completed");
    assert_eq!(v2["visit_id"], visit_id);
    assert_eq!(v2["supersedes"], v1_id);
    let v2_id = v2["id"].as_str().expect("id string").to_string();

    // List current vs history=true.
    let (st, list_cur) = get(&a, "alex", "/profiles/alex/appointments").await?;
    assert_eq!(st, StatusCode::OK, "{list_cur}");
    assert_eq!(list_cur["items"].as_array().expect("items array").len(), 1);
    assert_eq!(list_cur["items"][0]["id"], v2_id);

    let (st, list_all) = get(&a, "alex", "/profiles/alex/appointments?history=true").await?;
    assert_eq!(st, StatusCode::OK, "{list_all}");
    assert_eq!(list_all["items"].as_array().expect("items array").len(), 2);
    assert_eq!(list_all["items"][0]["status"], "current");
    assert_eq!(list_all["items"][1]["status"], "superseded");

    // Retract v2.
    let (st, retracted) = post(
        &a,
        "alex",
        &format!("/profiles/alex/appointments/{v2_id}/retract"),
        json!({ "reason": "entered on wrong profile" }),
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{retracted}");
    assert_eq!(retracted["status"], "retracted");
    assert_eq!(retracted["status_reason"], "entered on wrong profile");

    let (st, empty) = get(&a, "alex", "/profiles/alex/appointments").await?;
    assert_eq!(st, StatusCode::OK, "{empty}");
    assert!(empty["items"].as_array().expect("items array").is_empty());
    Ok(())
}

#[tokio::test]
async fn supplement_plans_crud_course_link_and_validation() -> R {
    let a = app().await?;

    // Existing medication count before any supplement plan writes.
    let (st, meds_before) = get(&a, "alex", "/profiles/alex/records/medication").await?;
    assert_eq!(st, StatusCode::OK, "{meds_before}");

    // Add a supplement course to link.
    let (st, course) = post(
        &a,
        "alex",
        "/profiles/alex/records/medication",
        json!({
            "kind": "supplement",
            "name": "Omega-3",
            "strength": "1000 mg",
            "med_status": "active",
            "started": "2027-01-10"
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{course}");
    let course_id = course["id"].as_str().expect("id string").to_string();

    let (st, meds_with_course) = get(&a, "alex", "/profiles/alex/records/medication").await?;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        meds_with_course["items"].as_array().expect("items array").len(),
        meds_before["items"].as_array().expect("items array").len() + 1
    );

    // Add a supplement plan.
    let (st, v1) = post(
        &a,
        "alex",
        "/profiles/alex/supplement-plans",
        json!({
            "name": "Omega-3",
            "decision": "planned",
            "dose_text": "1000 mg",
            "schedule_text": "daily with dinner",
            "reason_text": "Triglyceride support",
            "starts_on": "2027-01-15",
            "ends_on": "2027-06-15"
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{v1}");
    assert_eq!(v1["kind"], "supplement_plan");
    assert_eq!(v1["decision"], "planned");
    let v1_id = v1["id"].as_str().expect("id string").to_string();

    // Correct to taking and link course.
    let (st, v2) = post(
        &a,
        "alex",
        &format!("/profiles/alex/supplement-plans/{v1_id}/correct"),
        json!({
            "name": "Omega-3",
            "decision": "taking",
            "dose_text": "1000 mg",
            "schedule_text": "daily with dinner",
            "reason_text": "Started course",
            "starts_on": "2027-01-15",
            "course_id": course_id,
            "reason": "started taking"
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{v2}");
    assert_eq!(v2["decision"], "taking");
    assert_eq!(v2["course_id"], course_id);
    assert_eq!(v2["supersedes"], v1_id);
    let v2_id = v2["id"].as_str().expect("id string").to_string();

    // Read by ID.
    let (st, fetched) = get(&a, "alex", &format!("/profiles/alex/supplement-plans/{v2_id}")).await?;
    assert_eq!(st, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["course_id"], course_id);

    // Retract v2.
    let (st, retracted) = post(
        &a,
        "alex",
        &format!("/profiles/alex/supplement-plans/{v2_id}/retract"),
        json!({ "reason": "stopped" }),
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "{retracted}");
    assert_eq!(retracted["status"], "retracted");

    // Medication list is completely untouched by supplement plan changes.
    let (st, meds_after) = get(&a, "alex", "/profiles/alex/records/medication").await?;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(meds_after, meds_with_course);

    // Validation failures return 422.
    let (st, _) = post(
        &a,
        "alex",
        "/profiles/alex/supplement-plans",
        json!({
            "name": "Bad dates",
            "decision": "planned",
            "starts_on": "2027-05-10",
            "ends_on": "2027-05-01"
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let (st, _) = post(
        &a,
        "alex",
        "/profiles/alex/appointments",
        json!({
            "title": "Prep too long",
            "starts_at": "2027-05-10T10:00:00Z",
            "prep": "x".repeat(4001)
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    Ok(())
}

#[tokio::test]
async fn tokens_cannot_bypass_review_and_sensitivity_is_preserved() -> R {
    let a = app().await?;

    // Mint a PAT with read:records + write:propose.
    let pat = {
        let mut c = a.rt.pool.acquire().await?;
        let created = create_token(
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
        .await?;
        created.plaintext
    };

    // PAT is refused on REST routes (tokens work only on /mcp, where review applies).
    let req = Request::get("/profiles/alex/supplement-plans")
        .header(header::AUTHORIZATION, format!("Bearer {pat}"))
        .body(Body::empty())?;
    let (st, _) = send(&a, req).await?;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // PAT is refused on write endpoints (AI writes must go through MCP review).
    let req = Request::post("/profiles/alex/supplement-plans")
        .header(header::AUTHORIZATION, format!("Bearer {pat}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "name": "Vitamin D3",
                "decision": "planned"
            })
            .to_string(),
        ))?;
    let (st, _) = send(&a, req).await?;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let req = Request::post("/profiles/alex/appointments")
        .header(header::AUTHORIZATION, format!("Bearer {pat}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "title": "Lab draw",
                "starts_at": "2027-02-12T08:00:00Z"
            })
            .to_string(),
        ))?;
    let (st, _) = send(&a, req).await?;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Sensitivity on a correction is preserved when omitted.
    let (st, v1) = post(
        &a,
        "alex",
        "/profiles/alex/appointments",
        json!({
            "title": "Counseling",
            "starts_at": "2027-02-20T14:00:00Z",
            "sensitivity": ["mental_health"]
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{v1}");
    let v1_id = v1["id"].as_str().expect("id string").to_string();

    let (st, v2) = post(
        &a,
        "alex",
        &format!("/profiles/alex/appointments/{v1_id}/correct"),
        json!({
            "title": "Counseling follow-up",
            "starts_at": "2027-02-20T15:00:00Z",
            "reason": "moved one hour"
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{v2}");
    assert_eq!(v2["sensitivity"], json!(["mental_health"]));

    // A household member with read:records (and without read:sensitive) cannot see the sensitive appointment.
    {
        let mut c = a.rt.pool.acquire().await?;
        sqlx::query(
            "insert into profile_grant (user_id, profile_id, role, categories, granted_by)              values ($1, $2, 'viewer', array['read:records'], $3)              on conflict (user_id, profile_id) do update set role = 'viewer', categories = array['read:records']",
        )
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(a.family.user("alex"))
        .execute(&mut *c)
        .await?;
    }
    let (st, _) = get(
        &a,
        "sam",
        &format!("/profiles/alex/appointments/{}", v2["id"].as_str().expect("id string")),
    )
    .await?;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, sam_list) = get(&a, "sam", "/profiles/alex/appointments").await?;
    assert_eq!(st, StatusCode::OK, "{sam_list}");
    assert!(sam_list["items"].as_array().expect("items array").is_empty());
    Ok(())
}

#[tokio::test]
async fn profile_deletion_cleans_up_linked_appointments_and_supplement_plans() -> R {
    let a = app().await?;
    let sam = a.family.profile("sam");

    // Add a visit and a supplement course on Sam's profile.
    let (st, visit) = post(
        &a,
        "sam",
        "/profiles/sam/records/visit",
        json!({
            "period_start": "2027-04-01T09:00:00Z",
            "provider_name": "Dr. Vega",
            "reason_text": "Checkup"
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{visit}");
    let visit_id = visit["id"].as_str().expect("id string").to_string();

    let (st, course) = post(
        &a,
        "sam",
        "/profiles/sam/records/medication",
        json!({
            "kind": "supplement",
            "name": "Magnesium",
            "med_status": "active",
            "started": "2027-04-01"
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{course}");
    let course_id = course["id"].as_str().expect("id string").to_string();

    // Link an appointment and a supplement plan to them.
    let (st, appt) = post(
        &a,
        "sam",
        "/profiles/sam/appointments",
        json!({
            "title": "Checkup",
            "starts_at": "2027-04-01T09:00:00Z",
            "appointment_status": "completed",
            "visit_id": visit_id
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{appt}");

    let (st, plan) = post(
        &a,
        "sam",
        "/profiles/sam/supplement-plans",
        json!({
            "name": "Magnesium",
            "decision": "taking",
            "course_id": course_id
        }),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{plan}");

    // Deleting Sam's profile must succeed cleanly (no immutable-row trigger error).
    let mut c = a.rt.pool.acquire().await?;
    ownhealth_auth::household::delete_profile(&mut c, sam).await?;

    let remaining_appts: i64 = sqlx::query_scalar("select count(*) from appointment where profile_id = $1")
        .bind(sam)
        .fetch_one(&mut *c)
        .await?;
    let remaining_plans: i64 = sqlx::query_scalar("select count(*) from supplement_plan where profile_id = $1")
        .bind(sam)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(remaining_appts, 0);
    assert_eq!(remaining_plans, 0);
    Ok(())
}

#[tokio::test]
async fn corrections_can_keep_links_the_writer_cannot_see() -> R {
    let a = app().await?;
    {
        let mut c = a.rt.pool.acquire().await?;
        sqlx::query(
            "insert into profile_grant (user_id, profile_id, role, categories, granted_by) \
             values ($1, $2, 'caregiver', array['read:records'], $3) \
             on conflict (user_id, profile_id) do update set role = 'caregiver', categories = array['read:records']",
        )
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(a.family.user("alex"))
        .execute(&mut *c)
        .await?;
    }

    for (route, record_route, field, record, create, edit) in [
        (
            "appointments",
            "visit",
            "visit_id",
            json!({
                "period_start": "2027-02-20T14:00:00Z", "reason_text": "Synthetic private visit",
                "sensitivity": ["mental_health"]
            }),
            json!({
                "title": "Synthetic appointment", "starts_at": "2027-02-20T14:00:00Z",
                "appointment_status": "completed"
            }),
            json!({
                "title": "Synthetic revised appointment", "starts_at": "2027-02-20T14:00:00Z",
                "appointment_status": "completed"
            }),
        ),
        (
            "supplement-plans",
            "medication",
            "course_id",
            json!({
                "kind": "supplement", "name": "Synthetic private course",
                "sensitivity": ["mental_health"]
            }),
            json!({"name": "Synthetic plan", "decision": "planned"}),
            json!({"name": "Synthetic plan", "decision": "taking"}),
        ),
    ] {
        let records = format!("/profiles/alex/records/{record_route}");
        let (st, target) = post(&a, "alex", &records, record).await?;
        assert_eq!(st, StatusCode::CREATED, "{target}");
        let path = format!("/profiles/alex/{route}");
        let mut create = create;
        create[field] = target["id"].clone();
        let (st, previous) = post(&a, "alex", &path, create).await?;
        assert_eq!(st, StatusCode::CREATED, "{previous}");
        let previous_id = previous["id"].as_str().expect("id string");
        let detail = format!("{path}/{previous_id}");
        let (st, visible) = get(&a, "sam", &detail).await?;
        assert_eq!(st, StatusCode::OK, "{visible}");
        assert_eq!(visible[field], Value::Null);

        let mut explicit = edit.clone();
        explicit[field] = target["id"].clone();
        let correct = format!("{detail}/correct");
        let (st, response) = post(&a, "sam", &correct, explicit.clone()).await?;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
        explicit["keep_link"] = json!(true);
        let (st, response) = post(&a, "sam", &correct, explicit).await?;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{response}");

        let mut preserve = edit.clone();
        preserve["keep_link"] = json!(true);
        let (st, corrected) = post(&a, "sam", &correct, preserve).await?;
        assert_eq!(st, StatusCode::CREATED, "{corrected}");
        assert_eq!(corrected["supersedes"], previous_id);
        assert_eq!(corrected[field], Value::Null);
        let new_id = corrected["id"].as_str().expect("id string");
        let (st, owner) = get(&a, "alex", &format!("{path}/{new_id}")).await?;
        assert_eq!(st, StatusCode::OK, "{owner}");
        assert_eq!(owner[field], target["id"]);

        let mut unlink = edit;
        unlink[field] = Value::Null;
        let (st, unlinked) = post(&a, "alex", &format!("{path}/{new_id}/correct"), unlink).await?;
        assert_eq!(st, StatusCode::CREATED, "{unlinked}");
        assert_eq!(unlinked[field], Value::Null);
    }
    Ok(())
}
