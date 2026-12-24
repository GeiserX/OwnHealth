//! Lane C (MCP v2): browser-only REST routes for long notes, care directives, and cycle records.
//!
//! Legacy notes require `read:summary`. Private notes and directives require `read:records`.
//! Sensitive rows also need `read:sensitive` on the same grant as their category scope.
//! Cycle routes always require both `read:records` and `read:sensitive`.
//!
//! Writes require a browser session (`Caller` rejects PATs so AI writes go through the MCP
//! review queue), the `write` role action, and `read:sensitive` on the caller's own grant
//! whenever sensitive notes, sensitive directives, or cycle entries are touched.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use futures::future::BoxFuture;
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, PrincipalKind};
use ownhealth_core::audit::{AuditEvent, write_audit, write_audit_at};
use ownhealth_core::notes::{
    self, LifecycleFilter, NoteCorrection, NoteDetail, NoteIn, NoteListFilter, NoteQuoteIn, NoteRow, SourceGate,
    SourceUse,
};
use ownhealth_core::private_records::{
    self as pr, CYCLE_SYMPTOMS, CycleEntryIn, CycleEntryRow, CycleListFilter, DirectiveIn, DirectiveListFilter,
    DirectiveRow,
};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use std::collections::HashSet;
use uuid::Uuid;

use crate::error::ApiError;
use crate::extract::Caller;

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/notes", get(list_notes).post(add_note))
        .route("/profiles/{p}/notes/{note_id}", get(get_note))
        .route("/profiles/{p}/notes/{note_id}/history", get(note_history))
        .route("/profiles/{p}/notes/{note_id}/correct", post(correct_note))
        .route("/profiles/{p}/notes/{note_id}/retract", post(retract_note))
        .route("/profiles/{p}/directives", get(list_directives).post(add_directive))
        .route("/profiles/{p}/directives/{directive_id}", get(get_directive))
        .route(
            "/profiles/{p}/directives/{directive_id}/correct",
            post(correct_directive),
        )
        .route(
            "/profiles/{p}/directives/{directive_id}/retract",
            post(retract_directive),
        )
        .route("/profiles/{p}/cycle", get(list_cycle).post(add_cycle))
        .route("/profiles/{p}/cycle/{entry_id}", get(get_cycle))
        .route("/profiles/{p}/cycle/{entry_id}/correct", post(correct_cycle))
        .route("/profiles/{p}/cycle/{entry_id}/retract", post(retract_cycle))
}

type ApiResult = Result<(StatusCode, Json<Value>), ApiError>;

fn bad_input(msg: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", msg)
}

fn unknown(msg: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "unknown", msg)
}

fn parse_uuid(v: &str, label: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(v).map_err(|_| bad_input(format!("Invalid {label} UUID.")))
}

fn parse_opt_date(v: Option<&str>, label: &str) -> Result<Option<NaiveDate>, ApiError> {
    match v.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => {
            let date = NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .map_err(|_| bad_input(format!("Invalid {label} date; expected YYYY-MM-DD.")))?;
            pr::validate_postgres_date(label, date)?;
            Ok(Some(date))
        }
    }
}

fn parse_lifecycle(v: Option<&str>) -> Result<LifecycleFilter, ApiError> {
    match v.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(LifecycleFilter::Current),
        Some(s) => Ok(LifecycleFilter::parse(s)?),
    }
}

fn via(p: &Principal) -> &'static str {
    if p.kind == PrincipalKind::Token { "api" } else { "ui" }
}

fn audit_event(principal: &Principal, perm: &Permission, action: &str, rtype: &str, ids: &[String]) -> AuditEvent {
    let mut ev = AuditEvent::new(principal.actor_kind(), via(principal), action);
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.tool = Some("private_records".into());
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some(rtype.into());
    ev.resource_ids = Some(ids.to_vec());
    ev.rows_out = Some(i32::try_from(ids.len()).unwrap_or(i32::MAX));
    ev
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    action: &str,
    rtype: &str,
    ids: &[String],
) -> Result<(), ApiError> {
    write_audit(conn, &audit_event(principal, perm, action, rtype, ids)).await?;
    Ok(())
}

fn manual_src(principal: &Principal, profile_id: Uuid, label: &str) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile_id),
        label: Some(label.into()),
        ..SrcIn::manual(principal.user_id)
    })
}

async fn require_writer(conn: &mut PgConnection, caller: &Caller, p: &str) -> Result<Permission, ApiError> {
    caller.require(conn, p, Some("read:records"), Some("write")).await
}

// --------------------------------------------------------------------- Notes ----

#[derive(Debug, Deserialize)]
struct NoteListQuery {
    kind: Option<String>,
    visit_id: Option<String>,
    appointment_id: Option<String>,
    from: Option<String>,
    to: Option<String>,
    lifecycle: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteCreateBody {
    kind: String,
    title: Option<String>,
    body: String,
    lang: Option<String>,
    attach_to: Option<String>,
    visit_id: Option<Uuid>,
    appointment_id: Option<Uuid>,
    #[serde(default)]
    relative_ids: Vec<Uuid>,
    effective_at: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    sensitivity: Vec<String>,
    #[serde(default)]
    quotes: Vec<NoteQuoteIn>,
    #[serde(default)]
    sources: Vec<String>,
    supersedes: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteCorrectBody {
    kind: String,
    title: Option<String>,
    body: String,
    lang: Option<String>,
    attach_to: Option<String>,
    visit_id: Option<Uuid>,
    appointment_id: Option<Uuid>,
    #[serde(default)]
    relative_ids: Vec<Uuid>,
    effective_at: Option<DateTime<FixedOffset>>,
    sensitivity: Option<Vec<String>>,
    #[serde(default)]
    quotes: Vec<NoteQuoteIn>,
    /// Absent: keep the citations of the version being corrected.
    sources: Option<Vec<String>>,
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetractBody {
    reason: String,
}

fn note_summary_json(row: &NoteRow, quote_count: i64) -> Value {
    json!({
        "id": row.id,
        "kind": row.kind,
        "title": row.title,
        "written_at": row.written_at().to_rfc3339(),
        "author_kind": row.author_kind,
        "lang": row.lang,
        "attach_to": row.attach_to,
        "visit_id": row.visit_id,
        "appointment_id": row.appointment_id,
        "relative_ids": row.relative_ids,
        "quote_count": quote_count,
        "status": row.status,
        "status_reason": row.status_reason,
        "supersedes": row.supersedes,
        "sensitivity": row.sensitivity,
        "src": row.src_id,
        "recorded_at": row.recorded_at.to_rfc3339(),
    })
}

fn note_detail_json(detail: &NoteDetail) -> Value {
    let mut out = note_version_json(&detail.note, &detail.sources);
    out["quotes"] = json!(detail.quotes);
    out
}

fn note_version_json(row: &NoteRow, sources: &[String]) -> Value {
    json!({
        "id": row.id,
        "kind": row.kind,
        "title": row.title,
        "body": row.body,
        "written_at": row.written_at().to_rfc3339(),
        "effective_at": row.effective_at.map(|at| at.to_rfc3339()),
        "author_kind": row.author_kind,
        "lang": row.lang,
        "attach_to": row.attach_to,
        "visit_id": row.visit_id,
        "appointment_id": row.appointment_id,
        "relative_ids": row.relative_ids,
        "sources": sources,
        "status": row.status,
        "status_reason": row.status_reason,
        "supersedes": row.supersedes,
        "sensitivity": row.sensitivity,
        "src": row.src_id,
        "recorded_at": row.recorded_at.to_rfc3339(),
    })
}

async fn list_notes(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<NoteListQuery>,
) -> ApiResult {
    let visit_id = match q.visit_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(v) => Some(parse_uuid(v, "visit_id")?),
    };
    let appointment_id = match q.appointment_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(v) => Some(parse_uuid(v, "appointment_id")?),
    };
    let filter = NoteListFilter {
        kind: q.kind.filter(|s| !s.trim().is_empty()),
        visit_id,
        appointment_id,
        from: parse_opt_date(q.from.as_deref(), "from")?,
        to: parse_opt_date(q.to.as_deref(), "to")?,
        lifecycle: parse_lifecycle(q.lifecycle.as_deref())?,
    };
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, None).await?;
    let rows = notes::list_notes(&mut tx, &perm, &BrowserSources(&caller.0), &filter).await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let allow_genome_quotes = perm.has("read:genome")
        && !ids.is_empty()
        && super::documents::genome_step_up_is_fresh(&mut tx, &caller.0).await?;
    let counts = notes::quote_counts(&mut tx, &perm, &ids, allow_genome_quotes).await?;
    let id_strings: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    audit(&mut tx, &caller.0, &perm, "read", "note", &id_strings).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| note_summary_json(r, counts.get(&r.id).copied().unwrap_or(0)))
        .collect();
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "items": items }))))
}

async fn get_note(State(rt): State<Runtime>, caller: Caller, Path((p, note_id)): Path<(String, String)>) -> ApiResult {
    let note_id = parse_uuid(&note_id, "note_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, None).await?;
    let allow_genome_quotes =
        perm.has("read:genome") && super::documents::genome_step_up_is_fresh(&mut tx, &caller.0).await?;
    let Some(detail) =
        notes::get_note(&mut tx, &perm, &BrowserSources(&caller.0), note_id, allow_genome_quotes).await?
    else {
        return Err(unknown("No such note."));
    };
    audit(&mut tx, &caller.0, &perm, "read", "note", &[note_id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(note_detail_json(&detail))))
}

/// The browser's source gate for notes: the sources this caller can open with `GET /api/sources`.
/// A read records the emergency use a citation needs; a change uses the caller's own grant only.
struct BrowserSources<'a>(&'a Principal);

impl SourceGate for BrowserSources<'_> {
    fn openable<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        ids: &'a [String],
        purpose: SourceUse,
    ) -> BoxFuture<'a, ownhealth_core::Result<HashSet<String>>> {
        Box::pin(self.check(conn, ids, purpose, false))
    }

    fn records<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        ids: &'a [String],
        purpose: SourceUse,
    ) -> BoxFuture<'a, ownhealth_core::Result<HashSet<String>>> {
        Box::pin(self.check(conn, ids, purpose, true))
    }
}

impl BrowserSources<'_> {
    async fn check(
        &self,
        conn: &mut PgConnection,
        ids: &[String],
        purpose: SourceUse,
        records: bool,
    ) -> ownhealth_core::Result<HashSet<String>> {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        match purpose {
            SourceUse::Read => super::core::visible_sources_recorded(conn, self.0, &ids, records).await,
            SourceUse::Write => super::core::own_sources(conn, self.0, &ids, records).await,
        }
    }
}

/// Every version of one note, newest first, with bodies for comparison, back to the first version
/// the caller cannot read (`note_history`).
async fn note_history(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, note_id)): Path<(String, String)>,
) -> ApiResult {
    let note_id = parse_uuid(&note_id, "note_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, None).await?;
    let rows = notes::note_history(&mut tx, &perm, &BrowserSources(&caller.0), note_id).await?;
    if rows.is_empty() {
        return Err(unknown("No such note."));
    }
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let mut cited = notes::visible_sources(&mut tx, &BrowserSources(&caller.0), &ids).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| note_version_json(row, &cited.remove(&row.id).unwrap_or_default()))
        .collect();
    let id_strings: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    audit(&mut tx, &caller.0, &perm, "read", "note", &id_strings).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "items": items }))))
}

async fn add_note(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Json(body): Json<NoteCreateBody>,
) -> ApiResult {
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    let input = NoteIn {
        profile_id: perm.profile.id,
        kind: body.kind,
        title: body.title,
        body: body.body,
        author_kind: "person".into(),
        author_id: caller.0.user_id,
        lang: body.lang,
        attach_to: body.attach_to,
        visit_id: body.visit_id,
        appointment_id: body.appointment_id,
        relative_ids: body.relative_ids,
        effective_at: body.effective_at,
        sensitivity: body.sensitivity,
        quotes: body.quotes,
        sources: body.sources,
    };
    let src = manual_src(&caller.0, perm.profile.id, "manual");
    let allow_genome_quotes = perm.has("read:genome")
        && (notes::SINGLETON_KINDS.contains(&input.kind.as_str()) || !input.quotes.is_empty())
        && super::documents::genome_step_up_is_fresh(&mut tx, &caller.0).await?;
    let detail = notes::add_note(
        &mut tx,
        &rt.blobs,
        &perm,
        &BrowserSources(&caller.0),
        &input,
        &src,
        body.supersedes,
        allow_genome_quotes,
    )
    .await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "write",
        "note",
        &[detail.note.id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(note_detail_json(&detail))))
}

async fn correct_note(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, note_id)): Path<(String, String)>,
    Json(body): Json<NoteCorrectBody>,
) -> ApiResult {
    let note_id = parse_uuid(&note_id, "note_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, Some("write")).await?;
    let input = NoteIn {
        profile_id: perm.profile.id,
        kind: body.kind,
        title: body.title,
        body: body.body,
        author_kind: "person".into(),
        author_id: caller.0.user_id,
        lang: body.lang,
        attach_to: body.attach_to,
        visit_id: body.visit_id,
        appointment_id: body.appointment_id,
        relative_ids: body.relative_ids,
        effective_at: body.effective_at,
        sensitivity: body.sensitivity.clone().unwrap_or_default(),
        quotes: body.quotes,
        sources: Vec::new(),
    };
    let src = manual_src(&caller.0, perm.profile.id, "manual");
    let allow_genome_quotes =
        perm.has("read:genome") && super::documents::genome_step_up_is_fresh(&mut tx, &caller.0).await?;
    let detail = notes::correct_note(
        &mut tx,
        &rt.blobs,
        &perm,
        &BrowserSources(&caller.0),
        note_id,
        NoteCorrection {
            input: &input,
            sensitivity_override: body.sensitivity.as_deref(),
            reason: &body.reason,
            keep_quotes: false,
            sources: body.sources.as_deref(),
        },
        &src,
        allow_genome_quotes,
    )
    .await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "correct",
        "note",
        &[note_id.to_string(), detail.note.id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(note_detail_json(&detail))))
}

async fn retract_note(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, note_id)): Path<(String, String)>,
    Json(body): Json<RetractBody>,
) -> ApiResult {
    let note_id = parse_uuid(&note_id, "note_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, Some("write")).await?;
    notes::retract_note(&mut tx, &perm, &BrowserSources(&caller.0), note_id, &body.reason).await?;
    audit(&mut tx, &caller.0, &perm, "retract", "note", &[note_id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "id": note_id, "status": "retracted" }))))
}

// ----------------------------------------------------------- Care directives ----

#[derive(Debug, Deserialize)]
struct DirectiveListQuery {
    status: Option<String>,
    from: Option<String>,
    to: Option<String>,
    lifecycle: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectiveCreateBody {
    title: String,
    body: String,
    status: Option<String>,
    effective_on: Option<NaiveDate>,
    #[serde(default)]
    sensitivity: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectiveCorrectBody {
    title: String,
    body: String,
    status: Option<String>,
    effective_on: Option<NaiveDate>,
    sensitivity: Option<Vec<String>>,
    reason: String,
}

fn directive_json(row: &DirectiveRow) -> Value {
    json!({
        "id": row.id,
        "title": row.title,
        "body": row.body,
        "directive_status": row.directive_status,
        "effective_on": row.effective_on,
        "author_kind": row.author_kind,
        "lifecycle": row.status,
        "status_reason": row.status_reason,
        "supersedes": row.supersedes,
        "sensitivity": row.sensitivity,
        "src": row.src_id,
        "recorded_at": row.recorded_at.to_rfc3339(),
    })
}

async fn list_directives(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<DirectiveListQuery>,
) -> ApiResult {
    let filter = DirectiveListFilter {
        directive_status: q.status.filter(|s| !s.trim().is_empty()),
        from: parse_opt_date(q.from.as_deref(), "from")?,
        to: parse_opt_date(q.to.as_deref(), "to")?,
        lifecycle: parse_lifecycle(q.lifecycle.as_deref())?,
    };
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let rows = pr::list_directives(&mut tx, &perm, &filter).await?;
    let ids: Vec<String> = rows.iter().map(|r| r.id.to_string()).collect();
    audit(&mut tx, &caller.0, &perm, "read", "directive", &ids).await?;
    let items: Vec<Value> = rows.iter().map(directive_json).collect();
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "items": items }))))
}

async fn get_directive(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, directive_id)): Path<(String, String)>,
) -> ApiResult {
    let directive_id = parse_uuid(&directive_id, "directive_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let Some(row) = pr::get_directive(&mut tx, &perm, directive_id).await? else {
        return Err(unknown("No such care directive."));
    };
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "read",
        "directive",
        &[directive_id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(directive_json(&row))))
}

async fn add_directive(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Json(body): Json<DirectiveCreateBody>,
) -> ApiResult {
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    let input = DirectiveIn {
        profile_id: perm.profile.id,
        title: body.title,
        body: body.body,
        directive_status: body.status,
        effective_on: body.effective_on,
        author_kind: "person".into(),
        author_id: caller.0.user_id,
        sensitivity: body.sensitivity,
    };
    let src = manual_src(&caller.0, perm.profile.id, "manual");
    let row = pr::add_directive(&mut tx, &perm, &input, &src, "person").await?;
    audit(&mut tx, &caller.0, &perm, "write", "directive", &[row.id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(directive_json(&row))))
}

async fn correct_directive(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, directive_id)): Path<(String, String)>,
    Json(body): Json<DirectiveCorrectBody>,
) -> ApiResult {
    let directive_id = parse_uuid(&directive_id, "directive_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    let input = DirectiveIn {
        profile_id: perm.profile.id,
        title: body.title,
        body: body.body,
        directive_status: body.status,
        effective_on: body.effective_on,
        author_kind: "person".into(),
        author_id: caller.0.user_id,
        sensitivity: body.sensitivity.clone().unwrap_or_default(),
    };
    let src = manual_src(&caller.0, perm.profile.id, "manual");
    let row = pr::correct_directive(
        &mut tx,
        &perm,
        directive_id,
        &input,
        body.sensitivity.as_deref(),
        &src,
        "person",
        &body.reason,
    )
    .await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "correct",
        "directive",
        &[directive_id.to_string(), row.id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(directive_json(&row))))
}

async fn retract_directive(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, directive_id)): Path<(String, String)>,
    Json(body): Json<RetractBody>,
) -> ApiResult {
    let directive_id = parse_uuid(&directive_id, "directive_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    pr::retract_directive(&mut tx, &perm, directive_id, &body.reason).await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "retract",
        "directive",
        &[directive_id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({ "id": directive_id, "status": "retracted" })),
    ))
}

// ------------------------------------------------------------- Cycle records ----

#[derive(Debug, Deserialize)]
struct CycleListQuery {
    from: Option<String>,
    to: Option<String>,
    lifecycle: Option<String>,
    as_of: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CycleCreateBody {
    date: NaiveDate,
    flow: Option<String>,
    pain: Option<i16>,
    #[serde(default)]
    symptoms: Vec<String>,
    note: Option<String>,
    #[serde(default)]
    sensitivity: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CycleCorrectBody {
    date: NaiveDate,
    flow: Option<String>,
    pain: Option<i16>,
    #[serde(default)]
    symptoms: Vec<String>,
    note: Option<String>,
    #[serde(default)]
    sensitivity: Option<Vec<String>>,
    reason: String,
}

fn cycle_json(row: &CycleEntryRow) -> Value {
    json!({
        "id": row.id,
        "date": row.entry_date,
        "flow": row.flow,
        "pain": row.pain,
        "symptoms": row.symptoms,
        "note": row.note,
        "lifecycle": row.status,
        "status_reason": row.status_reason,
        "supersedes": row.supersedes,
        "sensitivity": row.sensitivity,
        "src": row.src_id,
        "recorded_at": row.recorded_at.to_rfc3339(),
    })
}

async fn list_cycle(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<CycleListQuery>,
) -> ApiResult {
    let filter = CycleListFilter {
        from: parse_opt_date(q.from.as_deref(), "from")?,
        to: parse_opt_date(q.to.as_deref(), "to")?,
        lifecycle: parse_lifecycle(q.lifecycle.as_deref())?,
    };
    let as_of = parse_opt_date(q.as_of.as_deref(), "as_of")?.unwrap_or_else(|| Utc::now().date_naive());
    let mut tx = rt.pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let read_at: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let all_filter = CycleListFilter {
        from: None,
        to: None,
        lifecycle: LifecycleFilter::All,
    };
    let all_rows = pr::list_cycle_entries(&mut tx, &perm, &all_filter).await?;
    let all_visible = super::cycle::filter_visible_entries(&mut tx, &perm, all_rows).await?;
    let all_current: Vec<_> = all_visible.iter().filter(|r| r.status == "current").cloned().collect();
    let rows: Vec<_> = all_visible
        .into_iter()
        .filter(|r| {
            filter.from.is_none_or(|d| r.entry_date >= d)
                && filter.to.is_none_or(|d| r.entry_date <= d)
                && match filter.lifecycle {
                    LifecycleFilter::Current => r.status == "current",
                    LifecycleFilter::History => r.status != "current",
                    LifecycleFilter::All => true,
                }
        })
        .collect();
    let cycles = pr::derive_cycles(&all_current, as_of);
    let mut ids: Vec<String> = rows
        .iter()
        .chain(all_current.iter())
        .map(|r| r.id.to_string())
        .collect();
    ids.sort();
    ids.dedup();
    tx.commit().await?;

    // The audit chain links entries in a read committed transaction.
    let mut audit_tx = rt.pool.begin().await?;
    let event = audit_event(&caller.0, &perm, "read", "cycle_entry", &ids);
    write_audit_at(&mut audit_tx, &event, Some(read_at)).await?;
    audit_tx.commit().await?;

    let items: Vec<Value> = rows.iter().map(cycle_json).collect();
    Ok((
        StatusCode::OK,
        Json(json!({
            "items": items,
            "cycles": cycles,
            "symptoms_catalog": CYCLE_SYMPTOMS,
        })),
    ))
}

async fn get_cycle(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, entry_id)): Path<(String, String)>,
) -> ApiResult {
    let entry_id = parse_uuid(&entry_id, "entry_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let Some(row) = pr::get_cycle_entry(&mut tx, &perm, entry_id).await? else {
        return Err(unknown("No such cycle entry."));
    };
    let visible = super::cycle::filter_visible_entries(&mut tx, &perm, vec![row]).await?;
    let Some(row) = visible.into_iter().next() else {
        return Err(unknown("No such cycle entry."));
    };
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "read",
        "cycle_entry",
        &[entry_id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(cycle_json(&row))))
}

async fn add_cycle(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Json(body): Json<CycleCreateBody>,
) -> ApiResult {
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    let input = CycleEntryIn {
        profile_id: perm.profile.id,
        date: body.date,
        flow: body.flow,
        pain: body.pain,
        symptoms: body.symptoms,
        note: body.note,
        sensitivity: body.sensitivity,
    };
    let src = manual_src(&caller.0, perm.profile.id, "manual");
    let row = pr::add_cycle_entry(&mut tx, &perm, &input, &src, "person").await?;
    audit(&mut tx, &caller.0, &perm, "write", "cycle_entry", &[row.id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(cycle_json(&row))))
}

async fn correct_cycle(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, entry_id)): Path<(String, String)>,
    Json(body): Json<CycleCorrectBody>,
) -> ApiResult {
    let entry_id = parse_uuid(&entry_id, "entry_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    ownhealth_core::cycle_history::lock_profile_periods(&mut tx, perm.profile.id).await?;
    crate::routes::cycle::ensure_visible_cycle_target(&mut tx, &perm, "cycle_entry", entry_id).await?;
    let input = CycleEntryIn {
        profile_id: perm.profile.id,
        date: body.date,
        flow: body.flow,
        pain: body.pain,
        symptoms: body.symptoms,
        note: body.note,
        sensitivity: Vec::new(),
    };
    let src = manual_src(&caller.0, perm.profile.id, "manual");
    let row = pr::correct_cycle_entry(
        &mut tx,
        &perm,
        entry_id,
        &input,
        body.sensitivity.as_deref(),
        &src,
        "person",
        &body.reason,
    )
    .await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "correct",
        "cycle_entry",
        &[entry_id.to_string(), row.id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(cycle_json(&row))))
}

async fn retract_cycle(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, entry_id)): Path<(String, String)>,
    Json(body): Json<RetractBody>,
) -> ApiResult {
    let entry_id = parse_uuid(&entry_id, "entry_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    ownhealth_core::cycle_history::lock_profile_periods(&mut tx, perm.profile.id).await?;
    crate::routes::cycle::ensure_visible_cycle_target(&mut tx, &perm, "cycle_entry", entry_id).await?;
    pr::retract_cycle_entry(&mut tx, &perm, entry_id, &body.reason).await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "retract",
        "cycle_entry",
        &[entry_id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "id": entry_id, "status": "retracted" }))))
}
