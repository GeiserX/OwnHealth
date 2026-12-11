//! The cycle CSV (`docs/cycle-csv.md`): read a file, preview it against the stored records, import
//! what the person approves, and write the stored records back out in the same format.
//!
//! One file holds two kinds of rows that never mix. A `day` row is one daily entry (`cycle_entry`):
//! flow, pain, symptoms and a note for one date. A `period` row is one stored period
//! (`cycle_interval`) known only by its first and last day. A value a row cannot carry (a flow on a
//! period row, an end on a day row) is listed as ignored and never stored, so a period never turns
//! into daily values. Columns the format does not name are listed and never stored.
//!
//! The preview compares each row with what is stored: `new`, `unchanged` (this file or this item
//! already brought it), `corroborate` (another source said the same, so only the source is linked),
//! `conflict` (a stored record says something else: the person keeps it or replaces it) or `invalid`
//! (the row names the field and the values it allows). The import recomputes the preview and refuses
//! when its fingerprint changed, so nothing lands that the person did not see.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::access::Permission;
use crate::cycle_history::{
    CycleIntervalIn, CycleIntervalRow, CycleRecord, ValidInterval, add_interval, correct_interval,
    corroborating_sources, link_source, list_intervals, validate_interval,
};
use crate::error::{Error, Result};
use crate::private_records::{
    CYCLE_FLOWS, CYCLE_MAX_SYMPTOMS, CYCLE_NOTE_MAX_CHARS, CYCLE_PAIN_MAX, CYCLE_PAIN_MIN, CYCLE_SYMPTOMS,
    CycleEntryIn, CycleEntryRow, CycleListFilter, add_cycle_entry, correct_cycle_entry, list_cycle_entries,
};
use crate::provenance::{SrcIn, SrcRef};

/// The largest file the preview reads.
pub const CSV_MAX_BYTES: usize = 1024 * 1024;
/// The most data rows one file holds.
pub const CSV_MAX_ROWS: usize = 5_000;
/// The longest item ID kept from another system.
pub const ITEM_ID_MAX_CHARS: usize = 200;
/// The columns of the format, in the order an export writes them.
pub const CSV_COLUMNS: [&str; 10] = [
    "record",
    "date",
    "flow",
    "pain",
    "symptoms",
    "note",
    "start",
    "end",
    "date_basis",
    "item_id",
];
const DAY_COLUMNS: [&str; 5] = ["date", "flow", "pain", "symptoms", "note"];
const PERIOD_COLUMNS: [&str; 3] = ["start", "end", "date_basis"];
/// The source label of an imported row: the format and the row's line, the same in every language.
pub const SRC_LABEL_PREFIX: &str = "CSV";

/// Why a row cannot be imported, by field, with the values the field allows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub code: &'static str,
    pub field: Option<&'static str>,
    pub message: String,
}

fn problem(code: &'static str, field: Option<&'static str>, message: impl Into<String>) -> Problem {
    Problem {
        code,
        field,
        message: message.into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DayValues {
    pub date: NaiveDate,
    pub flow: Option<String>,
    pub pain: Option<i16>,
    pub symptoms: Vec<String>,
    pub note: Option<String>,
}

impl DayValues {
    fn same_as(&self, row: &CycleEntryRow) -> bool {
        let mut a = self.symptoms.clone();
        let mut b = row.symptoms.clone();
        a.sort();
        b.sort();
        self.date == row.entry_date && self.flow == row.flow && self.pain == row.pain && a == b && self.note == row.note
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowValues {
    Day(DayValues),
    Period(ValidInterval),
}

impl RowValues {
    fn json(&self) -> Value {
        match self {
            RowValues::Day(day) => json!(day),
            RowValues::Period(p) => json!({
                "start_on": p.start_on,
                "end_on": p.end_on,
                "start_precision": p.start_precision,
                "end_precision": p.end_precision,
                "classification": p.classification,
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRow {
    /// The line in the file (the header is line 1).
    pub line: usize,
    /// `day`, `period`, or `unknown` when the row says neither.
    pub record: &'static str,
    pub item_id: Option<String>,
    /// None when the row has a problem: a row is imported whole or not at all.
    pub values: Option<RowValues>,
    pub problems: Vec<Problem>,
    /// Filled columns this kind of row cannot carry; never stored.
    pub ignored: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCsv {
    pub sha256: String,
    pub size: usize,
    pub columns: Vec<String>,
    /// Columns the format does not name; never stored.
    pub unknown_columns: Vec<String>,
    pub rows: Vec<ParsedRow>,
}

fn file_error(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

fn guess_delimiter(first_line: &str) -> u8 {
    let count = |c: char| first_line.matches(c).count();
    [(b',', count(',')), (b';', count(';')), (b'\t', count('\t'))]
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .filter(|(_, n)| *n > 0)
        .map_or(b',', |(d, _)| d)
}

/// A spreadsheet guard an export adds before text that starts like a formula.
fn unguard(value: &str) -> &str {
    match value.strip_prefix('\'') {
        Some(rest) if rest.starts_with(['=', '+', '-', '@']) => rest,
        _ => value,
    }
}

fn parse_day_date(value: &str) -> Option<NaiveDate> {
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    (date.format("%Y-%m-%d").to_string() == value).then_some(date)
}

/// `YYYY-MM-DD`, `YYYY-MM` or `YYYY`, as the bound of a period: the first day of a month or year
/// for a start, the last day for an end.
fn parse_bound(value: &str, end: bool) -> Option<(NaiveDate, &'static str)> {
    if let Some(date) = parse_day_date(value) {
        return Some((date, "day"));
    }
    let bytes = value.as_bytes();
    if bytes.len() == 7 && bytes[4] == b'-' {
        let year: i32 = value[..4].parse().ok()?;
        let month: u32 = value[5..].parse().ok()?;
        let first = NaiveDate::from_ymd_opt(year, month, 1)?;
        if !end {
            return Some((first, "month"));
        }
        let next = if month == 12 {
            NaiveDate::from_ymd_opt(year + 1, 1, 1)?
        } else {
            NaiveDate::from_ymd_opt(year, month + 1, 1)?
        };
        return Some((next.pred_opt()?, "month"));
    }
    if bytes.len() == 4 && bytes.iter().all(u8::is_ascii_digit) {
        let year: i32 = value.parse().ok()?;
        let date = if end {
            NaiveDate::from_ymd_opt(year, 12, 31)?
        } else {
            NaiveDate::from_ymd_opt(year, 1, 1)?
        };
        return Some((date, "year"));
    }
    None
}

struct Cells<'a> {
    by_name: HashMap<&'a str, String>,
}

impl Cells<'_> {
    fn get(&self, name: &str) -> Option<&str> {
        self.by_name.get(name).map(String::as_str).filter(|v| !v.is_empty())
    }
}

fn parse_day(cells: &Cells<'_>, problems: &mut Vec<Problem>) -> Option<DayValues> {
    let date = match cells.get("date") {
        None => {
            problems.push(problem(
                "missing_date",
                Some("date"),
                "A day row needs a date (YYYY-MM-DD).",
            ));
            None
        }
        Some(v) => {
            let parsed =
                parse_day_date(v).filter(|d| crate::private_records::validate_postgres_date("date", *d).is_ok());
            if parsed.is_none() {
                problems.push(problem(
                    "bad_date",
                    Some("date"),
                    format!("date must be YYYY-MM-DD (got {v:?})."),
                ));
            }
            parsed
        }
    };
    let flow = cells.get("flow").map(str::to_lowercase);
    if let Some(f) = &flow
        && !CYCLE_FLOWS.contains(&f.as_str())
    {
        problems.push(problem(
            "bad_flow",
            Some("flow"),
            format!("flow must be one of {} (got {f:?}).", CYCLE_FLOWS.join(", ")),
        ));
    }
    let pain = match cells.get("pain") {
        None => None,
        Some(v) => match v.parse::<i16>() {
            Ok(p) if (CYCLE_PAIN_MIN..=CYCLE_PAIN_MAX).contains(&p) => Some(p),
            _ => {
                problems.push(problem(
                    "bad_pain",
                    Some("pain"),
                    format!("pain must be a whole number from {CYCLE_PAIN_MIN} to {CYCLE_PAIN_MAX} (got {v:?})."),
                ));
                None
            }
        },
    };
    let mut symptoms = Vec::new();
    let mut seen = HashSet::new();
    for raw in cells.get("symptoms").unwrap_or_default().split([';', '|']) {
        let id = raw.trim().to_lowercase();
        if id.is_empty() {
            continue;
        }
        if !CYCLE_SYMPTOMS.contains(&id.as_str()) {
            problems.push(problem(
                "unknown_symptom",
                Some("symptoms"),
                format!("{id:?} is not a symptom ID; the IDs are {}.", CYCLE_SYMPTOMS.join(", ")),
            ));
        } else if seen.insert(id.clone()) {
            symptoms.push(id);
        }
    }
    if symptoms.len() > CYCLE_MAX_SYMPTOMS {
        problems.push(problem(
            "too_many_symptoms",
            Some("symptoms"),
            format!("A day holds at most {CYCLE_MAX_SYMPTOMS} symptoms."),
        ));
    }
    let note = cells.get("note").map(|n| unguard(n).to_string());
    if let Some(n) = &note
        && (n.contains('\0') || n.chars().count() > CYCLE_NOTE_MAX_CHARS)
    {
        problems.push(problem(
            "bad_note",
            Some("note"),
            format!("note must be at most {CYCLE_NOTE_MAX_CHARS} characters of text."),
        ));
    }
    if flow.is_none() && pain.is_none() && symptoms.is_empty() && note.is_none() && problems.is_empty() {
        problems.push(problem(
            "empty_day",
            None,
            "A day row needs at least one of flow, pain, symptoms or note.",
        ));
    }
    if !problems.is_empty() {
        return None;
    }
    Some(DayValues {
        date: date?,
        flow,
        pain,
        symptoms,
        note,
    })
}

fn parse_period(cells: &Cells<'_>, problems: &mut Vec<Problem>) -> Option<ValidInterval> {
    let start = match cells.get("start") {
        None => {
            problems.push(problem(
                "missing_start",
                Some("start"),
                "A period row needs a start (YYYY-MM-DD, YYYY-MM or YYYY).",
            ));
            None
        }
        Some(v) => {
            let parsed = parse_bound(v, false);
            if parsed.is_none() {
                problems.push(problem(
                    "bad_start",
                    Some("start"),
                    format!("start must be YYYY-MM-DD, YYYY-MM or YYYY (got {v:?})."),
                ));
            }
            parsed
        }
    };
    let end = match cells.get("end") {
        None => None,
        Some(v) => {
            let parsed = parse_bound(v, true);
            if parsed.is_none() {
                problems.push(problem(
                    "bad_end",
                    Some("end"),
                    format!("end must be YYYY-MM-DD, YYYY-MM or YYYY, or empty when not known (got {v:?})."),
                ));
            }
            parsed
        }
    };
    let basis = cells.get("date_basis").map(str::to_lowercase);
    if let Some(b) = &basis
        && !crate::cycle_history::INTERVAL_CLASSIFICATIONS.contains(&b.as_str())
    {
        problems.push(problem(
            "bad_date_basis",
            Some("date_basis"),
            format!(
                "date_basis must be one of {} (got {b:?}).",
                crate::cycle_history::INTERVAL_CLASSIFICATIONS.join(", ")
            ),
        ));
    }
    if !problems.is_empty() {
        return None;
    }
    let (start_on, start_precision) = start?;
    let input = CycleIntervalIn {
        profile_id: Uuid::nil(),
        start_on,
        end_on: end.map(|(d, _)| d),
        start_precision: Some(start_precision.into()),
        end_precision: end.map(|(_, p)| p.to_string()),
        classification: basis,
        sensitivity: Vec::new(),
    };
    match validate_interval(&input) {
        Ok(valid) => Some(valid),
        Err(e) => {
            let message = match e {
                Error::Invalid(m) => m,
                other => other.to_string(),
            };
            problems.push(problem("bad_period", Some("end"), message));
            None
        }
    }
}

/// Read a cycle CSV. A problem with the whole file (size, encoding, header) is an error; a problem
/// with one row stays on that row.
pub fn parse_csv(bytes: &[u8]) -> Result<ParsedCsv> {
    if bytes.is_empty() {
        return Err(file_error("The file is empty."));
    }
    if bytes.len() > CSV_MAX_BYTES {
        return Err(file_error(format!(
            "The file is larger than {} KB; split it into smaller files.",
            CSV_MAX_BYTES / 1024
        )));
    }
    let sha256 = hex::encode(Sha256::digest(bytes));
    let text = std::str::from_utf8(bytes).map_err(|_| file_error("The file is not UTF-8 text."))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.contains('\0') {
        return Err(file_error("The file is not a text CSV."));
    }
    let first_line = text.lines().next().unwrap_or_default();
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(guess_delimiter(first_line))
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());
    let header: Vec<String> = reader
        .headers()
        .map_err(|_| file_error("The first line must name the columns."))?
        .iter()
        .map(|h| h.trim().to_lowercase())
        .collect();
    let mut seen = HashSet::new();
    for name in header.iter().filter(|h| !h.is_empty()) {
        if !seen.insert(name.as_str()) {
            return Err(file_error(format!("The column {name:?} appears twice.")));
        }
    }
    if !header.iter().any(|h| h == "date" || h == "start") {
        return Err(file_error(format!(
            "No date or start column. The columns are {}.",
            CSV_COLUMNS.join(", ")
        )));
    }
    let unknown_columns: Vec<String> = header
        .iter()
        .filter(|h| !h.is_empty() && !CSV_COLUMNS.contains(&h.as_str()))
        .cloned()
        .collect();
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record.map_err(|e| file_error(format!("The file is not valid CSV: {e}.")))?;
        if record.iter().all(str::is_empty) {
            continue;
        }
        if rows.len() == CSV_MAX_ROWS {
            return Err(file_error(format!(
                "The file has more than {CSV_MAX_ROWS} rows; split it into smaller files."
            )));
        }
        let line = record.position().map_or(0, |p| p.line() as usize);
        let by_name: HashMap<&str, String> = header
            .iter()
            .zip(record.iter())
            .filter(|(h, _)| CSV_COLUMNS.contains(&h.as_str()))
            .map(|(h, v)| (h.as_str(), v.to_string()))
            .collect();
        rows.push(parse_row(line, &Cells { by_name }));
    }
    Ok(ParsedCsv {
        sha256,
        size: bytes.len(),
        columns: header,
        unknown_columns,
        rows,
    })
}

fn parse_row(line: usize, cells: &Cells<'_>) -> ParsedRow {
    let mut problems = Vec::new();
    let item_id = cells.get("item_id").map(str::to_string);
    if item_id.as_ref().is_some_and(|i| i.chars().count() > ITEM_ID_MAX_CHARS) {
        problems.push(problem(
            "bad_item_id",
            Some("item_id"),
            format!("item_id must be at most {ITEM_ID_MAX_CHARS} characters."),
        ));
    }
    let record = match cells.get("record").map(str::to_lowercase).as_deref() {
        Some("day") => "day",
        Some("period" | "interval") => "period",
        Some(other) => {
            problems.push(problem(
                "unknown_record",
                Some("record"),
                format!("record must be day or period (got {other:?})."),
            ));
            "unknown"
        }
        None => match (cells.get("date").is_some(), cells.get("start").is_some()) {
            (true, false) => "day",
            (false, true) => "period",
            (true, true) => {
                problems.push(problem(
                    "ambiguous_record",
                    Some("record"),
                    "The row has both a date and a start; set record to day or period.",
                ));
                "unknown"
            }
            (false, false) => {
                problems.push(problem(
                    "missing_date",
                    Some("date"),
                    "The row has no date and no start.",
                ));
                "unknown"
            }
        },
    };
    let (own, other): (&[&str], &[&'static str]) = match record {
        "day" => (&DAY_COLUMNS, &PERIOD_COLUMNS),
        "period" => (&PERIOD_COLUMNS, &DAY_COLUMNS),
        _ => (&[], &[]),
    };
    let _ = own;
    let ignored: Vec<&'static str> = other.iter().copied().filter(|c| cells.get(c).is_some()).collect();
    let values = match record {
        "day" => parse_day(cells, &mut problems).map(RowValues::Day),
        "period" => parse_period(cells, &mut problems).map(RowValues::Period),
        _ => None,
    };
    let values = if problems.is_empty() { values } else { None };
    ParsedRow {
        line,
        record,
        item_id,
        values,
        problems,
        ignored,
    }
}

// ================================================================== Preview ====

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    New,
    Unchanged,
    Corroborate,
    Conflict,
    Invalid,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedRow {
    pub line: usize,
    pub record: &'static str,
    pub item_id: Option<String>,
    pub action: Action,
    /// What the row says.
    pub values: Option<Value>,
    /// The stored record it matches or conflicts with.
    pub existing: Option<Value>,
    #[serde(skip)]
    pub existing_id: Option<Uuid>,
    pub problems: Vec<Problem>,
    pub ignored: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct PlanCounts {
    pub days: usize,
    pub periods: usize,
    pub new: usize,
    pub unchanged: usize,
    pub corroborate: usize,
    pub conflict: usize,
    pub invalid: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportPlan {
    pub sha256: String,
    pub columns: Vec<String>,
    pub unknown_columns: Vec<String>,
    pub rows: Vec<PlannedRow>,
    pub counts: PlanCounts,
    /// Changes when the file or a stored record it touches changes; the import must send it back.
    pub fingerprint: String,
}

fn entry_json(row: &CycleEntryRow) -> Value {
    json!({
        "id": row.id,
        "date": row.entry_date,
        "flow": row.flow,
        "pain": row.pain,
        "symptoms": row.symptoms,
        "note": row.note,
    })
}

fn interval_json(row: &CycleIntervalRow) -> Value {
    json!({
        "id": row.id,
        "start_on": row.start_on,
        "end_on": row.end_on,
        "start_precision": row.start_precision,
        "end_precision": row.end_precision,
        "classification": row.classification,
    })
}

/// Where a stored record came from: the file hashes and item references of its sources.
#[derive(Debug, Default)]
struct Origins {
    files: HashMap<Uuid, HashSet<String>>,
    items: HashMap<Uuid, HashSet<String>>,
}

impl Origins {
    fn already_from(&self, id: Uuid, sha256: &str, item: Option<&str>) -> bool {
        self.files.get(&id).is_some_and(|f| f.contains(sha256))
            || item.is_some_and(|item| {
                item == id.to_string() || self.items.get(&id).is_some_and(|i| i.contains(&item_ref(item)))
            })
    }
}

fn item_ref(item: &str) -> String {
    format!("item:{item}")
}

async fn origins(conn: &mut PgConnection, sources: &[(Uuid, String)]) -> Result<Origins> {
    let ids: Vec<&str> = sources.iter().map(|(_, s)| s.as_str()).collect();
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "select s.id, encode(d.blob_sha256, 'hex'), s.import_ref from src s \
         left join document d on d.id = s.document_id where s.id = any($1)",
    )
    .bind(&ids)
    .fetch_all(conn)
    .await?;
    let by_src: HashMap<String, (Option<String>, Option<String>)> =
        rows.into_iter().map(|(id, sha, r)| (id, (sha, r))).collect();
    let mut out = Origins::default();
    for (record, src) in sources {
        if let Some((sha, import_ref)) = by_src.get(src) {
            if let Some(sha) = sha {
                out.files.entry(*record).or_default().insert(sha.clone());
            }
            if let Some(r) = import_ref {
                out.items.entry(*record).or_default().insert(r.clone());
            }
        }
    }
    Ok(out)
}

/// Compare every row with the stored records of the profile.
pub async fn plan_import(conn: &mut PgConnection, perm: &Permission, parsed: &ParsedCsv) -> Result<ImportPlan> {
    let entries = list_cycle_entries(&mut *conn, perm, &CycleListFilter::default()).await?;
    let intervals = list_intervals(&mut *conn, perm, &CycleListFilter::default()).await?;
    let entry_ids: Vec<Uuid> = entries.iter().map(|e| e.id).collect();
    let interval_ids: Vec<Uuid> = intervals.iter().map(|i| i.id).collect();
    let links = corroborating_sources(&mut *conn, perm.profile.id, &entry_ids, &interval_ids).await?;
    let mut sources: Vec<(Uuid, String)> = entries
        .iter()
        .map(|e| (e.id, e.src_id.clone()))
        .chain(intervals.iter().map(|i| (i.id, i.src_id.clone())))
        .collect();
    for (id, srcs) in links.entries.iter().chain(links.intervals.iter()) {
        sources.extend(srcs.iter().map(|s| (*id, s.clone())));
    }
    let origins = origins(&mut *conn, &sources).await?;
    let by_date: HashMap<NaiveDate, &CycleEntryRow> = entries.iter().map(|e| (e.entry_date, e)).collect();

    // Rows of this file that cannot both land: the same date twice, or two periods that overlap.
    let mut clashes: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut first_by_date: HashMap<NaiveDate, usize> = HashMap::new();
    let mut periods: Vec<(usize, NaiveDate, NaiveDate)> = Vec::new();
    for row in &parsed.rows {
        match &row.values {
            Some(RowValues::Day(day)) => {
                if let Some(other) = first_by_date.get(&day.date) {
                    clashes.entry(row.line).or_default().push(*other);
                    clashes.entry(*other).or_default().push(row.line);
                } else {
                    first_by_date.insert(day.date, row.line);
                }
            }
            Some(RowValues::Period(p)) => {
                let end = p.end_on.unwrap_or(p.start_on);
                for (other, s, e) in &periods {
                    if p.start_on <= *e && end >= *s {
                        clashes.entry(row.line).or_default().push(*other);
                        clashes.entry(*other).or_default().push(row.line);
                    }
                }
                periods.push((row.line, p.start_on, end));
            }
            None => {}
        }
    }

    let mut counts = PlanCounts::default();
    let mut digest = Sha256::new();
    digest.update(parsed.sha256.as_bytes());
    let mut rows = Vec::with_capacity(parsed.rows.len());
    for row in &parsed.rows {
        let mut problems = row.problems.clone();
        if let Some(others) = clashes.get(&row.line) {
            let lines: Vec<String> = others.iter().map(usize::to_string).collect();
            let (code, field, what) = match row.record {
                "day" => ("duplicate_date", Some("date"), "the same date as line"),
                _ => ("overlap_in_file", Some("start"), "a period that overlaps line"),
            };
            problems.push(problem(
                code,
                field,
                format!("This row has {what} {}.", lines.join(", ")),
            ));
        }
        let (action, existing, existing_id) = match (&row.values, problems.is_empty()) {
            (Some(RowValues::Day(day)), true) => match by_date.get(&day.date) {
                None => (Action::New, None, None),
                Some(stored) if day.same_as(stored) => {
                    let action = if origins.already_from(stored.id, &parsed.sha256, row.item_id.as_deref()) {
                        Action::Unchanged
                    } else {
                        Action::Corroborate
                    };
                    (action, Some(entry_json(stored)), Some(stored.id))
                }
                Some(stored) => (Action::Conflict, Some(entry_json(stored)), Some(stored.id)),
            },
            (Some(RowValues::Period(p)), true) => {
                let end = p.end_on.unwrap_or(p.start_on);
                let overlapping: Vec<&CycleIntervalRow> = intervals
                    .iter()
                    .filter(|i| i.start_on <= end && i.last_known_day() >= p.start_on)
                    .collect();
                match overlapping.as_slice() {
                    [] => (Action::New, None, None),
                    [stored] if stored.same_values(p) => {
                        let action = if origins.already_from(stored.id, &parsed.sha256, row.item_id.as_deref()) {
                            Action::Unchanged
                        } else {
                            Action::Corroborate
                        };
                        (action, Some(interval_json(stored)), Some(stored.id))
                    }
                    [stored] => (Action::Conflict, Some(interval_json(stored)), Some(stored.id)),
                    many => {
                        problems.push(problem(
                            "overlaps_many",
                            Some("start"),
                            format!(
                                "This period overlaps {} stored periods; correct those first.",
                                many.len()
                            ),
                        ));
                        (Action::Invalid, None, None)
                    }
                }
            }
            _ => (Action::Invalid, None, None),
        };
        match row.record {
            "day" => counts.days += 1,
            "period" => counts.periods += 1,
            _ => {}
        }
        match action {
            Action::New => counts.new += 1,
            Action::Unchanged => counts.unchanged += 1,
            Action::Corroborate => counts.corroborate += 1,
            Action::Conflict => counts.conflict += 1,
            Action::Invalid => counts.invalid += 1,
        }
        digest.update(format!(
            "|{}:{action:?}:{}",
            row.line,
            existing_id.map(|i| i.to_string()).unwrap_or_default()
        ));
        rows.push(PlannedRow {
            line: row.line,
            record: row.record,
            item_id: row.item_id.clone(),
            action,
            values: (action != Action::Invalid)
                .then(|| row.values.as_ref().map(RowValues::json))
                .flatten(),
            existing,
            existing_id,
            problems,
            ignored: row.ignored.clone(),
        });
    }
    Ok(ImportPlan {
        sha256: parsed.sha256.clone(),
        columns: parsed.columns.clone(),
        unknown_columns: parsed.unknown_columns.clone(),
        rows,
        counts,
        fingerprint: hex::encode(digest.finalize()),
    })
}

// =================================================================== Import ====

/// What the person chose for a row whose stored record says something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Keep,
    Replace,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ImportOutcome {
    pub days_added: usize,
    pub periods_added: usize,
    pub days_replaced: usize,
    pub periods_replaced: usize,
    pub linked: usize,
    pub unchanged: usize,
    pub kept: usize,
    pub unresolved: usize,
    pub invalid: usize,
}

impl ImportPlan {
    /// How many rows would write something with these choices.
    pub fn writes(&self, resolutions: &BTreeMap<usize, Resolution>) -> usize {
        self.rows
            .iter()
            .filter(|r| match r.action {
                Action::New | Action::Corroborate => true,
                Action::Conflict => resolutions.get(&r.line) == Some(&Resolution::Replace),
                _ => false,
            })
            .count()
    }

    /// Every choice names a conflict of this plan.
    pub fn check_resolutions(&self, resolutions: &BTreeMap<usize, Resolution>) -> Result<()> {
        let conflicts: HashSet<usize> = self
            .rows
            .iter()
            .filter(|r| r.action == Action::Conflict)
            .map(|r| r.line)
            .collect();
        if let Some(line) = resolutions.keys().find(|l| !conflicts.contains(l)) {
            return Err(Error::Invalid(format!(
                "resolutions names line {line}, which has no conflict."
            )));
        }
        Ok(())
    }
}

/// Who imports and the stored original every imported row cites.
pub struct ImportSource<'a> {
    pub user_id: Option<Uuid>,
    pub document_id: Uuid,
    /// The reason a replaced record's version history shows.
    pub reason: &'a str,
}

fn row_src(perm: &Permission, source: &ImportSource<'_>, row: &PlannedRow) -> SrcRef {
    let import_ref = row
        .item_id
        .as_deref()
        .map_or_else(|| format!("line:{}", row.line), item_ref);
    SrcRef::New(SrcIn {
        profile_id: Some(perm.profile.id),
        document_id: Some(source.document_id),
        import_ref: Some(import_ref),
        label: Some(format!("{SRC_LABEL_PREFIX} #{}", row.line)),
        ..SrcIn::manual(source.user_id)
    })
}

/// Apply a plan the caller recomputed and checked against the preview's fingerprint.
pub async fn commit_import(
    conn: &mut PgConnection,
    perm: &Permission,
    parsed: &ParsedCsv,
    plan: &ImportPlan,
    resolutions: &BTreeMap<usize, Resolution>,
    source: &ImportSource<'_>,
) -> Result<ImportOutcome> {
    plan.check_resolutions(resolutions)?;
    let values: HashMap<usize, &RowValues> = parsed
        .rows
        .iter()
        .filter_map(|r| r.values.as_ref().map(|v| (r.line, v)))
        .collect();
    let mut out = ImportOutcome::default();
    for row in &plan.rows {
        let value = values.get(&row.line).copied();
        match (row.action, value) {
            (Action::New, Some(RowValues::Day(day))) => {
                add_cycle_entry(
                    &mut *conn,
                    perm,
                    &entry_in(perm, day),
                    &row_src(perm, source, row),
                    "import",
                )
                .await?;
                out.days_added += 1;
            }
            (Action::New, Some(RowValues::Period(p))) => {
                add_interval(
                    &mut *conn,
                    perm,
                    &interval_in(perm, p),
                    &row_src(perm, source, row),
                    "import",
                )
                .await?;
                out.periods_added += 1;
            }
            (Action::Corroborate, Some(v)) => {
                let id = row
                    .existing_id
                    .ok_or_else(|| Error::Invalid("A linked row lost its record.".into()))?;
                let record = match v {
                    RowValues::Day(_) => CycleRecord::Entry(id),
                    RowValues::Period(_) => CycleRecord::Interval(id),
                };
                link_source(&mut *conn, perm, record, &row_src(perm, source, row)).await?;
                out.linked += 1;
            }
            (Action::Conflict, Some(v)) => match resolutions.get(&row.line) {
                None => out.unresolved += 1,
                Some(Resolution::Keep) => out.kept += 1,
                Some(Resolution::Replace) => {
                    let id = row
                        .existing_id
                        .ok_or_else(|| Error::Invalid("A replaced row lost its record.".into()))?;
                    let src = row_src(perm, source, row);
                    match v {
                        RowValues::Day(day) => {
                            correct_cycle_entry(
                                &mut *conn,
                                perm,
                                id,
                                &entry_in(perm, day),
                                None,
                                &src,
                                "import",
                                source.reason,
                            )
                            .await?;
                            out.days_replaced += 1;
                        }
                        RowValues::Period(p) => {
                            correct_interval(
                                &mut *conn,
                                perm,
                                id,
                                &interval_in(perm, p),
                                None,
                                &src,
                                "import",
                                source.reason,
                            )
                            .await?;
                            out.periods_replaced += 1;
                        }
                    }
                }
            },
            (Action::Unchanged, _) => out.unchanged += 1,
            _ => out.invalid += 1,
        }
    }
    Ok(out)
}

fn entry_in(perm: &Permission, day: &DayValues) -> CycleEntryIn {
    CycleEntryIn {
        profile_id: perm.profile.id,
        date: day.date,
        flow: day.flow.clone(),
        pain: day.pain,
        symptoms: day.symptoms.clone(),
        note: day.note.clone(),
        sensitivity: Vec::new(),
    }
}

fn interval_in(perm: &Permission, p: &ValidInterval) -> CycleIntervalIn {
    CycleIntervalIn {
        profile_id: perm.profile.id,
        start_on: p.start_on,
        end_on: p.end_on,
        start_precision: Some(p.start_precision.clone()),
        end_precision: p.end_precision.clone(),
        classification: Some(p.classification.clone()),
        sensitivity: Vec::new(),
    }
}

// =================================================================== Export ====

fn bound(date: NaiveDate, precision: &str) -> String {
    match precision {
        "month" => format!("{:04}-{:02}", date.year(), date.month()),
        "year" => format!("{:04}", date.year()),
        _ => date.format("%Y-%m-%d").to_string(),
    }
}

/// A spreadsheet reads text that starts with one of these as a formula.
fn guard(value: &str) -> String {
    if value.starts_with(['=', '+', '-', '@']) {
        format!("'{value}")
    } else {
        value.to_string()
    }
}

/// The current records in the import format: day rows by date, then period rows by start. Each row's
/// `item_id` is the stored record's ID, so importing the file again changes nothing.
pub fn write_csv(entries: &[CycleEntryRow], intervals: &[CycleIntervalRow]) -> Result<String> {
    let mut out = csv::Writer::from_writer(Vec::new());
    let io = |e: csv::Error| Error::Other(anyhow::anyhow!("cycle CSV: {e}"));
    out.write_record(CSV_COLUMNS).map_err(io)?;
    let mut days: Vec<&CycleEntryRow> = entries.iter().filter(|e| e.status == "current").collect();
    days.sort_by_key(|e| (e.entry_date, e.id));
    for e in days {
        let date = e.entry_date.format("%Y-%m-%d").to_string();
        let pain = e.pain.map(|p| p.to_string()).unwrap_or_default();
        let note = e.note.as_deref().map(guard).unwrap_or_default();
        let id = e.id.to_string();
        out.write_record([
            "day",
            date.as_str(),
            e.flow.as_deref().unwrap_or_default(),
            pain.as_str(),
            e.symptoms.join(";").as_str(),
            note.as_str(),
            "",
            "",
            "",
            id.as_str(),
        ])
        .map_err(io)?;
    }
    let mut periods: Vec<&CycleIntervalRow> = intervals.iter().filter(|i| i.status == "current").collect();
    periods.sort_by_key(|i| (i.start_on, i.id));
    for i in periods {
        let start = bound(i.start_on, &i.start_precision);
        let end = i
            .end_on
            .zip(i.end_precision.as_deref())
            .map(|(d, p)| bound(d, p))
            .unwrap_or_default();
        let id = i.id.to_string();
        out.write_record([
            "period",
            "",
            "",
            "",
            "",
            "",
            start.as_str(),
            end.as_str(),
            i.classification.as_str(),
            id.as_str(),
        ])
        .map_err(io)?;
    }
    let bytes = out
        .into_inner()
        .map_err(|e| Error::Other(anyhow::anyhow!("cycle CSV: {e}")))?;
    String::from_utf8(bytes).map_err(|e| Error::Other(e.into()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn day_and_period_rows_stay_apart_and_never_borrow_each_others_values() {
        let csv = "record,date,flow,pain,symptoms,note,start,end,date_basis,item_id,mood\n\
                   day,2024-03-02,medium,4,cramps;fatigue,Synthetic note,,,,a1,calm\n\
                   period,,heavy,7,,,2024-02-01,2024-02-05,recorded,p1,\n\
                   day,2024-03-03,light,,,,2024-03-01,,,,\n";
        let parsed = parse_csv(csv.as_bytes()).unwrap();
        assert_eq!(parsed.unknown_columns, vec!["mood".to_string()]);
        assert_eq!(parsed.rows.len(), 3);
        let day = &parsed.rows[0];
        assert_eq!(day.line, 2);
        assert_eq!(day.item_id.as_deref(), Some("a1"));
        let Some(RowValues::Day(v)) = &day.values else {
            panic!("{day:?}")
        };
        assert_eq!(v.symptoms, vec!["cramps".to_string(), "fatigue".to_string()]);
        assert_eq!(v.pain, Some(4));
        let period = &parsed.rows[1];
        assert_eq!(period.ignored, vec!["flow", "pain"]);
        let Some(RowValues::Period(p)) = &period.values else {
            panic!("{period:?}")
        };
        assert_eq!((p.start_on, p.end_on), (d("2024-02-01"), Some(d("2024-02-05"))));
        assert_eq!(p.classification, "recorded");
        assert_eq!(parsed.rows[2].ignored, vec!["start"]);
    }

    #[test]
    fn coarse_bounds_take_the_widest_days_and_an_empty_end_stays_unknown() {
        let csv = "start;end;date_basis\n2019;2019;reported\n2023-02;2023-02;\n2024-05-10;;inferred\n";
        let parsed = parse_csv(csv.as_bytes()).unwrap();
        let periods: Vec<&ValidInterval> = parsed
            .rows
            .iter()
            .map(|r| match &r.values {
                Some(RowValues::Period(p)) => p,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(periods[0].start_on, d("2019-01-01"));
        assert_eq!(periods[0].end_on, Some(d("2019-12-31")));
        assert_eq!(periods[0].start_precision, "year");
        assert_eq!(periods[1].end_on, Some(d("2023-02-28")));
        assert_eq!(periods[1].end_precision.as_deref(), Some("month"));
        assert_eq!(periods[2].end_on, None);
        assert_eq!(periods[2].end_precision, None);
        assert_eq!(periods[2].classification, "inferred");
    }

    #[test]
    fn a_bad_row_names_its_field_and_the_values_it_allows_and_stores_nothing() {
        let csv = "date,flow,pain,symptoms\n2024-03-02,gushing,11,itching\n2024-13-01,light,,\n2024-03-04,,,\n";
        let parsed = parse_csv(csv.as_bytes()).unwrap();
        let first = &parsed.rows[0];
        assert!(first.values.is_none());
        let codes: Vec<&str> = first.problems.iter().map(|p| p.code).collect();
        assert_eq!(codes, vec!["bad_flow", "bad_pain", "unknown_symptom"]);
        assert!(
            first.problems[0]
                .message
                .contains("none, spotting, light, medium, heavy")
        );
        assert_eq!(first.problems[1].field, Some("pain"));
        assert_eq!(parsed.rows[1].problems[0].code, "bad_date");
        assert_eq!(parsed.rows[2].problems[0].code, "empty_day");
    }

    #[test]
    fn whole_file_problems_are_errors() {
        assert!(parse_csv(b"").is_err());
        assert!(
            parse_csv(b"flow,pain\nlight,2\n")
                .unwrap_err()
                .to_string()
                .contains("No date or start")
        );
        assert!(parse_csv(b"date,date\n2024-01-01,2024-01-02\n").is_err());
        assert!(parse_csv(&[0xff, 0xfe, 0x00]).is_err());
        let big = format!("date,flow\n{}", "2024-01-01,light\n".repeat(CSV_MAX_ROWS + 1));
        assert!(parse_csv(big.as_bytes()).unwrap_err().to_string().contains("rows"));
    }

    #[test]
    fn a_record_column_decides_and_an_unknown_one_is_a_problem() {
        let csv = "record,date,start,flow\nperiod,2024-01-02,2024-01-01,\nvisit,2024-01-02,,light\n,2024-01-03,2024-01-03,light\n";
        let parsed = parse_csv(csv.as_bytes()).unwrap();
        assert_eq!(parsed.rows[0].record, "period");
        assert_eq!(parsed.rows[0].ignored, vec!["date"]);
        assert_eq!(parsed.rows[1].problems[0].code, "unknown_record");
        assert_eq!(parsed.rows[2].problems[0].code, "ambiguous_record");
    }

    #[test]
    fn an_export_reads_back_as_the_same_values() {
        let entry = CycleEntryRow {
            id: Uuid::new_v4(),
            profile_id: Uuid::nil(),
            entry_date: d("2024-03-02"),
            flow: Some("light".into()),
            pain: Some(2),
            symptoms: vec!["cramps".into(), "acne".into()],
            note: Some("=SUM(A1), \"quoted\"".into()),
            recorded_at: chrono::Utc::now(),
            src_id: "src_t".into(),
            accepted_by: "person".into(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            superseded_at: None,
            sensitivity: vec!["reproductive".into()],
        };
        let interval = CycleIntervalRow {
            id: Uuid::new_v4(),
            profile_id: Uuid::nil(),
            start_on: d("2023-02-01"),
            end_on: Some(d("2023-02-28")),
            start_precision: "month".into(),
            end_precision: Some("month".into()),
            classification: "reported".into(),
            recorded_at: chrono::Utc::now(),
            src_id: "src_t".into(),
            accepted_by: "import".into(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            superseded_at: None,
            sensitivity: vec!["reproductive".into()],
        };
        let mut retracted = interval.clone();
        retracted.status = "retracted".into();
        let text = write_csv(std::slice::from_ref(&entry), &[interval.clone(), retracted]).unwrap();
        assert!(text.contains("'=SUM(A1)"), "{text}");
        let parsed = parse_csv(text.as_bytes()).unwrap();
        assert_eq!(parsed.rows.len(), 2);
        let Some(RowValues::Day(day)) = &parsed.rows[0].values else {
            panic!()
        };
        assert!(day.same_as(&entry));
        assert_eq!(parsed.rows[0].item_id, Some(entry.id.to_string()));
        let Some(RowValues::Period(p)) = &parsed.rows[1].values else {
            panic!()
        };
        assert!(interval.same_values(p));
    }
}
