//! The cycle history leaves no trace for a caller who does not read it, on any surface. The walk is
//! built from the server itself, so a new route, tool or resource is walked without editing this file:
//! every REST route and method registered under `src/routes`, every MCP tool in the registry, every
//! MCP resource and template the server lists, and the full ZIP export.
//!
//! The caller reads records but not sensitive data on the profile, so the cycle history is not hers
//! to see. Nothing she gets may name a cycle record, source, file or proposal, the cycle tables or
//! tools, or the file's name or values; a request that names a hidden id answers exactly as one that
//! names a missing id; and every count equals the rows the same caller is shown, which are scanned.
//! All data is synthetic (`fixtures/cycle`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Context;
use axum::body::Body;
use http::{Method, Request, header};
use ownhealth_auth::sessions::{COOKIE, create_session};
use ownhealth_core::Runtime;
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
const FILE_NAME: &str = "synthetic-reach-cycle.csv";

struct App {
    _db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    family: Family,
}

struct Resp {
    status: u16,
    /// The body, the headers and, for a zip, the name and body of every file in it.
    text: String,
    json: Value,
}

async fn send(a: &App, user: Uuid, method: Method, uri: &str, body: Option<Value>) -> anyhow::Result<Resp> {
    let mut c = a.rt.pool.acquire().await?;
    let secret = create_session(&mut c, user, None, None, "passkey").await?;
    drop(c);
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
    let status = res.status().as_u16();
    let mut text = String::new();
    for (k, v) in res.headers() {
        text.push_str(&format!("{k}: {}\n", String::from_utf8_lossy(v.as_bytes())));
    }
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 26).await?;
    text.push_str(&body_text(&bytes));
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok(Resp { status, text, json })
}

/// The text of a body; a zip is opened and each of its files read.
fn body_text(bytes: &[u8]) -> String {
    if bytes.starts_with(b"PK\x03\x04")
        && let Ok(files) = ownhealth_auth::testing::unzip(bytes)
    {
        let mut out = String::new();
        for (name, body) in files {
            out.push_str(&format!("\n== {name}\n{}", body_text(&body)));
        }
        return out;
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// A token of `user` on `profiles` with every scope.
async fn token(a: &App, user: Uuid, profiles: &[Uuid]) -> anyhow::Result<String> {
    let mut c = a.rt.pool.acquire().await?;
    let tok = ownhealth_auth::tokens::create_token(
        &mut c,
        &ownhealth_auth::tokens::TokenIn {
            user_id: user,
            label: "Synthetic agent",
            profile_ids: profiles.to_vec(),
            scopes: ownhealth_core::access::all_scopes().into_iter().collect(),
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    Ok(tok.plaintext)
}

/// One MCP request; the whole JSON-RPC answer. A token's call rate is not what the walk checks, so a
/// rate-limited call is retried after the wait it names.
async fn mcp(a: &App, token: &str, method: &str, params: Value) -> anyhow::Result<Value> {
    for _ in 0..100 {
        let r = mcp_once(a, token, method, params.clone()).await?;
        if !r.to_string().contains("rate_limited") {
            return Ok(r);
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    anyhow::bail!("{method} stayed rate limited")
}

async fn mcp_once(a: &App, token: &str, method: &str, params: Value) -> anyhow::Result<Value> {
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
        .header("mcp-name", name)
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    Ok(serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))))
}

async fn tool(a: &App, token: &str, name: &str, args: Value) -> anyhow::Result<Value> {
    let r = mcp(a, token, "tools/call", json!({"name": name, "arguments": args})).await?;
    // a positive control: a tool result that is no error, never a JSON-RPC error or a refusal as text
    anyhow::ensure!(
        r["error"].is_null() && r["result"].is_object() && r["result"]["isError"] != json!(true),
        "{name}: {r}"
    );
    Ok(r)
}

/// Every REST route and its methods, read from the route modules the router is built from. Each
/// `.route(` must parse, so a route written another way fails here instead of being skipped. The
/// health log kinds share one generic router, so their routes come from the kind registry.
fn rest_routes() -> Vec<(String, Method)> {
    fn walk(dir: &Path, out: &mut Vec<String>) {
        for entry in dir.read_dir().expect("route source directory") {
            let path = entry.expect("route source entry").path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.file_name().is_some_and(|n| n == "health_log.rs") {
                let source = std::fs::read_to_string(path).expect("route source");
                assert_eq!(
                    source.matches(".route(").count(),
                    4,
                    "the health log router changed: list its routes below"
                );
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(std::fs::read_to_string(path).expect("route source"));
            }
        }
    }
    let mut sources = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src/routes"), &mut sources);
    let route = regex::Regex::new(r#"\.route\(\s*"([^"]+)"\s*,\s*((?:[^()]|\((?:[^()]|\([^()]*\))*\))*)\)"#)
        .expect("route pattern");
    let method = regex::Regex::new(r"\b(get|post|put|patch|delete|any)\s*\(").expect("method pattern");
    let mut out = BTreeSet::new();
    let (mut calls, mut parsed) = (0, 0);
    for source in &sources {
        calls += source.matches(".route(").count();
        for m in route.captures_iter(source) {
            parsed += 1;
            let methods: Vec<_> = method.captures_iter(&m[2]).map(|x| x[1].to_uppercase()).collect();
            assert!(!methods.is_empty(), "no method on route {}", &m[1]);
            for verb in methods {
                // a route for any method (the proxy) is walked as a read and as a write
                let verbs = if verb == "ANY" {
                    vec!["GET".to_string(), "POST".to_string()]
                } else {
                    vec![verb]
                };
                for verb in verbs {
                    out.insert((m[1].to_string(), verb));
                }
            }
        }
    }
    assert_eq!(calls, parsed, "every .route( call parses");
    for spec in ownhealth_core::health_log::KINDS {
        let base = format!("/profiles/{{p}}/{}", spec.path);
        for (path, verb) in [
            (base.clone(), "GET"),
            (base.clone(), "POST"),
            (format!("{base}/{{log_id}}"), "GET"),
            (format!("{base}/{{log_id}}/correct"), "POST"),
            (format!("{base}/{{log_id}}/retract"), "POST"),
        ] {
            out.insert((path, verb.to_string()));
        }
    }
    assert!(out.len() > 150, "the walk found the routes ({})", out.len());
    out.into_iter()
        .map(|(path, verb)| (path, Method::from_bytes(verb.as_bytes()).expect("method")))
        .collect()
}

/// What the walk knows about the profile's cycle history.
struct Seeded {
    /// Every id of the cycle history, from the tables themselves.
    ids: BTreeSet<String>,
    /// Ids a request can name, per kind: each is probed against a missing id of the same shape.
    probes: BTreeMap<&'static str, Vec<String>>,
    /// Words that name the cycle history: tables, tools, the file's name and values.
    words: Vec<String>,
}

impl Seeded {
    /// The markers `text` holds, leaving out the ids the request itself named and, for a catalogue
    /// (the tool list, the schemas), the names of tables and tools.
    fn leaks(&self, text: &str, named: &[String], catalogue: bool) -> Vec<String> {
        let mut found: Vec<String> = self
            .ids
            .iter()
            .filter(|id| !named.contains(id) && text.contains(id.as_str()))
            .cloned()
            .collect();
        if !catalogue {
            found.extend(self.words.iter().filter(|w| text.contains(w.as_str())).cloned());
        }
        found
    }
}

/// A missing id of the same shape as `id`.
fn missing_like(id: &str) -> String {
    if Uuid::parse_str(id).is_ok() {
        Uuid::new_v4().to_string()
    } else {
        format!("src_{}", &Uuid::new_v4().simple().to_string()[..8])
    }
}

/// `text` with each of `ids` replaced by one placeholder, for comparing two answers.
fn masked(text: &str, ids: &[String]) -> String {
    ids.iter()
        .fold(text.to_string(), |t, id| t.replace(id.as_str(), "<id>"))
}

async fn cycle_ids(a: &App, profile: Uuid) -> anyhow::Result<BTreeSet<String>> {
    // Written out here, not taken from the server: this list is what the cycle history is.
    let ids: Vec<String> = sqlx::query_scalar(
        "select id::text from cycle_entry where profile_id = $1 union select src_id from cycle_entry where profile_id = $1 \
         union select id::text from cycle_interval where profile_id = $1 \
         union select src_id from cycle_interval where profile_id = $1 \
         union select id::text from cycle_source_link where profile_id = $1 \
         union select src_id from cycle_source_link where profile_id = $1 \
         union select id::text from document where profile_id = $1 and doc_type = 'cycle' \
         union select s.id from src s join document d on d.id = s.document_id \
           where s.profile_id = $1 and d.doc_type = 'cycle' \
         union select id::text from review_item where profile_id = $1 \
           and payload #>> '{draft,record_kind}' like 'cycle\\_%' \
         union select s.id from src s join review_item r on s.import_ref = 'proposal#' || r.id::text \
           where s.profile_id = $1 and r.payload #>> '{draft,record_kind}' like 'cycle\\_%'",
    )
    .bind(profile)
    .fetch_all(&a.rt.pool)
    .await?;
    Ok(ids.into_iter().collect())
}

/// Lucía's cycle history, written and read the ways the server has: a CSV import, a logged day, a
/// stored period, an agent that reads them (tools, a source, a source resource) and then files a
/// plain note, a proposed cycle change, and a note that cites a cycle source.
async fn seed(a: &App) -> anyhow::Result<Seeded> {
    let alex = a.family.user("alex");
    let lucia = a.family.profile("lucia");
    let r = send(
        a,
        alex,
        Method::POST,
        "/profiles/lucia/cycle/import/preview",
        Some(json!({"csv": TRACKER, "filename": FILE_NAME})),
    )
    .await?;
    anyhow::ensure!(r.status == 200, "{}", r.text);
    let r = send(
        a,
        alex,
        Method::POST,
        "/profiles/lucia/cycle/import",
        Some(json!({"csv": TRACKER, "filename": FILE_NAME, "fingerprint": r.json["fingerprint"]})),
    )
    .await?;
    anyhow::ensure!(r.status == 201, "{}", r.text);
    let doc = r.json["document_id"].as_str().context("document")?.to_string();
    let r = send(
        a,
        alex,
        Method::POST,
        "/profiles/lucia/cycle",
        Some(json!({"date": "2026-11-20", "flow": "medium", "note": "Synthetic reach diary"})),
    )
    .await?;
    anyhow::ensure!(r.status == 201, "{}", r.text);
    let entry = r.json["id"].as_str().context("entry")?.to_string();
    let r = send(
        a,
        alex,
        Method::POST,
        "/profiles/lucia/cycle/intervals",
        Some(json!({"start_on": "2026-10-01", "end_on": "2026-10-05"})),
    )
    .await?;
    anyhow::ensure!(r.status == 201, "{}", r.text);
    let interval = r.json["id"].as_str().context("interval")?.to_string();
    let (entry_src, file_src): (String, String) = sqlx::query_as(
        "select (select src_id from cycle_entry where id = $1::uuid), \
         (select s.id from src s where s.document_id = $2::uuid order by s.id limit 1)",
    )
    .bind(&entry)
    .bind(&doc)
    .fetch_one(&a.rt.pool)
    .await?;

    let agent = token(a, alex, &[lucia]).await?;
    tool(a, &agent, "list_cycle_entries", json!({"profile": "lucia"})).await?;
    tool(a, &agent, "get_cycle_history", json!({"profile": "lucia"})).await?;
    tool(a, &agent, "get_source", json!({"src_id": entry_src})).await?;
    tool(a, &agent, "get_source", json!({"src_id": file_src})).await?;
    let r = mcp(
        a,
        &agent,
        "resources/read",
        json!({"uri": format!("ownhealth://source/{entry_src}")}),
    )
    .await?;
    anyhow::ensure!(r.get("result").is_some(), "{r}");
    // a plain note: its agent read the cycle history in the hour before
    let plain = tool(
        a,
        &agent,
        "propose",
        json!({"profile": "lucia", "kind": "note", "payload": {"text": "Synthetic plain note"}}),
    )
    .await?;
    // a note that cites a cycle source, and a proposed cycle change
    tool(
        a,
        &agent,
        "propose",
        json!({"profile": "lucia", "kind": "note", "payload": {"text": "Synthetic cited note"},
               "based_on": [entry_src]}),
    )
    .await?;
    tool(
        a,
        &agent,
        "propose_change",
        json!({"profile": "lucia", "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "add",
               "reason": "Synthetic proposal", "fields": {"date": "2026-10-09", "flow": "light"}}),
    )
    .await?;
    let (plain_item, cited_item, change_item): (String, String, String) = sqlx::query_as(
        "select (select id::text from review_item where payload #>> '{payload,text}' = 'Synthetic plain note'), \
         (select id::text from review_item where payload #>> '{payload,text}' = 'Synthetic cited note'), \
         (select id::text from review_item where payload #>> '{draft,record_kind}' = 'cycle_entry')",
    )
    .fetch_one(&a.rt.pool)
    .await?;
    let context: (Option<Vec<Uuid>>, Option<Vec<String>>) =
        sqlx::query_as("select context_documents, context_src_ids from review_item where id = $1::uuid")
            .bind(&plain_item)
            .fetch_one(&a.rt.pool)
            .await?;
    // the plain note carries what its agent read: the file and the logged day's source
    anyhow::ensure!(
        context.0.iter().flatten().any(|d| d.to_string() == doc) && context.1.iter().flatten().any(|s| *s == entry_src),
        "the plain note's context: {context:?} ({plain})"
    );

    let ids = cycle_ids(a, lucia).await?;
    for id in [&doc, &entry, &interval, &entry_src, &file_src, &change_item] {
        anyhow::ensure!(ids.contains(id), "{id} is an id of the history");
    }
    let mut probes = BTreeMap::new();
    probes.insert("document", vec![doc.clone()]);
    probes.insert("entry", vec![entry.clone()]);
    probes.insert("interval", vec![interval]);
    probes.insert("src", vec![entry_src, file_src]);
    probes.insert("item", vec![change_item, cited_item]);
    let words = [
        "synthetic-reach-cycle",
        "long walk",
        "d-0901",
        "p-0901",
        "Synthetic reach diary",
        "Synthetic cited note",
        "Synthetic proposal",
        "cycle_entry",
        "cycle_interval",
        "cycle_source_link",
        "list_cycle_entries",
        "get_cycle_history",
        "cycle_import",
        "record_kind=cycle",
        "\"cycle\"",
    ]
    .iter()
    .map(|w| (*w).to_string())
    .collect();
    Ok(Seeded { ids, probes, words })
}

/// Sam keeps his guardian role on Lucía with every scope but read:sensitive; Robin views her records.
async fn records_only(a: &App, robin: Uuid) -> R {
    let mut c = a.rt.pool.acquire().await?;
    let all: ownhealth_core::access::Scopes = ownhealth_core::access::all_scopes()
        .into_iter()
        .filter(|s| s != "read:sensitive")
        .collect();
    let lucia = a.family.profile("lucia");
    ownhealth_core::access::set_grant(&mut c, a.family.user("sam"), lucia, "guardian", Some(&all), None, None).await?;
    let records = ownhealth_core::access::scope_set(["read:records", "read:summary"]);
    ownhealth_core::access::set_grant(&mut c, robin, lucia, "viewer", Some(&records), None, None).await?;
    Ok(())
}

/// A REST path for `route`, its placeholders filled; the cycle ids it names.
fn fill(route: &str, probe: Option<(&str, &str)>) -> String {
    let re = regex::Regex::new(r"\{\*?([a-z_]+)\}").expect("placeholder");
    re.replace_all(route, |c: &regex::Captures| {
        let name = &c[1];
        if let Some((kind, id)) = probe
            && kind_of(name) == Some(kind)
        {
            return id.to_string();
        }
        match name {
            "p" => "lucia".to_string(),
            "file" | "ticket" | "code" | "kind" | "metric" | "key" | "item_key" | "uid" | "user" | "credential_id" => {
                "unavailable".to_string()
            }
            "page" => "1.png".to_string(),
            "page_no" => "1".to_string(),
            _ => Uuid::nil().to_string(),
        }
    })
    .into_owned()
}

/// The kind of cycle id a path placeholder takes.
fn kind_of(placeholder: &str) -> Option<&'static str> {
    match placeholder {
        "document_id" | "doc" => Some("document"),
        "entry_id" => Some("entry"),
        "interval_id" => Some("interval"),
        "src_id" => Some("src"),
        "item_id" => Some("item"),
        _ => None,
    }
}

fn kinds_in(route: &str) -> Vec<&'static str> {
    let re = regex::Regex::new(r"\{\*?([a-z_]+)\}").expect("placeholder");
    re.captures_iter(route).filter_map(|c| kind_of(&c[1])).collect()
}

#[derive(Default)]
struct Findings(Vec<String>);

impl Findings {
    fn add(&mut self, what: String) {
        self.0.push(what);
    }
}

/// A body each cycle write route accepts, so its probe passes JSON extraction and reaches the
/// access checks the oracle compares; None sends `{}` (or nothing on a read).
fn probe_body(route: &str) -> Option<Value> {
    let reason = "Synthetic probe reason";
    if route.ends_with("/cycle/intervals/{interval_id}/correct") {
        Some(json!({"start_on": "2026-01-05", "end_on": "2026-01-07", "reason": reason}))
    } else if route.ends_with("/cycle/{entry_id}/correct") {
        Some(
            json!({"date": "2026-01-05", "flow": "light", "pain": null, "symptoms": [], "note": null, "reason": reason}),
        )
    } else if route.ends_with("/cycle/intervals/{interval_id}/retract") || route.ends_with("/cycle/{entry_id}/retract")
    {
        Some(json!({"reason": reason}))
    } else {
        None
    }
}

/// Whether an answer is the JSON extractor's own refusal: the request never reached the route.
fn extraction_refused(r: &Resp) -> bool {
    r.text.contains("Failed to deserialize") || r.text.contains("Failed to parse the request body")
}

/// One request and its oracle twin: no marker in the answer, and the same answer for a missing id.
async fn probe_rest(
    a: &App,
    s: &Seeded,
    user: Uuid,
    method: &Method,
    route: &str,
    query: &str,
    found: &mut Findings,
) -> R {
    let valid = probe_body(route);
    let checked = valid.is_some();
    let body = (method != Method::GET && method != Method::DELETE).then(|| valid.unwrap_or_else(|| json!({})));
    let plain = fill(route, None);
    let r = send(a, user, method.clone(), &format!("{plain}{query}"), body.clone()).await?;
    let leaks = s.leaks(&r.text, &[], false);
    if !leaks.is_empty() {
        found.add(format!("{method} {plain}{query}: {} shows {leaks:?}", r.status));
    }
    for kind in kinds_in(route) {
        for id in &s.probes[kind] {
            let hidden = fill(route, Some((kind, id)));
            let other = missing_like(id);
            let missing = fill(route, Some((kind, &other)));
            let h = send(a, user, method.clone(), &format!("{hidden}{query}"), body.clone()).await?;
            let m = send(a, user, method.clone(), &format!("{missing}{query}"), body.clone()).await?;
            if checked && (extraction_refused(&h) || extraction_refused(&m)) {
                found.add(format!(
                    "{method} {route}: the probe body never reached the route: {} {} / {} {}",
                    h.status,
                    tail(&h.text),
                    m.status,
                    tail(&m.text)
                ));
                continue;
            }
            let leaks = s.leaks(&h.text, std::slice::from_ref(id), false);
            if !leaks.is_empty() {
                found.add(format!("{method} {hidden}: {} shows {leaks:?}", h.status));
            }
            let (hb, mb) = (masked(&h.text, std::slice::from_ref(id)), masked(&m.text, &[other]));
            if h.status != m.status || strip_volatile(&hb) != strip_volatile(&mb) {
                found.add(format!(
                    "{method} {route} with a hidden {kind}: {} {} / with a missing one: {} {}",
                    h.status,
                    tail(&h.text),
                    m.status,
                    tail(&m.text)
                ));
            }
        }
    }
    if route == "/review/bulk-accept" && *method == Method::POST {
        for id in &s.probes["document"] {
            let other = missing_like(id);
            let h = send(
                a,
                user,
                method.clone(),
                &format!("{plain}{query}"),
                Some(json!({"document_id": id})),
            )
            .await?;
            let m = send(
                a,
                user,
                method.clone(),
                &format!("{plain}{query}"),
                Some(json!({"document_id": other})),
            )
            .await?;
            if extraction_refused(&h)
                || extraction_refused(&m)
                || h.status == http::StatusCode::UNPROCESSABLE_ENTITY
                || m.status == http::StatusCode::UNPROCESSABLE_ENTITY
            {
                found.add(format!(
                    "{method} {route}: the probe body never reached visibility check: {} {} / {} {}",
                    h.status,
                    tail(&h.text),
                    m.status,
                    tail(&m.text)
                ));
                continue;
            }
            let leaks = s.leaks(&h.text, std::slice::from_ref(id), false);
            if !leaks.is_empty() {
                found.add(format!("{method} {route} body({id}): {} shows {leaks:?}", h.status));
            }
            let (hb, mb) = (masked(&h.text, std::slice::from_ref(id)), masked(&m.text, &[other]));
            if h.status != m.status || strip_volatile(&hb) != strip_volatile(&mb) {
                found.add(format!(
                    "{method} {route} with a hidden document_id: {} {} / with a missing one: {} {}",
                    h.status,
                    tail(&h.text),
                    m.status,
                    tail(&m.text)
                ));
            }
        }
    }
    Ok(())
}

/// Headers that differ between any two answers (a date, a request id) are not part of the oracle.
fn strip_volatile(text: &str) -> String {
    text.lines()
        .filter(|l| !l.starts_with("date:") && !l.starts_with("x-request-id:") && !l.starts_with("set-cookie:"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn tail(text: &str) -> &str {
    text.rsplit('\n').next().unwrap_or_default()
}

/// Arguments for `spec` from its input schema: the profile, a hidden id where it takes one, and a
/// value of the right type for every other required field.
fn tool_args(schema: &Value, id: Option<(&str, &str)>) -> Value {
    let mut args = serde_json::Map::new();
    let props = schema["properties"].as_object().cloned().unwrap_or_default();
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for (name, prop) in &props {
        let kind = tool_kind(name);
        let value = match (name.as_str(), kind, id) {
            ("profile", _, _) => json!("lucia"),
            (_, Some(k), Some((want, v))) if k == want => {
                if prop["type"] == "array" {
                    json!([v])
                } else if prop["type"] == "object" {
                    // A change's target names the record and the version it was read at.
                    json!({"id": v, "version": v})
                } else {
                    json!(v)
                }
            }
            // A probe of a target is about a cycle record and asks to retract it, so the call
            // passes the schema and reaches the cycle domain's target lookup.
            ("record_kind", _, Some(_))
                if prop["enum"]
                    .as_array()
                    .is_some_and(|e| e.contains(&json!("cycle_entry"))) =>
            {
                json!("cycle_entry")
            }
            ("op", _, Some(("entry", _))) if props.contains_key("target") => json!("retract"),
            ("reason", _, Some(("entry", _))) if props.contains_key("target") => json!("synthetic check"),
            ("request_id", _, _) => json!(Uuid::new_v4()),
            _ if !required.contains(&name.as_str()) => continue,
            _ => example(prop),
        };
        args.insert(name.clone(), value);
    }
    Value::Object(args)
}

fn tool_kind(arg: &str) -> Option<&'static str> {
    match arg {
        "src_id" | "based_on" => Some("src"),
        "doc_id" | "document_id" => Some("document"),
        "id" | "target" => Some("entry"),
        _ => None,
    }
}

fn example(prop: &Value) -> Value {
    if let Some(first) = prop["enum"].as_array().and_then(|e| e.first()) {
        return first.clone();
    }
    match prop["type"].as_str() {
        Some("integer" | "number") => json!(1),
        Some("boolean") => json!(false),
        Some("array") => json!([]),
        Some("object") => json!({}),
        _ if prop["format"] == "date" => json!("2026-09-01"),
        _ => json!("2026-09-01"),
    }
}

/// Every list the MCP server gives a token, and every tool and resource it can call.
async fn walk_mcp(a: &App, s: &Seeded, token: &str, found: &mut Findings) -> R {
    for method in [
        "tools/list",
        "resources/list",
        "resources/templates/list",
        "prompts/list",
    ] {
        let r = mcp(a, token, method, json!({})).await?;
        let leaks = s.leaks(&r.to_string(), &[], true);
        if !leaks.is_empty() {
            found.add(format!("MCP {method} shows {leaks:?}"));
        }
        // The word scan is off for the catalogue (other tools' descriptions name cycle words on
        // purpose), so the cycle tools' own names are checked here.
        if method == "tools/list" {
            let Some(tools) = r["result"]["tools"].as_array() else {
                found.add(format!("MCP tools/list failed or omitted result.tools: {r}"));
                continue;
            };
            if tools.is_empty() {
                found.add(format!("MCP tools/list returned an empty catalogue: {r}"));
                continue;
            }
            if !tools.iter().any(|t| t["name"].as_str() == Some("get_source")) {
                found.add(format!("MCP tools/list omitted ordinary visible tool get_source: {r}"));
            }
            for tool in tools {
                let name = tool["name"].as_str().unwrap_or_default();
                if [
                    ownhealth_mcp::tools::cycle::LIST_SPEC.name,
                    ownhealth_mcp::tools::cycle::HISTORY_SPEC.name,
                ]
                .contains(&name)
                {
                    found.add(format!("MCP tools/list offers {name}"));
                }
            }
        }
    }
    for spec in ownhealth_mcp::tools::REGISTRY {
        let schema = (spec.input_schema)();
        let r = tool_call(a, token, spec.name, tool_args(&schema, None)).await?;
        let leaks = s.leaks(&r, &[], false);
        if !leaks.is_empty() {
            found.add(format!("MCP {}: shows {leaks:?}: {r}", spec.name));
        }
        let takes: BTreeSet<&str> = schema["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, _)| tool_kind(k))
            .collect();
        for kind in takes {
            for id in &s.probes[kind] {
                let other = missing_like(id);
                let h = tool_call(a, token, spec.name, tool_args(&schema, Some((kind, id)))).await?;
                let m = tool_call(a, token, spec.name, tool_args(&schema, Some((kind, &other)))).await?;
                let leaks = s.leaks(&h, std::slice::from_ref(id), false);
                if !leaks.is_empty() {
                    found.add(format!("MCP {} with a hidden {kind}: shows {leaks:?}", spec.name));
                }
                // A probe that stops at the input schema compares two equal refusals and proves
                // nothing: a change aimed at a hidden entry must pass the schema and reach the
                // cycle domain.
                if spec.name == "propose_change" && kind == "entry" && h.contains(BAD_INPUT) {
                    found.add(format!(
                        "MCP propose_change stopped at its schema for a hidden entry: {h}"
                    ));
                }
                if mcp_shape(&masked(&h, std::slice::from_ref(id))) != mcp_shape(&masked(&m, &[other])) {
                    found.add(format!(
                        "MCP {} with a hidden {kind}: {h} / with a missing one: {m}",
                        spec.name
                    ));
                }
            }
        }
    }
    let list = mcp(a, token, "resources/list", json!({})).await?;
    let templates = mcp(a, token, "resources/templates/list", json!({})).await?;
    let mut uris: Vec<String> = list["result"]["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["uri"].as_str().map(str::to_string))
        .collect();
    for t in templates["result"]["resourceTemplates"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(t) = t["uriTemplate"].as_str() else { continue };
        if t.contains("{src_id}") {
            for id in &s.probes["src"] {
                let other = missing_like(id);
                let h = mcp(a, token, "resources/read", json!({"uri": t.replace("{src_id}", id)})).await?;
                let m = mcp(
                    a,
                    token,
                    "resources/read",
                    json!({"uri": t.replace("{src_id}", &other)}),
                )
                .await?;
                let leaks = s.leaks(&h.to_string(), std::slice::from_ref(id), false);
                if !leaks.is_empty() {
                    found.add(format!("MCP read {t} with a hidden src: shows {leaks:?}"));
                }
                if masked(&h.to_string(), std::slice::from_ref(id)) != masked(&m.to_string(), &[other]) {
                    found.add(format!("MCP read {t}: {h} / with a missing src: {m}"));
                }
            }
        } else {
            uris.push(t.replace("{id}", "lucia").replace("{version}", "unavailable"));
        }
    }
    anyhow::ensure!(
        uris.iter().any(|u| u.ends_with("/access-log")),
        "the walk reads the access log: {uris:?}"
    );
    for uri in uris {
        let r = mcp(a, token, "resources/read", json!({"uri": uri})).await?;
        let leaks = s.leaks(&r.to_string(), &[], false);
        if !leaks.is_empty() {
            found.add(format!("MCP read {uri}: shows {leaks:?}"));
        }
    }
    Ok(())
}

async fn tool_call(a: &App, token: &str, name: &str, args: Value) -> anyhow::Result<String> {
    Ok(mcp(a, token, "tools/call", json!({"name": name, "arguments": args}))
        .await?
        .to_string())
}

const BAD_INPUT: &str = ownhealth_mcp::v2_contract::BAD_INPUT;

/// An MCP answer without what differs between any two calls: request ids and times.
fn mcp_shape(text: &str) -> String {
    let uuid = regex::Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").expect("uuid");
    let time = regex::Regex::new(r"\d{4}-\d{2}-\d{2}T[0-9:.]+Z").expect("time");
    time.replace_all(&uuid.replace_all(text, "<uuid>"), "<time>")
        .into_owned()
}

/// Every count the caller gets equals the rows the same caller is shown (which the walk scans).
async fn counts_match_rows(a: &App, sam: Uuid, found: &mut Findings) -> R {
    let r = send(a, sam, Method::GET, "/review?profile=lucia&limit=500", None).await?;
    let items = r.json["items"].as_array().cloned().unwrap_or_default();
    if r.json["open"] != json!(items.len()) {
        found.add(format!(
            "/review counts {} open and lists {}",
            r.json["open"],
            items.len()
        ));
    }
    let mut by_kind: BTreeMap<String, u64> = BTreeMap::new();
    for i in &items {
        *by_kind
            .entry(i["kind"].as_str().unwrap_or_default().into())
            .or_default() += 1;
    }
    let counted: BTreeMap<String, u64> = r.json["open_by_kind"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.as_u64().unwrap_or_default()))
        .collect();
    if counted != by_kind {
        found.add(format!("/review open_by_kind {counted:?} lists {by_kind:?}"));
    }
    let mut rows = 0u64;
    let mut before = String::new();
    loop {
        let r = send(
            a,
            sam,
            Method::GET,
            &format!("/audit?profile=lucia&limit=500{before}"),
            None,
        )
        .await?;
        // a refused page would read as zero rows and match a refused count: both must answer
        anyhow::ensure!(
            r.status == 200 && r.json["items"].is_array(),
            "/audit answered {} {}",
            r.status,
            r.text
        );
        rows += r.json["items"].as_array().map_or(0, Vec::len) as u64;
        match r.json["next_before"].as_i64() {
            Some(id) => before = format!("&before={id}"),
            None => break,
        }
    }
    let r = send(a, sam, Method::GET, "/audit/who?profile=lucia", None).await?;
    anyhow::ensure!(
        r.status == 200 && r.json["items"].is_array(),
        "/audit/who answered {} {}",
        r.status,
        r.text
    );
    let events: u64 = r.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| i["events"].as_u64().unwrap_or_default())
        .sum();
    if events != rows {
        found.add(format!("/audit/who counts {events} events and /audit lists {rows}"));
    }
    Ok(())
}

async fn zip_text(a: &App, user: Uuid) -> anyhow::Result<(String, Value)> {
    let r = send(
        a,
        user,
        Method::POST,
        "/profiles/lucia/export",
        Some(json!({"fmt": "zip"})),
    )
    .await?;
    anyhow::ensure!(r.status == 200, "{}", r.text);
    let manifest = r
        .text
        .split("\n== ")
        .find_map(|f| f.strip_prefix("export-manifest.json\n"))
        .and_then(|m| serde_json::from_str(m).ok())
        .unwrap_or(Value::Null);
    Ok((r.text, manifest))
}

#[tokio::test]
async fn a_caller_who_does_not_read_the_cycle_history_finds_no_trace_of_it_anywhere() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?;
    let robin = ownhealth_core::access::create_user(&mut c, family.household_id, "Robin Rivera", "en", None).await?;
    drop(c);
    let a = App {
        _db: db,
        _dir: dir,
        rt,
        family,
    };
    let sam = a.family.user("sam");
    let s = seed(&a).await?;

    // Positive control: to a guardian who reads the history, the same surfaces show the agent's
    // source reads, the ids the plain note's agent read, and the cycle tables, so the scan can fail.
    let audit = send(&a, sam, Method::GET, "/audit?profile=lucia&limit=500", None).await?;
    let review = send(&a, sam, Method::GET, "/review?profile=lucia", None).await?;
    let (zip, _) = zip_text(&a, sam).await?;
    for (what, text, marker) in [
        ("the source read in the log", &audit.text, &s.probes["src"][0]),
        (
            "the file the plain note's agent read",
            &review.text,
            &s.probes["document"][0],
        ),
        ("the logged day in the archive", &zip, &s.probes["entry"][0]),
    ] {
        assert!(text.contains(marker.as_str()), "a cycle reader sees {what}");
    }

    records_only(&a, robin).await?;
    let mut found = Findings::default();
    let sam_token = token(&a, sam, &[a.family.profile("lucia")]).await?;
    walk_mcp(&a, &s, &sam_token, &mut found).await?;

    let routes = rest_routes();
    for (route, method) in routes.iter().filter(|(_, m)| m == Method::GET) {
        let query = if route.contains("{p}") { "" } else { "?profile=lucia" };
        probe_rest(&a, &s, sam, method, route, "", &mut found).await?;
        if !query.is_empty() {
            probe_rest(&a, &s, sam, method, route, query, &mut found).await?;
        }
    }
    counts_match_rows(&a, sam, &mut found).await?;
    let (zip, manifest) = zip_text(&a, sam).await?;
    let leaks = s.leaks(&zip, &[], false);
    if !leaks.is_empty() {
        found.add(format!("the archive shows {leaks:?}"));
    }
    for file in manifest["files"].as_array().into_iter().flatten() {
        let path = file["path"].as_str().unwrap_or_default();
        let key = path.trim_end_matches(".ndjson").trim_start_matches("fhir/");
        if let Some(n) = manifest["counts"].get(key)
            && file["lines"] != *n
        {
            found.add(format!(
                "the archive counts {n} {key} and holds {} lines",
                file["lines"]
            ));
        }
    }
    anyhow::ensure!(
        manifest["counts"].as_object().is_some_and(|c| !c.is_empty()),
        "{manifest}"
    );

    // Writes last: each answers as for a missing id and shows nothing; the roles are put back after
    // each, so a write that changed a grant cannot hide the next answer.
    for (route, method) in routes.iter().filter(|(_, m)| m != Method::GET) {
        probe_rest(&a, &s, sam, method, route, "", &mut found).await?;
        records_only(&a, robin).await?;
    }
    // Moving the file: a viewer without import, and a guardian naming a profile that does not exist,
    // get what a missing document gets.
    let doc = s.probes["document"][0].clone();
    for (user, body) in [
        (robin, json!({"profile": "lucia"})),
        (sam, json!({"profile": "nobody-here"})),
    ] {
        let other = Uuid::new_v4().to_string();
        let h = send(
            &a,
            user,
            Method::POST,
            &format!("/documents/{doc}/assign"),
            Some(body.clone()),
        )
        .await?;
        let m = send(
            &a,
            user,
            Method::POST,
            &format!("/documents/{other}/assign"),
            Some(body),
        )
        .await?;
        if h.status != m.status || h.json != m.json {
            found.add(format!(
                "moving the hidden file: {} {} / a missing one: {} {}",
                h.status, h.json, m.status, m.json
            ));
        }
    }
    // A second pass over the log and the queue: the walk's own requests are in it now.
    for path in [
        "/audit?profile=lucia&limit=500",
        "/audit/who?profile=lucia",
        "/review?profile=lucia",
        "/mcp/session-report",
    ] {
        let r = send(&a, sam, Method::GET, path, None).await?;
        let leaks = s.leaks(&r.text, &[], false);
        if !leaks.is_empty() {
            found.add(format!("GET {path} after the walk shows {leaks:?}"));
        }
    }
    counts_match_rows(&a, sam, &mut found).await?;
    let (zip, _) = zip_text(&a, sam).await?;
    let leaks = s.leaks(&zip, &[], false);
    if !leaks.is_empty() {
        found.add(format!("the archive after the walk shows {leaks:?}"));
    }
    assert!(
        found.0.is_empty(),
        "{} traces of the cycle history:\n{}",
        found.0.len(),
        found.0.join("\n")
    );
    Ok(())
}

/// Only the cycle reach reads the audit log to show it: any other query that reads `audit_event`
/// is one of the uses listed here, each with why it shows no row.
#[test]
fn only_the_cycle_reach_reads_the_audit_log_to_show_it() {
    const ALLOWED: &[(&str, &str)] = &[
        (
            "ownhealth-core/src/audit.rs",
            "the writer, the hash chain and its tests",
        ),
        ("ownhealth-core/src/cycle_reach.rs", "the one reader"),
        (
            "ownhealth-mcp/src/context.rs",
            "records what a token read; readers filter it (cycle_reach::review_item)",
        ),
        (
            "ownhealth-mcp/src/tools/page.rs",
            "counts a token's own page reads for its limit",
        ),
        (
            "ownhealth-api/src/routes/ics.rs",
            "counts a feed's own exports for its limit",
        ),
        (
            "ownhealth-api/src/routes/imaging_proxy.rs",
            "checks the caller opened a study",
        ),
        (
            "ownhealth-api/src/routes/devices.rs",
            "a test of the route's own audit row",
        ),
        (
            "ownhealth-api/src/routes/summary_check.rs",
            "the sources of the caller's own print; the answer is one yes or no",
        ),
        (
            "ownhealth-auth/src/household.rs",
            "grant_change rows of the caller's own profiles",
        ),
    ];
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let reads = regex::Regex::new(r"(?i)\b(from|join)\s+(only\s+)?(public\.)?audit_event\b").expect("pattern");
    let mut readers = Vec::new();
    let mut stack = vec![crates.clone()];
    while let Some(dir) = stack.pop() {
        for entry in dir.read_dir().expect("crate directory") {
            let path = entry.expect("entry").path();
            let rel = path
                .strip_prefix(&crates)
                .expect("relative")
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                if !rel.ends_with("/tests") && !rel.contains("target") {
                    stack.push(path);
                }
            } else if rel.contains("/src/")
                && rel.ends_with(".rs")
                && reads.is_match(&std::fs::read_to_string(&path).expect("source"))
                && !ALLOWED.iter().any(|(file, _)| *file == rel)
            {
                readers.push(rel);
            }
        }
    }
    assert!(
        readers.is_empty(),
        "these read audit_event without cycle_reach::audit_rows_sql: {readers:?}"
    );
}

async fn bare_app() -> anyhow::Result<App> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let family = create_rivera_family(&mut c, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?;
    drop(c);
    Ok(App {
        _db: db,
        _dir: dir,
        rt,
        family,
    })
}

/// Take read:sensitive from `user`'s guardian grant on Lucía, keeping every other scope.
async fn without_sensitive(a: &App, user: Uuid) -> R {
    let mut c = a.rt.pool.acquire().await?;
    let all: ownhealth_core::access::Scopes = ownhealth_core::access::all_scopes()
        .into_iter()
        .filter(|s| s != "read:sensitive")
        .collect();
    ownhealth_core::access::set_grant(
        &mut c,
        user,
        a.family.profile("lucia"),
        "guardian",
        Some(&all),
        None,
        None,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn cr3_a_records_only_household_owner_sees_no_cycle_call_in_the_session_report() -> R {
    let a = bare_app().await?;
    let alex = a.family.user("alex");
    sqlx::query(
        "insert into household_setting (household_id, key, value) values ($1, $2, 'true'::jsonb) \
         on conflict (household_id, key) do update set value = 'true'::jsonb",
    )
    .bind(a.family.household_id)
    .bind(ownhealth_mcp::tools::SESSION_REPORT_SETTING)
    .execute(&a.rt.pool)
    .await?;
    let tok = token(&a, alex, &[a.family.profile("lucia")]).await?;
    tool(&a, &tok, "list_profiles", json!({})).await?;
    tool(&a, &tok, "list_cycle_entries", json!({"profile": "lucia"})).await?;
    let tools_in = |r: &Resp| -> Vec<String> {
        r.json["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|s| s["tools"].as_array().cloned().unwrap_or_default())
            .filter_map(|t| t["tool"].as_str().map(str::to_string))
            .collect()
    };
    // control: while Alex reads the history, the report shows both calls
    let r = send(&a, alex, Method::GET, "/mcp/session-report", None).await?;
    anyhow::ensure!(r.status == 200 && r.json["enabled"] == json!(true), "{}", r.text);
    let seen = tools_in(&r);
    anyhow::ensure!(seen.iter().any(|t| t == "list_cycle_entries"), "{seen:?}");
    without_sensitive(&a, alex).await?;
    let r = send(&a, alex, Method::GET, "/mcp/session-report", None).await?;
    anyhow::ensure!(r.status == 200 && r.json["enabled"] == json!(true), "{}", r.text);
    let seen = tools_in(&r);
    anyhow::ensure!(
        seen.iter().any(|t| t == "list_profiles"),
        "the ordinary call stays: {seen:?}"
    );
    anyhow::ensure!(
        !seen.iter().any(|t| t == "list_cycle_entries"),
        "the cycle call shows: {seen:?}"
    );
    Ok(())
}

#[tokio::test]
async fn cr3_an_audit_row_naming_an_item_that_cites_a_cycle_source_hides_with_it() -> R {
    let a = bare_app().await?;
    let s = seed(&a).await?;
    let lucia = a.family.profile("lucia");
    let cycle_src = s.probes["src"][0].clone();
    let mut c = a.rt.pool.acquire().await?;
    // a plain note proposal whose body cites a cycle source, and one whose agent only read it
    let mut items = Vec::new();
    for (payload, context) in [
        (json!({"note": "Synthetic", "based_on": [cycle_src]}), None),
        (json!({"note": "Synthetic"}), Some(vec![cycle_src.clone()])),
    ] {
        let id: Uuid = sqlx::query_scalar(
            "insert into review_item (household_id, profile_id, kind, payload, context_src_ids) \
             values ($1, $2, 'agent_proposal', $3, $4) returning id",
        )
        .bind(a.family.household_id)
        .bind(lucia)
        .bind(&payload)
        .bind(&context)
        .fetch_one(&mut *c)
        .await?;
        let ev = ownhealth_core::audit::AuditEvent {
            profile_id: Some(lucia),
            resource_type: Some("review_item".into()),
            resource_ids: Some(vec![id.to_string()]),
            tool: Some("GET /api/review/{id}".into()),
            ..ownhealth_core::audit::AuditEvent::new("user", "ui", "read")
        };
        items.push(ownhealth_core::audit::write_audit(&mut c, &ev).await?);
    }
    let shown: Vec<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select x.id from {} where x.id = any($1) order by x.id",
        ownhealth_core::cycle_reach::audit_rows_sql("x", "array[]::uuid[]")
    )))
    .bind(&items)
    .fetch_all(&mut *c)
    .await?;
    anyhow::ensure!(shown == vec![items[1]], "{shown:?} of {items:?}");
    Ok(())
}

#[tokio::test]
async fn cr3_the_totals_of_an_archive_with_cycle_content_follow_the_cycle_gate() -> R {
    let a = bare_app().await?;
    let _ = seed(&a).await?;
    let sam = a.family.user("sam");
    zip_text(&a, sam).await?;
    without_sensitive(&a, sam).await?;
    zip_text(&a, sam).await?;
    let r = send(&a, sam, Method::GET, "/audit?profile=lucia&limit=500", None).await?;
    anyhow::ensure!(r.status == 200, "{}", r.text);
    let exports: Vec<&Value> = r.json["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["tool"] == "POST /api/profiles/export")
        .collect();
    anyhow::ensure!(exports.len() == 1, "only the cycle-free archive shows: {exports:?}");
    Ok(())
}
