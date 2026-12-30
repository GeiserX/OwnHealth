use super::*;
use axum::{
    Json, Router,
    extract::{Form, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use chrono::{Duration, SubsecRound, Utc};
use ownhealth_core::{Runtime, demo::create_rivera_family, ids::token_hex, testing::TestDb};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
};

const SPEC: &str = include_str!("../../../../../fixtures/openwearables/openapi.json");
const DISABLED: [&str; 10] = [
    "strava",
    "garmin",
    "fitbit",
    "google_health",
    "samsung",
    "suunto",
    "ultrahuman",
    "sensorbio",
    "health_connect",
    "apple",
];
#[path = "coverage_tests.rs"]
mod coverage_tests;

/// Rows the fake sends per page, so every read pages.
const FAKE_PAGE: usize = 2;

/// A stored sample: provider, device, metric, zone offset and window seconds.
type StoredSample = (String, String, String, Option<i16>, Option<i32>);

/// One request the fake answered: the route's last segment and its query pairs.
type Asked = (String, Vec<(String, String)>);

struct Fake {
    key: String,
    password: String,
    bearer: String,
    deleted: Vec<Uuid>,
    /// What DELETE /users answers; None is 200 with the user.
    delete_status: Option<StatusCode>,
    disabled: Vec<String>,
    /// A provider whose disable PUT answers that it is still on.
    keep_on: Option<String>,
    connections: Value,
    /// Time-series rows, each with the `resolution` it is served at.
    rows: Vec<Value>,
    scores: Vec<Value>,
    /// A sidecar that ignores `provider=` when asked for this provider: it sends every provider's rows.
    ignore_filter_for: Option<String>,
    /// Time-series requests that start at or after this instant answer 503.
    fail_from: Option<DateTime<Utc>>,
    /// Time-series requests that start before this instant answer 503.
    fail_before: Option<DateTime<Utc>>,
    /// The next time-series request that starts at this instant answers 503; later ones read.
    fail_once_at: Option<DateTime<Utc>>,
    /// The next time-series request for a page after the first answers 503; later ones read.
    fail_next_page: bool,
    /// A route ("login" or "user") that answers 200 with an empty object.
    malformed: Option<&'static str>,
    /// The time series sends one cursor again and again.
    repeat_cursor: bool,
    /// Time-series requests for this provider answer 200 with a body that is not a page.
    broken_for: Option<String>,
    /// Time-series requests for this provider answer 503.
    unavailable_for: Option<String>,
    /// SQL run once, keyed by route ("put" at the first disable PUT, "scores" at the first score read).
    hooks: HashMap<&'static str, (PgPool, String)>,
    /// Whether each hook's SQL succeeded.
    hooked: Vec<(&'static str, bool)>,
    asked: Vec<Asked>,
    t: DateTime<Utc>,
}

type Shared = Arc<Mutex<Fake>>;

async fn run_hook(s: &Shared, name: &'static str) {
    let hook = s.lock().expect("fake state").hooks.remove(name);
    if let Some((pool, sql)) = hook {
        let ok = sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await.is_ok();
        s.lock().expect("fake state").hooked.push((name, ok));
    }
}

async fn auth(State(s): State<Shared>, req: Request, next: Next) -> Response {
    let authorized = {
        let s = s.lock().expect("fake state");
        req.headers()
            .get("x-open-wearables-api-key")
            .and_then(|v| v.to_str().ok())
            == Some(&s.key)
    };
    if authorized {
        next.run(req).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

async fn login(State(s): State<Shared>, Form(form): Form<HashMap<String, String>>) -> Response {
    let s = s.lock().expect("fake state");
    if s.malformed == Some("login") {
        return Json(json!({})).into_response();
    }
    if form
        .get("username")
        .is_some_and(|name| name == "operator@example.invalid")
        && form.get("password") == Some(&s.password)
    {
        return Json(json!({"access_token": s.bearer, "token_type": "bearer"})).into_response();
    }
    StatusCode::UNAUTHORIZED.into_response()
}

fn provider(name: &str, enabled: bool) -> Value {
    json!({"provider": name, "name": name, "has_cloud_api": true, "is_enabled": enabled, "icon_url": ""})
}

async fn providers() -> Json<Vec<Value>> {
    Json(
        DISABLED
            .into_iter()
            .chain(["polar", "oura", "whoop", "withings", "nightscout", "future_vendor"])
            .map(|p| provider(p, true))
            .collect(),
    )
}

async fn disable(State(s): State<Shared>, Path(p): Path<String>, h: HeaderMap, Json(v): Json<Value>) -> Response {
    run_hook(&s, "put").await;
    let mut s = s.lock().expect("fake state");
    if h.get("authorization").and_then(|v| v.to_str().ok()) != Some(&format!("Bearer {}", s.bearer)) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    assert_eq!(v, json!({"is_enabled": false}));
    s.disabled.push(p.clone());
    let still_on = s.keep_on.as_deref() == Some(p.as_str());
    Json(provider(&p, still_on)).into_response()
}

async fn user(State(s): State<Shared>, Path(id): Path<Uuid>) -> Json<Value> {
    if s.lock().expect("fake state").malformed == Some("user") {
        return Json(json!({}));
    }
    Json(json!({"id": id, "created_at": Utc::now()}))
}

async fn remove(State(s): State<Shared>, Path(id): Path<Uuid>) -> Response {
    {
        let mut state = s.lock().expect("fake state");
        state.deleted.push(id);
        if let Some(code) = state.delete_status {
            return code.into_response();
        }
    }
    user(State(s), Path(id)).await.into_response()
}

async fn connections(State(s): State<Shared>, Path(user): Path<Uuid>) -> Json<Vec<Value>> {
    let s = s.lock().expect("fake state");
    Json(
        s.connections
            .as_array()
            .expect("connection list")
            .iter()
            .map(|v| {
                json!({"user_id": user, "provider": v[0], "status": v[1], "id": Uuid::nil(),
            "last_synced_at": v.get(2).cloned().unwrap_or_else(|| json!(s.t)),
            "created_at": s.t, "updated_at": s.t})
            })
            .collect(),
    )
}

fn page(data: Vec<Value>, cursor: Option<String>, has_more: bool) -> Json<Value> {
    Json(json!({"data": data, "pagination": {"next_cursor": cursor, "has_more": has_more}, "metadata": {}}))
}

fn one<'a>(q: &'a [(String, String)], name: &str) -> Option<&'a str> {
    q.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn instant(v: &str) -> DateTime<Utc> {
    v.parse().expect("an RFC 3339 instant")
}

/// The rows a sidecar holds for this request's provider in [start, end), one page after `offset`.
fn serve(all: &[Value], q: &[(String, String)], ignore: Option<&str>, at: &str, offset: usize) -> (Vec<Value>, bool) {
    let (start, end) = (
        instant(one(q, "start_time").or(one(q, "start_date")).expect("start")),
        instant(one(q, "end_time").or(one(q, "end_date")).expect("end")),
    );
    let wanted = one(q, "provider").expect("a provider filter");
    let types: Vec<&str> = q
        .iter()
        .filter(|(k, _)| k == "types")
        .map(|(_, v)| v.as_str())
        .collect();
    let resolution = one(q, "resolution");
    let rows: Vec<Value> = all
        .iter()
        .filter(|row| {
            let t = instant(row[at].as_str().expect("row time"));
            // a score names its provider itself; a sample in its source
            let provider = row["provider"].as_str().or(row["source"]["provider"].as_str());
            (ignore == Some(wanted) || provider == Some(wanted))
                && t >= start
                && t < end
                && resolution.is_none_or(|r| row["resolution"] == r)
                && (types.is_empty() || types.contains(&row["type"].as_str().unwrap_or_default()))
        })
        .cloned()
        .collect();
    let has_more = rows.len() > offset + FAKE_PAGE;
    (rows.into_iter().skip(offset).take(FAKE_PAGE).collect(), has_more)
}

async fn series(State(s): State<Shared>, Query(q): Query<Vec<(String, String)>>) -> Response {
    let mut s = s.lock().expect("fake state");
    s.asked.push(("timeseries".into(), q.clone()));
    let start = instant(one(&q, "start_time").expect("start"));
    if s.fail_from.is_some_and(|from| start >= from) || s.fail_before.is_some_and(|before| start < before) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if s.fail_once_at == Some(start) {
        s.fail_once_at = None;
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if s.fail_next_page && one(&q, "cursor").is_some() {
        s.fail_next_page = false;
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if s.broken_for.as_deref().is_some_and(|p| one(&q, "provider") == Some(p)) {
        return "not a page".into_response();
    }
    if s.unavailable_for
        .as_deref()
        .is_some_and(|p| one(&q, "provider") == Some(p))
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    // Cursors carry characters a query must escape.
    let offset = one(&q, "cursor").map_or(0, |c| {
        c.trim_start_matches("c+")
            .trim_end_matches("/=")
            .parse()
            .expect("fake cursor")
    });
    let (data, has_more) = serve(&s.rows, &q, s.ignore_filter_for.as_deref(), "timestamp", offset);
    let next = if s.repeat_cursor { 0 } else { offset + FAKE_PAGE };
    let has_more = has_more || s.repeat_cursor;
    page(data, has_more.then(|| format!("c+{next}/=")), has_more).into_response()
}

async fn scores(State(s): State<Shared>, Query(q): Query<Vec<(String, String)>>) -> Json<Value> {
    run_hook(&s, "scores").await;
    let mut s = s.lock().expect("fake state");
    s.asked.push(("health-scores".into(), q.clone()));
    let offset = one(&q, "offset").map_or(0, |o| o.parse().expect("offset"));
    let (data, has_more) = serve(&s.scores, &q, s.ignore_filter_for.as_deref(), "recorded_at", offset);
    page(data, None, has_more)
}

fn sample(resolution: &str, provider: &str, series: &str, value: f64, unit: &str, t: DateTime<Utc>) -> Value {
    json!({"resolution": resolution, "timestamp": t.with_timezone(&FixedOffset::west_opt(210 * 60).expect("offset")),
        "zone_offset": "-03:30", "type": series, "value": value, "unit": unit, "source": {"provider": provider},
        "computed_by": if resolution == "1day" { Some("provider") } else { None }})
}

/// A health score as Open Wearables 0.11 sends it: its own UUID, and no data source.
fn score(mut fields: Value) -> Value {
    fields["id"] = json!(Uuid::new_v4());
    fields["data_source_id"] = Value::Null;
    fields
}

/// The health scores the fake holds: Oura's recovery, which lands, and three that are dropped.
fn fake_scores(t: DateTime<Utc>) -> Vec<Value> {
    vec![
        score(json!({"category": "recovery", "recorded_at": t, "provider": "oura",
             "value": 81, "qualifier": "Good", "components": {"rest": {"value": 20, "unit": "score"}}})),
        score(json!({"category": "body_battery", "recorded_at": t, "provider": "garmin", "value": 64})),
        // the provider Open Wearables gives its own scores
        score(json!({"category": "sleep", "recorded_at": t, "provider": "internal", "value": 72})),
        score(json!({"category": "sleep", "recorded_at": t, "provider": "oura",
             "source": {"provider": "polar", "device_name": null}, "value": 70})),
    ]
}

/// A validator for one schema of the recorded OpenAPI document.
fn schema(name: &str) -> anyhow::Result<jsonschema::Validator> {
    let mut doc: Value = serde_json::from_str(SPEC)?;
    doc["$ref"] = json!(format!("#/components/schemas/{name}"));
    Ok(jsonschema::draft202012::options()
        .should_validate_formats(true)
        .build(&doc)?)
}

/// The users whose deletion the scheduler retries.
async fn pending(pool: &PgPool) -> anyhow::Result<Vec<Uuid>> {
    Ok(tombstones(pool).await?.into_iter().map(|(user, _)| user).collect())
}

struct Env {
    _db: TestDb,
    _dir: tempfile::TempDir,
    ctx: JobContext,
    fake: Shared,
    base: Url,
    profile: Uuid,
    other_profile: Uuid,
    user: Uuid,
}

impl Env {
    async fn new() -> anyhow::Result<Self> {
        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
        let mut conn = db.pool.acquire().await?;
        let family = create_rivera_family(&mut conn, "Rivera").await?;
        let t = Utc::now() - Duration::hours(1);
        let mut hrv = sample("1day", "polar", "heart_rate_variability_rmssd", 48.0, "ms", t);
        hrv["period_end"] = json!(t + Duration::days(1));
        let mut spot = sample("raw", "polar", "heart_rate_variability_rmssd", 17.0, "ms", t);
        spot["window_seconds"] = json!(60);
        let mut ow_steps = sample("1day", "oura", "steps", 9000.0, "count", t);
        ow_steps["computed_by"] = json!("open_wearables");
        let fake = Arc::new(Mutex::new(Fake {
            key: token_hex(20),
            password: token_hex(24),
            bearer: token_hex(20),
            deleted: vec![],
            delete_status: None,
            disabled: vec![],
            keep_on: None,
            connections: json!([["polar", "active"], ["oura", "active"], ["whoop", "active"]]),
            rows: vec![
                sample("raw", "strava", "heart_rate", 78., "bpm", t),
                sample("raw", "oura", "steps", 27., "count", t),
                sample("raw", "garmin", "steps", 30., "count", t),
                spot,
                sample("raw", "whoop", "workout_effort_score", 8., "score", t),
                sample("raw", "nightscout", "steps", 10., "count", t),
                sample("raw", "polar", "latitude", 40.4, "deg", t),
                hrv,
                ow_steps,
            ],
            scores: fake_scores(t),
            ignore_filter_for: None,
            fail_from: None,
            fail_before: None,
            fail_once_at: None,
            fail_next_page: false,
            malformed: None,
            repeat_cursor: false,
            broken_for: None,
            unavailable_for: None,
            hooks: HashMap::new(),
            hooked: vec![],
            asked: vec![],
            t,
        }));
        let spec: Value = serde_json::from_str(SPEC)?;
        let route = |tail: &str, method: &str| {
            let p = format!("/api/v1{tail}");
            assert!(spec["paths"][&p][method].is_object());
            p
        };
        let data = Router::new()
            .route(&route("/users/{user_id}", "get"), get(user))
            .route(&route("/users/{user_id}", "delete"), delete(remove))
            .route(&route("/users/{user_id}/connections", "get"), get(connections))
            .route(&route("/users/{user_id}/timeseries", "get"), get(series))
            .route(&route("/users/{user_id}/health-scores", "get"), get(scores))
            .route_layer(middleware::from_fn_with_state(fake.clone(), auth));
        let app = data
            .route(&route("/auth/login", "post"), post(login))
            .route(&route("/oauth/providers", "get"), get(providers))
            .route(&route("/oauth/providers/{provider}", "put"), put(disable))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = Url::parse(&format!("http://{}", listener.local_addr()?))?;
        tokio::spawn(async { axum::serve(listener, app).await.expect("serve fixture") });
        Ok(Self {
            _db: db,
            _dir: dir,
            ctx: rt.job_context(),
            fake,
            base,
            profile: family.profile("sam"),
            other_profile: family.profile("alex"),
            user: Uuid::new_v4(),
        })
    }

    fn fake(&self) -> std::sync::MutexGuard<'_, Fake> {
        self.fake.lock().expect("fake state")
    }

    async fn seed_source(&self) -> anyhow::Result<Uuid> {
        let mut tx = self.ctx.pool.begin().await?;
        let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
            .bind(self.profile)
            .fetch_one(&mut *tx)
            .await?;
        let key = SecretString::new(&self.fake().key);
        let secret = ownhealth_core::secrets::store_secret(
            &mut tx,
            &ownhealth_core::secrets::SecretBox::from_settings(&self.ctx.settings)?,
            household,
            "openwearables_api_key",
            None,
            &key,
        )
        .await?;
        let source = ownhealth_core::sources::create_source(
            &mut tx,
            &ownhealth_core::sources::NewSource {
                profile_id: Some(self.profile),
                poll_seconds: Some(900),
                ..ownhealth_core::sources::NewSource::new(household, "openwearables", "Open Wearables")
            },
        )
        .await?;
        sqlx::query("insert into openwearables_user (user_id, source_id, secret_id) values ($1, $2, $3)")
            .bind(self.user)
            .bind(source)
            .bind(secret)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(source)
    }

    async fn setup_as(&self, profile: Uuid, password: &str, key: &str) -> Result<Uuid> {
        setup(
            &self.ctx,
            &self.base,
            profile,
            self.user,
            "operator@example.invalid",
            &SecretString::new(password),
            &SecretString::new(key),
        )
        .await
    }

    async fn setup(&self) -> anyhow::Result<Uuid> {
        let (password, key) = {
            let s = self.fake();
            (s.password.clone(), s.key.clone())
        };
        Ok(self.setup_as(self.profile, &password, &key).await?)
    }

    /// The vendor's cursor: where its last stored day ended.
    async fn mark(&self, source: Uuid, provider: &str) -> anyhow::Result<Option<DateTime<Utc>>> {
        let cursor: Option<Value> = sqlx::query_scalar("select cursor from source where id = $1")
            .bind(source)
            .fetch_one(&self.ctx.pool)
            .await?;
        Ok(super::mark(cursor.as_ref(), provider))
    }

    /// The start of the first time-series request for `provider` since request number `after`.
    fn first_start(&self, after: usize, provider: &str) -> Option<DateTime<Utc>> {
        self.fake().asked[after..]
            .iter()
            .find(|(part, q)| part == "timeseries" && one(q, "provider") == Some(provider))
            .map(|(_, q)| instant(one(q, "start_time").expect("start")))
    }

    async fn count(&self, sql: &str) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .bind(self.profile)
            .fetch_one(&self.ctx.pool)
            .await?)
    }
}

#[test]
fn the_allowlist_is_the_policy_files_open_wearables_lines() {
    let via_ow: BTreeSet<&str> = providers::policy()
        .providers
        .iter()
        .filter(|(_, p)| p.path == "Open Wearables" && p.ingest == providers::Ingest::Allow)
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(via_ow, PROVIDERS.into_iter().collect());
}

#[tokio::test]
async fn setup_switches_off_every_unlisted_provider_holds_no_lock_while_asking_and_seals_the_key() -> anyhow::Result<()>
{
    let env = Env::new().await?;
    // While setup talks to the sidecar, a profile delete must not wait behind it.
    env.fake().hooks.insert(
        "put",
        (
            env.ctx.pool.clone(),
            format!("select id from profile where id = '{}' for update nowait", env.profile),
        ),
    );
    let source = env.setup().await?;
    assert_eq!(env.fake().hooked, [("put", true)]);
    assert_eq!(env.setup().await?, source);
    let expected = DISABLED
        .into_iter()
        .chain(["nightscout", "future_vendor"])
        .collect::<BTreeSet<_>>();
    let key = {
        let state = env.fake();
        assert_eq!(
            state.disabled.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            expected
        );
        state.key.clone()
    };
    let (config, ciphertext): (Value, Vec<u8>) = sqlx::query_as(
        "select s.config, k.ciphertext from source s join openwearables_user w on w.source_id = s.id join secret k on k.id = w.secret_id where s.id = $1 and k.purpose = 'openwearables_api_key'"
    ).bind(source).fetch_one(&env.ctx.pool).await?;
    assert!(!config.to_string().contains(&key));
    assert!(!ciphertext.windows(key.len()).any(|bytes| bytes == key.as_bytes()));
    Ok(())
}

#[tokio::test]
async fn setup_refuses_a_provider_the_sidecar_keeps_on() -> anyhow::Result<()> {
    let env = Env::new().await?;
    env.fake().keep_on = Some("garmin".into());
    let err = env.setup().await.expect_err("garmin stayed on");
    assert!(err.to_string().contains("did not switch off garmin"), "{err}");
    assert_eq!(env.count("select count(*) from source where profile_id = $1").await?, 0);
    Ok(())
}

#[tokio::test]
async fn setup_names_the_failing_step_and_refuses_another_profiles_user() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let (password, key) = {
        let s = env.fake();
        (s.password.clone(), s.key.clone())
    };
    let err = env
        .setup_as(env.profile, &password, "wrong-key")
        .await
        .expect_err("wrong key");
    assert!(
        err.text().starts_with("ow_http: User check with the API key"),
        "{}",
        err.text()
    );
    let err = env
        .setup_as(env.profile, "wrong", &key)
        .await
        .expect_err("wrong password");
    assert!(err.text().starts_with("ow_http: Developer sign-in"), "{}", err.text());

    env.setup().await?;
    let switched = env.fake().disabled.len();
    let err = env
        .setup_as(env.other_profile, &password, &key)
        .await
        .expect_err("linked to Sam");
    assert!(err.text().contains("linked to another profile"), "{}", err.text());
    // Refused before any request: no provider was switched again.
    assert_eq!(env.fake().disabled.len(), switched);
    let profiles: Vec<Uuid> = sqlx::query_scalar(
        "select s.profile_id from openwearables_user w join source s on s.id = w.source_id where w.user_id = $1",
    )
    .bind(env.user)
    .fetch_all(&env.ctx.pool)
    .await?;
    assert_eq!(profiles, [env.profile]);
    Ok(())
}

#[tokio::test]
async fn the_operator_names_a_profile_by_id_or_short_name() -> anyhow::Result<()> {
    let env = Env::new().await?;
    assert_eq!(profile_id(&env.ctx.pool, "sam").await?, env.profile);
    assert_eq!(profile_id(&env.ctx.pool, &env.profile.to_string()).await?, env.profile);
    let err = profile_id(&env.ctx.pool, "nobody").await.expect_err("no such profile");
    assert!(err.text().contains("No profile is named nobody"), "{}", err.text());
    Ok(())
}

#[tokio::test]
async fn each_vendor_is_read_by_day_for_mapped_series_and_lands_with_its_hrv_window_scores_and_device()
-> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    // The sidecar sends every provider's rows when asked for Polar's.
    env.fake().ignore_filter_for = Some("polar".into());
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(out.skipped.get("provider_strava"), Some(&1));
    assert_eq!(out.skipped.get("provider_garmin"), Some(&2), "{:?}", out.skipped);
    // nightscout and the internal score; the score Oura sent under Polar's name
    assert_eq!(out.skipped.get("provider_other"), Some(&3), "{:?}", out.skipped);
    assert_eq!(out.skipped.get("provider_mismatch"), Some(&5), "{:?}", out.skipped);
    assert_eq!(
        out.skipped.get("computed_by_open_wearables"),
        Some(&1),
        "{:?}",
        out.skipped
    );
    assert!(out.problems.is_empty());

    let types: BTreeSet<&str> = series_types().into_iter().collect();
    {
        let fake = env.fake();
        let mut asked = BTreeSet::new();
        for (part, q) in &fake.asked {
            let provider = one(q, "provider").expect("a provider filter");
            asked.insert(provider.to_string());
            let start = instant(one(q, "start_time").or(one(q, "start_date")).expect("start"));
            let end = instant(one(q, "end_time").or(one(q, "end_date")).expect("end"));
            assert!(end - start <= Duration::days(1), "{part}: {q:?}");
            if part == "timeseries" {
                let sent: BTreeSet<&str> = q
                    .iter()
                    .filter(|(k, _)| k == "types")
                    .map(|(_, v)| v.as_str())
                    .collect();
                assert_eq!(sent, types);
            }
        }
        assert_eq!(asked, BTreeSet::from(["oura".into(), "polar".into(), "whoop".into()]));
        // The cursor pages, escaped.
        assert!(fake.asked.iter().any(|(_, q)| one(q, "cursor") == Some("c+2/=")));
    }
    assert!(types.contains("heart_rate") && types.contains("workout_effort_score") && !types.contains("latitude"));

    let actual: Vec<StoredSample> = sqlx::query_as(
        "select s.provider, s.device, w.metric, w.tz_offset_min, extract(epoch from w.t_end - w.t)::int
         from wearable_sample w join wearable_source s on s.id = w.source_id
         where w.profile_id = $1 order by s.provider, w.v",
    )
    .bind(env.profile)
    .fetch_all(&env.ctx.pool)
    .await?;
    assert_eq!(
        actual,
        [
            ("oura".into(), "Oura Ring".into(), "steps".into(), Some(-210), None),
            ("polar".into(), "Polar".into(), "hrv_rmssd".into(), Some(-210), Some(60)),
            (
                "polar".into(),
                "Polar Nightly Recharge".into(),
                "hrv_rmssd".into(),
                Some(-210),
                Some(86400)
            )
        ]
    );
    let actual: Vec<(String, String)> =
        sqlx::query_as("select provider, category from vendor_score where profile_id = $1 order by provider")
            .bind(env.profile)
            .fetch_all(&env.ctx.pool)
            .await?;
    assert_eq!(
        actual,
        [("oura".into(), "recovery".into()), ("whoop".into(), "activity".into())]
    );
    // Each stored row is remembered once, in the bundle of its vendor's day.
    let items: Vec<String> =
        sqlx::query_scalar("select encode(blob_sha256, 'hex') from source_item where source_id = $1 order by 1")
            .bind(id)
            .fetch_all(&env.ctx.pool)
            .await?;
    assert_eq!(items.len(), 5);
    let mut rows = 0;
    for digest in items.iter().collect::<BTreeSet<_>>() {
        let bundle: Value = serde_json::from_slice(&env.ctx.blobs.get_bytes(BlobOwner::Profile(env.profile), digest)?)?;
        rows += ["daily", "raw", "scores"]
            .iter()
            .map(|k| bundle[k].as_array().map_or(0, Vec::len))
            .sum::<usize>();
    }
    assert_eq!(rows, 5);
    Ok(())
}

#[tokio::test]
async fn a_poll_reads_seven_days_again_without_rewriting_identical_rows() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    poll(&env.ctx, &env.base, id).await?;
    let until = env.mark(id, "polar").await?.expect("Polar's cursor");
    let items = "select count(*) from source_item where profile_id = $1";
    let blobs = "select count(distinct blob_sha256) from source_item where profile_id = $1";
    let (stored, bundles) = (env.count(items).await?, env.count(blobs).await?);
    let rollup_write = "select max(xmin::text::bigint) from wearable_rollup \
        where profile_id = $1 and metric <> 'hr'";
    let rolled_up = env.count(rollup_write).await?;

    let asked = env.fake().asked.len();
    let rerun = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        env.first_start(asked, "polar"),
        Some(until - Duration::days(OVERLAP_DAYS))
    );
    assert_eq!(rerun.new, 0);
    assert!(rerun.duplicate >= 4, "{rerun:?}");
    assert_eq!((env.count(items).await?, env.count(blobs).await?), (stored, bundles));
    assert_eq!(env.count(rollup_write).await?, rolled_up);

    let late = Utc::now() - Duration::minutes(10);
    env.fake()
        .rows
        .push(sample("raw", "polar", "heart_rate", 61., "bpm", late));
    let next = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(next.new, 1);
    assert_eq!(env.count(rollup_write).await?, rolled_up);
    assert_eq!(
        (env.count(items).await?, env.count(blobs).await?),
        (stored + 1, bundles + 1)
    );
    let digest: String = sqlx::query_scalar(
        "select encode(blob_sha256, 'hex') from source_item where profile_id = $1 order by seen_at desc limit 1",
    )
    .bind(env.profile)
    .fetch_one(&env.ctx.pool)
    .await?;
    let bundle: Value = serde_json::from_slice(&env.ctx.blobs.get_bytes(BlobOwner::Profile(env.profile), &digest)?)?;
    assert_eq!(bundle["raw"].as_array().map(Vec::len), Some(1));
    assert_eq!(bundle["raw"][0]["value"], json!(61.0));
    assert_eq!(bundle["daily"].as_array().map(Vec::len), Some(0));
    Ok(())
}

#[tokio::test]
async fn a_long_window_keeps_each_stored_day_when_a_later_day_fails() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let now = Utc::now();
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active"]]);
        fake.rows = [5, 3, 1]
            .into_iter()
            .map(|d| {
                sample(
                    "raw",
                    "polar",
                    "heart_rate",
                    60. + d as f64,
                    "bpm",
                    now - Duration::days(d),
                )
            })
            .collect();
        fake.scores.clear();
        fake.fail_from = Some(now - Duration::days(4));
    }
    let err = poll(&env.ctx, &env.base, id)
        .await
        .expect_err("the sidecar fails from day -4");
    assert_eq!(err.text(), "ow_http: Open Wearables HTTP 503");
    let stored = "select count(*) from wearable_sample where profile_id = $1 and metric = 'hr'";
    assert_eq!(env.count(stored).await?, 1, "the day before the failure is kept");
    let mark = env.mark(id, "polar").await?.expect("the cursor moved");
    assert!(
        mark > now - Duration::days(5) && mark <= Utc::now() - Duration::days(4),
        "{mark}"
    );

    env.fake().fail_from = None;
    let asked = env.fake().asked.len();
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        env.first_start(asked, "polar"),
        Some(mark - Duration::days(OVERLAP_DAYS))
    );
    assert_eq!(env.count(stored).await?, 3);

    env.fake().repeat_cursor = true;
    let err = poll(&env.ctx, &env.base, id).await.expect_err("the cursor repeats");
    assert!(
        err.text().starts_with("PermanentJobError: repeated_page: "),
        "{}",
        err.text()
    );
    Ok(())
}

#[tokio::test]
async fn an_ended_connection_keeps_its_own_cursor_while_the_others_move() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    poll(&env.ctx, &env.base, id).await?;
    let (oura, polar, whoop) = (
        env.mark(id, "oura").await?.expect("Oura"),
        env.mark(id, "polar").await?.expect("Polar"),
        env.mark(id, "whoop").await?.expect("WHOOP"),
    );

    env.fake().connections = json!([["polar", "active"], ["oura", "revoked"], ["whoop", "expired"]]);
    let asked = env.fake().asked.len();
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        out.problems,
        [RunProblem {
            code: CONNECTION_ENDED.into(),
            message: "oura, whoop".into()
        }]
    );
    assert_eq!(env.mark(id, "oura").await?, Some(oura));
    assert_eq!(env.mark(id, "whoop").await?, Some(whoop));
    assert!(env.mark(id, "polar").await?.expect("Polar") > polar);
    assert!(
        env.fake().asked[asked..]
            .iter()
            .all(|(_, q)| one(q, "provider") == Some("polar"))
    );
    let reconsent = "select count(*) from source s where s.profile_id = $1 and s.reconsent_needed_at is not null";
    assert_eq!(env.count(reconsent).await?, 1);

    env.fake().connections = json!([["polar", "active"], ["oura", "active"], ["whoop", "active"]]);
    let asked = env.fake().asked.len();
    let out = poll(&env.ctx, &env.base, id).await?;
    assert!(out.problems.is_empty());
    assert_eq!(
        env.first_start(asked, "oura"),
        Some(oura - Duration::days(OVERLAP_DAYS))
    );
    assert_eq!(env.count(reconsent).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_vendor_with_an_unreadable_row_or_answer_holds_no_other_vendor_back() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        fake.connections = json!([["oura", "active"], ["polar", "active"]]);
        let mut unreadable = sample("raw", "oura", "steps", 0., "count", t + Duration::minutes(1));
        unreadable["value"] = json!("n/a");
        fake.rows = vec![
            sample("raw", "oura", "steps", 27., "count", t),
            unreadable,
            sample("raw", "polar", "heart_rate", 61., "bpm", t),
        ];
        fake.scores.clear();
    }
    // One row Oura sent that does not read is skipped and counted, not the whole page.
    let out = poll(&env.ctx, &env.base, id).await?;
    assert!(out.problems.is_empty(), "{:?}", out.problems);
    assert_eq!(out.skipped.get("unreadable_row"), Some(&1), "{:?}", out.skipped);
    let steps = "select count(*) from wearable_sample where profile_id = $1 and metric = 'steps'";
    let hr = "select count(*) from wearable_sample where profile_id = $1 and metric = 'hr'";
    assert_eq!(env.count(steps).await?, 1);
    assert_eq!(env.count(hr).await?, 1);
    let oura = env.mark(id, "oura").await?.expect("Oura's cursor moved");
    let polar = env.mark(id, "polar").await?.expect("Polar's cursor moved");
    // An Oura row read, so Oura keeps no clock for the row that did not.
    assert_eq!(unreadable_since(&env, id, "oura").await?, None);

    // An Oura answer that does not read stops Oura only; Polar, read after it, still moves.
    {
        let mut fake = env.fake();
        fake.broken_for = Some("oura".into());
        fake.connections = json!([["oura", "active"], ["polar", "active"], ["whoop", "expired"]]);
        fake.rows.push(sample(
            "raw",
            "polar",
            "heart_rate",
            62.,
            "bpm",
            Utc::now() - Duration::minutes(1),
        ));
    }
    let asked = env.fake().asked.len();
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        out.problems,
        [
            RunProblem {
                code: CONNECTION_ENDED.into(),
                message: "whoop".into()
            },
            RunProblem {
                code: VENDOR_FAILED.into(),
                message: "oura: ow_response: Invalid Open Wearables response. / Respuesta no válida de Open Wearables."
                    .into()
            }
        ]
    );
    assert_eq!(env.mark(id, "oura").await?, Some(oura));
    assert!(env.mark(id, "polar").await?.expect("Polar") > polar);
    assert!(env.first_start(asked, "polar").is_some());
    assert_eq!(env.count(hr).await?, 2);
    Ok(())
}

#[tokio::test]
async fn a_key_rotation_while_a_day_is_read_writes_nothing() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let mut tx = env.ctx.pool.begin().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(env.profile)
        .fetch_one(&mut *tx)
        .await?;
    let rotated = store_secret(
        &mut tx,
        &SecretBox::from_settings(&env.ctx.settings)?,
        household,
        PURPOSE,
        None,
        &SecretString::new("rotated"),
    )
    .await?;
    tx.commit().await?;
    env.fake().connections = json!([["oura", "active"]]);
    env.fake().hooks.insert(
        "scores",
        (
            env.ctx.pool.clone(),
            format!(
                "update openwearables_user set secret_id = '{rotated}' where user_id = '{}'",
                env.user
            ),
        ),
    );
    // The poll of the old key does not count as a sync: no last success, no cursor.
    let err = poll(&env.ctx, &env.base, id)
        .await
        .expect_err("the binding changed while the day was read");
    assert!(err.text().starts_with("ow_binding_changed: "), "{}", err.text());
    assert_eq!(env.fake().hooked, [("scores", true)]);
    for table in ["wearable_sample", "vendor_score", "source_item"] {
        assert_eq!(
            env.count(&format!("select count(*) from {table} where profile_id = $1"))
                .await?,
            0,
            "{table}"
        );
    }
    assert_eq!(env.mark(id, "oura").await?, None);
    Ok(())
}

#[tokio::test]
async fn a_deleted_profiles_user_is_removed_by_the_reconcile_job_even_when_an_answer_was_lost() -> anyhow::Result<()> {
    let env = Env::new().await?;
    env.seed_source().await?;
    schedule_reconcile(&env.ctx).await?;
    let queued = "select count(*) from job where kind = 'openwearables.reconcile' and $1::uuid is not null";
    assert_eq!(env.count(queued).await?, 0);

    let mut tx = env.ctx.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, env.profile).await?;
    tx.commit().await?;
    assert_eq!(pending(&env.ctx.pool).await?, [env.user]);
    schedule_reconcile(&env.ctx).await?;
    assert_eq!(env.count(queued).await?, 1);
    let job = jobs::claim(&env.ctx.pool, "core", "test", Some(&[RECONCILE.to_string()][..]))
        .await?
        .expect("the queued reconcile job");

    env.fake().delete_status = Some(StatusCode::SERVICE_UNAVAILABLE);
    assert!(reconcile_job(&env.ctx, &env.base, &job).await.is_err());
    assert_eq!(pending(&env.ctx.pool).await?, [env.user]);
    // The sidecar deleted the user, but the answer was lost: the retry reads 404.
    env.fake().delete_status = Some(StatusCode::NOT_FOUND);
    assert_eq!(
        reconcile_job(&env.ctx, &env.base, &job).await?,
        Some(json!({"deleted": true}))
    );
    assert!(pending(&env.ctx.pool).await?.is_empty());
    assert_eq!(
        reconcile_job(&env.ctx, &env.base, &job).await?,
        Some(json!({"deleted": false}))
    );
    assert_eq!(env.fake().deleted, [env.user, env.user]);
    let left: i64 = sqlx::query_scalar("select count(*) from secret where purpose = 'openwearables_api_key'")
        .fetch_one(&env.ctx.pool)
        .await?;
    assert_eq!(left, 0);
    Ok(())
}

#[test]
fn the_fake_health_scores_match_the_recorded_schema() -> anyhow::Result<()> {
    let validator = schema("HealthScoreResponse")?;
    for row in fake_scores(Utc::now()) {
        let errors: Vec<String> = validator.iter_errors(&row).map(|e| e.to_string()).collect();
        assert!(errors.is_empty(), "{row}: {errors:?}");
    }
    // The check can fail: an id that is not a UUID, or no data_source_id, breaks the schema.
    let mut named = fake_scores(Utc::now()).swap_remove(0);
    named["id"] = json!("recovery");
    assert!(!validator.is_valid(&named));
    let sourceless: serde_json::Map<String, Value> = fake_scores(Utc::now())
        .swap_remove(0)
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(field, _)| *field != "data_source_id")
        .map(|(field, v)| (field.clone(), v.clone()))
        .collect();
    assert!(!validator.is_valid(&Value::Object(sourceless)));
    Ok(())
}

#[tokio::test]
async fn setup_names_the_step_whose_answer_does_not_read() -> anyhow::Result<()> {
    let env = Env::new().await?;
    env.fake().malformed = Some("user");
    let err = env.setup().await.expect_err("the user answer has no id");
    assert!(err.to_string().contains("User check with the API key"), "{err}");
    env.fake().malformed = Some("login");
    let err = env.setup().await.expect_err("the sign-in answer has no token");
    assert!(err.to_string().contains("Developer sign-in"), "{err}");
    assert!(err.to_string().starts_with("ow_response: "), "{err}");
    Ok(())
}

#[tokio::test]
async fn a_sample_can_return_to_a_previous_value() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active"]]);
        fake.rows = vec![sample("raw", "polar", "heart_rate", 61., "bpm", t)];
        fake.scores.clear();
    }
    let value = "select v::int8 from wearable_sample where profile_id = $1 and metric = 'hr'";
    let average = "select v_avg::int8 from wearable_rollup where profile_id = $1 and metric = 'hr' and bucket = 'day'";
    for expected in [61, 64, 61] {
        env.fake().rows[0]["value"] = json!(expected);
        poll(&env.ctx, &env.base, id).await?;
        assert_eq!(env.count(value).await?, expected);
        assert_eq!(env.count(average).await?, expected);
    }
    assert_eq!(
        env.count("select count(*) from source_item where profile_id = $1")
            .await?,
        2
    );
    Ok(())
}

#[tokio::test]
async fn an_impossible_value_is_counted_and_never_averaged() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active"]]);
        fake.rows = vec![
            sample("raw", "polar", "oxygen_saturation", 50., "%", t),
            sample(
                "raw",
                "polar",
                "oxygen_saturation",
                150.,
                "%",
                t + chrono::Duration::minutes(5),
            ),
            sample(
                "raw",
                "polar",
                "steps",
                -40.,
                "count",
                t + chrono::Duration::minutes(10),
            ),
        ];
        fake.scores.clear();
    }
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(out.skipped.get("invalid_value"), Some(&2), "{out:?}");
    assert_eq!(
        env.count("select count(*) from wearable_sample where profile_id = $1")
            .await?,
        1
    );
    assert_eq!(
        env.count(
            "select v_avg::int8 from wearable_rollup where profile_id = $1 and metric = 'spo2' and bucket = 'day'"
        )
        .await?,
        50
    );
    Ok(())
}

/// Polar reports a recent sync, but every Polar reading it sends is impossible (an SpO2 of 150 %): a
/// rejected reading is data that does not arrive, so Polar's clock for rows that do not read starts,
/// and the value is still counted as invalid.
#[tokio::test]
async fn impossible_readings_alone_start_the_unusable_data_clock() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", Utc::now()]]);
        fake.rows = vec![sample("raw", "polar", "oxygen_saturation", 150., "%", t)];
        fake.scores.clear();
    }
    let before = Utc::now();
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(out.skipped.get("invalid_value"), Some(&1), "{out:?}");
    assert!(
        unreadable_since(&env, id, "polar").await? >= Some(before),
        "impossible readings started no clock: {out:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_vendor_score_can_return_to_a_previous_value() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        fake.connections = json!([["oura", "active"]]);
        fake.rows.clear();
        fake.scores = vec![score(json!({
            "provider": "oura", "category": "recovery", "recorded_at": t, "value": 80
        }))];
    }
    let value = "select value::int8 from vendor_score where profile_id = $1";
    for expected in [80, 87, 80] {
        env.fake().scores[0]["value"] = json!(expected);
        poll(&env.ctx, &env.base, id).await?;
        assert_eq!(env.count(value).await?, expected);
    }
    Ok(())
}

#[tokio::test]
async fn a_corrected_zone_offset_replaces_the_stored_one() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active"]]);
        fake.rows = vec![sample("raw", "polar", "heart_rate", 61., "bpm", t)];
        fake.scores.clear();
    }
    poll(&env.ctx, &env.base, id).await?;
    let tz = "select tz_offset_min::int8 from wearable_sample where profile_id = $1 and metric = 'hr'";
    assert_eq!(env.count(tz).await?, -210);
    // Polar corrects the zone only: the same instant and the same value.
    env.fake().rows[0]["zone_offset"] = json!("+01:00");
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(env.count(tz).await?, 60);
    env.fake().rows[0]["zone_offset"] = json!("-03:30");
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(env.count(tz).await?, -210);
    let rows = "select count(*) from wearable_sample where profile_id = $1";
    assert_eq!(env.count(rows).await?, 1);
    Ok(())
}

#[tokio::test]
async fn an_overlap_that_keeps_failing_holds_no_newer_day_back() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active"]]);
        fake.rows = vec![sample("raw", "polar", "heart_rate", 61., "bpm", t)];
        fake.scores.clear();
    }
    poll(&env.ctx, &env.base, id).await?;
    let mark = env.mark(id, "polar").await?.expect("Polar's cursor");
    // From now on every re-read of the days before the mark fails, while a newer day reads.
    {
        let mut fake = env.fake();
        fake.fail_before = Some(mark);
        fake.rows
            .push(sample("raw", "polar", "heart_rate", 62., "bpm", Utc::now()));
    }
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        out.problems,
        [RunProblem {
            code: VENDOR_FAILED.into(),
            message: "polar: ow_http: Open Wearables HTTP 503".into()
        }]
    );
    let hr = "select count(*) from wearable_sample where profile_id = $1 and metric = 'hr'";
    assert_eq!(env.count(hr).await?, 2, "the newer day is stored");
    let moved = env.mark(id, "polar").await?.expect("Polar's cursor");
    assert!(moved > mark, "{moved} after {mark}");
    // The next poll tries the failed days again, from the oldest UTC day the vendor still owes.
    let asked = env.fake().asked.len();
    poll(&env.ctx, &env.base, id).await?;
    let oldest = mark - Duration::days(OVERLAP_DAYS);
    assert_eq!(
        env.first_start(asked, "polar"),
        Some(oldest.date_naive().and_time(chrono::NaiveTime::MIN).and_utc())
    );
    Ok(())
}

#[tokio::test]
async fn a_re_read_day_that_failed_is_read_again_after_the_cursor_moves_past_it() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active"]]);
        fake.rows = vec![sample("raw", "polar", "heart_rate", 61., "bpm", t)];
        fake.scores.clear();
    }
    poll(&env.ctx, &env.base, id).await?;
    // Polar's last stored day ended two days ago, so this poll's window reaches nine days back.
    let stored = env.mark(id, "polar").await?.expect("Polar's cursor") - Duration::days(2);
    sqlx::query(
        "update source set cursor = jsonb_set(cursor, '{providers,polar}', to_jsonb($2::timestamptz)) where id = $1",
    )
    .bind(id)
    .bind(stored)
    .execute(&env.ctx.pool)
    .await?;
    // The oldest day of the window fails once; the other days and the newer ones read.
    let oldest = env.mark(id, "polar").await?.expect("stored cursor") - Duration::days(OVERLAP_DAYS);
    env.fake().fail_once_at = Some(oldest);
    env.fake().rows.push(sample(
        "raw",
        "polar",
        "heart_rate",
        63.,
        "bpm",
        Utc::now() - Duration::minutes(5),
    ));
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        out.problems,
        [RunProblem {
            code: VENDOR_FAILED.into(),
            message: "polar: ow_http: Open Wearables HTTP 503".into()
        }]
    );
    let hr = "select count(*) from wearable_sample where profile_id = $1 and metric = 'hr'";
    assert_eq!(env.count(hr).await?, 2, "the newer day is stored");
    let moved = env.mark(id, "polar").await?.expect("Polar's cursor");
    assert!(
        moved - Duration::days(OVERLAP_DAYS) > oldest + Duration::days(1),
        "the failed day left the window"
    );
    // A reading the vendor sent late for the failed day arrives at the next poll, once.
    env.fake().rows.push(sample(
        "raw",
        "polar",
        "heart_rate",
        64.,
        "bpm",
        oldest + Duration::hours(18),
    ));
    let out = poll(&env.ctx, &env.base, id).await?;
    assert!(out.problems.is_empty(), "{:?}", out.problems);
    assert_eq!(env.count(hr).await?, 3, "the late reading of the failed day is stored");
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(env.count(hr).await?, 3);
    // the day read, so the vendor owes nothing more
    let cursor: Value = sqlx::query_scalar("select cursor from source where id = $1")
        .bind(id)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert!(cursor["holes"].get("polar").is_none(), "{cursor}");
    Ok(())
}

/// The re-read window starts at the mark, which moves with every poll, so the failed re-reads of polls
/// minutes apart overlap. They are owed as whole UTC days: a day that failed is still read once the
/// vendor recovers, after more failing polls than MAX_HOLES has room for as overlapping reads.
#[tokio::test]
async fn overlapping_failed_re_reads_keep_their_day_owed_past_the_hole_limit() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active"]]);
        fake.rows = vec![sample("raw", "polar", "heart_rate", 61., "bpm", t)];
        fake.scores.clear();
    }
    poll(&env.ctx, &env.base, id).await?;
    // Every read that starts before `m` fails from now on, while the newer days read. `m` goes into the
    // cursor through Postgres, which keeps microseconds: a finer `m` would read back before itself, and
    // the read of the day at the mark would fail too.
    let m = (env.mark(id, "polar").await?.expect("Polar's cursor") - Duration::days(1)).trunc_subsecs(6);
    env.fake().fail_before = Some(m);
    let set_mark = "update source set cursor = jsonb_set(cursor, '{providers,polar}', to_jsonb($2::timestamptz)) \
                    where id = $1";
    // More polls than MAX_HOLES, a minute apart: each fails the seven re-read days before its mark, and
    // owed as one entry per failed read they would push the oldest out.
    for k in 0..=MAX_HOLES as i64 {
        sqlx::query(set_mark)
            .bind(id)
            .bind(m + Duration::minutes(k))
            .execute(&env.ctx.pool)
            .await?;
        poll(&env.ctx, &env.base, id).await?;
    }
    let cursor: Value = sqlx::query_scalar("select cursor from source where id = $1")
        .bind(id)
        .fetch_one(&env.ctx.pool)
        .await?;
    let owed = cursor["holes"]["polar"].clone();
    // The vendor recovers, with a reading it sent late for the oldest failed read, which the re-read
    // window no longer reaches.
    let hr = "select count(*) from wearable_sample where profile_id = $1 and metric = 'hr'";
    let before = env.count(hr).await?;
    {
        let mut fake = env.fake();
        fake.fail_before = None;
        fake.rows.push(sample(
            "raw",
            "polar",
            "heart_rate",
            64.,
            "bpm",
            m - Duration::days(OVERLAP_DAYS) + Duration::seconds(30),
        ));
    }
    sqlx::query(set_mark)
        .bind(id)
        .bind(m + Duration::minutes(90))
        .execute(&env.ctx.pool)
        .await?;
    let out = poll(&env.ctx, &env.base, id).await?;
    assert!(out.problems.is_empty(), "{:?}", out.problems);
    assert_eq!(
        env.count(hr).await?,
        before + 1,
        "the late reading of the oldest failed day is stored"
    );
    let days = owed.as_array().map_or(0, Vec::len);
    assert!(
        days > 0 && days <= 9,
        "whole days, not one entry per failed read: {owed}"
    );
    let cursor: Value = sqlx::query_scalar("select cursor from source where id = $1")
        .bind(id)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert!(cursor["holes"].get("polar").is_none(), "{cursor}");
    Ok(())
}

/// Run `poll` between `begin_run` and `finish_run`, as the source.poll job does, and read the run
/// back: its status, its problems and its error.
async fn recorded(env: &Env, id: Uuid) -> anyhow::Result<(String, Value, Option<String>)> {
    let run = sources::begin_run(&mut *env.ctx.pool.acquire().await?, id, "poll", None).await?;
    let result = poll(&env.ctx, &env.base, id).await;
    let mut conn = env.ctx.pool.acquire().await?;
    match &result {
        Ok(o) => sources::finish_run(&mut conn, run, Ok(o)).await?,
        Err(e) => sources::finish_run(&mut conn, run, Err(&e.text())).await?,
    }
    Ok(
        sqlx::query_as("select status, errors, error from source_run where id = $1")
            .bind(run)
            .fetch_one(&mut *conn)
            .await?,
    )
}

#[tokio::test]
async fn an_ended_vendor_stays_on_the_run_record_when_every_active_vendor_fails() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    {
        let mut fake = env.fake();
        fake.connections = json!([["oura", "revoked"], ["polar", "active"]]);
        fake.fail_from = Some(Utc::now() - Duration::days(BACKFILL_DAYS + 1));
    }
    let (status, errors, error) = recorded(&env, id).await?;
    assert_eq!(status, "error");
    assert_eq!(
        errors[0],
        json!({"code": CONNECTION_ENDED, "message": "oura"}),
        "{errors}"
    );
    assert_eq!(error.as_deref(), Some("ow_http: Open Wearables HTTP 503"));
    let household: Uuid = sqlx::query_scalar("select household_id from source where id = $1")
        .bind(id)
        .fetch_one(&env.ctx.pool)
        .await?;
    let health = sources::source_health(&mut *env.ctx.pool.acquire().await?, household).await?;
    let row = health.iter().find(|h| h.id == id).expect("the source's health row");
    assert_eq!(row.last_run_problem.as_deref(), Some("ow_connection_ended: oura"));
    assert_eq!(row.last_run_status.as_deref(), Some("error"));
    assert_eq!((row.last_success_at, row.consecutive_failures), (None, 1));
    Ok(())
}

#[tokio::test]
async fn a_cleanup_the_sidecar_refuses_stops_retrying_until_the_operator_ends_it() -> anyhow::Result<()> {
    let env = Env::new().await?;
    env.seed_source().await?;
    let mut tx = env.ctx.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, env.profile).await?;
    tx.commit().await?;
    schedule_reconcile(&env.ctx).await?;
    let job = jobs::claim(&env.ctx.pool, "core", "test", Some(&[RECONCILE.to_string()][..]))
        .await?
        .expect("the queued reconcile job");

    // The stored key was revoked in Open Wearables: the sidecar answers 401 to it, every time.
    let working = token_hex(20);
    env.fake().key = working.clone();
    let err = reconcile_job(&env.ctx, &env.base, &job)
        .await
        .expect_err("the sidecar refused the key");
    assert!(err.permanent, "a retry with the same key cannot help: {}", err.text());
    let text = err.text();
    assert!(
        text.contains(&env.user.to_string()) && text.contains("openwearables-delete"),
        "{text}"
    );
    // The scheduler queues no cleanup for it again, and the dead job's problem reaches the household.
    assert!(pending(&env.ctx.pool).await?.is_empty());
    schedule_reconcile(&env.ctx).await?;
    let queued =
        "select count(*) from job where kind = 'openwearables.reconcile' and state = 'queued' and $1::uuid is not null";
    assert_eq!(env.count(queued).await?, 0);
    let household: Uuid = sqlx::query_scalar("select household_id from secret where purpose = $1")
        .bind(PURPOSE)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert_eq!(job.payload["household_id"], json!(household));
    // Linking the user again names the command too.
    let password = env.fake().password.clone();
    let err = env
        .setup_as(env.other_profile, &password, &working)
        .await
        .expect_err("the user waits for the operator");
    assert!(err.text().contains("openwearables-delete"), "{}", err.text());

    // The operator runs the command with a key the sidecar takes: the user is deleted, nothing is left.
    delete_with_key(&env.ctx, &env.base, env.user, &SecretString::new(&working)).await?;
    // The refused request never reached the handler; this one did.
    assert_eq!(env.fake().deleted, [env.user]);
    let left: i64 = sqlx::query_scalar(
        "select (select count(*) from openwearables_user) + (select count(*) from secret where purpose = $1)",
    )
    .bind(PURPOSE)
    .fetch_one(&env.ctx.pool)
    .await?;
    assert_eq!(left, 0);
    Ok(())
}

#[tokio::test]
async fn the_operator_retires_a_link_the_new_sidecar_does_not_know() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    poll(&env.ctx, &env.base, id).await?;
    let stored = "select count(*) from wearable_sample where profile_id = $1";
    let samples = env.count(stored).await?;
    // Open Wearables was set up again (a restore onto new volumes): a new key, and no old user.
    let working = token_hex(20);
    {
        let mut fake = env.fake();
        fake.key = working.clone();
        fake.delete_status = Some(StatusCode::NOT_FOUND);
    }
    delete_with_key(&env.ctx, &env.base, env.user, &SecretString::new(&working)).await?;
    let sources = "select count(*) from source where profile_id = $1 and kind = 'openwearables'";
    assert_eq!(env.count(sources).await?, 0);
    assert!(pending(&env.ctx.pool).await?.is_empty());
    let links: i64 = sqlx::query_scalar("select count(*) from openwearables_user")
        .fetch_one(&env.ctx.pool)
        .await?;
    assert_eq!(links, 0);
    // The readings it brought stay with the profile.
    assert_eq!(env.count(stored).await?, samples);
    let err = delete_with_key(&env.ctx, &env.base, env.user, &SecretString::new(&working))
        .await
        .expect_err("nothing left to delete");
    assert!(err.text().contains("knows no Open Wearables user"), "{}", err.text());
    Ok(())
}

#[test]
fn a_base_address_that_is_not_an_http_origin_is_an_error() {
    let base = Url::parse("mailto:operator@example.invalid").expect("a URL");
    let err = endpoint(&base, &["users"], &[]).expect_err("no path to extend");
    assert!(err.text().contains("not an HTTP origin"), "{}", err.text());
    assert_eq!(
        endpoint(&Url::parse("http://ow-app:8000").expect("a URL"), &["users", "u"], &[])
            .expect("an endpoint")
            .as_str(),
        "http://ow-app:8000/api/v1/users/u"
    );
}

/// Give scripts the same health/run updates as a poll completing on the injected clock.
async fn record_gap_test_run(env: &Env, source: Uuid, now: DateTime<Utc>, failed: bool) -> anyhow::Result<()> {
    let mut tx = env.ctx.pool.begin().await?;
    let run = sources::begin_run(&mut tx, source, "poll", None).await?;
    let ok = RunOutcome::default();
    sources::finish_run(&mut tx, run, if failed { Err("vendor unavailable") } else { Ok(&ok) }).await?;
    sqlx::query("update source_run set started_at = $2, finished_at = $2 where id = $1")
        .bind(run)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "update source set last_run_at = $2,
         last_error_at = case when $3 then $2 else last_error_at end,
         last_success_at = case when $3 then last_success_at else $2 end where id = $1",
    )
    .bind(source)
    .bind(now)
    .bind(failed)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn thirty_days_of_sync_gaps_open_once_and_close_on_recovery() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let ow = env.seed_source().await?;
    gaps::register();
    let registered = &env.ctx;
    let start = instant("2026-01-01T00:00:00Z");
    let household: Uuid = sqlx::query_scalar("select household_id from source where id = $1")
        .bind(ow)
        .fetch_one(&registered.pool)
        .await?;
    let mut conn = registered.pool.acquire().await?;
    let dexcom = sources::create_source(
        &mut conn,
        &NewSource {
            profile_id: Some(env.profile),
            poll_seconds: Some(900),
            ..NewSource::new(household, "dexcom", "Dexcom")
        },
    )
    .await?;
    drop(conn);

    let mut observed = BTreeMap::new();
    let mut missed = Vec::new();
    let mut false_alerts = Vec::new();
    for tick in 0..30 * 24 * 4 {
        let now = start + Duration::minutes(tick * 15);
        let hour = tick / 4;
        let failed = (250 * 4..251 * 4).contains(&tick) || tick == 300 * 4;
        let dexcom_failed = (360 * 4..361 * 4).contains(&tick);
        if tick == 300 * 4 + 1 {
            // One scheduler pass queues the retry of the poll that failed and then checks for gaps,
            // so the check runs before the retry can end. One failed poll is not a gap.
            sources::scheduler_tick_at(registered, now + Duration::seconds(10)).await?;
            let open: i64 =
                sqlx::query_scalar("select count(*) from review_item where kind = 'source_gap' and status = 'open'")
                    .fetch_one(&registered.pool)
                    .await?;
            assert_eq!(open, 0, "one failed poll opened an alert before its retry ran");
        }
        // The sidecar stays up when a vendor stops sending data or needs a new sign-in.
        if !failed && (tick % 48 == 0 || [126, 127, 198, 251].contains(&hour) && tick % 4 == 0 || tick == 300 * 4 + 1) {
            let (polar, synced) = match hour {
                48..72 => ("active", start + Duration::hours(48)),
                120..126 => ("expired", start + Duration::hours(119)),
                126 => ("active", start + Duration::hours(105)),
                _ => ("active", now),
            };
            let whoop = if (192..198).contains(&hour) {
                "revoked"
            } else {
                "active"
            };
            {
                let mut fake = env.fake();
                fake.connections = json!([["polar", polar, synced], ["whoop", whoop, now]]);
                fake.rows.clear();
                fake.scores.clear();
            }
            poll(registered, &env.base, ow).await?;
        }
        if failed || [0, 251 * 4, 300 * 4 + 1].contains(&tick) {
            record_gap_test_run(&env, ow, now, failed).await?;
        }
        if tick % 4 == 0 || (360 * 4..361 * 4).contains(&tick) {
            // Only failed Dexcom pulls are checked until its connector reports vendor freshness (slice 38).
            record_gap_test_run(&env, dexcom, now, dexcom_failed).await?;
        }

        let expected = if (68 * 4 + 1..72 * 4).contains(&tick)
            || (120..127).contains(&hour)
            || (192..198).contains(&hour)
            || (250 * 4 + 2..251 * 4).contains(&tick)
        {
            Some(ow)
        } else if (360 * 4 + 2..361 * 4).contains(&tick) {
            Some(dexcom)
        } else {
            None
        };
        if tick == 68 * 4 + 1 {
            tokio::try_join!(
                sources::scheduler_tick_at(registered, now),
                sources::scheduler_tick_at(registered, now),
            )?;
            // A concurrent scheduler may have captured its clock before the alert was due.
            sources::scheduler_tick_at(registered, now - Duration::minutes(15)).await?;
        } else {
            sources::scheduler_tick_at(registered, now).await?;
        }
        let rows: Vec<(Uuid, Uuid, Value)> =
            sqlx::query_as("select ref_id, id, payload from review_item where kind = 'source_gap' and status = 'open'")
                .fetch_all(&registered.pool)
                .await?;
        if let Some(source) = expected
            && !rows.iter().any(|(id, _, _)| *id == source)
        {
            missed.push((hour, tick % 4 * 15));
        }
        if rows.len() > usize::from(expected.is_some()) || rows.iter().any(|(id, _, _)| Some(*id) != expected) {
            false_alerts.push((hour, tick % 4 * 15));
        }
        for (source, id, payload) in rows {
            let expected_name = match hour {
                192..198 => "WHOOP",
                250 => "Open Wearables",
                360 => "Dexcom",
                _ => "Polar",
            };
            // A sidecar that does not answer needs the service checked, not the accounts reconnected.
            let advice = if expected_name == "Open Wearables" {
                [("en", "is running"), ("es", "está en marcha")]
            } else {
                [("en", "reconnect"), ("es", "volver a conectar")]
            };
            for (lang, words) in advice {
                let text = payload["message"][lang].as_str().unwrap_or_default();
                assert!(text.contains(expected_name), "{source} at {now}: {text}");
                assert!(text.contains(words), "{text}");
            }
            observed.entry(id).or_insert(tick);
        }
    }
    assert!(
        missed.is_empty(),
        "{} missed ticks, first {:?}",
        missed.len(),
        missed.first()
    );
    assert!(
        false_alerts.is_empty(),
        "{} false ticks, first {:?}",
        false_alerts.len(),
        false_alerts.first()
    );
    let mut opened: Vec<_> = observed.into_values().collect();
    opened.sort();
    assert_eq!(opened, [68 * 4 + 1, 120 * 4, 192 * 4, 250 * 4 + 2, 360 * 4 + 2]);
    let decided: Vec<DateTime<Utc>> = sqlx::query_scalar(
        "select decided_at from review_item where kind = 'source_gap' and status = 'dismissed' order by decided_at",
    )
    .fetch_all(&registered.pool)
    .await?;
    assert_eq!(
        decided,
        [72, 127, 198, 251, 361].map(|hour| start + Duration::hours(hour))
    );
    Ok(())
}

#[tokio::test]
async fn a_source_gap_ends_when_a_device_is_disabled_or_deleted() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    env.fake().connections = json!([["polar", "expired"]]);
    poll(&env.ctx, &env.base, id).await?;

    let open = || async {
        sqlx::query_scalar::<_, Uuid>(
            "select id from review_item where kind = 'source_gap' and ref_id = $1 and status = 'open'",
        )
        .bind(id)
        .fetch_one(&env.ctx.pool)
        .await
    };
    sources::scheduler_tick(&env.ctx).await?;
    let first = open().await?;
    let mut conn = env.ctx.pool.acquire().await?;
    let user: Uuid = sqlx::query_scalar(
        "select u.id from app_user u join source s on s.household_id = u.household_id where s.id = $1 limit 1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    ownhealth_core::review::dismiss(&mut conn, first, user, Some("acknowledged")).await?;
    sources::scheduler_tick(&env.ctx).await?;
    assert!(
        matches!(open().await, Err(sqlx::Error::RowNotFound)),
        "the gap is still in progress"
    );
    for enabled in [false, true] {
        sources::update_source(
            &mut conn,
            id,
            &sources::SourcePatch {
                enabled: Some(enabled),
                ..sources::SourcePatch::default()
            },
        )
        .await?;
        sources::scheduler_tick(&env.ctx).await?;
        if !enabled {
            assert!(matches!(open().await, Err(sqlx::Error::RowNotFound)));
        }
    }
    assert_ne!(first, open().await?);
    assert!(sources::delete_source(&mut conn, id).await?);
    assert!(matches!(open().await, Err(sqlx::Error::RowNotFound)));
    let unavailable: i64 = sqlx::query_scalar(
        "select count(*) from review_item where ref_id = $1 and status = 'dismissed'
         and (decision_reason = 'source_unavailable' or (decision_reason = 'acknowledged' and payload ? 'ended_at'))",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(unavailable, 2);
    Ok(())
}

async fn open_gaps(env: &Env, source: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select id from review_item where kind = 'source_gap' and ref_id = $1 and status = 'open' order by created_at",
    )
    .bind(source)
    .fetch_all(&env.ctx.pool)
    .await?)
}

/// The scheduler queues the retry of a failed poll and checks for gaps in the same pass, so the check
/// always runs before that retry ends. A single failed poll must not open an alert.
#[tokio::test]
async fn one_failed_poll_opens_no_alert_before_its_retry() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let ow = env.seed_source().await?;
    gaps::register();
    let t0 = instant("2026-01-01T00:00:00Z");
    record_gap_test_run(&env, ow, t0, false).await?;
    sources::scheduler_tick_at(&env.ctx, t0).await?;
    // the next poll starts 15 min later and fails after 2 s
    let start = t0 + Duration::minutes(15);
    record_gap_test_run(&env, ow, start, true).await?;
    sqlx::query("update source_run set finished_at = $2 where source_id = $1 and started_at = $3")
        .bind(ow)
        .bind(start + Duration::seconds(2))
        .bind(start)
        .execute(&env.ctx.pool)
        .await?;
    // the first 30 s tick after last_run_at + 900 s: it queues the retry, then checks for gaps
    let check = start + Duration::minutes(15) + Duration::seconds(10);
    sources::scheduler_tick_at(&env.ctx, check).await?;
    assert!(open_gaps(&env, ow).await?.is_empty(), "one failed poll is not a gap");
    // the retry fails too: now the pull has failed for longer than the interval
    record_gap_test_run(&env, ow, check, true).await?;
    sources::scheduler_tick_at(&env.ctx, check + Duration::seconds(30)).await?;
    assert_eq!(open_gaps(&env, ow).await?.len(), 1, "a failed retry confirms the gap");
    Ok(())
}

/// A source delete that waits on a gap check holding the source row: the alert that check filed must
/// not stay open for a source that no longer exists.
#[tokio::test]
async fn a_delete_that_waits_on_a_gap_check_closes_the_alert_it_filed() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from source where id = $1")
        .bind(id)
        .fetch_one(&env.ctx.pool)
        .await?;
    // what the gap check does: lock the source row, then file the alert
    let mut check = env.ctx.pool.begin().await?;
    sqlx::query("select 1 from source where id = $1 for no key update")
        .bind(id)
        .execute(&mut *check)
        .await?;
    let pool = env.ctx.pool.clone();
    let delete = tokio::spawn(async move {
        let mut c = pool.acquire().await?;
        anyhow::Ok(sources::delete_source(&mut c, id).await?)
    });
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert!(!delete.is_finished(), "the delete waits on the check's row lock");
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, ref_table, ref_id, payload) \
         values ($1, $2, 'source_gap', 'source', $3, '{}')",
    )
    .bind(household)
    .bind(env.profile)
    .bind(id)
    .execute(&mut *check)
    .await?;
    check.commit().await?;
    assert!(delete.await??);
    assert!(
        open_gaps(&env, id).await?.is_empty(),
        "an open alert outlived its deleted source"
    );
    Ok(())
}

/// Open Wearables may report an active connection without a sync time. The last known one is kept,
/// so the staleness of a vendor keeps counting from it.
#[tokio::test]
async fn an_active_connection_without_a_sync_time_keeps_the_last_known_one() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let synced = instant("2026-01-01T00:00:00Z");
    for reported in [json!(synced), Value::Null] {
        env.fake().connections = json!([["polar", "active", reported]]);
        poll(&env.ctx, &env.base, id).await?;
    }
    let kept: Value =
        sqlx::query_scalar("select cursor #> '{connections,polar,last_synced_at}' from source where id = $1")
            .bind(id)
            .fetch_one(&env.ctx.pool)
            .await?;
    assert_eq!(serde_json::from_value::<Option<DateTime<Utc>>>(kept)?, Some(synced));
    Ok(())
}

/// A gap that ends because the vendor syncs again closes as recovered; one that ends because the
/// person switched the device off closes as unavailable.
#[tokio::test]
async fn an_alert_closes_with_the_reason_its_gap_ended() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let reason = |item: Uuid| {
        let pool = env.ctx.pool.clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>)>(
                "select status, decision_reason from review_item where id = $1",
            )
            .bind(item)
            .fetch_one(&pool)
            .await
        }
    };
    env.fake().connections = json!([["polar", "expired"]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [first] = open[..] else {
        anyhow::bail!("one alert expected");
    };
    env.fake().connections = json!([["polar", "active"]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    assert_eq!(
        reason(first).await?,
        ("dismissed".into(), Some("sync_recovered".into()))
    );

    env.fake().connections = json!([["polar", "expired"]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [second] = open[..] else {
        anyhow::bail!("one alert expected");
    };
    let mut conn = env.ctx.pool.acquire().await?;
    let off = sources::SourcePatch {
        enabled: Some(false),
        ..sources::SourcePatch::default()
    };
    sources::update_source(&mut conn, id, &off).await?;
    sources::scheduler_tick(&env.ctx).await?;
    assert_eq!(
        reason(second).await?,
        ("dismissed".into(), Some("source_unavailable".into()))
    );
    Ok(())
}

/// OwnHealth opens and closes a sync alert itself, so a rejected one cannot be reopened by hand.
#[tokio::test]
async fn a_rejected_sync_alert_cannot_be_reopened() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    env.fake().connections = json!([["polar", "expired"]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected");
    };
    let mut conn = env.ctx.pool.acquire().await?;
    let user: Uuid = sqlx::query_scalar(
        "select u.id from app_user u join source s on s.household_id = u.household_id where s.id = $1 limit 1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    ownhealth_core::review::reject(&mut conn, item, user, "not mine").await?;
    let refused = ownhealth_core::review::reopen(&mut conn, item, user).await;
    assert!(refused.is_err(), "a sync alert was reopened by hand");
    let status: String = sqlx::query_scalar("select status from review_item where id = $1")
        .bind(item)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(status, "rejected");
    Ok(())
}

/// Open Wearables can drop a vendor from its connection list, as when the connection is deleted in the
/// sidecar. No data flows for that vendor any more, so it has not recovered: its alert stays open.
#[tokio::test]
async fn a_vendor_that_drops_out_of_the_report_keeps_its_alert() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let now = Utc::now();
    env.fake().connections = json!([["polar", "active", now - Duration::hours(22)], ["whoop", "active", now]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected");
    };
    env.fake().connections = json!([["whoop", "active", now]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    assert_eq!(
        open_gaps(&env, id).await?,
        [item],
        "a vendor missing from the report has not recovered"
    );
    Ok(())
}

/// A connection Open Wearables reports active but never synced counts its staleness from the first poll
/// that saw it, so a vendor that never sends data still raises an alert once its window passes.
#[tokio::test]
async fn a_connection_that_never_synced_alerts_once_its_window_passes() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let seen = Utc::now();
    env.fake().connections = json!([["polar", "active", null]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick_at(&env.ctx, seen + Duration::hours(19)).await?;
    assert!(open_gaps(&env, id).await?.is_empty(), "inside the 20 h Polar window");
    sources::scheduler_tick_at(&env.ctx, seen + Duration::hours(21)).await?;
    assert_eq!(
        open_gaps(&env, id).await?.len(),
        1,
        "a vendor that never synced is a gap after its window"
    );
    Ok(())
}

/// A later poll keeps the time a never-synced connection was first seen, so the clock does not restart
/// at every poll.
#[tokio::test]
async fn a_never_synced_connection_keeps_its_first_seen_time_across_polls() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    env.fake().connections = json!([["polar", "active", null]]);
    poll(&env.ctx, &env.base, id).await?;
    sqlx::query(
        "update source set cursor = jsonb_set(cursor, '{connections,polar,seen_since}', to_jsonb($2::timestamptz)) where id = $1",
    )
    .bind(id)
    .bind(Utc::now() - Duration::hours(21))
    .execute(&env.ctx.pool)
    .await?;
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    assert_eq!(
        open_gaps(&env, id).await?.len(),
        1,
        "a later poll restarted the never-synced clock"
    );
    Ok(())
}

/// A vendor removed in Open Wearables while it still syncs has no gap to report: it is not kept, and no
/// alert opens once its window would have passed.
#[tokio::test]
async fn a_healthy_vendor_removed_in_open_wearables_raises_no_alert() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let now = Utc::now();
    env.fake().connections = json!([["polar", "active", now], ["whoop", "active", now]]);
    poll(&env.ctx, &env.base, id).await?;
    env.fake().connections = json!([["whoop", "active", now]]);
    poll(&env.ctx, &env.base, id).await?;
    for later in [1, 21, 30] {
        sources::scheduler_tick_at(&env.ctx, now + Duration::hours(later)).await?;
        assert!(open_gaps(&env, id).await?.is_empty(), "alert at +{later} h");
    }
    let kept: Option<Value> = sqlx::query_scalar("select cursor #> '{connections,polar}' from source where id = $1")
        .bind(id)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert_eq!(kept, None, "a removed healthy vendor stays in the cursor");
    Ok(())
}

/// Open Wearables can report a recent sync for a vendor whose data reads fail on every poll, while the
/// other vendors sync. That vendor stalls, so it alerts once its reads have failed for its window. A
/// WHOOP success does not clear Polar's failures, and the alert closes when Polar reads again.
#[tokio::test]
async fn a_vendor_whose_reads_keep_failing_alerts_while_the_others_sync() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    {
        let mut fake = env.fake();
        let now = Utc::now();
        fake.connections = json!([["polar", "active", now], ["whoop", "active", now]]);
        fake.unavailable_for = Some("polar".into());
    }
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(env.mark(id, "polar").await?, None, "polar read nothing");
    assert!(env.mark(id, "whoop").await?.is_some(), "whoop synced");
    // the first failure was 21 h ago; polls since have failed too
    sqlx::query(
        "update source set cursor = jsonb_set(cursor, '{connections,polar,failing_since}', to_jsonb($2::timestamptz)) where id = $1",
    )
    .bind(id)
    .bind(Utc::now() - Duration::hours(21))
    .execute(&env.ctx.pool)
    .await?;
    env.fake().connections = json!([["polar", "active", Utc::now()], ["whoop", "active", Utc::now()]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected, got {open:?}");
    };
    let message: String = sqlx::query_scalar("select payload #>> '{message,en}' from review_item where id = $1")
        .bind(item)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert!(message.contains("Polar") && !message.contains("WHOOP"), "{message}");

    env.fake().unavailable_for = None;
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    assert!(open_gaps(&env, id).await?.is_empty(), "polar reads again");
    let reason: Option<String> = sqlx::query_scalar("select decision_reason from review_item where id = $1")
        .bind(item)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert_eq!(reason.as_deref(), Some("sync_recovered"));
    Ok(())
}

/// A failed re-read of days a vendor already stored is not stalled progress: the vendor still stores its
/// newer days, so its failure clock is cleared.
#[tokio::test]
async fn a_failing_re_read_of_stored_days_is_not_a_stalled_vendor() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let now = Utc::now();
    env.fake().connections = json!([["polar", "active", now]]);
    poll(&env.ctx, &env.base, id).await?;
    let stored = env.mark(id, "polar").await?.expect("polar stored its days");
    sqlx::query(
        "update source set cursor = jsonb_set(cursor, '{connections,polar,failing_since}', to_jsonb($2::timestamptz)) where id = $1",
    )
    .bind(id)
    .bind(now - Duration::hours(21))
    .execute(&env.ctx.pool)
    .await?;
    // only the seven days before the cursor fail
    env.fake().fail_before = Some(stored);
    poll(&env.ctx, &env.base, id).await?;
    assert!(env.mark(id, "polar").await? > Some(stored), "polar moved on");
    sources::scheduler_tick(&env.ctx).await?;
    assert!(
        open_gaps(&env, id).await?.is_empty(),
        "a re-read failure opened an alert"
    );
    Ok(())
}

/// Scheduler passes can reach the source row out of order: a pass that read its clock earlier can get
/// the row after a later pass. The earlier evaluation must not close an alert the later one kept open.
#[tokio::test]
async fn an_older_scheduler_pass_cannot_close_an_alert_a_newer_pass_kept() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let synced = |at: DateTime<Utc>| {
        let pool = env.ctx.pool.clone();
        async move {
            sqlx::query(
                "update source set cursor = jsonb_build_object('connections', jsonb_build_object('polar', \
                 jsonb_build_object('status', 'active', 'last_synced_at', $2::timestamptz))) where id = $1",
            )
            .bind(id)
            .bind(at)
            .execute(&pool)
            .await
        }
    };
    let a = instant("2026-01-01T00:00:00Z");
    synced(a).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::hours(21)).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected");
    };
    // ten more hours arrive, then sync stops again: a gap again from +30 h
    synced(a + Duration::hours(10)).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::hours(31)).await?;
    // a pass that read its clock at +29 h gets the row only now; at +29 h the sync was 19 h old
    sources::scheduler_tick_at(&env.ctx, a + Duration::hours(29)).await?;
    assert_eq!(open_gaps(&env, id).await?, [item], "an older pass closed the alert");
    sources::scheduler_tick_at(&env.ctx, a + Duration::hours(32)).await?;
    assert_eq!(open_gaps(&env, id).await?, [item], "the gap opened a second item");
    Ok(())
}

async fn alert_reason(env: &Env, item: Uuid) -> anyhow::Result<(String, Option<String>, bool)> {
    Ok(
        sqlx::query_as("select status, decision_reason, payload ? 'ended_at' from review_item where id = $1")
            .bind(item)
            .fetch_one(&env.ctx.pool)
            .await?,
    )
}

/// A manager switches a source off and on again before the next gap check. Switching it off ended the
/// episode: an open alert does not survive it, an acknowledged one keeps its decision and does not hide
/// the next gap, and switching back on opens a new alert only while a gap still qualifies.
#[tokio::test]
async fn switching_a_source_off_and_on_before_a_gap_check_ends_the_episode() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let mut conn = env.ctx.pool.acquire().await?;
    let switch = |enabled: bool| sources::SourcePatch {
        enabled: Some(enabled),
        ..sources::SourcePatch::default()
    };
    let user: Uuid = sqlx::query_scalar(
        "select u.id from app_user u join source s on s.household_id = u.household_id where s.id = $1 limit 1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    env.fake().connections = json!([["polar", "expired"]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [first] = open[..] else {
        anyhow::bail!("one alert expected");
    };
    for enabled in [false, true] {
        sources::update_source(&mut conn, id, &switch(enabled)).await?;
    }
    assert_eq!(
        alert_reason(&env, first).await?,
        ("dismissed".into(), Some("source_unavailable".into()), true),
        "an open alert survived the switch-off"
    );
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [second] = open[..] else {
        anyhow::bail!("the gap still qualifies: one new alert expected, got {open:?}");
    };
    assert_ne!(first, second);

    ownhealth_core::review::dismiss(&mut conn, second, user, Some("acknowledged")).await?;
    sources::scheduler_tick(&env.ctx).await?;
    assert!(open_gaps(&env, id).await?.is_empty(), "the gap is still in progress");
    for enabled in [false, true] {
        sources::update_source(&mut conn, id, &switch(enabled)).await?;
    }
    assert_eq!(
        alert_reason(&env, second).await?,
        ("dismissed".into(), Some("acknowledged".into()), true),
        "the switch-off did not end the acknowledged episode"
    );
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [third] = open[..] else {
        anyhow::bail!("an acknowledged alert hid the next gap: {open:?}");
    };

    sources::update_source(&mut conn, id, &switch(false)).await?;
    env.fake().connections = json!([["polar", "active", Utc::now()]]);
    sources::update_source(&mut conn, id, &switch(true)).await?;
    assert_eq!(
        alert_reason(&env, third).await?,
        ("dismissed".into(), Some("source_unavailable".into()), true)
    );
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    assert!(
        open_gaps(&env, id).await?.is_empty(),
        "no gap qualifies after the switch-on"
    );
    Ok(())
}

/// A poll can commit a new report while a gap check waits for the source row. The check reads its clock
/// once it holds the row, so the age it judges belongs to the report it reads.
#[tokio::test]
async fn a_gap_check_reads_its_clock_once_it_holds_the_source() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let a = instant("2026-01-01T00:00:00Z");
    let report = |synced: DateTime<Utc>| json!({"connections": {"polar": {"status": "active", "last_synced_at": synced, "observed_at": synced}}});
    sqlx::query("update source set cursor = $2 where id = $1")
        .bind(id)
        .bind(report(a - Duration::hours(10)))
        .execute(&env.ctx.pool)
        .await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::hours(11)).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected");
    };
    // The check starts at 19:59:59. A poll holding the row commits at 20:00:01 a report whose last sync
    // was at 00:00: Polar is then 20 h and 1 s behind, past its window.
    let clock = Mutex::new(a + Duration::hours(20) - Duration::seconds(1));
    let mut poller = env.ctx.pool.begin().await?;
    sqlx::query("select 1 from source where id = $1 for update")
        .bind(id)
        .execute(&mut *poller)
        .await?;
    let read = || *clock.lock().expect("clock");
    let check = sources::scheduler_tick_with_clock(&env.ctx, &read);
    let commit = async {
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        sqlx::query("update source set cursor = $2 where id = $1")
            .bind(id)
            .bind(report(a))
            .execute(&mut *poller)
            .await?;
        *clock.lock().expect("clock") = a + Duration::hours(20) + Duration::seconds(1);
        poller.commit().await?;
        anyhow::Ok(())
    };
    let (checked, polled) = tokio::join!(check, commit);
    checked?;
    polled?;
    assert_eq!(
        open_gaps(&env, id).await?,
        [item],
        "the check judged the new report by the clock it read before waiting"
    );
    Ok(())
}

/// Begin a poll run, poll, and finish the run as the poll job does, dated `at`.
async fn record_poll(env: &Env, source: Uuid, at: DateTime<Utc>) -> anyhow::Result<String> {
    let run = sources::begin_run(&mut *env.ctx.pool.acquire().await?, source, "poll", None).await?;
    let result = poll(&env.ctx, &env.base, source).await;
    let mut conn = env.ctx.pool.acquire().await?;
    match &result {
        Ok(o) => sources::finish_run(&mut conn, run, Ok(o)).await?,
        Err(e) => sources::finish_run(&mut conn, run, Err(&e.text())).await?,
    }
    let status: String =
        sqlx::query_scalar("update source_run set started_at = $2, finished_at = $2 where id = $1 returning status")
            .bind(run)
            .bind(at)
            .fetch_one(&mut *conn)
            .await?;
    sqlx::query(
        "update source set last_run_at = $2, \
         last_success_at = case when $3 then $2 else last_success_at end where id = $1",
    )
    .bind(source)
    .bind(at)
    .bind(status != "error")
    .execute(&mut *conn)
    .await?;
    Ok(status)
}

/// Open Wearables answers, but Polar's reads fail and WHOOP sends only a row that does not read: the run
/// is an error, since nothing arrived. The sidecar responded, so that is no outage of the service; Polar
/// stays on its own clock. Once the sidecar itself stops answering, the outage alert opens.
#[tokio::test]
async fn vendor_read_failures_are_not_an_open_wearables_outage() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let t0 = Utc::now();
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", t0], ["whoop", "active", t0]]);
        fake.unavailable_for = Some("polar".into());
        let mut unreadable = sample("raw", "whoop", "workout_effort_score", 0., "score", fake.t);
        unreadable["value"] = json!("n/a");
        fake.rows = vec![unreadable];
        fake.scores.clear();
    }
    for minutes in [0, 15, 30] {
        let status = record_poll(&env, id, t0 + Duration::minutes(minutes)).await?;
        assert_eq!(status, "error", "nothing arrived");
    }
    sources::scheduler_tick_at(&env.ctx, t0 + Duration::minutes(31)).await?;
    assert!(
        open_gaps(&env, id).await?.is_empty(),
        "a vendor's read failures raised the outage alert"
    );

    // positive control: the sidecar refuses every request, so the connection report fails too
    env.fake().key = token_hex(20);
    for minutes in [45, 60] {
        record_poll(&env, id, t0 + Duration::minutes(minutes)).await?;
    }
    sources::scheduler_tick_at(&env.ctx, t0 + Duration::minutes(61)).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one outage alert expected, got {open:?}");
    };
    let message: String = sqlx::query_scalar("select payload #>> '{message,en}' from review_item where id = $1")
        .bind(item)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert!(message.contains("is running"), "{message}");
    Ok(())
}

/// While Open Wearables does not answer, no new report says anything about a vendor. The last report
/// only ages, so the alert keeps asking for the service to be checked, even past a vendor's window, and
/// closes once the service answers with fresh syncs.
#[tokio::test]
async fn an_outage_past_a_vendor_window_still_asks_to_check_the_service() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let t0 = Utc::now();
    env.fake().connections = json!([["polar", "active", t0]]);
    assert_eq!(record_poll(&env, id, t0).await?, "ok");
    let key = std::mem::replace(&mut env.fake().key, token_hex(20));
    for hours in [1, 2] {
        assert_eq!(record_poll(&env, id, t0 + Duration::hours(hours)).await?, "error");
    }
    let message = || async {
        let open = open_gaps(&env, id).await?;
        let [item] = open[..] else {
            anyhow::bail!("one alert expected, got {open:?}");
        };
        let text: String = sqlx::query_scalar("select payload #>> '{message,en}' from review_item where id = $1")
            .bind(item)
            .fetch_one(&env.ctx.pool)
            .await?;
        anyhow::Ok((item, text))
    };
    sources::scheduler_tick_at(&env.ctx, t0 + Duration::hours(3)).await?;
    let (item, text) = message().await?;
    assert!(text.contains("is running"), "{text}");
    sources::scheduler_tick_at(&env.ctx, t0 + Duration::hours(21)).await?;
    let (still, text) = message().await?;
    assert_eq!(still, item);
    assert!(
        text.contains("is running") && !text.contains("Polar"),
        "an outage turned into a vendor problem: {text}"
    );

    env.fake().key = key;
    env.fake().connections = json!([["polar", "active", t0 + Duration::hours(21)]]);
    assert_eq!(record_poll(&env, id, t0 + Duration::hours(21)).await?, "ok");
    sources::scheduler_tick_at(&env.ctx, t0 + Duration::hours(21) + Duration::minutes(1)).await?;
    assert!(open_gaps(&env, id).await?.is_empty(), "the service answers again");
    Ok(())
}

/// A vendor that was inside its window when a poll last saw it, and is missing from the next report, is
/// dropped even if its window passed in between: it was not in a gap when it was last seen.
#[tokio::test]
async fn a_vendor_removed_just_before_its_window_passes_raises_no_alert() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let now = Utc::now();
    env.fake().connections = json!([["polar", "active", now - Duration::hours(19)], ["whoop", "active", now]]);
    poll(&env.ctx, &env.base, id).await?;
    // that poll ran two hours ago: Polar's last sync was 19 h old then and is 21 h old now
    sqlx::query(
        "update source set cursor = jsonb_set(jsonb_set(cursor, '{connections,polar,last_synced_at}', to_jsonb($2::timestamptz)), \
         '{connections,polar,observed_at}', to_jsonb($3::timestamptz)) where id = $1",
    )
    .bind(id)
    .bind(now - Duration::hours(21))
    .bind(now - Duration::hours(2))
    .execute(&env.ctx.pool)
    .await?;
    env.fake().connections = json!([["whoop", "active", now]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    assert!(
        open_gaps(&env, id).await?.is_empty(),
        "a vendor removed while healthy alerts"
    );
    let kept: Option<Value> = sqlx::query_scalar("select cursor #> '{connections,polar}' from source where id = $1")
        .bind(id)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert_eq!(kept, None, "a vendor removed while healthy stays in the cursor");
    Ok(())
}

/// One field of the source's cursor, by path.
async fn cursor_at(env: &Env, source: Uuid, path: &[&str]) -> anyhow::Result<Option<Value>> {
    Ok(sqlx::query_scalar("select cursor #> $2 from source where id = $1")
        .bind(source)
        .bind(path.iter().map(|p| p.to_string()).collect::<Vec<_>>())
        .fetch_one(&env.ctx.pool)
        .await?)
}

/// When one of a vendor's clocks started, as the cursor holds it.
async fn clock(env: &Env, source: Uuid, vendor: &str, name: &str) -> anyhow::Result<Option<DateTime<Utc>>> {
    Ok(cursor_at(env, source, &["connections", vendor, name])
        .await?
        .map(serde_json::from_value)
        .transpose()?)
}

/// When a vendor's failed-read clock started.
async fn failing_since(env: &Env, source: Uuid, vendor: &str) -> anyhow::Result<Option<DateTime<Utc>>> {
    clock(env, source, vendor, "failing_since").await
}

/// When a vendor's clock for rows that do not read started.
async fn unreadable_since(env: &Env, source: Uuid, vendor: &str) -> anyhow::Result<Option<DateTime<Utc>>> {
    clock(env, source, vendor, "unreadable_since").await
}

async fn set_clock(env: &Env, source: Uuid, vendor: &str, name: &str, at: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query("update source set cursor = jsonb_set(cursor, $2, to_jsonb($3::timestamptz)) where id = $1")
        .bind(source)
        .bind(vec![gaps::CURSOR_KEY.to_string(), vendor.to_string(), name.to_string()])
        .bind(at)
        .execute(&env.ctx.pool)
        .await?;
    Ok(())
}

async fn set_failing_since(env: &Env, source: Uuid, vendor: &str, at: DateTime<Utc>) -> anyhow::Result<()> {
    set_clock(env, source, vendor, "failing_since", at).await
}

/// A pass whose clock ran far ahead (a box clock set a year ahead, then put right) stamped its alert in
/// the future. A stamp more than a day ahead of a pass is ignored, so the next passes still judge the
/// source, and the alert closes once sync is back instead of waiting a year.
#[tokio::test]
async fn a_far_future_clock_stamp_does_not_freeze_the_gap_check() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let synced = |at: DateTime<Utc>| {
        let pool = env.ctx.pool.clone();
        async move {
            sqlx::query(
                "update source set cursor = jsonb_build_object('connections', jsonb_build_object('polar', \
                 jsonb_build_object('status', 'active', 'last_synced_at', $2::timestamptz))) where id = $1",
            )
            .bind(id)
            .bind(at)
            .execute(&pool)
            .await
        }
    };
    let a = instant("2026-01-01T00:00:00Z");
    synced(a).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(365)).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected, got {open:?}");
    };
    // the clock is right again, and Polar syncs
    synced(a + Duration::hours(21)).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::hours(22)).await?;
    assert_eq!(
        alert_reason(&env, item).await?,
        ("dismissed".into(), Some("sync_recovered".into()), true),
        "a stamp a year ahead froze the gap check"
    );
    Ok(())
}

/// A Dexcom pull whose every item fails reached Dexcom but stored nothing. Dexcom has no clock per part,
/// so such a run is a failed pull: two of them across its interval open its alert.
#[tokio::test]
async fn a_dexcom_pull_whose_every_item_fails_alerts() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(env.profile)
        .fetch_one(&env.ctx.pool)
        .await?;
    let mut conn = env.ctx.pool.acquire().await?;
    let dexcom = sources::create_source(
        &mut conn,
        &NewSource {
            profile_id: Some(env.profile),
            poll_seconds: Some(900),
            ..NewSource::new(household, "dexcom", "Dexcom")
        },
    )
    .await?;
    let t0 = instant("2026-01-01T00:00:00Z");
    for at in [t0, t0 + Duration::minutes(16)] {
        let run = sources::begin_run(&mut conn, dexcom, "poll", None).await?;
        let every_item_failed = RunOutcome {
            seen: 3,
            problems: vec![RunProblem {
                code: "unreadable_reading".into(),
                message: "a reading had no value".into(),
            }],
            ..RunOutcome::default()
        };
        sources::finish_run(&mut conn, run, Ok(&every_item_failed)).await?;
        let status: String = sqlx::query_scalar(
            "update source_run set started_at = $2, finished_at = $2 where id = $1 returning status",
        )
        .bind(run)
        .bind(at)
        .fetch_one(&mut *conn)
        .await?;
        assert_eq!(status, "error");
    }
    drop(conn);
    sources::scheduler_tick_at(&env.ctx, t0 + Duration::minutes(17)).await?;
    let open = open_gaps(&env, dexcom).await?;
    assert_eq!(open.len(), 1, "a Dexcom pull whose every item failed raised no alert");
    Ok(())
}

/// Open Wearables reports a recent WHOOP sync, but no WHOOP row reads, poll after poll, while Polar
/// syncs. Nothing of WHOOP arrives, so WHOOP is on its own clock for rows that do not read: it alerts
/// once that passes its window, goes on while nothing new of WHOOP arrives, and the alert closes when a
/// WHOOP row reads again.
#[tokio::test]
async fn a_vendor_whose_rows_never_read_alerts_while_the_others_sync() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let readable_whoop = {
        let mut fake = env.fake();
        let now = Utc::now();
        fake.connections = json!([["polar", "active", now], ["whoop", "active", now]]);
        let readable = fake
            .rows
            .iter()
            .position(|r| r["source"]["provider"] == "whoop")
            .map(|i| fake.rows.remove(i))
            .expect("the fake holds a WHOOP row");
        let mut unreadable = readable.clone();
        unreadable["value"] = json!("n/a");
        fake.rows.push(unreadable);
        readable
    };
    let before = Utc::now();
    poll(&env.ctx, &env.base, id).await?;
    assert!(
        unreadable_since(&env, id, "whoop").await? >= Some(before),
        "rows that never read started no clock"
    );
    assert_eq!(unreadable_since(&env, id, "polar").await?, None);
    let since = Utc::now() - Duration::hours(37);
    set_clock(&env, id, "whoop", "unreadable_since", since).await?;
    env.fake().connections = json!([["polar", "active", Utc::now()], ["whoop", "active", Utc::now()]]);
    poll(&env.ctx, &env.base, id).await?;
    let kept = unreadable_since(&env, id, "whoop").await?.expect("the clock goes on");
    assert!((kept - since).num_milliseconds().abs() < 1, "{kept} {since}");
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected, got {open:?}");
    };
    let message: String = sqlx::query_scalar("select payload #>> '{message,en}' from review_item where id = $1")
        .bind(item)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert!(message.contains("WHOOP") && !message.contains("Polar"), "{message}");
    // its rows that do not read leave the re-read window and nothing new of WHOOP comes: the clock goes on
    env.fake().rows.retain(|r| r["source"]["provider"] != "whoop");
    poll(&env.ctx, &env.base, id).await?;
    let kept = unreadable_since(&env, id, "whoop")
        .await?
        .expect("the clock goes on while nothing arrives");
    assert!((kept - since).num_milliseconds().abs() < 1, "{kept} {since}");

    env.fake().rows.push(readable_whoop);
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(unreadable_since(&env, id, "whoop").await?, None);
    sources::scheduler_tick(&env.ctx).await?;
    assert_eq!(
        alert_reason(&env, item).await?,
        ("dismissed".into(), Some("sync_recovered".into()), true)
    );
    Ok(())
}

/// A failing vendor that stores newer days in a later poll, and then fails on a day after them, made
/// progress: its failure clock starts again at that poll instead of keeping the old streak's start.
#[tokio::test]
async fn a_vendor_that_stores_newer_days_restarts_its_failure_clock() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let now = Utc::now();
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", now]]);
        fake.fail_from = Some(now - Duration::days(5));
    }
    // Polar is the only vendor, so each of these polls ends as an error after it saved what it read.
    let _ = poll(&env.ctx, &env.base, id).await;
    let first = env.mark(id, "polar").await?.expect("polar stored its older days");
    assert!(failing_since(&env, id, "polar").await?.is_some());
    set_failing_since(&env, id, "polar", now - Duration::hours(21)).await?;
    env.fake().fail_from = Some(now - Duration::days(2));
    let before = Utc::now();
    let _ = poll(&env.ctx, &env.base, id).await;
    assert!(env.mark(id, "polar").await? > Some(first), "polar stored newer days");
    assert!(
        failing_since(&env, id, "polar").await? >= Some(before),
        "the clock kept the old streak"
    );
    sources::scheduler_tick(&env.ctx).await?;
    assert!(open_gaps(&env, id).await?.is_empty());
    Ok(())
}

/// Decision: a failing vendor keeps its failure clock while its connection is expired or revoked (it
/// is in a gap then anyway). When it comes back still failing, the clock goes on from the first
/// failure, so its alert stays open instead of closing and opening again a window later.
#[tokio::test]
async fn an_ended_connection_keeps_its_vendors_failure_clock() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", Utc::now()]]);
        fake.unavailable_for = Some("polar".into());
    }
    let _ = poll(&env.ctx, &env.base, id).await;
    let since = Utc::now() - Duration::hours(2);
    set_failing_since(&env, id, "polar", since).await?;
    let same = |kept: Option<DateTime<Utc>>| kept.is_some_and(|k| (k - since).num_milliseconds().abs() < 1);
    for status in ["expired", "revoked", "active"] {
        env.fake().connections = json!([["polar", status, Utc::now()]]);
        let _ = poll(&env.ctx, &env.base, id).await;
        let kept = failing_since(&env, id, "polar").await?;
        assert!(same(kept), "{status}: {kept:?}");
    }
    Ok(())
}

/// The cursor keeps when the connection report started failing; a poll whose report reads ends that
/// streak.
#[tokio::test]
async fn a_report_that_reads_clears_the_failed_report_mark() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    env.fake().connections = json!([["polar", "active", Utc::now()]]);
    poll(&env.ctx, &env.base, id).await?;
    let key = std::mem::replace(&mut env.fake().key, token_hex(20));
    assert!(poll(&env.ctx, &env.base, id).await.is_err());
    assert!(cursor_at(&env, id, &[gaps::REPORT_FAILED_KEY]).await?.is_some());
    env.fake().key = key;
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(cursor_at(&env, id, &[gaps::REPORT_FAILED_KEY]).await?, None);
    Ok(())
}

/// WHOOP stored a good row 3 days ago, then its format changes: the next poll's only new WHOOP row does
/// not read. The re-read of the stored row is not news, so WHOOP's clock starts at that poll.
#[tokio::test]
async fn new_rows_that_do_not_read_start_the_clock_after_good_days() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let now = Utc::now();
    let bad = {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", now], ["whoop", "active", now]]);
        let i = fake
            .rows
            .iter()
            .position(|r| r["source"]["provider"] == "whoop")
            .expect("whoop");
        let mut good = fake.rows.remove(i);
        let mut bad = good.clone();
        good["timestamp"] = json!(now - Duration::days(3));
        bad["value"] = json!("n/a");
        fake.rows.push(good);
        bad
    };
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(unreadable_since(&env, id, "whoop").await?, None);
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", Utc::now()], ["whoop", "active", Utc::now()]]);
        let mut bad = bad;
        bad["timestamp"] = json!(Utc::now());
        fake.rows.push(bad);
    }
    let before = Utc::now();
    poll(&env.ctx, &env.base, id).await?;
    assert!(
        unreadable_since(&env, id, "whoop").await? >= Some(before),
        "a stored row hid the new rows that do not read"
    );
    assert_eq!(unreadable_since(&env, id, "polar").await?, None);
    Ok(())
}

/// No WHOOP row ever reads and its clock runs past the window. A poll that moves over more such days
/// and then fails on a later day made no progress: the clock goes on, and the alert opens.
#[tokio::test]
async fn moving_over_days_whose_rows_do_not_read_keeps_the_clock() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let now = Utc::now();
    {
        let mut fake = env.fake();
        fake.connections = json!([["whoop", "active", now]]);
        let i = fake
            .rows
            .iter()
            .position(|r| r["source"]["provider"] == "whoop")
            .expect("whoop");
        let base = fake.rows.remove(i);
        for d in [6i64, 5, 4, 3, 2, 1] {
            let mut bad = base.clone();
            bad["timestamp"] = json!(now - Duration::days(d) + Duration::hours(1));
            bad["value"] = json!("n/a");
            fake.rows.push(bad);
        }
        fake.fail_from = Some(now - Duration::days(4));
    }
    // the first poll moves over days whose rows do not read, then fails: its clock starts all the same
    let _ = poll(&env.ctx, &env.base, id).await;
    assert!(
        unreadable_since(&env, id, "whoop").await?.is_some(),
        "a poll that then failed hid the days whose rows do not read"
    );
    let since = Utc::now() - Duration::hours(37);
    set_clock(&env, id, "whoop", "unreadable_since", since).await?;
    let same = |kept: Option<DateTime<Utc>>| kept.is_some_and(|k| (k - since).num_milliseconds().abs() < 1);
    let first = env.mark(id, "whoop").await?;
    env.fake().fail_from = Some(now - Duration::days(2));
    let _ = poll(&env.ctx, &env.base, id).await;
    assert!(env.mark(id, "whoop").await? > first, "whoop moved over more days");
    let kept = unreadable_since(&env, id, "whoop").await?;
    assert!(
        same(kept),
        "a move over rows that do not read reset the clock: {kept:?}"
    );
    env.fake().fail_from = None;
    env.fake().connections = json!([["whoop", "active", Utc::now()]]);
    let _ = poll(&env.ctx, &env.base, id).await;
    let kept = unreadable_since(&env, id, "whoop").await?;
    assert!(same(kept), "{kept:?}");
    sources::scheduler_tick(&env.ctx).await?;
    assert_eq!(open_gaps(&env, id).await?.len(), 1);
    Ok(())
}

/// WHOOP stores a good row and also has a row 3 days old that does not read. The next poll brings nothing
/// new of WHOOP and only reads that old row again: a re-read of days WHOOP already stored is not news,
/// so no clock starts.
#[tokio::test]
async fn an_old_row_that_does_not_read_starts_no_clock_on_a_quiet_poll() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    {
        let mut fake = env.fake();
        let now = Utc::now();
        fake.connections = json!([["polar", "active", now], ["whoop", "active", now]]);
        let mut old = fake
            .rows
            .iter()
            .find(|r| r["source"]["provider"] == "whoop")
            .cloned()
            .expect("whoop");
        old["timestamp"] = json!(now - Duration::days(3));
        old["value"] = json!("n/a");
        fake.rows.push(old);
    }
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(unreadable_since(&env, id, "whoop").await?, None);
    env.fake().connections = json!([["polar", "active", Utc::now()], ["whoop", "active", Utc::now()]]);
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        unreadable_since(&env, id, "whoop").await?,
        None,
        "a re-read of an old row that does not read started the clock"
    );
    Ok(())
}

/// A sidecar that ignores `provider=whoop` sends WHOOP's pull a Polar row that does not read. That row is
/// Polar's: it is counted among the rows that do not read, but starts no WHOOP clock.
#[tokio::test]
async fn another_vendors_row_that_does_not_read_starts_no_clock() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    {
        let mut fake = env.fake();
        let now = Utc::now();
        fake.connections = json!([["polar", "active", now], ["whoop", "active", now]]);
        fake.ignore_filter_for = Some("whoop".into());
        fake.rows.retain(|r| r["source"]["provider"] != "whoop");
        let mut bad = sample("raw", "polar", "heart_rate", 0., "bpm", fake.t);
        bad["value"] = json!("n/a");
        fake.rows.push(bad);
    }
    let out = poll(&env.ctx, &env.base, id).await?;
    // read twice: by Polar's pull, and by WHOOP's, which got every provider's rows
    assert_eq!(out.skipped.get("unreadable_row"), Some(&2), "{:?}", out.skipped);
    assert_eq!(
        unreadable_since(&env, id, "whoop").await?,
        None,
        "a Polar row started WHOOP's clock"
    );
    Ok(())
}

/// WHOOP is on its clock for rows that do not read. A poll stores a new usable WHOOP row, then fails to
/// store a later day. The stored row is news: the clock ends with the day that stored it, so the next
/// poll, which reads that row again as known, does not keep the old clock.
#[tokio::test]
async fn a_stored_usable_row_ends_the_clock_even_when_a_later_day_fails() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let readable = {
        let mut fake = env.fake();
        fake.connections = json!([["whoop", "active", Utc::now()]]);
        let readable = fake
            .rows
            .iter()
            .find(|r| r["source"]["provider"] == "whoop")
            .cloned()
            .expect("whoop");
        let mut bad = readable.clone();
        bad["value"] = json!("n/a");
        fake.rows = vec![bad];
        fake.scores.clear();
        readable
    };
    poll(&env.ctx, &env.base, id).await?;
    assert!(unreadable_since(&env, id, "whoop").await?.is_some());
    // a new usable WHOOP row on a day it already stored; storing a later day fails
    {
        let mut fake = env.fake();
        fake.connections = json!([["whoop", "active", Utc::now()]]);
        let mut good = readable;
        good["timestamp"] = json!(Utc::now() - Duration::days(3));
        fake.rows.push(good);
    }
    sqlx::raw_sql(
        "create function stop_whoop_mark() returns trigger language plpgsql as $$ begin \
         if new.cursor #> '{providers,whoop}' is distinct from old.cursor #> '{providers,whoop}' \
         then raise exception 'store refused'; end if; return new; end $$; \
         create trigger stop_whoop_mark before update on source for each row execute function stop_whoop_mark();",
    )
    .execute(&env.ctx.pool)
    .await?;
    assert!(poll(&env.ctx, &env.base, id).await.is_err(), "the later day was stored");
    assert_eq!(
        unreadable_since(&env, id, "whoop").await?,
        None,
        "a stored usable row kept the clock"
    );
    Ok(())
}

/// A pass whose clock ran far ahead ends an alert with a bogus end stamp. Once the clock is right, a gap
/// opens a new alert. When real time comes within a day of that bogus stamp, it must not hold the new
/// alert open: a stamp once found too far ahead is set to the pass that found it.
#[tokio::test]
async fn a_bogus_end_stamp_cannot_hold_a_later_alert_open() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let synced = |at: DateTime<Utc>| {
        let pool = env.ctx.pool.clone();
        async move {
            sqlx::query(
                "update source set cursor = jsonb_build_object('connections', jsonb_build_object('polar', \
                 jsonb_build_object('status', 'active', 'last_synced_at', $2::timestamptz))) where id = $1",
            )
            .bind(id)
            .bind(at)
            .execute(&pool)
            .await
        }
    };
    let a = instant("2026-01-01T00:00:00Z");
    // the fast clock files an alert and ends it, a year ahead
    synced(a).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(365)).await?;
    synced(a + Duration::days(365) - Duration::hours(1)).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(365)).await?;
    assert!(open_gaps(&env, id).await?.is_empty());
    // the clock is right again and Polar last synced 10 days ago: a new alert opens
    synced(a).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(10)).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected, got {open:?}");
    };
    // real time reaches the day before the bogus end stamp, and Polar syncs again
    synced(a + Duration::days(364)).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(364) + Duration::hours(1)).await?;
    assert_eq!(
        alert_reason(&env, item).await?,
        ("dismissed".into(), Some("sync_recovered".into()), true),
        "the bogus end stamp held the alert open"
    );
    Ok(())
}

/// After the far-future alert closed, real time reaches the day before its bogus stamp. A gap then
/// still opens an alert: an ended alert is stamped by when it ended, not by when it was filed.
#[tokio::test]
async fn an_ended_far_future_alert_leaves_the_day_before_its_stamp_judged() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let synced = |at: DateTime<Utc>| {
        let pool = env.ctx.pool.clone();
        async move {
            sqlx::query(
                "update source set cursor = jsonb_build_object('connections', jsonb_build_object('polar', \
                 jsonb_build_object('status', 'active', 'last_synced_at', $2::timestamptz))) where id = $1",
            )
            .bind(id)
            .bind(at)
            .execute(&pool)
            .await
        }
    };
    let a = instant("2026-01-01T00:00:00Z");
    synced(a).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(365)).await?;
    synced(a + Duration::hours(21)).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::hours(22)).await?;
    assert!(open_gaps(&env, id).await?.is_empty());
    // Polar last synced 10 days before; its window has long passed
    synced(a + Duration::days(354)).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(364) + Duration::hours(2)).await?;
    assert_eq!(
        open_gaps(&env, id).await?.len(),
        1,
        "the bogus stamp froze the day before it"
    );
    Ok(())
}

/// A poll whose only new WHOOP data is a row that does not read and a score with no value stores
/// nothing usable of WHOOP: the score is archived but never charted, so the clock starts.
#[tokio::test]
async fn a_new_score_without_a_value_is_no_progress() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let now = Utc::now();
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", now], ["whoop", "active", now]]);
        let i = fake
            .rows
            .iter()
            .position(|r| r["source"]["provider"] == "whoop")
            .expect("whoop");
        fake.rows[i]["value"] = json!("n/a");
        fake.scores.push(score(
            json!({"category": "recovery", "recorded_at": now - Duration::hours(1),
            "provider": "whoop", "value": null}),
        ));
    }
    let before = Utc::now();
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(out.skipped.get("score_no_value"), Some(&1), "{:?}", out.skipped);
    assert!(
        unreadable_since(&env, id, "whoop").await? >= Some(before),
        "a score with no value counted as progress"
    );
    Ok(())
}

/// An open alert filed by a clock that ran far ahead is still judged by its later passes. A pass whose
/// clock is older than the newest of them leaves the alert alone, as for any other alert.
#[tokio::test]
async fn an_open_far_future_alert_still_orders_the_passes_after_it() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let synced = |at: DateTime<Utc>| {
        let pool = env.ctx.pool.clone();
        async move {
            sqlx::query(
                "update source set cursor = jsonb_build_object('connections', jsonb_build_object('polar', \
                 jsonb_build_object('status', 'active', 'last_synced_at', $2::timestamptz))) where id = $1",
            )
            .bind(id)
            .bind(at)
            .execute(&pool)
            .await
        }
    };
    let a = instant("2026-01-01T00:00:00Z");
    synced(a).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(365)).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected, got {open:?}");
    };
    // the clock is right again and Polar is still in its gap: this pass keeps the alert
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(2)).await?;
    assert_eq!(open_gaps(&env, id).await?, [item]);
    // Polar syncs, and a pass with an older clock than the last one comes late: it changes nothing
    synced(a + Duration::days(2) - Duration::minutes(30)).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(2) - Duration::hours(1)).await?;
    assert_eq!(open_gaps(&env, id).await?, [item], "a late pass overrode a newer one");
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(2) + Duration::hours(1)).await?;
    assert_eq!(
        alert_reason(&env, item).await?,
        ("dismissed".into(), Some("sync_recovered".into()), true)
    );
    Ok(())
}

/// An alert was filed by a pass 2 h ahead and last evaluated by a pass 25 h ahead. A pass at the right
/// time sets the 25 h stamp to its own time, then leaves the alert to the newer pass that filed it. The
/// repair must stay: once real time passes the filing, a sync recovers the alert.
#[tokio::test]
async fn a_stamp_repair_stays_when_the_pass_then_leaves_the_alert() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let synced = |at: DateTime<Utc>| {
        let pool = env.ctx.pool.clone();
        async move {
            sqlx::query(
                "update source set cursor = jsonb_build_object('connections', jsonb_build_object('polar', \
                 jsonb_build_object('status', 'active', 'last_synced_at', $2::timestamptz))) where id = $1",
            )
            .bind(id)
            .bind(at)
            .execute(&pool)
            .await
        }
    };
    let a = instant("2026-01-01T00:00:00Z");
    synced(a).await?;
    sources::scheduler_tick_at(&env.ctx, a + Duration::days(10)).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected, got {open:?}");
    };
    let t = a + Duration::days(12);
    sqlx::query(
        "update review_item set created_at = $2, \
         payload = payload || jsonb_build_object('evaluated_at', to_jsonb($3::timestamptz)) where id = $1",
    )
    .bind(item)
    .bind(t + Duration::hours(2))
    .bind(t + Duration::hours(25))
    .execute(&env.ctx.pool)
    .await?;
    synced(t).await?;
    sources::scheduler_tick_at(&env.ctx, t).await?;
    let evaluated: Option<DateTime<Utc>> =
        sqlx::query_scalar("select (payload->>'evaluated_at')::timestamptz from review_item where id = $1")
            .bind(item)
            .fetch_one(&env.ctx.pool)
            .await?;
    assert_eq!(evaluated, Some(t), "the repair was rolled back");
    sources::scheduler_tick_at(&env.ctx, t + Duration::hours(3)).await?;
    assert_eq!(
        alert_reason(&env, item).await?,
        ("dismissed".into(), Some("sync_recovered".into()), true),
        "the rolled-back stamp held the alert open"
    );
    Ok(())
}

/// A poll stores a new Polar day whose only new row does not read, then fails to store WHOOP's day. The
/// Polar day is now behind its mark, so the retry reads that row as known: the clock must have started
/// with the commit that stored the day.
#[tokio::test]
async fn an_unreadable_day_starts_its_clock_even_when_a_later_store_fails() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    env.fake().connections = json!([["polar", "active", Utc::now()], ["whoop", "active", Utc::now()]]);
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(unreadable_since(&env, id, "polar").await?, None);
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", Utc::now()], ["whoop", "active", Utc::now()]]);
        let mut bad = sample("raw", "polar", "heart_rate", 0., "bpm", Utc::now());
        bad["value"] = json!("n/a");
        fake.rows.push(bad);
    }
    sqlx::raw_sql(
        "create function stop_whoop_mark() returns trigger language plpgsql as $$ begin \
         if new.cursor #> '{providers,whoop}' is distinct from old.cursor #> '{providers,whoop}' \
         then raise exception 'store refused'; end if; return new; end $$; \
         create trigger stop_whoop_mark before update on source for each row execute function stop_whoop_mark();",
    )
    .execute(&env.ctx.pool)
    .await?;
    assert!(poll(&env.ctx, &env.base, id).await.is_err(), "the WHOOP day was stored");
    let started = unreadable_since(&env, id, "polar").await?;
    assert!(started.is_some(), "the Polar day was stored without its clock");
    sqlx::raw_sql("drop trigger stop_whoop_mark on source")
        .execute(&env.ctx.pool)
        .await?;
    env.fake().connections = json!([["polar", "active", Utc::now()], ["whoop", "active", Utc::now()]]);
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        unreadable_since(&env, id, "polar").await?,
        started,
        "the retry lost or restarted the clock"
    );
    Ok(())
}

/// The same, on the first poll: the cursor holds no health of Polar yet when its day is stored and the
/// WHOOP store fails. The commit that stores the Polar day writes Polar's health with the clock started.
#[tokio::test]
async fn an_unreadable_first_day_starts_its_clock_even_when_a_later_store_fails() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", Utc::now()], ["whoop", "active", Utc::now()]]);
        fake.rows.retain(|r| r["source"]["provider"] != "polar");
        fake.scores.clear();
        let mut bad = sample("raw", "polar", "heart_rate", 0., "bpm", Utc::now());
        bad["value"] = json!("n/a");
        fake.rows.push(bad);
    }
    sqlx::raw_sql(
        "create function stop_whoop_mark() returns trigger language plpgsql as $$ begin \
         if new.cursor #> '{providers,whoop}' is distinct from old.cursor #> '{providers,whoop}' \
         then raise exception 'store refused'; end if; return new; end $$; \
         create trigger stop_whoop_mark before update on source for each row execute function stop_whoop_mark();",
    )
    .execute(&env.ctx.pool)
    .await?;
    assert!(poll(&env.ctx, &env.base, id).await.is_err(), "the WHOOP day was stored");
    let started = unreadable_since(&env, id, "polar").await?;
    assert!(started.is_some(), "the first Polar day was stored without its clock");
    sqlx::raw_sql("drop trigger stop_whoop_mark on source")
        .execute(&env.ctx.pool)
        .await?;
    env.fake().connections = json!([["polar", "active", Utc::now()], ["whoop", "active", Utc::now()]]);
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        unreadable_since(&env, id, "polar").await?,
        started,
        "the retry lost or restarted the clock"
    );
    Ok(())
}

/// A first poll whose Polar rows include one that does not read, and whose WHOOP day then fails to store
/// (a trigger refuses it). `usable_at` adds a usable Polar row at that time; `polar_synced` is the sync
/// time the vendor's report gives Polar. Returns Polar's health clocks as the failed poll left them:
/// `(unreadable_since, seen_since)`.
async fn first_poll_with_a_failed_whoop_store(
    usable_at: Option<DateTime<Utc>>,
    polar_synced: Value,
) -> anyhow::Result<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    {
        let mut fake = env.fake();
        fake.connections = json!([["polar", "active", polar_synced], ["whoop", "active", Utc::now()]]);
        fake.rows.retain(|r| r["source"]["provider"] != "polar");
        fake.scores.clear();
        if let Some(at) = usable_at {
            fake.rows.push(sample("raw", "polar", "heart_rate", 61., "bpm", at));
        }
        let mut bad = sample("raw", "polar", "heart_rate", 0., "bpm", Utc::now());
        bad["value"] = json!("n/a");
        fake.rows.push(bad);
    }
    sqlx::raw_sql(
        "create function stop_whoop_mark() returns trigger language plpgsql as $$ begin \
         if new.cursor #> '{providers,whoop}' is distinct from old.cursor #> '{providers,whoop}' \
         then raise exception 'store refused'; end if; return new; end $$; \
         create trigger stop_whoop_mark before update on source for each row execute function stop_whoop_mark();",
    )
    .execute(&env.ctx.pool)
    .await?;
    assert!(poll(&env.ctx, &env.base, id).await.is_err(), "the WHOOP day was stored");
    Ok((
        unreadable_since(&env, id, "polar").await?,
        clock(&env, id, "polar", "seen_since").await?,
    ))
}

/// A Polar day that stores a usable row and one that does not read: the day brought a new usable row,
/// so the commit that stores it starts no clock, even when the WHOOP store after it fails.
#[tokio::test]
async fn a_day_with_a_usable_row_starts_no_clock_when_a_later_store_fails() -> anyhow::Result<()> {
    let (started, _) =
        first_poll_with_a_failed_whoop_store(Some(Utc::now() - Duration::minutes(5)), json!(Utc::now())).await?;
    assert_eq!(started, None, "a clock started though the day stored a usable row");
    Ok(())
}

/// A usable Polar row on an earlier day of the poll, and a row that does not read on its last day: the
/// poll already brought a new usable row of Polar, so the last day starts no clock either.
#[tokio::test]
async fn an_earlier_usable_day_keeps_a_later_unreadable_day_from_starting_the_clock() -> anyhow::Result<()> {
    let (started, _) =
        first_poll_with_a_failed_whoop_store(Some(Utc::now() - Duration::days(2)), json!(Utc::now())).await?;
    assert_eq!(started, None, "a clock started though the poll stored a usable row");
    Ok(())
}

/// The health the stored day writes for a vendor the cursor knew nothing of: a report with no sync time
/// starts the vendor's staleness clock at this poll, as the end of the poll would, so a poll that then
/// fails still leaves it.
#[tokio::test]
async fn an_unreadable_first_day_of_a_vendor_with_no_sync_time_starts_its_staleness_clock() -> anyhow::Result<()> {
    let before = Utc::now();
    let (started, seen) = first_poll_with_a_failed_whoop_store(None, Value::Null).await?;
    assert!(started.is_some(), "control: the clock for rows that do not read starts");
    assert!(
        seen.is_some_and(|at| at >= before),
        "no staleness clock for a vendor that never synced: {seen:?}"
    );
    Ok(())
}

/// A pull locks the profile before its source, as a profile deletion does: while a profile writer
/// holds the profile, the pull waits for it holding nothing of the source.
#[tokio::test]
async fn a_pull_locks_the_profile_before_its_source() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let source = env.setup().await?;
    let found = binding(&env.ctx.pool, source)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no binding for the source"))?;
    let mut writer = env.ctx.pool.begin().await?;
    let writer_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    sqlx::query("select id from profile where id = $1 for update")
        .bind(env.profile)
        .execute(&mut *writer)
        .await?;
    let pool = env.ctx.pool.clone();
    let pulling = tokio::spawn(async move {
        let mut tx = pool.begin().await?;
        let cursor = found.cursor.clone();
        let live = lock_live_binding(&mut tx, source, &found, cursor.as_ref())
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        tx.rollback().await?;
        Ok::<_, anyhow::Error>(live)
    });
    let waited = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database()
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(writer_pid)
            .fetch_one(&env.ctx.pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    })
    .await;
    let mut probe = env.ctx.pool.begin().await?;
    let source_free = sqlx::query("select id from source where id = $1 for update nowait")
        .bind(source)
        .execute(&mut *probe)
        .await
        .is_ok();
    probe.rollback().await?;
    writer.rollback().await?;
    waited.map_err(|_| anyhow::anyhow!("the pull did not wait for the profile writer"))??;
    assert!(source_free, "the pull held its source while it waited for the profile");
    assert!(pulling.await??, "the binding is live once the writer is done");
    Ok(())
}

/// A vendor that keeps syncing a series OwnHealth maps, in a unit it does not take, sends nothing that
/// arrives: its clock runs and the alert names it, until a row in a unit it takes arrives.
#[tokio::test]
async fn a_known_series_in_a_unit_we_do_not_take_alerts_while_the_others_sync() -> anyhow::Result<()> {
    let env = Env::new().await?;
    gaps::register();
    let id = env.seed_source().await?;
    let t = env.fake().t;
    {
        let mut fake = env.fake();
        let now = Utc::now();
        fake.connections = json!([["polar", "active", now], ["oura", "active", now]]);
        fake.rows = vec![
            sample("raw", "polar", "heart_rate", 1.1, "Hz", t),
            sample("raw", "oura", "steps", 27., "count", t),
        ];
        fake.scores.clear();
    }
    let before = Utc::now();
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(out.skipped.get("unsupported_unit"), Some(&1), "{out:?}");
    assert!(
        unreadable_since(&env, id, "polar").await? >= Some(before),
        "a series in a new unit started no clock"
    );
    assert_eq!(unreadable_since(&env, id, "oura").await?, None);
    set_clock(&env, id, "polar", "unreadable_since", Utc::now() - Duration::days(30)).await?;
    env.fake().connections = json!([["polar", "active", Utc::now()], ["oura", "active", Utc::now()]]);
    poll(&env.ctx, &env.base, id).await?;
    sources::scheduler_tick(&env.ctx).await?;
    let open = open_gaps(&env, id).await?;
    let [item] = open[..] else {
        anyhow::bail!("one alert expected, got {open:?}");
    };
    let message: String = sqlx::query_scalar("select payload #>> '{message,en}' from review_item where id = $1")
        .bind(item)
        .fetch_one(&env.ctx.pool)
        .await?;
    assert!(message.contains("Polar") && !message.contains("Oura"), "{message}");
    // the vendor goes back to a unit OwnHealth takes: the clock ends and the alert closes
    env.fake().rows.push(sample(
        "raw",
        "polar",
        "heart_rate",
        66.,
        "bpm",
        Utc::now() - Duration::minutes(1),
    ));
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(unreadable_since(&env, id, "polar").await?, None);
    sources::scheduler_tick(&env.ctx).await?;
    assert_eq!(
        alert_reason(&env, item).await?,
        ("dismissed".into(), Some("sync_recovered".into()), true)
    );
    Ok(())
}
