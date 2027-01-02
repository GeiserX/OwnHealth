//! MCP resources (`mcp/resources.py`, mcp.md 7). Each read goes through the same rate bucket,
//! permission, fact gate, identity mode, egress budget and audit as a tool call; every result is
//! `cacheScope: private`.
//!
//! | URI                                   | Content                                   | Needs                      |
//! |---------------------------------------|-------------------------------------------|----------------------------|
//! | ownhealth://profiles                  | profiles this token may read              | read:summary on one        |
//! | ownhealth://profile/{id}/status       | get_health_status JSON                    | read:summary               |
//! | ownhealth://profile/{id}/status.md    | its markdown text block                   | read:summary               |
//! | ownhealth://source/{src_id}           | get_source without text                   | the fact's scope           |
//! | ownhealth://rules/{version}           | the rule pack in force                    | a valid token              |
//! | ownhealth://profile/{id}/access-log   | this profile's audit entries, 30 days     | owner or guardian          |
//! | ownhealth://profile/{id}/calculators  | ownhealth.calculators/v1, in token lang   | read:labs                  |
//!
//! `{id}` is a profile's slug (not in minimal mode), `me`, or the opaque handle an answer showed
//! (`profile_<hex>`). Every result leaves through the identity boundary ([`crate::egress`]): a list
//! entry and a read say whether they hold data about a person ([`Resource`], [`ReadKind`]), and only
//! the rule pack does not.

use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::access::{Permission, Principal, accessible_profiles};
use ownhealth_core::audit::{AuditRow, write_audit, write_audit_row};
use ownhealth_core::pyjson::py_date;
use ownhealth_core::text::untrusted;
use ownhealth_core::{Error, Runtime};
use regex::Regex;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::egress::{Admission, Egress, Sealed};
use crate::envelope::{ToolError, collect_src_ids, count_facts, dumps, py_float, query_hash, z_time};
use crate::gate;
use crate::limits::{self, Limits, Usage};
use crate::redact;
use crate::services::Services;
use crate::tools::profiles::newest_results;
use crate::tools::wearables::{days_left_out, newest_day};
use crate::tools::{
    AsOf, Call, DayState, Fail, Meta, begin_snapshot, count_or_find, current_cutoff, finish, majority_of, parse_as_of,
    token_event,
};
use crate::v2_contract;

pub const MINUTE: u64 = 60_000;
pub const DAY: u64 = 86_400_000;
pub const RESOURCE_NOT_FOUND: i32 = -32002;
pub const INVALID_PARAMS: i32 = -32602;

#[allow(clippy::unwrap_used)]
// These resource patterns are source literals.
static PROFILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ownhealth://profile/([a-z0-9_-]+)/(status|status\.md|access-log|calculators)$").unwrap()
});
#[allow(clippy::unwrap_used)]
static SOURCE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ownhealth://source/(src_[a-z0-9_]+)$").unwrap());
#[allow(clippy::unwrap_used)]
static RULES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ownhealth://rules/(.+)$").unwrap());

/// One resources/list entry, as the identity boundary must treat it.
pub enum Resource {
    /// Names or describes a profile: redacted by the token's identity mode.
    Personal(Value),
    /// Shipped reference data (the rule pack): sent as it is.
    Reference(Value),
}

fn resource(uri: String, name: String, mime: &str, description: &str) -> Resource {
    Resource::Personal(json!({"uri": uri, "name": name, "mimeType": mime, "description": description}))
}

/// What one resources/read returns, for the identity boundary ([`crate::egress`]) to frame.
pub struct ResourceRead {
    /// The text sent, as [`Egress`] sealed it: the content as JSON, or the
    /// markdown text block.
    pub body: String,
    pub mime: &'static str,
    pub ttl: u64,
}

/// The profiles this token may reach, each with the name its uris and entries use: the slug, or in
/// minimal mode the opaque handle, in handle order there (slug order would tell the names' order).
fn named_profiles(perms: Vec<Permission>, principal: &Principal, secret: &str) -> Vec<(String, Permission)> {
    if !v2_contract::by_handle_only(principal) {
        return perms.into_iter().map(|p| (p.profile.slug.clone(), p)).collect();
    }
    let mut named: Vec<(String, Permission)> = perms
        .into_iter()
        .filter(|p| p.has_ordinary_grant)
        .map(|p| (v2_contract::minimal_profile_handle(secret, principal, &p), p))
        .collect();
    named.sort_by(|(one, _), (two, _)| one.cmp(two));
    named
}

/// The resources/list entries for this token.
pub async fn list_resources(
    conn: &mut PgConnection,
    svc: &dyn Services,
    principal: &Principal,
    secret: &str,
) -> Result<Vec<Resource>, Error> {
    let mut out = Vec::new();
    let named = named_profiles(accessible_profiles(conn, principal).await?, principal, secret);
    if named.iter().any(|(_, perm)| perm.has("read:summary")) {
        out.push(resource(
            "ownhealth://profiles".into(),
            "profiles".into(),
            "application/json",
            "Profiles this token may read: slug, relationship, age band, data freshness.",
        ));
    }
    out.push(Resource::Reference(json!({
        "uri": format!("ownhealth://rules/{}", svc.rules_version()?),
        "name": "rules",
        "mimeType": "application/json",
        "description": "The rule pack in force, to explain a flag by rule id.",
    })));
    for (slug, perm) in named {
        if perm.has("read:summary") {
            out.push(resource(
                format!("ownhealth://profile/{slug}/status"),
                format!("{slug} status"),
                "application/json",
                "The health status of this profile.",
            ));
            out.push(resource(
                format!("ownhealth://profile/{slug}/status.md"),
                format!("{slug} status (text)"),
                "text/markdown",
                "The health status as markdown.",
            ));
        }
        if perm.has("read:labs") {
            out.push(resource(
                format!("ownhealth://profile/{slug}/calculators"),
                format!("{slug} calculators"),
                "application/json",
                "eGFR (CKD-EPI 2021), FIB-4 and HOMA-IR from recorded labs, each with its formula, citation and inputs, or the reason it was not computed.",
            ));
        }
        if perm.role == "owner" || perm.role == "guardian" {
            out.push(resource(
                format!("ownhealth://profile/{slug}/access-log"),
                format!("{slug} access log"),
                "application/json",
                "Who read this profile, 30 days.",
            ));
        }
    }
    Ok(out)
}

pub fn list_templates() -> Vec<Value> {
    let t = |uri: &str, name: &str, mime: &str, description: &str| json!({"uriTemplate": uri, "name": name, "mimeType": mime, "description": description});
    vec![
        t(
            "ownhealth://source/{src_id}",
            "source",
            "application/json",
            "Where a cited value came from (get_source without text).",
        ),
        t(
            "ownhealth://profile/{id}/status",
            "status",
            "application/json",
            "The health status of one profile.",
        ),
        t(
            "ownhealth://profile/{id}/status.md",
            "status.md",
            "text/markdown",
            "The health status as markdown.",
        ),
        t(
            "ownhealth://profile/{id}/access-log",
            "access-log",
            "application/json",
            "This profile's audit entries, 30 days.",
        ),
        t(
            "ownhealth://profile/{id}/calculators",
            "calculators",
            "application/json",
            "Published formulas run on this profile's recorded labs, with citations and inputs.",
        ),
    ]
}

fn profile_source_uri(uri: &str) -> Option<&str> {
    uri.strip_prefix("ownhealth://source/")
        .filter(|id| crate::tools::source::is_profile_source(id))
}

/// An MCP error of a resource read: (code, message).
pub type ReadError = (i32, String);

#[allow(clippy::too_many_arguments)]
async fn make_call<'c>(
    conn: &'c mut PgConnection,
    rt: &'c Runtime,
    svc: &'c dyn Services,
    principal: &'c Principal,
    perm: Option<Permission>,
    args: Map<String, Value>,
    tool: &str,
    usage: Usage,
    lim: Limits,
) -> Result<Call<'c>, Fail> {
    let as_of = parse_as_of(None)?;
    let at = current_cutoff(&mut *conn).await?;
    let majority = crate::tools::majority_of(&mut *conn, perm.as_ref()).await?;
    Ok(Call {
        conn,
        rt,
        svc,
        principal,
        perm,
        args,
        as_of: AsOf {
            day: as_of.day,
            at: Some(at),
            label: as_of.label,
        },
        lang: ownhealth_core::langs::mcp_lang(&principal.lang).into(),
        units: principal.units.clone(),
        mode: redact::stricter(&principal.identity_mode, None),
        offset: 0,
        inner_cursor: None,
        usage,
        limits: lim,
        tool: tool.into(),
        majority,
        family_history: None,
        state: None,
    })
}

async fn profiles(conn: &mut PgConnection, principal: &Principal, secret: &str) -> Result<Value, Fail> {
    let today = limits::today(&mut *conn).await?;
    let mut items = Vec::new();
    let perms = accessible_profiles(&mut *conn, principal).await?;
    for (slug, perm) in named_profiles(perms, principal, secret) {
        if !perm.has("read:summary") {
            continue;
        }
        let p = &perm.profile;
        let mut fresh = Map::new();
        for (label, date) in newest_results(&mut *conn, &perm, None).await? {
            fresh.insert(label.into(), json!(date.map(|d| py_date(&d))));
        }
        if perm.has("read:wearables") {
            let d = newest_day(&mut *conn, &perm, None).await?;
            fresh.insert("wearables".into(), json!(d.map(|d| py_date(&d))));
        }
        let mut scopes: Vec<&String> = perm.scopes.iter().collect();
        scopes.sort();
        let mut item = Map::new();
        item.insert("slug".into(), json!(slug));
        item.insert("relationship".into(), json!(p.relationship));
        item.insert("role".into(), json!(perm.role));
        item.insert("age_band".into(), json!(redact::age_band(p.age_on(today))));
        item.insert("scopes".into(), json!(scopes));
        item.insert("data_freshness".into(), Value::Object(fresh));
        item.insert("default".into(), json!(Some(p.id) == principal.default_profile));
        if principal.identity_mode == "full" {
            item.insert("display_name".into(), json!(p.display_name));
        }
        items.push(Value::Object(item));
    }
    if items.is_empty() {
        return Err(tool_err("scope_missing", "needs read:summary"));
    }
    Ok(json!({"profiles": items}))
}

/// The access log as the agent behind `token` reads it. How many rows a call gave or kept back shows only for its own
/// calls: the numbers of the person and of other agents count rows this agent may not see (#625).
async fn access_log(conn: &mut PgConnection, perm: &Permission, token: Option<Uuid>) -> Result<Value, Error> {
    type Row = (
        bool,
        DateTime<Utc>,
        String,
        Option<String>,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<i32>,
        Option<Value>,
        Option<String>,
    );
    // an entry about a minor's genome shows no count (#561)
    let aom = ownhealth_core::access::majority(&mut *conn, perm.profile.household_id).await?;
    let minor = perm.profile.is_minor(ownhealth_core::access::today(), aom);
    // a trace of the cycle history shows only to a token that reads it on this profile
    let sql = format!(
        "select coalesce(actor_kind = 'token' and token_id = $3, false), ts, actor_kind, client, via, action, tool, \
         result_kind, rows_out, withheld, resource_type from {} \
         where profile_id = $1 and ts > now() - interval '30 days' order by id desc limit 200",
        ownhealth_core::cycle_reach::audit_rows_sql("e", "$2")
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .bind(ownhealth_core::cycle_reach::readers(std::slice::from_ref(perm)))
        .bind(token)
        .fetch_all(&mut *conn)
        .await?;
    let mut entries = Vec::new();
    for (own, ts, actor_kind, client, via, action, tool, result_kind, rows_out, withheld, about) in rows {
        let client = match client.as_deref().filter(|c| !c.is_empty()) {
            Some(c) => untrusted(Some(c), "person_note")?,
            None => Value::Null,
        };
        let mut entry = json!({
            "ts": z_time(&ts),
            "actor_kind": actor_kind,
            "client": client,
            "via": via,
            "action": action,
            "tool": tool,
            "result_kind": result_kind,
            "rows_out": rows_out.filter(|_| own),
            "withheld": withheld.filter(|_| own),
        });
        if minor {
            ownhealth_core::audit::show_for_a_minor(&mut entry, about.as_deref());
        }
        entries.push(entry);
    }
    Ok(json!({"entries": entries, "days": 30}))
}

/// `uri.split("/")[2]`.
fn resource_type(uri: &str) -> Option<String> {
    uri.split('/').nth(2).map(str::to_string)
}

fn tool_err(code: &str, message: &str) -> Fail {
    Fail::Tool(Box::new(ToolError::new(code, message, None)))
}

/// Whether `uri` names shipped reference data only (the rule pack), whose read holds no fact about
/// a person: its boundary needs no household names ([`Egress::reference_only`]).
pub fn is_reference(uri: &str) -> bool {
    RULES_RE.is_match(uri)
}

/// One resources/read, sealed before it is charged, or an MCP error.
pub async fn read(
    rt: &Runtime,
    svc: &dyn Services,
    uri: &str,
    principal: &Principal,
    meta: &Meta,
) -> Result<Sealed, ReadError> {
    let internal = |e: Error| -> ReadError {
        tracing::error!(error = %e, "resources/read failed");
        (-32603, "Internal error".into())
    };
    let token_id = principal.token_id.unwrap_or_default();
    let Admission {
        limits: lim,
        day,
        wait,
        gone,
        egress,
    } = Admission::take(rt, principal, is_reference(uri))
        .await
        .map_err(internal)?;
    // a throttled read still counts as a call and leaves a denied audit row, as a throttled
    // tools/call does; only its answer differs
    let throttled = wait.map(|w| (INVALID_PARAMS, format!("rate_limited: retry in {} s", py_float(w))));
    // the audit row, the answer and the error of a read whose last commit was not confirmed: the database may have
    // carried it out, as with a tool call
    let mut unheard: Option<(AuditRow, ResourceRead, Error)> = None;
    let outcome = if gone {
        Err(tool_err("scope_missing", "The token was deleted."))
    } else if throttled.is_some() {
        Err(tool_err("rate_limited", "Too many calls for this token."))
    } else {
        let read = Read {
            rt,
            svc,
            uri,
            principal,
            meta,
            lim,
            day,
            before: &egress,
        };
        match read.run().await {
            Ok((tx, v, row)) => match tx.commit().await {
                Ok(()) => Ok(v),
                Err(e) => {
                    tracing::warn!(error = %e, "resources/read: its last commit was not confirmed");
                    unheard = Some((row, v, Error::Db(e)));
                    // what the read failed with is told only once its row is known to be missing
                    Err(tool_err("internal_error", "The read failed inside OwnHealth."))
                }
            },
            Err(f) => Err(f),
        }
    };
    let refusal = match outcome {
        Ok(v) => return Ok(egress.resource(uri, v)),
        Err(Fail::Tool(t)) => Ok(t.code),
        Err(Fail::Core(Error::AccessDenied { code, .. })) => Ok(code),
        Err(Fail::Core(e)) => Err(e),
    };
    let row = unheard.as_ref().map(|(row, ..)| *row);
    let (mut tx, counted, stored) = count_or_find(rt, token_id, day, None, row).await.map_err(internal)?;
    let refusal = match unheard {
        // the read is stored with its count and its audit row, and the second count goes with `tx`
        Some((_, v, _)) if stored => return Ok(egress.resource(uri, v)),
        Some((.., failed)) => Err(failed),
        None => refusal,
    };
    let refusal = match refusal {
        // The token is gone, maybe with its profile: whatever ended the read, this is why.
        _ if !counted => Ok("scope_missing".to_string()),
        other => other,
    };
    let mut e = token_event(principal, meta, "resources/read".into());
    e.resource_type = if uri.matches('/').count() >= 2 {
        resource_type(uri)
    } else {
        None
    };
    if profile_source_uri(uri).is_some() {
        e.client = None;
    } else {
        e.resource_ids = Some(vec![uri.chars().take(200).collect()]);
    }
    // a read that failed inside leaves its row too, as a tool call does
    e.result_kind = Some(if refusal.is_ok() { "denied" } else { "error" }.into());
    write_audit(&mut tx, &e).await.map_err(internal)?;
    tx.commit().await.map_err(|e| internal(Error::Db(e)))?;
    let code = refusal.map_err(internal)?;
    if counted && let Some(t) = throttled {
        return Err(t);
    }
    // one answer for every refusal, so a uri never tells whether its target exists
    Err((
        RESOURCE_NOT_FOUND,
        format!("Resource not available to this token ({code})."),
    ))
}

/// One read's fixed parts.
struct Read<'r> {
    rt: &'r Runtime,
    svc: &'r dyn Services,
    uri: &'r str,
    principal: &'r Principal,
    meta: &'r Meta,
    lim: Limits,
    day: NaiveDate,
    /// The names and handles from before the read.
    before: &'r Egress,
}

/// A content that is ready but not yet paid for: it goes out only after [`Read::settle`].
struct Content {
    content: Value,
    body: String,
    mime: &'static str,
    ttl: u64,
    profile_id: Option<Uuid>,
    state: Option<DayState>,
}

impl Read<'_> {
    /// Whether the content puts wearable days beside the imports they came from, or leaves days out because of
    /// theirs: such a read takes all its data from one state of the store, as those tools do (issue 610).
    fn reads_one_state(&self) -> bool {
        self.uri == "ownhealth://profiles" || PROFILE_RE.captures(self.uri).is_some_and(|m| &m[2] != "access-log")
    }

    /// The read in its last transaction, not yet committed, with its audit row, or why it was refused or failed with
    /// nothing written.
    async fn run(&self) -> Result<(Transaction<'static, Postgres>, ResourceRead, AuditRow), Fail> {
        let pool = &self.rt.pool;
        let (mut tx, content) = if self.reads_one_state() {
            let mut snapshot = begin_snapshot(pool).await?;
            let content = self.content(&mut snapshot).await?;
            snapshot.commit().await?;
            (pool.begin().await?, content)
        } else {
            let mut tx = pool.begin().await?;
            let content = self.content(&mut tx).await?;
            (tx, content)
        };
        let (read, row) = self.settle(&mut tx, content).await?;
        Ok((tx, read, row))
    }

    /// The boundary this read of `asked`'s data leaves through ([`Egress::after`]).
    async fn egress(&self, conn: &mut PgConnection, asked: Option<&Permission>) -> Result<Egress, Error> {
        Egress::after(conn, &self.rt.settings.secret_key, self.principal, self.before, asked).await
    }

    /// Check the access, read and render.
    async fn content(&self, conn: &mut PgConnection) -> Result<Content, Fail> {
        let Read {
            rt,
            svc,
            uri,
            principal,
            lim,
            day,
            ..
        } = *self;
        let usage = limits::usage(&mut *conn, principal.token_id.unwrap_or_default(), day).await?;
        let mut mime = "application/json";
        let mut ttl = MINUTE;
        let mut markdown = None;
        let mut profile_id = None;
        let mut state = None;
        let content: Sealed;
        let qhash = || {
            query_hash(&[
                json!(uri),
                json!(principal.token_id.map_or_else(|| "None".to_string(), |t| t.to_string())),
            ])
        };
        let secret = rt.settings.secret_key.clone();
        if uri == "ownhealth://profiles" {
            let read = profiles(&mut *conn, principal, &secret).await?;
            content = self.egress(&mut *conn, None).await?.personal(read);
        } else if let Some(m) = RULES_RE.captures(uri) {
            if m[1] != svc.rules_version()? {
                return Err(tool_err("unknown", "no such rule pack version"));
            }
            // the files in force, local overrides included
            content = Sealed::reference(svc.rule_pack()?);
            ttl = DAY;
        } else if let Some(m) = SOURCE_RE.captures(uri) {
            let src_id = m[1].to_string();
            let mut args = Map::new();
            args.insert("src_id".into(), json!(src_id));
            let mut call = make_call(&mut *conn, rt, svc, principal, None, args, "get_source", usage, lim).await?;
            let answer = crate::tools::source::source_data(&mut call, &src_id, false).await?;
            let resolved_profile = answer.audit_profile_id;
            let egress = self.egress(&mut *call.conn, call.perm.as_ref()).await?;
            let (env, _) = finish(&mut call, answer, &qhash(), &secret, &egress).await?;
            profile_id = resolved_profile.or_else(|| call.perm.as_ref().map(|p| p.profile.id));
            content = env;
            ttl = DAY;
        } else if let Some(m) = PROFILE_RE.captures(uri) {
            let what = m[2].to_string();
            // a slug, or the handle an answer named the profile by
            let perm = v2_contract::named_profile(&mut *conn, principal, &secret, &m[1]).await?;
            if v2_contract::is_profile_handle(&m[1]) {
                // a handle opens a profile through an ordinary grant only, as every tool that takes
                // one does (`v2_contract::require_profile`): an emergency grant row alone reads nothing
                if !perm.has_ordinary_grant {
                    return Err(v2_contract::profile_not_granted().into());
                }
                // a read through the emergency scopes an open request adds counts, as
                // `access::require` counts it for a slug
                perm.record_read(&[]);
            }
            let slug = perm.profile.slug.clone();
            profile_id = Some(perm.profile.id);
            if what == "access-log" {
                if perm.role != "owner" && perm.role != "guardian" {
                    return Err(tool_err("scope_missing", "owner or guardian only"));
                }
                let read = access_log(&mut *conn, &perm, principal.token_id).await?;
                content = self.egress(&mut *conn, Some(&perm)).await?.personal(read);
            } else if what == "calculators" {
                if !perm.has("read:labs") {
                    return Err(tool_err("scope_missing", "needs read:labs"));
                }
                // as_of is the day the tools default to; the token's identity mode makes the dates
                // relative before the words are filled in, as every tool answer does
                let as_of = ownhealth_core::access::today();
                // the risk results read conditions, medicines and vitals only under their own scopes
                let majority = majority_of(&mut *conn, Some(&perm)).await?;
                let policy = gate::genome_gate(&perm, as_of, majority);
                let left_out = days_left_out(&mut *conn, &perm, policy, as_of, None).await?;
                let (pid, scopes) = (perm.profile.id, &perm.scopes);
                let doc = ownhealth_rules::calc::document_without(&mut *conn, pid, as_of, scopes, &left_out).await?;
                let mode = redact::stricter(&principal.identity_mode, None);
                let lang = if principal.lang == "en" { "en" } else { "es" };
                let read = ownhealth_rules::calc::render(&redact::apply(doc, &mode, as_of, &[]), lang)?;
                content = self.egress(&mut *conn, Some(&perm)).await?.personal(read);
            } else {
                if !perm.has("read:summary") {
                    return Err(tool_err("scope_missing", "needs read:summary"));
                }
                let mut args = Map::new();
                args.insert("profile".into(), json!(slug));
                let mut call = make_call(
                    &mut *conn,
                    rt,
                    svc,
                    principal,
                    Some(perm),
                    args,
                    "get_health_status",
                    usage,
                    lim,
                )
                .await?;
                let answer = crate::tools::status::get_health_status(&mut call).await?;
                let egress = self.egress(&mut *call.conn, call.perm.as_ref()).await?;
                let (env, text_block) = finish(&mut call, answer, &qhash(), &secret, &egress).await?;
                if what == "status.md" {
                    markdown = Some(text_block);
                    mime = "text/markdown";
                }
                state = call.state.take();
                content = env;
            }
        } else {
            return Err(tool_err("unknown", "unknown resource"));
        }
        // the budget, the usage and the audit row count the text the client gets
        let content = content.into_value();
        let body = markdown.unwrap_or_else(|| dumps(&content));
        Ok(Content {
            content,
            body,
            mime,
            ttl,
            profile_id,
            state,
        })
    }

    /// Check the day's budget, count the read and write its audit row, or refuse it.
    async fn settle(&self, conn: &mut PgConnection, ready: Content) -> Result<(ResourceRead, AuditRow), Fail> {
        let Read {
            svc,
            uri,
            principal,
            meta,
            lim,
            day,
            ..
        } = *self;
        let token_id = principal.token_id.unwrap_or_default();
        let Content {
            content,
            body,
            mime,
            ttl,
            profile_id,
            state,
        } = ready;
        if let Some(state) = &state {
            state.store(&mut *conn, svc).await?;
        }
        let facts = count_facts(&content) as i64;
        let nbytes = body.len() as i64;
        let usage = limits::lock_usage(&mut *conn, token_id, day).await?;
        if usage.facts + facts > lim.egress_facts_per_day || usage.bytes + nbytes > lim.egress_bytes_per_day {
            return Err(tool_err("egress_budget_exhausted", "daily budget used up"));
        }
        limits::add_usage(
            &mut *conn,
            token_id,
            day,
            Usage {
                calls: 1,
                facts,
                bytes: nbytes,
                ..Usage::default()
            },
        )
        .await?;
        let mut e = token_event(principal, meta, "resources/read".into());
        e.resource_type = resource_type(uri);
        e.resource_ids = Some(vec![uri.chars().take(200).collect()]);
        e.profile_id = profile_id;
        if let Some(src_id) = profile_source_uri(uri) {
            e.client = None;
            e.src_ids = Some(vec![src_id.into()]);
        } else if let Some(m) = SOURCE_RE.captures(uri) {
            // the source a read opened, as `get_source` records it (issue 553)
            e.src_ids = Some(vec![m[1].to_string()]);
        } else {
            let srcs: Vec<String> = collect_src_ids(&content).into_iter().take(500).collect();
            e.src_ids = (!srcs.is_empty()).then_some(srcs);
        }
        e.rows_out = Some(i32::try_from(facts).unwrap_or(i32::MAX));
        e.bytes_out = Some(i32::try_from(nbytes).unwrap_or(i32::MAX));
        let row = write_audit_row(&mut *conn, &e).await?;
        Ok((ResourceRead { body, mime, ttl }, row))
    }
}
