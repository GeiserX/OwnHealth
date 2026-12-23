//! Lane D: `api/genome.py`. The genome page, one variant lookup, and the two consent switches.
//!
//! ```text
//! GET  /api/profiles/{p}/genome?min_evidence=E3      read:genome
//! GET  /api/profiles/{p}/genome/variant?rsid=|hgvs=|region=&cursor=   read:genome_raw
//! POST /api/profiles/{p}/genome/consent {ui?, agents?}   owner (or guardian of a minor), step-up
//! GET  /api/profiles/{p}/genome/withdrawn               read:genome
//! POST /api/profiles/{p}/genome/findings/{fact_id}/withdraw {reason}   read:genome + write, never a token
//! POST /api/profiles/{p}/genome/findings/{fact_id}/restore {withdrawal_id} read:genome + write, never a token
//! ```
//!
//! A browser session is gated by the profile's UI switch, a token by the agents switch (mcp.md 9.7).
//! Every read writes one audit row with identifiers only, never a genotype.
//!
//! The REST extractor refuses tokens, so the handlers are thin: each calls a `pub` function taking
//! the principal, which is also how the tests reach the token paths Python reached by overriding
//! `get_principal`.

pub mod couple;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::NaiveDate;
use ownhealth_auth::sessions;
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, PrincipalKind, majority, set_genome_switches};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::{Error, Result as CoreResult};
use ownhealth_genome::findings::{current_rows_of, dedupe, visible_rows};
use ownhealth_genome::{EVIDENCE, FindingsQuery, Gate, NOTICE, VariantQuery, gate_for, is_unread, withheld_reason};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use std::collections::HashMap;
use uuid::Uuid;

use super::auth::{Body, Check, Fail, R, detail, ok};
use crate::extract::Caller;

const TILE_CATEGORIES: [&str; 6] = ["pgx", "carrier", "hla", "risk_marker", "trait", "prs"];
const STEP_UP_SECONDS: i64 = 300;

fn surface(p: &Principal) -> &'static str {
    if p.kind == PrincipalKind::Token { "agents" } else { "ui" }
}

fn today() -> NaiveDate {
    ownhealth_core::access::today()
}

async fn gate(_rt: &Runtime, conn: &mut PgConnection, perm: &Permission, p: &Principal) -> CoreResult<Gate> {
    let aom = majority(conn, perm.profile.household_id).await?;
    gate_for(perm, surface(p), today(), aom)
}

fn event(p: &Principal, perm: &Permission, action: &str, tool: &str) -> AuditEvent {
    let mut e = AuditEvent::new(
        p.actor_kind(),
        if p.kind == PrincipalKind::Token { "api" } else { "ui" },
        action,
    );
    e.actor_id = p.user_id;
    e.token_id = p.token_id;
    e.client = p.token_label.clone();
    e.tool = Some(tool.into());
    e.profile_id = Some(perm.profile.id);
    e
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(v)` for the JSON values a finding carries.
fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `a or b or ...`: the first truthy value, else the last.
fn first_truthy<'a>(vals: &[&'a Value]) -> &'a Value {
    vals.iter().copied().find(|v| truthy(v)).unwrap_or(vals[vals.len() - 1])
}

/// `actionable_pgx` is the grid's count, so the tile and the grid frame the same genes. A finding whose site
/// was not read is no result: the table lists it, no tile counts it.
fn tiles(findings: &[Value], locked: &HashMap<String, i64>, actionable_pgx: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for cat in TILE_CATEGORIES {
        let rows: Vec<&Value> = findings
            .iter()
            .filter(|f| f["category"] == cat && !is_unread(f["call_state"].as_str()))
            .collect();
        let hidden = locked.get(cat).copied().unwrap_or(0);
        let actionable = if cat == "pgx" { actionable_pgx } else { 0 };
        // the grid can frame a call the table filters out: the tile still counts it
        if rows.is_empty() && hidden == 0 && actionable == 0 {
            continue;
        }
        // a gene, else the score id or rsID: never the title, whose words are English
        let mut seen: Vec<String> = Vec::new();
        for f in &rows {
            let value = &f["value"];
            let pgs = if truthy(value) { &value["pgs_id"] } else { &Value::Null };
            let key = py_str(first_truthy(&[&f["gene"], pgs, &f["rsid"], &f["title"]]));
            if !seen.contains(&key) {
                seen.push(key);
            }
        }
        let genes: String = seen.join(", ").chars().take(120).collect();
        let mut detail = genes.clone();
        if cat == "pgx" && actionable > 0 {
            detail = if genes.is_empty() {
                format!("{actionable} actionable")
            } else {
                format!("{actionable} actionable · {genes}")
            };
        }
        if hidden > 0 {
            detail = if detail.is_empty() {
                format!("{hidden} hidden")
            } else {
                format!("{detail} · {hidden} hidden")
            };
        }
        // The numbers go out too, so the UI words them in its own language.
        out.push(json!({
            "key": cat,
            "value": rows.len().to_string(),
            "detail": detail,
            "actionable": actionable,
            "genes": genes,
            "hidden": hidden,
        }));
    }
    out
}

/// `GET /profiles/{p}/genome` for one principal.
pub async fn overview(rt: &Runtime, principal: &Principal, p: &str, min_evidence: Option<&str>) -> R<Value> {
    let min_evidence = min_evidence.unwrap_or("E3");
    if !EVIDENCE.contains(&min_evidence) {
        return Err(detail(
            StatusCode::BAD_REQUEST,
            "bad_input",
            "min_evidence is one of ['E1', 'E2', 'E3', 'E4']",
        ));
    }
    let mut tx = rt.pool.begin().await?;
    let perm = Caller(principal.clone())
        .require(&mut tx, p, Some("read:genome"), None)
        .await?;
    let gate = gate(rt, &mut tx, &perm, principal).await?;
    let q = FindingsQuery {
        min_evidence: Some(min_evidence),
        ..FindingsQuery::default()
    };
    let found = ownhealth_genome::list_findings_typed(&mut tx, perm.profile.id, &gate, &q).await?;
    let pgx_grid = pgx::grid(&mut tx, &perm, &gate, min_evidence).await?;
    let mut locked_rows: Vec<Value> = Vec::new();
    if surface(principal) == "ui" && !gate.minor && perm.may_read_sensitive("read:genome") {
        for r in visible_rows(&mut tx, perm.profile.id, None).await? {
            if r.status == "current" && withheld_reason(&r, &gate) == Some("sensitive") {
                locked_rows.push(json!({"category": r.category, "gene": r.gene}));
            }
        }
    }
    let mut locked_by_cat: HashMap<String, i64> = HashMap::new();
    for r in &locked_rows {
        *locked_by_cat.entry(py_str(&r["category"])).or_insert(0) += 1;
    }
    let pr = &perm.profile;
    let can_consent =
        principal.kind != PrincipalKind::Token && (perm.role == "owner" || (perm.role == "guardian" && gate.minor));
    let withheld = json!({"sensitive": found.withheld_sensitive, "minor_rule": found.withheld_minor});
    let mut e = event(principal, &perm, "read", "GET /api/profiles/{p}/genome");
    e.resource_type = Some("genome_finding".into());
    e.resource_ids = Some(found.findings.iter().map(|f| py_str(&f["id"])).collect());
    let mut srcs: Vec<String> = found.findings.iter().map(|f| py_str(&f["src"])).collect();
    // the drug guidance of a finding can come from another source than the finding
    for src in found.findings.iter().filter_map(|f| f["guidance_src"].as_str()) {
        if !srcs.iter().any(|s| s == src) {
            srcs.push(src.to_string());
        }
    }
    e.src_ids = Some(srcs);
    pgx::audit_grid(&mut e, &pgx_grid);
    e.rows_out = i32::try_from(found.findings.len()).ok();
    e.withheld = Some(withheld.clone());
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    let dataset = match &found.assay {
        None => Value::Null,
        Some(a) => {
            let f = |k: &str| a.get(k).cloned().unwrap_or(Value::Null);
            json!({
                "assay": f("type"),
                "platform": f("platform"),
                "mean_depth": f("mean_depth"),
                "build": f("build"),
                "source_tool": f("source_tool"),
                "generated_utc": f("generated_utc"),
                "imported_at": f("imported_at"),
                "db_versions": found.db_versions,
                "raw_files": f("raw_files"),
                "src": f("src"),
            })
        }
    };
    Ok(json!({
        "dataset": dataset,
        "tiles": tiles(&found.findings, &locked_by_cat, pgx_grid.actionable_pgx()),
        "pgx_grid": pgx_grid.rows,
        "findings": found.findings,
        "coverage": found.coverage,
        "not_assessed": found.not_assessed,
        "withheld": withheld,
        "locked": locked_rows,
        "consent": {"ui": pr.genome_sensitive_ui, "agents": pr.genome_sensitive_agents, "can_change": can_consent},
        "is_minor": gate.minor,
        "limitations": found.limitations,
        "limitation_codes": found.limitation_codes,
        "notice": NOTICE,
        "notice_code": "notice",
    }))
}

/// The query of `/genome/variant`; empty strings stay as given (Python's `rsid or hgvs or ...`).
#[derive(Debug, Clone, Default)]
pub struct VariantParams {
    pub rsid: Option<String>,
    pub hgvs: Option<String>,
    pub region: Option<String>,
    pub cursor: Option<String>,
}

/// `GET /profiles/{p}/genome/variant` for one principal: the status and the JSON body. A query the
/// lookup cannot answer is a 404 (`no_genome`) or 400 answer, after its audit row commits.
pub async fn variant(rt: &Runtime, principal: &Principal, p: &str, params: &VariantParams) -> R<(StatusCode, Value)> {
    let mut tx = rt.pool.begin().await?;
    let perm = Caller(principal.clone())
        .require(&mut tx, p, Some("read:genome_raw"), None)
        .await?;
    let gate = gate(rt, &mut tx, &perm, principal).await?;
    let query: String = [&params.rsid, &params.hgvs, &params.region]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty())
        .map(|s| s.chars().take(120).collect())
        .unwrap_or_default();
    let q = VariantQuery {
        rsid: params.rsid.as_deref(),
        hgvs: params.hgvs.as_deref(),
        region: params.region.as_deref(),
        cursor: params.cursor.as_deref(),
    };
    let tool = "GET /api/profiles/{p}/genome/variant";
    let mut e = event(principal, &perm, "lookup", tool);
    e.resource_type = Some("genome_position".into());
    e.args_summary = Some(query);
    let answer = match ownhealth_genome::lookup_variant(&mut tx, &rt.blobs, perm.profile.id, &gate, &q).await? {
        Err(exc) => {
            e.result_kind = Some(exc.code.into());
            write_audit(&mut tx, &e).await?;
            tx.commit().await?;
            let status = if exc.code == "no_genome" {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            return Ok((status, json!({"detail": exc.as_value()})));
        }
        Ok(out) => out,
    };
    let get = |k: &str| answer.get(k).filter(|v| truthy(v));
    e.resource_ids = Some(
        get("cited_by_findings")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(py_str).collect())
            .unwrap_or_default(),
    );
    e.result_kind = Some(get("withheld").map_or_else(|| "ok".into(), py_str));
    let rows = get("calls")
        .or_else(|| get("records"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    e.rows_out = i32::try_from(rows).ok();
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    let mut out = match answer {
        Value::Object(m) => m,
        other => {
            let mut m = Map::new();
            m.insert("value".into(), other);
            m
        }
    };
    // one code per limitation sentence, so the UI says it in the reader's language
    let codes: Vec<&str> = out
        .get("limitations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|l| ownhealth_genome::lookup::limitation_code(l.as_str().unwrap_or_default()))
        .collect();
    out.insert("limitation_codes".into(), json!(codes));
    out.insert("notice".into(), json!(NOTICE));
    Ok((StatusCode::OK, Value::Object(out)))
}

/// Pydantic's lax `bool | None`: true/false, 0/1, and its words ("yes", "off", ...).
fn lax_bool(check: &mut Check, body: &Map<String, Value>, field: &str) -> Option<bool> {
    let v = body.get(field)?;
    let parsed = match v {
        Value::Null => return None,
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => match n.as_f64() {
            Some(0.0) => Ok(false),
            Some(1.0) => Ok(true),
            _ => Err("bool_parsing"),
        },
        Value::String(s) => match s.to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true),
            _ => Err("bool_parsing"),
        },
        _ => Err("bool_type"),
    };
    match parsed {
        Ok(b) => Some(b),
        Err(kind) => {
            let msg = if kind == "bool_type" {
                "Input should be a valid boolean"
            } else {
                "Input should be a valid boolean, unable to interpret input"
            };
            check.push(kind, field, msg, v.clone());
            None
        }
    }
}

fn py_opt_bool(b: Option<bool>) -> &'static str {
    match b {
        None => "None",
        Some(true) => "True",
        Some(false) => "False",
    }
}

/// `POST /profiles/{p}/genome/consent` for one principal. Only the owner, or a guardian of a minor
/// (whose sensitive findings stay withheld by the minor rule anyway); never a token; needs a fresh
/// step-up.
pub async fn consent(rt: &Runtime, principal: &Principal, p: &str, ui: Option<bool>, agents: Option<bool>) -> R<Value> {
    if principal.kind == PrincipalKind::Token {
        return Err(Error::access_denied("forbidden", "Consent changes only in the app, never with a token.").into());
    }
    let mut tx = rt.pool.begin().await?;
    let perm = Caller(principal.clone()).require(&mut tx, p, None, None).await?;
    let aom = majority(&mut tx, perm.profile.household_id).await?;
    let minor = perm.profile.is_minor(today(), aom);
    if !(perm.role == "owner" || (perm.role == "guardian" && minor)) {
        return Err(Error::access_denied("forbidden", "Only the profile's owner changes its genome consent.").into());
    }
    sessions::require_step_up(&mut tx, principal, STEP_UP_SECONDS).await?;
    set_genome_switches(&mut tx, perm.profile.id, ui, agents).await?;
    let mut e = event(
        principal,
        &perm,
        "consent_change",
        "POST /api/profiles/{p}/genome/consent",
    );
    e.resource_type = Some("profile".into());
    e.resource_ids = Some(vec![perm.profile.id.to_string()]);
    e.args_summary = Some(format!("ui={} agents={}", py_opt_bool(ui), py_opt_bool(agents)));
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    Ok(json!({
        "ui": ui.unwrap_or(perm.profile.genome_sensitive_ui),
        "agents": agents.unwrap_or(perm.profile.genome_sensitive_agents),
    }))
}

const UNKNOWN_FINDING: &str = "not a genome finding of this profile";
const NOT_WITHDRAWN: &str = "this finding is not withdrawn";

/// The profile for a withdrawal or a restore: read:genome and the right to write on the profile, in the
/// app only (an agent never changes genome data, genomics.md 6). The finding must be one the caller
/// may see on this surface, so a withheld finding cannot be named by its id.
/// `unknown` is what the caller answers for an id that is no finding: a withheld one gets the same words.
async fn finding_writer(
    tx: &mut PgConnection,
    rt: &Runtime,
    principal: &Principal,
    p: &str,
    fact_id: &str,
    unknown: &str,
) -> R<Permission> {
    if principal.kind == PrincipalKind::Token {
        return Err(Error::access_denied(
            "forbidden",
            "A genome finding is withdrawn only in the app, never with a token.",
        )
        .into());
    }
    let caller = Caller(principal.clone());
    let perm = caller.require(&mut *tx, p, Some("read:genome"), Some("write")).await?;
    ownhealth_genome::withdrawal::lock_person(&mut *tx, perm.profile.id).await?;
    // what was read before the wait may have changed
    let perm = caller.require(&mut *tx, p, Some("read:genome"), Some("write")).await?;
    let gate = gate(rt, &mut *tx, &perm, principal).await?;
    // Apply the same effective-row selection as the overview: a lower-confidence sensitive source
    // does not block withdrawing or restoring a higher-confidence normal row, while effectively
    // withheld findings stay inaccessible.
    let mut rows = current_rows_of(&mut *tx, perm.profile.id, fact_id).await?;
    rows.retain(|r| withheld_reason(r, &gate) != Some("minor"));
    // For a minor, a finding with no row to show is unknown, before any withdrawal is looked up: one that is
    // still open on a hidden finding of a retracted file would answer otherwise.
    let unknown_to_a_minor = gate.minor && rows.is_empty();
    if unknown_to_a_minor || dedupe(rows).iter().any(|r| withheld_reason(r, &gate).is_some()) {
        return Err(Error::NotFound(format!("{fact_id}: {unknown}")).into());
    }
    Ok(perm)
}

/// `POST /profiles/{p}/genome/findings/{fact_id}/withdraw` for one principal.
pub async fn withdraw_finding(rt: &Runtime, principal: &Principal, p: &str, fact_id: &str, reason: &str) -> R<Value> {
    // said before the finding is looked up, so that a hidden one and an unknown one answer alike
    ownhealth_genome::withdrawal::clean_reason(reason)?;
    let mut tx = rt.pool.begin().await?;
    let perm = finding_writer(&mut tx, rt, principal, p, fact_id, UNKNOWN_FINDING).await?;
    let out =
        ownhealth_genome::withdrawal::withdraw(&mut tx, perm.profile.id, fact_id, reason, principal.user_id).await?;
    let mut e = event(
        principal,
        &perm,
        "genome_withdraw",
        "POST /api/profiles/{p}/genome/findings/{fact_id}/withdraw",
    );
    e.resource_type = Some("genome_finding".into());
    e.resource_ids = Some(vec![fact_id.to_string()]);
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    Ok(out)
}

/// `POST /profiles/{p}/genome/findings/{fact_id}/restore` for one principal. `withdrawal_id` names the
/// withdrawal the person reviewed; 409 when it is no longer the open one.
pub async fn restore_finding(
    rt: &Runtime,
    principal: &Principal,
    p: &str,
    fact_id: &str,
    withdrawal_id: Uuid,
) -> R<Value> {
    let mut tx = rt.pool.begin().await?;
    let perm = finding_writer(&mut tx, rt, principal, p, fact_id, NOT_WITHDRAWN).await?;
    let out =
        ownhealth_genome::withdrawal::restore(&mut tx, perm.profile.id, fact_id, withdrawal_id, principal.user_id)
            .await?;
    let mut e = event(
        principal,
        &perm,
        "genome_restore",
        "POST /api/profiles/{p}/genome/findings/{fact_id}/restore",
    );
    e.resource_type = Some("genome_finding".into());
    e.resource_ids = Some(vec![fact_id.to_string()]);
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    Ok(out)
}

/// `GET /profiles/{p}/genome/withdrawn` for one principal: the findings withdrawn now, with their
/// reasons, behind the same gate as the overview; withheld ones are only counted, and for a minor not even that.
pub async fn withdrawn(rt: &Runtime, principal: &Principal, p: &str) -> R<Value> {
    let mut tx = rt.pool.begin().await?;
    let perm = Caller(principal.clone())
        .require(&mut tx, p, Some("read:genome"), None)
        .await?;
    let gate = gate(rt, &mut tx, &perm, principal).await?;
    let (items, hidden) = ownhealth_genome::withdrawal::list_withdrawn(&mut tx, perm.profile.id, gate.minor, |r| {
        withheld_reason(r, &gate).is_some()
    })
    .await?;
    let mut e = event(principal, &perm, "read", "GET /api/profiles/{p}/genome/withdrawn");
    e.resource_type = Some("genome_finding".into());
    e.resource_ids = Some(items.iter().map(|f| py_str(&f["fact_id"])).collect());
    e.rows_out = i32::try_from(items.len()).ok();
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    Ok(json!({"items": items, "withheld": if gate.minor { 0 } else { hidden }}))
}

type Params = Query<HashMap<String, String>>;

async fn genome_withdrawn(State(rt): State<Runtime>, Caller(c): Caller, Path(p): Path<String>) -> R {
    ok(withdrawn(&rt, &c, &p).await?)
}

async fn genome_withdraw(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path((p, fact_id)): Path<(String, String)>,
    Body(body): Body<Map<String, Value>>,
) -> Result<Response, Fail> {
    let reason = match body.get("reason") {
        Some(Value::String(r)) => r.clone(),
        _ => return Err(Error::Invalid("reason: say why the finding is wrong".into()).into()),
    };
    ok(withdraw_finding(&rt, &c, &p, &fact_id, &reason).await?)
}

async fn genome_restore(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path((p, fact_id)): Path<(String, String)>,
    Body(body): Body<Map<String, Value>>,
) -> Result<Response, Fail> {
    let Some(withdrawal_id) = body
        .get("withdrawal_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return Err(Error::Invalid("withdrawal_id: name the withdrawal you reviewed".into()).into());
    };
    ok(restore_finding(&rt, &c, &p, &fact_id, withdrawal_id).await?)
}

async fn genome_overview(State(rt): State<Runtime>, Caller(c): Caller, Path(p): Path<String>, Query(q): Params) -> R {
    ok(overview(&rt, &c, &p, q.get("min_evidence").map(String::as_str)).await?)
}

async fn genome_variant(State(rt): State<Runtime>, Caller(c): Caller, Path(p): Path<String>, Query(q): Params) -> R {
    let params = VariantParams {
        rsid: q.get("rsid").cloned(),
        hgvs: q.get("hgvs").cloned(),
        region: q.get("region").cloned(),
        cursor: q.get("cursor").cloned(),
    };
    let (status, body) = variant(&rt, &c, &p, &params).await?;
    Ok((status, axum::Json(body)).into_response())
}

async fn genome_consent(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path(p): Path<String>,
    Body(body): Body<Map<String, Value>>,
) -> Result<Response, Fail> {
    let mut check = Check::body();
    let ui = lax_bool(&mut check, &body, "ui");
    let agents = lax_bool(&mut check, &body, "agents");
    check.done()?;
    ok(consent(&rt, &c, &p, ui, agents).await?)
}

/// `GET /profiles/{p}/genome/files` for one principal: where each genome dataset on file keeps its raw
/// files (the facts file's own list, and the reads or VCF the run started from when it names them), and
/// which of them OwnHealth holds. Paths only; read:genome, audited like the overview.
pub async fn files(rt: &Runtime, principal: &Principal, p: &str) -> R<Value> {
    let mut tx = rt.pool.begin().await?;
    let perm = Caller(principal.clone())
        .require(&mut tx, p, Some("read:genome"), None)
        .await?;
    let datasets = ownhealth_genome::findings::current_datasets(&mut tx, perm.profile.id, None).await?;
    let mut e = event(principal, &perm, "read", "GET /api/profiles/{p}/genome/files");
    e.resource_type = Some("genome_dataset".into());
    e.src_ids = Some(datasets.iter().map(|d| d.src_id.clone()).collect());
    e.rows_out = i32::try_from(datasets.len()).ok();
    write_audit(&mut tx, &e).await?;
    tx.commit().await?;
    let out: Vec<Value> = datasets.iter().map(ownhealth_genome::findings::files_out).collect();
    Ok(json!({"datasets": out}))
}

async fn genome_files(State(rt): State<Runtime>, Caller(c): Caller, Path(p): Path<String>) -> R {
    ok(files(&rt, &c, &p).await?)
}

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/genome", get(genome_overview))
        .route("/profiles/{p}/genome/files", get(genome_files))
        .route("/profiles/{p}/genome/variant", get(genome_variant))
        .route("/profiles/{p}/genome/consent", post(genome_consent))
        .route("/profiles/{p}/genome/withdrawn", get(genome_withdrawn))
        .route(
            "/profiles/{p}/genome/findings/{fact_id}/withdraw",
            post(genome_withdraw),
        )
        .route("/profiles/{p}/genome/findings/{fact_id}/restore", post(genome_restore))
}

/// The ClinVar diff's history, a submodule router (merged in routes.rs).
pub mod events;
/// The PGx gene grid of the overview.
pub mod pgx;
