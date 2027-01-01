//! Lane I: `api/core.py`. Who am I, which profiles can I see, where did a value come from.
//!
//! ```text
//! GET /api/me                  the user, household, auth kind, profiles, open review count, features
//! GET /api/profiles            the profile summaries alone
//! GET /api/sources/{src_id}    provenance of one value (?include_text=true adds the page text)
//! ```

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_auth::household::can_manage;
use ownhealth_core::access::{
    Permission, Principal, PrincipalKind, accessible_profiles, effective_permission, env_majority, majority,
};
use ownhealth_core::audit::{AuditEvent, write_audit_at};
use ownhealth_core::documents::{
    digest_starts, document_is_sensitive, document_profile_scope, file_opens, file_opens_anywhere, files_open,
    http_genome_document_refusal, manifest_digest, names_file_digest, names_open_file,
};
use ownhealth_core::observations::{category_scope, observation_history};
use ownhealth_core::provenance::{ResolvedSrc, SUPERSEDABLE_FACT_TABLES, resolve_sources};
use ownhealth_core::{Error, Runtime};
use ownhealth_mcp::gate::{self, Why};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection, Row};
use uuid::Uuid;

use crate::error::ApiError;
use crate::routes::auth::{Fail, R};
use crate::validate::{Params, bool_param, pydantic_datetimes};

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/me", get(me))
        .route("/profiles", get(profiles))
        .route("/sources/{src_id}", get(source))
}

/// Python's `date.today()`: the server's local date.
pub fn local_today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

/// One profile as the UI's profile switcher reads it.
pub fn profile_summary(perm: &Permission, principal: &Principal, on: NaiveDate, age_of_majority: i32) -> Value {
    let p = &perm.profile;
    let initials: String = p
        .display_name
        .split_whitespace()
        .take(2)
        .filter_map(|w| w.chars().next())
        .collect::<String>()
        .to_uppercase();
    let mut scopes: Vec<&String> = perm.read_scopes().iter().collect();
    scopes.sort();
    let mut own_scopes: Vec<&String> = perm.own_scopes.iter().collect();
    own_scopes.sort();
    json!({
        "id": p.id,
        "slug": p.slug,
        "display_name": p.display_name,
        "initials": initials,
        "role": perm.role,
        "can_manage": principal.household_id == Some(p.household_id) && can_manage(perm),
        "relationship": p.relationship,
        "age": p.age_on(on),
        "sex_at_birth": p.sex_at_birth,
        "country": p.country,
        "is_minor": p.is_minor(on, age_of_majority),
        "is_self": p.user_id.is_some() && p.user_id == principal.user_id,
        "unit_pref": p.unit_pref,
        "genome_sensitive_ui": p.genome_sensitive_ui,
        "scopes": scopes,
        // without what emergency access adds: an export reads with these alone
        "own_scopes": own_scopes,
        "break_glass": perm.break_glass,
        // The upload route checks the same rule on the caller's own grant.
        "archive_intake": ownhealth_core::archive::may_intake(perm),
    })
}

fn relationship_rank(r: Option<&str>) -> u8 {
    match r {
        Some("self") => 0,
        Some("partner") => 1,
        Some("child") => 2,
        Some("parent") => 3,
        Some("sibling") => 4,
        _ => 5,
    }
}

/// The age of majority of the household these profiles belong to (a caller sees one household).
pub async fn household_majority(conn: &mut sqlx::PgConnection, perms: &[Permission]) -> Result<i32, Error> {
    match perms.first() {
        Some(p) => majority(conn, p.profile.household_id).await,
        None => Ok(env_majority()),
    }
}

/// The caller first, then the household as the mockup lists it: partner, children, parents, sisters and
/// brothers, others.
pub fn summaries(perms: &[Permission], principal: &Principal, age_of_majority: i32) -> Vec<Value> {
    let today = ownhealth_core::access::today();
    let mut rows: Vec<(bool, u8, String, Value)> = perms
        .iter()
        .map(|p| {
            let v = profile_summary(p, principal, today, age_of_majority);
            let is_self = v["is_self"].as_bool().unwrap_or(false);
            (
                !is_self,
                relationship_rank(p.profile.relationship.as_deref()),
                p.profile.display_name.clone(),
                v,
            )
        })
        .collect();
    rows.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    rows.into_iter().map(|r| r.3).collect()
}

async fn me(State(rt): State<Runtime>, caller: crate::Caller) -> Result<Json<Value>, ApiError> {
    let principal = &caller.0;
    let mut tx = rt.pool.begin().await?;
    let user = sqlx::query(
        "select u.id, u.display_name, u.locale, h.id as household_id, h.name as household_name \
         from app_user u join household h on h.id = u.household_id where u.id = $1",
    )
    .bind(principal.user_id)
    .fetch_optional(&mut *tx)
    .await?
    // Python failed with a TypeError here: a 500
    .ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "Internal error."))?;
    let household_id: Uuid = user.try_get("household_id")?;
    let perms = accessible_profiles(&mut tx, principal).await?;
    let reviewable: Vec<&Permission> = perms.iter().filter(|p| p.can("review")).collect();
    let open = super::review::count_shown(&mut tx, household_id, &reviewable).await?;
    let aom = majority(&mut tx, household_id).await?;
    tx.commit().await?;
    Ok(Json(json!({
        "user": {
            "id": user.try_get::<Uuid, _>("id")?,
            "display_name": user.try_get::<String, _>("display_name")?,
            "locale": user.try_get::<Option<String>, _>("locale")?,
        },
        "household": {"id": household_id, "name": user.try_get::<String, _>("household_name")?},
        "auth": {"kind": principal.kind},
        "profiles": summaries(&perms, principal, aom),
        "review_open": open,
        "demo": rt.settings.demo,
        // what this install turns on, so a page says a feature is off before anyone fills its form
        "features": ownhealth_core::features::report(&rt.settings),
    })))
}

async fn profiles(State(rt): State<Runtime>, caller: crate::Caller) -> Result<Json<Value>, ApiError> {
    let mut tx = rt.pool.begin().await?;
    let perms = accessible_profiles(&mut tx, &caller.0).await?;
    let aom = household_majority(&mut tx, &perms).await?;
    tx.commit().await?;
    Ok(Json(Value::Array(summaries(&perms, &caller.0, aom))))
}

pub(crate) fn unknown_source() -> Fail {
    Fail::Api(ApiError::new(StatusCode::NOT_FOUND, "unknown", "Unknown source."))
}

struct AuthorizedSource {
    resolved: ResolvedSrc,
    profile_id: Uuid,
    perm: Permission,
    document_id: Option<Uuid>,
}

enum SourceAccess {
    Allowed(Box<AuthorizedSource>),
    Denied(Fail),
}

pub(crate) async fn visible_sources(
    conn: &mut PgConnection,
    principal: &Principal,
    src_ids: &[&str],
) -> ownhealth_core::Result<HashSet<String>> {
    Ok(allowed(authorize_http_sources(conn, principal, src_ids, false).await?))
}

fn allowed(results: HashMap<String, SourceAccess>) -> HashSet<String> {
    results
        .into_iter()
        .filter_map(|(id, result)| matches!(result, SourceAccess::Allowed(_)).then_some(id))
        .collect()
}

/// The sources of `src_ids` this caller can open, for an answer that names them: a source that only
/// emergency access opens is recorded as an emergency use, as opening it directly would be. A source
/// the caller's own grant opens records nothing.
pub(crate) async fn visible_sources_recorded(
    conn: &mut PgConnection,
    principal: &Principal,
    src_ids: &[&str],
) -> ownhealth_core::Result<HashSet<String>> {
    let effective = authorize_http_sources(conn, principal, src_ids, false).await?;
    let own = allowed(authorize_http_sources(conn, principal, src_ids, true).await?);
    let mut out = HashSet::new();
    for (id, access) in effective {
        if let SourceAccess::Allowed(source) = access {
            if !own.contains(&id) {
                source.perm.read_scopes();
            }
            out.insert(id);
        }
    }
    Ok(out)
}

/// The sources of `src_ids` the caller's own grant opens, without emergency access: what a change
/// may cite, and which earlier citations it keeps because its writer cannot open them.
pub(crate) async fn own_sources(
    conn: &mut PgConnection,
    principal: &Principal,
    src_ids: &[&str],
) -> ownhealth_core::Result<HashSet<String>> {
    Ok(allowed(authorize_http_sources(conn, principal, src_ids, true).await?))
}

async fn authorize_http_source(
    conn: &mut PgConnection,
    principal: &Principal,
    src_id: &str,
) -> ownhealth_core::Result<SourceAccess> {
    Ok(authorize_http_sources(conn, principal, &[src_id], false)
        .await?
        .remove(src_id)
        .unwrap_or_else(|| SourceAccess::Denied(unknown_source())))
}

fn source_uuid(fields: &Map<String, Value>, key: &str) -> Option<Uuid> {
    fields
        .get(key)
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// `own_only`: decide with the caller's own grant, without emergency access.
async fn authorize_http_sources(
    conn: &mut PgConnection,
    principal: &Principal,
    src_ids: &[&str],
    own_only: bool,
) -> ownhealth_core::Result<HashMap<String, SourceAccess>> {
    let mut by_profile: HashMap<Uuid, Vec<(String, ResolvedSrc)>> = HashMap::new();
    for (id, resolved) in resolve_sources(conn, src_ids).await? {
        if let Some(profile_id) = resolved.profile_id {
            by_profile.entry(profile_id).or_default().push((id, resolved));
        }
    }
    let mut results = HashMap::new();
    for (profile_id, sources) in by_profile {
        let perm = match effective_permission(&mut *conn, principal, profile_id).await {
            Ok(p) if own_only => p.own_only(),
            Ok(p) => p,
            Err(Error::AccessDenied { .. } | Error::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        // The scope of the fact behind the source decides, as in MCP get_source.
        if !gate::READ_SCOPES.iter().any(|s| perm.has(s)) {
            continue;
        }
        let consent = match principal.kind {
            PrincipalKind::Token => perm.profile.genome_sensitive_agents,
            _ => perm.profile.genome_sensitive_ui,
        };
        let g = gate::GenomeGate {
            include_sensitive: consent && perm.may_read_sensitive("read:genome"),
            minor: perm.profile.is_minor(
                ownhealth_core::access::today(),
                majority(&mut *conn, perm.profile.household_id).await?,
            ),
        };
        let ids: Vec<_> = sources.iter().map(|(id, _)| id.clone()).collect();
        let hidden = gate::hidden_reasons(&mut *conn, &perm, g, &ids).await?;
        let mut allowed = Vec::new();
        let mut files = Vec::new();
        for (id, resolved) in sources {
            match hidden.get(&id) {
                Some(Why::Scope(label)) if label != "genome" => {
                    let error = Error::access_denied("insufficient_scope", format!("This needs read:{label}."));
                    results.insert(id, SourceAccess::Denied(error.into()));
                    continue;
                }
                Some(_) => continue,
                None => {}
            }
            let document_id = source_uuid(&resolved.src, "document_id");
            if let Some(doc_id) = document_id {
                // The gate hides all sources on documents outside the source's profile.
                let doc_profile = resolved.document.as_ref().and_then(|d| source_uuid(d, "profile_id"));
                if doc_profile != Some(profile_id) {
                    continue;
                }
                if resolved.facts.is_empty() {
                    files.push(doc_id);
                }
            }
            allowed.push((id, resolved, document_id));
        }
        let open = files_open(conn, &perm, &files).await?;
        for (id, resolved, document_id) in allowed {
            if resolved.facts.is_empty() && document_id.is_some_and(|doc| !open.contains(&doc)) {
                continue;
            }
            results.insert(
                id,
                SourceAccess::Allowed(Box::new(AuthorizedSource {
                    resolved,
                    profile_id,
                    perm: perm.clone(),
                    document_id,
                })),
            );
        }
    }
    Ok(results)
}

async fn redact_hidden_source_fact_reasons(
    conn: &mut PgConnection,
    principal: &Principal,
    facts: &mut [Map<String, Value>],
) -> ownhealth_core::Result<()> {
    let mut by_table: HashMap<&str, Vec<(usize, Uuid)>> = HashMap::new();
    for (index, fact) in facts.iter().enumerate() {
        if fact.get("status").and_then(Value::as_str) != Some("superseded")
            || fact.get("status_reason").is_none_or(Value::is_null)
        {
            continue;
        }
        let Some(table) = fact
            .get("table")
            .and_then(Value::as_str)
            .and_then(|t| SUPERSEDABLE_FACT_TABLES.iter().find(|k| **k == t).copied())
        else {
            continue;
        };
        if let Some(id) = source_uuid(fact, "id") {
            by_table.entry(table).or_default().push((index, id));
        }
    }
    let mut successor_sources = Vec::new();
    for (table, candidates) in by_table {
        let ids: Vec<Uuid> = candidates.iter().map(|(_, id)| *id).collect();
        let sql = format!("select supersedes, src_id from {table} where supersedes = any($1)");
        let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(ids)
            .fetch_all(&mut *conn)
            .await?;
        let mut successors = HashMap::<Uuid, Vec<Option<String>>>::new();
        for (id, src_id) in rows {
            successors.entry(id).or_default().push(src_id);
        }
        for (index, id) in candidates {
            for src_id in successors.get(&id).into_iter().flatten() {
                successor_sources.push((index, src_id.clone()));
            }
        }
    }
    let mut src_ids: Vec<&str> = successor_sources.iter().filter_map(|(_, id)| id.as_deref()).collect();
    src_ids.sort_unstable();
    src_ids.dedup();
    let visible = visible_sources(&mut *conn, principal, &src_ids).await?;
    for (index, src_id) in successor_sources {
        if src_id.as_ref().is_none_or(|id| !visible.contains(id)) {
            facts[index].insert("status_reason".into(), Value::Null);
        }
    }
    Ok(())
}

/// Whether the caller opens this file's pages now: the file route's own rules, on the profile the file
/// is on today. Emergency access to another profile than `perm`'s opens nothing here.
async fn printed_file_opens(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    document_id: Uuid,
) -> Result<bool, ApiError> {
    if !file_opens_anywhere(&mut *conn, perm, document_id).await? {
        return Ok(false);
    }
    match super::documents::visible_document(conn, principal, document_id, None, false).await {
        Ok(_) => Ok(true),
        Err(e) if matches!(e.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Where a corrected value came from, as far back as the caller may read.
#[derive(Default)]
struct Trail {
    /// The document and place of the nearest earlier version read from a page.
    printed: Option<Value>,
    /// Each edit, oldest first.
    corrections: Vec<Value>,
    /// The sources of the versions told, newest first.
    src_ids: Vec<String>,
}

/// Follow the versions behind an observation's source back from the one that cites it. Each version
/// and the printed page's file are checked at this read. The first version the caller may not see
/// ends the way back, and nothing in the answer says that there was one.
async fn trail(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    resolved: &ResolvedSrc,
) -> Result<Trail, ApiError> {
    let mut out = Trail::default();
    let cited: Vec<Uuid> = resolved
        .facts
        .iter()
        .filter(|f| f.get("table").and_then(Value::as_str) == Some("observation"))
        .filter_map(|f| source_uuid(f, "id"))
        .collect();
    let Some(first) = cited.first() else {
        return Ok(out);
    };
    let mut versions = observation_history(&mut *conn, *first).await?;
    let places: Vec<usize> = cited
        .iter()
        .filter_map(|id| versions.iter().position(|v| source_uuid(v, "id") == Some(*id)))
        .collect();
    // a source of several separate results has no one history to tell
    if places.len() != cited.len() {
        return Ok(out);
    }
    versions.truncate(places.into_iter().max().map_or(0, |last| last + 1));
    // Newest first, one step per source: a re-derivation keeps the source of the version it
    // replaces, so it is no edit. The step keeps the time its first version was recorded.
    let mut steps: Vec<Map<String, Value>> = Vec::new();
    for version in versions.into_iter().rev() {
        match steps.last_mut() {
            Some(step) if step.get("src_id") == version.get("src_id") => {
                step.insert(
                    "recorded_at".into(),
                    version.get("recorded_at").cloned().unwrap_or(Value::Null),
                );
            }
            _ => steps.push(version),
        }
    }
    let earlier: Vec<&str> = steps
        .iter()
        .skip(1)
        .filter_map(|v| v.get("src_id").and_then(Value::as_str))
        .collect();
    if earlier.is_empty() {
        return Ok(out);
    }
    let visible = visible_sources(&mut *conn, principal, &earlier).await?;
    let sources = resolve_sources(&mut *conn, &earlier).await?;
    let has_page = |src: &Map<String, Value>| src.get("page_no").and_then(Value::as_i64).is_some_and(|n| n != 0);
    // a value read from a page itself needs no way back to one
    let mut found_page = has_page(&resolved.src);
    for pair in steps.windows(2) {
        let (newer, older) = (&pair[0], &pair[1]);
        let Some(src_id) = older.get("src_id").and_then(Value::as_str) else {
            break;
        };
        let Some(source) = sources.get(src_id) else { break };
        let document = source.document.as_ref();
        let document_id = document.and_then(|d| source_uuid(d, "id"));
        if !visible.contains(src_id) {
            // The gate hides a source whose file moved to another profile. The version still reads for
            // a caller who may read the value here and opens the file there.
            let moved = document.is_some_and(|d| source_uuid(d, "profile_id") != Some(perm.profile.id));
            let scope = category_scope(older.get("category").and_then(Value::as_str).unwrap_or_default());
            // gate: labels of an observation, never a relative's
            let labels = older.get("sensitivity").and_then(Value::as_array);
            let plain = labels.is_some_and(Vec::is_empty);
            let opens = match document_id {
                Some(id) if moved && perm.has(scope) && (plain || perm.may_read_sensitive(scope)) => {
                    printed_file_opens(&mut *conn, principal, perm, id).await?
                }
                _ => false,
            };
            if !opens {
                break;
            }
        }
        let field = |v: &Map<String, Value>, k: &str| v.get(k).cloned().unwrap_or(Value::Null);
        let reading =
            |v: &Map<String, Value>| json!({"value": field(v, "printed_value"), "unit": field(v, "printed_unit")});
        let mut edit = json!({
            "recorded_at": field(newer, "recorded_at"),
            "reason": field(older, "status_reason"),
            "from": reading(older),
            "to": reading(newer),
        });
        pydantic_datetimes(&mut edit, &["recorded_at"]);
        out.corrections.push(edit);
        out.src_ids.push(src_id.to_string());
        if !found_page
            && let (Some(d), Some(id)) = (document, document_id)
            && has_page(&source.src)
        {
            found_page = true;
            if printed_file_opens(&mut *conn, principal, perm, id).await? {
                out.printed = Some(json!({
                    "document": {
                        "id": id,
                        "doc_type": field(d, "doc_type"),
                        "mime": field(d, "mime"),
                        "pages": field(d, "pages"),
                    },
                    "location": {
                        "page": field(&source.src, "page_no"),
                        "bbox": field(&source.src, "bbox"),
                        "units": "pt",
                    },
                }));
            }
        }
    }
    out.corrections.reverse();
    Ok(out)
}

/// Provenance of one value: document, page, bbox, extraction, and the facts that cite it. A corrected
/// observation also answers `printed` (the page its value was first read from) and `corrections` (each
/// edit), both left out when there is nothing the caller may see.
///
/// An id on a profile the caller cannot read answers 404, the same as an id that never existed.
async fn source(
    State(rt): State<Runtime>,
    caller: crate::Caller,
    Path(src_id): Path<String>,
    Query(q): Query<Params>,
) -> R<Json<Value>> {
    let include_text = bool_param(&q, "include_text", false)?;
    let principal = &caller.0;
    let mut tx = rt.pool.begin().await?;
    // Authorize the fact and its successor on one snapshot, including during a profile purge.
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let read_at: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    let AuthorizedSource {
        mut resolved,
        profile_id,
        perm,
        document_id,
    } = match authorize_http_source(&mut tx, principal, &src_id).await? {
        SourceAccess::Allowed(ok) => *ok,
        SourceAccess::Denied(fail) => return Err(fail),
    };
    redact_hidden_source_fact_reasons(&mut tx, principal, &mut resolved.facts).await?;
    perm.read_scopes();
    let trail = trail(&mut tx, principal, &perm, &resolved).await?;
    // the provider and the label's issuer show only with the document's own scope
    resolved.hide_issuer(&perm);
    let s = &resolved.src;
    let page_no = s.get("page_no").and_then(Value::as_i64).filter(|n| *n != 0);
    let mut page_text: Option<String> = None;
    let mut content_withheld = None;
    if let (Some(doc), Some(page)) = (document_id, page_no) {
        let document_scope = document_profile_scope(&mut tx, doc).await?;
        if document_scope == Some((Some(profile_id), "read:genome")) {
            if let Some(refusal) = http_genome_document_refusal(&mut tx, &perm).await? {
                content_withheld = Some(refusal.code());
            } else if !super::documents::genome_step_up_is_fresh(&mut tx, principal).await? {
                content_withheld = Some("step_up_required");
            }
        }
        if include_text && content_withheld.is_none() {
            if !perm.has("read:documents_text") {
                content_withheld = Some("insufficient_scope");
            } else if !file_opens(&mut tx, &perm, doc).await? {
                let sensitivity_only = document_scope.is_some_and(|(owner, scope)| {
                    owner == Some(profile_id) && perm.has(scope) && !perm.may_read_sensitive(scope)
                }) && document_is_sensitive(&mut tx, doc).await?;
                content_withheld = Some(if sensitivity_only {
                    "sensitive"
                } else {
                    "insufficient_scope"
                });
            } else {
                page_text = sqlx::query_scalar::<_, Option<String>>(
                    "select text_content from document_page where document_id = $1 and page_no = $2",
                )
                .bind(doc)
                .bind(i32::try_from(page).unwrap_or(i32::MAX))
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
            }
        }
    }
    // the digest shows only with the file, also as the key of an import (#599)
    let closed = match document_id {
        Some(doc) => !file_opens(&mut tx, &perm, doc).await?,
        None => false,
    };
    // a source without a file of its own, or one that names a manifest, names a file that is gone, unless an open file
    // has the digest (#633)
    let named_closed = match s.get("import_ref").and_then(Value::as_str) {
        Some(name) if names_file_digest(name) && (document_id.is_none() || manifest_digest(name).is_some()) => {
            !names_open_file(&mut tx, &perm, name).await?
        }
        _ => false,
    };
    let mut audit = AuditEvent::new(principal.actor_kind(), "ui", "read");
    audit.actor_id = principal.user_id;
    audit.token_id = principal.token_id;
    audit.tool = Some("GET /api/sources".into());
    audit.profile_id = Some(profile_id);
    audit.resource_type = Some("src".into());
    audit.src_ids = Some([vec![src_id.clone()], trail.src_ids].concat());
    tx.commit().await?;
    // The audit chain links entries in a read committed transaction.
    let mut audit_tx = rt.pool.begin().await?;
    write_audit_at(&mut audit_tx, &audit, Some(read_at)).await?;
    audit_tx.commit().await?;

    let status = resolved
        .facts
        .first()
        .and_then(|f| f.get("status").cloned())
        .unwrap_or_else(|| json!("gone"));
    let facts: Vec<Value> = resolved
        .facts
        .iter()
        .map(|f| {
            let mut m = Map::new();
            for k in ["table", "id", "status", "status_reason"] {
                m.insert(k.into(), f.get(k).cloned().unwrap_or(Value::Null));
            }
            Value::Object(m)
        })
        .collect();
    let field = |k: &str| s.get(k).cloned().unwrap_or(Value::Null);
    let location = if page_no.is_some() {
        json!({"page": field("page_no"), "bbox": field("bbox"), "units": "pt"})
    } else {
        Value::Null
    };
    let text = match page_text.filter(|t| !t.is_empty()) {
        Some(t) => json!({"trust": "untrusted_text", "origin": "pdf_text_layer", "text": t}),
        None => Value::Null,
    };
    let mut document = resolved.document.map_or(Value::Null, Value::Object);
    pydantic_datetimes(&mut document, &["collected_at", "reported_at"]);
    let digest = document.get_mut("sha256").filter(|_| closed).map(Value::take);
    // the digest of a part of the file, such as a health card's, names it too
    let names_closed = |reference: &str| {
        if closed && names_file_digest(reference) {
            return true;
        }
        let digest = digest.as_ref().and_then(Value::as_str);
        digest.is_some_and(|digest| digest_starts(reference).any(|start| digest.starts_with(start)))
    };
    let mut import_ref = field("import_ref");
    if import_ref.as_str().is_some_and(|reference| {
        named_closed
            || names_closed(reference)
            || (reference.starts_with("archive:") && !perm.own_only().may_read_sensitive("read:records"))
    }) {
        import_ref = Value::Null;
    }
    let mut out = json!({
        "src_id": src_id,
        "kind": field("kind"),
        "label": field("label"),
        "status": status,
        "facts": facts,
        "document": document,
        "location": location,
        "import_ref": import_ref,
        "created_at": field("created_at"),
        "text": text,
    });
    if let Some(reason) = content_withheld {
        out["content_withheld"] = json!(reason);
    }
    if let Some(printed) = trail.printed {
        out["printed"] = printed;
    }
    if !trail.corrections.is_empty() {
        out["corrections"] = json!(trail.corrections);
    }
    // `-> dict`: pydantic's JSON mode writes the datetimes with `Z`
    pydantic_datetimes(&mut out, &["created_at"]);
    Ok(Json(out))
}
