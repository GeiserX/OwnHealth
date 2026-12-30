//! HTTP API tests for health log records: doses taken or skipped (core-data-28).

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::Context;
use axum::body::Body;
use chrono::NaiveDate;
use http::{Request, StatusCode, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::Runtime;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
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
    app_on(TestDb::new().await?).await
}

async fn app_on(db: TestDb) -> anyhow::Result<App> {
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
    post_with(a, &cookie(a, who).await?, uri, body).await
}

/// [`post`] on a session that is already open.
async fn post_with(a: &App, session: &str, uri: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::post(uri)
        .header(header::COOKIE, session)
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

// ------------------------------------------ pregnancy edits beside an import --

const PREGNANCIES: &str = "/profiles/alex/pregnancy-episodes";

/// [`app`] with Alex a woman, on a database where no lock wait outlives 20 s: an edit that waits for
/// an open transaction is answered `busy` and fails its test, and never hangs it.
async fn app_with_lock_limit() -> anyhow::Result<App> {
    ownhealth_ingest_structured::register();
    let mut db = TestDb::new().await?;
    let limit = format!("alter database \"{}\" set lock_timeout = '20s'", db.name);
    sqlx::query(sqlx::AssertSqlSafe(limit)).execute(&db.pool).await?;
    db.pool.close().await;
    db.pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .connect(&db.url)
        .await?;
    let a = app_on(db).await?;
    make_alex_a_woman(&a).await?;
    Ok(a)
}

async fn make_alex_a_woman(a: &App) -> R {
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

fn ymd(day: &str) -> anyhow::Result<NaiveDate> {
    Ok(day.parse()?)
}

/// A made-up FHIR file of Alex's: for each day one glucose result inside the range for women and above
/// the one for pregnancy, and a pregnancy when a start is given.
fn lab_file(tag: &str, days: &[NaiveDate], pregnant_from: Option<&str>) -> Value {
    let mgdl =
        |value: f64| json!({"value": value, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"});
    let applies = |code: &str, text: &str| {
        let coding = json!([{"system": "http://snomed.info/sct", "code": code}]);
        json!([{"coding": coding, "text": text}])
    };
    let mut entries = vec![json!({"resource": {
        "resourceType": "Patient", "id": "alex", "name": [{"family": "Rivera", "given": ["Alex"]}],
        "birthDate": "1979-05-14", "gender": "female",
    }})];
    for day in days {
        entries.push(json!({"resource": {
            "resourceType": "Observation", "id": format!("synthetic-{tag}-{day}"), "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                      "code": "laboratory"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
            "subject": {"reference": "Patient/alex"},
            "effectiveDateTime": format!("{day}T09:00:00+01:00"),
            "valueQuantity": mgdl(95.0),
            "referenceRange": [
                {"low": mgdl(70.0), "high": mgdl(100.0), "appliesTo": applies("248152002", "Female")},
                {"high": mgdl(92.0), "appliesTo": applies("77386006", "Pregnancy")},
            ],
        }}));
    }
    if let Some(start) = pregnant_from {
        entries.push(json!({"resource": {
            "resourceType": "EpisodeOfCare", "id": format!("synthetic-{tag}-pregnancy"), "status": "active",
            "type": [{"coding": [{"system": ownhealth_core::health_log::RECORD_KIND_SYSTEM,
                                  "code": "pregnancy_episode"}]}],
            "period": {"start": start}, "patient": {"reference": "Patient/alex"},
        }}));
    }
    json!({"resourceType": "Bundle", "id": format!("synthetic-{tag}"), "type": "collection", "entry": entries})
}

/// The file stored as an upload of Alex's, committed, and not read yet.
async fn stored_file(a: &App, tag: &str, file: &Value) -> anyhow::Result<Uuid> {
    use ownhealth_core::documents::{NewDocument, create_document};
    let (alex, household) = (a.family.profile("alex"), a.family.household_id);
    let bytes = serde_json::to_vec(file)?;
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(alex), &bytes)?;
    let filename = format!("synthetic-{tag}.json");
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_core::family::shared::lock_history(&mut tx, household).await?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some(&filename),
            ..NewDocument::upload(household, Some(alex), &sha, "application/fhir+json", bytes.len() as i64)
        },
    )
    .await?;
    tx.commit().await?;
    Ok(doc.id)
}

/// Read a stored file in `tx`, which stays open: every result must be stored, none held for review.
async fn import_in(a: &App, tx: &mut Transaction<'static, Postgres>, doc: Uuid, facts: usize) -> R {
    let summary = ownhealth_ingest_structured::fhir::import_fhir(tx, &a.rt.blobs, doc).await?;
    anyhow::ensure!(
        (usize::try_from(summary.accepted)?, summary.queued) == (facts, 0),
        "the import stored something else: {summary:?}"
    );
    Ok(())
}

/// An open transaction and its backend.
async fn transaction(pool: &PgPool) -> anyhow::Result<(Transaction<'static, Postgres>, i32)> {
    let mut tx = pool.begin().await?;
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    Ok((tx, pid))
}

/// Returns once `n` backends wait for a lock behind `blocker` in a statement like `statement`.
async fn wait_behind(pool: &PgPool, blocker: i32, statement: &str, n: i64) -> R {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database() \
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)) and query ilike $2",
            )
            .bind(blocker)
            .bind(statement)
            .fetch_one(pool)
            .await?;
            if waiting >= n {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .with_context(|| format!("{n} statements like {statement} never waited behind backend {blocker}"))??;
    Ok(())
}

/// The flag Alex is shown for each day's result; null is a result not assessed.
async fn shown_flags(a: &App) -> anyhow::Result<BTreeMap<String, Value>> {
    let (st, list) = get(a, "alex", "/profiles/alex/observations").await?;
    anyhow::ensure!(st == StatusCode::OK, "{list}");
    let items = list["items"].as_array().context("items")?;
    Ok(items
        .iter()
        .map(|i| {
            (
                i["date"].as_str().unwrap_or_default().to_string(),
                i["interpretation"].clone(),
            )
        })
        .collect())
}

async fn current_pregnancies(a: &App) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select id from pregnancy_episode where profile_id = $1 and status = 'current' \
         and superseded_at is null order by start_on",
    )
    .bind(a.family.profile("alex"))
    .fetch_all(&a.rt.pool)
    .await?)
}

/// Issue 519: a person who adds, corrects or retracts a pregnancy while a file of the same profile is
/// being read does not wait for the file. The results the file stores are then shown with the
/// pregnancies as they are now.
#[tokio::test]
async fn a_pregnancy_edit_does_not_wait_for_a_running_import() -> R {
    let a = app_with_lock_limit().await?;
    let alex = a.family.profile("alex");
    let (st, ongoing) = post(
        &a,
        "alex",
        PREGNANCIES,
        json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{ongoing}");
    let (st, mistaken) = post(
        &a,
        "alex",
        PREGNANCIES,
        json!({"start_on": "2022-02-01", "ended_on": "2022-10-20", "outcome": "live_birth"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "{mistaken}");

    let mut days: Vec<NaiveDate> = ymd("2023-01-01")?.iter_days().take(60).collect();
    for day in ["2022-05-12", "2024-05-12", "2026-03-20", "2026-05-12"] {
        days.push(ymd(day)?);
    }
    let doc = stored_file(&a, "edit", &lab_file("edit", &days, None)).await?;
    let mut import = a.rt.pool.begin().await?;
    import_in(&a, &mut import, doc, days.len()).await?;
    // The import holds the profile, so a lock it would conflict with is refused at once.
    let refused = sqlx::query("select id from profile where id = $1 for share nowait")
        .bind(alex)
        .execute(&a.rt.pool)
        .await
        .expect_err("the import does not hold the profile");
    let code = refused.as_database_error().and_then(|e| e.code());
    assert_eq!(code.as_deref(), Some("55P03"), "{refused}");

    // Each edit runs on a connection of its own while the import is open.
    let (st, added) = post(
        &a,
        "alex",
        PREGNANCIES,
        json!({"start_on": "2024-01-01", "estimated_due_on": "2024-10-07"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "adding waited for the import: {added}");
    let (st, corrected) = post(
        &a,
        "alex",
        &format!("{PREGNANCIES}/{}/correct", id(&ongoing)),
        json!({"ended_on": "2026-04-10", "outcome": "miscarriage", "correction_reason": "it ended"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "correcting waited for the import: {corrected}");
    let (st, retracted) = post(
        &a,
        "alex",
        &format!("{PREGNANCIES}/{}/retract", id(&mistaken)),
        json!({"reason": "entered by mistake"}),
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "retracting waited for the import: {retracted}");
    assert_eq!(shown_flags(&a).await?.len(), 0, "the import had already committed");

    import.commit().await?;
    let shown = shown_flags(&a).await?;
    assert_eq!(shown.len(), days.len());
    for (day, flag, why) in [
        ("2022-05-12", json!("N"), "that pregnancy was retracted"),
        ("2023-01-01", json!("N"), "no pregnancy covers it"),
        ("2024-05-12", Value::Null, "inside the pregnancy added"),
        ("2026-03-20", Value::Null, "before the corrected end"),
        ("2026-05-12", json!("N"), "after the corrected end"),
    ] {
        assert_eq!(shown.get(day), Some(&flag), "{day}: {why}");
    }
    Ok(())
}

/// The commit of an import and the commit of a pregnancy edit meet at the audit chain, the one lock
/// both can take at commit. Both are made to wait there, in the order given, and both must finish.
async fn commits_meet(import_first: bool) -> R {
    use ownhealth_core::audit::{AuditEvent, write_audit};
    let a = app_with_lock_limit().await?;
    let alex = a.family.profile("alex");
    let (st, episode) = post(&a, "alex", PREGNANCIES, json!({"start_on": "2026-03-01"})).await?;
    assert_eq!(st, StatusCode::CREATED, "{episode}");
    let days = [ymd("2026-05-12")?, ymd("2026-05-13")?];
    let doc = stored_file(&a, "commit", &lab_file("commit", &days, None)).await?;
    let mut import = a.rt.pool.begin().await?;
    import_in(&a, &mut import, doc, days.len()).await?;
    // The import writes no audit event today. This one makes its commit need the chain as well.
    let mut event = AuditEvent::new("system", "job", "write");
    event.profile_id = Some(alex);
    write_audit(&mut import, &event).await?;

    let session = cookie(&a, "alex").await?;
    let uri = format!("{PREGNANCIES}/{}/correct", id(&episode));
    let (mut chain, holder) = transaction(&a.rt.pool).await?;
    sqlx::query("select pg_advisory_xact_lock(hashtext('ownhealth.audit_chain'))")
        .execute(&mut *chain)
        .await?;
    let pool = &a.rt.pool;
    let importing = async {
        if !import_first {
            wait_behind(pool, holder, "commit%", 1).await?;
        }
        import.commit().await?;
        anyhow::Ok(())
    };
    let editing = async {
        if import_first {
            wait_behind(pool, holder, "commit%", 1).await?;
        }
        let body = json!({"ended_on": "2026-05-12", "outcome": "other", "correction_reason": "it ended"});
        post_with(&a, &session, &uri, body).await
    };
    let releasing = async {
        wait_behind(pool, holder, "commit%", 2).await?;
        chain.commit().await?;
        anyhow::Ok(())
    };
    let (imported, edited, released) = tokio::join!(importing, editing, releasing);
    released?;
    imported.context("the import's commit")?;
    let (st, edited) = edited?;
    assert_eq!(st, StatusCode::CREATED, "{edited}");
    let shown = shown_flags(&a).await?;
    assert_eq!(shown.get("2026-05-12"), Some(&Value::Null), "{shown:?}");
    assert_eq!(shown.get("2026-05-13"), Some(&json!("N")), "{shown:?}");
    Ok(())
}

#[tokio::test]
async fn an_import_and_a_pregnancy_edit_commit_together_import_first() -> R {
    commits_meet(true).await
}

#[tokio::test]
async fn an_import_and_a_pregnancy_edit_commit_together_edit_first() -> R {
    commits_meet(false).await
}

/// A file of Alex's that brought a pregnancy and one result: its document and the pregnancy.
async fn pregnancy_from_a_file(a: &App) -> anyhow::Result<(Uuid, Uuid)> {
    let file = lab_file("move", &[ymd("2026-05-12")?], Some("2026-03-01"));
    let doc = stored_file(a, "move", &file).await?;
    let mut import = a.rt.pool.begin().await?;
    import_in(a, &mut import, doc, 2).await?;
    import.commit().await?;
    let brought = current_pregnancies(a).await?;
    anyhow::ensure!(brought.len() == 1, "the file's pregnancy was not recorded: {brought:?}");
    Ok((doc, brought[0]))
}

/// While a file moves to another profile, a pregnancy can be added at once. A correction of the
/// pregnancy that file brought waits for the move, then is refused, because the move retracted it.
#[tokio::test]
async fn a_pregnancy_edit_during_a_move_of_its_file_never_deadlocks() -> R {
    let a = app_with_lock_limit().await?;
    let (doc, brought) = pregnancy_from_a_file(&a).await?;
    let (sam, user) = (a.family.profile("sam"), a.family.user("alex"));
    let (mut moving, mover) = transaction(&a.rt.pool).await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut moving, &a.rt.blobs, doc, sam, user, None).await?;

    let (st, added) = post(&a, "alex", PREGNANCIES, json!({"start_on": "2024-01-01"})).await?;
    assert_eq!(st, StatusCode::CREATED, "adding waited for the move: {added}");
    let uri = format!("{PREGNANCIES}/{brought}/correct");
    let body = json!({"ended_on": "2026-04-10", "correction_reason": "it ended"});
    let (corrected, moved) = tokio::join!(post(&a, "alex", &uri, body), async {
        wait_behind(&a.rt.pool, mover, "%pregnancy_episode%", 1).await?;
        moving.commit().await?;
        anyhow::Ok(())
    });
    moved?;
    let (st, corrected) = corrected?;
    assert_eq!(st, StatusCode::CONFLICT, "{corrected}");
    assert_eq!(current_pregnancies(&a).await?, [id(&added).parse::<Uuid>()?]);
    Ok(())
}

/// The other order: a move that meets an open correction of the pregnancy its file brought waits for
/// it. It may then refuse the version it read before, never with a deadlock, and a second try moves
/// the file. The corrected pregnancy stays with Alex.
#[tokio::test]
async fn a_move_that_waits_for_a_pregnancy_edit_never_deadlocks() -> R {
    use ownhealth_core::audit::{AuditEvent, write_audit};
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app_with_lock_limit().await?;
    let (doc, brought) = pregnancy_from_a_file(&a).await?;
    let (alex, sam, user) = (a.family.profile("alex"), a.family.profile("sam"), a.family.user("alex"));
    let patch = json!({"ended_on": "2026-04-10"});
    // the writes of the correct route, held open before their commit
    let (mut editing, editor) = transaction(&a.rt.pool).await?;
    let corrected = log::correct(
        &mut editing,
        kinds::PREGNANCY_EPISODE,
        alex,
        brought,
        patch.as_object().context("object")?,
        None,
        &SrcRef::New(SrcIn::manual(Some(user))),
        &WriteOptions::new("person", true),
        "it ended",
    )
    .await?;
    let mut event = AuditEvent::new("user", "ui", "correct");
    event.profile_id = Some(alex);
    write_audit(&mut editing, &event).await?;

    let mut moving = a.rt.pool.begin().await?;
    let (moved, edited) = tokio::join!(
        ownhealth_ingest_pdf::assign_document_as_system(&mut moving, &a.rt.blobs, doc, sam, user, None),
        async {
            wait_behind(&a.rt.pool, editor, "%pregnancy_episode%", 1).await?;
            editing.commit().await?;
            anyhow::Ok(())
        }
    );
    edited.context("the edit")?;
    if let Err(e) = moved {
        assert!(matches!(e, ownhealth_core::Error::Lifecycle(_)), "{e:?}");
    }
    moving.rollback().await?;

    let mut again = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut again, &a.rt.blobs, doc, sam, user, None).await?;
    again.commit().await?;
    assert_eq!(current_pregnancies(&a).await?, [corrected.id]);
    Ok(())
}

/// A re-derivation holds every lab result of the profile until it commits. Pregnancy edits do not wait
/// for it, and it does not wait for an open pregnancy edit.
#[tokio::test]
async fn a_pregnancy_edit_and_a_running_rederivation_do_not_wait_for_each_other() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    let a = app_with_lock_limit().await?;
    let alex = a.family.profile("alex");
    let days: Vec<NaiveDate> = ymd("2026-05-01")?.iter_days().take(5).collect();
    let doc = stored_file(&a, "rederive", &lab_file("rederive", &days, None)).await?;
    let mut import = a.rt.pool.begin().await?;
    import_in(&a, &mut import, doc, days.len()).await?;
    import.commit().await?;
    let (st, episode) = post(&a, "alex", PREGNANCIES, json!({"start_on": "2026-03-01"})).await?;
    assert_eq!(st, StatusCode::CREATED, "{episode}");

    let free = "select id from observation where document_id = $1 and status = 'current' for update skip locked";
    let before: Vec<Uuid> = sqlx::query_scalar(free).bind(doc).fetch_all(&a.rt.pool).await?;
    assert_eq!(before.len(), days.len());
    let mut deriving = a.rt.pool.begin().await?;
    ownhealth_normalize::rederive(&mut deriving, Some(alex), None).await?;
    let during: Vec<Uuid> = sqlx::query_scalar(free).bind(doc).fetch_all(&a.rt.pool).await?;
    assert_eq!(during.len(), 0, "the re-derivation holds the results");
    let (st, added) = post(&a, "alex", PREGNANCIES, json!({"start_on": "2024-01-01"})).await?;
    assert_eq!(st, StatusCode::CREATED, "adding waited: {added}");
    let (st, corrected) = post(
        &a,
        "alex",
        &format!("{PREGNANCIES}/{}/correct", id(&episode)),
        json!({"ended_on": "2026-05-02", "correction_reason": "it ended"}),
    )
    .await?;
    assert_eq!(st, StatusCode::CREATED, "correcting waited: {corrected}");
    let (st, retracted) = post(
        &a,
        "alex",
        &format!("{PREGNANCIES}/{}/retract", id(&added)),
        json!({"reason": "entered by mistake"}),
    )
    .await?;
    assert_eq!(st, StatusCode::OK, "retracting waited: {retracted}");
    deriving.commit().await?;

    // the other order: the edit is open, and the re-derivation finishes first
    let mut editing = a.rt.pool.begin().await?;
    let corrected: Uuid = id(&corrected).parse()?;
    log::retract(
        &mut editing,
        kinds::PREGNANCY_EPISODE,
        alex,
        corrected,
        "entered by mistake",
    )
    .await?;
    let raw = json!({"start_on": "2026-04-01"});
    log::add(
        &mut editing,
        kinds::PREGNANCY_EPISODE,
        alex,
        raw.as_object().context("object")?,
        &[],
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(Some(
            a.family.user("alex"),
        ))),
        &WriteOptions::new("person", true),
    )
    .await?;
    let mut deriving = a.rt.pool.begin().await?;
    ownhealth_normalize::rederive(&mut deriving, Some(alex), None)
        .await
        .context("the re-derivation waited for the edit")?;
    deriving.commit().await?;
    editing.commit().await?;
    let shown = shown_flags(&a).await?;
    assert_eq!(shown.len(), days.len());
    assert!(shown.values().all(Value::is_null), "{shown:?}");
    Ok(())
}
