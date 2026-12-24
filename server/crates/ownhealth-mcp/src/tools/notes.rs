//! MCP v2 reads and reviewed changes for long notes and care directives.
//!
//! `list_notes` lists versions without their bodies; `get_note` returns one version's body in
//! bounded sections, with its document excerpts and citations, and the earlier versions an agent
//! may compare it with. `list_care_directives` lists a person's standing preferences and their
//! history. What a caller may see of a note is decided once, in `ownhealth_core::notes`, with the v2
//! record gate as its source gate ([`RecordSources`]): a citation the caller cannot open is left out,
//! a note whose own source is hidden is not listed, and a hidden note, version or link answers like a
//! missing one.
//!
//! Writes go through `propose_change` (`record_kind` `note` or `care_directive`) into review. A
//! correction names the exact version it replaces, keeps the version's document excerpts, and keeps
//! the links and citations the proposer cannot see. The server reads those hidden parts only to
//! decide who may review the change; the proposer's answer never carries them.

use std::collections::{HashMap, HashSet};

use futures::future::BoxFuture;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use ownhealth_core::Error;
use ownhealth_core::access::Permission;
use ownhealth_core::notes::{
    self, LEGACY_NOTE_KINDS, LifecycleFilter, MAX_SOURCES, NARRATIVE_BODY_MAX_CHARS, NOTE_KINDS, NoteCorrection,
    NoteIn, NoteListFilter, NoteRow, SINGLETON_KINDS, SourceGate, SourceUse, TITLE_MAX_CHARS,
};
use ownhealth_core::observations::SENSITIVITY;
use ownhealth_core::private_records::{
    self as pr, DIRECTIVE_BODY_MAX_CHARS, DIRECTIVE_STATUSES, DirectiveIn, DirectiveListFilter, DirectiveRow,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::review::{ChangeDraft, ChangeOp, McpChange};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use super::change::{self, AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext};
use super::{Answer, Call, Fail, Keyset, ToolResult, ToolSpec, source, visible_record_rows};
use crate::envelope::ToolError;
use crate::gate;
use crate::v2_contract as v2;

/// Longest body section one `get_note` call returns.
pub const MAX_SECTION_CHARS: usize = 12_000;
pub const DEFAULT_SECTION_CHARS: usize = 8_000;
const MIN_SECTION_CHARS: usize = 500;

const NOTE_SCOPES: &[&str] = &["read:records", "read:summary"];

fn unknown_note() -> ToolError {
    ToolError::fix("unknown", "This note is unavailable.", "Use a note ID from list_notes.")
}

fn unknown_directive() -> ToolError {
    ToolError::fix(
        "unknown",
        "This care directive is unavailable.",
        "Use a directive ID from list_care_directives.",
    )
}

fn unknown_change_target() -> ToolError {
    ToolError::fix(
        "unknown",
        "This record or source is unavailable.",
        "Use a record or source this token can read.",
    )
}

/// The record gate as the notes source gate: the sources this token can open. A change is checked
/// against the token's own grant.
struct RecordSources<'a>(&'a Permission);

impl SourceGate for RecordSources<'_> {
    fn openable<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        ids: &'a [String],
        purpose: SourceUse,
    ) -> BoxFuture<'a, ownhealth_core::Result<HashSet<String>>> {
        Box::pin(async move {
            let own;
            let perm = match purpose {
                SourceUse::Read => self.0,
                SourceUse::Write => {
                    own = self.0.own_only();
                    &own
                }
            };
            let hidden = gate::hidden_record_sources(conn, perm, ids).await?;
            Ok(ids.iter().filter(|id| !hidden.contains_key(*id)).cloned().collect())
        })
    }
}

/// A core validation message names the field and the allowed values; keep it for the agent.
fn core_fail(error: Error) -> Fail {
    match error {
        Error::Invalid(message) => ToolError::fix("bad_input", message, "Check the tool's input schema.").into(),
        Error::Lifecycle(_) => v2::stale_version().into(),
        Error::NotFound(_) => unknown_change_target().into(),
        // The notes module names the scope a refused change needs; pass that on.
        Error::AccessDenied { code, message, .. } if code == "insufficient_scope" => ToolError::fix(
            v2::SCOPE_MISSING,
            message,
            "Ask someone whose access includes that scope, or propose a change this token can make.",
        )
        .into(),
        Error::AccessDenied { .. } => v2::scope_missing().into(),
        other => other.into(),
    }
}

fn instant(at: DateTime<Utc>) -> Value {
    json!(at.to_rfc3339_opts(SecondsFormat::Micros, true))
}

fn parse_dates(call: &Call<'_>) -> ToolResult<(Option<NaiveDate>, Option<NaiveDate>)> {
    let date_arg = |name| {
        call.arg_str(name)
            .map(|value| v2::date(value).ok_or_else(|| Fail::from(v2::bad_input())))
            .transpose()
    };
    let (from, to) = (date_arg("from")?, date_arg("to")?);
    if from.zip(to).is_some_and(|(from, to)| from > to) {
        return Err(v2::bad_input().into());
    }
    Ok((from, to))
}

fn parse_cursor(call: &Call<'_>) -> ToolResult<Option<(String, String)>> {
    call.inner_cursor
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| v2::bad_cursor().into())
}

/// The lifecycle a version had at the read cutoff: a later supersession or retraction is not yet
/// visible.
fn lifecycle_at(status: &str, superseded_at: Option<DateTime<Utc>>, cutoff: Option<DateTime<Utc>>) -> &str {
    match (superseded_at, cutoff) {
        (Some(at), Some(cutoff)) if at > cutoff => "current",
        _ => status,
    }
}

fn note_key(row: &Value) -> Value {
    json!([row["written_at"], row["id"]])
}

fn directive_key(row: &Value) -> Value {
    json!([row["recorded_at"], row["id"]])
}

fn sort_key<'a>(row: &'a Value, field: &str) -> (&'a str, &'a str) {
    (
        row[field].as_str().unwrap_or_default(),
        row["id"].as_str().unwrap_or_default(),
    )
}

/// Newest first by `field`, then by handle; keep only rows after the cursor.
fn page(records: &mut Vec<Value>, field: &str, after: Option<&(String, String)>, limit: usize) -> bool {
    records.retain(|row| {
        let (when, id) = sort_key(row, field);
        after.is_none_or(|(after_when, after_id)| {
            when < after_when.as_str() || (when == after_when.as_str() && id > after_id.as_str())
        })
    });
    records.sort_unstable_by(|a, b| {
        let (a_when, a_id) = sort_key(a, field);
        let (b_when, b_id) = sort_key(b, field);
        b_when.cmp(a_when).then_with(|| a_id.cmp(b_id))
    });
    let more = records.len() > limit;
    records.truncate(limit);
    more
}

/// Resolve a handle the token was given for a row of `table` on this profile.
async fn resolve_handle(
    conn: &mut PgConnection,
    secret: &str,
    principal: &ownhealth_core::access::Principal,
    perm: &Permission,
    table: &'static str,
    kind: &str,
    handle: &str,
) -> ToolResult<Option<Uuid>> {
    if principal.identity_mode == "full" {
        return Ok(Uuid::parse_str(handle).ok());
    }
    let sql = format!("select id from {table} where profile_id = $1");
    let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .fetch_all(conn)
        .await?;
    Ok(ids
        .into_iter()
        .find(|id| v2::record_handle(secret, principal, kind, *id) == handle))
}

/// The linked appointment or visit, as a handle, when its own source is visible.
async fn link_handle(
    conn: &mut PgConnection,
    secret: &str,
    principal: &ownhealth_core::access::Principal,
    perm: &Permission,
    table: &'static str,
    kind: &str,
    id: Option<Uuid>,
) -> ToolResult<Option<String>> {
    let Some(id) = id else { return Ok(None) };
    let sql = format!("select src_id from {table} where id = $1 and profile_id = $2");
    let src: Option<String> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .bind(perm.profile.id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(src) = src else { return Ok(None) };
    if !gate::hidden_record_sources(conn, perm, &[src]).await?.is_empty() {
        return Ok(None);
    }
    Ok(Some(v2::record_handle(secret, principal, kind, id)))
}

fn body_origin(src_kind: Option<&str>, author_kind: &str) -> &'static str {
    match (src_kind, author_kind) {
        (Some("agent_proposal"), _) | (_, "agent") => "agent_note",
        (Some("manual"), _) | (_, "person") => "person_note",
        _ => source::origin_for_kind(src_kind),
    }
}

/// The household names a pseudonymous or minimal answer scrubs, as the envelope does; `None` in
/// full mode, where the text stays as written.
async fn scrub_names(call: &mut Call<'_>, perm: &Permission) -> ToolResult<Option<Vec<String>>> {
    if call.mode == "full" {
        return Ok(None);
    }
    Ok(Some(
        super::household_names(&mut *call.conn, Some(perm.profile.household_id)).await?,
    ))
}

/// A note body as the agent reads it: scrubbed whole before it is cut into sections, so a name or
/// number that crosses a section boundary is still found. Lengths and offsets count this text.
fn shown_body<'a>(body: &'a str, names: Option<&[String]>) -> std::borrow::Cow<'a, str> {
    match names {
        Some(names) => std::borrow::Cow::Owned(crate::redact::scrub(body, names)),
        None => std::borrow::Cow::Borrowed(body),
    }
}

/// A whole number of characters from the arguments: an integer, or a number with no fraction such
/// as `500.0`. Anything else is refused, never replaced with the default.
fn whole_arg(call: &Call<'_>, name: &str, default: usize) -> ToolResult<usize> {
    let Some(value) = call.args.get(name) else {
        return Ok(default);
    };
    let whole = value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0 && *n <= u32::MAX as f64)
            .map(|n| n as u64)
    });
    match whole.and_then(|n| usize::try_from(n).ok()) {
        Some(n) => Ok(n),
        None => Err(ToolError::fix(
            "bad_input",
            format!("{name} must be a whole number of characters."),
            "Pass an integer such as 0 or 8000.",
        )
        .into()),
    }
}

async fn src_kinds(conn: &mut PgConnection, ids: &[String]) -> ToolResult<std::collections::HashMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as("select id, kind from src where id = any($1)")
        .bind(ids)
        .fetch_all(conn)
        .await?;
    Ok(rows.into_iter().collect())
}

// ------------------------------------------------------------------ list_notes --

pub static LIST_SPEC: ToolSpec = ToolSpec {
    name: "list_notes",
    title: "Notes and summaries",
    description: "List a profile's notes without their text: the current state, the profile narrative, visit preparation, \
                  doctor briefs, records requests, visit notes and journal entries, with every version and its citations. \
                  Read a body with get_note.",
    input_schema: list_notes_schema,
    any_scope: NOTE_SCOPES,
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

fn all_note_kinds() -> Vec<&'static str> {
    NOTE_KINDS.into_iter().chain(notes::LEGACY_NOTE_KINDS).collect()
}

fn list_notes_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.extend([
        ("profile".into(), v2::id_schema()),
        ("as_of".into(), json!({"type": "string", "format": "date"})),
        ("kind".into(), json!({"type": "string", "enum": all_note_kinds()})),
        ("appointment_id".into(), v2::id_schema()),
        ("from".into(), json!({"type": "string", "format": "date"})),
        ("to".into(), json!({"type": "string", "format": "date"})),
        (
            "lifecycle".into(),
            json!({"enum": ["current", "history", "all"], "default": "current"}),
        ),
    ]);
    json!({
        "type": "object",
        "required": ["profile"],
        "properties": properties,
        "additionalProperties": false,
    })
}

/// The shared head of a note version on both note tools.
async fn note_head(
    call: &mut Call<'_>,
    perm: &Permission,
    row: &NoteRow,
    citations: &[String],
    src_kind: Option<&str>,
    names: Option<&[String]>,
) -> ToolResult<Map<String, Value>> {
    let secret = call.rt.settings.secret_key.clone();
    let cutoff = call.as_of.at_utc();
    let origin = body_origin(src_kind, &row.author_kind);
    let mut head = Map::from_iter([
        (
            "id".into(),
            json!(v2::record_handle(&secret, call.principal, "note", row.id)),
        ),
        (
            "version".into(),
            json!(v2::record_version(&secret, call.principal, "note", row.id)),
        ),
        (
            "lifecycle".into(),
            json!(lifecycle_at(&row.status, row.superseded_at, cutoff)),
        ),
        ("kind".into(), json!(row.kind)),
        ("written_at".into(), instant(row.written_at())),
        ("recorded_at".into(), instant(row.recorded_at)),
        ("author_kind".into(), json!(row.author_kind)),
        ("sensitivity".into(), json!(row.sensitivity)),
        ("body_chars".into(), json!(shown_body(&row.body, names).chars().count())),
        (
            "citations".into(),
            json!(citations.iter().map(|src| json!({"src": src})).collect::<Vec<_>>()),
        ),
        ("src".into(), json!(row.src_id)),
    ]);
    if let Some(title) = &row.title {
        head.insert("title".into(), untrusted(Some(title), origin)?);
    }
    if let Some(lang) = &row.lang {
        head.insert("lang".into(), untrusted(Some(lang), origin)?);
    }
    if let Some(at) = row.effective_at {
        head.insert("effective_at".into(), instant(at));
    }
    if lifecycle_at(&row.status, row.superseded_at, cutoff) != "current"
        && let Some(reason) = &row.status_reason
    {
        head.insert("status_reason".into(), untrusted(Some(reason), origin)?);
    }
    let principal = call.principal;
    if let Some(handle) = link_handle(
        &mut *call.conn,
        &secret,
        principal,
        perm,
        "appointment",
        "appointment",
        row.appointment_id,
    )
    .await?
    {
        head.insert("appointment_id".into(), json!(handle));
    }
    if let Some(handle) = link_handle(
        &mut *call.conn,
        &secret,
        principal,
        perm,
        "encounter",
        "visit",
        row.visit_id,
    )
    .await?
    {
        head.insert("visit_id".into(), json!(handle));
    }
    Ok(head)
}

pub async fn list_notes(call: &mut Call<'_>) -> ToolResult<Answer> {
    let (from, to) = parse_dates(call)?;
    let after = parse_cursor(call)?;
    let perm = call.perm()?.clone();
    let secret = call.rt.settings.secret_key.clone();
    let appointment_id = match call.arg_str("appointment_id").map(str::to_owned) {
        Some(handle) => Some(
            resolve_handle(
                &mut *call.conn,
                &secret,
                call.principal,
                &perm,
                "appointment",
                "appointment",
                &handle,
            )
            .await?
            .ok_or_else(unknown_change_target)?,
        ),
        None => None,
    };
    if let Some(id) = appointment_id
        && link_handle(
            &mut *call.conn,
            &secret,
            call.principal,
            &perm,
            "appointment",
            "appointment",
            Some(id),
        )
        .await?
        .is_none()
    {
        return Err(unknown_change_target().into());
    }
    let filter = NoteListFilter {
        kind: call.arg_str("kind").map(str::to_owned),
        appointment_id,
        lifecycle: LifecycleFilter::All,
        ..NoteListFilter::default()
    };
    let cutoff = call.as_of.at_utc();
    let rows: Vec<NoteRow> = notes::list_notes(&mut *call.conn, &perm, &filter)
        .await?
        .into_iter()
        .filter(|row| cutoff.is_none_or(|cutoff| row.recorded_at <= cutoff))
        .collect();
    // A note that moved with a corrected value keeps its recorded time, so both versions were recorded
    // before the correction. A version is listed from the moment the one before it was superseded.
    let replaced_at: HashMap<Uuid, DateTime<Utc>> = rows
        .iter()
        .filter_map(|row| row.superseded_at.map(|at| (row.id, at)))
        .collect();
    let rows: Vec<NoteRow> = rows
        .into_iter()
        .filter(|row| {
            let since = row.supersedes.and_then(|id| replaced_at.get(&id));
            since.zip(cutoff.as_ref()).is_none_or(|(since, cutoff)| since <= cutoff)
        })
        .collect();
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let mut cited = notes::visible_sources(&mut *call.conn, &RecordSources(&perm), &ids).await?;
    let quotes = notes::quote_counts(&mut *call.conn, &perm, &ids, false).await?;
    let srcs: Vec<String> = rows.iter().filter_map(|row| row.src_id.clone()).collect();
    let kinds = src_kinds(&mut *call.conn, &srcs).await?;
    let lifecycle = call.arg_str("lifecycle").unwrap_or("current").to_owned();
    let names = scrub_names(call, &perm).await?;
    let mut records = Vec::with_capacity(rows.len());
    let mut backing = Vec::with_capacity(rows.len());
    for row in &rows {
        if row.src_id.is_none() {
            continue;
        }
        let at = lifecycle_at(&row.status, row.superseded_at, cutoff);
        if !(lifecycle == "all" || (lifecycle == "current") == (at == "current")) {
            continue;
        }
        let day = row.written_at().date_naive();
        if from.is_some_and(|from| day < from) || to.is_some_and(|to| day > to) {
            continue;
        }
        let citations = cited.remove(&row.id).unwrap_or_default();
        let src_kind = row.src_id.as_ref().and_then(|src| kinds.get(src)).map(String::as_str);
        let mut head = note_head(call, &perm, row, &citations, src_kind, names.as_deref()).await?;
        head.insert("quote_count".into(), json!(quotes.get(&row.id).copied().unwrap_or(0)));
        backing.push((head["id"].as_str().unwrap_or_default().to_owned(), row.id));
        records.push(Value::Object(head));
    }
    // Hidden sources, like sensitive rows, must not contribute to the visible counts.
    let (mut records, _) = visible_record_rows(call, records).await?;
    let more = page(
        &mut records,
        "written_at",
        after.as_ref(),
        v2::collection_limit(&call.args),
    );
    let shown: HashSet<&str> = records.iter().filter_map(|row| row["id"].as_str()).collect();
    let audit = backing
        .into_iter()
        .filter(|(handle, _)| shown.contains(handle.as_str()))
        .collect();
    let mut answer = Answer::new(Map::from_iter([("notes".into(), json!(records))]));
    answer.pageable = Some("notes");
    answer.keyset = Some(Keyset { more, key: note_key });
    answer.audit_record_handles = audit;
    answer.prune = false;
    Ok(answer)
}

// -------------------------------------------------------------------- get_note --

pub static GET_SPEC: ToolSpec = ToolSpec {
    name: "get_note",
    title: "Read a note",
    description: "Read one version of a note: a section of its text (offset and max_chars, up to 12000 characters a call), \
                  its document excerpts and citations, and its earlier versions to compare with. Pass an earlier version's \
                  id to read that version.",
    input_schema: get_note_schema,
    any_scope: NOTE_SCOPES,
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

fn get_note_schema() -> Value {
    json!({
        "type": "object",
        "required": ["profile", "id"],
        "properties": {
            "profile": v2::id_schema(),
            "id": v2::id_schema(),
            "offset": {"type": "integer", "minimum": 0, "default": 0},
            "max_chars": {
                "type": "integer",
                "minimum": MIN_SECTION_CHARS,
                "maximum": MAX_SECTION_CHARS,
                "default": DEFAULT_SECTION_CHARS,
            },
        },
        "additionalProperties": false,
    })
}

/// A section of at most `max` characters from `offset`, ending at a line break in its second half
/// when there is one, so a paragraph is not cut. Returns the section and where the next one starts.
pub fn section(body: &str, offset: usize, max: usize) -> (String, Option<usize>) {
    let chars: Vec<char> = body.chars().collect();
    let start = offset.min(chars.len());
    let mut end = (start + max).min(chars.len());
    if end < chars.len()
        && let Some(cut) = chars[start + max / 2..end].iter().rposition(|c| *c == '\n')
    {
        end = start + max / 2 + cut + 1;
    }
    let next = (end < chars.len()).then_some(end);
    (chars[start..end].iter().collect(), next)
}

fn has_quotes(data: &Value) -> bool {
    data["note"]["quotes"]
        .as_array()
        .is_some_and(|quotes| !quotes.is_empty())
}

pub async fn get_note(call: &mut Call<'_>) -> ToolResult<Answer> {
    let perm = call.perm()?.clone();
    let secret = call.rt.settings.secret_key.clone();
    let handle = call.arg_str("id").unwrap_or_default().to_owned();
    let id = resolve_handle(&mut *call.conn, &secret, call.principal, &perm, "note", "note", &handle)
        .await?
        .ok_or_else(unknown_note)?;
    let detail = notes::get_note(&mut *call.conn, &perm, &RecordSources(&perm), id, false)
        .await?
        .ok_or_else(unknown_note)?;
    let cutoff = call.as_of.at_utc();
    if detail.note.src_id.is_none() || cutoff.is_some_and(|cutoff| detail.note.recorded_at > cutoff) {
        return Err(unknown_note().into());
    }
    let row = &detail.note;
    let srcs: Vec<String> = row.src_id.iter().cloned().collect();
    let kinds = src_kinds(&mut *call.conn, &srcs).await?;
    let src_kind = row.src_id.as_ref().and_then(|src| kinds.get(src)).map(String::as_str);
    let origin = body_origin(src_kind, &row.author_kind);
    let names = scrub_names(call, &perm).await?;
    let mut head = note_head(call, &perm, row, &detail.sources, src_kind, names.as_deref()).await?;

    let offset = whole_arg(call, "offset", 0)?;
    let max = whole_arg(call, "max_chars", DEFAULT_SECTION_CHARS)?;
    let body = shown_body(&row.body, names.as_deref());
    let total = body.chars().count();
    if offset > total {
        return Err(ToolError::fix(
            "bad_input",
            format!("offset must be at most {total}, the length of this note."),
            "Start again at offset 0.",
        )
        .into());
    }
    let (text, next) = section(&body, offset, max);
    head.insert("body".into(), untrusted(Some(&text), origin)?);
    head.insert(
        "body_section".into(),
        json!({"offset": offset, "next_offset": next, "total_chars": total}),
    );
    let quotes: Vec<Value> = detail
        .quotes
        .iter()
        .map(|quote| {
            let origin = if quote.origin == "ocr_text" {
                "ocr"
            } else {
                "pdf_text_layer"
            };
            Ok(json!({
                "src": quote.src_id,
                "page_no": quote.page_no,
                "clipped": quote.clipped,
                "text": untrusted(Some(&quote.quoted_text), origin)?,
            }))
        })
        .collect::<ToolResult<_>>()?;
    head.insert("quotes".into(), json!(quotes));

    // Earlier versions an agent can open and compare with this one, newest first. Like
    // `note_history`, the list stops at the first version the agent cannot open: one without a
    // source, or one whose source the record gate hides. A version behind it would show that it
    // exists.
    let history = notes::note_history(&mut *call.conn, &perm, id).await?;
    let mut versions = Vec::new();
    for version in history.iter().filter(|version| version.id != id) {
        let Some(src) = &version.src_id else { break };
        let mut entry = json!({
            "id": v2::record_handle(&secret, call.principal, "note", version.id),
            "version": v2::record_version(&secret, call.principal, "note", version.id),
            "lifecycle": lifecycle_at(&version.status, version.superseded_at, cutoff),
            "recorded_at": instant(version.recorded_at),
            "body_chars": shown_body(&version.body, names.as_deref()).chars().count(),
            "src": src,
        });
        if let Some(reason) = &version.status_reason {
            entry["status_reason"] = untrusted(Some(reason), origin)?;
        }
        versions.push(entry);
    }
    let (mut rows, _) = visible_record_rows(call, vec![Value::Object(head)]).await?;
    let Some(note) = rows.pop() else {
        return Err(unknown_note().into());
    };
    let order: Vec<Value> = versions.iter().map(|entry| entry["id"].clone()).collect();
    let (shown, _) = visible_record_rows(call, versions).await?;
    // The gate keeps the order, so the first gap is the first version it hid.
    let versions: Vec<Value> = shown
        .into_iter()
        .zip(&order)
        .take_while(|(entry, id)| entry["id"] == **id)
        .map(|(entry, _)| entry)
        .collect();
    let mut answer = Answer::new(Map::from_iter([
        ("note".into(), note),
        ("versions".into(), json!(versions)),
    ]));
    answer.budget = super::MAX_BUDGET;
    answer.audit_record_handles = vec![(handle, id)];
    answer.document_text = Some(has_quotes);
    answer.prune = false;
    Ok(answer)
}

// -------------------------------------------------------- list_care_directives --

pub static DIRECTIVES_SPEC: ToolSpec = ToolSpec {
    name: "list_care_directives",
    title: "Care directives",
    description: "List a person's standing care preferences and decisions (active or retired), with every version and its source.",
    input_schema: directives_schema,
    any_scope: &["read:records"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

fn directives_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.extend([
        ("profile".into(), v2::id_schema()),
        ("as_of".into(), json!({"type": "string", "format": "date"})),
        ("id".into(), v2::id_schema()),
        ("status".into(), json!({"type": "string", "enum": DIRECTIVE_STATUSES})),
        (
            "lifecycle".into(),
            json!({"enum": ["current", "history", "all"], "default": "current"}),
        ),
    ]);
    json!({
        "type": "object",
        "required": ["profile"],
        "properties": properties,
        "additionalProperties": false,
    })
}

fn directive_view(
    row: &DirectiveRow,
    handle: &str,
    version: String,
    lifecycle: &str,
    origin: &str,
) -> ToolResult<Value> {
    let fields = json!({
        "title": untrusted(Some(&row.title), origin)?,
        "body": untrusted(Some(&row.body), origin)?,
        "status": row.directive_status,
        "effective_on": row.effective_on,
        "author_kind": row.author_kind,
        "sensitivity": row.sensitivity,
    });
    let mut view = json!({
        "id": handle,
        "version": version,
        "lifecycle": lifecycle,
        "recorded_at": instant(row.recorded_at),
        "fields": fields,
        "src": row.src_id,
    });
    if lifecycle != "current"
        && let Some(reason) = &row.status_reason
    {
        view["status_reason"] = untrusted(Some(reason), origin)?;
    }
    Ok(view)
}

pub async fn list_care_directives(call: &mut Call<'_>) -> ToolResult<Answer> {
    let after = parse_cursor(call)?;
    let perm = call.perm()?.clone();
    let secret = call.rt.settings.secret_key.clone();
    let filter = DirectiveListFilter {
        directive_status: call.arg_str("status").map(str::to_owned),
        lifecycle: LifecycleFilter::All,
        ..DirectiveListFilter::default()
    };
    let cutoff = call.as_of.at_utc();
    let rows: Vec<DirectiveRow> = pr::list_directives(&mut *call.conn, &perm, &filter)
        .await?
        .into_iter()
        .filter(|row| cutoff.is_none_or(|cutoff| row.recorded_at <= cutoff))
        .collect();
    let srcs: Vec<String> = rows.iter().map(|row| row.src_id.clone()).collect();
    let kinds = src_kinds(&mut *call.conn, &srcs).await?;
    let wanted = call.arg_str("id").map(str::to_owned);
    let lifecycle = call.arg_str("lifecycle").unwrap_or("current").to_owned();
    let mut records = Vec::with_capacity(rows.len());
    let mut backing = Vec::with_capacity(rows.len());
    for row in &rows {
        let handle = v2::record_handle(&secret, call.principal, "care_directive", row.id);
        if wanted.as_deref().is_some_and(|wanted| wanted != handle) {
            continue;
        }
        let at = lifecycle_at(&row.status, row.superseded_at, cutoff);
        if wanted.is_none() && !(lifecycle == "all" || (lifecycle == "current") == (at == "current")) {
            continue;
        }
        let origin = body_origin(kinds.get(&row.src_id).map(String::as_str), &row.author_kind);
        let version = v2::record_version(&secret, call.principal, "care_directive", row.id);
        records.push(directive_view(row, &handle, version, at, origin)?);
        backing.push((handle, row.id));
    }
    let (mut records, _) = visible_record_rows(call, records).await?;
    if wanted.is_some() && records.is_empty() {
        return Err(unknown_directive().into());
    }
    let more = page(
        &mut records,
        "recorded_at",
        after.as_ref(),
        v2::collection_limit(&call.args),
    );
    let shown: HashSet<&str> = records.iter().filter_map(|row| row["id"].as_str()).collect();
    let audit = backing
        .into_iter()
        .filter(|(handle, _)| shown.contains(handle.as_str()))
        .collect();
    let mut answer = Answer::new(Map::from_iter([("directives".into(), json!(records))]));
    answer.pageable = Some("directives");
    answer.keyset = Some(Keyset {
        more,
        key: directive_key,
    });
    answer.audit_record_handles = audit;
    answer.prune = false;
    Ok(answer)
}

// ------------------------------------------------------------ ChangeDomain: note --

/// Fields a new note or directive must carry. Corrections stay partial.
pub const ADD_REQUIRED: [(&str, &[&str]); 2] = [("note", &["kind", "body"]), ("care_directive", &["title", "body"])];

const NOTE_FIELDS: &[&str] = &[
    "kind",
    "title",
    "body",
    "effective_at",
    "lang",
    "sensitivity",
    "appointment_id",
    "sources",
];

fn sensitivity_schema() -> Value {
    json!({"type": "array", "uniqueItems": true, "items": {"enum": SENSITIVITY}})
}

fn note_fields_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "kind": {"type": "string", "enum": NOTE_KINDS},
            "title": {"type": ["string", "null"], "maxLength": TITLE_MAX_CHARS},
            "body": {"type": "string", "minLength": 1, "maxLength": NARRATIVE_BODY_MAX_CHARS},
            "effective_at": {"type": ["string", "null"], "format": "date-time"},
            "lang": {"type": ["string", "null"], "minLength": 2, "maxLength": 35},
            "sensitivity": sensitivity_schema(),
            "appointment_id": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
            "sources": {
                "type": "array",
                "items": v2::src_schema(),
                "maxItems": MAX_SOURCES,
                "uniqueItems": true,
            },
        }
    })
}

pub static NOTE: ChangeDomain = ChangeDomain {
    kind: "note",
    available: |perm| perm.has("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: note_fields_schema,
    authorize: |conn, ctx, draft| Box::pin(async move { authorize_note(conn, ctx, draft).await }),
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_note(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                shown_checks: None,
                document: None,
                payload: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: candidate.sensitive,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: candidate.before,
                    next_fields: candidate.next,
                    required_documents: Vec::new(),
                    replaces_note: None,
                    unassessed_checks: None,
                },
                sources: candidate.sources,
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_note(conn, ctx, change).await }),
};

fn require_write(ctx: &ChangeContext<'_>, labels: Option<&Value>) -> ToolResult<()> {
    if !ctx.permission.has("read:records") || !ctx.permission.can("write") {
        return Err(v2::scope_missing().into());
    }
    let sensitive = labels
        .and_then(Value::as_array)
        .is_some_and(|labels| !labels.is_empty());
    if sensitive && !ctx.permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing().into());
    }
    Ok(())
}

/// How much of a change's target to check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    /// That the proposer may still see it: checked before a repeated request replays its stored
    /// answer, when an applied change has already replaced the target.
    Visible,
    /// Also that it is the current version the proposer named: checked for a new proposal and when
    /// it is applied.
    Current,
}

/// Access only, rechecked even when a repeated request replays its stored answer: the proposer may
/// still write, still sees the target, and still sees a named appointment and every citation they
/// send. Whether the target is still current is checked only for a new proposal ([`prepare_note`]),
/// so a retry of a change that was applied gets its receipt.
async fn authorize_note(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<()> {
    let patch = draft.fields.clone().unwrap_or_default();
    require_write(ctx, patch.get("sensitivity"))?;
    note_target(&mut *conn, ctx, draft, Target::Visible).await?;
    if let Some(Value::String(handle)) = patch.get("appointment_id") {
        resolve_appointment(&mut *conn, ctx, handle).await?;
    }
    if let Some(sent) = patch.get("sources") {
        let sent: Vec<String> = serde_json::from_value(sent.clone()).map_err(|_| v2::bad_input())?;
        let open = RecordSources(ctx.permission)
            .openable(&mut *conn, &sent, SourceUse::Write)
            .await?;
        if sent.iter().any(|id| !open.contains(id)) {
            return Err(unknown_change_target().into());
        }
    }
    Ok(())
}

/// The target version of a correction or retraction, as the proposer sees it: links and citations
/// hidden from them are already gone from it.
async fn note_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
    check: Target,
) -> ToolResult<Option<notes::NoteDetail>> {
    let Some(target) = &draft.target else { return Ok(None) };
    let secret = &ctx.runtime.settings.secret_key;
    let id = resolve_handle(
        &mut *conn,
        secret,
        ctx.principal,
        ctx.permission,
        "note",
        "note",
        &target.id,
    )
    .await?
    .ok_or_else(unknown_change_target)?;
    let detail = notes::get_note(&mut *conn, ctx.permission, &RecordSources(ctx.permission), id, false)
        .await?
        .ok_or_else(unknown_change_target)?;
    let Some(src) = detail.note.src_id.clone() else {
        return Err(unknown_change_target().into());
    };
    if !gate::hidden_record_sources(conn, ctx.permission, &[src])
        .await?
        .is_empty()
    {
        return Err(unknown_change_target().into());
    }
    if LEGACY_NOTE_KINDS.contains(&detail.note.kind.as_str()) {
        return Err(ToolError::fix(
            "bad_input",
            format!(
                "A {} note cannot be changed with propose_change: only kinds {} can.",
                detail.note.kind,
                NOTE_KINDS.join(", ")
            ),
            "Change it in OwnHealth, or add a note of one of those kinds.",
        )
        .into());
    }
    if check == Target::Current
        && (detail.note.status != "current" || target.version != v2::record_version(secret, ctx.principal, "note", id))
    {
        return Err(v2::stale_version().into());
    }
    Ok(Some(detail))
}

async fn resolve_appointment(conn: &mut PgConnection, ctx: &ChangeContext<'_>, handle: &str) -> ToolResult<Uuid> {
    let secret = &ctx.runtime.settings.secret_key;
    let id = resolve_handle(
        &mut *conn,
        secret,
        ctx.principal,
        ctx.permission,
        "appointment",
        "appointment",
        handle,
    )
    .await?
    .ok_or_else(unknown_change_target)?;
    link_handle(
        conn,
        secret,
        ctx.principal,
        ctx.permission,
        "appointment",
        "appointment",
        Some(id),
    )
    .await?
    .ok_or_else(unknown_change_target)?;
    Ok(id)
}

struct NoteChange {
    target: Option<Uuid>,
    input: Option<NoteIn>,
    /// The citations the proposer sends, when they send any.
    sent_sources: Option<Vec<String>>,
    before: Map<String, Value>,
    next: Option<Map<String, Value>>,
    sensitive: bool,
    sources: Vec<String>,
}

fn optional_text(value: &Value) -> ToolResult<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        _ => Err(v2::bad_input().into()),
    }
}

async fn prepare_note(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<NoteChange> {
    let patch = draft.fields.clone().unwrap_or_default();
    require_write(ctx, patch.get("sensitivity"))?;
    let secret = &ctx.runtime.settings.secret_key;
    let gate = RecordSources(ctx.permission);
    let old = note_target(&mut *conn, ctx, draft, Target::Current).await?;
    if draft.op != ChangeOp::Add && old.is_none() {
        return Err(v2::bad_input().into());
    }

    // What the reviewer sees as the current values: only what the proposer may read.
    let mut before = Map::new();
    if let Some(old) = &old {
        let row = &old.note;
        before.insert("kind".into(), json!(row.kind));
        before.insert("title".into(), json!(row.title));
        before.insert("body".into(), json!(row.body));
        before.insert("effective_at".into(), json!(row.effective_at.map(instant)));
        before.insert("lang".into(), json!(row.lang));
        before.insert("sensitivity".into(), json!(row.sensitivity));
        before.insert("sources".into(), json!(old.sources));
        if let Some(handle) = link_handle(
            &mut *conn,
            secret,
            ctx.principal,
            ctx.permission,
            "appointment",
            "appointment",
            row.appointment_id,
        )
        .await?
        {
            before.insert("appointment_id".into(), json!(handle));
        }
    }

    // The new version as the proposer sees it; the core keeps the links and citations hidden from
    // them when the change is applied.
    let mut input = match &old {
        Some(old) => {
            let row = &old.note;
            NoteIn {
                profile_id: ctx.permission.profile.id,
                kind: row.kind.clone(),
                title: row.title.clone(),
                body: row.body.clone(),
                author_kind: "agent".into(),
                author_id: ctx.principal.user_id,
                lang: row.lang.clone(),
                attach_to: row.attach_to.clone(),
                visit_id: row.visit_id,
                appointment_id: row.appointment_id,
                relative_ids: row.relative_ids.clone(),
                effective_at: row.effective_at.map(|at| at.fixed_offset()),
                sensitivity: row.sensitivity.clone(),
                quotes: Vec::new(),
                sources: Vec::new(),
            }
        }
        None => NoteIn {
            profile_id: ctx.permission.profile.id,
            kind: String::new(),
            title: None,
            body: String::new(),
            author_kind: "agent".into(),
            author_id: ctx.principal.user_id,
            lang: None,
            attach_to: None,
            visit_id: None,
            appointment_id: None,
            relative_ids: Vec::new(),
            effective_at: None,
            sensitivity: Vec::new(),
            quotes: Vec::new(),
            sources: Vec::new(),
        },
    };
    let mut sent_sources = None;
    for (key, value) in &patch {
        if !NOTE_FIELDS.contains(&key.as_str()) {
            return Err(v2::bad_input().into());
        }
        match key.as_str() {
            "kind" => {
                let kind = value.as_str().ok_or_else(v2::bad_input)?;
                if old.is_some() && kind != input.kind {
                    return Err(ToolError::fix(
                        "bad_input",
                        "A correction cannot change the note kind.",
                        "Leave kind out, or retract this note and add one of the new kind.",
                    )
                    .into());
                }
                input.kind = kind.to_owned();
            }
            "title" => input.title = optional_text(value)?,
            "body" => input.body = value.as_str().ok_or_else(v2::bad_input)?.to_owned(),
            "lang" => input.lang = optional_text(value)?,
            "effective_at" => {
                input.effective_at = match optional_text(value)? {
                    Some(text) => Some(v2::instant(&text).ok_or_else(v2::bad_input)?),
                    None => None,
                };
            }
            "sensitivity" => {
                input.sensitivity = serde_json::from_value(value.clone()).map_err(|_| v2::bad_input())?;
            }
            "appointment_id" => {
                input.appointment_id = match optional_text(value)? {
                    Some(handle) => Some(resolve_appointment(&mut *conn, ctx, &handle).await?),
                    None => None,
                };
            }
            "sources" => {
                let sent: Vec<String> = serde_json::from_value(value.clone()).map_err(|_| v2::bad_input())?;
                input.sources = notes::validate_sources(&sent).map_err(core_fail)?;
                sent_sources = Some(input.sources.clone());
            }
            _ => return Err(v2::bad_input().into()),
        }
    }
    if old.is_none() && draft.op == ChangeOp::Add && SINGLETON_KINDS.contains(&input.kind.as_str()) {
        // A singleton kind has one current version: revise the one this token sees. Where it sees
        // none, the answer is the same whether or not a version hidden from it exists.
        if notes::visible_singleton(&mut *conn, ctx.permission, &input.kind)
            .await?
            .is_some()
        {
            return Err(ToolError::fix(
                "stale_version",
                format!("This profile already has a current {} note.", input.kind),
                "Read it with list_notes and propose a correction of that version.",
            )
            .into());
        }
        if !notes::may_start_singleton(ctx.permission) {
            return Err(ToolError::fix(
                v2::SCOPE_MISSING,
                format!(
                    "Starting a {} note needs read:sensitive, because an earlier version may hold sensitive text.",
                    input.kind
                ),
                "Ask someone whose token has read:sensitive to start it.",
            )
            .into());
        }
    }
    let target = old.as_ref().map(|old| old.note.id);
    // The links the new version will store, checked and followed as the write itself will: a new
    // appointment must be current, a link the proposer sees is followed to its newest version they
    // see, and links hidden from them are kept. Review must cover every one of them.
    let mut link_sources = Vec::new();
    if draft.op != ChangeOp::Retract {
        notes::validate_note(&input).map_err(core_fail)?;
        if input.title.as_deref().is_some_and(|title| title.trim().is_empty()) {
            input.title = None;
        }
        link_sources = notes::revision_link_sources(&mut *conn, ctx.permission, target, &input)
            .await
            .map_err(core_fail)?;
        // The correction keeps the version's document excerpts: the proposer must be able to keep
        // them now, as the write will check, rather than queue a change no reviewer can apply.
        if let Some(id) = target {
            notes::check_kept_quotes(&mut *conn, ctx.permission, id)
                .await
                .map_err(core_fail)?;
        }
    }

    // What the new version will cite: what the proposer sends, plus the earlier citations hidden
    // from them. Checked here so a source the proposer cannot open fails now, not at review.
    let citations = if draft.op == ChangeOp::Retract {
        Vec::new()
    } else {
        notes::revision_sources(&mut *conn, &gate, target, sent_sources.as_deref())
            .await
            .map_err(core_fail)?
    };
    // Everything the change touches on the server's side, hidden parts included: the version, its
    // citations and links, the new citations and the links the new version stores. Review needs all
    // of them; the proposer's answer carries none.
    let mut sources = match target {
        Some(id) => notes::review_sources(&mut *conn, id).await?,
        None => Vec::new(),
    };
    sources.extend(citations.iter().cloned());
    sources.extend(link_sources);
    sources.sort_unstable();
    sources.dedup();
    let was_sensitive = old.as_ref().is_some_and(|old| !old.note.sensitivity.is_empty());
    let sensitive = was_sensitive
        || !input.sensitivity.is_empty()
        || change::sources_require_sensitive_review(conn, ctx.permission, &sources).await?;
    // The citations approval stores, so the reviewer's card shows the ones the proposer could not
    // see as kept. The reviewer must be able to open all of them to approve.
    let next = sent_sources
        .as_ref()
        .filter(|sent| draft.op != ChangeOp::Retract && citations.len() > sent.len())
        .map(|_| Map::from_iter([("sources".into(), json!(citations))]));
    Ok(NoteChange {
        target,
        input: (draft.op != ChangeOp::Retract).then_some(input),
        sent_sources,
        before,
        next,
        sensitive,
        sources,
    })
}

fn proposal_source(ctx: &ReviewContext<'_>) -> SrcIn {
    SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(ctx.proposer.permission.profile.id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    }
}

async fn reviewer_may_apply(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    sensitive: bool,
    sources: &[String],
) -> ToolResult<()> {
    if (sensitive && !ctx.reviewer_permission.may_read_sensitive("read:records"))
        || !gate::hidden_record_sources(conn, ctx.reviewer_permission, sources)
            .await?
            .is_empty()
    {
        return Err(v2::scope_missing().into());
    }
    Ok(())
}

async fn apply_note(conn: &mut PgConnection, ctx: &ReviewContext<'_>, change: &McpChange) -> ToolResult<AppliedChange> {
    if let Some(target) = &change.draft.target
        && let Some(id) = resolve_handle(
            &mut *conn,
            &ctx.proposer.runtime.settings.secret_key,
            ctx.proposer.principal,
            ctx.proposer.permission,
            "note",
            "note",
            &target.id,
        )
        .await?
    {
        // the value the note is written on is locked before the note, as a correction of it does
        notes::lock_value_of_note(&mut *conn, ctx.proposer.permission, id, None, &[])
            .await
            .map_err(core_fail)?;
        sqlx::query("select id from note where id = $1 for update")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    let candidate = prepare_note(&mut *conn, &ctx.proposer, &change.draft).await?;
    reviewer_may_apply(&mut *conn, ctx, candidate.sensitive, &candidate.sources).await?;
    let perm = ctx.proposer.permission;
    let blobs = &ctx.proposer.runtime.blobs;
    let source = SrcRef::New(proposal_source(ctx));
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let (id, src) = match (candidate.target, candidate.input) {
        (None, Some(input)) => {
            let note = notes::add_note(conn, blobs, perm, &RecordSources(perm), &input, &source, None, false)
                .await
                .map_err(core_fail)?;
            (note.note.id, note.note.src_id)
        }
        (Some(id), Some(input)) => {
            let note = notes::correct_note(
                conn,
                blobs,
                perm,
                &RecordSources(perm),
                id,
                NoteCorrection {
                    input: &input,
                    sensitivity_override: Some(&input.sensitivity),
                    reason,
                    keep_quotes: true,
                    sources: candidate.sent_sources.as_deref(),
                },
                &source,
                false,
            )
            .await
            .map_err(core_fail)?;
            (note.note.id, note.note.src_id)
        }
        (Some(id), None) => {
            notes::retract_note(&mut *conn, perm, id, reason)
                .await
                .map_err(core_fail)?;
            let SrcRef::New(source) = source else {
                unreachable!("a new source")
            };
            (id, Some(create_src(conn, &source).await?))
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: src.into_iter().collect(),
    })
}

// -------------------------------------------------- ChangeDomain: care_directive --

const DIRECTIVE_FIELDS: &[&str] = &["title", "body", "status", "effective_on", "sensitivity"];

fn directive_fields_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "title": {"type": "string", "minLength": 1, "maxLength": TITLE_MAX_CHARS},
            "body": {"type": "string", "minLength": 1, "maxLength": DIRECTIVE_BODY_MAX_CHARS},
            "status": {"type": "string", "enum": DIRECTIVE_STATUSES},
            "effective_on": {"type": ["string", "null"], "format": "date"},
            "sensitivity": sensitivity_schema(),
        }
    })
}

pub static CARE_DIRECTIVE: ChangeDomain = ChangeDomain {
    kind: "care_directive",
    available: |perm| perm.has("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: directive_fields_schema,
    authorize: |conn, ctx, draft| {
        Box::pin(async move {
            let patch = draft.fields.clone().unwrap_or_default();
            require_write(ctx, patch.get("sensitivity"))?;
            directive_target(conn, ctx, draft, Target::Visible).await?;
            Ok(())
        })
    },
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_directive(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                shown_checks: None,
                document: None,
                payload: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: candidate.sensitive,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: candidate.before,
                    next_fields: None,
                    required_documents: Vec::new(),
                    replaces_note: None,
                    unassessed_checks: None,
                },
                sources: candidate.sources,
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_directive(conn, ctx, change).await }),
};

struct DirectiveChange {
    target: Option<Uuid>,
    input: Option<DirectiveIn>,
    before: Map<String, Value>,
    sensitive: bool,
    sources: Vec<String>,
}

async fn directive_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
    check: Target,
) -> ToolResult<Option<DirectiveRow>> {
    let Some(target) = &draft.target else { return Ok(None) };
    let secret = &ctx.runtime.settings.secret_key;
    let id = resolve_handle(
        &mut *conn,
        secret,
        ctx.principal,
        ctx.permission,
        "care_directive",
        "care_directive",
        &target.id,
    )
    .await?
    .ok_or_else(unknown_change_target)?;
    let row = pr::get_directive(&mut *conn, ctx.permission, id)
        .await?
        .ok_or_else(unknown_change_target)?;
    if !gate::hidden_record_sources(conn, ctx.permission, std::slice::from_ref(&row.src_id))
        .await?
        .is_empty()
    {
        return Err(unknown_change_target().into());
    }
    if check == Target::Current
        && (row.status != "current"
            || target.version != v2::record_version(secret, ctx.principal, "care_directive", id))
    {
        return Err(v2::stale_version().into());
    }
    Ok(Some(row))
}

async fn prepare_directive(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<DirectiveChange> {
    let patch = draft.fields.clone().unwrap_or_default();
    require_write(ctx, patch.get("sensitivity"))?;
    let old = directive_target(&mut *conn, ctx, draft, Target::Current).await?;
    if draft.op != ChangeOp::Add && old.is_none() {
        return Err(v2::bad_input().into());
    }
    let mut before = Map::new();
    let mut input = DirectiveIn {
        profile_id: ctx.permission.profile.id,
        title: String::new(),
        body: String::new(),
        directive_status: None,
        effective_on: None,
        author_kind: "agent".into(),
        author_id: ctx.principal.user_id,
        sensitivity: Vec::new(),
    };
    if let Some(row) = &old {
        before.insert("title".into(), json!(row.title));
        before.insert("body".into(), json!(row.body));
        before.insert("status".into(), json!(row.directive_status));
        before.insert("effective_on".into(), json!(row.effective_on));
        before.insert("sensitivity".into(), json!(row.sensitivity));
        input.title = row.title.clone();
        input.body = row.body.clone();
        input.directive_status = Some(row.directive_status.clone());
        input.effective_on = row.effective_on;
        input.sensitivity = row.sensitivity.clone();
    }
    for (key, value) in &patch {
        if !DIRECTIVE_FIELDS.contains(&key.as_str()) {
            return Err(v2::bad_input().into());
        }
        match key.as_str() {
            "title" => input.title = value.as_str().ok_or_else(v2::bad_input)?.to_owned(),
            "body" => input.body = value.as_str().ok_or_else(v2::bad_input)?.to_owned(),
            "status" => input.directive_status = Some(value.as_str().ok_or_else(v2::bad_input)?.to_owned()),
            "effective_on" => {
                input.effective_on = match optional_text(value)? {
                    Some(day) => Some(v2::date(&day).ok_or_else(v2::bad_input)?),
                    None => None,
                };
            }
            "sensitivity" => {
                input.sensitivity = serde_json::from_value(value.clone()).map_err(|_| v2::bad_input())?;
            }
            _ => return Err(v2::bad_input().into()),
        }
    }
    if draft.op != ChangeOp::Retract {
        let status = input.directive_status.clone().unwrap_or_else(|| "active".into());
        pr::validate_directive(&input, &status).map_err(core_fail)?;
    }
    let sources: Vec<String> = old.as_ref().map(|row| row.src_id.clone()).into_iter().collect();
    let sensitive = old.as_ref().is_some_and(DirectiveRow::is_sensitive)
        || !input.sensitivity.is_empty()
        || change::sources_require_sensitive_review(conn, ctx.permission, &sources).await?;
    Ok(DirectiveChange {
        target: old.map(|row| row.id),
        input: (draft.op != ChangeOp::Retract).then_some(input),
        before,
        sensitive,
        sources,
    })
}

async fn apply_directive(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    if let Some(target) = &change.draft.target
        && let Some(id) = resolve_handle(
            &mut *conn,
            &ctx.proposer.runtime.settings.secret_key,
            ctx.proposer.principal,
            ctx.proposer.permission,
            "care_directive",
            "care_directive",
            &target.id,
        )
        .await?
    {
        sqlx::query("select id from care_directive where id = $1 for update")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    let candidate = prepare_directive(&mut *conn, &ctx.proposer, &change.draft).await?;
    reviewer_may_apply(&mut *conn, ctx, candidate.sensitive, &candidate.sources).await?;
    let perm = ctx.proposer.permission;
    let source = SrcRef::New(proposal_source(ctx));
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let (id, src) = match (candidate.target, candidate.input) {
        (None, Some(input)) => {
            let row = pr::add_directive(conn, perm, &input, &source, "person")
                .await
                .map_err(core_fail)?;
            (row.id, row.src_id)
        }
        (Some(id), Some(input)) => {
            let row = pr::correct_directive(
                conn,
                perm,
                id,
                &input,
                Some(&input.sensitivity),
                &source,
                "person",
                reason,
            )
            .await
            .map_err(core_fail)?;
            (row.id, row.src_id)
        }
        (Some(id), None) => {
            pr::retract_directive(&mut *conn, perm, id, reason)
                .await
                .map_err(core_fail)?;
            let SrcRef::New(source) = source else {
                unreachable!("a new source")
            };
            (id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_end_on_a_line_break_and_cover_the_body() {
        let body = format!("{}\n{}", "a".repeat(700), "b".repeat(700));
        let (first, next) = section(&body, 0, 1000);
        assert_eq!(first, format!("{}\n", "a".repeat(700)));
        assert_eq!(next, Some(701));
        let (second, next) = section(&body, 701, 1000);
        assert_eq!(second, "b".repeat(700));
        assert_eq!(next, None);
        assert_eq!(format!("{first}{second}"), body);
    }

    #[test]
    fn sections_count_characters_not_bytes() {
        let body = "ñ".repeat(1200);
        let (text, next) = section(&body, 0, 1000);
        assert_eq!(text.chars().count(), 1000);
        assert_eq!(next, Some(1000));
    }

    #[test]
    fn lifecycle_hides_a_later_supersession() {
        let at = DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
            .map(|at| at.with_timezone(&Utc))
            .ok();
        let before = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .map(|at| at.with_timezone(&Utc))
            .ok();
        assert_eq!(lifecycle_at("superseded", at, before), "current");
        assert_eq!(lifecycle_at("superseded", before, at), "superseded");
        assert_eq!(lifecycle_at("current", None, at), "current");
    }
}
