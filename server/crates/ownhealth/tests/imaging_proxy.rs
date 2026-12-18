//! v1.0 imaging: the viewer and the DICOMweb proxy in front of Orthanc (architecture.md section 4).
//!
//! Orthanc knows nothing of profiles, so the app is the boundary. A browser session opens one study
//! and gets a capability link; the viewer under it runs sandboxed in an opaque origin; every DICOMweb
//! read is checked again against the session, the profile's `read:records` and the study. Each refusal
//! has its own test, and each one checks that Orthanc never saw the request. A fake Orthanc stands in
//! for the real one: it builds absolute URLs from the Host header it gets, as Orthanc does.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use ownhealth::app::build_app_with;
use ownhealth_api::routes::imaging_proxy::{AUDIT_ACTION, DICOMWEB_CSP, Imaging, OrthancConfig, VIEWER_CSP};
use ownhealth_auth::sessions;
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::Runtime;
use ownhealth_core::access::all_scopes;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

const BASE: &str = "https://health.test";
const PASSWORD: &str = "synthetic-orthanc-password";
const ALEX_CT: &str = "1.2.826.0.1.3680043.10.999.1";
const ALEX_SERIES: &str = "1.2.826.0.1.3680043.10.999.1.1";
const ALEX_INSTANCE: &str = "1.2.826.0.1.3680043.10.999.1.1.1";
const CARMEN_MR: &str = "1.2.826.0.1.3680043.10.999.2";
const LUCIA_XR: &str = "1.2.826.0.1.3680043.10.999.3";
const SAM_US: &str = "1.2.826.0.1.3680043.10.999.4";
const ORTHANC_ID: &str = "522ef0ce-f5570074-52b2faa2-781ae81c-c87098aa";

/// One request the fake Orthanc received.
#[derive(Debug, Clone)]
struct Seen {
    method: Method,
    uri: String,
    authorization: Option<String>,
    cookie: bool,
    accept: Option<String>,
}

/// The Orthanc studies by StudyInstanceUID: Orthanc keys a study by PatientID and UID, so one UID can
/// name two studies (two patients).
type Studies = Arc<Mutex<HashMap<String, Vec<String>>>>;

#[derive(Clone)]
struct FakeOrthanc {
    url: String,
    /// Every request but the UID lookups: what could carry image data.
    seen: Arc<Mutex<Vec<Seen>>>,
    /// The bodies of `POST /tools/lookup`.
    lookups: Arc<Mutex<Vec<String>>>,
    studies: Studies,
    /// While a test holds this for writing, `/tools/lookup` waits before it answers.
    pause: Arc<tokio::sync::RwLock<()>>,
}

impl FakeOrthanc {
    async fn start() -> anyhow::Result<FakeOrthanc> {
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let lookups: Arc<Mutex<Vec<String>>> = Arc::default();
        let studies: Studies = Arc::default();
        let pause: Arc<tokio::sync::RwLock<()>> = Arc::default();
        let (log, looked, known, paused) = (seen.clone(), lookups.clone(), studies.clone(), pause.clone());
        let app = Router::new().fallback(move |req: Request| {
            let (log, looked, known, paused) = (log.clone(), looked.clone(), known.clone(), paused.clone());
            async move {
                if req.method() == Method::POST && req.uri().path() == "/tools/lookup" {
                    let answer = fake_lookup(&looked, &known, req).await;
                    let _wait = paused.read().await;
                    return answer;
                }
                fake_answer(&log, req)
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(FakeOrthanc {
            url,
            seen,
            lookups,
            studies,
            pause,
        })
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn lookups(&self) -> Vec<String> {
        self.lookups.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// One more Orthanc study under `uid`.
    fn add_study(&self, uid: &str, orthanc_id: &str) {
        if let Ok(mut s) = self.studies.lock() {
            s.entry(uid.to_string()).or_default().push(orthanc_id.to_string());
        }
    }

    /// Orthanc holds no study under `uid` any more (a restore before its rebuild).
    fn forget(&self, uid: &str) {
        if let Ok(mut s) = self.studies.lock() {
            s.remove(uid);
        }
    }

    fn clear(&self) {
        if let Ok(mut s) = self.seen.lock() {
            s.clear();
        }
    }
}

/// `POST /tools/lookup` as Orthanc answers it: every resource whose DICOM UID is the body.
async fn fake_lookup(
    looked: &Mutex<Vec<String>>,
    known: &Mutex<HashMap<String, Vec<String>>>,
    req: Request,
) -> Response {
    let body = to_bytes(req.into_body(), 1 << 16).await.unwrap_or_default();
    let uid = String::from_utf8_lossy(&body).trim().to_string();
    if let Ok(mut l) = looked.lock() {
        l.push(uid.clone());
    }
    let ids = known
        .lock()
        .map(|k| k.get(&uid).cloned().unwrap_or_default())
        .unwrap_or_default();
    let found: Vec<Value> = ids
        .iter()
        .map(|id| json!({"ID": id, "Path": format!("/studies/{id}"), "Type": "Study"}))
        .collect();
    let mut r = (StatusCode::OK, Value::Array(found).to_string()).into_response();
    r.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

fn fake_answer(log: &Mutex<Vec<Seen>>, req: Request) -> Response {
    let h = req.headers();
    let text = |name: header::HeaderName| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    if let Ok(mut s) = log.lock() {
        s.push(Seen {
            method: req.method().clone(),
            uri: req.uri().to_string(),
            authorization: text(header::AUTHORIZATION),
            cookie: h.contains_key(header::COOKIE),
            accept: text(header::ACCEPT),
        });
    }
    let host = text(header::HOST).unwrap_or_default();
    let path = req.uri().path().to_string();
    if req.method() != Method::GET {
        return (StatusCode::OK, "stored").into_response(); // a write that got through would show here
    }
    let json = |v: Value| {
        let mut r = (StatusCode::OK, v.to_string()).into_response();
        r.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/dicom+json"));
        r
    };
    if path == "/ohif/app-config.js" {
        let mut r = (
            StatusCode::OK,
            "window.config = { routerBasename: '/ohif/', dataSources: [] };",
        )
            .into_response();
        r.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/javascript"));
        return r;
    }
    if path.starts_with("/ohif/") {
        let mut r = (StatusCode::OK, "<!doctype html><title>OHIF Viewer</title>").into_response();
        let hm = r.headers_mut();
        hm.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
        hm.insert("cross-origin-resource-policy", HeaderValue::from_static("same-origin"));
        hm.insert("cross-origin-embedder-policy", HeaderValue::from_static("require-corp"));
        hm.insert("cross-origin-opener-policy", HeaderValue::from_static("same-origin"));
        return r;
    }
    if path == "/dicom-web/studies" {
        return json(json!([{
            "0020000D": {"vr": "UI", "Value": [ALEX_CT]},
            "00081190": {"vr": "UR", "Value": [format!("http://{host}/dicom-web/studies/{ALEX_CT}")]}
        }]));
    }
    if path.ends_with("/metadata") {
        return json(json!([{
            "00080018": {"vr": "UI", "Value": [ALEX_INSTANCE]},
            "7FE00010": {"vr": "OW", "BulkDataURI": format!(
                "http://{host}/dicom-web/studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/bulk/7fe00010")}
        }]));
    }
    if path.ends_with("/rendered") && path.contains("/instances/") {
        // An encapsulated PDF, rendered: bytes the uploader chose.
        let mut r = (StatusCode::OK, "%PDF-1.4\n<html><script>alert(1)</script>").into_response();
        r.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
        return r;
    }
    if path.contains("/frames/") {
        let mut r = (StatusCode::OK, "--b\r\n\r\nPIXELS\r\n--b--").into_response();
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/related; type=\"application/octet-stream\"; boundary=b"),
        );
        return r;
    }
    json(json!([]))
}

/// Orthanc's keep-alive as the app sees it through a port forward: Orthanc closes a connection
/// that was idle for `idle`, and the app only finds out when it sends its next request on it, which
/// then gets no answer.
async fn keep_alive_gate(backend: &str, idle: Duration) -> anyhow::Result<String> {
    let backend = backend.trim_start_matches("http://").to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let backend = backend.clone();
            tokio::spawn(async move {
                let Ok(server) = tokio::net::TcpStream::connect(&backend).await else {
                    return;
                };
                let (mut from_app, mut to_app) = client.into_split();
                let (mut from_orthanc, mut to_orthanc) = server.into_split();
                let last = Arc::new(Mutex::new(Instant::now()));
                let answered = last.clone();
                let answers = tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    while let Ok(n @ 1..) = from_orthanc.read(&mut buf).await {
                        if to_app.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        if let Ok(mut t) = answered.lock() {
                            *t = Instant::now();
                        }
                    }
                });
                let mut buf = [0u8; 8192];
                while let Ok(n @ 1..) = from_app.read(&mut buf).await {
                    let gone = last.lock().map(|t| t.elapsed() >= idle).unwrap_or(true);
                    if gone || to_orthanc.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    if let Ok(mut t) = last.lock() {
                        *t = Instant::now();
                    }
                }
                answers.abort();
            });
        }
    });
    Ok(url)
}

struct World {
    db: TestDb,
    _dir: tempfile::TempDir,
    app: Router,
    fam: Family,
    orthanc: FakeOrthanc,
    imaging: Arc<Imaging>,
}

impl World {
    async fn new() -> anyhow::Result<World> {
        World::with(Duration::from_secs(3600), true).await
    }

    async fn with(ttl: Duration, imaging_on: bool) -> anyhow::Result<World> {
        // Orthanc is asked again on every proxied request (no cache), so a change shows at once.
        World::with_times(ttl, imaging_on, Duration::ZERO, None).await
    }

    /// `with`, and a check against Orthanc that stands for `recheck` (production: `ORTHANC_RECHECK`).
    /// With `keep_alive`, the app reaches Orthanc through [`keep_alive_gate`].
    async fn with_times(
        ttl: Duration,
        imaging_on: bool,
        recheck: Duration,
        keep_alive: Option<Duration>,
    ) -> anyhow::Result<World> {
        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let mut settings = db.settings(dir.path())?;
        settings.dev_auth = false;
        settings.base_url = BASE.into();
        let rt = Runtime::with_pool(settings, db.pool.clone())?;
        let fam = {
            let mut c = db.pool.acquire().await?;
            create_rivera_family(&mut c, "Rivera").await?
        };
        let orthanc = FakeOrthanc::start().await?;
        let url = match keep_alive {
            Some(idle) => keep_alive_gate(&orthanc.url, idle).await?,
            None => orthanc.url.clone(),
        };
        let config = imaging_on.then(|| OrthancConfig {
            url,
            user: "ownhealth".into(),
            password: PASSWORD.into(),
        });
        let imaging = Imaging::with_times(config, ttl, recheck)?;
        let app = build_app_with(rt, imaging.clone());
        let w = World {
            db,
            _dir: dir,
            app,
            fam,
            orthanc,
            imaging,
        };
        w.add_study("alex", ALEX_CT, "current").await?;
        w.add_study("carmen", CARMEN_MR, "current").await?;
        w.add_study("lucia", LUCIA_XR, "current").await?;
        w.add_study("sam", SAM_US, "current").await?;
        Ok(w)
    }

    /// A study in `slug`'s records, held by Orthanc as `orthanc-<slug>`.
    async fn add_study(&self, slug: &str, uid: &str, status: &str) -> R {
        let profile = self.fam.profile(slug);
        let orthanc_id = format!("orthanc-{slug}");
        self.orthanc.add_study(uid, &orthanc_id);
        let src = format!("src_dicom_{}", slug);
        sqlx::query(
            "insert into src (id, profile_id, kind, actor_kind, label) values ($1, $2, 'dicom', 'system', 'synthetic CD') \
             on conflict do nothing",
        )
        .bind(&src)
        .bind(profile)
        .execute(&self.db.pool)
        .await?;
        sqlx::query(
            "insert into imaging_study (profile_id, study_instance_uid, orthanc_id, modality, status, src_id, fhir) \
             values ($1, $2, $3, 'CT', $4, $5, '{}')",
        )
        .bind(profile)
        .bind(uid)
        .bind(&orthanc_id)
        .bind(status)
        .bind(&src)
        .execute(&self.db.pool)
        .await?;
        Ok(())
    }

    /// A logged-in browser: the `oh_session` cookie value.
    async fn session(&self, slug: &str) -> anyhow::Result<String> {
        let mut c = self.db.pool.acquire().await?;
        Ok(sessions::create_session_with(
            &mut c,
            self.fam.user(slug),
            None,
            Some("cargo test"),
            "passkey",
            Some(true),
        )
        .await?)
    }

    async fn call(&self, req: Request<Body>) -> anyhow::Result<(StatusCode, HeaderMap, Vec<u8>)> {
        let res = self.app.clone().oneshot(req).await?;
        let (status, headers) = (res.status(), res.headers().clone());
        let body = to_bytes(res.into_body(), 1 << 22).await?.to_vec();
        Ok((status, headers, body))
    }

    /// `POST /api/profiles/{slug}/imaging/studies/{uid}/open` from our own origin.
    async fn open_with(&self, auth: Auth<'_>, slug: &str, uid: &str) -> anyhow::Result<(StatusCode, Value)> {
        let (s, _, body) = self.call(open_request(auth, slug, uid)?).await?;
        Ok((s, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    }

    /// Opens `uid` and returns the capability from the viewer link.
    async fn open(&self, cookie: &str, slug: &str, uid: &str) -> anyhow::Result<String> {
        let (s, v) = self.open_with(Auth::Cookie(cookie), slug, uid).await?;
        anyhow::ensure!(s == StatusCode::OK, "open {slug}/{uid}: {s} {v}");
        let url = v["viewer_url"].as_str().unwrap_or_default();
        let cap = url
            .strip_prefix("/ohif/t/")
            .and_then(|r| r.split_once('/'))
            .map(|(c, _)| c.to_string())
            .unwrap_or_default();
        anyhow::ensure!(
            url == format!("/ohif/t/{cap}/viewer?StudyInstanceUIDs={uid}") && cap.len() >= 43,
            "{url}"
        );
        Ok(cap)
    }

    /// A viewer request: no cookie can reach it (opaque origin), so none is sent unless `cookie` says so.
    async fn viewer_get(&self, path: &str, cookie: Option<&str>) -> anyhow::Result<(StatusCode, HeaderMap, Vec<u8>)> {
        let mut b = Request::get(path)
            .header(header::HOST, "health.test")
            .header(header::ORIGIN, "null")
            .header(
                header::ACCEPT,
                "multipart/related; type=application/octet-stream; transfer-syntax=*",
            );
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, format!("{}={c}", sessions::COOKIE));
        }
        self.call(b.body(Body::empty())?).await
    }

    async fn status_of(&self, method: Method, path: &str) -> anyhow::Result<StatusCode> {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "health.test")
            .header(header::ORIGIN, "null")
            .header(header::CONTENT_TYPE, "application/dicom")
            .body(Body::from("DICM"))?;
        Ok(self.call(req).await?.0)
    }

    async fn db_now(&self) -> anyhow::Result<DateTime<Utc>> {
        Ok(sqlx::query_scalar("select now()").fetch_one(&self.db.pool).await?)
    }

    /// Most recent `last_seen_at` across `slug`'s sessions.
    async fn last_seen(&self, slug: &str) -> anyhow::Result<DateTime<Utc>> {
        Ok(
            sqlx::query_scalar("select max(last_seen_at) from user_session where user_id = $1")
                .bind(self.fam.user(slug))
                .fetch_one(&self.db.pool)
                .await?,
        )
    }

    async fn set_idle(&self, slug: &str, secs: i32) -> anyhow::Result<DateTime<Utc>> {
        sqlx::query("update user_session set last_seen_at = now() - make_interval(secs => $2) where user_id = $1")
            .bind(self.fam.user(slug))
            .bind(f64::from(secs))
            .execute(&self.db.pool)
            .await?;
        self.last_seen(slug).await
    }

    async fn audit_rows(&self, uid: &str) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "select count(*) from audit_event where action = $1 and resource_ids = array[$2]::text[]",
        )
        .bind(AUDIT_ACTION)
        .bind(uid)
        .fetch_one(&self.db.pool)
        .await?)
    }
}

enum Auth<'a> {
    Cookie(&'a str),
    Bearer(&'a str),
}

/// `POST /api/profiles/{slug}/imaging/studies/{uid}/open` from our own origin.
fn open_request(auth: Auth<'_>, slug: &str, uid: &str) -> anyhow::Result<Request<Body>> {
    let b = Request::post(format!("/api/profiles/{slug}/imaging/studies/{uid}/open"))
        .header(header::HOST, "health.test")
        .header(header::ORIGIN, BASE);
    let b = match auth {
        Auth::Cookie(c) => b.header(header::COOKIE, format!("{}={c}", sessions::COOKIE)),
        Auth::Bearer(t) => b.header(header::AUTHORIZATION, format!("Bearer {t}")),
    };
    Ok(b.body(Body::empty())?)
}

fn hv<'h>(h: &'h HeaderMap, name: &str) -> &'h str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}

fn code(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    v["detail"]["code"].as_str().unwrap_or_default().to_string()
}

fn dw(cap: &str, rest: &str) -> String {
    format!("/dicom-web/t/{cap}/{rest}")
}

#[tokio::test]
async fn opening_a_study_gives_a_sandboxed_viewer_and_a_proxy_for_that_study_only() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;

    // The viewer page: sandboxed (opaque origin, so no cookie and no /api), Orthanc's isolation
    // headers replaced by ours, never cached.
    let (s, h, body) = w.viewer_get(&format!("/ohif/t/{cap}/viewer"), None).await?;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(hv(&h, "content-security-policy").starts_with("sandbox allow-scripts;"));
    assert_eq!(hv(&h, "content-security-policy"), VIEWER_CSP);
    assert!(VIEWER_CSP.contains("connect-src 'self'"));
    assert_eq!(hv(&h, "cross-origin-resource-policy"), "cross-origin");
    assert_eq!(hv(&h, "cross-origin-embedder-policy"), "");
    assert_eq!(hv(&h, "referrer-policy"), "no-referrer");
    assert!(String::from_utf8_lossy(&body).contains("OHIF Viewer"));

    // app-config.js: OHIF reads DICOMweb only through this link, never the study list.
    let (s, h, body) = w.viewer_get(&format!("/ohif/t/{cap}/app-config.js"), None).await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(hv(&h, "cache-control"), "no-store");
    let js = String::from_utf8(body)?;
    assert!(js.contains(&format!("\"{BASE}/dicom-web/t/{cap}\"")), "{js}");
    assert!(js.contains(&format!("\"/ohif/t/{cap}/\"")), "{js}");
    assert!(js.contains("showStudyList = false"));
    assert!(js.contains("dataSourcesModule.dicomweb"));

    // QIDO for the one study, WADO-RS metadata and frames: answered with CORS for Origin null and no
    // credentials, with Orthanc's own URLs turned into links through this capability.
    let (s, h, body) = w
        .viewer_get(
            &dw(
                &cap,
                &format!("studies?StudyInstanceUID={ALEX_CT}&includefield=00081030"),
            ),
            None,
        )
        .await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(hv(&h, "access-control-allow-origin"), "null");
    assert_eq!(hv(&h, "access-control-allow-credentials"), "");
    assert_eq!(hv(&h, "cache-control"), "no-store");
    let text = String::from_utf8(body)?;
    assert!(
        text.contains(&format!("{BASE}/dicom-web/t/{cap}/studies/{ALEX_CT}")),
        "{text}"
    );
    assert!(!text.contains(&w.orthanc.url), "{text}");

    let meta = dw(&cap, &format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/metadata"));
    let (s, _, body) = w.viewer_get(&meta, None).await?;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8(body)?;
    assert!(
        text.contains(&format!(
            "{BASE}/dicom-web/t/{cap}/studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/bulk/7fe00010"
        )),
        "{text}"
    );
    let frame = dw(
        &cap,
        &format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/frames/1"),
    );
    let (s, h, body) = w.viewer_get(&frame, None).await?;
    assert_eq!(s, StatusCode::OK);
    assert!(hv(&h, "content-type").starts_with("multipart/related"));
    assert!(String::from_utf8_lossy(&body).contains("PIXELS"));

    // Orthanc saw our service account only, never the person's cookie, and the viewer's Accept.
    let seen = w.orthanc.seen();
    assert!(!seen.is_empty());
    let basic = format!("Basic {}", base64_encode(format!("ownhealth:{PASSWORD}").as_bytes()));
    for r in &seen {
        assert_eq!(r.method, Method::GET, "{r:?}");
        assert_eq!(r.authorization.as_deref(), Some(basic.as_str()), "{r:?}");
        assert!(!r.cookie, "{r:?}");
    }
    assert!(
        seen.iter()
            .any(|r| r.accept.as_deref().is_some_and(|a| a.contains("transfer-syntax=*")))
    );
    assert!(
        seen.iter()
            .any(|r| r.uri == format!("/dicom-web/studies?StudyInstanceUID={ALEX_CT}&includefield=00081030"))
    );

    // One imaging.open audit row per study per session: a second open in the same session adds none,
    // another session adds one.
    assert_eq!(w.audit_rows(ALEX_CT).await?, 1);
    w.open(&cookie, "alex", ALEX_CT).await?;
    assert_eq!(w.audit_rows(ALEX_CT).await?, 1);
    let other = w.session("alex").await?;
    w.open(&other, "alex", ALEX_CT).await?;
    assert_eq!(w.audit_rows(ALEX_CT).await?, 2);
    let row: (String, String, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "select actor_kind, resource_type, actor_id, profile_id from audit_event where action = $1 limit 1",
    )
    .bind(AUDIT_ACTION)
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!(
        row,
        (
            "user".into(),
            "imaging_study".into(),
            Some(w.fam.user("alex")),
            Some(w.fam.profile("alex"))
        )
    );
    Ok(())
}

fn base64_encode(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in b.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, &x)| acc | u32::from(x) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(T[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[tokio::test]
async fn a_bearer_token_never_gets_a_viewer_link() -> R {
    let w = World::new().await?;
    let mut c = w.db.pool.acquire().await?;
    let pat = create_token(
        &mut c,
        &TokenIn {
            user_id: w.fam.user("alex"),
            label: "agent",
            profile_ids: vec![w.fam.profile("alex")],
            scopes: all_scopes().into_iter().collect(),
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    drop(c);
    let (s, v) = w.open_with(Auth::Bearer(&pat.plaintext), "alex", ALEX_CT).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["detail"]["code"], "forbidden");
    assert_eq!(w.audit_rows(ALEX_CT).await?, 0);

    // The proxy reads no Authorization header: a token in it opens nothing.
    let req = Request::get(dw("x", &format!("studies?StudyInstanceUID={ALEX_CT}")))
        .header(header::AUTHORIZATION, format!("Bearer {}", pat.plaintext))
        .body(Body::empty())?;
    let (s, _, body) = w.call(req).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(code(&body), "viewer_link_invalid");
    assert!(w.orthanc.seen().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_study_outside_the_link_or_the_grant_is_refused() -> R {
    let w = World::new().await?;
    let alex = w.session("alex").await?;
    let cap = w.open(&alex, "alex", ALEX_CT).await?;
    w.orthanc.clear();
    // Alex may read Carmen's records, but this link opens Alex's CT only.
    for rest in [
        format!("studies/{CARMEN_MR}/series"),
        format!("studies/{CARMEN_MR}/series/{ALEX_SERIES}/metadata"),
        format!("studies?StudyInstanceUID={CARMEN_MR}"),
    ] {
        let (s, _, body) = w.viewer_get(&dw(&cap, &rest), None).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{rest}");
        assert_eq!(code(&body), "study_not_in_link", "{rest}");
    }
    assert!(w.orthanc.seen().is_empty());

    // Sam has no grant on Carmen, and only `viewer` (no read:records) on Alex.
    let sam = w.session("sam").await?;
    let (s, v) = w.open_with(Auth::Cookie(&sam), "carmen", CARMEN_MR).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let alex_profile = w.fam.profile("alex").to_string();
    let (s, v) = w.open_with(Auth::Cookie(&sam), &alex_profile, ALEX_CT).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    // A UID that is not in the profile named.
    let (s, v) = w.open_with(Auth::Cookie(&alex), "alex", CARMEN_MR).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["detail"]["code"], "study_not_found");
    Ok(())
}

#[tokio::test]
async fn only_get_reaches_orthanc() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    w.orthanc.clear();
    for (method, rest) in [
        (Method::POST, "studies".to_string()), // STOW-RS
        (Method::POST, format!("studies/{ALEX_CT}")),
        (Method::DELETE, format!("studies/{ALEX_CT}")),
        (Method::PUT, format!("studies/{ALEX_CT}/series/{ALEX_SERIES}")),
        (Method::PATCH, format!("studies?StudyInstanceUID={ALEX_CT}")),
    ] {
        assert_eq!(
            w.status_of(method.clone(), &dw(&cap, &rest)).await?,
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} {rest}"
        );
    }
    assert_eq!(
        w.status_of(Method::POST, &format!("/ohif/t/{cap}/viewer")).await?,
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert!(w.orthanc.seen().is_empty(), "{:?}", w.orthanc.seen());
    Ok(())
}

#[tokio::test]
async fn a_search_must_name_exactly_the_one_study() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    w.orthanc.clear();
    for rest in [
        "studies".to_string(),
        "studies?limit=101&offset=0".to_string(),
        "studies?00100020=OH-SYNTH-Alex".to_string(), // OHIF's "other studies of this patient"
        format!("studies?PatientID=OH-SYNTH-Alex&StudyInstanceUID={ALEX_CT}"),
        format!("studies?StudyInstanceUID={ALEX_CT},{CARMEN_MR}"),
        format!("studies?StudyInstanceUID={ALEX_CT}%5C{CARMEN_MR}"),
        format!("studies?StudyInstanceUID={ALEX_CT}&StudyInstanceUID={CARMEN_MR}"),
        format!("studies?StudyInstanceUID={ALEX_CT}&0020000D={CARMEN_MR}"),
        "studies?StudyInstanceUID=1.2.826.*".to_string(),
        format!("studies/{ALEX_CT}/series?StudyInstanceUID={CARMEN_MR}"),
        format!("studies/{ALEX_CT}/series?SeriesInstanceUID=*"),
        format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/instances?SOPInstanceUID=1.2.*"),
    ] {
        let (s, _, body) = w.viewer_get(&dw(&cap, &rest), None).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{rest}");
        assert!(
            ["dicomweb_refused", "study_not_in_link"].contains(&code(&body).as_str()),
            "{rest}: {}",
            code(&body)
        );
    }
    // A list or a wildcard is refused as such, before it is compared with the link's study.
    for rest in [
        format!("studies?StudyInstanceUID={ALEX_CT},{ALEX_CT}"),
        format!("studies?StudyInstanceUID={ALEX_CT}%5C{ALEX_CT}"),
        "studies?StudyInstanceUID=*".to_string(),
    ] {
        let (s, _, body) = w.viewer_get(&dw(&cap, &rest), None).await?;
        assert_eq!(
            (s, code(&body).as_str()),
            (StatusCode::FORBIDDEN, "dicomweb_refused"),
            "{rest}"
        );
    }
    assert!(w.orthanc.seen().is_empty(), "{:?}", w.orthanc.seen());
    Ok(())
}

#[tokio::test]
async fn orthanc_ids_wado_uri_and_root_searches_are_refused() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    w.orthanc.clear();
    for rest in [
        format!("studies/{ORTHANC_ID}/ohif-dicom-json"),
        format!("studies/{ALEX_CT}/ohif-dicom-json"),
        format!("studies/{ORTHANC_ID}"),
        format!("wado?requestType=WADO&studyUID={ALEX_CT}&seriesUID={ALEX_SERIES}&objectUID={ALEX_INSTANCE}"),
        format!("instances/{ORTHANC_ID}"),
        format!("instances?StudyInstanceUID={ALEX_CT}"),
        format!("series?StudyInstanceUID={ALEX_CT}"),
        "servers".to_string(),
        "info".to_string(),
        format!("studies/{ALEX_CT}/series/{ORTHANC_ID}/metadata"),
        // A whole study or series download: never, only the reads the viewer makes.
        format!("studies/{ALEX_CT}"),
        format!("studies/{ALEX_CT}/series/{ALEX_SERIES}"),
    ] {
        let (s, _, body) = w.viewer_get(&dw(&cap, &rest), None).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{rest}");
        assert!(
            ["dicomweb_refused", "study_not_in_link"].contains(&code(&body).as_str()),
            "{rest}: {}",
            code(&body)
        );
    }
    // The viewer path reaches Orthanc's /ohif files only, never its REST API or explorer.
    for path in [
        format!("/ohif/t/{cap}/../../studies/{ORTHANC_ID}/ohif-dicom-json"),
        format!("/ohif/t/{cap}/../app/explorer.html"),
    ] {
        let (s, h, _) = w.viewer_get(&path, None).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(hv(&h, "content-security-policy"), VIEWER_CSP);
    }
    assert!(w.orthanc.seen().is_empty(), "{:?}", w.orthanc.seen());
    Ok(())
}

#[tokio::test]
async fn a_path_traversal_uid_is_refused() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    w.orthanc.clear();
    for rest in [
        format!("studies/{ALEX_CT}/../{CARMEN_MR}/series"),
        format!("studies/{ALEX_CT}/series/../../{CARMEN_MR}/series"),
        format!("studies/{ALEX_CT}/series/%2e%2e/%2e%2e/{CARMEN_MR}"),
        format!("studies/{ALEX_CT}%2F..%2F{CARMEN_MR}/series"),
        format!("studies/{ALEX_CT}/series/{ALEX_SERIES}%2F..%2F..%2F..%2Finstances"),
        format!("studies/{ALEX_CT}//series"),
        format!("studies/{ALEX_CT}/series/1..2/metadata"),
        format!("studies/{ALEX_CT}/series/.1.2/metadata"),
        format!("studies/{ALEX_CT}%5C..%5C{CARMEN_MR}"),
    ] {
        let (s, _, body) = w.viewer_get(&dw(&cap, &rest), None).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{rest}");
        assert!(
            ["dicomweb_refused", "study_not_in_link"].contains(&code(&body).as_str()),
            "{rest}: {}",
            code(&body)
        );
    }
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "alex", "1.2.826..%2F..").await?;
    assert!(s.is_client_error(), "{s} {v}");
    assert!(w.orthanc.seen().is_empty(), "{:?}", w.orthanc.seen());
    Ok(())
}

#[tokio::test]
async fn a_retracted_study_is_refused() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    sqlx::query("update imaging_study set status = 'retracted' where study_instance_uid = $1")
        .bind(ALEX_CT)
        .execute(&w.db.pool)
        .await?;
    w.orthanc.clear();
    let (s, _, body) = w
        .viewer_get(&dw(&cap, &format!("studies/{ALEX_CT}/series")), None)
        .await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(code(&body), "study_retracted");
    let (s, _, _) = w.viewer_get(&format!("/ohif/t/{cap}/viewer"), None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "alex", ALEX_CT).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["detail"]["code"], "study_retracted");
    assert!(w.orthanc.seen().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_deleted_profile_ends_the_link() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    // A study removed from the records ends its link too, while the profile and the grant stay.
    let own = w.open(&cookie, "alex", ALEX_CT).await?;
    sqlx::query("delete from imaging_study where study_instance_uid = $1")
        .bind(ALEX_CT)
        .execute(&w.db.pool)
        .await?;
    w.orthanc.clear();
    let (s, _, body) = w
        .viewer_get(&dw(&own, &format!("studies/{ALEX_CT}/series")), None)
        .await?;
    assert_eq!(
        (s, code(&body).as_str()),
        (StatusCode::FORBIDDEN, "study_not_available")
    );
    assert!(w.orthanc.seen().is_empty());
    let cap = w.open(&cookie, "carmen", CARMEN_MR).await?; // Alex is her caregiver
    let series = dw(&cap, &format!("studies/{CARMEN_MR}/series"));
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    let mut tx = w.db.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, w.fam.profile("carmen")).await?;
    tx.commit().await?;
    w.orthanc.clear();
    let (s, _, body) = w.viewer_get(&series, None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(code(&body), "study_not_available");
    assert!(w.orthanc.seen().is_empty());
    Ok(())
}

#[tokio::test]
async fn an_expired_link_is_refused() -> R {
    // The link's hour ends by an explicit hook, so the first read has no time budget on a slow runner.
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    let series = dw(&cap, &format!("studies/{ALEX_CT}/series"));
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    w.imaging.expire_all();
    w.orthanc.clear();
    let (s, _, body) = w.viewer_get(&series, None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(code(&body), "viewer_link_invalid");
    let (s, h, _) = w.viewer_get(&format!("/ohif/t/{cap}/viewer"), None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(hv(&h, "content-security-policy"), VIEWER_CSP);
    assert!(w.orthanc.seen().is_empty());
    Ok(())
}

/// The link is bound to the session: it dies with a logout, and with the grant's `read:records`.
#[tokio::test]
async fn a_lost_grant_or_an_ended_session_ends_the_link() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let lucia = w.open(&cookie, "lucia", LUCIA_XR).await?;
    let alex = w.open(&cookie, "alex", ALEX_CT).await?;
    let lucia_series = dw(&lucia, &format!("studies/{LUCIA_XR}/series"));
    let alex_series = dw(&alex, &format!("studies/{ALEX_CT}/series"));
    assert_eq!(w.viewer_get(&lucia_series, None).await?.0, StatusCode::OK);
    sqlx::query("update profile_grant set categories = array['read:summary'] where user_id = $1 and profile_id = $2")
        .bind(w.fam.user("alex"))
        .bind(w.fam.profile("lucia"))
        .execute(&w.db.pool)
        .await?;
    let (s, _, body) = w.viewer_get(&lucia_series, None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(code(&body), "study_not_available");

    assert_eq!(w.viewer_get(&alex_series, None).await?.0, StatusCode::OK);
    let mut c = w.db.pool.acquire().await?;
    assert!(sessions::revoke_session(&mut c, &cookie).await?);
    drop(c);
    let (s, _, body) = w.viewer_get(&alex_series, None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(code(&body), "viewer_link_invalid");
    // Another live session's cookie on the request changes nothing: the proxy reads no cookie.
    let other = w.session("alex").await?;
    let (s, _, _) = w.viewer_get(&alex_series, Some(&other)).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    Ok(())
}

/// A disabled user's links end at once.
#[tokio::test]
async fn a_disabled_user_ends_the_link() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    let series = dw(&cap, &format!("studies/{ALEX_CT}/series"));
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    sqlx::query("update app_user set disabled_at = now() where id = $1")
        .bind(w.fam.user("alex"))
        .execute(&w.db.pool)
        .await?;
    let (s, _, body) = w.viewer_get(&series, None).await?;
    assert_eq!(
        (s, code(&body).as_str()),
        (StatusCode::FORBIDDEN, "viewer_link_invalid")
    );
    Ok(())
}

/// A session idle for more than 30 minutes ends its links too.
#[tokio::test]
async fn an_idle_session_ends_the_link() -> R {
    let w = World::new().await?;
    let sam = w.session("sam").await?;
    let cap = w.open(&sam, "sam", SAM_US).await?;
    let series = dw(&cap, &format!("studies/{SAM_US}/series"));
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    w.set_idle("sam", 31 * 60).await?;
    w.orthanc.clear();
    let (s, _, body) = w.viewer_get(&series, None).await?;
    assert_eq!(
        (s, code(&body).as_str()),
        (StatusCode::FORBIDDEN, "viewer_link_invalid")
    );
    assert!(w.orthanc.seen().is_empty());
    Ok(())
}

/// A long read: the viewer's requests count as activity (at most once a minute), so the session does
/// not go idle under a person who is still reading. The link's own hour still ends it.
#[tokio::test]
async fn reading_in_the_viewer_keeps_the_session_alive() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    let series = dw(&cap, &format!("studies/{ALEX_CT}/series"));
    // 25 minutes without the app: a viewer request makes the session fresh again.
    let _before = w.set_idle("alex", 25 * 60).await?;
    let req_start = w.db_now().await?;
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    let after = w.last_seen("alex").await?;
    assert!(
        after >= req_start,
        "expected refresh: req_start={req_start}, after={after}"
    );
    // Within a minute of the last touch, a request writes nothing.
    let before = w.set_idle("alex", 30).await?;
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    let after = w.last_seen("alex").await?;
    assert_eq!(after, before, "within-minute request touched last_seen_at");
    // The viewer files count too.
    let _before = w.set_idle("alex", 20 * 60).await?;
    let req_start = w.db_now().await?;
    assert_eq!(
        w.viewer_get(&format!("/ohif/t/{cap}/viewer"), None).await?.0,
        StatusCode::OK
    );
    let after = w.last_seen("alex").await?;
    assert!(
        after >= req_start,
        "expected viewer refresh: req_start={req_start}, after={after}"
    );

    // A refused request is no activity: a link that authorizes nothing any more, or a request the
    // proxy refuses, leaves the session to go idle.
    let lucia = w.open(&cookie, "lucia", LUCIA_XR).await?;
    sqlx::query("update profile_grant set categories = array['read:summary'] where user_id = $1 and profile_id = $2")
        .bind(w.fam.user("alex"))
        .bind(w.fam.profile("lucia"))
        .execute(&w.db.pool)
        .await?;
    for (path, why) in [
        (dw(&lucia, &format!("studies/{LUCIA_XR}/series")), "study_not_available"),
        (format!("/ohif/t/{lucia}/viewer"), "study_not_available"),
        (dw(&cap, &format!("studies/{ALEX_CT}")), "dicomweb_refused"),
        (dw(&cap, &format!("studies/{CARMEN_MR}/series")), "study_not_in_link"),
    ] {
        let before = w.set_idle("alex", 25 * 60).await?;
        let (s, _, body) = w.viewer_get(&path, None).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{path}");
        if path.starts_with("/dicom-web/") {
            assert_eq!(code(&body), why, "{path}");
        }
        let after = w.last_seen("alex").await?;
        assert_eq!(
            after, before,
            "{path}: a refused request refreshed the session (before={before}, after={after})"
        );
    }
    // Nor does a study Orthanc cannot tell apart any more.
    w.orthanc.add_study(ALEX_CT, "orthanc-another-patient");
    let before = w.set_idle("alex", 25 * 60).await?;
    let (s, _, body) = w.viewer_get(&series, None).await?;
    assert_eq!((s, code(&body).as_str()), (StatusCode::FORBIDDEN, "study_not_bound"));
    let after = w.last_seen("alex").await?;
    assert_eq!(
        after, before,
        "study_not_bound refreshed the session (before={before}, after={after})"
    );
    Ok(())
}

#[tokio::test]
async fn every_viewer_page_is_sandboxed_even_a_refusal() -> R {
    for on in [true, false] {
        let w = World::with(Duration::from_secs(3600), on).await?;
        for path in [
            "/ohif",
            "/ohif/",
            "/ohif/viewer?StudyInstanceUIDs=1.2.3",
            "/ohif/app-config.js",
            "/ohif/t/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA/viewer",
        ] {
            let (s, h, body) = w.viewer_get(path, None).await?;
            assert!(s.is_client_error() || s.is_server_error(), "{on} {path}: {s}");
            assert_eq!(hv(&h, "content-security-policy"), VIEWER_CSP, "{on} {path}");
            assert!(hv(&h, "content-type").starts_with("text/html"), "{on} {path}");
            assert!(
                String::from_utf8_lossy(&body).contains("<!doctype html>"),
                "{on} {path}"
            );
        }
        // The rest of /dicom-web is never Orthanc's: a 404 or 503, not the app's HTML.
        for path in ["/dicom-web", "/dicom-web/studies", "/dicom-web/t"] {
            let (s, _, body) = w.viewer_get(path, None).await?;
            assert!(s.is_client_error() || s.is_server_error(), "{on} {path}: {s}");
            assert!(!String::from_utf8_lossy(&body).contains("<html"), "{on} {path}");
        }
        assert!(w.orthanc.seen().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn the_viewer_still_loads_after_orthanc_drops_an_idle_connection() -> R {
    // Orthanc closes a connection after 1 s idle. A pause that long happens in every open (the viewer
    // waits on a slow network, or the person looks at a frame), and a request sent on the dropped
    // connection used to fail with 502: the viewer then missed one of its files and stayed black.
    let w = World::with_times(
        Duration::from_secs(3600),
        true,
        Duration::ZERO,
        Some(Duration::from_secs(1)),
    )
    .await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    for path in [
        format!("/ohif/t/{cap}/viewer"),
        format!("/ohif/t/{cap}/app-config.js"),
        dw(
            &cap,
            &format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/frames/1"),
        ),
    ] {
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let (s, _, body) = w.viewer_get(&path, None).await?;
        assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }
    Ok(())
}

#[tokio::test]
async fn with_imaging_off_nothing_opens() -> R {
    let w = World::with(Duration::from_secs(3600), false).await?;
    let cookie = w.session("alex").await?;
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "alex", ALEX_CT).await?;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["detail"]["code"], "imaging_off");
    let (s, _, body) = w
        .viewer_get(&dw("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "studies"), None)
        .await?;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(code(&body), "imaging_off");
    assert_eq!(w.audit_rows(ALEX_CT).await?, 0);
    Ok(())
}

/// A preflight from the sandboxed viewer (Origin null) gets GET and Accept only, and never
/// `Access-Control-Allow-Credentials`.
#[tokio::test]
async fn the_preflight_allows_get_from_origin_null_without_credentials() -> R {
    let w = World::new().await?;
    let req = Request::builder()
        .method(Method::OPTIONS)
        .uri(dw(
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            &format!("studies/{ALEX_CT}/series"),
        ))
        .header(header::ORIGIN, "null")
        .header("access-control-request-method", "GET")
        .header("access-control-request-headers", "accept")
        .body(Body::empty())?;
    let (s, h, _) = w.call(req).await?;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(hv(&h, "access-control-allow-origin"), "null");
    assert_eq!(hv(&h, "access-control-allow-methods"), "GET");
    assert_eq!(hv(&h, "access-control-allow-credentials"), "");
    assert!(w.orthanc.seen().is_empty());
    Ok(())
}

/// Orthanc keys a study by PatientID plus StudyInstanceUID, so a second patient's study can arrive
/// under the same UID (a crafted CD, a modality that reuses UIDs). The link is bound to the one Orthanc
/// study the record names: with two under the UID, nothing passes, neither at the open nor later.
#[tokio::test]
async fn two_orthanc_studies_under_one_uid_pass_nothing() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    let series = dw(&cap, &format!("studies/{ALEX_CT}/series"));
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);

    w.orthanc.add_study(ALEX_CT, "orthanc-another-patient");
    w.orthanc.clear();
    for rest in [
        format!("studies/{ALEX_CT}/series"),
        format!("studies?StudyInstanceUID={ALEX_CT}"),
        format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/metadata"),
        format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/frames/1"),
    ] {
        let (s, _, body) = w.viewer_get(&dw(&cap, &rest), None).await?;
        assert_eq!(
            (s, code(&body).as_str()),
            (StatusCode::FORBIDDEN, "study_not_bound"),
            "{rest}"
        );
    }
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "alex", ALEX_CT).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["detail"]["code"], "study_not_bound");
    let other = w.session("alex").await?;
    let (s, v) = w.open_with(Auth::Cookie(&other), "alex", ALEX_CT).await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("study_not_bound"))
    );
    assert_eq!(w.audit_rows(ALEX_CT).await?, 1); // the refused open logged nothing
    assert!(w.orthanc.seen().is_empty(), "{:?}", w.orthanc.seen());
    // Orthanc was asked which studies carry the UID, and only that.
    assert!(w.orthanc.lookups().len() >= 4, "{:?}", w.orthanc.lookups());
    assert!(w.orthanc.lookups().iter().all(|u| u == ALEX_CT));

    // One study, but not the one the record names: refused too.
    sqlx::query("update imaging_study set orthanc_id = 'orthanc-somebody-else' where study_instance_uid = $1")
        .bind(LUCIA_XR)
        .execute(&w.db.pool)
        .await?;
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "lucia", LUCIA_XR).await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("study_not_bound"))
    );
    // A record whose Orthanc study is not known yet opens nothing.
    sqlx::query("update imaging_study set orthanc_id = null where study_instance_uid = $1")
        .bind(LUCIA_XR)
        .execute(&w.db.pool)
        .await?;
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "lucia", LUCIA_XR).await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("study_not_bound"))
    );
    // A record that moves to another Orthanc study after the open ends the link.
    let carmen = w.open(&cookie, "carmen", CARMEN_MR).await?;
    let carmen_series = dw(&carmen, &format!("studies/{CARMEN_MR}/series"));
    assert_eq!(w.viewer_get(&carmen_series, None).await?.0, StatusCode::OK);
    w.orthanc.add_study(CARMEN_MR, "orthanc-carmen-again");
    sqlx::query("update imaging_study set orthanc_id = 'orthanc-carmen-again' where study_instance_uid = $1")
        .bind(CARMEN_MR)
        .execute(&w.db.pool)
        .await?;
    w.orthanc.clear();
    let (s, _, body) = w.viewer_get(&carmen_series, None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(
        ["study_not_available", "study_not_bound"].contains(&code(&body).as_str()),
        "{}",
        code(&body)
    );
    assert!(w.orthanc.seen().is_empty(), "{:?}", w.orthanc.seen());
    Ok(())
}

/// In production a link's check against Orthanc stands for `ORTHANC_RECHECK`: reads inside that time
/// ask Orthanc nothing, and the first read after it asks again. So a second study that arrives under
/// the UID passes nothing once that time is up (here 1 s in place of 5 s).
#[tokio::test]
async fn the_orthanc_check_is_asked_again_once_its_time_is_up() -> R {
    let recheck = Duration::from_secs(1);
    let wait = recheck + Duration::from_millis(200);
    let w = World::with_times(Duration::from_secs(3600), true, recheck, None).await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    let series = dw(&cap, &format!("studies/{ALEX_CT}/series"));
    assert_eq!(w.orthanc.lookups().len(), 1, "the open asks Orthanc once");
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    assert_eq!(w.orthanc.lookups().len(), 1, "a read just after the open asks nothing");

    tokio::time::sleep(wait).await;
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    assert_eq!(w.orthanc.lookups().len(), 2, "the first read after the time asks again");
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    assert_eq!(w.orthanc.lookups().len(), 2, "and that answer stands for the next read");

    // Another patient's study arrives under the UID. A read inside the time may still pass (the
    // window the design states); the first one after it passes nothing.
    w.orthanc.add_study(ALEX_CT, "orthanc-another-patient");
    tokio::time::sleep(wait).await;
    w.orthanc.clear();
    for rest in [
        format!("studies/{ALEX_CT}/series"),
        format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/frames/1"),
    ] {
        let (s, _, body) = w.viewer_get(&dw(&cap, &rest), None).await?;
        assert_eq!(
            (s, code(&body).as_str()),
            (StatusCode::FORBIDDEN, "study_not_bound"),
            "{rest}"
        );
    }
    assert!(w.orthanc.seen().is_empty(), "{:?}", w.orthanc.seen());
    Ok(())
}

/// The open asks Orthanc with no database connection or transaction held, so a slow Orthanc cannot
/// use up the pool. When it writes the audit row, the record must still name the study Orthanc just
/// confirmed.
#[tokio::test]
async fn an_open_holds_nothing_in_the_database_while_orthanc_answers() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let hold = w.orthanc.pause.clone().write_owned().await;
    let (app, req) = (w.app.clone(), open_request(Auth::Cookie(&cookie), "alex", ALEX_CT)?);
    let open = tokio::spawn(async move { app.oneshot(req).await });
    for _ in 0..500 {
        if !w.orthanc.lookups().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(w.orthanc.lookups(), [ALEX_CT], "the open is waiting on Orthanc");
    let in_transaction: i64 = sqlx::query_scalar(
        "select count(*) from pg_stat_activity where datname = current_database() \
         and state like 'idle in transaction%' and pid <> pg_backend_pid()",
    )
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!(in_transaction, 0, "a transaction stays open while Orthanc answers");
    // and no connection is held at all: every one the pool has opened is idle (a returned connection
    // can take a moment to show as idle, so ask a few times)
    let pool = &w.db.pool;
    let mut held = pool.size() - u32::try_from(pool.num_idle())?;
    for _ in 0..50 {
        if held == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        held = pool.size() - u32::try_from(pool.num_idle())?;
    }
    assert_eq!(held, 0, "the open holds a database connection while Orthanc answers");
    // The record moves to another Orthanc study while Orthanc answers: the open links nothing.
    sqlx::query("update imaging_study set orthanc_id = 'orthanc-alex-again' where study_instance_uid = $1")
        .bind(ALEX_CT)
        .execute(&w.db.pool)
        .await?;
    drop(hold);
    let res = open.await??;
    let status = res.status();
    let body = to_bytes(res.into_body(), 1 << 16).await?;
    assert_eq!(
        (status, code(&body).as_str()),
        (StatusCode::FORBIDDEN, "study_not_bound")
    );
    assert_eq!(w.audit_rows(ALEX_CT).await?, 0);
    Ok(())
}

/// A session that ends (a logout elsewhere) while Orthanc answers the open gets no link and no audit
/// row: the audit transaction checks the session again before it mints.
#[tokio::test]
async fn a_session_that_ends_while_orthanc_answers_gets_no_link() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let hold = w.orthanc.pause.clone().write_owned().await;
    let (app, req) = (w.app.clone(), open_request(Auth::Cookie(&cookie), "alex", ALEX_CT)?);
    let open = tokio::spawn(async move { app.oneshot(req).await });
    for _ in 0..500 {
        if !w.orthanc.lookups().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(w.orthanc.lookups(), [ALEX_CT], "the open is waiting on Orthanc");
    let mut c = w.db.pool.acquire().await?;
    assert!(sessions::revoke_session(&mut c, &cookie).await?);
    drop(c);
    drop(hold);
    let res = open.await??;
    let status = res.status();
    let body = to_bytes(res.into_body(), 1 << 16).await?;
    assert_eq!(
        (status, code(&body).as_str()),
        (StatusCode::UNAUTHORIZED, "unauthenticated")
    );
    assert_eq!(w.audit_rows(ALEX_CT).await?, 0);
    assert_eq!(w.imaging.live_links(), 0, "a link was minted for an ended session");
    Ok(())
}

/// A top-level visit to a viewer URL in a normal tab carries the session cookie: the proxy reads it
/// nowhere and never passes it on to Orthanc.
#[tokio::test]
async fn a_cookie_on_a_viewer_request_never_reaches_orthanc() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    w.orthanc.clear();
    for rest in [
        format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/metadata"),
        format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/frames/1"),
    ] {
        let (s, _, _) = w.viewer_get(&dw(&cap, &rest), Some(&cookie)).await?;
        assert_eq!(s, StatusCode::OK, "{rest}");
    }
    let (s, _, _) = w.viewer_get(&format!("/ohif/t/{cap}/viewer"), Some(&cookie)).await?;
    assert_eq!(s, StatusCode::OK);
    let seen = w.orthanc.seen();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(seen.iter().all(|r| !r.cookie), "{seen:?}");
    Ok(())
}

/// Opening the same study again in the same session hands back the live link: a person who opens it
/// a hundred times holds one link, and the audit shows one open.
#[tokio::test]
async fn opening_a_study_again_in_the_session_reuses_its_link() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    for _ in 0..3 {
        assert_eq!(w.open(&cookie, "alex", ALEX_CT).await?, cap);
    }
    let other = w.session("alex").await?;
    assert_ne!(w.open(&other, "alex", ALEX_CT).await?, cap);
    assert_ne!(w.open(&cookie, "carmen", CARMEN_MR).await?, cap);
    assert_eq!(w.audit_rows(ALEX_CT).await?, 2);
    Ok(())
}

/// What Orthanc sends back is the uploader's bytes. Opened as a page, an answer is sandboxed with no
/// rights at all, and anything that is not an image or DICOM is a download.
#[tokio::test]
async fn a_dicomweb_answer_never_runs_as_a_page_of_the_app() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "alex", ALEX_CT).await?;
    let rendered = dw(
        &cap,
        &format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/rendered"),
    );
    let (s, h, _) = w.viewer_get(&rendered, None).await?;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(hv(&h, "content-type"), "application/pdf");
    assert_eq!(hv(&h, "content-security-policy"), DICOMWEB_CSP);
    assert_eq!(hv(&h, "content-disposition"), "attachment");
    assert_eq!(hv(&h, "x-content-type-options"), "nosniff");
    assert!(DICOMWEB_CSP.starts_with("sandbox;"), "{DICOMWEB_CSP}");
    // The viewer's own reads: a search (JSON) and frames (multipart) stay inline, sandboxed.
    for rest in [
        format!("studies?StudyInstanceUID={ALEX_CT}"),
        format!("studies/{ALEX_CT}/series/{ALEX_SERIES}/instances/{ALEX_INSTANCE}/frames/1"),
    ] {
        let (s, h, _) = w.viewer_get(&dw(&cap, &rest), None).await?;
        assert_eq!(s, StatusCode::OK, "{rest}");
        assert_eq!(hv(&h, "content-security-policy"), DICOMWEB_CSP, "{rest}");
        assert_eq!(hv(&h, "content-disposition"), "", "{rest}");
    }
    // Refusals and preflights carry it too.
    let (s, h, _) = w.viewer_get(&dw(&cap, "studies"), None).await?;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(hv(&h, "content-security-policy"), DICOMWEB_CSP);
    let req = Request::builder()
        .method(Method::OPTIONS)
        .uri(dw(&cap, "studies"))
        .header(header::ORIGIN, "null")
        .body(Body::empty())?;
    let (_, h, _) = w.call(req).await?;
    assert_eq!(hv(&h, "content-security-policy"), DICOMWEB_CSP);
    Ok(())
}

/// A refusal page speaks the person's language (the browser's, as the app picks it) and links back to
/// the app, where the study opens again.
#[tokio::test]
async fn a_refusal_page_speaks_the_browser_language_and_leads_back() -> R {
    let w = World::new().await?;
    let dead = "/ohif/t/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA/viewer";
    for (accept, lang, words) in [
        (
            Some("es-ES,es;q=0.9,en;q=0.5"),
            "es",
            "Este enlace del visor ya no sirve",
        ),
        (Some("en-GB,en;q=0.9"), "en", "This viewer link is not valid any more"),
        (Some("fr-FR"), "fr", "Ce lien de la visionneuse n&#39;est plus valable"),
        (Some("ja-JP"), "en", "This viewer link is not valid any more"),
        (None, "es", "Este enlace del visor ya no sirve"), // OWNHEALTH_DEFAULT_LOCALE (es)
    ] {
        let mut b = Request::get(dead).header(header::HOST, "health.test");
        if let Some(a) = accept {
            b = b.header(header::ACCEPT_LANGUAGE, a);
        }
        let (s, h, body) = w.call(b.body(Body::empty())?).await?;
        let page = String::from_utf8(body)?;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert_eq!(hv(&h, "content-security-policy"), VIEWER_CSP);
        assert!(page.contains(&format!("<html lang=\"{lang}\"")), "{accept:?}: {page}");
        assert!(page.contains(words), "{accept:?}: {page}");
        assert!(page.contains(&format!("href=\"{BASE}/\"")), "{accept:?}: {page}");
    }
    let (_, _, body) = w
        .call(
            Request::get("/ohif/")
                .header(header::ACCEPT_LANGUAGE, "es")
                .body(Body::empty())?,
        )
        .await?;
    let page = String::from_utf8(body)?;
    assert!(
        page.contains("El visor se abre desde un estudio en OwnHealth."),
        "{page}"
    );
    Ok(())
}

#[test]
fn the_orthanc_settings_need_a_password_once_the_url_is_set() -> R {
    use std::collections::HashMap;
    let env = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    };
    assert!(OrthancConfig::from_env(&env(&[]))?.is_none());
    assert!(OrthancConfig::from_env(&env(&[("OWNHEALTH_ORTHANC_URL", "")]))?.is_none());
    assert!(OrthancConfig::from_env(&env(&[("OWNHEALTH_ORTHANC_URL", "http://orthanc:8042")])).is_err());
    assert!(
        OrthancConfig::from_env(&env(&[
            ("OWNHEALTH_ORTHANC_URL", "orthanc:8042"),
            ("OWNHEALTH_ORTHANC_PASSWORD", "x")
        ]))
        .is_err()
    );
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("orthanc_password");
    std::fs::write(&file, "from-the-secret\n")?;
    let c = OrthancConfig::from_env(&env(&[
        ("OWNHEALTH_ORTHANC_URL", "http://orthanc:8042/"),
        ("OWNHEALTH_ORTHANC_PASSWORD", "from-env"), // ggignore: synthetic test value
        ("OWNHEALTH_ORTHANC_PASSWORD_FILE", file.to_str().unwrap_or_default()),
    ]))?
    .ok_or_else(|| anyhow::anyhow!("no config"))?;
    assert_eq!(
        (c.url.as_str(), c.user.as_str(), c.password.as_str()),
        ("http://orthanc:8042", "ownhealth", "from-the-secret")
    );
    assert!(!format!("{c:?}").contains("from-the-secret"));
    Ok(())
}

/// The viewer reads with no REST request around it, so it never sees an open break-glass request: a
/// contact whose own grant lacks `read:records` is refused the link at once, instead of a link that
/// never opens.
#[tokio::test]
async fn break_glass_alone_opens_no_viewer() -> R {
    let w = World::new().await?;
    // Sam is a viewer of Alex (read:summary); an open emergency request adds read:records
    sqlx::query(
        "insert into break_glass_request (profile_id, contact_user_id, categories, reason, requested_at, \
         activates_at, owner_feed_at, status, activated_at, expires_at) values ($1, $2, \
         array['read:records'], 'En el hospital', now() - interval '3 days', now() - interval '1 day', \
         now() - interval '2 days', 'active', now() - interval '1 day', now() + interval '13 days')",
    )
    .bind(w.fam.profile("alex"))
    .bind(w.fam.user("sam"))
    .execute(&w.db.pool)
    .await?;
    let sam = w.session("sam").await?;
    let (s, v) = w.open_with(Auth::Cookie(&sam), "alex", ALEX_CT).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["detail"]["code"], "break_glass", "{v}");
    assert!(w.orthanc.lookups().is_empty());
    assert_eq!(w.audit_rows(ALEX_CT).await?, 0);
    Ok(())
}

/// Slice 43: after a restore, Orthanc lacks the study until the rebuild sends it again. While that
/// rebuild is queued or runs, the open says so instead of calling the study ambiguous.
#[tokio::test]
async fn a_study_orthanc_lacks_while_its_rebuild_is_queued_says_it_is_coming_back() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    w.orthanc.forget(ALEX_CT);
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "alex", ALEX_CT).await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("study_not_bound")),
        "nothing rebuilds it: {v}"
    );
    let alex = w.fam.profile("alex");
    sqlx::query(
        "insert into job (kind, payload, dedupe_key) values ('imaging.rebuild', \
         jsonb_build_object('profile_id', $1::text), 'imaging.rebuild:' || $1::text)",
    )
    .bind(alex.to_string())
    .execute(&w.db.pool)
    .await?;
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "alex", ALEX_CT).await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("study_rebuilding")),
        "{v}"
    );
    // another profile's rebuild says nothing about this study
    sqlx::query("update job set payload = jsonb_build_object('profile_id', $1::text), dedupe_key = null where kind = 'imaging.rebuild'")
        .bind(w.fam.profile("sam").to_string())
        .execute(&w.db.pool)
        .await?;
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "alex", ALEX_CT).await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("study_not_bound")),
        "{v}"
    );
    Ok(())
}

/// Slice 43: a person retracts a study through its report. Retracting the report document the study
/// links retracts the study too: the viewer refuses it and the timeline leaves it out.
#[tokio::test]
async fn retracting_the_report_of_a_study_retracts_the_study() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let alex = w.fam.profile("alex");
    let report = {
        let mut c = w.db.pool.acquire().await?;
        let sha = "cd".repeat(32);
        ownhealth_core::documents::create_document(
            &mut c,
            &ownhealth_core::documents::NewDocument::upload(
                w.fam.household_id,
                Some(alex),
                &sha,
                "application/pdf",
                10,
            ),
        )
        .await?
        .id
    };
    sqlx::query("update imaging_study set report_document_id = $1 where study_instance_uid = $2")
        .bind(report)
        .bind(ALEX_CT)
        .execute(&w.db.pool)
        .await?;
    let req = Request::post(format!("/api/documents/{report}/retract"))
        .header(header::HOST, "health.test")
        .header(header::ORIGIN, BASE)
        .header(header::COOKIE, format!("{}={cookie}", sessions::COOKIE))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"reason": "not Alex's scan"}).to_string()))?;
    let (s, _, body) = w.call(req).await?;
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["retracted_records"]["imaging_study"].as_array().map(Vec::len),
        Some(1),
        "{v}"
    );
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("select status, status_reason from imaging_study where study_instance_uid = $1")
            .bind(ALEX_CT)
            .fetch_one(&w.db.pool)
            .await?;
    assert_eq!(status, "retracted");
    assert!(reason.is_some_and(|r| r.contains("not Alex's scan")));
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "alex", ALEX_CT).await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("study_retracted")),
        "{v}"
    );
    // Carmen's study, which links no report, stays as it was
    let carmen: String = sqlx::query_scalar("select status from imaging_study where study_instance_uid = $1")
        .bind(CARMEN_MR)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(carmen, "current");
    Ok(())
}

/// Slice 43: a study retracted with its report comes back with it. Uploading the report's bytes
/// again (`POST /api/imports`) reactivates the document, and the study it retracted is current again:
/// the viewer opens it. Without this, only SQL could undo one wrong Retract.
#[tokio::test]
async fn a_retracted_report_uploaded_again_brings_its_study_back() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let pdf = b"%PDF-1.4 synthetic report ce".to_vec();
    let report = upload_report(&w, &cookie, "alex", &pdf).await?;
    sqlx::query("update imaging_study set report_document_id = $1 where study_instance_uid = $2")
        .bind(report)
        .bind(ALEX_CT)
        .execute(&w.db.pool)
        .await?;
    let (s, v) = retract_document(&w, &cookie, report, "wrong click").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "alex", ALEX_CT).await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("study_retracted")),
        "{v}"
    );
    // a study retracted for another reason stays retracted when the document comes back
    sqlx::query("update imaging_study set status = 'retracted', status_reason = 'entered in error' where study_instance_uid = $1")
        .bind(CARMEN_MR)
        .execute(&w.db.pool)
        .await?;
    sqlx::query("update imaging_study set report_document_id = $1 where study_instance_uid = $2")
        .bind(report)
        .bind(CARMEN_MR)
        .execute(&w.db.pool)
        .await?;
    assert_eq!(upload_report(&w, &cookie, "alex", &pdf).await?, report);
    let doc: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(report)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(doc, "active");
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("select status, status_reason from imaging_study where study_instance_uid = $1")
            .bind(ALEX_CT)
            .fetch_one(&w.db.pool)
            .await?;
    assert_eq!((status.as_str(), reason), ("current", None));
    w.open(&cookie, "alex", ALEX_CT).await?;
    let carmen: String = sqlx::query_scalar("select status from imaging_study where study_instance_uid = $1")
        .bind(CARMEN_MR)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(carmen, "retracted");
    Ok(())
}

/// Slice 43: uploading a retracted report again brings back only the studies the uploader could have
/// retracted (`write` and `read:records` on the study's profile); a study on a profile they cannot
/// change stays retracted, and the upload still goes through. A report the inbox brought back (no
/// person behind it) brings no study back.
#[tokio::test]
async fn a_report_uploaded_again_brings_back_only_the_studies_the_uploader_may_change() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let pdf = b"%PDF-1.4 synthetic report d1".to_vec();
    let report = upload_report(&w, &cookie, "alex", &pdf).await?;
    // Alex is Carmen's caregiver: both studies go with the report
    sqlx::query("update imaging_study set report_document_id = $1 where study_instance_uid = any($2)")
        .bind(report)
        .bind(vec![ALEX_CT, CARMEN_MR])
        .execute(&w.db.pool)
        .await?;
    let (s, v) = retract_document(&w, &cookie, report, "wrong click").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let status = |uid: &'static str| {
        sqlx::query_scalar::<_, String>("select status from imaging_study where study_instance_uid = $1")
            .bind(uid)
            .fetch_one(&w.db.pool)
    };
    assert_eq!(status(ALEX_CT).await?, "retracted");
    assert_eq!(status(CARMEN_MR).await?, "retracted");

    // the inbox brings the same bytes back: the document returns, no study does
    {
        let mut c = w.db.pool.acquire().await?;
        let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
            .bind(report)
            .fetch_one(&mut *c)
            .await?;
        let again = ownhealth_core::documents::create_document(
            &mut c,
            &ownhealth_core::documents::NewDocument::upload(
                w.fam.household_id,
                Some(w.fam.profile("alex")),
                &sha,
                "application/pdf",
                10,
            ),
        )
        .await?;
        assert_eq!((again.id, again.reactivated), (report, true));
    }
    assert_eq!(status(ALEX_CT).await?, "retracted");
    assert_eq!(status(CARMEN_MR).await?, "retracted");

    // Alex is now only a viewer of Carmen: his upload brings his own study back, not hers
    sqlx::query("update profile_grant set role = 'viewer' where user_id = $1 and profile_id = $2")
        .bind(w.fam.user("alex"))
        .bind(w.fam.profile("carmen"))
        .execute(&w.db.pool)
        .await?;
    assert_eq!(upload_report(&w, &cookie, "alex", &pdf).await?, report);
    assert_eq!(status(ALEX_CT).await?, "current");
    assert_eq!(status(CARMEN_MR).await?, "retracted");
    // as her caregiver again, the next upload brings hers back too
    sqlx::query("update profile_grant set role = 'caregiver' where user_id = $1 and profile_id = $2")
        .bind(w.fam.user("alex"))
        .bind(w.fam.profile("carmen"))
        .execute(&w.db.pool)
        .await?;
    assert_eq!(upload_report(&w, &cookie, "alex", &pdf).await?, report);
    assert_eq!(status(CARMEN_MR).await?, "current");
    Ok(())
}

/// Slice 43: retracting a report retracts its studies, so every study's profile needs `write` and
/// `read:records` on the caller's own grant, the report's own profile too: a lab report (which needs
/// only `read:labs`) that is a study's report cannot retract the study without `read:records`.
#[tokio::test]
async fn retracting_a_lab_report_of_a_study_needs_read_records() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    // Alex is Carmen's caregiver, with labs but no records on his grant
    sqlx::query(
        "update profile_grant set categories = array['read:summary', 'read:labs'] where user_id = $1 and profile_id = $2",
    )
    .bind(w.fam.user("alex"))
    .bind(w.fam.profile("carmen"))
    .execute(&w.db.pool)
    .await?;
    let report = report_of(&w, "carmen", &"d2".repeat(32)).await?;
    sqlx::query("update document set doc_type = 'lab_report' where id = $1")
        .bind(report)
        .execute(&w.db.pool)
        .await?;
    sqlx::query("update imaging_study set report_document_id = $1 where study_instance_uid = $2")
        .bind(report)
        .bind(CARMEN_MR)
        .execute(&w.db.pool)
        .await?;
    let (s, v) = retract_document(&w, &cookie, report, "not her scan").await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("forbidden")),
        "{v}"
    );
    let carmen: String = sqlx::query_scalar("select status from imaging_study where study_instance_uid = $1")
        .bind(CARMEN_MR)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(carmen, "current");
    let doc: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(report)
        .fetch_one(&w.db.pool)
        .await?;
    assert_ne!(doc, "retracted");
    // with records on his grant, the same retraction goes through
    sqlx::query(
        "update profile_grant set categories = array['read:summary', 'read:labs', 'read:records'] \
         where user_id = $1 and profile_id = $2",
    )
    .bind(w.fam.user("alex"))
    .bind(w.fam.profile("carmen"))
    .execute(&w.db.pool)
    .await?;
    let (s, v) = retract_document(&w, &cookie, report, "not her scan").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    Ok(())
}

/// Slice 43: a restore of a backup taken before a profile's delete brings its rows back with a
/// shredded key. Its studies stay closed even when Orthanc's volume was kept: no open, and a link made
/// before passes nothing.
#[tokio::test]
async fn a_study_of_a_deleted_profile_a_restore_brought_back_stays_closed() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let cap = w.open(&cookie, "carmen", CARMEN_MR).await?; // Alex is her caregiver
    let series = dw(&cap, &format!("studies/{CARMEN_MR}/series"));
    assert_eq!(w.viewer_get(&series, None).await?.0, StatusCode::OK);
    let mut c = w.db.pool.acquire().await?;
    ownhealth_core::keys::shred(&mut c, w.fam.profile("carmen")).await?;
    drop(c);
    w.orthanc.clear();
    let (s, _, body) = w.viewer_get(&series, None).await?;
    assert_eq!((s, code(&body).as_str()), (StatusCode::FORBIDDEN, "study_closed"));
    let (s, v) = w.open_with(Auth::Cookie(&cookie), "carmen", CARMEN_MR).await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("study_closed")),
        "{v}"
    );
    assert!(w.orthanc.seen().is_empty());
    // Alex's own study, whose profile keeps its key, still opens
    w.open(&cookie, "alex", ALEX_CT).await?;
    Ok(())
}

/// `POST /api/documents/{id}/retract` as `cookie`'s user.
async fn retract_document(
    w: &World,
    cookie: &str,
    document_id: Uuid,
    reason: &str,
) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::post(format!("/api/documents/{document_id}/retract"))
        .header(header::HOST, "health.test")
        .header(header::ORIGIN, BASE)
        .header(header::COOKIE, format!("{}={cookie}", sessions::COOKIE))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "reason": reason }).to_string()))?;
    let (s, _, body) = w.call(req).await?;
    Ok((s, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

/// `POST /api/imports` of one PDF to `slug`'s profile as `cookie`'s user: its document id.
async fn upload_report(w: &World, cookie: &str, slug: &str, pdf: &[u8]) -> anyhow::Result<Uuid> {
    let boundary = "ownhealth-report-boundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"profile\"\r\n\r\n{slug}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"report.pdf\"\r\n\
         Content-Type: application/pdf\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(pdf);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let req = Request::post("/api/imports")
        .header(header::HOST, "health.test")
        .header(header::ORIGIN, BASE)
        .header(header::COOKIE, format!("{}={cookie}", sessions::COOKIE))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))?;
    let (s, _, body) = w.call(req).await?;
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    anyhow::ensure!(s == StatusCode::OK, "upload: {s} {v}");
    let id = v["items"][0]["document_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no document in {v}"))?;
    Ok(Uuid::parse_str(id)?)
}

/// A report document of `slug`'s profile with bytes `sha`.
async fn report_of(w: &World, slug: &str, sha: &str) -> anyhow::Result<Uuid> {
    let mut c = w.db.pool.acquire().await?;
    let doc = ownhealth_core::documents::NewDocument::upload(
        w.fam.household_id,
        Some(w.fam.profile(slug)),
        sha,
        "application/pdf",
        10,
    );
    Ok(ownhealth_core::documents::create_document(&mut c, &doc).await?.id)
}

/// Slice 43: a report moved to another profile (assign) leaves its study on its own profile. Its
/// retraction retracts that study too, so the caller needs write on the study's profile as well.
#[tokio::test]
async fn retracting_a_report_whose_study_is_on_a_profile_the_caller_cannot_change_is_refused() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    // the report is on Alex's profile; its study stayed on Sam's, which Alex only views
    let report = report_of(&w, "alex", &"cf".repeat(32)).await?;
    sqlx::query("update imaging_study set report_document_id = $1 where study_instance_uid = $2")
        .bind(report)
        .bind(SAM_US)
        .execute(&w.db.pool)
        .await?;
    let (s, v) = retract_document(&w, &cookie, report, "not Alex's scan").await?;
    assert_eq!(
        (s, v["detail"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("forbidden")),
        "{v}"
    );
    let sam: String = sqlx::query_scalar("select status from imaging_study where study_instance_uid = $1")
        .bind(SAM_US)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(sam, "current");
    let doc: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(report)
        .fetch_one(&w.db.pool)
        .await?;
    assert_ne!(doc, "retracted");

    // a study on a profile Alex may change (Carmen's: he is her caregiver) goes with the report, and
    // her own audit trail says so
    sqlx::query("update imaging_study set report_document_id = null where study_instance_uid = $1")
        .bind(SAM_US)
        .execute(&w.db.pool)
        .await?;
    sqlx::query("update imaging_study set report_document_id = $1 where study_instance_uid = $2")
        .bind(report)
        .bind(CARMEN_MR)
        .execute(&w.db.pool)
        .await?;
    let (s, v) = retract_document(&w, &cookie, report, "not Alex's scan").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let carmen: String = sqlx::query_scalar("select status from imaging_study where study_instance_uid = $1")
        .bind(CARMEN_MR)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(carmen, "retracted");
    let audited: i64 = sqlx::query_scalar(
        "select count(*) from audit_event where profile_id = $1 and resource_type = 'imaging_study' \
         and tool = 'POST /api/documents/{id}/retract'",
    )
    .bind(w.fam.profile("carmen"))
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!(audited, 1);
    Ok(())
}

/// Slice 43: a study keeps the status it had when its report was retracted. Uploading the report
/// again brings a provisional study back provisional, not current.
#[tokio::test]
async fn a_provisional_study_retracted_with_its_report_comes_back_provisional() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let pdf = b"%PDF-1.4 synthetic report d0".to_vec();
    let report = upload_report(&w, &cookie, "alex", &pdf).await?;
    sqlx::query(
        "update imaging_study set report_document_id = $1, status = 'provisional' where study_instance_uid = $2",
    )
    .bind(report)
    .bind(ALEX_CT)
    .execute(&w.db.pool)
    .await?;
    let (s, v) = retract_document(&w, &cookie, report, "wrong click").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let status = || {
        sqlx::query_scalar::<_, String>("select status from imaging_study where study_instance_uid = $1")
            .bind(ALEX_CT)
            .fetch_one(&w.db.pool)
    };
    assert_eq!(status().await?, "retracted");
    assert_eq!(upload_report(&w, &cookie, "alex", &pdf).await?, report);
    assert_eq!(status().await?, "provisional");
    Ok(())
}

/// Waits until a session of `pool`'s database waits on a lock.
async fn until_a_lock_wait(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    for _ in 0..400 {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await?;
        if waiting > 0 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("nothing waited on a lock")
}

/// Slice 43: an upload of a report whose retraction is in flight waits for it, as it locks the
/// report before filing it. It then finds the report retracted and brings it back with its study, as
/// a later upload does. A study never comes back while its report stays retracted.
#[tokio::test]
async fn a_report_uploaded_while_its_retraction_commits_comes_back_with_its_study() -> R {
    let w = World::new().await?;
    let cookie = w.session("alex").await?;
    let pdf = b"%PDF-1.4 synthetic report e3".to_vec();
    let report = upload_report(&w, &cookie, "alex", &pdf).await?;
    sqlx::query("update imaging_study set report_document_id = $1 where study_instance_uid = $2")
        .bind(report)
        .bind(ALEX_CT)
        .execute(&w.db.pool)
        .await?;
    // a retraction in flight, as POST /api/documents/{id}/retract does it, not committed yet
    let mut retracting = w.db.pool.begin().await?;
    ownhealth_core::review_locks::lock_document_for_retraction(&mut retracting, report).await?;
    sqlx::query("update document set status = 'retracted', status_reason = 'wrong click' where id = $1")
        .bind(report)
        .execute(&mut *retracting)
        .await?;
    sqlx::query(
        "update imaging_study set status = 'retracted', status_reason = $2, retracted_from = status \
         where report_document_id = $1",
    )
    .bind(report)
    .bind(format!(
        "{}wrong click",
        ownhealth_core::documents::RETRACTED_WITH_DOCUMENT
    ))
    .execute(&mut *retracting)
    .await?;
    let (uploaded, committed) = tokio::join!(upload_report(&w, &cookie, "alex", &pdf), async {
        until_a_lock_wait(&w.db.pool).await?;
        retracting.commit().await?;
        anyhow::Ok(())
    });
    committed?;
    assert_eq!(uploaded?, report);
    let doc: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(report)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(doc, "active", "the upload did not wait for the retraction");
    let study: String = sqlx::query_scalar("select status from imaging_study where study_instance_uid = $1")
        .bind(ALEX_CT)
        .fetch_one(&w.db.pool)
        .await?;
    assert_ne!(study, "retracted", "the report came back without its study");
    Ok(())
}

/// Slice 43: a sweeper that could not queue its sweep (the database failed for a moment) tries again
/// soon, not at the next hourly tick: after a restore, the rebuild would wait an hour.
#[tokio::test]
async fn the_imaging_sweeper_tries_again_soon_after_a_failed_enqueue() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    sqlx::query("alter table job rename to job_away")
        .execute(&db.pool)
        .await?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let sweeper =
        ownhealth::app::imaging_sweeper_every(&rt, stopped, Duration::from_secs(3600), Duration::from_millis(200));
    tokio::time::sleep(Duration::from_millis(350)).await;
    sqlx::query("alter table job_away rename to job")
        .execute(&db.pool)
        .await?;
    let mut queued = 0;
    for _ in 0..60 {
        queued = sqlx::query_scalar::<_, i64>("select count(*) from job where kind = 'imaging.sweep'")
            .fetch_one(&db.pool)
            .await?;
        if queued > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop.send(true)?;
    sweeper.await?;
    assert_eq!(queued, 1, "no sweep queued after the failed enqueue");
    Ok(())
}
