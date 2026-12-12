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
async fn restricted_corrections_preserve_links_without_an_existence_oracle() -> R {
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

    let mut refusal = None;
    for (route, record_route, field, record, create, edit) in care_plan_cases() {
        let records = format!("/profiles/alex/records/{record_route}");
        let mut hidden = record.clone();
        hidden["sensitivity"] = json!(["mental_health"]);
        let (st, hidden) = post(&a, "alex", &records, hidden).await?;
        assert_eq!(st, StatusCode::CREATED, "{hidden}");
        let (st, visible) = post(&a, "alex", &records, record).await?;
        assert_eq!(st, StatusCode::CREATED, "{visible}");
        let hidden_id = hidden["id"].as_str().expect("id string");
        let path = format!("/profiles/alex/{route}");

        let mut correction_shape = None;
        for stored_link in [&hidden["id"], &visible["id"], &Value::Null] {
            let mut initial = create.clone();
            initial[field] = stored_link.clone();
            let (st, before) = post(&a, "alex", &path, initial).await?;
            assert_eq!(st, StatusCode::CREATED, "{before}");
            let reader_link = if stored_link == &hidden["id"] {
                &Value::Null
            } else {
                stored_link
            };
            let mut current = before;
            for keep_link in [None, Some(json!(false)), Some(json!(true)), Some(Value::Null)] {
                let id = current["id"].as_str().expect("id string");
                let mut payload = edit.clone();
                if let Some(keep) = keep_link {
                    payload["keep_link"] = keep;
                }
                let (st, corrected) = post(&a, "sam", &format!("{path}/{id}/correct"), payload).await?;
                assert_eq!(st, StatusCode::CREATED, "{corrected}");
                assert_eq!(corrected["supersedes"], id);
                assert_eq!(&corrected[field], reader_link);
                assert!(!corrected.to_string().contains(hidden_id));
                let mut shape = corrected.as_object().expect("object").clone();
                // Each correction creates a fresh version and source. Visible links stay visible.
                for varying in ["id", "recorded_at", "src", "supersedes", field] {
                    shape.shift_remove(varying);
                }
                assert_eq!(&shape, correction_shape.get_or_insert_with(|| shape.clone()));
                let id = corrected["id"].as_str().expect("id string");
                let (st, owner) = get(&a, "alex", &format!("{path}/{id}")).await?;
                assert_eq!(st, StatusCode::OK, "{owner}");
                assert_eq!(
                    &owner[field], stored_link,
                    "{route}: correction changed the stored {field}"
                );
                current = corrected;
            }

            let id = current["id"].as_str().expect("id string");
            let detail = format!("{path}/{id}");
            for explicit in [&Value::Null, &visible["id"], &hidden["id"], &json!("bad UUID")] {
                let mut payload = edit.clone();
                payload[field] = explicit.clone();
                let answer = post(&a, "sam", &format!("{detail}/correct"), payload.clone()).await?;
                assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", answer.1);
                assert_eq!(answer.1["detail"]["code"], "care_plan_link_read_only");
                assert!(!answer.1.to_string().contains(hidden_id));
                payload["keep_link"] = json!(true);
                assert_eq!(post(&a, "sam", &format!("{detail}/correct"), payload).await?, answer);
                assert_eq!(&answer, refusal.get_or_insert_with(|| answer.clone()));
                let (st, owner) = get(&a, "alex", &detail).await?;
                assert_eq!(st, StatusCode::OK, "{owner}");
                assert_eq!(owner["status"], "current");
                assert_eq!(&owner[field], stored_link);
            }
        }

        let (st, history) = get(&a, "sam", &format!("{path}?history=true")).await?;
        assert_eq!(st, StatusCode::OK, "{history}");
        assert_eq!(history["items"].as_array().expect("items").len(), 15);
        assert!(!history.to_string().contains(hidden_id), "{history}");
        let events: Vec<Value> = sqlx::query_scalar(
            "select to_jsonb(audit_event) from audit_event where actor_id = $1 and tool = 'care_plans'",
        )
        .bind(a.family.user("sam"))
        .fetch_all(&a.rt.pool)
        .await?;
        assert!(events.iter().any(|event| event["action"] == "read"));
        assert!(events.iter().any(|event| event["action"] == "correct"));
        assert!(events.iter().all(|event| !event.to_string().contains(hidden_id)));

        // Restricted writers can still add a care plan linked to a visible record.
        let mut linked = create;
        linked[field] = visible["id"].clone();
        let (st, added) = post(&a, "sam", &path, linked).await?;
        assert_eq!(st, StatusCode::CREATED, "{added}");
        assert_eq!(added[field], visible["id"]);

        // The owner can keep, clear or replace the same link.
        let mut current = added;
        for (change, expected) in [
            (json!({"keep_link": true}), &visible["id"]),
            (json!({(field): null}), &Value::Null),
            (json!({(field): hidden["id"]}), &hidden["id"]),
        ] {
            let id = current["id"].as_str().expect("id string");
            let mut payload = edit.clone();
            payload
                .as_object_mut()
                .expect("object")
                .extend(change.as_object().expect("object").clone());
            let (st, corrected) = post(&a, "alex", &format!("{path}/{id}/correct"), payload).await?;
            assert_eq!(st, StatusCode::CREATED, "{corrected}");
            assert_eq!(&corrected[field], expected);
            current = corrected;
        }
    }
    Ok(())
}

fn care_plan_cases() -> [(&'static str, &'static str, &'static str, Value, Value, Value); 2] {
    [
        (
            "appointments",
            "visit",
            "visit_id",
            json!({
                "period_start": "2027-02-20T14:00:00Z", "reason_text": "Synthetic private visit",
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
            }),
            json!({"name": "Synthetic plan", "decision": "planned"}),
            json!({"name": "Synthetic plan", "decision": "taking"}),
        ),
    ]
}

#[tokio::test]
async fn cross_profile_care_plan_ids_match_missing_and_stale_versions_conflict() -> R {
    let a = app().await?;
    let missing = uuid::Uuid::new_v4();
    for (route, records, field, record, add, edit) in care_plan_cases() {
        let path = format!("/profiles/alex/{route}");
        let foreign_path = format!("/profiles/sam/{route}");
        let (st, foreign) = post(&a, "sam", &foreign_path, add.clone()).await?;
        assert_eq!(st, StatusCode::CREATED, "{foreign}");
        let foreign_id = foreign["id"].as_str().expect("id string");
        let (st, foreign_link) = post(&a, "sam", &format!("/profiles/sam/records/{records}"), record).await?;
        assert_eq!(st, StatusCode::CREATED, "{foreign_link}");

        let absent = format!("{path}/{missing}");
        let other = format!("{path}/{foreign_id}");
        let missing_read = get(&a, "alex", &absent).await?;
        assert_eq!(missing_read.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&a, "alex", &other).await?, missing_read);
        let retract = json!({"reason": "synthetic correction"});
        for (suffix, payload) in [("correct", &edit), ("retract", &retract)] {
            let missing_answer = post(&a, "alex", &format!("{absent}/{suffix}"), payload.clone()).await?;
            assert_eq!(missing_answer.0, StatusCode::NOT_FOUND);
            assert_eq!(
                post(&a, "alex", &format!("{other}/{suffix}"), payload.clone()).await?,
                missing_answer
            );
        }

        let (st, current) = post(&a, "alex", &path, add.clone()).await?;
        assert_eq!(st, StatusCode::CREATED, "{current}");
        let id = current["id"].as_str().expect("id string");
        let correct = format!("{path}/{id}/correct");
        for (endpoint, mut payload) in [(&path, add), (&correct, edit.clone())] {
            payload[field] = json!(missing);
            let missing_answer = post(&a, "alex", endpoint, payload.clone()).await?;
            assert_eq!(missing_answer.0, StatusCode::UNPROCESSABLE_ENTITY);
            payload[field] = foreign_link["id"].clone();
            assert_eq!(post(&a, "alex", endpoint, payload).await?, missing_answer);
        }

        let (st, corrected) = post(&a, "alex", &correct, edit.clone()).await?;
        assert_eq!(st, StatusCode::CREATED, "{corrected}");
        assert_eq!(post(&a, "alex", &correct, edit).await?.0, StatusCode::CONFLICT);
        assert_eq!(
            post(&a, "alex", &format!("{path}/{id}/retract"), retract).await?.0,
            StatusCode::CONFLICT
        );
    }
    Ok(())
}

#[tokio::test]
async fn http_care_corrections_can_keep_retracted_links() -> R {
    let a = app().await?;
    for (route, record_kind, field, record, create, edit) in care_plan_cases() {
        let records = format!("/profiles/alex/records/{record_kind}");
        let (status, linked) = post(&a, "alex", &records, record).await?;
        assert_eq!(status, StatusCode::CREATED, "{linked}");
        let linked_id = linked["id"].as_str().expect("record id");

        let path = format!("/profiles/alex/{route}");
        let mut initial = create.clone();
        initial[field] = json!(linked_id);
        let (status, row) = post(&a, "alex", &path, initial).await?;
        assert_eq!(status, StatusCode::CREATED, "{row}");
        assert_eq!(row[field], linked_id);
        let id = row["id"].as_str().expect("care plan id");
        let correct = format!("{path}/{id}/correct");

        let (status, retracted) = post(
            &a,
            "alex",
            &format!("{records}/{linked_id}/retract"),
            json!({"reason": "Synthetic retraction"}),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{retracted}");
        assert_eq!(retracted["status"], "retracted");

        // Inheriting a historical link is distinct from assigning it to a new version.
        for (endpoint, mut payload) in [(&path, create), (&correct, edit.clone())] {
            payload[field] = json!(Uuid::new_v4());
            let missing = post(&a, "alex", endpoint, payload.clone()).await?;
            assert_eq!(missing.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", missing.1);
            payload[field] = json!(linked_id);
            assert_eq!(post(&a, "alex", endpoint, payload).await?, missing);
        }
        let mut keep = edit;
        keep["keep_link"] = json!(true);
        let (status, corrected) = post(&a, "alex", &correct, keep).await?;
        assert_eq!(status, StatusCode::CREATED, "{route}: {corrected}");
        assert_eq!(corrected["supersedes"], id);
        assert_eq!(corrected[field], linked_id);
    }
    Ok(())
}

#[tokio::test]
async fn writers_without_read_records_cannot_link_or_see_links() -> R {
    let a = app().await?;
    {
        let mut c = a.rt.pool.acquire().await?;
        sqlx::query(
            "insert into profile_grant (user_id, profile_id, role, categories, granted_by) \
             values ($1, $2, 'caregiver', array['read:summary'], $3) \
             on conflict (user_id, profile_id) do update set role = 'caregiver', categories = array['read:summary']",
        )
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(a.family.user("alex"))
        .execute(&mut *c)
        .await?;
    }
    for (route, record_route, field, record, create, edit) in care_plan_cases() {
        let records = format!("/profiles/alex/records/{record_route}");
        let (st, existing) = post(&a, "alex", &records, record).await?;
        assert_eq!(st, StatusCode::CREATED, "{existing}");
        let path = format!("/profiles/alex/{route}");

        // Adding with a link answers the same for an existing record and a missing id.
        let mut answers = Vec::new();
        for link in [existing["id"].clone(), json!(Uuid::new_v4())] {
            let mut body = create.clone();
            body[field] = link;
            answers.push(post(&a, "sam", &path, body).await?);
        }
        assert_eq!(answers[0].0, StatusCode::UNPROCESSABLE_ENTITY, "{}", answers[0].1);
        assert_eq!(answers[0], answers[1]);

        // A link the owner set never reaches a writer who cannot read records.
        let mut linked = create.clone();
        linked[field] = existing["id"].clone();
        let (st, row) = post(&a, "alex", &path, linked).await?;
        assert_eq!(st, StatusCode::CREATED, "{row}");
        let mut correction = edit.clone();
        correction["reason"] = json!("Synthetic correction");
        let row_id = row["id"].as_str().expect("id string");
        let (st, corrected) = post(&a, "sam", &format!("{path}/{row_id}/correct"), correction).await?;
        assert_eq!(st, StatusCode::CREATED, "{corrected}");
        assert_eq!(corrected[field], Value::Null, "{corrected}");
        let (_, owner) = get(&a, "alex", &path).await?;
        assert!(
            owner.to_string().contains(existing["id"].as_str().expect("id string")),
            "{owner}"
        );
    }
    Ok(())
}

/// core-data-03: a correction reason belongs to the successor it explains, and a predecessor link names
/// the version it points at. Neither may reach a reader who cannot open that version.
#[tokio::test]
async fn correction_history_hides_both_edges_of_a_sensitive_version() -> R {
    let a = app().await?;
    {
        let mut c = a.rt.pool.acquire().await?;
        sqlx::query(
            "insert into profile_grant (user_id, profile_id, role, categories, granted_by) \
             values ($1, $2, 'viewer', array['read:records'], $3) \
             on conflict (user_id, profile_id) do update set role = 'viewer', categories = array['read:records']",
        )
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(a.family.user("alex"))
        .execute(&mut *c)
        .await?;
    }
    for (route, _, _, _, add, edit) in care_plan_cases() {
        let path = format!("/profiles/alex/{route}");
        let (st, v1) = post(&a, "alex", &path, add.clone()).await?;
        assert_eq!(st, StatusCode::CREATED, "{v1}");
        let v1_id = v1["id"].as_str().expect("id").to_string();
        let mut private = edit.clone();
        private["sensitivity"] = json!(["mental_health"]);
        private["reason"] = json!("Synthetic private phrase QX17");
        let (st, v2) = post(&a, "alex", &format!("{path}/{v1_id}/correct"), private).await?;
        assert_eq!(st, StatusCode::CREATED, "{v2}");
        let v2_id = v2["id"].as_str().expect("id").to_string();
        let mut public = edit.clone();
        public["sensitivity"] = json!([]);
        public["reason"] = json!("Synthetic ordinary reason");
        let (st, v3) = post(&a, "alex", &format!("{path}/{v2_id}/correct"), public).await?;
        assert_eq!(st, StatusCode::CREATED, "{v3}");
        let v3_id = v3["id"].as_str().expect("id").to_string();
        // The writer can read every version, so the mutation answer keeps its link.
        assert_eq!(v3["supersedes"], json!(v2_id), "{route}");

        let (st, list) = get(&a, "sam", &format!("{path}?history=true")).await?;
        assert_eq!(st, StatusCode::OK, "{list}");
        let items = list["items"].as_array().expect("items");
        assert!(!list.to_string().contains("QX17"), "{route}: {list}");
        assert!(!list.to_string().contains(&v2_id), "{route}: {list}");
        let by_id = |id: &str| items.iter().find(|i| i["id"] == json!(id)).cloned().expect("row");
        assert_eq!(by_id(&v1_id)["status_reason"], Value::Null, "{route}");
        assert_eq!(by_id(&v3_id)["supersedes"], Value::Null, "{route}");
        for id in [&v1_id, &v3_id] {
            let (st, one) = get(&a, "sam", &format!("{path}/{id}")).await?;
            assert_eq!(st, StatusCode::OK, "{one}");
            assert!(!one.to_string().contains("QX17"), "{route}: {one}");
            assert!(!one.to_string().contains(&v2_id), "{route}: {one}");
        }

        // The owner still sees the whole chain.
        let (_, owner) = get(&a, "alex", &format!("{path}?history=true")).await?;
        let items = owner["items"].as_array().expect("items");
        let v1_row = items.iter().find(|i| i["id"] == json!(v1_id)).expect("v1");
        assert_eq!(v1_row["status_reason"], json!("Synthetic private phrase QX17"));
        let v3_row = items.iter().find(|i| i["id"] == json!(v3_id)).expect("v3");
        assert_eq!(v3_row["supersedes"], json!(v2_id));
    }
    Ok(())
}

/// An appointment that ends before it starts, or a supplement plan that ends before it begins, is
/// refused with `date_range`, naming the end field and the start; on a correction too. The same day,
/// or an end at the start time, saves.
#[tokio::test]
async fn a_care_plan_that_ends_before_it_starts_is_refused() -> R {
    let a = app().await?;
    for (uri, good, bad, end, start) in [
        (
            "/profiles/alex/appointments",
            json!({"title": "Synthetic review", "starts_at": "2027-02-12T10:00:00+01:00", "ends_at": "2027-02-12T10:00:00+01:00"}),
            json!({"title": "Synthetic review", "starts_at": "2027-02-12T10:00:00+01:00", "ends_at": "2027-02-12T09:00:00+01:00"}),
            "ends_at",
            "starts_at",
        ),
        (
            "/profiles/alex/supplement-plans",
            json!({"name": "Synthetic omega-3", "decision": "planned", "starts_on": "2027-01-15", "ends_on": "2027-01-15"}),
            json!({"name": "Synthetic omega-3", "decision": "planned", "starts_on": "2027-01-15", "ends_on": "2027-01-14"}),
            "ends_on",
            "starts_on",
        ),
    ] {
        let (st, refused) = post(&a, "alex", uri, bad.clone()).await?;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {refused}");
        assert_eq!(refused["detail"]["code"], "date_range", "{uri}: {refused}");
        assert_eq!(refused["detail"]["field"], end, "{uri}");
        assert_eq!(refused["detail"]["start_field"], start, "{uri}");
        let (st, saved) = post(&a, "alex", uri, good).await?;
        assert_eq!(st, StatusCode::CREATED, "{uri}: {saved}");
        let id = saved["id"].as_str().expect("id string");
        let mut fix = bad;
        fix["reason"] = json!("Synthetic typo");
        let (st, refused) = post(&a, "alex", &format!("{uri}/{id}/correct"), fix).await?;
        assert_eq!(
            (st, &refused["detail"]["code"]),
            (StatusCode::UNPROCESSABLE_ENTITY, &json!("date_range")),
            "{uri}: {refused}"
        );
    }
    Ok(())
}
