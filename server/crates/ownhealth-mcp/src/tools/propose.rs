//! propose (`mcp/tools/propose.py`, mcp.md 5.8, 9.3): the only write tool. The agent proposes,
//! OwnHealth checks, a person confirms in the review queue. Nothing here writes a fact: every call
//! creates (or, for the same payload, returns) one `agent_proposal` review item. Rows that fail a
//! check are queued and marked, never dropped, and an agent proposal never auto-accepts.
//!
//! The accept handler at the bottom runs only when a person accepts the item in the review queue.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use futures::future::BoxFuture;
use ownhealth_core::access::{self, ProfileRef, live_mcp_principal, lock_own_permission};
use ownhealth_core::documents::document_is_sensitive;
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src, resolve_src};
use ownhealth_core::records::{
    MedicationIn, RecordIn, RecordOptions, active_medications, add_record, get_record, supersede_record,
};
use ownhealth_core::review::{ReviewItem, ReviewItemIn, create_item, register_accept_handler};
use ownhealth_core::review_locks::{lock_document_for_profile, lock_open_agent_proposal};
use ownhealth_core::text::untrusted;
use ownhealth_core::{Error, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use super::{Answer, Call, ToolResult, ToolSpec, parse_iso_date, start_of_day};
use crate::envelope::{ToolError, dumps, py_float};
use crate::gate::{self, READ_SCOPES};
use crate::limits::MAX_PROPOSAL_ROWS;
use crate::services::ProposedRow;

pub const PROPOSAL_SOURCE_MISMATCH: &str = "the proposal row cites a different document";

pub use ownhealth_core::review::HIDDEN_CHECKS;

pub(super) const LIMITATION: &str = "Nothing is saved until a person confirms it in the review queue.";

#[allow(clippy::unwrap_used)]
// These validation patterns are source literals.
static SRC_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^src_[a-z0-9_]+$").unwrap());

/// Keep actionable errors for known requests before the closed schema rejects them.
pub(super) fn check_limits(args: &Map<String, Value>) -> ToolResult<()> {
    match args.get("kind").and_then(Value::as_str) {
        Some("finding_status") => Err(ToolError::fix(
            "bad_input",
            "OwnHealth cannot apply a genome finding status through propose.",
            "Propose a note attached to the finding's src id instead (kind note, attach_to).",
        )
        .into()),
        Some("observations")
            if args
                .get("payload")
                .and_then(|p| p.get("rows"))
                .and_then(Value::as_array)
                .is_some_and(|rows| rows.len() > MAX_PROPOSAL_ROWS) =>
        {
            Err(ToolError::fix(
                "propose_cap",
                format!("At most {MAX_PROPOSAL_ROWS} rows per call."),
                "Split the proposal.",
            )
            .into())
        }
        _ => Ok(()),
    }
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "profile": {"type": "string"},
            "kind": {"enum": ["observations", "note", "medication"]},
            "payload": {"type": "object", "description": "Its fields depend on kind; see the allOf branches."},
            "cursor": {
                "type": "string",
                "description": "next_cursor of a proposal whose rows did not fit: repeat the same call with it to read \
    the next rows. A repeat finds the same proposal; nothing new is queued or charged.",
            },
            "request_id": {
                "type": "string",
                "format": "uuid",
                "description": "A UUID you choose for this proposal. Retrying with the same request_id returns the \
    first answer and the proposal's review_status, even after a person decided it; a new request_id is a new proposal. \
    Without it, a retry matches only a proposal that is still open.",
            },
            "based_on": {
                "type": "array",
                "items": {"type": "string", "maxLength": 80},
                "maxItems": 200,
                "description": "src or doc ids the agent read",
            },
        },
        "required": ["kind", "payload"],
        "allOf": [
            {"if": {"properties": {"kind": {"const": "observations"}}, "required": ["kind"]},
             "then": {"properties": {"payload": observations_schema()}}},
            {"if": {"properties": {"kind": {"const": "note"}}, "required": ["kind"]},
             "then": {"properties": {"payload": note_schema()}}},
            {"if": {"properties": {"kind": {"const": "medication"}}, "required": ["kind"]},
             "then": {"properties": {"payload": medication_schema()}}},
        ],
        "additionalProperties": false,
    })
}

fn text(min: usize, max: Option<usize>, nullable: bool) -> Value {
    let mut t = json!({"type": if nullable { json!(["string", "null"]) } else { json!("string") }, "minLength": min});
    if let Some(max) = max {
        t["maxLength"] = json!(max);
    }
    t
}

fn observations_schema() -> Value {
    json!({
        "type": "object",
        "required": ["doc_id", "rows"],
        "properties": {
            "doc_id": {"type": "string", "maxLength": 80,
                       "description": "The document the rows were read from: a doc_id from list_documents or list_pending_documents."},
            "rows": {
                "type": "array", "minItems": 1, "maxItems": MAX_PROPOSAL_ROWS,
                "items": {
                    "type": "object",
                    "required": ["name", "value", "date", "page"],
                    "properties": {
                        "name": text(1, Some(200), false),
                        "value": {"type": ["string", "number"], "description": "As printed: 97, \"1,62\", \"<5\"."},
                        "unit": text(0, Some(40), true),
                        "range": text(0, Some(80), true),
                        "flag": text(0, Some(10), true),
                        "date": {"type": "string", "format": "date", "description": "YYYY-MM-DD, the day measured."},
                        "page": {"type": ["integer", "string"], "minimum": 1, "maximum": 10000,
                                 "description": "The page, from 1. A whole number in a string, such as \"2\", is read as that number."},
                        "bbox": {"type": ["array", "null"], "items": {"type": ["number", "string"]}, "minItems": 4, "maxItems": 4,
                                 "description": "x0 top x1 bottom from get_document_page. Numbers in strings are read as numbers."},
                    },
                    "additionalProperties": false,
                },
            },
        },
        "additionalProperties": false,
    })
}

fn note_schema() -> Value {
    json!({
        "type": "object",
        "required": ["text"],
        "properties": {
            "text": text(1, Some(4000), false),
            "attach_to": {"type": ["string", "null"],
                          "description": "A src id the note is about, or \"status\" (the default) for the profile's priorities."},
            "lang": {"enum": ["es", "en", null]},
        },
        "additionalProperties": false,
    })
}

fn medication_schema() -> Value {
    json!({
        "type": "object",
        "required": ["action", "name", "date"],
        "properties": {
            "action": {"enum": ["start", "stop", "change"]},
            "kind": {"enum": ["medication", "supplement", null],
                     "description": "For start, what to create; for stop or change, which kind of record the name means."},
            "name": text(1, Some(200), false),
            "dose": text(0, Some(100), true),
            "schedule": text(0, Some(100), true),
            "prescriber": text(0, Some(200), true),
            "date": {"type": "string", "format": "date"},
            "reason": text(0, Some(500), true),
        },
        "additionalProperties": false,
    })
}

pub static SPEC: ToolSpec = ToolSpec {
    name: "propose",
    title: "Propose a change for review",
    description: "Propose, for a person to review, one of three things: observations read off a stored document \
(kind observations, with doc_id, page, bbox and value), a note (kind note), or a medication start, stop or \
change (kind medication). OwnHealth checks each row (code, unit, plausibility, the value grounded on the page) \
and queues the proposal; rows that fail a check are still queued and marked. An observation row may also carry \
the printed range and flag. Each row's read_as shows the number, comparator and unit it would be stored as; \
numbers are read with the report's separators, and when the report's language is unknown a number that reads \
two ways (6.800) is held for a person. To add, correct or retract any other record (conditions, allergies, \
immunizations, procedures, visits, appointments, supplement plans, family history, or one observation by its \
record id), use propose_change. Nothing is saved until a person confirms it in the review queue. The answer's \
proposal_id is prop_ and 8 hex digits; review_url opens the item. List in based_on the src or doc ids you \
read. Never propose a value that is not on the page.",
    input_schema: schema,
    any_scope: &["write:propose"],
    all_scopes: &[],
    profile_bound: true,
    read_only: false,
};

// ------------------------------------------------------- payload validation ----
// The pydantic models of propose.py: the same fields, defaults, limits and `model_dump(mode="json")`
// output. Unknown keys are refused before a proposal can be queued.

/// (dotted location, message) of the first invalid field.
type Invalid = (String, String);

struct Obj<'a> {
    m: &'a Map<String, Value>,
    at: String,
}

fn loc(at: &str, key: &str) -> String {
    if at.is_empty() {
        key.to_string()
    } else {
        format!("{at}.{key}")
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("{n} {word}")
    } else {
        format!("{n} {word}s")
    }
}

fn literal_list(values: &[&str]) -> String {
    let quoted: Vec<String> = values.iter().map(|v| format!("'{v}'")).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => String::new(),
    }
}

impl<'a> Obj<'a> {
    fn of(v: &'a Value, at: &str, model: &str) -> std::result::Result<Obj<'a>, Invalid> {
        match v {
            Value::Object(m) => Ok(Obj { m, at: at.to_string() }),
            _ => Err((
                at.to_string(),
                format!("Input should be a valid dictionary or instance of {model}"),
            )),
        }
    }

    fn err(&self, key: &str, msg: impl Into<String>) -> Invalid {
        (loc(&self.at, key), msg.into())
    }

    /// The first key the payload does not define: a misspelt field is an error, never dropped.
    fn closed(&self, keys: &[&str]) -> std::result::Result<(), Invalid> {
        match self.m.keys().find(|k| !keys.contains(&k.as_str())) {
            Some(k) => Err(self.err(
                k,
                format!("Extra inputs are not permitted; the fields are {}", keys.join(", ")),
            )),
            None => Ok(()),
        }
    }

    fn present(&self, key: &str) -> Option<&'a Value> {
        self.m.get(key)
    }

    fn str_opt(
        &self,
        key: &str,
        min: usize,
        max: Option<usize>,
        pattern: Option<&Regex>,
    ) -> std::result::Result<Option<String>, Invalid> {
        match self.present(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => {
                let n = s.chars().count();
                if n < min {
                    return Err(self.err(key, format!("String should have at least {}", plural(min, "character"))));
                }
                if let Some(max) = max
                    && n > max
                {
                    return Err(self.err(key, format!("String should have at most {}", plural(max, "character"))));
                }
                if let Some(p) = pattern
                    && !p.is_match(s)
                {
                    return Err(self.err(key, format!("String should match pattern '{}'", p.as_str())));
                }
                Ok(Some(s.clone()))
            }
            Some(_) => Err(self.err(key, "Input should be a valid string")),
        }
    }

    fn str_req(
        &self,
        key: &str,
        min: usize,
        max: Option<usize>,
        pattern: Option<&Regex>,
    ) -> std::result::Result<String, Invalid> {
        if self.present(key).is_none() {
            return Err(self.err(key, "Field required"));
        }
        if matches!(self.present(key), Some(Value::Null)) {
            return Err(self.err(key, "Input should be a valid string"));
        }
        self.str_opt(key, min, max, pattern).map(Option::unwrap_or_default)
    }

    fn literal_opt(&self, key: &str, values: &[&str]) -> std::result::Result<Option<String>, Invalid> {
        match self.present(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if values.contains(&s.as_str()) => Ok(Some(s.clone())),
            Some(_) => Err(self.err(key, format!("Input should be {}", literal_list(values)))),
        }
    }

    fn literal_req(&self, key: &str, values: &[&str]) -> std::result::Result<String, Invalid> {
        match self.present(key) {
            None => Err(self.err(key, "Field required")),
            Some(Value::Null) => Err(self.err(key, format!("Input should be {}", literal_list(values)))),
            _ => self.literal_opt(key, values).map(Option::unwrap_or_default),
        }
    }

    fn date_req(&self, key: &str) -> std::result::Result<NaiveDate, Invalid> {
        match self.present(key) {
            None => Err(self.err(key, "Field required")),
            Some(Value::String(s)) => {
                let d = parse_iso_date(s).or_else(|| {
                    // pydantic takes a datetime at midnight as a date
                    s.strip_suffix("T00:00:00")
                        .or_else(|| s.strip_suffix("T00:00:00Z"))
                        .and_then(parse_iso_date)
                });
                d.ok_or_else(|| self.err(key, "Input should be a valid date or datetime, input is too short"))
            }
            Some(_) => Err(self.err(key, "Input should be a valid date")),
        }
    }
}

#[derive(Debug, Clone)]
enum Scalar {
    Str(String),
    Int(i64),
    Float(f64),
}

impl Scalar {
    fn json(&self) -> Value {
        match self {
            Scalar::Str(s) => json!(s),
            Scalar::Int(i) => json!(i),
            Scalar::Float(f) => json!(f),
        }
    }

    /// Python `str(value)`.
    fn text(&self) -> String {
        match self {
            Scalar::Str(s) => s.clone(),
            Scalar::Int(i) => i.to_string(),
            Scalar::Float(f) => py_float(*f),
        }
    }
}

#[derive(Debug, Clone)]
struct ObsRow {
    name: String,
    value: Scalar,
    unit: Option<String>,
    range: Option<String>,
    flag: Option<String>,
    date: NaiveDate,
    page: i64,
    bbox: Option<[f64; 4]>,
}

impl ObsRow {
    fn parse(v: &Value, at: &str) -> std::result::Result<ObsRow, Invalid> {
        let o = Obj::of(v, at, "ObsRow")?;
        o.closed(&["name", "value", "unit", "range", "flag", "date", "page", "bbox"])?;
        let name = o.str_req("name", 1, Some(200), None)?;
        let value = match o.present("value") {
            None => return Err(o.err("value", "Field required")),
            Some(Value::String(s)) => Scalar::Str(s.clone()),
            Some(Value::Bool(_)) => {
                return Err(o.err("value", "Input should be a string or a number, not true or false"));
            }
            Some(Value::Number(n)) => match n.as_i64() {
                Some(i) => Scalar::Int(i),
                None => Scalar::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            Some(_) => return Err(o.err("value.str", "Input should be a valid string")),
        };
        let unit = o.str_opt("unit", 0, Some(40), None)?;
        let range = o.str_opt("range", 0, Some(80), None)?;
        let flag = o.str_opt("flag", 0, Some(10), None)?;
        let date = o.date_req("date")?;
        let page = match o.present("page") {
            None => return Err(o.err("page", "Field required")),
            Some(Value::Number(n)) => match n.as_i64() {
                Some(i) => i,
                None => match n.as_f64() {
                    Some(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => f as i64,
                    _ => {
                        return Err(o.err(
                            "page",
                            "Input should be a valid integer, got a number with a fractional part",
                        ));
                    }
                },
            },
            Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| {
                o.err(
                    "page",
                    "Input should be a valid integer, unable to parse string as an integer",
                )
            })?,
            Some(_) => return Err(o.err("page", "Input should be a valid integer")),
        };
        if page < 1 {
            return Err(o.err("page", "Input should be greater than or equal to 1"));
        }
        if page > 10_000 {
            return Err(o.err("page", "Input should be less than or equal to 10000"));
        }
        let bbox = match o.present("bbox") {
            None | Some(Value::Null) => None,
            Some(Value::Array(a)) => {
                if a.len() != 4 {
                    let msg = if a.len() < 4 {
                        format!("Field required ({} of 4 items)", a.len())
                    } else {
                        format!("Tuple should have at most 4 items after validation, not {}", a.len())
                    };
                    return Err(o.err("bbox", msg));
                }
                let mut out = [0.0; 4];
                for (i, x) in a.iter().enumerate() {
                    out[i] = match x {
                        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
                        Value::String(s) => s
                            .trim()
                            .parse()
                            .map_err(|_| o.err(&format!("bbox.{i}"), "Input should be a valid number"))?,
                        _ => return Err(o.err(&format!("bbox.{i}"), "Input should be a valid number")),
                    };
                }
                Some(out)
            }
            Some(_) => return Err(o.err("bbox", "Input should be a valid tuple")),
        };
        Ok(ObsRow {
            name,
            value,
            unit,
            range,
            flag,
            date,
            page,
            bbox,
        })
    }

    fn dump(&self) -> Value {
        let mut out = json!({
            "name": self.name,
            "value": self.value.json(),
            "unit": self.unit,
            "range": self.range,
            "date": self.date.format("%Y-%m-%d").to_string(),
            "page": self.page,
            "bbox": self.bbox.map(|b| b.to_vec()),
        });
        if let Some(flag) = &self.flag {
            out["flag"] = json!(flag);
        }
        out
    }
}

#[derive(Debug, Clone)]
struct ObservationsPayload {
    doc_id: String,
    rows: Vec<ObsRow>,
}

#[derive(Debug, Clone)]
struct NotePayload {
    text: String,
    attach_to: Option<String>,
    lang: Option<String>,
}

#[derive(Debug, Clone)]
struct MedicationPayload {
    action: String,
    /// medication | supplement (a new one; a stop or change keeps the record's own)
    kind: Option<String>,
    name: String,
    dose: Option<String>,
    schedule: Option<String>,
    prescriber: Option<String>,
    date: NaiveDate,
    reason: Option<String>,
}

#[derive(Debug, Clone)]
enum Payload {
    Observations(ObservationsPayload),
    Note(NotePayload),
    Medication(MedicationPayload),
}

impl Payload {
    fn parse(kind: &str, v: &Value) -> std::result::Result<Payload, Invalid> {
        Ok(match kind {
            "observations" => {
                let o = Obj::of(v, "", "ObservationsPayload")?;
                o.closed(&["doc_id", "rows"])?;
                let doc_id = o.str_req("doc_id", 0, Some(80), None)?;
                let rows = match o.present("rows") {
                    None => return Err(o.err("rows", "Field required")),
                    Some(Value::Array(a)) => {
                        if a.is_empty() {
                            return Err(o.err("rows", "List should have at least 1 item after validation, not 0"));
                        }
                        a.iter()
                            .enumerate()
                            .map(|(i, r)| ObsRow::parse(r, &format!("rows.{i}")))
                            .collect::<std::result::Result<Vec<_>, _>>()?
                    }
                    Some(_) => return Err(o.err("rows", "Input should be a valid list")),
                };
                Payload::Observations(ObservationsPayload { doc_id, rows })
            }
            "note" => {
                let o = Obj::of(v, "", "NotePayload")?;
                o.closed(&["text", "attach_to", "lang"])?;
                let text = o.str_req("text", 1, Some(4000), None)?;
                let attach_to = o.str_opt("attach_to", 0, None, None)?;
                if let Some(a) = &attach_to
                    && a != "status"
                    && !SRC_RE.is_match(a)
                {
                    return Err(o.err("attach_to", "Value error, attach_to is a src id or 'status'"));
                }
                let lang = o.literal_opt("lang", &["es", "en"])?;
                Payload::Note(NotePayload { text, attach_to, lang })
            }
            _ => {
                let o = Obj::of(v, "", "MedicationPayload")?;
                o.closed(&[
                    "action",
                    "kind",
                    "name",
                    "dose",
                    "schedule",
                    "prescriber",
                    "date",
                    "reason",
                ])?;
                Payload::Medication(MedicationPayload {
                    action: o.literal_req("action", &["start", "stop", "change"])?,
                    kind: o.literal_opt("kind", &["medication", "supplement"])?,
                    name: o.str_req("name", 1, Some(200), None)?,
                    dose: o.str_opt("dose", 0, Some(100), None)?,
                    schedule: o.str_opt("schedule", 0, Some(100), None)?,
                    prescriber: o.str_opt("prescriber", 0, Some(200), None)?,
                    date: o.date_req("date")?,
                    reason: o.str_opt("reason", 0, Some(500), None)?,
                })
            }
        })
    }

    /// `model_dump(mode="json")`.
    fn dump(&self) -> Value {
        match self {
            Payload::Observations(p) => json!({
                "doc_id": p.doc_id,
                "rows": p.rows.iter().map(ObsRow::dump).collect::<Vec<_>>(),
            }),
            Payload::Note(p) => json!({"text": p.text, "attach_to": p.attach_to, "lang": p.lang}),
            Payload::Medication(p) => json!({
                "action": p.action,
                "kind": p.kind,
                "name": p.name,
                "dose": p.dose,
                "schedule": p.schedule,
                "prescriber": p.prescriber,
                "date": p.date.format("%Y-%m-%d").to_string(),
                "reason": p.reason,
            }),
        }
    }
}

// ------------------------------------------------------------------ checks ----

fn check(name: &str, ok: bool, reason: &str, detail: Option<&str>) -> Value {
    json!({"name": name, "ok": ok, "reason": if ok { None } else { Some(reason) }, "detail": detail})
}

/// When the report's language is unknown, a number whose separator reads one way in English and
/// another in the other report languages ("6.800" is 6.8 or 6800) is held for a person to confirm.
fn separator_ambiguity(value: &Scalar, unit: Option<&str>) -> Option<String> {
    let Scalar::Str(printed) = value else {
        return None;
    };
    let en = ownhealth_normalize::parse_value(printed, "en", unit).ok()?;
    let other = ownhealth_normalize::parse_value(printed, "es", unit).ok()?;
    match (en.value, other.value) {
        (Some(a), Some(b)) if a != b => Some(format!(
            "the report's language is unknown and {} reads as {} or {}: confirm the number",
            dumps(&json!(printed)),
            a.normalize(),
            b.normalize()
        )),
        _ if [en.reason.as_deref(), other.reason.as_deref()].contains(&Some("ambiguous_separator")) => Some(format!(
            "the report's language is unknown and {} has an ambiguous separator: confirm the number",
            dumps(&json!(printed))
        )),
        _ => None,
    }
}

/// How the row will be stored, shown beside what the agent copied: comparator, number or code, unit.
/// Free text is stored as printed, so it reads as null here. The unit comes from the agent's text
/// (a UCUM annotation such as `{any words}` is kept as written), so the reading goes out wrapped.
fn read_as(o: &ObservationIn) -> Value {
    let what = match (&o.value_num, &o.value_code) {
        (Some(n), _) => format!("{}{}", o.value_cmp.as_deref().unwrap_or(""), n.normalize()),
        (None, Some(code)) => code.clone(),
        // free text is stored as printed, which the row already shows
        _ => return Value::Null,
    };
    match o.unit_ucum.as_deref().filter(|u| !u.is_empty()) {
        Some(unit) if o.value_num.is_some() => wrap(Some(&format!("{what} {unit}"))),
        _ => wrap(Some(&what)),
    }
}

fn failed_reasons(checks: &[Value]) -> Vec<String> {
    checks
        .iter()
        .filter(|c| c.get("ok") != Some(&Value::Bool(true)))
        .filter_map(|c| {
            c.get("reason")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
                .map(str::to_string)
        })
        .collect()
}

#[derive(Debug, Clone)]
struct Doc {
    id: Uuid,
    pages: Option<i32>,
    collected_at: Option<DateTime<Utc>>,
    reported_at: Option<DateTime<Utc>>,
    /// The report's language when the importer knew it: its numbers are read with its separators.
    language: Option<String>,
}

/// The active documents of this profile a reference names. A sensitive document the caller cannot
/// read never makes a reference ambiguous.
async fn readable_documents(call: &mut Call<'_>, raw: &str) -> ToolResult<Vec<Uuid>> {
    let pid = call.profile_id()?;
    let found = super::doc_ref::candidates(
        &mut *call.conn,
        &call.rt.settings.secret_key,
        call.principal,
        raw,
        super::doc_ref::Within::Profile(pid),
    )
    .await?;
    let sensitive_ok = call.perm()?.may_read_sensitive("read:documents_text");
    let mut ids = Vec::new();
    for id in found {
        if sensitive_ok || !document_is_sensitive(&mut *call.conn, id).await? {
            ids.push(id);
        }
    }
    Ok(ids)
}

async fn find_document(call: &mut Call<'_>, doc_id: &str) -> ToolResult<Option<Doc>> {
    let ids = readable_documents(call, doc_id).await?;
    if ids.len() > 1 {
        // never pick one of several reports: the evidence would silently be another document
        return Err(ToolError::fix(
            "bad_input",
            "Invalid payload.doc_id: it matches more than one document of this profile.",
            "Use the doc_id list_documents returns for this document today, or its label_document_ids entry.",
        )
        .into());
    }
    let Some(&id) = ids.first() else {
        return Ok(None);
    };
    load_document(call, id).await
}

/// The active document of this profile with this id, before visibility.
async fn load_document(call: &mut Call<'_>, id: Uuid) -> ToolResult<Option<Doc>> {
    let pid = call.profile_id()?;
    type Row = (
        Uuid,
        Option<i32>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "select id, pages, collected_at, reported_at, language from document where id = $1 and profile_id = $2 and status = 'active'",
    )
    .bind(id)
    .bind(pid)
    .fetch_optional(&mut *call.conn)
    .await?;
    Ok(row.map(|(id, pages, collected_at, reported_at, language)| Doc {
        id,
        pages,
        collected_at,
        reported_at,
        language,
    }))
}

fn wrap(s: Option<&str>) -> Value {
    untrusted(s, "agent_note").unwrap_or(Value::Null)
}

/// What an outcome tells of: the medications its match found, the accepted results its rows match (none in
/// a receipt from before they were kept), and the document the rows were compared with, with the pages
/// the caller could read. A receipt keeps it, so a repeat of the call knows whether the caller may still
/// read all of it.
#[derive(Default, Serialize, Deserialize)]
struct Basis {
    medications: Vec<Uuid>,
    results: Option<Vec<Uuid>>,
    document: Option<(Uuid, Vec<i32>)>,
}

struct Outcome {
    basis: Basis,
    shown: Map<String, Value>,
    stored: Map<String, Value>,
    reasons: Vec<String>,
    limitations: Vec<String>,
    document_id: Option<Uuid>,
    any_ungrounded: bool,
}

impl Outcome {
    fn checks(checks: Vec<Value>, stored_extra: Map<String, Value>) -> Outcome {
        let reasons = failed_reasons(&checks);
        let mut shown = Map::new();
        shown.insert("checks".into(), json!(checks));
        let mut stored = Map::new();
        stored.insert("checks".into(), json!(checks));
        stored.extend(stored_extra);
        Outcome {
            basis: Basis::default(),
            shown,
            stored,
            reasons,
            limitations: Vec::new(),
            document_id: None,
            any_ungrounded: false,
        }
    }
}

async fn observations(call: &mut Call<'_>, p: &ObservationsPayload) -> ToolResult<Outcome> {
    let perm = call.perm()?.clone();
    let g = call.gate()?;
    let pid = perm.profile.id;
    // A token that cannot read document text never grounds rows in the document: it neither looks
    // it up nor waits for its lock.
    let mut doc = if perm.has("read:documents_text") {
        find_document(call, &p.doc_id).await?
    } else {
        None
    };
    // Nor does a token that may not read a sensitive document wait for one: the check below would
    // drop it after the lock anyway.
    if let Some(found) = &doc
        && !perm.may_read_sensitive("read:documents_text")
        && document_is_sensitive(&mut *call.conn, found.id).await?
    {
        doc = None;
    }
    if let Some(found) = &doc {
        // A move can finish while this call waits. Re-read the active document and its owner
        // before resolving any rows and before the proposal acquires its review item lock.
        doc = if lock_document_for_profile(call.conn, found.id, pid).await? {
            load_document(call, found.id).await?
        } else {
            None
        };
    }
    if let Some(d) = &doc
        && (!perm.has("read:documents_text")
            || (!perm.may_read_sensitive("read:documents_text")
                && document_is_sensitive(&mut *call.conn, d.id).await?))
    {
        doc = None;
    }
    let mut page_access = HashMap::new();
    let mut document_id = None;
    let blobs = call.rt.blobs.clone();
    let mut rows_out = Vec::new();
    let mut stored = Vec::new();
    let mut reasons = Vec::new();
    let mut any_ungrounded = false;
    let mut results = Vec::new();
    let language = ownhealth_normalize::printed_language(doc.as_ref().and_then(|d| d.language.as_deref()), &call.lang);
    for row in &p.rows {
        let page = i32::try_from(row.page).unwrap_or(i32::MAX);
        let row_doc = if let Some(doc) = &doc {
            let allowed = match page_access.entry(page) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => *entry.insert(
                    gate::page_refusal(&mut *call.conn, &perm, g, doc.id, page)
                        .await?
                        .is_none(),
                ),
            };
            allowed.then_some(doc)
        } else {
            None
        };
        let mut checks: Vec<Value> = Vec::new();
        // the lab of the report the row is grounded in, as every other path resolves a name with it
        let provider = match row_doc {
            Some(d) => ownhealth_normalize::report_provider(&mut *call.conn, Some(d.id)).await?,
            None => None,
        };
        let input = ProposedRow {
            profile_id: pid,
            printed_name: row.name.clone(),
            printed_value: row.value.text(),
            printed_unit: row.unit.clone(),
            printed_range: row.range.clone(),
            printed_flag: row.flag.clone(),
            effective_at: start_of_day(row.date),
            // the report's numbers are read in the report's language, never the reader's
            lang: language.locale.to_string(),
            provider,
            reader: perm.clone(),
        };
        // a savepoint, so a row the normalizer cannot read does not abort the call's transaction
        let mut observation: Option<ObservationIn> = None;
        let mut hidden = Vec::new();
        let mut sp = Connection::begin(&mut *call.conn).await?;
        match call.svc.normalize_row(&mut sp, &input).await {
            Ok((norm, for_reviewer)) => {
                sp.commit().await?;
                hidden = for_reviewer;
                let mut obs = norm.observation;
                obs.document_id = row_doc.map(|d| d.id);
                for c in norm.checks {
                    checks.push(check(
                        &c.name,
                        c.ok,
                        c.reason.as_deref().unwrap_or_default(),
                        c.detail.as_deref(),
                    ));
                    if let Some(last) = checks.last_mut()
                        && c.reason.is_none()
                    {
                        last["reason"] = Value::Null;
                    }
                }
                observation = Some(obs);
                if !language.known
                    && !checks.iter().any(|c| c["reason"] == "ambiguous_separator")
                    && let Some(detail) = separator_ambiguity(&row.value, row.unit.as_deref())
                {
                    checks.push(check("value", false, "ambiguous_separator", Some(detail.as_str())));
                }
            }
            Err(e) => {
                sp.rollback().await?;
                tracing::warn!(error = %e, "propose: normalizer failed on one row");
                checks.push(check(
                    "normalize",
                    false,
                    "unmapped",
                    Some("the value could not be read"),
                ));
            }
        }
        let mut bbox = None;
        let mut mismatch = false;
        let mut grounding = "ungrounded";
        match row_doc {
            None => checks.push(check(
                "grounding",
                false,
                "not_grounded",
                Some(super::page::DOCUMENT_UNAVAILABLE),
            )),
            Some(d) if d.pages.is_some_and(|n| n != 0 && row.page > i64::from(n)) => {
                checks.push(check(
                    "grounding",
                    false,
                    "not_grounded",
                    Some("page outside the document"),
                ));
            }
            Some(d) => {
                let mut sp = Connection::begin(&mut *call.conn).await?;
                match call
                    .svc
                    .ground_value(
                        &mut sp,
                        &blobs,
                        d.id,
                        page,
                        &row.name,
                        &row.value.text(),
                        row.unit.as_deref(),
                        row.bbox,
                    )
                    .await
                {
                    Ok(Some(located)) if located.mismatch.is_some() => {
                        sp.commit().await?;
                        // the number is on the page but the words around it say something else:
                        // keep the place so a person can compare, never certify it
                        bbox = Some(located.bbox);
                        mismatch = true;
                        let what = located.mismatch.unwrap_or("result");
                        checks.push(check(
                            "grounding",
                            false,
                            "not_grounded",
                            Some(format!("the page prints another {what} here: compare it by hand").as_str()),
                        ));
                    }
                    Ok(b) => {
                        sp.commit().await?;
                        bbox = b.map(|l| l.bbox);
                        // a scan with no word layer yet (OCR off or pending) cannot ground anything,
                        // and neither can hidden words or a native layer not proven visible
                        let no_layer =
                            bbox.is_none() && !call.svc.has_word_layer(&mut *call.conn, &blobs, d.id, page).await?;
                        grounding = if bbox.is_some() {
                            "grounded"
                        } else if no_layer {
                            "ungrounded_no_word_layer"
                        } else {
                            "ungrounded"
                        };
                        checks.push(check(
                            "grounding",
                            bbox.is_some(),
                            "not_grounded",
                            if bbox.is_some() {
                                None
                            } else if no_layer {
                                Some("the page has no word layer yet")
                            } else {
                                Some("value not found on the page word layer")
                            },
                        ));
                    }
                    Err(e) => {
                        sp.rollback().await?;
                        tracing::warn!(error = %e, "propose: grounding failed on one row");
                        checks.push(check(
                            "grounding",
                            false,
                            "not_grounded",
                            Some("the page could not be read"),
                        ));
                    }
                }
            }
        }
        if let Some(d) = row_doc {
            document_id = Some(d.id);
            let days: Vec<NaiveDate> = [d.collected_at, d.reported_at]
                .iter()
                .flatten()
                .map(|t| t.date_naive())
                .collect();
            if let (Some(lo), Some(hi)) = (days.iter().min(), days.iter().max()) {
                let ok = *lo - Duration::days(1) <= row.date && row.date <= *hi + Duration::days(1);
                checks.push(check(
                    "date_in_document",
                    ok,
                    "date_invalid",
                    if ok { None } else { Some("date outside the report") },
                ));
            }
        }
        results.extend(checks.iter().filter_map(ownhealth_normalize::matched_observation));
        let failed: Vec<&Value> = checks
            .iter()
            .filter(|c| c.get("ok") != Some(&Value::Bool(true)))
            .collect();
        reasons.extend(failed_reasons(&checks));
        let grounded = bbox.is_some() && !mismatch;
        any_ungrounded |= !grounded;
        let failed_names: Vec<Value> = failed.iter().filter_map(|c| c.get("name").cloned()).collect();
        let first_reason = failed
            .first()
            .map_or(json!("ok"), |c| c.get("reason").cloned().unwrap_or(Value::Null));
        rows_out.push(json!({
            "name": wrap(Some(&row.name)),
            "value": match &row.value { Scalar::Str(s) => wrap(Some(s)), other => other.json() },
            "unit": wrap(row.unit.as_deref()),
            "loinc": observation.as_ref().and_then(|o| o.loinc.clone()),
            "read_as": observation.as_ref().map_or(Value::Null, read_as),
            "grounded": grounded,
            "bbox": bbox.map(|b| b.to_vec()),
            "check": first_reason,
            "failed": if failed_names.is_empty() { Value::Null } else { json!(failed_names) },
        }));
        let obs_json = match &observation {
            Some(o) => serde_json::to_value(o).map_err(Error::Json)?,
            None => Value::Null,
        };
        let mut kept = json!({
            "input": row.dump(),
            "observation": obs_json,
            "checks": checks,
            "grounded": grounded,
            "grounding": grounding,
            "bbox": bbox.map(|b| b.to_vec()),
        });
        // the matches the agent is not told of: only the review card reads them, for the reviewer it
        // shows. Neither the answer nor the item's reasons change with them
        if !hidden.is_empty() {
            kept[HIDDEN_CHECKS] = json!(hidden);
        }
        stored.push(kept);
    }
    let mut shown = Map::new();
    // counts first: they stay whole when the rows are paged
    let failed = rows_out.iter().filter(|r| !r["failed"].is_null()).count();
    let grounded = rows_out.iter().filter(|r| r["grounded"] == Value::Bool(true)).count();
    shown.insert(
        "summary".into(),
        json!({"rows": rows_out.len(), "grounded": grounded, "with_failed_checks": failed}),
    );
    shown.insert("rows".into(), json!(rows_out));
    let mut st = Map::new();
    st.insert("rows".into(), json!(stored));
    st.insert("document_id".into(), json!(document_id));
    let mut pages: Vec<i32> = page_access
        .iter()
        .filter(|(_, ok)| **ok)
        .map(|(page, _)| *page)
        .collect();
    pages.sort_unstable();
    Ok(Outcome {
        basis: Basis {
            results: Some(results),
            document: doc.map(|d| (d.id, pages)),
            ..Basis::default()
        },
        shown,
        stored: st,
        reasons,
        limitations: Vec::new(),
        document_id,
        any_ungrounded,
    })
}

async fn note(call: &mut Call<'_>, p: &NotePayload) -> ToolResult<Outcome> {
    let mut checks = Vec::new();
    if let Some(target) = p.attach_to.as_deref().filter(|a| *a != "status") {
        let res = resolve_src(&mut *call.conn, target).await?;
        let mut visible = res
            .as_ref()
            .is_some_and(|r| r.profile_id == Some(call.profile_id().unwrap_or_default()));
        if visible {
            let perm = call.perm()?.clone();
            let g = call.gate()?;
            visible = gate::hidden_reasons(&mut *call.conn, &perm, g, &[target.to_string()])
                .await?
                .is_empty();
        }
        checks.push(check(
            "attach_to",
            visible,
            "unmapped",
            if visible {
                None
            } else {
                Some("src not found on this profile")
            },
        ));
    }
    Ok(Outcome::checks(checks, Map::new()))
}

async fn medication(call: &mut Call<'_>, p: &MedicationPayload) -> ToolResult<Outcome> {
    let mut checks = Vec::new();
    let mut limitations = Vec::new();
    let drug = call.svc.resolve_drug(&mut *call.conn, &p.name).await?;
    if drug.is_none() {
        limitations.push("The drug name did not resolve; it is kept as free text.".to_string());
    }
    let mut match_id: Option<String> = None;
    let mut told: Vec<Uuid> = Vec::new();
    let mut matched = Value::Null;
    let mut clears_schedule = false;
    if p.action == "stop" || p.action == "change" {
        if call.has("read:records") {
            let pid = call.profile_id()?;
            let include_sensitive = call.perm()?.may_read_sensitive("read:records");
            let current = active_medications(
                &mut *call.conn,
                pid,
                Some(p.date),
                None,
                p.kind.as_deref(),
                include_sensitive,
            )
            .await?;
            let found = match_medication(&current, &p.name);
            told.extend(
                found
                    .iter()
                    .filter_map(|m| str_of(m, "id"))
                    .filter_map(|id| Uuid::parse_str(id).ok()),
            );
            let (ok, reason, detail) = match found.as_slice() {
                [_] => (true, "", None),
                [] => (
                    false,
                    "unmapped",
                    Some(
                        "Use the exact current name or use propose_change with the record id and version from list_records."
                            .to_string(),
                    ),
                ),
                many => (
                    false,
                    "conflict",
                    Some(format!(
                        "{} current medications match this name; propose the exact name, set kind, or use \
                         propose_change with the record id and version from list_records",
                        many.len()
                    )),
                ),
            };
            if let [one] = found.as_slice() {
                match_id = one.get("id").and_then(Value::as_str).map(str::to_string);
                clears_schedule = p.action == "change" && clears_saved_schedule(p.schedule.as_deref(), one);
                let secret = &call.rt.settings.secret_key;
                if let Some(id) = match_id.as_deref().and_then(|id| Uuid::parse_str(id).ok()) {
                    // the record and version approval will change, as list_records names them
                    matched = json!({
                        "id": crate::v2_contract::record_handle(secret, call.principal, "medication", id),
                        "version": crate::v2_contract::record_version(secret, call.principal, "medication", id),
                        "name": wrap(one.get("name").and_then(Value::as_str)),
                        "kind": one.get("kind"),
                    });
                }
            }
            checks.push(check("medication_found", ok, reason, detail.as_deref()));
        } else {
            checks.push(medication_unchecked());
        }
    }
    let drug = drug.unwrap_or(Value::Null);
    let mut extra = Map::new();
    extra.insert("drug".into(), drug.clone());
    extra.insert("match_id".into(), json!(match_id));
    if clears_schedule {
        // the review card says so before the person accepts; approval changes this version or none
        extra.insert("clears_schedule".into(), json!(true));
    }
    let mut out = Outcome::checks(checks, extra);
    out.basis.medications = told;
    out.shown.insert("drug".into(), drug);
    if !matched.is_null() {
        out.shown.insert("matched".into(), matched);
    }
    out.limitations = limitations;
    Ok(out)
}

/// True when accepting a change to schedule text `new` clears the medicine's saved days and times: the
/// person accepts the new text as the whole schedule, and the version it replaces keeps the old one.
/// No text, or the text the medicine already has, changes no schedule.
fn clears_saved_schedule(new: Option<&str>, medicine: &Map<String, Value>) -> bool {
    let new = new.map(str::trim).filter(|v| !v.is_empty());
    let text = str_of(medicine, "schedule_text").map(str::trim);
    medicine.get("schedule").is_some_and(|s| !s.is_null()) && new.is_some() && new != text
}

/// The medication match a token without `read:records` gets: nothing about the profile's records.
fn medication_unchecked() -> Value {
    check(
        "medication_found",
        false,
        "unmapped",
        Some("not checked: needs read:records"),
    )
}

/// A partial name can be another product, even if only one current row contains it.
fn match_medication<'a>(current: &'a [Map<String, Value>], name: &str) -> Vec<&'a Map<String, Value>> {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let needle = norm(name);
    current
        .iter()
        .filter(|m| !needle.is_empty() && norm(m.get("name").and_then(Value::as_str).unwrap_or_default()) == needle)
        .collect()
}

// ------------------------------------------------------------------- tool ----

/// What was in the agent's context (security-privacy.md 4.2 #4): based_on plus every src id and
/// document this token read in the last hour, from the audit log (`context::agent_context`).
async fn agent_context(
    call: &mut Call<'_>,
    profile_id: Uuid,
    based_on: &[String],
) -> ToolResult<crate::context::AgentContext> {
    let now = super::db_now(&mut *call.conn).await?.with_timezone(&chrono::Utc);
    let token = call.principal.token_id.unwrap_or_default();
    let read = crate::context::agent_context(&mut *call.conn, token, profile_id, now).await?;
    let mut ids: Vec<String> = Vec::new();
    for b in based_on
        .iter()
        .filter(|b| SRC_RE.is_match(b))
        .chain(read.src_ids.iter())
    {
        if !ids.contains(b) {
            ids.push(b.clone());
        }
    }
    ids.truncate(crate::context::MAX_SRC_IDS);
    Ok(crate::context::AgentContext {
        documents: read.documents,
        src_ids: ids,
    })
}

fn proposal_cap() -> super::Fail {
    ToolError::fix(
        "propose_cap",
        "This token reached its proposals for today.",
        "It resets at 00:00.",
    )
    .into()
}

pub async fn propose(call: &mut Call<'_>) -> ToolResult<Answer> {
    if !READ_SCOPES.iter().any(|s| call.has(s)) {
        return Err(crate::v2_contract::scope_missing_for(&READ_SCOPES, &READ_SCOPES, true).into());
    }
    let kind = call.arg_str("kind").unwrap_or_default().to_string();
    let based_on: Vec<String> = call
        .args
        .get("based_on")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let raw = call.args.get("payload").cloned().unwrap_or(Value::Null);
    let mut payload = Payload::parse(&kind, &raw).map_err(|(at, msg)| {
        let at = match at.as_str() {
            "" => "payload".to_string(),
            "kind" => "kind".to_string(),
            _ => format!("payload.{at}"),
        };
        ToolError::fix(
            "bad_input",
            format!("Invalid {at}: {msg}"),
            "Check the payload for this kind.",
        )
    })?;
    if let Payload::Note(n) = &mut payload
        && n.lang.is_none()
    {
        n.lang = Some(call.lang.clone());
    }
    let pid = call.profile_id()?;
    let dumped = payload.dump();
    let phash = hex::encode(Sha256::digest(
        dumps(&json!({"p": pid.to_string(), "k": kind, "x": dumped, "b": based_on})).as_bytes(),
    ));
    // A request id makes the retry durable: the receipt outlives the review decision.
    let receipt = match call.args.get("request_id") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let request_id = v.as_str().and_then(|s| Uuid::parse_str(s).ok()).ok_or_else(|| {
                ToolError::fix(
                    "bad_input",
                    "Invalid request_id: it is a UUID such as 3f2c9a4e-8b1d-4c7a-9e2f-5a6b7c8d9e0f.",
                    "Send a new random UUID, or leave request_id out.",
                )
            })?;
            let token_id = call.principal.token_id.ok_or_else(crate::v2_contract::scope_missing)?;
            let lock = ownhealth_core::mcp_receipts::lock_token(&mut *call.conn, token_id).await?;
            let fingerprint: [u8; 32] = Sha256::digest(phash.as_bytes()).into();
            Some((lock, request_id, fingerprint))
        }
    };
    if !ownhealth_core::access::lock_profile_for_share(call.conn, pid).await? {
        // deleted while this call waited for it
        return Err(crate::v2_contract::scope_missing().into());
    }
    // The login may have closed, or the token or the grant ended, while this call waited for the profile.
    // Read again under lock, as `propose_change` does, so nothing is saved for a login that is
    // gone, and a retry of an earlier proposal is not answered either.
    let token_id = call.principal.token_id.ok_or_else(crate::v2_contract::scope_missing)?;
    let principal = live_mcp_principal(&mut *call.conn, token_id)
        .await?
        .ok_or_else(crate::v2_contract::scope_missing)?;
    let permission = lock_own_permission(&mut *call.conn, &principal, pid)
        .await
        .map_err(super::change::changed_grant)?;
    if !permission.has("write:propose") {
        return Err(crate::v2_contract::scope_missing_on(&permission, &["write:propose"]).into());
    }
    // What the answer tells follows the access as it is now, not as it was before the wait. The locked
    // permission leaves emergency access out, so a call that reads through it asks for it again.
    let by_emergency = call.perm()?.emergency.is_some();
    call.perm = Some(if by_emergency {
        access::require(&mut *call.conn, &principal, ProfileRef::Id(pid), None, None)
            .await
            .map_err(super::access_error)?
    } else {
        permission
    });
    if !READ_SCOPES.iter().any(|s| call.has(s)) {
        return Err(crate::v2_contract::scope_missing_for(&READ_SCOPES, &READ_SCOPES, true).into());
    }
    if let Some((lock, request_id, fingerprint)) = &receipt {
        use ownhealth_core::mcp_receipts::{Receipt, ReceiptKey};
        let key = ReceiptKey {
            tool: SPEC.name,
            profile_id: pid,
            request_id: *request_id,
            fingerprint,
        };
        match lock.receipt(&mut *call.conn, &key).await? {
            Receipt::Replay(stored) => return replay(call, &payload, stored).await,
            Receipt::Conflict => return Err(crate::v2_contract::idempotency_conflict().into()),
            Receipt::New => {}
        }
    }
    // A request_id names its own proposal: only a call without one finds an open duplicate. A
    // retry with the same request_id took the receipt path above.
    let reuse_open = receipt.is_none();
    if call.usage.proposals >= call.limits.proposals_per_day {
        let has_duplicate: bool = reuse_open
            && sqlx::query_scalar(
                "select exists (select 1 from review_item where kind = 'agent_proposal' and proposed_by_token = $1
             and payload->>'payload_hash' = $2 and profile_id = $3 and status = 'open')",
            )
            .bind(call.principal.token_id)
            .bind(&phash)
            .bind(pid)
            .fetch_one(&mut *call.conn)
            .await?;
        if !has_duplicate {
            return Err(proposal_cap());
        }
    }

    // The open duplicate as this call finds it before it computes the outcome, read without a lock so
    // the document locks below still come before the item's. If a reviewer settles that item while
    // the outcome is computed, this call is the request the item already answered.
    let seen_open: Option<Uuid> = if reuse_open {
        sqlx::query_scalar(
            "select id from review_item where kind = 'agent_proposal' and proposed_by_token = $1
             and payload->>'payload_hash' = $2 and profile_id = $3 and status = 'open' order by id limit 1",
        )
        .bind(call.principal.token_id)
        .bind(&phash)
        .bind(pid)
        .fetch_optional(&mut *call.conn)
        .await?
    } else {
        None
    };

    let mut limitations = vec![json!(LIMITATION)];
    let out = match &payload {
        Payload::Observations(p) => observations(call, p).await?,
        Payload::Note(p) => note(call, p).await?,
        Payload::Medication(p) => medication(call, p).await?,
    };

    let existing = if reuse_open {
        lock_open_agent_proposal(call.conn, call.principal.token_id, &phash, pid).await?
    } else {
        None
    };
    // Settled while this call ran: answer with that item and queue nothing new.
    let settled = if existing.is_none() { seen_open } else { None };
    if existing.is_none() && settled.is_none() && call.usage.proposals >= call.limits.proposals_per_day {
        return Err(proposal_cap());
    }
    let mut counters = crate::limits::Usage::default();
    // The open item answers only while it holds what this call computed: its rows, checks and
    // match. Otherwise it is refreshed below, so an answer never reports a check or a medication
    // match the item does not hold.
    let unchanged = existing.as_ref().filter(|(_, document, stored)| {
        *document == out.document_id && out.stored.iter().all(|(key, value)| stored.get(key) == Some(value))
    });
    // A cursor is a read, even for an older client that omitted request_id. A changed
    // grounding or a decision between pages must never refresh or requeue the proposal, and the
    // cursor is sealed to the rows of the first page's answer.
    // What the review card alone reads may differ: the agent is not told that it did.
    let same = |part: fn(&Value) -> Value| {
        existing.as_ref().filter(|(_, document, stored)| {
            *document == out.document_id
                && out
                    .stored
                    .iter()
                    .all(|(key, value)| stored.get(key).map(part) == Some(part(value)))
        })
    };
    let (same_for_agent, same_but_matches) = (same(for_agent), same(without_matches));
    if call.offset > 0 {
        let same = same_for_agent.is_some_and(|(id, _, _)| {
            call.inner_cursor.as_ref().and_then(Value::as_str)
                == Some(page_seal(&proposal_handle(*id), out.shown.get("rows")).as_str())
        });
        if !same || receipt.is_some() {
            return Err(ToolError::fix(
                "bad_input",
                "The original proposal is no longer open or its checks changed.",
                "Check the original review link. Use request_id to keep checks available after a decision.",
            )
            .into());
        }
    }
    // When only the matches with accepted results differ, only the rows and their reasons are brought up
    // to date. The refresh below also adds what the agent read since, which would tell a reviewer that
    // something they may not read changed.
    if let Some((id, _, _)) = same_but_matches.filter(|_| unchanged.is_none() && call.offset == 0) {
        let reasons: BTreeSet<String> = out.reasons.iter().cloned().collect();
        sqlx::query("update review_item set payload = payload || $1, reasons = $2 where id = $3")
            .bind(Value::Object(out.stored.clone()))
            .bind(reasons.into_iter().collect::<Vec<_>>())
            .bind(id)
            .execute(&mut *call.conn)
            .await?;
    }
    let item_id = match same_but_matches.map(|(id, _, _)| *id).or(settled) {
        Some(id) => id,
        None => {
            // only ids of this profile are kept: a token on two profiles never names the other one's
            // documents or src ids to this profile's reviewer
            let mut docs: Vec<Uuid> = Vec::new();
            let mut kept: Vec<String> = Vec::new();
            for b in &based_on {
                if super::doc_ref::is_reference(b) && !SRC_RE.is_match(b) {
                    if let [id] = readable_documents(call, b).await?.as_slice() {
                        docs.push(*id);
                        kept.push(b.clone());
                    }
                } else if SRC_RE.is_match(b) {
                    let mine: bool =
                        sqlx::query_scalar("select exists (select 1 from src where id = $1 and profile_id = $2)")
                            .bind(b)
                            .bind(pid)
                            .fetch_one(&mut *call.conn)
                            .await?;
                    if mine {
                        kept.push(b.clone());
                    }
                } else {
                    kept.push(b.clone());
                }
            }
            let based_on = kept;
            if kind == "observations"
                && let Some(d) = out.document_id
            {
                docs.push(d);
            }
            let mut stored_payload = Map::new();
            stored_payload.insert("kind".into(), json!(kind));
            stored_payload.insert("payload".into(), dumped.clone());
            stored_payload.extend(out.stored.clone());
            stored_payload.insert("token_label".into(), json!(call.principal.token_label));
            stored_payload.insert("based_on".into(), json!(based_on));
            stored_payload.insert("payload_hash".into(), json!(phash));
            let reasons: BTreeSet<String> = out.reasons.iter().cloned().collect();
            let ctx = agent_context(call, pid, &based_on).await?;
            let mut unique_docs: Vec<Uuid> = Vec::new();
            for d in docs.iter().chain(ctx.documents.iter()) {
                if !unique_docs.contains(d) {
                    unique_docs.push(*d);
                }
            }
            let ctx = ctx.src_ids;
            let household = call.perm()?.profile.household_id;
            let item = ReviewItemIn {
                kind: "agent_proposal".into(),
                household_id: Some(household),
                profile_id: Some(pid),
                payload: Value::Object(stored_payload),
                reasons: reasons.into_iter().collect(),
                document_id: out.document_id,
                row_conf: (kind == "observations" && out.any_ungrounded).then_some(0.0),
                proposed_by_token: call.principal.token_id,
                context_documents: (!unique_docs.is_empty()).then_some(unique_docs),
                context_src_ids: (!ctx.is_empty()).then_some(ctx),
                ..ReviewItemIn::default()
            };
            if let Some((id, _, _)) = existing.as_ref() {
                // Keep the first-seen order and the original context when the audit window advances.
                // Both sets of references still have to belong to this profile.
                sqlx::query(
                    "update review_item as item set payload = $1, reasons = $2, document_id = $3, row_conf = $4,
                     context_documents = nullif(array(
                         select d.id from unnest(item.context_documents || $5::uuid[]) with ordinality as ctx(id, pos)
                         join document d on d.id = ctx.id and d.profile_id = item.profile_id
                         group by d.id order by min(ctx.pos)
                     ), '{}'),
                     context_src_ids = nullif(array(
                         select s.id from unnest(item.context_src_ids || $6::text[]) with ordinality as ctx(id, pos)
                         join src s on s.id = ctx.id and s.profile_id = item.profile_id
                         left join document d on d.id = s.document_id
                         where not s.document_detached and (s.document_id is null or d.profile_id = item.profile_id)
                         group by s.id order by min(ctx.pos) limit $8
                     ), '{}') where item.id = $7",
                )
                .bind(&item.payload)
                .bind(&item.reasons)
                .bind(item.document_id)
                .bind(item.row_conf)
                .bind(&item.context_documents)
                .bind(&item.context_src_ids)
                .bind(id)
                .bind(crate::context::MAX_SRC_IDS as i64)
                .execute(&mut *call.conn)
                .await?;
                *id
            } else {
                counters.proposals = 1;
                create_item(&mut *call.conn, &item).await?
            }
        }
    };
    let handle = proposal_handle(item_id);
    let mut data = Map::new();
    data.insert("proposal_id".into(), json!(handle));
    // A proposal a person reviewed while this retry ran is not queued: say how it was decided.
    let reviewed: Option<String> = match settled {
        Some(id) => sqlx::query_scalar("select status from review_item where id = $1")
            .bind(id)
            .fetch_optional(&mut *call.conn)
            .await?
            .filter(|status: &String| status != "open"),
        None => None,
    };
    match &reviewed {
        Some(status) => {
            data.insert("status".into(), json!("already_reviewed"));
            data.insert("review_status".into(), json!(status));
        }
        None => {
            data.insert("status".into(), json!("queued_for_review"));
        }
    }
    data.insert("kind".into(), json!(kind));
    // The rows, checks and limitations this call computed describe a proposal it would queue. A reviewed
    // one was decided on what it held then, so they are not shown as part of it.
    if reviewed.is_none() {
        data.extend(out.shown);
        limitations.extend(out.limitations.iter().map(|l| json!(l)));
    }
    let base = call.rt.settings.base_url.trim_end_matches('/');
    data.insert(
        "review_url".into(),
        json!(format!("{base}/import-review?item={item_id}")),
    );
    if existing.is_some() || (settled.is_some() && reviewed.is_none()) {
        data.insert("duplicate_of_open_proposal".into(), Value::Bool(true));
    }
    if let Some((lock, request_id, fingerprint)) = &receipt {
        let key = ownhealth_core::mcp_receipts::ReceiptKey {
            tool: SPEC.name,
            profile_id: pid,
            request_id: *request_id,
            fingerprint,
        };
        let stored = json!({"item": item_id, "basis": out.basis, "data": data, "limitations": limitations});
        lock.record(&mut *call.conn, &key, &stored).await?;
    }
    let mut a = Answer::new(data);
    a.budget = 1000;
    a.limitations = limitations;
    a.counters = counters;
    a.prune = false;
    // a batch of rows pages like a read; the cursor repeats the call, which finds this proposal
    a.pageable = (kind == "observations" && reviewed.is_none()).then_some("rows");
    Ok(a)
}

/// A stored part of a proposal without the checks only the review card reads.
fn for_agent(value: &Value) -> Value {
    let mut value = value.clone();
    for row in value.as_array_mut().into_iter().flatten() {
        if let Some(row) = row.as_object_mut() {
            row.shift_remove(HIDDEN_CHECKS);
        }
    }
    value
}

/// A stored part of a proposal without any check that names an accepted result.
fn without_matches(value: &Value) -> Value {
    let mut value = for_agent(value);
    for row in value.as_array_mut().into_iter().flatten() {
        if let Some(checks) = row.get_mut("checks").and_then(Value::as_array_mut) {
            checks.retain(|check| ownhealth_normalize::matched_observation(check).is_none());
        }
    }
    value
}

fn proposal_handle(id: Uuid) -> String {
    format!("prop_{}", &id.simple().to_string()[..8])
}

/// What a proposal's cursor holds: its handle and a digest of the rows and checks the first page
/// answered with, so a later page never mixes in rows checked again since.
pub(super) fn page_seal(proposal: &str, rows: Option<&Value>) -> String {
    let digest = Sha256::digest(rows.map(Value::to_string).unwrap_or_default().as_bytes());
    format!("{proposal}.{}", &hex::encode(digest)[..16])
}

/// The first answer to a request id, with where its review stands now. Nothing is queued or charged.
/// What that answer said about the profile's records and documents is shown again only while the
/// caller may still read all it tells of: else that part is computed again, as a new call's would be
/// (issue 549). The proposal in the review queue keeps what it was queued with.
async fn replay(call: &mut Call<'_>, payload: &Payload, stored: Value) -> ToolResult<Answer> {
    let item = stored["item"].as_str().and_then(|id| Uuid::parse_str(id).ok());
    let Some(Value::Object(mut data)) = stored.get("data").cloned() else {
        return Err(Error::Invalid("Invalid stored proposal receipt".into()).into());
    };
    let mut limitations = stored["limitations"].as_array().cloned().unwrap_or_default();
    let queued: Option<(String, Option<String>)> = match item {
        Some(id) => {
            sqlx::query_as("select status, payload->>'match_id' from review_item where id = $1")
                .bind(id)
                .fetch_optional(&mut *call.conn)
                .await?
        }
        None => None,
    };
    let (status, match_id) = queued.unzip();
    // None for a receipt from before it was kept: nothing says for sure what that answer tells of
    let basis: Option<Basis> = stored
        .get("basis")
        .and_then(|basis| serde_json::from_value(basis.clone()).ok());
    let again = match payload {
        Payload::Note(p) => {
            let found = data
                .get("checks")
                .and_then(Value::as_array)
                .is_some_and(|checks| checks.iter().any(|c| c["ok"] == Value::Bool(true)));
            if found { Some(note(call, p).await?) } else { None }
        }
        Payload::Medication(p) => {
            let keep = call.has("read:records")
                && match &basis {
                    Some(basis) => medications_readable(call, &basis.medications).await?,
                    None => call.perm()?.may_read_sensitive("read:records"),
                };
            if keep { None } else { Some(medication(call, p).await?) }
        }
        Payload::Observations(p) => {
            let keep = match basis {
                Some(Basis {
                    results: Some(results),
                    document,
                    ..
                }) => {
                    let perm = call.perm()?.clone();
                    ownhealth_normalize::observations_readable(&mut *call.conn, &perm, &results).await?
                        && match document {
                            Some((id, pages)) => pages_readable(call, id, &pages).await?,
                            None => true,
                        }
                }
                _ => false,
            };
            if keep { None } else { Some(observations(call, p).await?) }
        }
    };
    if let Some(out) = again {
        // in the order of a new answer, which would tell the two apart as well
        let mut fresh = Map::new();
        for (key, value) in data {
            if key == "matched" || out.shown.contains_key(&key) {
                continue;
            }
            let kind = key == "kind";
            fresh.insert(key, value);
            if kind {
                fresh.extend(out.shown.clone());
            }
        }
        data = fresh;
        limitations = vec![json!(LIMITATION)];
        limitations.extend(out.limitations.iter().map(|l| json!(l)));
    }
    // Approval changes the record the queued proposal holds. The name can match another one by now, and
    // `matched` never tells of that one (issue 583).
    if let Some(told) = data.get("matched").map(|matched| matched["id"].clone()) {
        let secret = &call.rt.settings.secret_key;
        let held = match_id
            .flatten()
            .and_then(|id| Uuid::parse_str(&id).ok())
            .map(|id| crate::v2_contract::record_handle(secret, call.principal, "medication", id));
        if told.as_str() != held.as_deref() {
            data.shift_remove("matched");
        }
    }
    // a page never continues rows other than those the cursor was made for
    if call.offset > 0 {
        let seal = page_seal(str_of(&data, "proposal_id").unwrap_or_default(), data.get("rows"));
        if call.inner_cursor.as_ref().and_then(Value::as_str) != Some(seal.as_str()) {
            return Err(ToolError::fix(
                "bad_input",
                "The checks of this proposal changed since the first page.",
                "Repeat the call with the same request_id and no cursor.",
            )
            .into());
        }
    }
    data.insert("review_status".into(), json!(status.unwrap_or_else(|| "gone".into())));
    data.insert("replayed".into(), Value::Bool(true));
    let rows = data.contains_key("rows");
    let mut a = Answer::new(data);
    a.budget = 1000;
    a.limitations = limitations;
    a.prune = false;
    a.pageable = rows.then_some("rows");
    Ok(a)
}

/// Whether the caller, who reads records, may read all of these medications. One marked sensitive in a
/// later version is sensitive in its earlier ones too.
async fn medications_readable(call: &mut Call<'_>, ids: &[Uuid]) -> ToolResult<bool> {
    if ids.is_empty() {
        return Ok(true);
    }
    let sensitive = call.perm()?.may_read_sensitive("read:records");
    Ok(sqlx::query_scalar(
        "with recursive hidden as ( \
           select id, supersedes from medication_statement \
           where profile_id = $1 and sensitivity <> '{}' and not $3 \
           union select m.id, m.supersedes from medication_statement m join hidden h on m.id = h.supersedes) \
         select not exists (select 1 from unnest($2::uuid[]) as told (id) where not exists ( \
           select 1 from medication_statement m where m.id = told.id and m.profile_id = $1 \
           and m.id not in (select id from hidden)))",
    )
    .bind(call.profile_id()?)
    .bind(ids)
    .bind(sensitive)
    .fetch_one(&mut *call.conn)
    .await?)
}

/// Whether the caller may read this document and each of these pages of it.
async fn pages_readable(call: &mut Call<'_>, document: Uuid, pages: &[i32]) -> ToolResult<bool> {
    let perm = call.perm()?.clone();
    let g = call.gate()?;
    if !perm.has("read:documents_text")
        || load_document(call, document).await?.is_none()
        || (!perm.may_read_sensitive("read:documents_text") && document_is_sensitive(&mut *call.conn, document).await?)
    {
        return Ok(false);
    }
    for page in pages {
        if gate::page_refusal(&mut *call.conn, &perm, g, document, *page)
            .await?
            .is_some()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

// ---------------------------------------------------------- accept handler ----

fn proposal_src(item: &ReviewItem, user_id: Uuid) -> SrcIn {
    let mut s = SrcIn::new("agent_proposal");
    s.profile_id = item.profile_id;
    s.actor_kind = "user".into();
    s.actor_id = Some(user_id);
    s.label = Some("agent proposal".into());
    s
}

fn str_of<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

/// A person accepted the proposal: write what it proposed, as a person-accepted fact.
pub async fn accept_proposal(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    edits: Option<&Value>,
) -> Result<Vec<Uuid>> {
    let empty = Map::new();
    let p = item.payload.as_object().unwrap_or(&empty);
    let kind = str_of(p, "kind").unwrap_or_default();
    let mut body = p.get("payload").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(e) = edits.and_then(|e| e.get("payload")).and_then(Value::as_object) {
        body.extend(e.clone());
    }
    let profile_id = item
        .profile_id
        .ok_or_else(|| Error::Review("this proposal has no profile".into()))?;
    match kind {
        "note" => {
            // the value may have been corrected while the proposal waited: the note goes to the current one
            let attach =
                ownhealth_core::notes::lock_note_value(&mut *conn, profile_id, None, str_of(&body, "attach_to"), &[])
                    .await?;
            let sid = ensure_src(&mut *conn, &SrcRef::New(proposal_src(item, user_id)), Some(profile_id)).await?;
            let note_kind = if attach.as_deref().is_none_or(|a| a == "status") {
                "priorities"
            } else {
                "journal"
            };
            let text = str_of(&body, "text").ok_or_else(|| Error::Review("the proposal has no text".into()))?;
            let id: Uuid = sqlx::query_scalar(
                "insert into note (profile_id, kind, author_kind, lang, attach_to, body, effective_at, src_id) \
                 values ($1, $2, 'agent', $3, $4, $5, now(), $6) returning id",
            )
            .bind(profile_id)
            .bind(note_kind)
            .bind(str_of(&body, "lang"))
            .bind(&attach)
            .bind(text)
            .bind(&sid)
            .fetch_one(&mut *conn)
            .await?;
            Ok(vec![id])
        }
        "observations" => {
            let rows: Vec<Value> = p.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
            let keep: BTreeSet<usize> = match edits.and_then(|e| e.get("rows")).and_then(Value::as_array) {
                Some(k) if !k.is_empty() => k.iter().filter_map(Value::as_u64).map(|i| i as usize).collect(),
                _ => (0..rows.len()).collect(),
            };
            // A row can cite a page the document does not have; such a page is never kept as a source.
            let pages: Option<i32> = match item.document_id {
                Some(d) => sqlx::query_scalar("select pages from document where id = $1")
                    .bind(d)
                    .fetch_optional(&mut *conn)
                    .await?
                    .flatten(),
                None => None,
            };
            let mut created = Vec::new();
            for (i, row) in rows.iter().enumerate() {
                let Some(obs_v) = row.get("observation").filter(|o| crate::envelope::truthy(o)) else {
                    continue;
                };
                let source = obs_v
                    .get("document_id")
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok());
                if source.is_some() && source != item.document_id {
                    return Err(Error::Lifecycle(PROPOSAL_SOURCE_MISMATCH.into()));
                }
                if !keep.contains(&i) {
                    continue;
                }
                let obs = ObservationIn::from_json(obs_v.clone())?;
                // judged again in the proposal's own language: keep the queued identity without
                // permanently pinning it (`pin_identity: false`) so future alias-table fixes still
                // reach committed rows on `rederive`. When a mapped proposal would now resolve to a
                // different LOINC or alias group under the current table, refuse with 409 Conflict
                // so the caller refreshes the proposal instead of committing a stale mapping.
                let timing = ownhealth_core::observations::EffectiveTiming::unspecified(obs.effective_at);
                let row_lang = obs.ref_basis.as_ref().map(|b| b.lang.clone());
                let mapped = obs.loinc.is_some();
                let keep = ownhealth_core::observations::Edited {
                    keep_identity: mapped,
                    pin_identity: false,
                    lang: row_lang.clone(),
                    ..ownhealth_core::observations::Edited::default()
                };
                let obs = ownhealth_core::observations::judged(&mut *conn, obs, timing, None, &keep).await?;
                if mapped && obs.category == "laboratory" {
                    let check_fresh = ownhealth_core::observations::Edited {
                        lang: row_lang,
                        ..ownhealth_core::observations::Edited::default()
                    };
                    // Strip any queued `keep_identity` and clear `loinc`/`alias_group` on the probe
                    // so `judged` genuinely re-derives against the current alias table (including
                    // catching the case where the current table now derives no LOINC at all).
                    let mut probe = obs.clone();
                    if let Some(b) = probe.ref_basis.as_mut() {
                        b.keep_identity = false;
                    }
                    probe.loinc = None;
                    probe.alias_group.clear();
                    let fresh =
                        ownhealth_core::observations::judged(&mut *conn, probe, timing, None, &check_fresh).await?;
                    if fresh.loinc != obs.loinc || fresh.alias_group != obs.alias_group {
                        return Err(Error::Lifecycle(
                            "The analyte mapping for this proposal has changed; refresh the proposal before accepting."
                                .into(),
                        ));
                    }
                }
                let bbox: Option<[f64; 4]> = row
                    .get("bbox")
                    .filter(|b| crate::envelope::truthy(b))
                    .and_then(|b| serde_json::from_value(b.clone()).ok());
                let page = row
                    .pointer("/input/page")
                    .and_then(Value::as_i64)
                    .and_then(|n| i32::try_from(n).ok());
                let src = match (bbox, obs.document_id) {
                    (Some(b), Some(doc)) => {
                        let mut s = SrcIn::new("document_region");
                        s.profile_id = Some(profile_id);
                        s.document_id = Some(doc);
                        s.page_no = page;
                        s.bbox = Some(b);
                        s.actor_kind = "user".into();
                        s.actor_id = Some(user_id);
                        s
                    }
                    // Not grounded, but read from this document: keep the document and the page the
                    // agent cited, with no box, so the source shows the whole page (ingestion.md).
                    (None, Some(doc)) => {
                        let mut s = proposal_src(item, user_id);
                        s.document_id = Some(doc);
                        s.page_no = page.filter(|n| pages.is_none_or(|p| p == 0 || *n <= p));
                        s
                    }
                    _ => proposal_src(item, user_id),
                };
                let opts = CommitOptions {
                    reviewed_by: Some(user_id),
                    ..CommitOptions::new("person")
                };
                created.push(commit_observation(&mut *conn, &obs, &SrcRef::New(src), opts).await?.id);
            }
            if created.is_empty() {
                return Err(Error::Review(
                    "no row of this proposal could be normalized; reject it or enter the values by hand".into(),
                ));
            }
            Ok(created)
        }
        "medication" => {
            let when = str_of(&body, "date")
                .and_then(parse_iso_date)
                .ok_or_else(|| Error::Review("the proposal has no valid date".into()))?;
            let action = str_of(&body, "action").unwrap_or_default().to_string();
            let src = SrcRef::New(proposal_src(item, user_id));
            if action == "start" {
                let rec: MedicationIn = serde_json::from_value(json!({
                    "profile_id": profile_id,
                    "kind": str_of(&body, "kind").unwrap_or("medication"),
                    "name": str_of(&body, "name").unwrap_or_default(),
                    "dose_text": str_of(&body, "dose"),
                    "schedule_text": str_of(&body, "schedule"),
                    "prescriber": str_of(&body, "prescriber"),
                    "started": when,
                    "med_status": "active",
                    "reason_text": str_of(&body, "reason"),
                }))?;
                let rec = RecordIn::Medication(rec);
                return Ok(vec![
                    add_record(&mut *conn, &rec, &src, RecordOptions::new("person"))
                        .await?
                        .id,
                ]);
            }
            let Some(match_id) = str_of(p, "match_id").and_then(|m| Uuid::parse_str(m).ok()) else {
                return Err(Error::Review(
                    "no current medication matched this proposal; edit the medication on the records page".into(),
                ));
            };
            let old = get_record(&mut *conn, "medication", match_id)
                .await?
                .ok_or_else(|| Error::Review("the matched medication is gone".into()))?;
            let mut fields = Map::new();
            for k in [
                "profile_id",
                "kind",
                "name",
                "ingredient",
                "strength",
                "dose_text",
                "code_system",
                "code",
                "started",
                "stopped",
                "med_status",
                "reason_text",
                "schedule_text",
                "schedule",
                "prescriber",
                "codes",
                // the person's own decision carries on; an agent never sets one
                "decision",
                "decision_reason",
                "decision_on",
                "sensitivity",
                "effective_at",
            ] {
                fields.insert(k.into(), old.get(k).cloned().unwrap_or(Value::Null));
            }
            if action == "stop" {
                fields.insert("stopped".into(), json!(when));
                fields.insert("med_status".into(), json!("stopped"));
            } else {
                for (from, to) in [
                    ("dose", "dose_text"),
                    ("schedule", "schedule_text"),
                    ("prescriber", "prescriber"),
                ] {
                    if let Some(v) = str_of(&body, from).filter(|v| !v.is_empty()) {
                        fields.insert(to.into(), json!(v));
                    }
                }
                if clears_saved_schedule(str_of(&body, "schedule"), &old) {
                    fields.insert("schedule".into(), Value::Null);
                }
            }
            let new = RecordIn::Medication(serde_json::from_value(Value::Object(fields))?);
            // The agent's reason for the stop or change becomes the old version's status_reason,
            // which the History card shows; reason_text stays why the medicine is taken.
            let why = match str_of(&body, "reason").map(str::trim).filter(|r| !r.is_empty()) {
                Some(r) => format!("agent proposal {action}: {r}"),
                None => format!("agent proposal {action}"),
            };
            let c = supersede_record(&mut *conn, match_id, &new, &src, "person", &why).await?;
            Ok(vec![c.id])
        }
        _ => Err(Error::Review(
            "a genome finding status cannot be applied from a proposal; reject or dismiss this item".into(),
        )),
    }
}

fn accept_boxed<'c>(
    conn: &'c mut PgConnection,
    item: &'c ReviewItem,
    user_id: Uuid,
    edits: Option<&'c Value>,
) -> BoxFuture<'c, Result<Vec<Uuid>>> {
    Box::pin(accept_proposal(conn, item, user_id, edits))
}

pub fn register() {
    register_accept_handler("agent_proposal", accept_boxed);
    // the judge an accepted observation row runs through (lane A)
    ownhealth_ingest_structured::register_judge();
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn payloads_dump_like_pydantic() {
        let p = Payload::parse(
            "observations",
            &json!({"doc_id": "doc_x", "rows": [{"name": "Hierro", "value": 2.1, "date": "2026-09-14",
                     "page": 1, "bbox": [1, 2, 3, 4]}]}),
        )
        .unwrap();
        assert_eq!(
            dumps(&p.dump()),
            r#"{"doc_id":"doc_x","rows":[{"name":"Hierro","value":2.1,"unit":null,"range":null,"date":"2026-09-14","page":1,"bbox":[1.0,2.0,3.0,4.0]}]}"#
        );
        let e = Payload::parse("note", &json!({"text": "x".repeat(4001)})).unwrap_err();
        assert_eq!(
            e,
            (
                "text".to_string(),
                "String should have at most 4000 characters".to_string()
            )
        );
        let e = Payload::parse("note", &json!({"text": "x", "attach_to": "nope"})).unwrap_err();
        assert_eq!(e.0, "attach_to");
        // a misspelt field is refused, never dropped (the note would land on the priorities page)
        let e = Payload::parse("note", &json!({"text": "x", "attachTo": "src_a"})).unwrap_err();
        assert_eq!(e.0, "attachTo");
        let e = Payload::parse(
            "observations",
            &json!({"doc_id": "d", "rows": [{"name": "a", "value": false, "date": "2026-01-01", "page": 1}]}),
        )
        .unwrap_err();
        assert_eq!(e.0, "rows.0.value");
        let e = Payload::parse(
            "medication",
            &json!({"action": "pause", "name": "x", "date": "2026-01-01"}),
        )
        .unwrap_err();
        assert_eq!(e.1, "Input should be 'start', 'stop' or 'change'");
        let e = Payload::parse(
            "observations",
            &json!({"doc_id": "d", "rows": [{"name": "a", "value": 1, "date": "2026-01-01", "page": 0}]}),
        )
        .unwrap_err();
        assert_eq!(
            e,
            (
                "rows.0.page".to_string(),
                "Input should be greater than or equal to 1".to_string()
            )
        );
    }

    #[test]
    fn values_print_like_python_str() {
        assert_eq!(Scalar::Float(1e-7).text(), "1e-07");
        assert_eq!(Scalar::Float(2.0).text(), "2.0");
        assert_eq!(Scalar::Int(97).text(), "97");
    }
}
