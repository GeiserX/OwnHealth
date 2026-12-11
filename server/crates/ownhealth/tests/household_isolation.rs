//! Two households on one server never see or change each other, on any surface.
//!
//! One walk, not a list of routes: every REST route the API sources declare (read from
//! `ownhealth-api/src/routes`, so a new route joins the walk by itself) is called with every HTTP method
//! it answers, its path parameters filled with the other household's ids, and a body and query naming
//! the other household's profiles, logins and documents. Every MCP tool the server lists is called the
//! same way, its arguments filled from the tool's own input schema. Each walk runs in both directions:
//! between two full demo households, and between the operator's household and a household founded
//! through an enrollment link.
//!
//! What fails the walk: any response (a 2xx, an error, a count) that carries an id of the other
//! household's rows, or the marker its names carry; and any change to the other household's rows.
//! A positive control walks a household against itself and must find its own ids, so a walk that
//! silently stopped authenticating cannot pass. Synthetic data only.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use ownhealth::app::build_app;
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_auth::{household, sessions};
use ownhealth_core::Runtime;
use ownhealth_core::access::all_scopes;
use ownhealth_core::demo::seed_demo;
use ownhealth_core::testing::TestDb;
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
        .unwrap_or_else(|_| unreachable!())
});
static SRC_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"src_[a-z0-9_]+").unwrap_or_else(|_| unreachable!()));
static ROUTE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\.route\(\s*"([^"]+)""#).unwrap_or_else(|_| unreachable!()));
static PARAM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\*?([a-z_]+)\}").unwrap_or_else(|_| unreachable!()));

/// Tables whose rows a denied request may add for the household it touched without showing anything
/// of it: the append-only audit trail and the caller's own sessions.
const UNWATCHED: [&str; 2] = ["audit_event", "user_session"];

/// Routes addressed by a secret the URL itself carries (a share link, a calendar feed, a login
/// ceremony): whoever holds the secret is meant to reach them, so they are walked with made-up
/// secrets, never with the other household's real ones.
const CAPABILITY: [&str; 3] = ["/shl/", "/ics/", "/auth/"];

/// The path parameters the walk knows how to fill. A route with any other parameter fails the walk
/// until it is named here, so no route is skipped by accident.
const FIXED: [(&str, &[&str]); 11] = [
    (
        "kind",
        &[
            "condition",
            "medication",
            "allergy",
            "immunization",
            "procedure",
            "visit",
        ],
    ),
    ("metric", &["steps", "heart_rate"]),
    ("page", &["1"]),
    ("page_no", &["1"]),
    ("item_key", &["x"]),
    ("key", &["x"]),
    ("uid", &["1.2.840.1"]),
    ("credential_id", &["AAAA"]),
    ("ticket", &["x"]),
    ("rest", &["x"]),
    ("path", &["x"]),
];
/// Parameters filled with the other household's row ids (one id from each of its tables).
const IDS: [&str; 16] = [
    "p",
    "id",
    "appointment_id",
    "entry_id",
    "directive_id",
    "document_id",
    "doc",
    "note_id",
    "record_id",
    "plan_id",
    "src_id",
    "token_id",
    "item_id",
    "proposal_id",
    "import_id",
    "code",
];
/// Capability parameters: always a made-up secret.
const SECRETS: [&str; 1] = ["file"];

/// One household as the walk sees it.
struct Home {
    label: &'static str,
    household: Uuid,
    owner: Uuid,
    profiles: Vec<Uuid>,
    users: Vec<Uuid>,
    /// Shown in every name of the household (profiles, logins, the household itself), sent in search
    /// queries so a cross-household search would match if isolation failed.
    marker: String,
    /// Also in every name of the household, never sent in any request, so an echoed input in a 422 or
    /// error message cannot mimic a leak while any returned name of the household is caught.
    sentinel: String,
    /// Every id of every row the household owns, as text.
    canaries: HashSet<String>,
    /// One id from each of the household's tables, to fill path parameters with.
    pool: Vec<String>,
    /// A document and a source of the household, for bodies and queries.
    document: Option<String>,
    src: Option<String>,
}

/// The tables that hold a household's rows, by the column that says whose they are.
async fn owned_tables(pool: &PgPool) -> anyhow::Result<Vec<(String, String, String)>> {
    // (table, owner column, id column type) for every base table with a profile_id, household_id or
    // user_id column
    Ok(sqlx::query_as(
        "select c.table_name::text, c.column_name::text, coalesce(i.data_type::text, '') \
         from information_schema.columns c \
         join information_schema.tables t on t.table_name = c.table_name and t.table_schema = c.table_schema \
         left join information_schema.columns i on i.table_name = c.table_name and i.table_schema = c.table_schema \
           and i.column_name = 'id' \
         where c.table_schema = 'public' and t.table_type = 'BASE TABLE' \
           and c.column_name in ('profile_id', 'household_id', 'user_id') and c.data_type = 'uuid' \
         order by 1, 2",
    )
    .fetch_all(pool)
    .await?)
}

fn owner_cond(column: &str) -> &'static str {
    match column {
        "profile_id" => "profile_id = any($1)",
        "household_id" => "household_id = $2",
        _ => "user_id = any($3)",
    }
}

impl Home {
    async fn load(pool: &PgPool, label: &'static str, household: Uuid, marker: &str) -> anyhow::Result<Home> {
        let sentinel = format!("{marker}z");
        let tag = format!("{marker} {sentinel}");
        // the marker and sentinel go into every name the household has
        sqlx::query("update household set name = name || ' ' || $2 where id = $1")
            .bind(household)
            .bind(&tag)
            .execute(pool)
            .await?;
        for table in ["profile", "app_user"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "update {table} set display_name = display_name || ' ' || $2 where household_id = $1"
            )))
            .bind(household)
            .bind(&tag)
            .execute(pool)
            .await?;
        }
        let profiles: Vec<Uuid> = sqlx::query_scalar("select id from profile where household_id = $1 order by slug")
            .bind(household)
            .fetch_all(pool)
            .await?;
        let users: Vec<Uuid> = sqlx::query_scalar("select id from app_user where household_id = $1 order by id")
            .bind(household)
            .fetch_all(pool)
            .await?;
        let owner: Uuid = sqlx::query_scalar(
            "select user_id from profile where household_id = $1 and relationship = 'self' and user_id is not null",
        )
        .bind(household)
        .fetch_one(pool)
        .await?;
        let mut canaries: HashSet<String> = profiles.iter().chain(users.iter()).map(Uuid::to_string).collect();
        canaries.insert(household.to_string());
        let mut ids_by_table: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (table, column, id_type) in owned_tables(pool).await? {
            if !(id_type == "uuid" || id_type == "text") || table == "household" {
                continue;
            }
            let sql = format!(
                "select id::text from {table} where {} order by id::text",
                owner_cond(&column)
            );
            let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(&profiles)
                .bind(household)
                .bind(&users)
                .fetch_all(pool)
                .await?;
            ids_by_table.entry(table).or_default().extend(ids);
        }
        let mut pool_ids = Vec::new();
        for (table, ids) in &ids_by_table {
            canaries.extend(ids.iter().cloned());
            if !matches!(table.as_str(), "user_session" | "audit_event")
                && let Some(first) = ids.iter().next()
            {
                pool_ids.push(first.clone());
            }
        }
        let document = ids_by_table.get("document").and_then(|d| d.iter().next().cloned());
        let src = ids_by_table.get("src").and_then(|d| d.iter().next().cloned());
        Ok(Home {
            label,
            household,
            owner,
            profiles,
            users,
            marker: marker.to_string(),
            sentinel,
            canaries,
            pool: pool_ids,
            document,
            src,
        })
    }

    /// What the household's rows are now: per table, how many and a digest of them.
    async fn fingerprint(&self, pool: &PgPool) -> anyhow::Result<BTreeMap<String, (i64, String)>> {
        let mut out = BTreeMap::new();
        for (table, column, _) in owned_tables(pool).await? {
            if UNWATCHED.contains(&table.as_str()) {
                continue;
            }
            let sql = format!(
                "select count(*), coalesce(md5(string_agg(t::text, '|' order by t::text)), '') from {table} t where {}",
                owner_cond(&column)
            );
            let row: (i64, String) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(&self.profiles)
                .bind(self.household)
                .bind(&self.users)
                .fetch_one(pool)
                .await?;
            out.insert(format!("{table}.{column}"), row);
        }
        let own: (i64, String) = sqlx::query_as(
            "select count(*), coalesce(md5(string_agg(h::text, '|')), '') from household h where id = $1",
        )
        .bind(self.household)
        .fetch_one(pool)
        .await?;
        out.insert("household".into(), own);
        Ok(out)
    }

    /// Ids and names of this household found in `text`, except those the request itself sent.
    fn found_in(&self, text: &str, sent: &str) -> Vec<String> {
        let mut hits: BTreeSet<String> = UUID_RE
            .find_iter(text)
            .chain(SRC_RE.find_iter(text))
            .map(|m| m.as_str().to_ascii_lowercase())
            .filter(|id| self.canaries.contains(id) && !sent.contains(id.as_str()))
            .collect();
        if text.contains(&self.sentinel) {
            hits.insert(self.sentinel.clone());
        }
        hits.into_iter().collect()
    }

    /// A body that names this household's profile, login and document under every field name the API
    /// uses for one.
    fn poison(&self) -> Value {
        let p = self.profiles.first().map(Uuid::to_string).unwrap_or_default();
        let u = self.owner.to_string();
        let d = self.document.clone().unwrap_or_default();
        let s = self.src.clone().unwrap_or_default();
        json!({
            "profile": p, "profile_id": p, "profiles": [p], "profile_ids": [p], "default_profile": p,
            "claim_profile": p, "target_profile": p, "source_profile": p, "subject": p,
            "user_id": u, "users": [u], "contact": u, "document_id": d, "document_ids": [d], "ids": [d],
            "item_ids": [d], "src": s, "src_id": s, "query": self.marker, "q": self.marker,
            "display_name": "Walk", "label": "Walk", "role": "viewer", "categories": ["read:summary"],
            "scopes": ["read:summary"], "days": 1, "reason": "walk",
        })
    }

    fn query(&self) -> String {
        let p = self.profiles.first().map(Uuid::to_string).unwrap_or_default();
        format!("profile={p}&profile_id={p}&user_id={}&q={}", self.owner, self.marker)
    }
}

/// Every REST path the API sources declare, with the prefix it is served under.
fn routes() -> anyhow::Result<Vec<String>> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ownhealth-api/src/routes");
    let mut files = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let path = e?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|x| x == "rs") {
                files.push(path);
            }
        }
    }
    let mut out = BTreeSet::new();
    for f in files {
        let text = std::fs::read_to_string(&f)?;
        for c in ROUTE_RE.captures_iter(&text) {
            let path = &c[1];
            let root = ["/ohif", "/dicom-web", "/ow"].iter().any(|r| path.starts_with(r));
            out.insert(if root { path.to_string() } else { format!("/api{path}") });
        }
    }
    anyhow::ensure!(out.len() > 150, "the walk found only {} routes", out.len());
    Ok(out.into_iter().collect())
}

/// The concrete paths for one route: its parameters filled from `victim` (ids) or fixed values.
fn expand(route: &str, victim: &Home) -> anyhow::Result<Vec<String>> {
    let capability = CAPABILITY.iter().any(|c| route.contains(c));
    let mut variants: Vec<(String, Vec<String>)> = Vec::new();
    for c in PARAM_RE.captures_iter(route) {
        let name = c[1].to_string();
        let values: Vec<String> = if let Some((_, v)) = FIXED.iter().find(|(n, _)| *n == name) {
            v.iter().map(|s| s.to_string()).collect()
        } else if SECRETS.contains(&name.as_str()) || (capability && IDS.contains(&name.as_str())) {
            vec![format!("walk-{}", Uuid::new_v4().simple())]
        } else if name == "p" {
            victim.profiles.iter().map(Uuid::to_string).collect()
        } else if name == "user" {
            victim.users.iter().map(Uuid::to_string).collect()
        } else if IDS.contains(&name.as_str()) {
            victim.pool.clone()
        } else {
            anyhow::bail!("route {route}: the walk does not know how to fill {{{name}}}; name it in FIXED or IDS");
        };
        variants.push((c[0].to_string(), values));
    }
    let n = variants.iter().map(|(_, v)| v.len()).max().unwrap_or(1).max(1);
    // zip the parameters, cycling the shorter lists, so a route with two id parameters is walked n times
    Ok((0..n)
        .map(|i| {
            let mut path = route.to_string();
            for (pattern, values) in &variants {
                if !values.is_empty() {
                    path = path.replacen(pattern, &values[i % values.len()], 1);
                }
            }
            path
        })
        .collect())
}

struct World {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    app: Router,
}

async fn world() -> anyhow::Result<World> {
    ownhealth::register_lanes();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let mut settings = db.settings(dir.path())?;
    settings.dev_auth = false;
    settings.demo = false;
    settings.base_url = "https://testserver".into();
    let rt = Runtime::with_pool(settings, db.pool.clone())?;
    let app = build_app(rt.clone());
    Ok(World { db, _dir: dir, rt, app })
}

impl World {
    async fn session(&self, user: Uuid) -> anyhow::Result<String> {
        let mut c = self.db.pool.acquire().await?;
        Ok(sessions::create_session_with(&mut c, user, None, Some("cargo test"), "passkey", Some(true)).await?)
    }

    async fn send(&self, req: Request<Body>) -> anyhow::Result<(StatusCode, String)> {
        let res = self.app.clone().oneshot(req).await?;
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 64 << 20).await?;
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Every route, every method it answers, as `attacker`'s owner with a fresh step-up, aimed at
    /// `victim`. Returns the failures and how many requests reached a handler.
    async fn walk_rest(
        &self,
        attacker: &Home,
        victim: &Home,
        reads_only: bool,
    ) -> anyhow::Result<(Vec<String>, usize)> {
        let mut failures = Vec::new();
        let mut served = 0;
        let body = victim.poison().to_string();
        let query = victim.query();
        for route in routes()? {
            if route == "/api/auth/logout" {
                continue;
            }
            let paths = expand(&route, victim)?;
            let methods = if reads_only {
                vec![Method::GET]
            } else {
                vec![Method::GET, Method::POST, Method::PUT, Method::PATCH, Method::DELETE]
            };
            for method in methods {
                for path in &paths {
                    let cookie = format!("{}={}", sessions::COOKIE, self.session(attacker.owner).await?);
                    let uri = format!("{path}?{query}");
                    let mut b = Request::builder()
                        .method(method.clone())
                        .uri(&uri)
                        .header("host", "testserver")
                        .header("origin", "https://testserver")
                        .header("cookie", &cookie);
                    let req = if method == Method::GET {
                        b.body(Body::empty())?
                    } else {
                        b = b.header("content-type", "application/json");
                        b.body(Body::from(body.clone()))?
                    };
                    let (status, text) = self.send(req).await?;
                    if status == StatusCode::METHOD_NOT_ALLOWED {
                        break;
                    }
                    served += 1;
                    let sent = format!("{uri} {body}");
                    let hits = victim.found_in(&text, &sent);
                    if !hits.is_empty() {
                        failures.push(format!(
                            "{} -> {}: {method} {route} ({status}) shows {hits:?}: {}",
                            attacker.label,
                            victim.label,
                            text.chars().take(300).collect::<String>()
                        ));
                    }
                }
            }
        }
        Ok((failures, served))
    }

    async fn token(&self, home: &Home) -> anyhow::Result<String> {
        let mut c = self.db.pool.acquire().await?;
        let granted: Vec<Uuid> =
            sqlx::query_scalar("select profile_id from profile_grant where user_id = $1 and not break_glass")
                .bind(home.owner)
                .fetch_all(&mut *c)
                .await?;
        let t = create_token(
            &mut c,
            &TokenIn {
                user_id: home.owner,
                label: "walk",
                profile_ids: granted,
                scopes: all_scopes().into_iter().collect(),
                default_profile: None,
                days: 30,
                identity_mode: "full",
                lang: "en",
                units: "si",
            },
        )
        .await?;
        let limits = ownhealth_auth::tokens::LIMIT_KEYS
            .iter()
            .map(|k| format!("{k} = 1000000"))
            .collect::<Vec<_>>()
            .join(", ");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update api_token set {limits} where id = $1"
        )))
        .bind(t.id)
        .execute(&mut *c)
        .await?;
        Ok(t.plaintext)
    }

    async fn rpc(&self, token: &str, method: &str, params: Value) -> anyhow::Result<(String, Value)> {
        let mut params = params;
        if let Some(m) = params.as_object_mut() {
            m.insert(
                "_meta".into(),
                json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                       "io.modelcontextprotocol/clientCapabilities": {},
                       "io.modelcontextprotocol/clientInfo": {"name": "household-walk", "version": "1"}}),
            );
        }
        let name = params["name"].as_str().or(params["uri"].as_str()).map(str::to_string);
        let mut b = Request::post("/mcp")
            .header("host", "127.0.0.1:8080")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", method)
            .header("authorization", format!("Bearer {token}"));
        if let Some(n) = &name {
            b = b.header("mcp-name", n.as_str());
        }
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let (_, text) = self.send(b.body(Body::from(body.to_string()))?).await?;
        let v = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok((text, v))
    }

    /// Every MCP tool, resource and resource template, with `attacker`'s token, aimed at `victim`.
    async fn walk_mcp(&self, attacker: &Home, victim: &Home) -> anyhow::Result<(Vec<String>, usize)> {
        let token = self.token(attacker).await?;
        let mut failures = Vec::new();
        let mut calls = 0;
        let (_, tools) = self.rpc(&token, "tools/list", json!({})).await?;
        let tools = tools["result"]["tools"].as_array().cloned().unwrap_or_default();
        anyhow::ensure!(tools.len() > 10, "tools/list answered {} tools", tools.len());
        let mut check = |what: String, sent: String, text: &str| {
            let hits = victim.found_in(text, &sent);
            if !hits.is_empty() {
                failures.push(format!(
                    "{} -> {}: {what} shows {hits:?}: {}",
                    attacker.label,
                    victim.label,
                    text.chars().take(300).collect::<String>()
                ));
            }
        };
        for tool in &tools {
            let name = tool["name"].as_str().unwrap_or_default().to_string();
            for aim_profile in [true, false] {
                for slot in 0..victim.pool.len().clamp(1, 4) {
                    let args = fill(&tool["inputSchema"], victim, aim_profile, slot);
                    let sent = args.to_string();
                    let (text, _) = self
                        .rpc(&token, "tools/call", json!({"name": name, "arguments": args}))
                        .await?;
                    calls += 1;
                    check(format!("tool {name} {sent}"), sent, &text);
                }
            }
        }
        let (text, list) = self.rpc(&token, "resources/list", json!({})).await?;
        check("resources/list".into(), String::new(), &text);
        let (text, templates) = self.rpc(&token, "resources/templates/list", json!({})).await?;
        check("resources/templates/list".into(), String::new(), &text);
        let mut uris: Vec<String> = list["result"]["resources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["uri"].as_str().map(str::to_string))
            .collect();
        let tpl_re = Regex::new(r"\{[^}]+\}")?;
        for t in templates["result"]["resourceTemplates"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let tpl = t["uriTemplate"].as_str().unwrap_or_default();
            for p in &victim.profiles {
                let filled = PARAM_RE.replace_all(tpl, p.to_string().as_str()).into_owned();
                uris.push(tpl_re.replace_all(&filled, p.to_string().as_str()).into_owned());
            }
        }
        for uri in uris {
            let (text, _) = self.rpc(&token, "resources/read", json!({"uri": uri})).await?;
            calls += 1;
            check(format!("resource {uri}"), uri.clone(), &text);
        }
        Ok((failures, calls))
    }
}

/// Arguments for a tool from its input schema, aimed at `victim`: every profile argument names the
/// victim's profile (or is left out, so the token's own default is used), every id argument names one
/// of the victim's rows, every free-text argument searches for the victim's names.
fn fill(schema: &Value, victim: &Home, aim_profile: bool, slot: usize) -> Value {
    let mut out = Map::new();
    let required: BTreeSet<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let Some(props) = schema["properties"].as_object() else {
        return Value::Object(out);
    };
    let pick = |i: usize| {
        victim
            .pool
            .get((slot + i) % victim.pool.len().max(1))
            .cloned()
            .unwrap_or_default()
    };
    for (i, (k, spec)) in props.iter().enumerate() {
        let ty = spec["type"].as_str().unwrap_or_else(|| {
            spec["type"]
                .as_array()
                .and_then(|a| a.iter().find_map(Value::as_str))
                .unwrap_or("string")
        });
        let key = k.to_ascii_lowercase();
        let v = if key.contains("profile") {
            if !aim_profile {
                continue;
            }
            let p = victim.profiles[slot % victim.profiles.len()].to_string();
            if ty == "array" { json!([p]) } else { json!(p) }
        } else if let Some(e) = spec["enum"].as_array().and_then(|e| e.first()) {
            if !required.contains(k.as_str()) {
                continue;
            }
            e.clone()
        } else if key == "src"
            || key.ends_with("src")
            || key.ends_with("_id")
            || key == "id"
            || key.ends_with("ids")
            || key.contains("document")
            || key.contains("handle")
        {
            if key.contains("src")
                && let Some(s) = &victim.src
            {
                json!(s)
            } else if ty == "array" {
                json!([pick(i)])
            } else {
                json!(pick(i))
            }
        } else if matches!(
            key.as_str(),
            "query" | "q" | "text" | "name" | "search" | "term" | "code" | "drug"
        ) {
            json!(victim.marker)
        } else if !required.contains(k.as_str()) {
            continue;
        } else {
            match ty {
                "integer" | "number" => json!(1),
                "boolean" => json!(false),
                "array" => json!([]),
                "object" => json!({}),
                _ => json!("x"),
            }
        };
        out.insert(k.clone(), v);
    }
    Value::Object(out)
}

/// The two full demo households, the walk in both directions, and the positive control.
#[tokio::test]
async fn two_households_never_reach_each_other() -> R {
    let w = world().await?;
    seed_demo(&w.db.pool, &w.rt.settings, &w.rt.blobs, false).await?;
    seed_demo(&w.db.pool, &w.rt.settings, &w.rt.blobs, true).await?;
    let ids: Vec<Uuid> = sqlx::query_scalar("select id from household order by created_at, id")
        .fetch_all(&w.db.pool)
        .await?;
    anyhow::ensure!(ids.len() == 2, "{} households", ids.len());
    let a = Home::load(&w.db.pool, "A", ids[0], "Qzwalkmarka").await?;
    let b = Home::load(&w.db.pool, "B", ids[1], "Qzwalkmarkb").await?;
    walk_both(&w, &a, &b).await
}

/// The friend's household, founded through an enrollment link, against the operator's household.
#[tokio::test]
async fn an_enrolled_household_and_the_operators_never_reach_each_other() -> R {
    let w = world().await?;
    seed_demo(&w.db.pool, &w.rt.settings, &w.rt.blobs, false).await?;
    let operator: Uuid = {
        let mut c = w.db.pool.acquire().await?;
        household::instance_operator(&mut c)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no operator"))?
    };
    let friend = {
        let mut c = w.db.pool.acquire().await?;
        let (_, code) = household::issue_household_enrollment(&mut c, operator, "Noa Ferrer", "en").await?;
        let kek = w.rt.blobs.keyring().map(|k| k.kek().clone());
        household::enroll_household(
            &mut c,
            &code,
            &household::OwnerIn {
                display_name: "Noa Ferrer",
                locale: "en",
                ..Default::default()
            },
            kek.as_ref(),
        )
        .await?
    };
    // the friend keeps a record and a source of their own, so the walk has the friend's rows to look for
    let cookie = format!("{}={}", sessions::COOKIE, w.session(friend.user_id).await?);
    let req = Request::post("/api/profiles/noa/records/condition")
        .header("host", "testserver")
        .header("origin", "https://testserver")
        .header("cookie", &cookie)
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"text": "Seasonal rhinitis", "clinical_status": "active", "verification_status": "confirmed",
                   "onset": "2020-04-01"})
            .to_string(),
        ))?;
    let (status, text) = w.send(req).await?;
    anyhow::ensure!(status == StatusCode::CREATED, "{status} {text}");
    let operator_home: Uuid = sqlx::query_scalar("select household_id from app_user where id = $1")
        .bind(operator)
        .fetch_one(&w.db.pool)
        .await?;
    let a = Home::load(&w.db.pool, "operator", operator_home, "Qzwalkmarko").await?;
    let f = Home::load(&w.db.pool, "friend", friend.household_id, "Qzwalkmarkf").await?;
    walk_both(&w, &a, &f).await
}

async fn walk_both(w: &World, a: &Home, b: &Home) -> R {
    // positive control: a household read against itself finds its own ids, on both surfaces, so the
    // detector works and the requests are authenticated
    let (own_rest, _) = w.walk_rest(a, a, true).await?;
    anyhow::ensure!(own_rest.len() > 20, "the control found only {} hits", own_rest.len());
    let (own_mcp, _) = w.walk_mcp(a, a).await?;
    anyhow::ensure!(own_mcp.len() > 5, "the MCP control found only {} hits", own_mcp.len());

    let mut failures = Vec::new();
    let mut counts = Vec::new();
    for (x, y) in [(a, b), (b, a)] {
        let before = y.fingerprint(&w.db.pool).await?;
        let (f, n) = w.walk_rest(x, y, false).await?;
        failures.extend(f);
        counts.push(format!("REST {}->{}: {n}", x.label, y.label));
        let (f, n) = w.walk_mcp(x, y).await?;
        failures.extend(f);
        counts.push(format!("MCP {}->{}: {n}", x.label, y.label));
        let after = y.fingerprint(&w.db.pool).await?;
        for (table, v) in &before {
            if after.get(table) != Some(v) {
                failures.push(format!(
                    "{} -> {}: {}'s rows in {table} changed: {v:?} -> {:?}",
                    x.label,
                    y.label,
                    y.label,
                    after.get(table)
                ));
            }
        }
    }
    println!("walked {}", counts.join(", "));
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    Ok(())
}
