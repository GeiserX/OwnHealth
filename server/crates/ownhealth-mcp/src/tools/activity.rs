//! get_timeline (docs/design/mcp-v2.md): the dated history of a profile as derived events.
//!
//! Each event projects a current row of the record store with the same filters as the app's
//! timeline (`ownhealth-api/src/routes/timeline.rs`): current facts only, sensitive rows only with
//! read:sensitive, and each kind only with the scope that guards it. Events are views; `record_id`
//! names the record a `propose_change` call edits. New kinds join as their domain providers land.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::access::Principal;
use ownhealth_core::documents::{record_document_sql, sensitive_document_sql};
use ownhealth_core::health_log::kinds::SYMPTOM_EPISODE;
use ownhealth_core::pyjson::py_date;
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, PgConnection, Row};
use uuid::Uuid;

use super::{Answer, Call, Keyset, ToolResult, ToolSpec, source, visible_v2_rows};
use crate::gate;
use crate::v2_contract as v2;

pub static SPEC: ToolSpec = ToolSpec {
    name: "get_timeline",
    title: "Dated history",
    description: "Dated events of a profile: lab draws, conditions, medications, immunizations, procedures, \
symptom episodes, visits, imaging studies and documents (lab report files included), each with its source citation and the handle of the record behind \
it. Events are derived views: read or correct the record by its handle.",
    input_schema,
    any_scope: &["read:labs", "read:vitals", "read:records", "read:wearables"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

/// The event kinds with a domain provider today; the design's other kinds join as lanes land.
const KINDS: [&str; 9] = [
    "condition",
    "document",
    "imaging",
    "immunization",
    "lab",
    "medication",
    "procedure",
    "symptom_episode",
    "visit",
];

/// The scope that guards a kind's facts, as the app's timeline gates them.
fn scope(kind: &str) -> &'static str {
    match kind {
        "lab" => "read:labs",
        _ => "read:records",
    }
}

fn input_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.extend([
        ("profile".into(), v2::id_schema()),
        ("from".into(), json!({"type": "string", "format": "date"})),
        ("to".into(), json!({"type": "string", "format": "date"})),
        (
            "kinds".into(),
            json!({"type": "array", "items": {"enum": KINDS}, "maxItems": 16}),
        ),
    ]);
    json!({
        "type": "object",
        "required": ["profile"],
        "properties": properties,
        "additionalProperties": false,
    })
}

pub fn data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["events"],
        "properties": {
            "events": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["id", "kind", "date", "label"],
                    "properties": {
                        "id": v2::id_schema(),
                        "kind": {"enum": KINDS},
                        "date": {"type": "string"},
                        "label": {"type": ["object", "string"]},
                        "status": {"type": "string"},
                        "end_date": {"type": "string"},
                        "record_id": v2::id_schema(),
                        "src": v2::src_schema(),
                    },
                    "additionalProperties": false,
                },
            },
        },
        "additionalProperties": false,
    })
}

/// The words of one language; only the labels this tool generates, never record text.
struct Words {
    draw: &'static str,
    draw1: &'static str,
    visit: &'static str,
    imaging: &'static str,
    doc_types: &'static [(&'static str, &'static str)],
    document: &'static str,
}

const EN: Words = Words {
    draw: "Lab report · {n} results",
    draw1: "Lab report · 1 result",
    visit: "Visit",
    imaging: "Imaging study",
    doc_types: &[
        ("discharge", "Discharge report"),
        ("imaging_report", "Imaging report"),
        ("prescription", "Prescription"),
        ("ecg", "ECG"),
        ("lab_report", "Lab report file"),
    ],
    document: "Document",
};

const ES: Words = Words {
    draw: "Analítica · {n} resultados",
    draw1: "Analítica · 1 resultado",
    visit: "Visita médica",
    imaging: "Estudio de imagen",
    doc_types: &[
        ("discharge", "Informe de alta"),
        ("imaging_report", "Informe de imagen"),
        ("prescription", "Receta"),
        ("ecg", "Electrocardiograma"),
        ("lab_report", "Archivo de analítica"),
    ],
    document: "Documento",
};

const WORDS: &[(&str, &Words)] = &[("es", &ES), ("en", &EN)];

/// Every fixed phrase this tool writes, for the wording gate (`wording_all.rs`).
pub fn phrases() -> Value {
    let one = |w: &Words| {
        let mut v = vec![w.draw, w.draw1, w.visit, w.imaging, w.document];
        v.extend(w.doc_types.iter().map(|(_, t)| *t));
        v
    };
    WORDS
        .iter()
        .map(|(l, w)| (l.to_string(), json!(one(w))))
        .collect::<Map<String, Value>>()
        .into()
}

/// The read every kind shares: the caller, the profile, the clock cutoff and the language's words.
struct Ctx<'a> {
    principal: &'a Principal,
    secret: &'a str,
    pid: Uuid,
    cutoff: Option<DateTime<Utc>>,
    words: &'a Words,
}

impl Ctx<'_> {
    fn handle(&self, kind: &str, id: Uuid) -> String {
        v2::record_handle(self.secret, self.principal, kind, id)
    }
}

/// How far a reader may see one kind of file: not at all, its plain files, or every file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    None,
    Plain,
    Sensitive,
}

/// What an event keeps beside its JSON: what the pipeline needs after the gate prunes rows.
struct Meta {
    /// The backing row's own id, for the audit trail.
    backing: Option<Uuid>,
    /// The report an imaging event folded in; the answer drops that report's document event.
    report: Option<Uuid>,
}

struct Event {
    json: Value,
    meta: Meta,
}

fn event(id: String, kind: &'static str, day: NaiveDate, label: Value, extra: &[(&str, Value)]) -> Value {
    let mut row = Map::from_iter([
        ("id".into(), json!(id)),
        ("kind".into(), json!(kind)),
        ("date".into(), json!(py_date(&day))),
        ("label".into(), label),
    ]);
    for (k, v) in extra {
        if !v.is_null() {
            row.insert((*k).into(), v.clone());
        }
    }
    Value::Object(row)
}

fn text(r: &PgRow, col: &str) -> ToolResult<Option<String>> {
    Ok(r.try_get::<Option<String>, _>(col)?)
}

fn day(r: &PgRow, col: &str) -> ToolResult<Option<NaiveDate>> {
    Ok(r.try_get::<Option<NaiveDate>, _>(col)?)
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.is_empty())
}

/// What is true now on a clinical table aliased `a`: current, not superseded, sensitive only when
/// the `$2` flag allows it.
fn live(a: &str) -> String {
    format!("{a}.status = 'current' and {a}.superseded_at is null and ($2 or cardinality({a}.sensitivity) = 0)")
}

async fn rows(conn: &mut PgConnection, sql: String, ctx: &Ctx<'_>, sens: bool) -> ToolResult<Vec<PgRow>> {
    Ok(sqlx::query(AssertSqlSafe(sql))
        .bind(ctx.pid)
        .bind(sens)
        .bind(ctx.cutoff)
        .fetch_all(conn)
        .await?)
}

/// One event per draw: report_key when the importer set it, else the document, else the day.
async fn labs(conn: &mut PgConnection, ctx: &Ctx<'_>, sens: bool) -> ToolResult<Vec<Event>> {
    let sql = format!(
        "select min(o.effective_at)::date as day, count(*) as n, min(o.id::text)::uuid as id, min(o.src_id) as src \
         from observation o \
         where o.profile_id = $1 and o.category = 'laboratory' and {} and o.recorded_at <= $3 \
         group by coalesce(o.report_key, o.document_id::text, o.effective_at::date::text)",
        live("o")
    );
    let mut out = Vec::new();
    for r in rows(conn, sql, ctx, sens).await? {
        let Some(d) = day(&r, "day")? else { continue };
        let n: i64 = r.try_get("n")?;
        let id: Uuid = r.try_get("id")?;
        let title = if n == 1 {
            ctx.words.draw1.to_string()
        } else {
            ctx.words.draw.replace("{n}", &n.to_string())
        };
        out.push(Event {
            json: event(
                ctx.handle("lab", id),
                "lab",
                d,
                json!(title),
                &[("src", json!(text(&r, "src")?))],
            ),
            meta: Meta {
                backing: None,
                report: None,
            },
        });
    }
    Ok(out)
}

async fn conditions(conn: &mut PgConnection, ctx: &Ctx<'_>, sens: bool) -> ToolResult<Vec<Event>> {
    let sql = format!(
        "select c.id, c.text, c.clinical_status, c.abatement, \
         coalesce(c.onset, c.effective_at::date, c.recorded_at::date) as day, c.src_id, s.kind as src_kind \
         from condition c join src s on s.id = c.src_id where c.profile_id = $1 and {} and c.recorded_at <= $3",
        live("c")
    );
    let mut out = Vec::new();
    for r in rows(conn, sql, ctx, sens).await? {
        let Some(d) = day(&r, "day")? else { continue };
        let row_id: Uuid = r.try_get("id")?;
        let origin = source::origin_for_kind(text(&r, "src_kind")?.as_deref());
        let handle = ctx.handle("condition", row_id);
        out.push(Event {
            json: event(
                handle.clone(),
                "condition",
                d,
                untrusted(text(&r, "text")?.as_deref(), origin)?,
                &[
                    ("record_id", json!(handle)),
                    ("status", json!(text(&r, "clinical_status")?)),
                    ("end_date", json!(day(&r, "abatement")?.map(|d| py_date(&d)))),
                    ("src", json!(text(&r, "src_id")?)),
                ],
            ),
            meta: Meta {
                backing: Some(row_id),
                report: None,
            },
        });
    }
    Ok(out)
}

async fn medications(conn: &mut PgConnection, ctx: &Ctx<'_>, sens: bool) -> ToolResult<Vec<Event>> {
    let sql = format!(
        "select m.id, m.name, m.strength, m.stopped, m.med_status, \
         coalesce(m.started, m.effective_at::date, m.recorded_at::date) as day, m.src_id, s.kind as src_kind \
         from medication_statement m join src s on s.id = m.src_id \
         where m.profile_id = $1 and {} and m.recorded_at <= $3",
        live("m")
    );
    let mut out = Vec::new();
    for r in rows(conn, sql, ctx, sens).await? {
        let Some(d) = day(&r, "day")? else { continue };
        let row_id: Uuid = r.try_get("id")?;
        let origin = source::origin_for_kind(text(&r, "src_kind")?.as_deref());
        let name = [text(&r, "name")?, text(&r, "strength")?]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let handle = ctx.handle("medication", row_id);
        out.push(Event {
            json: event(
                handle.clone(),
                "medication",
                d,
                untrusted(Some(&name), origin)?,
                &[
                    ("record_id", json!(handle)),
                    ("status", json!(text(&r, "med_status")?)),
                    ("end_date", json!(day(&r, "stopped")?.map(|d| py_date(&d)))),
                    ("src", json!(text(&r, "src_id")?)),
                ],
            ),
            meta: Meta {
                backing: Some(row_id),
                report: None,
            },
        });
    }
    Ok(out)
}

async fn immunizations(conn: &mut PgConnection, ctx: &Ctx<'_>, sens: bool) -> ToolResult<Vec<Event>> {
    let sql = format!(
        "select i.id, i.vaccine, coalesce(i.occurred, i.effective_at::date) as day, i.src_id, s.kind as src_kind \
         from immunization i join src s on s.id = i.src_id \
         where i.profile_id = $1 and {} and i.recorded_at <= $3",
        live("i")
    );
    let mut out = Vec::new();
    for r in rows(conn, sql, ctx, sens).await? {
        let Some(d) = day(&r, "day")? else { continue };
        let row_id: Uuid = r.try_get("id")?;
        let origin = source::origin_for_kind(text(&r, "src_kind")?.as_deref());
        let handle = ctx.handle("immunization", row_id);
        out.push(Event {
            json: event(
                handle.clone(),
                "immunization",
                d,
                untrusted(text(&r, "vaccine")?.as_deref(), origin)?,
                &[("record_id", json!(handle)), ("src", json!(text(&r, "src_id")?))],
            ),
            meta: Meta {
                backing: Some(row_id),
                report: None,
            },
        });
    }
    Ok(out)
}

async fn procedures(conn: &mut PgConnection, ctx: &Ctx<'_>, sens: bool) -> ToolResult<Vec<Event>> {
    let sql = format!(
        "select p.id, p.text, coalesce(p.performed, p.effective_at::date) as day, p.src_id, s.kind as src_kind \
         from procedure p join src s on s.id = p.src_id \
         where p.profile_id = $1 and {} and p.recorded_at <= $3",
        live("p")
    );
    let mut out = Vec::new();
    for r in rows(conn, sql, ctx, sens).await? {
        let Some(d) = day(&r, "day")? else { continue };
        let row_id: Uuid = r.try_get("id")?;
        let origin = source::origin_for_kind(text(&r, "src_kind")?.as_deref());
        let handle = ctx.handle("procedure", row_id);
        out.push(Event {
            json: event(
                handle.clone(),
                "procedure",
                d,
                untrusted(text(&r, "text")?.as_deref(), origin)?,
                &[("record_id", json!(handle)), ("src", json!(text(&r, "src_id")?))],
            ),
            meta: Meta {
                backing: Some(row_id),
                report: None,
            },
        });
    }
    Ok(out)
}

async fn symptom_episodes(conn: &mut PgConnection, ctx: &Ctx<'_>, sens: bool) -> ToolResult<Vec<Event>> {
    let sql = format!(
        "select e.id, e.symptom, (e.effective_at at time zone 'UTC')::date as day, \
         coalesce(e.ended_on, (e.ended_at at time zone 'UTC')::date) as end_day, e.src_id, s.kind as src_kind \
         from symptom_episode e join src s on s.id = e.src_id \
         where e.profile_id = $1 and e.status = 'current' and e.superseded_at is null \
         and ($2 or cardinality({}) = 0) and e.recorded_at <= $3",
        // A linked record labelled later protects the episode too, as in list_records.
        SYMPTOM_EPISODE.sensitivity_sql("e")
    );
    let mut out = Vec::new();
    for r in rows(conn, sql, ctx, sens).await? {
        let Some(d) = day(&r, "day")? else { continue };
        let row_id: Uuid = r.try_get("id")?;
        let origin = source::origin_for_kind(text(&r, "src_kind")?.as_deref());
        let handle = ctx.handle("symptom_episode", row_id);
        out.push(Event {
            json: event(
                handle.clone(),
                "symptom_episode",
                d,
                untrusted(text(&r, "symptom")?.as_deref(), origin)?,
                &[
                    ("record_id", json!(handle)),
                    ("end_date", json!(day(&r, "end_day")?)),
                    ("src", json!(text(&r, "src_id")?)),
                ],
            ),
            meta: Meta {
                backing: Some(row_id),
                report: None,
            },
        });
    }
    Ok(out)
}

async fn visits(conn: &mut PgConnection, ctx: &Ctx<'_>, sens: bool) -> ToolResult<Vec<Event>> {
    let sql = format!(
        "select e.id, e.reason_text, e.provider_name, coalesce(e.period_start, e.effective_at)::date as day, \
         e.period_end::date as end_day, e.src_id, s.kind as src_kind \
         from encounter e join src s on s.id = e.src_id \
         where e.profile_id = $1 and {} and e.recorded_at <= $3",
        live("e")
    );
    let mut out = Vec::new();
    for r in rows(conn, sql, ctx, sens).await? {
        let Some(d) = day(&r, "day")? else { continue };
        let row_id: Uuid = r.try_get("id")?;
        let origin = source::origin_for_kind(text(&r, "src_kind")?.as_deref());
        let label = match non_empty(text(&r, "reason_text")?).or(non_empty(text(&r, "provider_name")?)) {
            Some(v) => untrusted(Some(&v), origin)?,
            None => json!(ctx.words.visit),
        };
        let handle = ctx.handle("visit", row_id);
        out.push(Event {
            json: event(
                handle.clone(),
                "visit",
                d,
                label,
                &[
                    ("record_id", json!(handle)),
                    ("end_date", json!(day(&r, "end_day")?.map(|d| py_date(&d)))),
                    ("src", json!(text(&r, "src_id")?)),
                ],
            ),
            meta: Meta {
                backing: Some(row_id),
                report: None,
            },
        });
    }
    Ok(out)
}

/// The documents a timeline shows, as the app's timeline filters them.
fn shown_document_sql(sens: bool) -> String {
    let hide = if sens {
        String::new()
    } else {
        format!(" and not {}", sensitive_document_sql("d.id"))
    };
    format!("d.status = 'active' and {}{hide}", record_document_sql("d"))
}

/// One event per current study; a study with no study date sits on its report's day, else on the
/// day it was recorded, as the app's timeline places it.
async fn imaging(conn: &mut PgConnection, ctx: &Ctx<'_>, sens: bool) -> ToolResult<Vec<Event>> {
    let sql = format!(
        "select i.id, i.modality, i.description, coalesce(i.study_date, r.day, i.recorded_at::date) as day, \
         r.id as report, i.src_id, s.kind as src_kind \
         from imaging_study i join src s on s.id = i.src_id \
         left join lateral (select d.id, coalesce(d.collected_at, d.reported_at)::date as day from document d \
           where d.id = i.report_document_id and d.profile_id = i.profile_id and {}) r on true \
         where i.profile_id = $1 and i.status = 'current' and i.recorded_at <= $2 order by i.id",
        shown_document_sql(sens)
    );
    let rows = sqlx::query(AssertSqlSafe(sql))
        .bind(ctx.pid)
        .bind(ctx.cutoff)
        .fetch_all(conn)
        .await?;
    let mut out = Vec::new();
    for r in rows {
        let Some(d) = day(&r, "day")? else { continue };
        let row_id: Uuid = r.try_get("id")?;
        let origin = source::origin_for_kind(text(&r, "src_kind")?.as_deref());
        let label = match non_empty(text(&r, "description")?).or(non_empty(text(&r, "modality")?)) {
            Some(v) => untrusted(Some(&v), origin)?,
            None => json!(ctx.words.imaging),
        };
        let handle = ctx.handle("imaging", row_id);
        let report: Option<Uuid> = r.try_get("report")?;
        out.push(Event {
            json: event(
                handle.clone(),
                "imaging",
                d,
                label,
                &[("record_id", json!(handle)), ("src", json!(text(&r, "src_id")?))],
            ),
            meta: Meta {
                backing: Some(row_id),
                report,
            },
        });
    }
    Ok(out)
}

/// Documents that are not genome files or raw wearables exports, on the day they were collected,
/// else reported; one with neither date has no place on the timeline. A lab report's file shows only
/// to a reader of lab reports (read:labs, and read:sensitive for a sensitive one), as the file itself
/// opens; every other document under read:records (and read:sensitive for a sensitive one).
async fn documents(conn: &mut PgConnection, ctx: &Ctx<'_>, others: Access, labs: Access) -> ToolResult<Vec<Event>> {
    let hidden_sensitive = format!("not {}", sensitive_document_sql("d.id"));
    let shown = |access: Access| match access {
        Access::None => "false",
        Access::Plain => hidden_sensitive.as_str(),
        Access::Sensitive => "true",
    };
    let (labs_shown, others_shown) = (shown(labs), shown(others));
    let sql = format!(
        "select d.id, d.doc_type, d.collected_at, coalesce(d.collected_at, d.reported_at)::date as day \
         from document d where d.profile_id = $1 and d.status = 'active' and {records} \
         and d.doc_type is distinct from 'genomics' \
         and (case when d.doc_type = 'lab_report' then {labs_shown} else {others_shown} end) \
         and d.created_at <= $2 order by d.id",
        records = record_document_sql("d"),
    );
    let rows = sqlx::query(AssertSqlSafe(sql))
        .bind(ctx.pid)
        .bind(ctx.cutoff)
        .fetch_all(conn)
        .await?;
    let mut out = Vec::new();
    for r in rows {
        let Some(d) = day(&r, "day")? else { continue };
        let doc_id: Uuid = r.try_get("id")?;
        let doc_type = text(&r, "doc_type")?;
        let title = ctx
            .words
            .doc_types
            .iter()
            .find(|(k, _)| Some(*k) == doc_type.as_deref())
            .map_or(ctx.words.document, |(_, w)| *w);
        let collected: Option<DateTime<Utc>> = r.try_get("collected_at")?;
        let handle = super::observations::doc_handle(doc_id, collected);
        out.push(Event {
            json: event(
                handle.clone(),
                "document",
                d,
                json!(title),
                &[("record_id", json!(handle))],
            ),
            meta: Meta {
                backing: Some(doc_id),
                report: None,
            },
        });
    }
    Ok(out)
}

fn sort_key(row: &Value) -> (&str, &str) {
    (
        row["date"].as_str().unwrap_or_default(),
        row["id"].as_str().unwrap_or_default(),
    )
}

fn key(row: &Value) -> Value {
    json!([row["date"], row["id"]])
}

pub async fn get_timeline(call: &mut Call<'_>) -> ToolResult<Answer> {
    let date_arg = |name| {
        call.arg_str(name)
            .map(|value| v2::date(value).ok_or_else(|| super::Fail::from(v2::bad_input())))
            .transpose()
    };
    let (from, to) = (date_arg("from")?, date_arg("to")?);
    if from.zip(to).is_some_and(|(from, to)| from > to) {
        return Err(v2::bad_input().into());
    }
    let raw: Vec<&str> = match call.args.get("kinds") {
        None => KINDS.to_vec(),
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
        Some(_) => return Err(v2::bad_input().into()),
    };
    if raw.iter().any(|k| !KINDS.contains(k)) {
        return Err(v2::bad_input().into());
    }
    // the 'static names, so the set outlives the mutable borrows of the call below
    let asked: BTreeSet<&'static str> = raw
        .iter()
        .filter_map(|k| KINDS.iter().copied().find(|known| known == k))
        .collect();
    let after: Option<(String, String)> = call
        .inner_cursor
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| v2::bad_cursor())?;
    let secret = call.rt.settings.secret_key.clone();
    let (pid, sens_labs, sens_records) = {
        let perm = call.perm()?;
        (
            perm.profile.id,
            perm.may_read_sensitive("read:labs"),
            perm.may_read_sensitive("read:records"),
        )
    };
    let want: BTreeSet<&str> = asked.iter().copied().filter(|k| call.has(scope(k))).collect();
    let access = |scope: &str, sensitive: bool| match (call.has(scope), sensitive) {
        (false, _) => Access::None,
        (true, false) => Access::Plain,
        (true, true) => Access::Sensitive,
    };
    let lab_files = access("read:labs", sens_labs);
    let other_files = access("read:records", sens_records);
    let ctx = Ctx {
        principal: call.principal,
        secret: &secret,
        pid,
        cutoff: call.as_of.at_utc(),
        words: ownhealth_core::langs::pick(WORDS, &call.lang),
    };

    let mut events: Vec<Event> = Vec::new();
    {
        let conn = &mut *call.conn;
        if want.contains("lab") {
            events.extend(labs(conn, &ctx, sens_labs).await?);
        }
        if want.contains("condition") {
            events.extend(conditions(conn, &ctx, sens_records).await?);
        }
        if want.contains("medication") {
            events.extend(medications(conn, &ctx, sens_records).await?);
        }
        if want.contains("immunization") {
            events.extend(immunizations(conn, &ctx, sens_records).await?);
        }
        if want.contains("procedure") {
            events.extend(procedures(conn, &ctx, sens_records).await?);
        }
        if want.contains("symptom_episode") {
            events.extend(symptom_episodes(conn, &ctx, sens_records).await?);
        }
        if want.contains("visit") {
            events.extend(visits(conn, &ctx, sens_records).await?);
        }
        if want.contains("imaging") {
            events.extend(imaging(conn, &ctx, sens_records).await?);
        }
        // a reader of lab reports sees their files without read:records; the other documents
        // stay withheld by scope
        if asked.contains("document") && (other_files != Access::None || lab_files != Access::None) {
            events.extend(documents(conn, &ctx, other_files, lab_files).await?);
        }
    }
    let mut metas: HashMap<String, Meta> = HashMap::with_capacity(events.len());
    let mut jsons: Vec<Value> = Vec::with_capacity(events.len());
    for e in events {
        let id = e.json["id"].as_str().unwrap_or_default().to_string();
        metas.insert(id, e.meta);
        jsons.push(e.json);
    }
    // visibility first, then filtering, counting and paging (the v2 read policy)
    let (mut rows, mut withheld) = visible_v2_rows(call, jsons).await?;
    for kind in asked.difference(&want) {
        withheld.by_scope.insert(gate::scope_label(scope(kind)));
    }
    let (from_s, to_s) = (from.map(|d| py_date(&d)), to.map(|d| py_date(&d)));
    rows.retain(|row| {
        let date = row["date"].as_str().unwrap_or_default();
        from_s.as_deref().is_none_or(|f| date >= f) && to_s.as_deref().is_none_or(|t| date <= t)
    });
    // a report an imaging event of the answer names is part of that study's event, not a document
    // event of its own; only a study event the answer holds takes it (the app's fold_reports)
    let named: BTreeSet<Uuid> = rows
        .iter()
        .filter(|row| row["kind"] == "imaging")
        .filter_map(|row| row["id"].as_str().and_then(|id| metas.get(id)).and_then(|m| m.report))
        .collect();
    if !named.is_empty() {
        rows.retain(|row| {
            row["kind"] != "document"
                || row["id"]
                    .as_str()
                    .and_then(|id| metas.get(id))
                    .and_then(|m| m.backing)
                    .is_none_or(|id| !named.contains(&id))
        });
    }
    rows.retain(|row| {
        let (when, id) = sort_key(row);
        after
            .as_ref()
            .is_none_or(|(a_when, a_id)| when < a_when.as_str() || (when == a_when.as_str() && id > a_id.as_str()))
    });
    rows.sort_unstable_by(|a, b| {
        let (a_when, a_id) = sort_key(a);
        let (b_when, b_id) = sort_key(b);
        b_when.cmp(a_when).then_with(|| a_id.cmp(b_id))
    });
    let limit = v2::collection_limit(&call.args);
    let more = rows.len() > limit;
    rows.truncate(limit);
    let audit = rows
        .iter()
        .filter_map(|row| {
            let handle = row["record_id"].as_str()?;
            let backing = row["id"]
                .as_str()
                .and_then(|id| metas.get(id))
                .and_then(|m| m.backing)?;
            Some((handle.to_owned(), backing))
        })
        .collect();

    let mut answer = Answer::new(Map::from_iter([("events".into(), json!(rows))]));
    answer.pageable = Some("events");
    answer.keyset = Some(Keyset { more, key });
    answer.audit_record_handles = audit;
    answer.withheld = Some(Value::Object(withheld.as_map()));
    answer.prune = false;
    Ok(answer)
}
