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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::Permission;
use crate::cycle_history::{
    CycleIntervalIn, CycleIntervalRow, CycleRecord, OVERLAP_CODE, ValidInterval, add_interval, correct_interval,
    link_source, list_intervals, lock_record, validate_interval,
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
/// How many unknown symptom IDs of one cell a problem names before it says only how many more.
pub const UNKNOWN_SYMPTOMS_SHOWN: usize = 5;

/// At most `max` characters of `text`.
fn chars(text: &str, max: usize) -> &str {
    text.char_indices().nth(max).map_or(text, |(i, _)| &text[..i])
}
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
    /// The values the row named that the field refused, when the code has a list (unknown symptom
    /// IDs, at most five), so a localized message can still show them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    /// How many more refused values the row named beyond `values`.
    #[serde(skip_serializing_if = "is_zero")]
    pub more: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

fn problem(code: &'static str, field: Option<&'static str>, message: impl Into<String>) -> Problem {
    Problem {
        code,
        field,
        message: message.into(),
        values: Vec::new(),
        more: 0,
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

/// A problem with the whole file: a stable code a page translates, the English message, and the
/// values the message names.
fn file_error(code: &'static str, msg: impl Into<String>, details: Value) -> Error {
    Error::coded(code, msg, details, false)
}

/// The lines (by where their row starts; the header is line 1) whose quoting a reader cannot take
/// at face value: a quote inside an unquoted cell, or text after a cell's closing quote. A reader
/// that tolerates them keeps or drops characters silently, so the row is flagged instead. Err
/// carries the line of a quote that never closes, which swallows the rest of the file.
fn quoting_problems(text: &str, delimiter: u8) -> std::result::Result<HashSet<usize>, usize> {
    let delimiter = char::from(delimiter);
    let mut bad = HashSet::new();
    let mut line = 1;
    let mut row_start = 1;
    let mut chars = text.chars().peekable();
    // at the start of a cell
    'cells: loop {
        match chars.peek().copied() {
            None => return Ok(bad),
            Some('"') => {
                chars.next();
                let opened = line;
                loop {
                    match chars.next() {
                        None => return Err(opened),
                        Some('"') if chars.peek() == Some(&'"') => {
                            chars.next();
                        }
                        Some('"') => break,
                        Some('\n') => line += 1,
                        Some(_) => {}
                    }
                }
                // after the closing quote only spaces may come before the cell ends
                loop {
                    match chars.next() {
                        None => return Ok(bad),
                        Some(c) if c == delimiter => continue 'cells,
                        Some('\n') => {
                            line += 1;
                            row_start = line;
                            continue 'cells;
                        }
                        Some(' ' | '\t' | '\r') => {}
                        Some(_) => {
                            bad.insert(row_start);
                        }
                    }
                }
            }
            Some(_) => loop {
                match chars.next() {
                    None => return Ok(bad),
                    Some(c) if c == delimiter => continue 'cells,
                    Some('\n') => {
                        line += 1;
                        row_start = line;
                        continue 'cells;
                    }
                    Some('"') => {
                        bad.insert(row_start);
                    }
                    Some(_) => {}
                }
            },
        }
    }
}

/// The delimiter the header line uses most, counting only separators outside quoted names.
fn guess_delimiter(first_line: &str) -> u8 {
    let mut quoted = false;
    let unquoted: String = first_line
        .chars()
        .filter(|c| {
            if *c == '"' {
                quoted = !quoted;
            }
            !quoted
        })
        .collect();
    let count = |c: char| unquoted.matches(c).count();
    [(b',', count(',')), (b';', count(';')), (b'\t', count('\t'))]
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .filter(|(_, n)| *n > 0)
        .map_or(b',', |(d, _)| d)
}

/// Text a spreadsheet would run as a formula once its guard apostrophes are gone: any run of
/// apostrophes, then `=`, `+`, `-` or `@`.
fn formula_like(value: &str) -> bool {
    value.trim_start_matches('\'').starts_with(['=', '+', '-', '@'])
}

/// Remove the guard [`guard`] (or a spreadsheet) put before formula-like text: one apostrophe.
/// A note that itself starts with an apostrophe and a formula sign was written with two, so it
/// reads back unchanged.
fn unguard(value: &str) -> &str {
    match value.strip_prefix('\'') {
        Some(rest) if formula_like(rest) => rest,
        _ => value,
    }
}

fn parse_day_date(value: &str) -> Option<NaiveDate> {
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    (date.format("%Y-%m-%d").to_string() == value).then_some(date)
}

/// `YYYY-MM-DD`, `YYYY-MM` or `YYYY`, as the bound of a period: the first day of a month or year
/// for a start, the last day for an end. Only the dates a cycle record may hold
/// ([`crate::private_records::validate_cycle_date`]).
fn parse_bound(value: &str, end: bool) -> Option<(NaiveDate, &'static str)> {
    parse_bound_any(value, end).filter(|(d, _)| crate::private_records::validate_cycle_date("bound", *d).is_ok())
}

fn parse_bound_any(value: &str, end: bool) -> Option<(NaiveDate, &'static str)> {
    if let Some(date) = parse_day_date(value) {
        return Some((date, "day"));
    }
    let bytes = value.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    // `YYYY-MM`: four digits, a dash, two digits; a sign (`2024-+2`) is no month
    if bytes.len() == 7 && bytes[4] == b'-' && digits(0..4) && digits(5..7) {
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

/// A day row. `native`: the row is in the export's own form (`record` set to `day` and a stored
/// record's ID as `item_id`), which may carry a date alone, as a daily entry may; any other row
/// needs at least one value.
fn parse_day(cells: &Cells<'_>, native: bool, problems: &mut Vec<Problem>) -> Option<DayValues> {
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
            let parsed = parse_day_date(v).filter(|d| crate::private_records::validate_cycle_date("date", *d).is_ok());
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
    // One problem for the whole cell, naming the first few unknown IDs and how many more: a cell
    // of many short unknown IDs must not grow the preview past the file it came from.
    let mut unknown: Vec<String> = Vec::new();
    let mut unknown_more = 0usize;
    for raw in cells.get("symptoms").unwrap_or_default().split([';', '|']) {
        let id = raw.trim().to_lowercase();
        if id.is_empty() {
            continue;
        }
        if !CYCLE_SYMPTOMS.contains(&id.as_str()) {
            if unknown.len() < UNKNOWN_SYMPTOMS_SHOWN {
                unknown.push(format!("{:?}", chars(&id, ITEM_ID_MAX_CHARS)));
            } else {
                unknown_more += 1;
            }
        } else if seen.insert(id.clone()) {
            symptoms.push(id);
        }
    }
    if !unknown.is_empty() {
        let more = if unknown_more == 0 {
            String::new()
        } else {
            format!(" and {unknown_more} more")
        };
        let mut p = problem(
            "unknown_symptom",
            Some("symptoms"),
            format!(
                "{}{more} {} not symptom IDs; the IDs are {}.",
                unknown.join(", "),
                if unknown.len() + unknown_more == 1 { "is" } else { "are" },
                CYCLE_SYMPTOMS.join(", ")
            ),
        );
        p.values = unknown;
        p.more = unknown_more;
        problems.push(p);
    }
    if symptoms.len() > CYCLE_MAX_SYMPTOMS {
        problems.push(problem(
            "too_many_symptoms",
            Some("symptoms"),
            format!("A day holds at most {CYCLE_MAX_SYMPTOMS} symptoms."),
        ));
    }
    let note = cells
        .get("note")
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| unguard(n).to_string());
    if let Some(n) = &note
        && (n.contains('\0') || n.chars().count() > CYCLE_NOTE_MAX_CHARS)
    {
        problems.push(problem(
            "bad_note",
            Some("note"),
            format!("note must be at most {CYCLE_NOTE_MAX_CHARS} characters of text."),
        ));
    }
    if !native && flow.is_none() && pain.is_none() && symptoms.is_empty() && note.is_none() && problems.is_empty() {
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
        return Err(file_error("csv_empty", "The file is empty.", json!({})));
    }
    if bytes.len() > CSV_MAX_BYTES {
        return Err(file_error(
            "csv_too_large",
            format!(
                "The file is larger than {} KB; split it into smaller files.",
                CSV_MAX_BYTES / 1024
            ),
            json!({ "max_kb": CSV_MAX_BYTES / 1024 }),
        ));
    }
    let sha256 = hex::encode(Sha256::digest(bytes));
    let text =
        std::str::from_utf8(bytes).map_err(|_| file_error("csv_not_utf8", "The file is not UTF-8 text.", json!({})))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.contains('\0') {
        return Err(file_error("csv_not_text", "The file is not a text CSV.", json!({})));
    }
    // Inspect physical lines with one convention, but let the CSV reader see the original
    // bytes so quoted notes (and the hash of the file) retain their exact line endings.
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let first_line = normalized.lines().next().unwrap_or_default();
    let delimiter = guess_delimiter(first_line);
    let bad_quotes = quoting_problems(&normalized, delimiter).map_err(|line| {
        file_error(
            "csv_unclosed_quote",
            format!("The quote opened on line {line} never closes."),
            json!({ "line": line }),
        )
    })?;
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());
    let header: Vec<String> = reader
        .headers()
        .map_err(|_| file_error("csv_no_header", "The first line must name the columns.", json!({})))?
        .iter()
        .map(|h| h.trim().to_lowercase())
        .collect();
    if bad_quotes.contains(&1) {
        return Err(file_error(
            "csv_no_header",
            "The first line must name the columns.",
            json!({}),
        ));
    }
    let mut seen = HashSet::new();
    for name in header.iter().filter(|h| !h.is_empty()) {
        if !seen.insert(name.as_str()) {
            return Err(file_error(
                "csv_duplicate_column",
                format!("The column {name:?} appears twice."),
                json!({ "column": name }),
            ));
        }
    }
    if !header.iter().any(|h| h == "date" || h == "start") {
        return Err(file_error(
            "csv_no_date_column",
            format!("No date or start column. The columns are {}.", CSV_COLUMNS.join(", ")),
            json!({ "columns": CSV_COLUMNS }),
        ));
    }
    let unknown_columns: Vec<String> = header
        .iter()
        .filter(|h| !h.is_empty() && !CSV_COLUMNS.contains(&h.as_str()))
        .cloned()
        .collect();
    let mut rows = Vec::new();
    // csv counts only LF. Count lone CRs too, and skip empty physical lines before a record.
    let mut line = 1;
    let mut offset = 0;
    for record in reader.records() {
        let record = record.map_err(|e| {
            file_error(
                "csv_unreadable",
                format!("The file is not valid CSV: {e}."),
                json!({ "line": e.position().map(|p| p.line()) }),
            )
        })?;
        if record.iter().all(str::is_empty) {
            continue;
        }
        if rows.len() == CSV_MAX_ROWS {
            return Err(file_error(
                "csv_too_many_rows",
                format!("The file has more than {CSV_MAX_ROWS} rows; split it into smaller files."),
                json!({ "max_rows": CSV_MAX_ROWS }),
            ));
        }
        let start = record.position().map_or(offset, |p| p.byte() as usize);
        let start = text.len() - text[start..].trim_start_matches(['\r', '\n']).len();
        for i in offset..start {
            let b = text.as_bytes()[i];
            if b == b'\n' || (b == b'\r' && text.as_bytes().get(i + 1) != Some(&b'\n')) {
                line += 1;
            }
        }
        offset = start;
        let by_name: HashMap<&str, String> = header
            .iter()
            .zip(record.iter())
            .filter(|(h, _)| CSV_COLUMNS.contains(&h.as_str()))
            .map(|(h, v)| (h.as_str(), v.to_string()))
            .collect();
        let mut row = parse_row(line, &Cells { by_name });
        // A header may leave out whole columns, but a row may not carry more cells than the header
        // names: the extra text (often a comma in a note) would be dropped without a word.
        let extra = record.iter().skip(header.len()).filter(|v| !v.is_empty()).count();
        if extra > 0 {
            row.problems.push(problem(
                "extra_cells",
                None,
                format!(
                    "This row has {extra} more cell(s) than the header names; quote a value that holds the delimiter."
                ),
            ));
        }
        if bad_quotes.contains(&line) {
            row.problems.push(problem(
                "bad_quotes",
                None,
                "A quote in this row is misplaced; put the whole cell in quotes and double any quote inside it.",
            ));
        }
        if !row.problems.is_empty() {
            row.values = None;
        }
        rows.push(row);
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
        "day" => {
            let native = cells.get("record").is_some_and(|r| r.eq_ignore_ascii_case("day"))
                && item_id.as_deref().is_some_and(|i| i.parse::<Uuid>().is_ok());
            parse_day(cells, native, &mut problems).map(RowValues::Day)
        }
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
    /// The stored record of a row with one comparison target.
    #[serde(skip)]
    pub existing_id: Option<Uuid>,
    /// Every visible stored record the row was compared with, `existing_id` included: a period that
    /// overlaps several stored periods names them all, though it has no single target. The read
    /// audits of the preview and the confirmation name these ([`ImportPlan::compared_ids`]).
    #[serde(skip)]
    pub compared: Vec<Uuid>,
    /// Stored records hidden from this caller that the row was compared with; hashed into the
    /// fingerprint and counted in the audit's `withheld` field, never named in `compared_ids()`.
    #[serde(skip)]
    pub hidden_compared: Vec<Uuid>,
    /// Other lines that would write to the same stored record (the first few); only one may
    /// replace it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub same_record: Vec<usize>,
    #[serde(skip_serializing_if = "is_zero")]
    pub same_record_more: usize,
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

impl ImportPlan {
    /// Every visible stored record the plan compared a row with, once each and sorted: what a
    /// preview or a confirmation of this file read, for its audit row. Hidden records are excluded.
    pub fn compared_ids(&self) -> Vec<String> {
        let ids: BTreeSet<Uuid> = self.rows.iter().flat_map(|r| r.compared.iter().copied()).collect();
        ids.iter().map(Uuid::to_string).collect()
    }

    /// Number of distinct stored records hidden from this caller that the plan compared a row with,
    /// for the audit row's `withheld` count without disclosing their IDs.
    pub fn hidden_compared_count(&self) -> usize {
        let ids: BTreeSet<Uuid> = self
            .rows
            .iter()
            .flat_map(|r| r.hidden_compared.iter().copied())
            .collect();
        ids.len()
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemRecord {
    Current(Uuid),
    Retracted,
    Unknown,
}

/// Where the current records came from: the file hashes and item references of the sources of
/// every version in their chain (a correction keeps the item it corrects) and of their live links.
/// A retracted or moved file no longer counts.
#[derive(Debug, Default)]
struct Origins {
    /// Native export IDs identify any version, even after its file was withdrawn.
    versions: HashMap<(&'static str, Uuid), ItemRecord>,
    items: HashMap<Uuid, HashSet<String>>,
    /// `(record kind, item)` to the current records that item brought.
    by_item: HashMap<(&'static str, String), Vec<Uuid>>,
    /// `(record kind, file sha256, line)` to the current records a row without an item brought:
    /// the same file read again names its rows by line.
    by_line: HashMap<(&'static str, String, usize), Vec<Uuid>>,
}

impl Origins {
    fn already_from(
        &self,
        id: Uuid,
        kind: &'static str,
        sha256: &str,
        line: usize,
        item: Option<&str>,
        record: ItemRecord,
    ) -> bool {
        if record == ItemRecord::Current(id) {
            return true;
        }
        match item {
            Some(item) => self
                .items
                .get(&id)
                .is_some_and(|i| i.contains(&item_ref(&canonical_item_key(item)))),
            None => self
                .by_line
                .get(&(kind, sha256.to_string(), line))
                .is_some_and(|ids| ids.contains(&id)),
        }
    }

    /// A native version takes precedence over a tracker item with the same text.
    fn record_of(&self, kind: &'static str, item: &str) -> ItemRecord {
        if let Ok(id) = item.parse::<Uuid>()
            && let Some(record) = self.versions.get(&(kind, id))
        {
            return *record;
        }
        match self.by_item.get(&(kind, canonical_item_key(item))).map(Vec::as_slice) {
            Some([one]) => ItemRecord::Current(*one),
            _ => ItemRecord::Unknown,
        }
    }

    /// The current record that line `line` of this same file brought, for a row without an item:
    /// a day moved since then is still that row's record, not a free date to add a second day on.
    fn record_of_line(&self, kind: &'static str, sha256: &str, line: usize) -> ItemRecord {
        match self.by_line.get(&(kind, sha256.to_string(), line)).map(Vec::as_slice) {
            Some([one]) => ItemRecord::Current(*one),
            _ => ItemRecord::Unknown,
        }
    }
}

/// Canonical key for a CSV `item_id`: recognized UUIDs fold to their canonical lowercase spelling,
/// while opaque tracker IDs preserve exact-string matching.
fn canonical_item_key(item: &str) -> String {
    match item.parse::<Uuid>() {
        Ok(id) => id.to_string(),
        Err(_) => item.to_string(),
    }
}

fn item_ref(item: &str) -> String {
    format!("item:{item}")
}

async fn origins(conn: &mut PgConnection, profile_id: Uuid) -> Result<Origins> {
    let mut out = Origins::default();
    for (kind, table, column) in [
        ("day", "cycle_entry", "entry_id"),
        ("period", "cycle_interval", "interval_id"),
    ] {
        let sql = format!(
            "with recursive chain(id, root) as ( \
               select id, case when status = 'current' then id end from {table} \
                where profile_id = $1 and status in ('current', 'retracted') \
               union all \
               select t.supersedes, c.root from {table} t join chain c on t.id = c.id \
                where t.profile_id = $1 and t.supersedes is not null \
             ), srcs(root, src_id) as ( \
               select c.root, t.src_id from chain c join {table} t on t.id = c.id where c.root is not null \
               union select c.root, l.src_id from chain c join cycle_source_link l on l.{column} = c.id \
                where c.root is not null and {live} \
             ) \
             select root, id, null::text, null::text from chain \
             union all \
             select s.root, null, encode(d.blob_sha256, 'hex'), src.import_ref from srcs s join src on src.id = s.src_id \
             left join document d on d.id = src.document_id \
             where d.id is null or (d.status = 'active' and d.profile_id = $1)",
            live = crate::cycle_history::live_link_sql("l"),
        );
        type OriginRow = (Option<Uuid>, Option<Uuid>, Option<String>, Option<String>);
        let rows: Vec<OriginRow> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
        for (root, version, sha, import_ref) in rows {
            if let Some(version) = version {
                out.versions
                    .insert((kind, version), root.map_or(ItemRecord::Retracted, ItemRecord::Current));
                continue;
            }
            let Some(root) = root else { continue };
            if let (Some(sha), Some(line)) = (
                &sha,
                import_ref
                    .as_deref()
                    .and_then(|r| r.strip_prefix("line:"))
                    .and_then(|l| l.parse::<usize>().ok()),
            ) {
                let ids = out.by_line.entry((kind, sha.clone(), line)).or_default();
                if !ids.contains(&root) {
                    ids.push(root);
                }
            }
            if let Some(r) = import_ref {
                if let Some(item) = r.strip_prefix("item:") {
                    let key = canonical_item_key(item);
                    let ids = out.by_item.entry((kind, key.clone())).or_default();
                    if !ids.contains(&root) {
                        ids.push(root);
                    }
                    out.items.entry(root).or_default().insert(item_ref(&key));
                } else {
                    out.items.entry(root).or_default().insert(r);
                }
            }
        }
    }
    Ok(out)
}

/// How many other lines a row's problem or `same_record` names before it says only how many more.
pub const LINES_SHOWN: usize = 5;

/// Other lines of the file a row clashes with: the first [`LINES_SHOWN`] and how many more.
#[derive(Debug, Default)]
struct Lines {
    shown: Vec<usize>,
    more: usize,
}

impl Lines {
    fn push(&mut self, line: usize) {
        if self.shown.len() < LINES_SHOWN {
            self.shown.push(line);
        } else {
            self.more += 1;
        }
    }

    fn text(&self) -> String {
        let shown: Vec<String> = self.shown.iter().map(usize::to_string).collect();
        if self.more == 0 {
            shown.join(", ")
        } else {
            format!("{} and {} more", shown.join(", "), self.more)
        }
    }
}

/// Compare every row with the stored records of the profile. The fingerprint covers the profile,
/// the file and every stored record a row touches, so a confirmation on another profile, another
/// file or changed records is refused.
pub async fn plan_import(conn: &mut PgConnection, perm: &Permission, parsed: &ParsedCsv) -> Result<ImportPlan> {
    plan_import_gated(conn, perm, parsed, &HashSet::new()).await
}

/// Like [`plan_import`], but any stored record whose id is in `hidden_records` is refused with a
/// generic conflict and no stored id, dates, or values.
pub async fn plan_import_gated(
    conn: &mut PgConnection,
    perm: &Permission,
    parsed: &ParsedCsv,
    hidden_records: &HashSet<Uuid>,
) -> Result<ImportPlan> {
    let entries = list_cycle_entries(&mut *conn, perm, &CycleListFilter::default()).await?;
    let intervals = list_intervals(&mut *conn, perm, &CycleListFilter::default()).await?;
    let origins = origins(&mut *conn, perm.profile.id).await?;
    let by_date: HashMap<NaiveDate, &CycleEntryRow> = entries.iter().map(|e| (e.entry_date, e)).collect();
    let entry_by_id: HashMap<Uuid, &CycleEntryRow> = entries.iter().map(|e| (e.id, e)).collect();
    let interval_by_id: HashMap<Uuid, &CycleIntervalRow> = intervals.iter().map(|i| (i.id, i)).collect();

    // Rows of this file that cannot both land: the same date twice, or two periods that share a day.
    let mut clashes: BTreeMap<usize, Lines> = BTreeMap::new();
    let mut first_by_date: HashMap<NaiveDate, usize> = HashMap::new();
    let mut periods: Vec<(usize, NaiveDate, NaiveDate)> = Vec::new();
    // One item, one record of each kind: two rows that name the same item would both land as new
    // records, and the item would no longer say which record it is.
    let mut item_clashes: BTreeMap<usize, Lines> = BTreeMap::new();
    let mut first_by_item: HashMap<(&str, String), usize> = HashMap::new();
    for row in parsed.rows.iter().filter(|r| r.values.is_some()) {
        let Some(item) = row.item_id.as_deref() else { continue };
        let key = (row.record, canonical_item_key(item));
        if let Some(other) = first_by_item.get(&key) {
            item_clashes.entry(row.line).or_default().push(*other);
            item_clashes.entry(*other).or_default().push(row.line);
        } else {
            first_by_item.insert(key, row.line);
        }
    }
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
                let end = p.last_known_day();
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
    digest.update(format!("profile:{}|", perm.profile.id));
    digest.update(parsed.sha256.as_bytes());
    let mut rows = Vec::with_capacity(parsed.rows.len());
    for row in &parsed.rows {
        let mut problems = row.problems.clone();
        if let Some(others) = clashes.get(&row.line) {
            let (code, field, what) = match row.record {
                "day" => ("duplicate_date", Some("date"), "the same date as line"),
                _ => ("overlap_in_file", Some("start"), "a period that overlaps line"),
            };
            problems.push(problem(code, field, format!("This row has {what} {}.", others.text())));
        }
        if let Some(others) = item_clashes.get(&row.line) {
            problems.push(problem(
                "duplicate_item_id",
                Some("item_id"),
                format!("This row has the same item_id as line {}.", others.text()),
            ));
        }
        let item = row.item_id.as_deref().map_or_else(
            || origins.record_of_line(row.record, &parsed.sha256, row.line),
            |i| origins.record_of(row.record, i),
        );
        if item == ItemRecord::Retracted {
            problems.push(problem(
                "item_retracted",
                Some("item_id"),
                "This record was retracted. An older export cannot add it back.",
            ));
        }
        let compare = |stored_id: Uuid, same: bool, json: Value| {
            let action = if !same {
                Action::Conflict
            } else if origins.already_from(
                stored_id,
                row.record,
                &parsed.sha256,
                row.line,
                row.item_id.as_deref(),
                item,
            ) {
                Action::Unchanged
            } else {
                Action::Corroborate
            };
            (action, Some(json), Some(stored_id))
        };
        // The stored periods a period row was compared with: the plan the person saw depends on
        // them, so the fingerprint does too, even where they leave the row invalid.
        let mut compared: Vec<Uuid> = Vec::new();
        let (action, existing, existing_id) = match (&row.values, problems.is_empty()) {
            (Some(RowValues::Day(day)), true) => {
                // The item names the record first: a tracker that moved an item to another date
                // corrects that record, it does not add a second one.
                let by_item = match item {
                    ItemRecord::Current(id) => Some(*entry_by_id.get(&id).ok_or_else(stale_preview)?),
                    _ => None,
                };
                match (by_item, by_date.get(&day.date).copied()) {
                    (Some(item), Some(other))
                        if hidden_records.contains(&item.id) || hidden_records.contains(&other.id) =>
                    {
                        compared.push(item.id);
                        if other.id != item.id {
                            compared.push(other.id);
                        }
                        compared.sort();
                        problems.push(problem(
                            "stored_conflict",
                            Some("date"),
                            "This row conflicts with a stored record.",
                        ));
                        (Action::Invalid, None, None)
                    }
                    (Some(stored), None) | (None, Some(stored)) if hidden_records.contains(&stored.id) => {
                        compared.push(stored.id);
                        problems.push(problem(
                            "stored_conflict",
                            Some("date"),
                            "This row conflicts with a stored record.",
                        ));
                        (Action::Invalid, None, None)
                    }
                    (Some(item), Some(other)) if other.id != item.id => {
                        compared.push(other.id);
                        problems.push(problem(
                            "item_date_taken",
                            Some("date"),
                            format!(
                                "This item is stored on {}; its new date {} already has another day. Correct that day first.",
                                item.entry_date, day.date
                            ),
                        ));
                        // The preview shows the item's stored day, so its audit names it; an invalid
                        // row writes nothing, whatever record it names.
                        (Action::Invalid, Some(entry_json(item)), Some(item.id))
                    }
                    (Some(stored), _) | (None, Some(stored)) => {
                        compare(stored.id, day.same_as(stored), entry_json(stored))
                    }
                    (None, None) => (Action::New, None, None),
                }
            }
            (Some(RowValues::Period(p)), true) => {
                let by_item = match item {
                    ItemRecord::Current(id) => Some(*interval_by_id.get(&id).ok_or_else(stale_preview)?),
                    _ => None,
                };
                let overlapping: Vec<&CycleIntervalRow> = intervals
                    .iter()
                    .filter(|i| i.start_on <= p.last_known_day() && i.last_known_day() >= p.start_on)
                    .filter(|i| by_item.is_none_or(|item| item.id != i.id))
                    .collect();
                compared = overlapping.iter().map(|i| i.id).chain(by_item.map(|i| i.id)).collect();
                compared.sort();
                if compared.iter().any(|id| hidden_records.contains(id)) {
                    problems.push(problem(
                        "period_overlap",
                        Some("start"),
                        "This period overlaps a stored period.",
                    ));
                    (Action::Invalid, None, None)
                } else {
                    let single = match (by_item, overlapping.as_slice()) {
                        (Some(stored), []) => Some(stored),
                        (None, [stored]) => Some(*stored),
                        _ => None,
                    };
                    match (single, by_item, overlapping.as_slice()) {
                        (Some(stored), _, _) => compare(stored.id, stored.same_values(p), interval_json(stored)),
                        (None, None, []) => (Action::New, None, None),
                        (None, _, many) => {
                            problems.push(problem(
                                "overlaps_many",
                                Some("start"),
                                format!(
                                    "This period overlaps {} stored periods; correct those first.",
                                    many.len() + usize::from(by_item.is_some())
                                ),
                            ));
                            (Action::Invalid, None, None)
                        }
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
        for id in &compared {
            digest.update(format!(",{id}"));
        }
        let (mut hidden_compared, mut visible_compared): (Vec<Uuid>, Vec<Uuid>) =
            compared.into_iter().partition(|id| hidden_records.contains(id));
        visible_compared.extend(existing_id);
        visible_compared.sort();
        visible_compared.dedup();
        hidden_compared.sort();
        hidden_compared.dedup();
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
            // what the read audits name: visible records the row names or overlaps (hidden records
            // stay out of compared_ids and are counted only in hidden_compared)
            compared: visible_compared,
            hidden_compared,
            same_record: Vec::new(),
            same_record_more: 0,
            problems,
            ignored: row.ignored.clone(),
        });
    }
    // Rows that would write to the same stored record: only one of them may replace it.
    let mut by_record: HashMap<Uuid, Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        if let (Some(id), Action::Corroborate | Action::Conflict) = (r.existing_id, r.action) {
            by_record.entry(id).or_default().push(i);
        }
    }
    for group in by_record.values().filter(|g| g.len() > 1) {
        for &i in group {
            let mut lines = Lines::default();
            for &j in group.iter().filter(|j| **j != i) {
                lines.push(rows[j].line);
            }
            rows[i].same_record = lines.shown;
            rows[i].same_record_more = lines.more;
        }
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

    /// Every choice names a conflict of this plan, and a stored record gets at most one writer: a
    /// row that replaces it may not share it with another row that replaces it or links to it.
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
        let mut writers: HashMap<Uuid, Vec<usize>> = HashMap::new();
        for r in &self.rows {
            let writes = match r.action {
                Action::Corroborate => true,
                Action::Conflict => resolutions.get(&r.line) == Some(&Resolution::Replace),
                _ => false,
            };
            if writes && let Some(id) = r.existing_id {
                writers.entry(id).or_default().push(r.line);
            }
        }
        let replaced: HashSet<usize> = resolutions
            .iter()
            .filter(|(_, r)| **r == Resolution::Replace)
            .map(|(l, _)| *l)
            .collect();
        if let Some(lines) = writers
            .values()
            .filter(|lines| lines.len() > 1 && lines.iter().any(|l| replaced.contains(l)))
            .min()
        {
            return Err(Error::coded(
                ONE_REPLACEMENT_CODE,
                format!(
                    "Lines {} would all change the same stored record; replace it from one line and keep it on the others.",
                    lines.iter().map(usize::to_string).collect::<Vec<_>>().join(", ")
                ),
                json!({ "lines": lines }),
                false,
            ));
        }
        Ok(())
    }
}

/// The code of a confirmation whose preview no longer matches the file or the stored records.
pub const STALE_CODE: &str = "stale_preview";
/// The code of a confirmation that would change one stored record from two lines.
pub const ONE_REPLACEMENT_CODE: &str = "one_replacement";

/// The file or the stored records changed since the preview.
pub fn stale_preview() -> Error {
    Error::coded(
        STALE_CODE,
        "The file or the stored records changed since the preview; preview it again.",
        json!({}),
        true,
    )
}

/// Who imports and the stored original every imported row cites.
pub struct ImportSource<'a> {
    pub user_id: Option<Uuid>,
    pub document_id: Uuid,
    /// The reason a replaced record's version history shows.
    pub reason: &'a str,
}

fn row_import_ref(row: &PlannedRow) -> String {
    row.item_id
        .as_deref()
        .map_or_else(|| format!("line:{}", row.line), item_ref)
}

fn row_label(row: &PlannedRow) -> String {
    format!("{SRC_LABEL_PREFIX} #{}", row.line)
}

fn row_src(perm: &Permission, source: &ImportSource<'_>, row: &PlannedRow) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(perm.profile.id),
        document_id: Some(source.document_id),
        import_ref: Some(row_import_ref(row)),
        label: Some(row_label(row)),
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
    crate::cycle_history::claim_write_xid(&mut *conn, perm.profile.id).await?;
    // Every stored version the plan links to or replaces stays as planned until the import commits:
    // lock it and check it is still the current version. A correction that committed after the plan
    // read it makes the preview stale; one that starts now waits for this import.
    let mut planned: Vec<CycleRecord> = plan
        .rows
        .iter()
        .filter(|r| match r.action {
            Action::Corroborate => true,
            Action::Conflict => resolutions.get(&r.line) == Some(&Resolution::Replace),
            _ => false,
        })
        .filter_map(|r| {
            r.existing_id.map(|id| match r.record {
                "day" => CycleRecord::Entry(id),
                _ => CycleRecord::Interval(id),
            })
        })
        .collect();
    planned.sort_by_key(|r| match r {
        CycleRecord::Entry(id) => (0, *id),
        CycleRecord::Interval(id) => (1, *id),
    });
    for record in planned {
        if lock_record(&mut *conn, perm.profile.id, record).await?.as_deref() != Some("current") {
            return Err(stale_preview());
        }
    }
    if plan.rows.len() != parsed.rows.len() {
        return Err(stale_preview());
    }
    let mut out = ImportOutcome::default();
    for (row, parsed_row) in plan.rows.iter().zip(&parsed.rows) {
        if row.line != parsed_row.line {
            return Err(stale_preview());
        }
        match (row.action, parsed_row.values.as_ref()) {
            (Action::New, Some(RowValues::Day(day))) => {
                add_cycle_entry(
                    &mut *conn,
                    perm,
                    &entry_in(perm, day),
                    &row_src(perm, source, row),
                    "import",
                )
                .await
                .map_err(stale_if_taken)?;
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
                .await
                .map_err(stale_if_taken)?;
                out.periods_added += 1;
            }
            (Action::Corroborate, Some(v)) => {
                let id = row
                    .existing_id
                    .ok_or_else(|| Error::Invalid("A linked row lost its record.".into()))?;
                let (record, col) = match v {
                    RowValues::Day(_) => (CycleRecord::Entry(id), "entry_id"),
                    RowValues::Period(_) => (CycleRecord::Interval(id), "interval_id"),
                };
                // Restoring a retracted document makes its earlier link live again: reuse that
                // source and link rather than creating a duplicate for the same file and CSV row.
                let existing_src: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                    "select l.src_id from cycle_source_link l join src s on s.id = l.src_id \
                     where l.profile_id = $1 and l.{col} = $2 and s.document_id = $3 \
                       and s.import_ref = $4 \
                     order by l.linked_at, l.id limit 1"
                )))
                .bind(perm.profile.id)
                .bind(id)
                .bind(source.document_id)
                .bind(row_import_ref(row))
                .fetch_optional(&mut *conn)
                .await?;
                let src = match existing_src {
                    Some(src_id) => SrcRef::Id(src_id),
                    None => row_src(perm, source, row),
                };
                link_source(&mut *conn, perm, record, &src).await?;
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
                            .await
                            .map_err(stale_if_taken)?;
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
                            .await
                            .map_err(stale_if_taken)?;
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

/// A row the plan found free (no day on its date, no period on its days) that is taken now: a
/// writer outside the import added a record after the plan read. A replacement reaches here only
/// after its stored version was locked and found current, so its only lifecycle refusal is the same
/// taken date.
fn stale_if_taken(e: Error) -> Error {
    match e {
        Error::Lifecycle(_) => stale_preview(),
        e if e.coded_code() == Some(OVERLAP_CODE) => stale_preview(),
        e => e,
    }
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

/// A spreadsheet reads text that starts with `=`, `+`, `-` or `@` as a formula; one apostrophe in
/// front makes it text. Text that already starts with apostrophes before such a sign gets one more,
/// so [`unguard`] gives back exactly what was stored.
fn guard(value: &str) -> String {
    if formula_like(value) {
        format!("'{value}")
    } else {
        value.to_string()
    }
}

/// The current records in the import format: day rows by date, then period rows by start. Each row's
/// `item_id` is the stored record's ID, so importing the file again changes nothing. A history the
/// importer could not read as one file ([`CSV_MAX_ROWS`] rows, [`CSV_MAX_BYTES`] bytes) is split into
/// parts that each fit, every part with its own header; the rows keep their order across parts.
pub fn write_csv_parts(entries: &[CycleEntryRow], intervals: &[CycleIntervalRow]) -> Result<Vec<String>> {
    write_parts(entries, intervals, CSV_MAX_ROWS, CSV_MAX_BYTES)
}

/// One CSV line. The writer works in memory, so a failure is an I/O fault of the server: a typed
/// [`Error::Io`] that keeps the writer's own error as its source.
fn csv_line(cells: &[&str]) -> Result<String> {
    let mut out = csv::Writer::from_writer(Vec::new());
    out.write_record(cells).map_err(std::io::Error::from)?;
    let bytes = out.into_inner().map_err(|e| e.into_error())?;
    String::from_utf8(bytes).map_err(|e| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
}

fn write_parts(
    entries: &[CycleEntryRow],
    intervals: &[CycleIntervalRow],
    max_rows: usize,
    max_bytes: usize,
) -> Result<Vec<String>> {
    let header = csv_line(&CSV_COLUMNS)?;
    let mut lines = Vec::new();
    let mut days: Vec<&CycleEntryRow> = entries.iter().filter(|e| e.status == "current").collect();
    days.sort_by_key(|e| (e.entry_date, e.id));
    for e in days {
        let date = e.entry_date.format("%Y-%m-%d").to_string();
        let pain = e.pain.map(|p| p.to_string()).unwrap_or_default();
        let note = e.note.as_deref().map(guard).unwrap_or_default();
        let id = e.id.to_string();
        lines.push(csv_line(&[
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
        ])?);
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
        lines.push(csv_line(&[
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
        ])?);
    }
    let mut parts = vec![header.clone()];
    let mut rows_in_part = 0;
    for line in lines {
        let last = parts.len() - 1;
        if rows_in_part == max_rows || parts[last].len() + line.len() > max_bytes {
            parts.push(header.clone());
            rows_in_part = 0;
        }
        let last = parts.len() - 1;
        parts[last].push_str(&line);
        rows_in_part += 1;
    }
    Ok(parts)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_month_bound_is_four_digits_a_dash_and_two_digits() {
        let feb = NaiveDate::from_ymd_opt(2024, 2, 1).unwrap();
        assert_eq!(parse_bound("2024-02", false), Some((feb, "month")));
        for bad in ["2024-+2", "+024-02", "2024- 2", "２０24-2"] {
            assert_eq!(parse_bound(bad, false), None, "{bad}");
        }
    }

    #[test]
    fn mixed_line_endings_keep_quoted_breaks_and_count_blank_lines() {
        let bytes = b"date;note\r\n\r2024-03-02;\"first\rsecond\r\nthird\"\r2024-03-03;last\n";
        let parsed = parse_csv(bytes).unwrap();
        assert_eq!(parsed.rows[0].line, 3);
        assert_eq!(parsed.rows[1].line, 6);
        let Some(RowValues::Day(day)) = &parsed.rows[0].values else {
            panic!("expected day")
        };
        assert_eq!(day.note.as_deref(), Some("first\rsecond\r\nthird"));
        assert_eq!(parsed.sha256, hex::encode(Sha256::digest(bytes)));
    }

    #[test]
    fn csv_review_day_parser_normalizes_unicode_spacing_before_comparison() {
        for (raw, expected) in [("\u{2003}tired\u{a0}", Some("tired")), ("\u{a0}", None)] {
            let cells = Cells {
                by_name: HashMap::from([
                    ("date", "2024-03-02".into()),
                    ("flow", "light".into()),
                    ("note", raw.into()),
                ]),
            };
            let day = parse_day(&cells, false, &mut Vec::new()).unwrap();
            assert_eq!(day.note.as_deref(), expected);
        }
    }

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn cr3_a_cell_of_unknown_symptoms_gives_one_bounded_problem() {
        let ids: Vec<String> = (0..1_000).map(|i| format!("x{i}")).collect();
        let csv = format!("date,symptoms\n2024-03-02,{}\n", ids.join(";"));
        let parsed = parse_csv(csv.as_bytes()).unwrap();
        let problems = &parsed.rows[0].problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].code, "unknown_symptom");
        assert!(
            problems[0].message.starts_with("\"x0\", \"x1\""),
            "{}",
            problems[0].message
        );
        assert!(problems[0].message.contains("and 995 more"), "{}", problems[0].message);
        assert!(parsed.rows[0].values.is_none());
        assert!(problems[0].message.len() < 1_000, "{}", problems[0].message.len());
        // The IDs travel apart from the English message, so the localized preview can name them.
        assert_eq!(
            problems[0].values,
            vec!["\"x0\"", "\"x1\"", "\"x2\"", "\"x3\"", "\"x4\""]
        );
        assert_eq!(problems[0].more, 995);
        let json = serde_json::to_value(&problems[0]).unwrap();
        assert_eq!(json["values"].as_array().map(Vec::len), Some(5));
        assert_eq!(json["more"], 995);
    }

    #[test]
    fn cr3_separators_inside_a_quoted_column_name_do_not_choose_the_delimiter() {
        let parsed = parse_csv(b"date;note;\"tag,a,b,c\"\n2024-03-02;Synthetic;x\n").unwrap();
        assert_eq!(parsed.unknown_columns, vec!["tag,a,b,c".to_string()]);
        let Some(RowValues::Day(day)) = &parsed.rows[0].values else {
            panic!("{:?}", parsed.rows[0])
        };
        assert_eq!(day.note.as_deref(), Some("Synthetic"));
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
        let parts = write_csv_parts(std::slice::from_ref(&entry), &[interval.clone(), retracted]).unwrap();
        assert_eq!(parts.len(), 1);
        let text = &parts[0];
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

    #[test]
    fn the_formula_guard_reads_back_exactly_for_every_prefix_and_apostrophe() {
        for value in [
            "=SUM(A1)", "+1", "-2", "@cmd", "'=quoted", "''+two", "'plain", "plain", "'", "''", "a=b",
        ] {
            let guarded = guard(value);
            assert!(!guarded.starts_with(['=', '+', '-', '@']), "{value:?} -> {guarded:?}");
            assert_eq!(unguard(&guarded), value, "{value:?} -> {guarded:?}");
        }
        // a spreadsheet's own guard on a file from elsewhere is removed
        assert_eq!(unguard("'=SUM(A1)"), "=SUM(A1)");
    }

    fn day(n: u64, note: Option<String>) -> CycleEntryRow {
        CycleEntryRow {
            id: Uuid::new_v4(),
            profile_id: Uuid::nil(),
            entry_date: d("2000-01-01") + chrono::Days::new(n),
            flow: Some("light".into()),
            pain: None,
            symptoms: Vec::new(),
            note,
            recorded_at: chrono::Utc::now(),
            src_id: "src_t".into(),
            accepted_by: "person".into(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            superseded_at: None,
            sensitivity: vec!["reproductive".into()],
        }
    }

    #[test]
    fn an_export_splits_into_parts_within_the_row_and_byte_limits() {
        let days: Vec<CycleEntryRow> = (0..7).map(|n| day(n, None)).collect();
        let parts = write_parts(&days, &[], 3, CSV_MAX_BYTES).unwrap();
        assert_eq!(parts.len(), 3);
        let rows: Vec<usize> = parts
            .iter()
            .map(|p| parse_csv(p.as_bytes()).unwrap().rows.len())
            .collect();
        assert_eq!(rows, vec![3, 3, 1]);
        // by bytes: long notes, each part within the limit and readable on its own
        let long: Vec<CycleEntryRow> = (0..400)
            .map(|n| day(n, Some("x".repeat(CYCLE_NOTE_MAX_CHARS))))
            .collect();
        let parts = write_csv_parts(&long, &[]).unwrap();
        assert!(parts.len() >= 2);
        let mut total = 0;
        for part in &parts {
            assert!(part.len() <= CSV_MAX_BYTES, "{}", part.len());
            let parsed = parse_csv(part.as_bytes()).unwrap();
            assert!(parsed.rows.iter().all(|r| r.problems.is_empty()));
            total += parsed.rows.len();
        }
        assert_eq!(total, 400);
    }

    #[test]
    fn quoting_problems_name_their_rows_and_an_unclosed_quote_names_its_line() {
        let text = "date,note\n2024-01-01,\"ok, quoted\"\n2024-01-02,\"ok\" tail\n2024-01-03,a \"b\" c\n2024-01-04,\"two\nlines\"\n2024-01-05,fine\n";
        let bad = quoting_problems(text, b',').unwrap();
        assert_eq!(bad, HashSet::from([3, 4]));
        assert_eq!(
            quoting_problems("date,note\n2024-01-01,ok\n2024-01-02,\"open\n", b','),
            Err(3)
        );
        let parsed = parse_csv(text.as_bytes()).unwrap();
        let lines: Vec<(usize, Vec<&str>)> = parsed
            .rows
            .iter()
            .map(|r| (r.line, r.problems.iter().map(|p| p.code).collect()))
            .collect();
        assert_eq!(
            lines,
            vec![
                (2, vec![]),
                (3, vec!["bad_quotes"]),
                (4, vec!["bad_quotes"]),
                (5, vec![]),
                (7, vec![])
            ]
        );
    }

    #[test]
    fn extra_cells_are_flagged_and_missing_columns_are_fine() {
        let parsed =
            parse_csv(b"date,flow,note\n2024-01-01,light,a, b\n2024-01-02,light\n2024-01-03,light,,\n").unwrap();
        let codes: Vec<Vec<&str>> = parsed
            .rows
            .iter()
            .map(|r| r.problems.iter().map(|p| p.code).collect())
            .collect();
        assert_eq!(codes, vec![vec!["extra_cells"], vec![], vec![]]);
        assert!(parsed.rows[0].values.is_none());
    }
}
