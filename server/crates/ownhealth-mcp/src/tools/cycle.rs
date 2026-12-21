//! Cycle history for agents (docs/design/mcp-v2.md): `list_cycle_entries` (the daily log),
//! `get_cycle_history` (stored periods, the cycles derived from each, and how many days were logged),
//! and the reviewed `cycle_entry` and `cycle_interval` changes of `propose_change`.
//!
//! Every path needs `read:records` and `read:sensitive` on the same grant: both tables always carry
//! the `reproductive` label. A stored period never stands in for a day: `get_cycle_history` keeps the
//! daily log, the periods and the cycles derived from each apart, and counts the days nobody logged.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, FixedOffset, NaiveDate, SecondsFormat, Utc};
use ownhealth_core::access::Permission;
use ownhealth_core::cycle_history::{
    self as ch, CycleIntervalIn, CycleIntervalRow, INTERVAL_CLASSIFICATIONS, INTERVAL_PRECISIONS,
};
use ownhealth_core::private_records::{
    self as pr, CYCLE_FLOWS, CYCLE_MAX_SYMPTOMS, CYCLE_NOTE_MAX_CHARS, CYCLE_PAIN_MAX, CYCLE_PAIN_MIN, CYCLE_SYMPTOMS,
    CycleEntryIn, CycleEntryRow,
};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::review::{ChangeDraft, ChangeOp, McpChange};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use super::change::{AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext};
use super::{Answer, Call, Fail, Keyset, ToolResult, ToolSpec, source, visible_record_rows};
use crate::envelope::ToolError;
use crate::v2_contract as v2;

const SCOPE: &str = "read:records";
pub(super) const ENTRY: &str = "cycle_entry";
pub(crate) const INTERVAL: &str = "cycle_interval";

fn readable(perm: &Permission) -> bool {
    perm.has(SCOPE) && perm.may_read_sensitive(SCOPE)
}

/// The scopes every cycle path needs on one grant.
const READ_NEEDS: &[&str] = &[SCOPE, "read:sensitive"];

fn require_read(perm: &Permission) -> ToolResult<()> {
    if !readable(perm) {
        return Err(v2::scope_missing_on(perm, READ_NEEDS).into());
    }
    perm.record_read(&[SCOPE, "read:sensitive"]);
    Ok(())
}

/// A bad tool argument (`from`), by name, with what it takes, in the v2 `bad_input` shape.
fn arg_error(field: &str, takes: impl Into<String>) -> Fail {
    v2::bad_input_at(field, &format!("takes {}", takes.into()), None).into()
}

/// A bad field of a proposed change, named by its path (`fields.pain`) as a schema refusal of the
/// same field is, with what it takes. `fields` itself names the whole patch.
fn field_error(field: &str, takes: impl Into<String>) -> Fail {
    let path = if field == "fields" {
        field.to_string()
    } else {
        format!("fields.{field}")
    };
    v2::bad_input_at(&path, &format!("takes {}", takes.into()), None).into()
}

/// [`field_error`] for a closed set: `allowed` lists its values.
fn closed_field_error(field: &str, values: &[&str], null: bool) -> Fail {
    let mut allowed: Vec<Value> = values.iter().map(|v| json!(v)).collect();
    if null {
        allowed.push(Value::Null);
    }
    v2::bad_input_at(&format!("fields.{field}"), "not an accepted value", Some(&allowed)).into()
}

fn unknown_record() -> Fail {
    ToolError::fix(
        "unknown",
        "This record is unavailable.",
        "Use a record ID from list_cycle_entries or get_cycle_history.",
    )
    .into()
}

/// A date argument, within the dates a cycle record may name (`validate_cycle_date`).
fn date_arg(call: &Call<'_>, name: &str) -> ToolResult<Option<NaiveDate>> {
    call.arg_str(name)
        .map(|value| {
            v2::date(value)
                .filter(|d| pr::validate_cycle_date(name, *d).is_ok())
                .ok_or_else(|| arg_error(name, "a date from 0001-01-01 to 9999-12-31 as YYYY-MM-DD"))
        })
        .transpose()
}

fn date_range(call: &Call<'_>) -> ToolResult<(Option<NaiveDate>, Option<NaiveDate>)> {
    let (from, to) = (date_arg(call, "from")?, date_arg(call, "to")?);
    if from.zip(to).is_some_and(|(from, to)| from > to) {
        return Err(arg_error("from", "a date on or before to"));
    }
    Ok((from, to))
}

/// Pins the call's cutoff before any date of the answer is resolved. A first page pins a cutoff no
/// write in flight falls before; the cursor carries it to the pages that follow, so a correction
/// committed between pages never shows both its versions. A resumed page keeps its cursor's cutoff.
async fn pin_cutoff(call: &mut Call<'_>) -> ToolResult<()> {
    if call.inner_cursor.is_none()
        && let Some(at) = call.as_of.at
    {
        let profile_id = call.perm()?.profile.id;
        let pinned = super::committed_cutoff(&mut *call.conn, profile_id, at).await?;
        call.as_of = pinned_as_of(&call.as_of, pinned);
    }
    Ok(())
}

/// The call's as-of once its cutoff is pinned at `pinned`: its day is the cutoff's day, the day a
/// resumed page takes from its cursor, and its label names that day. The window, `as_of`,
/// `coverage.through` and every relative date of minimal mode then read one day on every page. A
/// pin that kept the cutoff and its day keeps the label as the caller wrote it.
fn pinned_as_of(as_of: &super::AsOf, pinned: DateTime<FixedOffset>) -> super::AsOf {
    let day = pinned.date_naive();
    let label = if as_of.at == Some(pinned) && as_of.day == day {
        as_of.label.clone()
    } else {
        day.to_string()
    };
    super::AsOf {
        day,
        at: Some(pinned),
        label,
    }
}

fn time(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Micros, true)
}

// ------------------------------------------------------------- Rows at as_of ----

/// The rows recorded by the call's cutoff, with their lifecycle at it, and their source kinds.
struct Rows<T> {
    rows: Vec<T>,
    src_kind: HashMap<String, String>,
    links: HashMap<Uuid, Vec<String>>,
}

const AT_CUTOFF: &str = "profile_id = $1 and ($2::timestamptz is null or recorded_at <= $2) \
                         and status <> 'provisional'";
const LIFECYCLE_AT: &str =
    "case when $2::timestamptz is not null and superseded_at > $2 then 'current' else status end";

/// The daily entries and the periods recorded by the call's cutoff, their live links and their
/// source kinds, read in one statement. The call's transaction reads committed data statement by
/// statement, so separate reads could see a CSV import's period and miss the day it brought in the
/// same commit; one statement reads one snapshot, so the answer sees a commit whole or not at all.
///
/// The call's cutoff is pinned first ([`pin_cutoff`]), before the caller resolves any date.
async fn rows_at(call: &mut Call<'_>) -> ToolResult<(Rows<CycleEntryRow>, Rows<CycleIntervalRow>)> {
    let profile = call.perm()?.profile.id;
    let sql = format!(
        "with e as (select id, profile_id, entry_date, flow, pain, symptoms, note, recorded_at, src_id, \
           accepted_by, {LIFECYCLE_AT} as status, status_reason, supersedes, superseded_at, sensitivity \
           from cycle_entry where {AT_CUTOFF}), \
         i as (select id, profile_id, start_on, end_on, start_precision, end_precision, classification, \
           recorded_at, src_id, accepted_by, {LIFECYCLE_AT} as status, status_reason, supersedes, \
           superseded_at, sensitivity from cycle_interval where {AT_CUTOFF}), \
         k as (select l.entry_id, l.interval_id, l.src_id, l.linked_at, l.id from cycle_source_link l \
           where l.profile_id = $1 and (l.entry_id in (select id from e) or l.interval_id in (select id from i)) \
           and ($2::timestamptz is null or l.linked_at <= $2) and {live}) \
         select (select coalesce(json_agg(e order by e.entry_date desc, e.id), '[]'::json) from e), \
           (select coalesce(json_agg(i order by i.start_on desc, i.id), '[]'::json) from i), \
           (select coalesce(json_agg(json_build_array(k.entry_id, k.interval_id, k.src_id) \
              order by k.linked_at, k.id), '[]'::json) from k), \
           (select coalesce(json_object_agg(s.id, s.kind), '{{}}'::json) from src s \
              where s.id in (select src_id from e union select src_id from i))",
        live = ch::live_link_sql("l")
    );
    let (mut entries, mut intervals, links, kinds): (Value, Value, Value, Value) = sqlx::query_as(AssertSqlSafe(sql))
        .bind(profile)
        .bind(call.as_of.at_utc())
        .fetch_one(&mut *call.conn)
        .await?;
    normalize_pg_dates(&mut entries, &["entry_date"]);
    normalize_pg_dates(&mut intervals, &["start_on", "end_on"]);
    let decode = ownhealth_core::Error::from;
    let entries: Vec<CycleEntryRow> = serde_json::from_value(entries).map_err(decode)?;
    let intervals: Vec<CycleIntervalRow> = serde_json::from_value(intervals).map_err(decode)?;
    let links: Vec<(Option<Uuid>, Option<Uuid>, String)> = serde_json::from_value(links).map_err(decode)?;
    let src_kind: HashMap<String, String> = serde_json::from_value(kinds).map_err(decode)?;
    let mut out = ch::Corroboration::default();
    for (entry, interval, src) in links {
        if let Some(id) = entry {
            out.entries.entry(id).or_default().push(src);
        } else if let Some(id) = interval {
            out.intervals.entry(id).or_default().push(src);
        }
    }
    let mut entry_rows = Rows {
        rows: entries,
        src_kind: src_kind.clone(),
        links: out.entries,
    };
    let mut interval_rows = Rows {
        rows: intervals,
        src_kind,
        links: out.intervals,
    };
    mask_hidden_successors(call, &mut entry_rows, &mut interval_rows).await?;
    Ok((entry_rows, interval_rows))
}

/// Mask `superseded` state on any visible predecessor whose every successor is hidden from the
/// caller, so callers without `read:wearables` cannot infer that a hidden correction exists.
async fn mask_hidden_successors(
    call: &mut Call<'_>,
    entries: &mut Rows<CycleEntryRow>,
    intervals: &mut Rows<CycleIntervalRow>,
) -> ToolResult<()> {
    let has_sup = entries.rows.iter().any(|e| e.status == "superseded")
        || intervals.rows.iter().any(|i| i.status == "superseded");
    if !has_sup {
        return Ok(());
    }
    let mut srcs: Vec<String> = entries
        .rows
        .iter()
        .map(|r| r.src_id.clone())
        .chain(intervals.rows.iter().map(|r| r.src_id.clone()))
        .chain(entries.links.values().flatten().cloned())
        .chain(intervals.links.values().flatten().cloned())
        .collect();
    srcs.sort();
    srcs.dedup();
    let perm = call.perm()?.clone();
    let hidden = crate::gate::hidden_record_sources(&mut *call.conn, &perm, &srcs).await?;

    fn has_visible_descendant(start: Uuid, children: &HashMap<Uuid, Vec<Uuid>>, visible: &HashSet<Uuid>) -> bool {
        let mut stack: Vec<Uuid> = children.get(&start).cloned().unwrap_or_default();
        let mut seen: HashSet<Uuid> = HashSet::new();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            if visible.contains(&id) {
                return true;
            }
            if let Some(next) = children.get(&id) {
                stack.extend(next.iter().copied());
            }
        }
        false
    }

    let mut entry_children: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    let mut visible_entries: HashSet<Uuid> = HashSet::new();
    let mut occupied_dates: HashSet<NaiveDate> = HashSet::new();
    for r in &entries.rows {
        if let Some(pred) = r.supersedes {
            entry_children.entry(pred).or_default().push(r.id);
        }
        if record_shown(&hidden, &r.src_id, entries.links.get(&r.id).map(Vec::as_slice)) {
            visible_entries.insert(r.id);
            if r.status == "current" {
                occupied_dates.insert(r.entry_date);
            }
        }
    }
    let mut winner_by_date: HashMap<NaiveDate, (DateTime<Utc>, Uuid)> = HashMap::new();
    for e in &entries.rows {
        if e.status == "superseded"
            && visible_entries.contains(&e.id)
            && entry_children.contains_key(&e.id)
            && !has_visible_descendant(e.id, &entry_children, &visible_entries)
            && !occupied_dates.contains(&e.entry_date)
        {
            let key = (e.recorded_at, e.id);
            winner_by_date
                .entry(e.entry_date)
                .and_modify(|best| {
                    if key > *best {
                        *best = key;
                    }
                })
                .or_insert(key);
        }
    }
    let mask_entry_ids: HashSet<Uuid> = winner_by_date.values().map(|(_, id)| *id).collect();
    for e in &mut entries.rows {
        if mask_entry_ids.contains(&e.id) {
            e.status = "current".into();
            e.superseded_at = None;
            e.status_reason = None;
        }
    }

    let mut interval_children: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    let mut visible_intervals: HashSet<Uuid> = HashSet::new();
    for r in &intervals.rows {
        if let Some(pred) = r.supersedes {
            interval_children.entry(pred).or_default().push(r.id);
        }
        if record_shown(&hidden, &r.src_id, intervals.links.get(&r.id).map(Vec::as_slice)) {
            visible_intervals.insert(r.id);
        }
    }
    for i in &mut intervals.rows {
        if i.status == "superseded"
            && visible_intervals.contains(&i.id)
            && interval_children.contains_key(&i.id)
            && !has_visible_descendant(i.id, &interval_children, &visible_intervals)
        {
            i.status = "current".into();
            i.superseded_at = None;
            i.status_reason = None;
        }
    }
    Ok(())
}

/// Convert PostgreSQL JSON date strings carrying a ` BC` suffix (e.g. `"0001-12-31 BC"`) into
/// ISO-8601 astronomical year strings (`"0000-12-31"`, `"-0001-01-01"`) that `chrono::NaiveDate`
/// accepts, so legacy dates never break `rows_at`.
fn normalize_pg_dates(rows: &mut Value, fields: &[&str]) {
    let Some(items) = rows.as_array_mut() else { return };
    for row in items {
        let Some(obj) = row.as_object_mut() else { continue };
        for &field in fields {
            let Some(s) = obj.get(field).and_then(Value::as_str) else {
                continue;
            };
            let Some(body) = s.strip_suffix(" BC") else { continue };
            let Some((y, rest)) = body.split_once('-') else {
                continue;
            };
            let Ok(year) = y.parse::<i32>() else { continue };
            let astro = 1 - year;
            let formatted = if astro < 0 {
                format!("-{:04}-{rest}", astro.unsigned_abs())
            } else {
                format!("{astro:04}-{rest}")
            };
            obj.insert(field.into(), Value::String(formatted));
        }
    }
}

fn entry_view(call: &Call<'_>, rows: &Rows<CycleEntryRow>, row: &CycleEntryRow) -> ToolResult<Value> {
    let secret = &call.rt.settings.secret_key;
    let origin = source::origin_for_kind(rows.src_kind.get(&row.src_id).map(String::as_str));
    let mut fields = Map::from_iter([
        ("date".into(), json!(row.entry_date)),
        ("symptoms".into(), json!(row.symptoms)),
        ("sensitivity".into(), json!(row.sensitivity)),
    ]);
    if let Some(flow) = &row.flow {
        fields.insert("flow".into(), json!(flow));
    }
    if let Some(pain) = row.pain {
        fields.insert("pain".into(), json!(pain));
    }
    if let Some(note) = &row.note {
        let (shown, cut) = bounded_note(note);
        let mut value = untrusted(Some(shown), origin)?;
        if cut {
            value["truncated"] = json!(true);
        }
        fields.insert("note".into(), value);
    }
    let mut view = json!({
        "id": v2::record_handle(secret, call.principal, ENTRY, row.id),
        "version": v2::record_version(secret, call.principal, ENTRY, row.id),
        "lifecycle": row.status,
        "recorded_at": time(row.recorded_at),
        "fields": fields,
        "src": row.src_id,
    });
    if let Some(links) = rows.links.get(&row.id) {
        view["based_on"] = json!(links);
    }
    Ok(view)
}

/// How much of a note one entry shows, measured as the answer's budget measures it (characters of
/// the escaped JSON, `envelope::estimate_tokens`): about 2,300 tokens, so one entry with its envelope
/// fits the default budget of 4,000 whatever its note holds. Every note of ordinary text up to the
/// writer's limit (`CYCLE_NOTE_MAX_CHARS`) fits whole.
const NOTE_SHOWN_ESCAPED: usize = 8_000;

/// The note as shown, and whether it was cut to [`NOTE_SHOWN_ESCAPED`].
fn bounded_note(note: &str) -> (&str, bool) {
    // as `json.dumps` writes a character with `ensure_ascii`
    let escaped = |c: char| match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c if c.is_ascii() => 1,
        c if (c as u32) > 0xFFFF => 12,
        _ => 6,
    };
    let mut used = 0;
    for (i, c) in note.char_indices() {
        used += escaped(c);
        if used > NOTE_SHOWN_ESCAPED {
            return (&note[..i], true);
        }
    }
    (note, false)
}

fn interval_view(call: &Call<'_>, rows: &Rows<CycleIntervalRow>, row: &CycleIntervalRow) -> Value {
    let secret = &call.rt.settings.secret_key;
    let mut view = json!({
        "id": v2::record_handle(secret, call.principal, INTERVAL, row.id),
        "version": v2::record_version(secret, call.principal, INTERVAL, row.id),
        "lifecycle": row.status,
        "recorded_at": time(row.recorded_at),
        "fields": {
            "start_on": row.start_on,
            "end_on": row.end_on,
            "start_precision": row.start_precision,
            "end_precision": row.end_precision,
            "classification": row.classification,
            "sensitivity": row.sensitivity,
        },
        "src": row.src_id,
    });
    if let Some(links) = rows.links.get(&row.id) {
        view["based_on"] = json!(links);
    }
    view
}

fn lifecycle_matches(call: &Call<'_>, row: &Value) -> bool {
    match call.arg_str("lifecycle").unwrap_or("current") {
        "all" => true,
        "current" => row["lifecycle"] == "current",
        _ => row["lifecycle"] != "current",
    }
}

fn cursor(call: &Call<'_>) -> ToolResult<Option<(String, String)>> {
    call.inner_cursor
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| v2::bad_cursor().into())
}

// -------------------------------------------------------- list_cycle_entries ----

pub static LIST_SPEC: ToolSpec = ToolSpec {
    name: "list_cycle_entries",
    title: "Cycle log",
    description: "The daily cycle log of a profile, newest day first: flow, pain from 0 to 10, symptom IDs \
and a note for each logged day. A day with no entry was not logged; it says nothing about bleeding. \
Corrected and retracted versions are listed with lifecycle history or all. Needs read:records and \
read:sensitive.",
    input_schema: list_input_schema,
    any_scope: &[SCOPE],
    all_scopes: &["read:sensitive"],
    profile_bound: true,
    read_only: true,
};

fn list_input_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.extend([
        ("profile".into(), v2::id_schema()),
        ("id".into(), v2::id_schema()),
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

fn record_schema(fields: Value) -> Value {
    json!({
        "type": "object",
        "required": ["id", "version", "lifecycle", "recorded_at", "fields", "src"],
        "properties": {
            "id": v2::id_schema(),
            "version": v2::version_schema(),
            "lifecycle": {"enum": ["current", "superseded", "retracted"]},
            "recorded_at": {"type": "string"},
            "fields": fields,
            "src": v2::src_schema(),
            "based_on": {"type": "array", "items": v2::src_schema()},
        },
        "additionalProperties": false,
    })
}

fn entry_fields_schema() -> Value {
    json!({
        "type": "object",
        "required": ["date", "symptoms", "sensitivity"],
        "properties": {
            "date": {"type": "string"},
            "flow": {"enum": CYCLE_FLOWS},
            "pain": {"type": "integer", "minimum": CYCLE_PAIN_MIN, "maximum": CYCLE_PAIN_MAX},
            "symptoms": {"type": "array", "items": {"enum": CYCLE_SYMPTOMS}},
            // minimal mode redacts a note to null (`redact`)
            "note": {"type": ["object", "null"]},
            "sensitivity": {"type": "array", "items": {"type": "string"}},
        },
        "additionalProperties": false,
    })
}

fn interval_fields_schema() -> Value {
    json!({
        "type": "object",
        "required": ["start_on", "start_precision", "classification", "sensitivity"],
        "properties": {
            "start_on": {"type": "string"},
            "end_on": {"type": ["string", "null"]},
            "start_precision": {"enum": INTERVAL_PRECISIONS},
            "end_precision": {"enum": [INTERVAL_PRECISIONS[0], INTERVAL_PRECISIONS[1], INTERVAL_PRECISIONS[2], null]},
            "classification": {"enum": INTERVAL_CLASSIFICATIONS},
            "sensitivity": {"type": "array", "items": {"type": "string"}},
        },
        "additionalProperties": false,
    })
}

pub fn list_data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["records", "symptom_ids"],
        "properties": {
            "records": {"type": "array", "items": record_schema(entry_fields_schema())},
            "symptom_ids": {"type": "array", "items": {"type": "string"}},
        },
        "additionalProperties": false,
    })
}

fn date_cursor_key(row: &Value) -> Value {
    json!([row["fields"]["date"], row["id"]])
}

/// Newest first, then by handle; the cursor resumes after the last row shown.
fn page(call: &Call<'_>, records: &mut Vec<Value>, key: fn(&Value) -> Value) -> ToolResult<bool> {
    let after = cursor(call)?;
    let k = |row: &Value| {
        let v = key(row);
        (
            v[0].as_str().unwrap_or_default().to_string(),
            v[1].as_str().unwrap_or_default().to_string(),
        )
    };
    records.retain(|row| {
        let (when, id) = k(row);
        after
            .as_ref()
            .is_none_or(|(a_when, a_id)| when < *a_when || (when == *a_when && id > *a_id))
    });
    records.sort_by(|a, b| {
        let (a_when, a_id) = k(a);
        let (b_when, b_id) = k(b);
        b_when.cmp(&a_when).then_with(|| a_id.cmp(&b_id))
    });
    let limit = v2::collection_limit(&call.args);
    let more = records.len() > limit;
    records.truncate(limit);
    Ok(more)
}

fn audit_handles(records: &[Value], backing: &HashMap<String, Uuid>) -> Vec<(String, Uuid)> {
    records
        .iter()
        .filter_map(|row| {
            let handle = row["id"].as_str()?;
            backing.get(handle).map(|id| (handle.to_owned(), *id))
        })
        .collect()
}

pub async fn list_cycle_entries(call: &mut Call<'_>) -> ToolResult<Answer> {
    require_read(call.perm()?)?;
    let (from, to) = date_range(call)?;
    pin_cutoff(call).await?;
    let (rows, _) = rows_at(call).await?;
    let mut records = Vec::with_capacity(rows.rows.len());
    let mut backing = HashMap::new();
    for row in &rows.rows {
        if from.is_some_and(|f| row.entry_date < f) || to.is_some_and(|t| row.entry_date > t) {
            continue;
        }
        let view = entry_view(call, &rows, row)?;
        backing.insert(view["id"].as_str().unwrap_or_default().to_string(), row.id);
        records.push(view);
    }
    // Apply id and lifecycle filters before the record gate so only rows eligible for this call
    // reach `visible_record_rows` (which still follows full `supersedes` ancestry and live
    // corroborators in SQL for every eligible row). Paging (`limit`/cursor) stays after the gate
    // so hidden rows never consume page slots or underfill a page.
    let wanted = call.arg_str("id").map(str::to_owned);
    records.retain(|row| wanted.as_deref().is_none_or(|w| row["id"] == w) && lifecycle_matches(call, row));
    if wanted.is_some() && records.is_empty() {
        return Err(unknown_record());
    }
    let (mut records, _) = visible_record_rows(call, records).await?;
    if wanted.is_some() && records.is_empty() {
        return Err(unknown_record());
    }
    let more = page(call, &mut records, date_cursor_key)?;
    let audit = audit_handles(&records, &backing);
    let mut answer = Answer::new(Map::from_iter([
        ("records".into(), json!(records)),
        ("symptom_ids".into(), json!(CYCLE_SYMPTOMS)),
    ]));
    answer.pageable = Some("records");
    answer.keyset = Some(Keyset {
        more,
        key: date_cursor_key,
    });
    answer.audit_record_handles = audit;
    answer.prune = false;
    Ok(answer)
}

// --------------------------------------------------------- get_cycle_history ----

pub static HISTORY_SPEC: ToolSpec = ToolSpec {
    name: "get_cycle_history",
    title: "Cycle history",
    description: "A profile's cycle history over a date window (a year by default, at most ten): the stored \
periods (known only by their first and last day, each with how precisely it is known), the cycles between \
period starts, the cycles derived from the daily log, and how many days were logged. A stored period is never \
a daily value, and days nobody logged are counted as unknown. Needs read:records and read:sensitive.",
    input_schema: history_input_schema,
    any_scope: &[SCOPE],
    all_scopes: &["read:sensitive"],
    profile_bound: true,
    read_only: true,
};

fn history_input_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.extend([
        ("profile".into(), v2::id_schema()),
        ("from".into(), json!({"type": "string", "format": "date"})),
        ("to".into(), json!({"type": "string", "format": "date"})),
    ]);
    json!({
        "type": "object",
        "required": ["profile"],
        "properties": properties,
        "additionalProperties": false,
    })
}

pub fn history_data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["from", "to", "periods", "period_cycles", "logged_cycles", "coverage"],
        "properties": {
            "from": {"type": "string"},
            "to": {"type": "string"},
            "periods": {"type": "array", "items": record_schema(interval_fields_schema())},
            "period_cycles": {"type": "array", "items": {"type": "object"}},
            "period_cycles_total": {"type": "integer", "minimum": 0},
            "logged_cycles": {"type": "array", "items": {"type": "object"}},
            "logged_cycles_total": {"type": "integer", "minimum": 0},
            "coverage": {
                "type": "object",
                "required": ["days", "logged", "in_period_only", "unknown", "through"],
                "properties": {
                    "days": {"type": "integer"},
                    "logged": {"type": "integer"},
                    "in_period_only": {"type": "integer"},
                    "unknown": {"type": "integer"},
                    // the last day counted: `to`, or the read's day when `to` is later. A calendar
                    // date (YYYY-MM-DD), or in minimal mode the same day relative to as_of ("3 days
                    // before as_of"), as every date of a minimal answer is
                    "through": {
                        "type": "string",
                        "description": "The last day counted: a date (YYYY-MM-DD), or in minimal mode that day relative to as_of."
                    },
                },
            },
        },
        "additionalProperties": false,
    })
}

fn start_cursor_key(row: &Value) -> Value {
    json!([row["fields"]["start_on"], row["id"]])
}

/// How many derived cycles of each kind (`logged_cycles`, `period_cycles`) one answer names, newest
/// first: with the page of periods they fit the answer's token budget. The totals are always given;
/// a narrower `from`..`to` reaches the older cycles.
pub const CYCLES_SHOWN: usize = 6;
/// How many daily entries one logged cycle names by handle. Its counts cover every day;
/// `list_cycle_entries` over the cycle's dates lists them all.
pub const CYCLE_ENTRIES_SHOWN: usize = 3;
/// Maximum distinct source citations emitted per derived cycle in `get_cycle_history`.
pub const CYCLE_CITATIONS_SHOWN: usize = 8;

/// The newest `n` of `items` (given oldest first), newest first, and how many older ones were left out.
fn newest<T>(mut items: Vec<T>, n: usize) -> (Vec<T>, usize) {
    let left_out = items.len().saturating_sub(n);
    items.drain(..left_out);
    items.reverse();
    (items, left_out)
}

/// The day a history reads to: the day of the call's pinned cutoff, which every page of the answer
/// shares (a resumed page takes its day from the cursor's cutoff). Without a cutoff, the call's day.
fn history_day(as_of: &super::AsOf) -> NaiveDate {
    as_of.at.map_or(as_of.day, |at| at.date_naive())
}

/// The stored IDs behind every record handle a history answer returns: its periods and the days and
/// periods its derived cycles cite, as `handles` maps them. The audit row names these, and no ID
/// the answer left out.
pub fn history_returned_ids(data: &Value, handles: &[(String, Uuid)]) -> Vec<String> {
    let mut shown: Vec<&str> = Vec::new();
    for row in data["periods"].as_array().into_iter().flatten() {
        shown.extend(row["id"].as_str());
    }
    for (list, field) in [("logged_cycles", "entry_ids"), ("period_cycles", "interval_ids")] {
        for cycle in data[list].as_array().into_iter().flatten() {
            shown.extend(cycle[field].as_array().into_iter().flatten().filter_map(Value::as_str));
        }
    }
    let mut ids: Vec<String> = handles
        .iter()
        .filter(|(handle, _)| shown.contains(&handle.as_str()))
        .map(|(_, id)| id.to_string())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Every date a history answer reads, resolved in one place and in this order: the cutoff pinned
/// first (and the call's day and label with it, [`pin_cutoff`]), then the requested window checked
/// and resolved against that day by the one range resolver every history path uses
/// (`cycle_history::history_range`). Returns `from`, `to` and the as-of day.
async fn history_dates(call: &mut Call<'_>) -> ToolResult<(NaiveDate, NaiveDate, NaiveDate)> {
    pin_cutoff(call).await?;
    let (from, to) = date_range(call)?;
    let as_of = history_day(&call.as_of);
    let (from, to) = ch::history_range(from, to, as_of).map_err(|_| {
        if pr::validate_cycle_date("as_of", as_of).is_err() {
            return arg_error("as_of", "a date from 0001-01-01 to 9999-12-31 as YYYY-MM-DD");
        }
        arg_error(
            "from",
            format!(
                "a window of at most {} days, from on or before to",
                ch::HISTORY_MAX_DAYS
            ),
        )
    })?;
    Ok((from, to, as_of))
}

pub async fn get_cycle_history(call: &mut Call<'_>) -> ToolResult<Answer> {
    require_read(call.perm()?)?;
    let (from, to, as_of) = history_dates(call).await?;
    let (entries, intervals) = rows_at(call).await?;
    // The source gate runs before anything is derived: a record the caller may not see (its file
    // moved to another profile, a source it cannot open) feeds no date, count or cycle length.
    let mut srcs: Vec<String> = entries
        .rows
        .iter()
        .map(|r| r.src_id.clone())
        .chain(intervals.rows.iter().map(|r| r.src_id.clone()))
        .chain(entries.links.values().flatten().cloned())
        .chain(intervals.links.values().flatten().cloned())
        .collect();
    srcs.sort();
    srcs.dedup();
    let perm = call.perm()?.clone();
    let hidden = crate::gate::hidden_record_sources(&mut *call.conn, &perm, &srcs).await?;
    let shown = |src: &str, links: Option<&Vec<String>>| record_shown(&hidden, src, links.map(Vec::as_slice));
    let current_entries: Vec<CycleEntryRow> = entries
        .rows
        .iter()
        .filter(|e| e.status == "current" && shown(&e.src_id, entries.links.get(&e.id)))
        .cloned()
        .collect();
    let current_intervals: Vec<CycleIntervalRow> = intervals
        .rows
        .iter()
        .filter(|i| i.status == "current" && i.start_on <= as_of && shown(&i.src_id, intervals.links.get(&i.id)))
        .cloned()
        .collect();
    let entry_sources: HashMap<Uuid, Vec<String>> = current_entries
        .iter()
        .map(|e| {
            let mut s = vec![e.src_id.clone()];
            if let Some(links) = entries.links.get(&e.id) {
                s.extend(links.iter().cloned());
            }
            (e.id, s)
        })
        .collect();
    let interval_sources: HashMap<Uuid, Vec<String>> = current_intervals
        .iter()
        .map(|i| {
            let mut s = vec![i.src_id.clone()];
            if let Some(links) = intervals.links.get(&i.id) {
                s.extend(links.iter().cloned());
            }
            (i.id, s)
        })
        .collect();
    let reaches = |start: NaiveDate, end: Option<NaiveDate>| start <= to && end.unwrap_or(as_of) >= from;
    let logged_cycles: Vec<_> = pr::derive_cycles(&current_entries, as_of)
        .into_iter()
        .filter(|c| reaches(c.start_date, c.end_date))
        .collect();
    let period_cycles: Vec<_> = ch::derive_period_cycles(&current_intervals)
        .into_iter()
        .filter(|c| ch::period_cycle_reaches(c.start_on, c.next_start_on, from, to))
        .collect();
    let in_range: Vec<CycleIntervalRow> = current_intervals
        .into_iter()
        .filter(|i| i.start_on <= to && i.last_known_day() >= from)
        .collect();
    let entries_in_range: Vec<CycleEntryRow> = current_entries
        .into_iter()
        .filter(|e| e.entry_date >= from && e.entry_date <= to)
        .collect();
    let through = to.min(as_of);
    let coverage = ch::day_coverage(from, through, &entries_in_range, &in_range);

    let secret = call.rt.settings.secret_key.clone();
    let mut periods = Vec::with_capacity(in_range.len());
    let mut backing = HashMap::new();
    for row in &in_range {
        let view = interval_view(call, &intervals, row);
        backing.insert(view["id"].as_str().unwrap_or_default().to_string(), row.id);
        periods.push(view);
    }
    let (mut periods, _) = visible_record_rows(call, periods).await?;
    let more = page(call, &mut periods, start_cursor_key)?;
    let mut audit = audit_handles(&periods, &backing);
    // Only the periods page with the cursor: the derived cycles are bounded instead, newest first,
    // with their totals, so the answer fits its budget whatever the history holds.
    let (period_cycles, period_cycles_left_out) = newest(period_cycles, CYCLES_SHOWN);
    let (logged_cycles, logged_cycles_left_out) = newest(logged_cycles, CYCLES_SHOWN);
    let mut handle = |kind: &str, id: Uuid| {
        let h = v2::record_handle(&secret, call.principal, kind, id);
        audit.push((h.clone(), id));
        h
    };
    let cite_sources = |v: &mut Value, ids: &[Uuid], map: &HashMap<Uuid, Vec<String>>| {
        let mut sources: Vec<String> = Vec::new();
        for id in ids {
            if let Some(list) = map.get(id) {
                for s in list {
                    if !sources.contains(s) {
                        sources.push(s.clone());
                    }
                }
            }
        }
        if let Some(first) = sources.first() {
            v["src"] = json!(first);
            if sources.len() > 1 {
                let shown = &sources[..sources.len().min(CYCLE_CITATIONS_SHOWN)];
                v["based_on"] = json!(shown);
                let more = sources.len().saturating_sub(CYCLE_CITATIONS_SHOWN);
                if more > 0 {
                    v["based_on_more"] = json!(more);
                }
            }
        }
    };
    // Derived cycles name their periods by handle, never by stored ID, and cite their visible sources.
    let period_cycles: Vec<Value> = period_cycles
        .iter()
        .map(|c| {
            let mut v = json!(c);
            v["interval_ids"] = json!(
                c.interval_ids
                    .iter()
                    .map(|id| handle(INTERVAL, *id))
                    .collect::<Vec<_>>()
            );
            cite_sources(&mut v, &c.interval_ids, &interval_sources);
            v
        })
        .collect();
    // ... and days by handle too: a pseudonymous token never sees a stored ID. A long cycle names
    // its first days only so it fits the response budget; its counts cover all of them.
    let logged_cycles: Vec<Value> = logged_cycles
        .iter()
        .map(|c| {
            let mut v = json!(c);
            let shown_ids = &c.entry_ids[..c.entry_ids.len().min(CYCLE_ENTRIES_SHOWN)];
            v["entry_ids"] = json!(shown_ids.iter().map(|id| handle(ENTRY, *id)).collect::<Vec<_>>());
            cite_sources(&mut v, &c.entry_ids, &entry_sources);
            let more = c.entry_ids.len().saturating_sub(CYCLE_ENTRIES_SHOWN);
            if more > 0 {
                v["entry_ids_more"] = json!(more);
            }
            v
        })
        .collect();
    let mut answer = Answer::new(Map::from_iter([
        ("from".into(), json!(from)),
        ("to".into(), json!(to)),
        ("periods".into(), json!(periods)),
        ("period_cycles".into(), json!(period_cycles)),
        (
            "period_cycles_total".into(),
            json!(period_cycles.len() + period_cycles_left_out),
        ),
        ("logged_cycles".into(), json!(logged_cycles)),
        (
            "logged_cycles_total".into(),
            json!(logged_cycles.len() + logged_cycles_left_out),
        ),
        ("coverage".into(), {
            let mut c = json!(coverage);
            c["through"] = json!(through.to_string());
            c
        }),
    ]));
    if period_cycles_left_out + logged_cycles_left_out > 0 {
        answer.limitations.push(json!(format!(
            "Only the newest {CYCLES_SHOWN} cycles of each kind are listed; narrow from and to for older ones."
        )));
    }
    if logged_cycles.iter().any(|c| c.get("entry_ids_more").is_some()) {
        answer.limitations.push(json!(format!(
            "A logged cycle names its first {CYCLE_ENTRIES_SHOWN} days; list_cycle_entries over its dates lists every day."
        )));
    }
    if period_cycles
        .iter()
        .chain(logged_cycles.iter())
        .any(|c| c.get("based_on_more").is_some())
    {
        answer.limitations.push(json!(format!(
            "A derived cycle cites its first {CYCLE_CITATIONS_SHOWN} sources; list_cycle_entries and the paged periods list the rest."
        )));
    }
    answer.pageable = Some("periods");
    answer.keyset = Some(Keyset {
        more,
        key: start_cursor_key,
    });
    answer.audit_record_handles = audit;
    answer.prune = false;
    Ok(answer)
}

// ------------------------------------------------------------ ChangeDomains ----

fn available(perm: &Permission) -> bool {
    readable(perm) && perm.can("write")
}

fn authorize(ctx: &ChangeContext<'_>) -> ToolResult<()> {
    if !available(ctx.permission) {
        return Err(v2::scope_missing_on(ctx.permission, &[SCOPE, "read:sensitive", v2::WRITE_GRANT]).into());
    }
    Ok(())
}

fn unknown_target() -> Fail {
    ToolError::fix(
        "unknown",
        "This record is unavailable.",
        "Use a record ID from list_cycle_entries or get_cycle_history.",
    )
    .into()
}

/// The stored row a draft targets, by handle, if the proposer can see it, current and at the version
/// the draft names: a new submission and an approval change only what the agent saw.
async fn target_id(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
    kind: &str,
) -> ToolResult<Option<Uuid>> {
    let Some((id, status)) = visible_target(conn, ctx, draft, kind).await? else {
        return Ok(None);
    };
    let Some(target) = &draft.target else { return Ok(None) };
    if status != "current"
        || target.version != v2::record_version(&ctx.runtime.settings.secret_key, ctx.principal, kind, id)
    {
        return Err(v2::stale_version().into());
    }
    Ok(Some(id))
}

/// Whether a cycle record shows to a caller the source gate (`gate::hidden_record_sources`) hides
/// `hidden` from: its own source and every live source that corroborates it must show. Every cycle
/// read (the history, a target a change names) applies this one rule, so a record a reader cannot
/// see is not found by a proposal either.
fn record_shown(hidden: &HashMap<String, crate::gate::Why>, src: &str, links: Option<&[String]>) -> bool {
    !hidden.contains_key(src) && links.is_none_or(|l| l.iter().all(|s| !hidden.contains_key(s)))
}

/// The live sources corroborating one stored cycle record (`ch::live_link_sql`).
async fn live_links(conn: &mut PgConnection, profile: Uuid, kind: &str, id: Uuid) -> ToolResult<Vec<String>> {
    let column = if kind == ENTRY { "entry_id" } else { "interval_id" };
    Ok(sqlx::query_scalar(AssertSqlSafe(format!(
        "select l.src_id from cycle_source_link l where l.{column} = $1 and l.profile_id = $2 and {}",
        ch::live_link_sql("l")
    )))
    .bind(id)
    .bind(profile)
    .fetch_all(&mut *conn)
    .await?)
}

/// The stored row a draft targets and its status, by handle, if the proposer can see it, in any
/// lifecycle state. The grant check before a receipt replay stops here: an identical retry after
/// approval gets its receipt, though the target it changed is no longer current.
async fn visible_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
    kind: &str,
) -> ToolResult<Option<(Uuid, String)>> {
    let Some(target) = &draft.target else { return Ok(None) };
    let table = if kind == ENTRY { ENTRY } else { INTERVAL };
    let id = if ctx.principal.identity_mode == "full" {
        Uuid::parse_str(&target.id).ok()
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!("select id from {table} where profile_id = $1")))
            .bind(ctx.permission.profile.id)
            .fetch_all(&mut *conn)
            .await?;
        ids.into_iter()
            .find(|id| v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, kind, *id) == target.id)
    };
    let id = id.ok_or_else(unknown_target)?;
    let (status, src): (String, String) = sqlx::query_as(AssertSqlSafe(format!(
        "select status, src_id from {table} where id = $1 and profile_id = $2"
    )))
    .bind(id)
    .bind(ctx.permission.profile.id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(unknown_target)?;
    // the read rule: the record's own source and its live corroborating sources
    let links = live_links(&mut *conn, ctx.permission.profile.id, kind, id).await?;
    let sources: Vec<String> = std::iter::once(src.clone()).chain(links.iter().cloned()).collect();
    let hidden = crate::gate::hidden_record_sources(conn, ctx.permission, &sources).await?;
    if !record_shown(&hidden, &src, Some(&links)) {
        return Err(unknown_target());
    }
    Ok(Some((id, status)))
}

fn no_fields(draft: &ChangeDraft) -> bool {
    draft.op == ChangeOp::Retract
}

fn patch_of(draft: &ChangeDraft, allowed: &[&str]) -> ToolResult<Map<String, Value>> {
    let patch = draft.fields.clone().unwrap_or_default();
    // the unknown key is the caller's text: the refusal names `fields` and the keys it takes
    if patch.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(field_error("fields", format!("only the keys {}", allowed.join(", "))));
    }
    Ok(patch)
}

fn agent_source(ctx: &ReviewContext<'_>) -> SrcIn {
    SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(ctx.proposer.permission.profile.id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    }
}

/// What approval stores for each field that the draft names with another value (a date or
/// precision after normalization) or changes without naming it (a default, a precision that follows
/// a new end, a value cleared with it). The review card shows these, so a reviewer sees every value
/// approval will store. `before` is the stored version; `adding` when there is none.
fn next_fields(
    before: &Map<String, Value>,
    patch: &Map<String, Value>,
    stored: Map<String, Value>,
    adding: bool,
) -> Map<String, Value> {
    stored
        .into_iter()
        .filter(|(field, value)| match patch.get(field) {
            Some(given) => given != value,
            None if adding => !value.is_null() && value.as_array().is_none_or(|a| !a.is_empty()),
            None => before.get(field).unwrap_or(&Value::Null) != value,
        })
        .collect()
}

fn prepared(
    draft: ChangeDraft,
    before: Map<String, Value>,
    next: Map<String, Value>,
    sources: Vec<String>,
) -> PreparedChange {
    PreparedChange {
        shown_checks: None,
        document: None,
        payload: McpChange {
            draft,
            category: SCOPE.into(),
            sensitive: true,
            manage: false,
            checks: Vec::new(),
            previous_fields: before,
            next_fields: Some(next),
            required_documents: Vec::new(),
            replaces_note: None,
            unassessed_checks: None,
        },
        sources,
    }
}

/// A reviewer must hold both read scopes on their own grant to accept a cycle change.
fn require_reviewer(ctx: &ReviewContext<'_>) -> ToolResult<()> {
    if !ctx.reviewer_permission.own_only().may_read_sensitive(SCOPE) {
        return Err(v2::scope_missing().into());
    }
    Ok(())
}

// ------------------------------------------------------------- cycle_entry ----

pub static ENTRY_DOMAIN: ChangeDomain = ChangeDomain {
    kind: ENTRY,
    available,
    action: |_| "write",
    fields_schema: entry_change_schema,
    authorize: |conn, ctx, draft| {
        Box::pin(async move {
            authorize(ctx)?;
            visible_target(conn, ctx, draft, ENTRY).await?;
            Ok(())
        })
    },
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_entry(conn, ctx, &draft).await?;
            Ok(prepared(draft, candidate.before, candidate.next, candidate.sources))
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_entry(conn, ctx, change).await }),
};

/// Fields a new cycle record must carry. Corrections stay partial.
pub const ADD_REQUIRED: [(&str, &[&str]); 2] = [(ENTRY, &["date"]), (INTERVAL, &["start_on"])];

/// A new `cycle_entry` must carry at least one substantive field alongside `date`: a non-null
/// `flow`, a non-null `pain`, at least one symptom, or a non-blank `note`. Corrections stay partial.
pub(super) fn entry_add_any_of() -> Value {
    json!([
        {"required": ["flow"], "properties": {"flow": {"type": "string"}}},
        {"required": ["pain"], "properties": {"pain": {"type": "integer"}}},
        {"required": ["symptoms"], "properties": {"symptoms": {"type": "array", "minItems": 1}}},
        {
            "required": ["note"],
            "properties": {
                "note": {
                    "type": "string",
                    "pattern": r"[^\u0009-\u000d\u0020\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]",
                }
            }
        }
    ])
}

const ENTRY_FIELDS: &[&str] = &["date", "flow", "pain", "symptoms", "note"];

fn entry_change_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "date": {"type": "string", "format": "date"},
            "flow": {"type": ["string", "null"], "enum": [CYCLE_FLOWS[0], CYCLE_FLOWS[1], CYCLE_FLOWS[2], CYCLE_FLOWS[3], CYCLE_FLOWS[4], null]},
            "pain": {"type": ["integer", "null"], "minimum": CYCLE_PAIN_MIN, "maximum": CYCLE_PAIN_MAX},
            "symptoms": {"type": "array", "uniqueItems": true, "maxItems": CYCLE_MAX_SYMPTOMS, "items": {"enum": CYCLE_SYMPTOMS}},
            "note": {"type": ["string", "null"], "maxLength": CYCLE_NOTE_MAX_CHARS},
        }
    })
}

struct EntryChange {
    target: Option<Uuid>,
    record: Option<CycleEntryIn>,
    before: Map<String, Value>,
    /// [`next_fields`].
    next: Map<String, Value>,
    sources: Vec<String>,
}

fn entry_fields(row: &CycleEntryRow) -> Map<String, Value> {
    Map::from_iter([
        ("date".into(), json!(row.entry_date)),
        ("flow".into(), json!(row.flow)),
        ("pain".into(), json!(row.pain)),
        ("symptoms".into(), json!(row.symptoms)),
        ("note".into(), json!(row.note)),
    ])
}

async fn prepare_entry(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<EntryChange> {
    authorize(ctx)?;
    let target = target_id(&mut *conn, ctx, draft, ENTRY).await?;
    let old = match target {
        Some(id) => Some(
            pr::get_cycle_entry(&mut *conn, ctx.permission, id)
                .await?
                .ok_or_else(unknown_target)?,
        ),
        None => None,
    };
    let before = old.as_ref().map(entry_fields).unwrap_or_default();
    let mut sources: Vec<String> = old.iter().map(|r| r.src_id.clone()).collect();
    if let Some(id) = target {
        sources.extend(live_links(&mut *conn, ctx.permission.profile.id, ENTRY, id).await?);
    }
    if no_fields(draft) {
        return Ok(EntryChange {
            target,
            record: None,
            before,
            next: Map::new(),
            sources,
        });
    }
    let patch = patch_of(draft, ENTRY_FIELDS)?;
    let mut model = before.clone();
    model.extend(patch.clone());
    let date = model
        .get("date")
        .and_then(Value::as_str)
        .and_then(v2::date)
        .ok_or_else(|| field_error("date", "a date as YYYY-MM-DD"))?;
    // the writer's own bound (`validate_cycle_date`): a date it refuses never waits for a review
    if pr::validate_cycle_date("date", date).is_err() {
        return Err(field_error("date", "a date from 0001-01-01 to 9999-12-31"));
    }
    let flow = match model.get("flow") {
        None | Some(Value::Null) => None,
        Some(Value::String(f)) if CYCLE_FLOWS.contains(&f.as_str()) => Some(f.clone()),
        _ => {
            return Err(closed_field_error("flow", &CYCLE_FLOWS, true));
        }
    };
    let pain = match model.get("pain") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .or_else(|| {
                    v.as_f64()
                        .filter(|f| f.is_finite() && f.fract() == 0.0 && *f >= i16::MIN as f64 && *f <= i16::MAX as f64)
                        .map(|f| f as i64)
                })
                .and_then(|p| i16::try_from(p).ok())
                .filter(|p| (CYCLE_PAIN_MIN..=CYCLE_PAIN_MAX).contains(p))
                .ok_or_else(|| {
                    field_error(
                        "pain",
                        format!("a whole number from {CYCLE_PAIN_MIN} to {CYCLE_PAIN_MAX}, or null"),
                    )
                })?,
        ),
    };
    let symptoms = match model.get("symptoms") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|s| {
                s.as_str()
                    .filter(|s| CYCLE_SYMPTOMS.contains(s))
                    .map(str::to_owned)
                    .ok_or_else(|| closed_field_error("symptoms", &CYCLE_SYMPTOMS, false))
            })
            .collect::<ToolResult<Vec<_>>>()?,
        _ => {
            return Err(field_error(
                "symptoms",
                format!("an array of IDs from {}", CYCLE_SYMPTOMS.join(", ")),
            ));
        }
    };
    let note = match model.get("note") {
        None | Some(Value::Null) => None,
        // As the writer stores it: trimmed, and no note when only spaces are left, so the review
        // card shows what approval stores.
        Some(Value::String(n)) if n.chars().count() <= CYCLE_NOTE_MAX_CHARS && !n.contains('\0') => {
            Some(n.trim().to_string()).filter(|n| !n.is_empty())
        }
        _ => {
            return Err(field_error(
                "note",
                format!("text of at most {CYCLE_NOTE_MAX_CHARS} characters, or null"),
            ));
        }
    };
    if flow.is_none() && pain.is_none() && symptoms.is_empty() && note.is_none() {
        return Err(field_error("fields", "at least one of flow, pain, symptoms or note"));
    }
    // One current entry per day: an add or a move onto a logged day is a correction of that day.
    let taken: Option<Uuid> = sqlx::query_scalar(
        "select id from cycle_entry where profile_id = $1 and entry_date = $2 and status = 'current'",
    )
    .bind(ctx.permission.profile.id)
    .bind(date)
    .fetch_optional(&mut *conn)
    .await?;
    if taken.is_some_and(|t| Some(t) != target) {
        return Err(field_error(
            "date",
            "a day with no current entry; correct the logged day instead",
        ));
    }
    let stored = Map::from_iter([
        ("date".into(), json!(date)),
        ("flow".into(), json!(flow)),
        ("pain".into(), json!(pain)),
        ("symptoms".into(), json!(symptoms)),
        ("note".into(), json!(note)),
    ]);
    let next = next_fields(&before, &patch, stored, target.is_none());
    Ok(EntryChange {
        target,
        record: Some(CycleEntryIn {
            profile_id: ctx.permission.profile.id,
            date,
            flow,
            pain,
            symptoms,
            note,
            sensitivity: Vec::new(),
        }),
        before: before
            .into_iter()
            .filter(|(k, _)| patch.contains_key(k) || next.contains_key(k) || k == "date")
            .collect(),
        next,
        sources,
    })
}

async fn apply_entry(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    require_reviewer(ctx)?;
    let candidate = prepare_entry(&mut *conn, &ctx.proposer, &change.draft).await?;
    if !crate::gate::hidden_record_sources(&mut *conn, ctx.reviewer_permission, &candidate.sources)
        .await?
        .is_empty()
    {
        return Err(v2::scope_missing().into());
    }
    let reviewer = ctx.reviewer_permission;
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = agent_source(ctx);
    let (id, src) = match (candidate.target, candidate.record) {
        (None, Some(record)) => {
            let row = pr::add_cycle_entry(conn, reviewer, &record, &SrcRef::New(source), "person").await?;
            (row.id, row.src_id)
        }
        (Some(id), Some(record)) => {
            let row = pr::correct_cycle_entry(
                conn,
                reviewer,
                id,
                &record,
                None,
                &SrcRef::New(source),
                "person",
                reason,
            )
            .await?;
            (row.id, row.src_id)
        }
        (Some(id), None) => {
            pr::retract_cycle_entry(&mut *conn, reviewer, id, reason).await?;
            (id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}

// ---------------------------------------------------------- cycle_interval ----

pub static INTERVAL_DOMAIN: ChangeDomain = ChangeDomain {
    kind: INTERVAL,
    available,
    action: |_| "write",
    fields_schema: interval_change_schema,
    authorize: |conn, ctx, draft| {
        Box::pin(async move {
            authorize(ctx)?;
            visible_target(conn, ctx, draft, INTERVAL).await?;
            Ok(())
        })
    },
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_interval(conn, ctx, &draft).await?;
            Ok(prepared(draft, candidate.before, candidate.next, candidate.sources))
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_interval(conn, ctx, change).await }),
};

const INTERVAL_FIELDS: &[&str] = &[
    "start_on",
    "end_on",
    "start_precision",
    "end_precision",
    "classification",
];

fn interval_change_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "start_on": {"type": "string", "format": "date"},
            "end_on": {"type": ["string", "null"], "format": "date"},
            "start_precision": {"enum": INTERVAL_PRECISIONS},
            "end_precision": {"type": ["string", "null"], "enum": [INTERVAL_PRECISIONS[0], INTERVAL_PRECISIONS[1], INTERVAL_PRECISIONS[2], null]},
            "classification": {"enum": INTERVAL_CLASSIFICATIONS},
        }
    })
}

struct IntervalChange {
    target: Option<Uuid>,
    record: Option<CycleIntervalIn>,
    before: Map<String, Value>,
    /// [`next_fields`].
    next: Map<String, Value>,
    sources: Vec<String>,
}

fn interval_fields(row: &CycleIntervalRow) -> Map<String, Value> {
    Map::from_iter([
        ("start_on".into(), json!(row.start_on)),
        ("end_on".into(), json!(row.end_on)),
        ("start_precision".into(), json!(row.start_precision)),
        ("end_precision".into(), json!(row.end_precision)),
        ("classification".into(), json!(row.classification)),
    ])
}

fn opt_date(model: &Map<String, Value>, field: &str) -> ToolResult<Option<NaiveDate>> {
    match model.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .and_then(v2::date)
            .map(Some)
            .ok_or_else(|| field_error(field, "a date as YYYY-MM-DD")),
    }
}

fn opt_text(model: &Map<String, Value>, field: &str, allowed: &[&str]) -> ToolResult<Option<String>> {
    match model.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => Ok(Some(s.clone())),
        _ => Err(closed_field_error(field, allowed, true)),
    }
}

/// The end precision after a change that moves the end and names no precision: a moved end keeps
/// how precisely the end was known; a first end is known to the day; clearing the end clears its
/// precision. A kept precision the new date does not fit (a month end on another day) is the
/// validator's to refuse, unless the change names a precision.
fn end_precision_after(before: Option<&Value>, end_on: Option<&Value>) -> Value {
    match (end_on.filter(|v| !v.is_null()), before.filter(|v| !v.is_null())) {
        (None, _) => Value::Null,
        (Some(_), Some(kept)) => kept.clone(),
        (Some(_), None) => json!("day"),
    }
}

async fn prepare_interval(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<IntervalChange> {
    authorize(ctx)?;
    let target = target_id(&mut *conn, ctx, draft, INTERVAL).await?;
    let old = match target {
        Some(id) => Some(
            ch::get_interval(&mut *conn, ctx.permission, id)
                .await?
                .ok_or_else(unknown_target)?,
        ),
        None => None,
    };
    let before = old.as_ref().map(interval_fields).unwrap_or_default();
    let mut sources: Vec<String> = old.iter().map(|r| r.src_id.clone()).collect();
    if let Some(id) = target {
        sources.extend(live_links(&mut *conn, ctx.permission.profile.id, INTERVAL, id).await?);
    }
    if no_fields(draft) {
        return Ok(IntervalChange {
            target,
            record: None,
            before,
            next: Map::new(),
            sources,
        });
    }
    let patch = patch_of(draft, INTERVAL_FIELDS)?;
    let mut model = before.clone();
    model.extend(patch.clone());
    if patch.contains_key("end_on") && !patch.contains_key("end_precision") {
        let end_precision = end_precision_after(before.get("end_precision"), model.get("end_on"));
        model.insert("end_precision".into(), end_precision);
    }
    let start_on = opt_date(&model, "start_on")?.ok_or_else(|| field_error("start_on", "a date as YYYY-MM-DD"))?;
    let input = CycleIntervalIn {
        profile_id: ctx.permission.profile.id,
        start_on,
        end_on: opt_date(&model, "end_on")?,
        start_precision: opt_text(&model, "start_precision", &INTERVAL_PRECISIONS)?,
        end_precision: opt_text(&model, "end_precision", &INTERVAL_PRECISIONS)?,
        classification: opt_text(&model, "classification", &INTERVAL_CLASSIFICATIONS)?,
        sensitivity: Vec::new(),
    };
    let valid = ch::validate_interval(&input).map_err(|e| {
        let message = match e {
            ownhealth_core::Error::Invalid(m) => m,
            other => other.to_string(),
        };
        let field = INTERVAL_FIELDS
            .iter()
            .find(|f| message.starts_with(**f))
            .copied()
            .unwrap_or("end_on");
        let reason = message
            .strip_prefix(field)
            .map(|rest| rest.trim_start_matches([':', ' ']))
            .unwrap_or(&message)
            .trim_end_matches('.');
        Fail::from(v2::bad_input_at(&format!("fields.{field}"), reason, None))
    })?;
    let overlap = ch::overlapping_periods(&mut *conn, ctx.permission.profile.id, &valid, target).await?;
    if let Some(other) = overlap.first() {
        let links = live_links(&mut *conn, ctx.permission.profile.id, INTERVAL, other.id).await?;
        let check_sources: Vec<String> = std::iter::once(other.src_id.clone())
            .chain(links.iter().cloned())
            .collect();
        let hidden = crate::gate::hidden_record_sources(&mut *conn, ctx.permission, &check_sources).await?;
        if record_shown(&hidden, &other.src_id, Some(&links)) {
            let end = other
                .end_on
                .map_or_else(|| "an unknown end".to_string(), |d| d.to_string());
            return Err(field_error(
                "start_on",
                format!(
                    "dates that do not overlap the stored period from {} to {end}; correct that period instead",
                    other.start_on
                ),
            ));
        }
        return Err(field_error("start_on", "dates that do not overlap a stored period"));
    }
    let stored = Map::from_iter([
        ("start_on".into(), json!(valid.start_on)),
        ("end_on".into(), json!(valid.end_on)),
        ("start_precision".into(), json!(valid.start_precision)),
        ("end_precision".into(), json!(valid.end_precision)),
        ("classification".into(), json!(valid.classification)),
    ]);
    let next = next_fields(&before, &patch, stored, target.is_none());
    Ok(IntervalChange {
        target,
        record: Some(input),
        before: before
            .into_iter()
            .filter(|(k, _)| patch.contains_key(k) || next.contains_key(k) || k == "start_on")
            .collect(),
        next,
        sources,
    })
}

async fn apply_interval(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    require_reviewer(ctx)?;
    ch::lock_profile_periods(&mut *conn, ctx.proposer.permission.profile.id).await?;
    let candidate = prepare_interval(&mut *conn, &ctx.proposer, &change.draft).await?;
    if !crate::gate::hidden_record_sources(&mut *conn, ctx.reviewer_permission, &candidate.sources)
        .await?
        .is_empty()
    {
        return Err(v2::scope_missing().into());
    }
    let reviewer = ctx.reviewer_permission;
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = agent_source(ctx);
    let (id, src) = match (candidate.target, candidate.record) {
        (None, Some(record)) => {
            let row = ch::add_interval(conn, reviewer, &record, &SrcRef::New(source), "person").await?;
            (row.id, row.src_id)
        }
        (Some(id), Some(record)) => {
            let row = ch::correct_interval(
                conn,
                reviewer,
                id,
                &record,
                None,
                &SrcRef::New(source),
                "person",
                reason,
            )
            .await?;
            (row.id, row.src_id)
        }
        (Some(id), None) => {
            ch::retract_interval(&mut *conn, reviewer, id, reason).await?;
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
#[allow(clippy::unwrap_used)]
mod tests {
    use chrono::{FixedOffset, TimeZone};

    use super::*;

    #[test]
    fn a_note_is_cut_only_when_it_would_not_fit_the_budget() {
        let plain = "a".repeat(pr::CYCLE_NOTE_MAX_CHARS);
        assert_eq!(bounded_note(&plain), (plain.as_str(), false));
        let control = "\u{1}".repeat(pr::CYCLE_NOTE_MAX_CHARS);
        let (shown, cut) = bounded_note(&control);
        assert!(cut);
        assert_eq!(shown.chars().count(), NOTE_SHOWN_ESCAPED / 6);
        // a note of accented text up to the limit stays whole
        let accented = "ñ".repeat(NOTE_SHOWN_ESCAPED / 6);
        assert_eq!(bounded_note(&accented), (accented.as_str(), false));
    }

    #[test]
    fn a_moved_end_keeps_its_precision_and_a_first_end_is_known_to_the_day() {
        let end = json!("2026-09-30");
        assert_eq!(end_precision_after(Some(&json!("month")), Some(&end)), json!("month"));
        assert_eq!(end_precision_after(Some(&Value::Null), Some(&end)), json!("day"));
        assert_eq!(end_precision_after(None, Some(&end)), json!("day"));
        assert_eq!(
            end_precision_after(Some(&json!("month")), Some(&Value::Null)),
            Value::Null
        );
    }

    #[test]
    fn newest_keeps_the_newest_cycles_newest_first() {
        assert_eq!(newest(vec![1, 2, 3, 4], 2), (vec![4, 3], 2));
        assert_eq!(newest(vec![1, 2], 6), (vec![2, 1], 0));
    }

    #[test]
    fn a_pinned_cutoff_moves_the_day_and_label_a_resumed_page_reads() {
        let utc = FixedOffset::east_opt(0).unwrap();
        // the call read the 13th; a writer in flight since before midnight pins the 12th
        let at = utc.with_ymd_and_hms(2026, 12, 13, 0, 0, 5).unwrap();
        let pinned = utc.with_ymd_and_hms(2026, 12, 12, 23, 59, 59).unwrap();
        let first = super::super::AsOf {
            day: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            at: Some(at),
            label: "2026-12-13".into(),
        };
        let page_one = pinned_as_of(&first, pinned);
        // a resumed page takes its day and label from its cursor's cutoff (tools::mod)
        let resumed = super::super::AsOf {
            day: pinned.date_naive(),
            at: Some(pinned),
            label: pinned.date_naive().to_string(),
        };
        assert_eq!(page_one, resumed);
        assert_eq!(
            ch::history_range(None, None, history_day(&page_one)).unwrap(),
            ch::history_range(None, None, history_day(&resumed)).unwrap()
        );
        // control: a pin that kept the cutoff keeps the label as written
        let written = super::super::AsOf {
            day: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            at: Some(at),
            label: "2026-12-13T00:00:05Z".into(),
        };
        assert_eq!(pinned_as_of(&written, at), written);
    }

    #[test]
    fn the_coverage_day_schema_takes_a_minimal_relative_date() {
        let schema = history_data_schema();
        let through = &schema["properties"]["coverage"]["properties"]["through"];
        let validator = jsonschema::options()
            .should_validate_formats(true)
            .build(through)
            .unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        // what minimal mode writes for a coverage day, by the redactor itself
        let relative = crate::redact::relative("2026-12-10", day);
        assert_eq!(relative, "3 days before as_of");
        for value in [json!(relative), json!("same day as as_of"), json!("2026-12-10")] {
            assert!(validator.is_valid(&value), "{value}");
        }
    }

    #[test]
    fn the_history_day_is_the_day_of_the_pinned_cutoff() {
        // A call pinned just before midnight, whose clock read the next day: every page reads to the
        // cutoff's day, the day a resumed page derives from the cursor.
        let cutoff = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 12, 23, 59, 59)
            .unwrap();
        let first = super::super::AsOf {
            day: NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            at: Some(cutoff),
            label: "2026-12-13".into(),
        };
        assert_eq!(history_day(&first), NaiveDate::from_ymd_opt(2026, 12, 12).unwrap());
        let unpinned = super::super::AsOf { at: None, ..first };
        assert_eq!(history_day(&unpinned), NaiveDate::from_ymd_opt(2026, 12, 13).unwrap());
    }
}
