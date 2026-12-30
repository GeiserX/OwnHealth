//! Review archive evidence against immutable versions of existing clinical facts.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek};

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::Permission;
use crate::dedup::{DrawMatch, DrawTime, compare_draw};
use crate::observations::ObservationIn;
use crate::provenance::{SrcIn, create_sources, region_label_text};
use crate::{Error, Result};

pub const FORMAT: &str = "clinical_archive_jsonl";
pub const MIME: &str = "application/x-ndjson";
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ROWS: usize = 5000;
const MAX_MATCH_DETAILS: usize = 10;
/// A saved record's text in a preview summary. Comparison reads the full record.
const SUMMARY_CHARS: usize = 200;
const SCHEMA: &str = "ownhealth.clinical-archive/v1";

/// Clinical archive intake reads the caller's own grant: break-glass access only reads.
pub fn may_intake(perm: &Permission) -> bool {
    let own = perm.own_only();
    perm.has_ordinary_grant && own.can("import") && own.may_read_sensitive("read:records")
}

pub fn has_header(head: &[u8]) -> bool {
    let first = head.split(|b| *b == b'\n').next().unwrap_or_default();
    serde_json::from_slice::<Value>(first.trim_ascii())
        .is_ok_and(|header| header.get("schema").and_then(Value::as_str) == Some(SCHEMA))
}

pub(crate) fn valid_archive(mut reader: impl Read + Seek) -> Result<bool> {
    reader.rewind()?;
    let mut bytes = Vec::new();
    reader.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    Ok(parse(&bytes).is_ok())
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    Observation,
    Condition,
    MedicationStatement,
    Allergy,
    Immunization,
    Procedure,
    Encounter,
    Appointment,
    SupplementPlan,
}

impl RecordKind {
    pub fn table(self) -> &'static str {
        match self {
            Self::Observation => "observation",
            Self::Condition => "condition",
            Self::MedicationStatement => "medication_statement",
            Self::Allergy => "allergy",
            Self::Immunization => "immunization",
            Self::Procedure => "procedure",
            Self::Encounter => "encounter",
            Self::Appointment => "appointment",
            Self::SupplementPlan => "supplement_plan",
        }
    }

    /// Lock the current rows of this kind among `$2` on profile `$1`, in id order, before a citation is
    /// added: a fixed statement per kind, so the review lock guard reads its whole text.
    pub fn lock_current_sql(self) -> &'static str {
        match self {
            Self::Observation => {
                "select id, cardinality(sensitivity) > 0 from observation where profile_id = $1 and id = any($2) \
                 and status in ('current', 'provisional') order by id for share"
            }
            Self::Condition => {
                "select id, cardinality(sensitivity) > 0 from condition where profile_id = $1 and id = any($2) \
                 and status in ('current', 'provisional') order by id for share"
            }
            Self::MedicationStatement => {
                "select id, cardinality(sensitivity) > 0 from medication_statement where profile_id = $1 \
                 and id = any($2) and status in ('current', 'provisional') order by id for share"
            }
            Self::Allergy => {
                "select id, cardinality(sensitivity) > 0 from allergy where profile_id = $1 and id = any($2) \
                 and status in ('current', 'provisional') order by id for share"
            }
            Self::Immunization => {
                "select id, cardinality(sensitivity) > 0 from immunization where profile_id = $1 and id = any($2) \
                 and status in ('current', 'provisional') order by id for share"
            }
            Self::Procedure => {
                "select id, cardinality(sensitivity) > 0 from procedure where profile_id = $1 and id = any($2) \
                 and status in ('current', 'provisional') order by id for share"
            }
            Self::Encounter => {
                "select id, cardinality(sensitivity) > 0 from encounter where profile_id = $1 and id = any($2) \
                 and status in ('current', 'provisional') order by id for share"
            }
            Self::Appointment => {
                "select id, cardinality(sensitivity) > 0 from appointment where profile_id = $1 and id = any($2) \
                 and status in ('current', 'provisional') order by id for share"
            }
            Self::SupplementPlan => {
                "select id, cardinality(sensitivity) > 0 from supplement_plan where profile_id = $1 \
                 and id = any($2) and status in ('current', 'provisional') order by id for share"
            }
        }
    }

    pub fn scope(self) -> &'static str {
        match self {
            Self::Observation => "read:labs",
            _ => "read:records",
        }
    }

    pub fn label_field(self) -> &'static str {
        match self {
            Self::Observation => "printed_name",
            Self::Condition | Self::Procedure => "text",
            Self::MedicationStatement | Self::SupplementPlan => "name",
            Self::Allergy => "substance",
            Self::Immunization => "vaccine",
            Self::Encounter => "reason_text",
            Self::Appointment => "title",
        }
    }

    pub fn date_field(self) -> &'static str {
        match self {
            Self::Condition => "onset",
            Self::MedicationStatement => "started",
            Self::Immunization => "occurred",
            Self::Procedure => "performed",
            Self::Encounter => "period_start",
            Self::Appointment => "starts_at",
            Self::SupplementPlan => "starts_on",
            _ => "effective_at",
        }
    }

    pub fn detail_field(self) -> &'static str {
        match self {
            Self::Observation => "printed_ref_range",
            Self::Condition => "clinical_status",
            Self::MedicationStatement => "dose_text",
            Self::Allergy => "reaction_text",
            Self::Immunization => "lot",
            Self::Procedure => "code",
            Self::Encounter => "class",
            Self::Appointment => "location",
            Self::SupplementPlan => "decision",
        }
    }

    fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Observation => &[],
            Self::Condition => &[
                "text",
                "code",
                "code_system",
                "onset",
                "abatement",
                "clinical_status",
                "verification_status",
            ],
            Self::MedicationStatement => &[
                "name",
                "kind",
                "started",
                "stopped",
                "ingredient",
                "strength",
                "dose_text",
                "med_status",
                "code",
                "code_system",
            ],
            Self::Allergy => &[
                "substance",
                "code",
                "code_system",
                "reaction_text",
                "criticality",
                "clinical_status",
            ],
            Self::Immunization => &["vaccine", "code", "code_system", "occurred", "dose_number", "lot"],
            Self::Procedure => &["text", "code", "code_system", "performed"],
            Self::Encounter => &["reason_text", "class", "provider_name", "period_start", "period_end"],
            Self::Appointment => &[
                "title",
                "starts_at",
                "ends_at",
                "appointment_status",
                "provider",
                "location",
            ],
            Self::SupplementPlan => &["name", "decision", "starts_on", "ends_on", "dose_text", "schedule_text"],
        }
    }
}

/// Fields saved as a `date` (`YYYY-MM-DD`) or a `timestamptz` (RFC 3339). The comparison reads both
/// as text, so a sidecar value in another form could never match and is skipped instead.
const DATE_FIELDS: &[&str] = &[
    "onset",
    "abatement",
    "started",
    "stopped",
    "occurred",
    "performed",
    "starts_on",
    "ends_on",
];
const TIMESTAMP_FIELDS: &[&str] = &["period_start", "period_end", "starts_at", "ends_at"];

/// A non-null date or timestamp field in the format its column saves.
fn valid_time_field(key: &str, value: &Value) -> bool {
    let text = value.as_str();
    if value.is_null() {
        true
    } else if DATE_FIELDS.contains(&key) {
        // Chrono also reads `2026-9-4`, which the saved `2026-09-04` never equals as text.
        text.and_then(|text| {
            NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .ok()
                .filter(|date| date.format("%Y-%m-%d").to_string() == text)
        })
        .is_some_and(storable)
    } else if TIMESTAMP_FIELDS.contains(&key) {
        text.and_then(|text| DateTime::parse_from_rfc3339(text).ok())
            .is_some_and(|at| storable(at.date_naive()) && storable(at.to_utc().date_naive()))
    } else {
        true
    }
}

pub const RECORD_KINDS: &[RecordKind] = &[
    RecordKind::Observation,
    RecordKind::Condition,
    RecordKind::MedicationStatement,
    RecordKind::Allergy,
    RecordKind::Immunization,
    RecordKind::Procedure,
    RecordKind::Encounter,
    RecordKind::Appointment,
    RecordKind::SupplementPlan,
];

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Locator {
    pub sha256: String,
    pub page: i32,
    pub bbox: Option<[f64; 4]>,
}

impl Locator {
    fn valid(&self) -> bool {
        self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && self.page > 0
            && self.bbox.is_none_or(|[x1, y1, x2, y2]| {
                [x1, y1, x2, y2].iter().all(|x| x.is_finite() && *x >= 0.0) && x1 < x2 && y1 < y2
            })
    }
}

/// How much of a PDF reading's collection time its report printed, as the importer keeps it. One
/// rule decides it from the printed dates, so no path saves an invented date or an unkept clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrintedTiming {
    /// A clock the importer keeps as an exact UTC instant (00:00 included).
    Exact,
    /// A collection date without a clock.
    #[default]
    Date,
    /// A clock printed in another zone: the date is kept and the clock is not, so a saved reading of
    /// that day may be another draw. Each match needs an individual decision.
    ClockDropped,
    /// No collection or report date was printed: the reading's date would be the import day, so the
    /// reading cannot be saved or matched.
    Undated,
}

/// The review payload key of a queued archive PDF row's [`PrintedTiming`].
pub const TIMING_KEY: &str = "archive_timing";

impl PrintedTiming {
    /// An answer about the date order could give a row a date and leave the key at `undated` (#648). The import never
    /// passes the `dates` check of a row without a date, so a passed one says that the row has a date by now. Unless it
    /// has an exact time, nothing in the row says whether the report printed a clock in another zone. It counts as one
    /// that did, so a person decides on each match.
    pub fn of_payload(payload: &Value) -> Self {
        match serde_json::from_value(payload[TIMING_KEY].clone()) {
            Ok(Self::Undated) if dates_passed(payload) => match payload["effective_precision"].as_str() {
                Some("exact") => Self::Exact,
                _ => Self::ClockDropped,
            },
            Ok(timing) => timing,
            Err(_) => Self::Undated,
        }
    }
}

fn dates_passed(payload: &Value) -> bool {
    payload["checks"]
        .as_array()
        .is_some_and(|checks| checks.iter().any(|c| c["name"] == "dates" && c["ok"] == true))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Lab {
    pub alias_group: String,
    pub date: NaiveDate,
    pub at: Option<DateTime<FixedOffset>>,
    pub name: String,
    pub value: String,
    pub unit: Option<String>,
    /// The unit code the source sent beside its printed unit (a FHIR `valueQuantity.code`). A sidecar
    /// row read from a structured source states it, so its unit is read as that import read it: a
    /// readable code wins over display text the normalizer cannot read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_code: Option<String>,
    pub comparator: Option<String>,
    pub range: Option<String>,
    pub flag: Option<String>,
    pub specimen: Option<String>,
    pub method: Option<String>,
    #[serde(default, with = "crate::pyjson::opt_decimal")]
    pub numeric_value: Option<Decimal>,
    /// The printed timing of a PDF row. A sidecar states its own `at`.
    #[serde(skip)]
    pub timing: PrintedTiming,
    /// The UCUM unit the normalizer reads from `unit`: a PDF row's own, a sidecar's set by the caller.
    /// The saved number is compared in this unit, so a reviewer's unit edit is never read as printed.
    #[serde(skip)]
    pub unit_ucum: Option<String>,
    /// `numeric_value` came from the PDF normalizer, which already read `value`; a sidecar's number is
    /// checked against its printed value instead.
    #[serde(skip)]
    pub normalized: bool,
}

/// Dates PostgreSQL reads back as the same calendar day. Chrono also accepts year 0 and
/// negative years, which PostgreSQL rejects as `date` input.
fn storable(date: NaiveDate) -> bool {
    (1..=9999).contains(&date.year())
}

/// The comparator signs a printed value can lead with, longest first, and what each one means. The
/// normalizer reads the same spellings (`titre::normalize_comparator`).
const COMPARATORS: [(&str, &str); 8] = [
    ("<=", "<="),
    (">=", ">="),
    ("=<", "<="),
    ("=>", ">="),
    ("≤", "<="),
    ("≥", ">="),
    ("<", "<"),
    (">", ">"),
];

/// A measurement as one source states it: comparator, number and UCUM unit. A saved observation
/// holds two: the reading it saved (`value_cmp`, `value_num`, `unit_ucum`), which a reviewer's edit
/// can move, and the evidence its source printed (`printed_value`, `printed_unit`). Comparison reads
/// both only through here, so a saved number is never paired with the print's unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading<'a> {
    pub comparator: Option<&'a str>,
    pub number: Option<Decimal>,
    pub unit: Option<&'a str>,
}

/// What a printed value states: at most one leading comparator and the number after it. `Err` when
/// another comparator sign follows the first (`><92`): only a person can read that value.
fn printed_reading(text: &str) -> std::result::Result<(Option<&'static str>, Option<Decimal>), ()> {
    let text = text.trim();
    let (comparator, rest) = COMPARATORS
        .into_iter()
        .find_map(|(sign, comparator)| Some((Some(comparator), text.strip_prefix(sign)?)))
        .unwrap_or((None, text));
    let rest = rest.trim_start();
    if rest.starts_with(['<', '>', '=', '≤', '≥']) {
        return Err(());
    }
    // A lone comma is the decimal separator in the staged Spanish values. Grouped numbers
    // need the existing PDF normalizer or an ungrouped sidecar value.
    Ok((comparator, rest.replace(',', ".").parse().ok()))
}

impl<'a> Reading<'a> {
    /// The reading a saved record holds: its own comparator, number and unit, never the print's.
    fn saved(fields: &'a Value) -> Self {
        let printed = fields["printed_value"].as_str().unwrap_or_default();
        Self {
            comparator: fields["value_cmp"]
                .as_str()
                .or_else(|| printed_reading(printed).ok().and_then(|(comparator, _)| comparator)),
            number: fields["value_num"]
                .as_number()
                .and_then(|n| n.to_string().parse::<Decimal>().ok()),
            unit: fields["unit_ucum"].as_str().map(str::trim),
        }
    }
}

impl Lab {
    fn valid(&self) -> bool {
        [&self.alias_group, &self.name, &self.value]
            .iter()
            .all(|s| !s.trim().is_empty())
            && self.at.is_none_or(|at| at.date_naive() == self.date)
            && storable(self.date)
            && storable(draw_time(self).utc_day())
            && self
                .comparator
                .as_deref()
                .is_none_or(|cmp| ["<", "<=", ">", ">="].contains(&cmp))
    }

    /// The explicit comparator, or the one printed in the value. `Err` when the two disagree or the
    /// printed value has more than one comparator.
    fn effective_comparator(&self) -> std::result::Result<Option<&str>, ()> {
        match (self.comparator.as_deref(), printed_reading(&self.value)?.0) {
            (Some(explicit), Some(printed)) if explicit != printed => Err(()),
            (explicit, printed) => Ok(explicit.or(printed)),
        }
    }

    /// Whether the row states a number: its own, or the one its printed value reads as. A row without
    /// one is a text result.
    pub fn states_number(&self) -> bool {
        self.numeric_value.is_some() || printed_reading(&self.value).is_ok_and(|(_, number)| number.is_some())
    }

    /// The reading this row states. `None` when it cannot match a saved number: its comparators
    /// disagree, or a sidecar's number is not what its printed value says (a PDF row's number is the
    /// normalizer's reading of its print, `1,234` is 1234 there).
    fn reading(&self) -> Option<Reading<'_>> {
        let comparator = self.effective_comparator().ok()?;
        let number = if self.normalized {
            self.numeric_value
        } else {
            match (printed_reading(&self.value).ok()?.1, self.numeric_value) {
                (Some(printed), Some(numeric)) if printed != numeric => return None,
                (None, Some(_)) => return None,
                (printed, _) => printed,
            }
        };
        Some(Reading {
            comparator,
            number,
            unit: self.unit_ucum.as_deref().map(str::trim),
        })
    }

    pub fn from_pdf(obs: &ObservationIn, timing: PrintedTiming) -> Self {
        Self {
            alias_group: obs.alias_group.clone(),
            date: obs.effective_at.date_naive(),
            at: (timing == PrintedTiming::Exact).then_some(obs.effective_at),
            name: obs.printed_name.clone(),
            value: obs.printed_value.clone(),
            unit: obs.printed_unit.clone(),
            unit_code: None,
            comparator: obs.value_cmp.clone(),
            range: obs.printed_ref_range.clone(),
            flag: obs.printed_flag.clone(),
            specimen: obs.specimen.clone(),
            method: obs.method.clone(),
            numeric_value: obs.value_num,
            unit_ucum: obs.unit_ucum.clone(),
            timing,
            normalized: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Row {
    pub source: Locator,
    pub kind: RecordKind,
    pub lab: Option<Lab>,
    pub fields: Option<Map<String, Value>>,
    pub record_id: Option<Uuid>,
}

/// PostgreSQL text and JSONB cannot hold U+0000. Lookup keys reach both.
fn holds_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(holds_nul),
        Value::Object(map) => map.iter().any(|(key, value)| key.contains('\0') || holds_nul(value)),
        _ => false,
    }
}

fn parse_row(line: &str) -> std::result::Result<Row, &'static str> {
    let value: Value = serde_json::from_str(line).map_err(|_| "invalid_line")?;
    if holds_nul(&value) {
        return Err("invalid_line");
    }
    let fields = value.as_object().ok_or("invalid_line")?;
    if fields
        .keys()
        .any(|key| !["source", "kind", "lab", "fields", "record_id"].contains(&key.as_str()))
    {
        return Err("unknown_field");
    }
    let source: Locator = serde_json::from_value(value["source"].clone()).map_err(|_| "bad_source")?;
    if !source.valid() {
        return Err("bad_source");
    }
    let row: Row = serde_json::from_value(value).map_err(|_| "invalid_line")?;
    if row.kind == RecordKind::Observation {
        return if row.fields.is_none() && row.lab.as_ref().is_some_and(Lab::valid) {
            Ok(row)
        } else {
            Err("invalid_line")
        };
    }
    let fields = row.fields.as_ref().ok_or("invalid_line")?;
    if fields.keys().any(|key| !row.kind.fields().contains(&key.as_str())) {
        return Err("unknown_field");
    }
    if row.lab.is_some()
        || !fields.iter().all(|(key, value)| valid_time_field(key, value))
        || !fields
            .get(row.kind.label_field())
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        || (row.kind == RecordKind::MedicationStatement
            && !matches!(
                fields.get("kind").and_then(Value::as_str),
                Some("medication" | "supplement")
            ))
    {
        return Err("invalid_line");
    }
    Ok(row)
}

/// Preserve the input as a document blob. Invalid lines stay in place and get a skip result.
pub type ParsedRow = (usize, std::result::Result<Row, &'static str>);

pub fn parse(bytes: &[u8]) -> Result<Vec<ParsedRow>> {
    let input = std::str::from_utf8(bytes).ok();
    if bytes.len() > MAX_BYTES || input.is_none() || !has_header(bytes) {
        return Err(Error::Upload(
            "Expected UTF-8 JSONL with an ownhealth.clinical-archive/v1 header, up to 8 MiB.".into(),
        ));
    }
    let rows: Vec<_> = input
        .unwrap_or_default()
        .lines()
        .enumerate()
        .skip(1)
        .filter(|(_, line)| !line.trim().is_empty())
        .take(MAX_ROWS + 1)
        .map(|(index, line)| (index + 1, parse_row(line)))
        .collect();
    if rows.len() > MAX_ROWS || rows.is_empty() {
        return Err(Error::Upload(
            "An archive sidecar needs 1 to 5000 rows after the header.".into(),
        ));
    }
    Ok(rows)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Exact,
    Linked,
    Ambiguous,
    Conflict,
    Unmatched,
    Identity,
    SourceUnavailable,
    Skipped,
}

/// A bounded summary of a saved record. A preview lists each one once, however many rows match it.
#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct Fact {
    pub id: Uuid,
    pub label: Option<String>,
    /// The saved reading, comparator included ([`Reading::saved`]), never the print it replaced.
    pub value: Option<String>,
    pub unit: Option<String>,
    pub date: Option<String>,
    pub detail: Option<String>,
}

impl Fact {
    fn bounded(mut self) -> Self {
        for text in [
            &mut self.label,
            &mut self.value,
            &mut self.unit,
            &mut self.date,
            &mut self.detail,
        ] {
            if let Some(value) = text
                && value.chars().count() > SUMMARY_CHARS
            {
                *value = value.chars().take(SUMMARY_CHARS).chain(['…']).collect();
            }
        }
        self
    }
}

/// One saved record a row matched. `linked` says the row's source page already cites it.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Candidate {
    pub id: Uuid,
    pub exact: bool,
    #[serde(skip)]
    pub linked: bool,
}

#[derive(Debug)]
pub struct Match {
    pub outcome: Outcome,
    pub matches: Vec<Candidate>,
    pub matches_truncated: bool,
}

/// The result of each input, and one summary per saved record they matched.
#[derive(Debug, Default)]
pub struct Comparisons {
    pub rows: Vec<Match>,
    pub facts: BTreeMap<Uuid, Fact>,
    /// Saved records read in full for the comparison: each at most once per record kind.
    pub records_read: usize,
}

fn fold(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn same_field(submitted: &Value, saved: &Value) -> bool {
    match (submitted.as_str(), saved.as_str()) {
        (Some(a), Some(b)) => {
            fold(a) == fold(b)
                || DateTime::parse_from_rfc3339(a)
                    .ok()
                    .zip(DateTime::parse_from_rfc3339(b).ok())
                    .is_some_and(|(a, b)| a == b)
        }
        _ => submitted == saved,
    }
}

fn lab_value_matches(lab: &Lab, saved: &Value) -> bool {
    let field = |key: &str| saved[key].as_str();
    let Some(reading) = lab.reading() else {
        return false;
    };
    let stored = Reading::saved(saved);
    let same_number = match (reading.number, stored.number) {
        (Some(a), Some(b)) => a == b,
        _ => fold(&lab.value) == fold(field("printed_value").unwrap_or_default()),
    };
    let optional_same = |value: Option<&str>, stored: Option<&str>| {
        value
            .zip(stored)
            .is_none_or(|(value, stored)| fold(value) == fold(stored))
    };
    // The saved number counts in the saved unit. Units also compare as printed, so `mg%` is not `mg/dL`.
    same_number
        && reading.comparator == stored.comparator
        && reading.unit == stored.unit
        && lab.unit.as_deref().map(str::trim) == field("printed_unit").or_else(|| field("unit_ucum")).map(str::trim)
        && optional_same(lab.range.as_deref(), field("printed_ref_range"))
        && optional_same(lab.flag.as_deref(), field("printed_flag"))
        && optional_same(lab.specimen.as_deref(), field("specimen"))
        && lab.method.as_deref().map(fold) == field("method").map(fold)
}

fn draw_time(lab: &Lab) -> DrawTime {
    lab.at.map_or(DrawTime::Date(lab.date), DrawTime::Timed)
}

fn saved_draw(fields: &Value) -> Option<DrawTime> {
    let at = DateTime::parse_from_rfc3339(fields["effective_at"].as_str()?).ok()?;
    let date = fields["effective_date"].as_str().and_then(|date| date.parse().ok());
    Some(DrawTime::stored(
        at.to_utc(),
        fields["effective_precision"].as_str(),
        date,
    ))
}

#[derive(Clone, Copy)]
pub struct ComparisonInput<'a> {
    pub kind: RecordKind,
    pub lab: Option<&'a Lab>,
    pub provider: Option<&'a str>,
    pub fields: Option<&'a Map<String, Value>>,
    pub record_id: Option<Uuid>,
    /// The document and page the row cites. Saved records it already cites come first.
    pub source: Option<(Uuid, i32)>,
}

fn classify(input: ComparisonInput<'_>, matches: &[IndexedFact]) -> Match {
    let matches_truncated = matches.len() > MAX_MATCH_DETAILS;
    let mut exact_count = 0;
    let mut needs_decision = input.lab.is_some_and(|lab| lab.effective_comparator().is_err());
    let mut results = Vec::new();
    for candidate in matches.iter().take(MAX_MATCH_DETAILS) {
        let mut fact = Candidate {
            id: candidate.saved.fact.id,
            exact: false,
            linked: candidate.linked,
        };
        if let Some(lab) = input.lab {
            let Some(stored) = saved_draw(&candidate.saved.fields) else {
                continue;
            };
            let draw = compare_draw(
                draw_time(lab),
                stored,
                input.provider,
                candidate.saved.provider.as_deref(),
            );
            let date = candidate.saved.fact.date.as_deref().and_then(|date| date.get(..10));
            if draw == DrawMatch::DifferentDayOrTime && date != Some(lab.date.to_string().as_str()) {
                continue;
            }
            let same_value = lab_value_matches(lab, &candidate.saved.fields);
            needs_decision |= draw == DrawMatch::DifferentLab
                || (draw == DrawMatch::Possible && (same_value || stored.utc_day() != draw_time(lab).utc_day()));
            fact.exact = same_value && matches!(draw, DrawMatch::SameDate | DrawMatch::SameTime | DrawMatch::Possible);
            // A dropped clock may name another draw of that day: link it only by an individual decision.
            exact_count += usize::from(
                fact.exact
                    && matches!(draw, DrawMatch::SameDate | DrawMatch::SameTime)
                    && lab.timing != PrintedTiming::ClockDropped,
            );
        } else {
            fact.exact = input.fields.is_some_and(|fields| {
                fields
                    .iter()
                    .all(|(key, value)| same_field(value, &candidate.saved.fields[key]))
            });
            exact_count += usize::from(fact.exact);
        }
        results.push(fact);
    }
    let same = results.iter().any(|f| f.exact);
    let strong_key = input.lab.is_some()
        || input.record_id.is_some()
        || input.fields.is_some_and(|fields| {
            fields
                .iter()
                .any(|(key, value)| key != input.kind.label_field() && key != "kind" && !value.is_null())
        });
    let outcome = match results.len() {
        _ if matches_truncated => Outcome::Ambiguous,
        0 => Outcome::Unmatched,
        1 if strong_key && exact_count == 1 => Outcome::Exact,
        _ if same || needs_decision => Outcome::Ambiguous,
        _ => Outcome::Conflict,
    };
    Match {
        outcome,
        matches: results,
        matches_truncated,
    }
}

/// A saved record as the comparison reads it, loaded once however many lookup keys match it.
#[derive(sqlx::FromRow)]
struct SavedFact {
    #[sqlx(flatten)]
    fact: Fact,
    fields: Value,
    provider: Option<String>,
}

/// One candidate of one lookup key. `linked` is per key: it says whether that key's page cites it.
struct IndexedFact<'a> {
    saved: &'a SavedFact,
    linked: bool,
}

/// Compare all rows of a preview with two queries per record kind. The first narrows the candidates
/// of each lookup key by key and date window and says whether the key's page cites each one; the
/// second reads each candidate record once, however many keys (pages) match it. The same draw rule
/// runs here and during ordinary deduplication.
pub async fn compare_many(
    conn: &mut PgConnection,
    perm: &Permission,
    inputs: &[ComparisonInput<'_>],
) -> Result<Comparisons> {
    let mut out = Comparisons {
        rows: inputs
            .iter()
            .map(|_| Match {
                outcome: Outcome::Skipped,
                matches: Vec::new(),
                matches_truncated: false,
            })
            .collect(),
        facts: BTreeMap::new(),
        records_read: 0,
    };
    for kind in RECORD_KINDS.iter().copied().filter(|kind| perm.has(kind.scope())) {
        let mut keys = Vec::new();
        let mut key_indices = HashMap::new();
        let mut rows = Vec::new();
        // An undated PDF row stays skipped: its date would be the import day.
        for (index, input) in inputs
            .iter()
            .enumerate()
            .filter(|(_, input)| input.kind == kind && input.lab.is_none_or(|lab| lab.timing != PrintedTiming::Undated))
        {
            let (alias, day, date) = input.lab.map_or((None, None, None), |lab| {
                (Some(&lab.alias_group), Some(draw_time(lab).utc_day()), Some(lab.date))
            });
            let label = input
                .fields
                .and_then(|fields| fields.get(kind.label_field()))
                .and_then(Value::as_str)
                .map(fold);
            let (doc, page) = input.source.unzip();
            let key = (input.record_id, alias, day, date, label.clone(), doc, page);
            let key_index = *key_indices.entry(key).or_insert_with(|| {
                let key_index = keys.len();
                keys.push(serde_json::json!({
                    "row_index": key_index, "id": input.record_id, "alias": alias, "day": day, "date": date,
                    "label": label, "doc": doc, "page": page,
                }));
                key_index
            });
            rows.push((index, key_index));
        }
        if keys.is_empty() {
            continue;
        }
        let label = kind.label_field();
        let (provider, join, filter) = if kind == RecordKind::Observation {
            (
                "d.provider_name",
                "left join document d on d.id = f.document_id and d.profile_id = f.profile_id",
                // A date-only reading of another date is never this row's draw (`classify` drops it),
                // so it stays out before the candidate limit.
                "c.category = 'laboratory' and c.alias_group = k.alias
                   and ((c.effective_at at time zone 'UTC')::date between k.day - 1 and k.day + 1
                     or c.effective_date = k.date)
                   and (c.effective_precision is distinct from 'date' or c.effective_date is null
                     or c.effective_date = k.date)"
                    .to_string(),
            )
        } else {
            // Both sides go through the same normalization, so the prefilter cannot drop a label
            // that the final comparison accepts because of leading or repeated whitespace.
            (
                "null::text",
                "",
                format!(
                    r"k.id is not null or lower(btrim(regexp_replace(c.{label}, '\s+', ' ', 'g')))
                      = lower(btrim(regexp_replace(k.label, '\s+', ' ', 'g')))"
                ),
            )
        };
        // Select at most one extra ID per key to detect overflow before loading fact details. Records
        // the key's page already cites come first, so a long match list cannot hide an existing
        // citation.
        let sql = format!(
            "select k.row_index, candidate.id, candidate.linked
             from jsonb_to_recordset($3) as k(row_index int, id uuid, alias text, day date, date date, label text,
                                              doc uuid, page int)
             cross join lateral (
               select c.id, exists (
                 select 1 from src s where s.document_id = k.doc and s.page_no = k.page
                 and (c.src_id = s.id or exists (select 1 from corroborated_fact cf where cf.src_id = s.id
                   and cf.record_kind = '{table}' and cf.record_id = c.id))
               ) as linked
               from {table} c where c.profile_id = $1 and (k.id is null or c.id = k.id)
                 and c.status in ('current', 'provisional') and ($2 or cardinality(c.sensitivity) = 0)
                 and ({filter})
               order by linked desc, c.id limit $4
             ) candidate
             order by k.row_index, candidate.linked desc, candidate.id",
            table = kind.table(),
        );
        let mut candidates: Vec<Vec<(Uuid, bool)>> = (0..keys.len()).map(|_| Vec::new()).collect();
        for (row_index, id, linked) in sqlx::query_as::<_, (i32, Uuid, bool)>(AssertSqlSafe(sql))
            .bind(perm.profile.id)
            .bind(perm.may_read_sensitive(kind.scope()))
            .bind(sqlx::types::Json(keys))
            .bind((MAX_MATCH_DETAILS + 1) as i64)
            .fetch_all(&mut *conn)
            .await?
        {
            candidates[row_index as usize].push((id, linked));
        }
        let ids: Vec<Uuid> = candidates
            .iter()
            .flatten()
            .map(|(id, _)| *id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        // Summary text is cut in SQL; the full record is only read for comparison, once per record. A
        // reading shows what the record saved, which a reviewer's edit can move away from its print.
        let cut = SUMMARY_CHARS + 1;
        let [saved_cmp, saved_value, saved_unit] = saved_reading_sql("to_jsonb(f)");
        let sql = format!(
            "select f.id, left(f.{label}::text, {cut}) as label,
             left(coalesce({saved_cmp}, '') || {saved_value}, {cut}) as value,
             left({saved_unit}, {cut}) as unit,
             left(coalesce(to_jsonb(f)->>'effective_date', to_jsonb(f)->>'{date}'), {cut}) as date,
             left(to_jsonb(f)->>'{detail}', {cut}) as detail, to_jsonb(f) - 'fhir' as fields,
             {provider} as provider
             from {table} f
             {join}
             where f.profile_id = $1 and f.id = any($2) and f.status in ('current', 'provisional')",
            date = kind.date_field(),
            detail = kind.detail_field(),
            table = kind.table(),
        );
        let saved: HashMap<Uuid, SavedFact> = if ids.is_empty() {
            HashMap::new()
        } else {
            sqlx::query_as::<_, SavedFact>(AssertSqlSafe(sql))
                .bind(perm.profile.id)
                .bind(&ids)
                .fetch_all(&mut *conn)
                .await?
                .into_iter()
                .map(|fact| (fact.fact.id, fact))
                .collect()
        };
        out.records_read += saved.len();
        for (input_index, key_index) in rows {
            let indexed: Vec<IndexedFact<'_>> = candidates[key_index]
                .iter()
                .filter_map(|(id, linked)| {
                    Some(IndexedFact {
                        saved: saved.get(id)?,
                        linked: *linked,
                    })
                })
                .collect();
            let found = classify(inputs[input_index], &indexed);
            for candidate in &found.matches {
                if !out.facts.contains_key(&candidate.id)
                    && let Some(fact) = saved.get(&candidate.id)
                {
                    out.facts.insert(candidate.id, fact.fact.clone().bounded());
                }
            }
            out.rows[input_index] = found;
        }
    }
    Ok(out)
}

pub async fn compare(conn: &mut PgConnection, perm: &Permission, input: ComparisonInput<'_>) -> Result<Match> {
    Ok(compare_many(conn, perm, &[input]).await?.rows.remove(0))
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Page {
    pub id: Uuid,
    pub identity_match: Option<String>,
    pub provider_name: Option<String>,
    width_pt: f32,
    height_pt: f32,
    sha: String,
    page: i32,
}

#[derive(Default)]
pub struct Pages(HashMap<(String, i32), Page>);

impl Pages {
    pub fn get(&self, source: &Locator) -> Option<&Page> {
        self.0.get(&(source.sha256.clone(), source.page)).filter(|page| {
            source
                .bbox
                .is_none_or(|[_, _, x2, y2]| x2 <= f64::from(page.width_pt) && y2 <= f64::from(page.height_pt))
        })
    }
}

/// Load each requested page once and check file access as a set. Approval holds the source
/// documents until the transaction ends, so moved and retracted originals cannot be cited.
pub async fn resolve_pages<'a>(
    conn: &mut PgConnection,
    perm: &Permission,
    sources: impl Iterator<Item = &'a Locator>,
    approving: bool,
) -> Result<Pages> {
    let keys: HashSet<_> = sources.map(|source| (source.sha256.as_str(), source.page)).collect();
    if keys.is_empty() {
        return Ok(Pages::default());
    }
    let (shas, numbers): (Vec<_>, Vec<_>) = keys.into_iter().unzip();
    let (shas, numbers, profile) = (&shas, &numbers, perm.profile.id);
    let read = move || {
        sqlx::query_as::<_, Page>(
            "select d.id, d.identity_match, d.provider_name, p.width_pt, p.height_pt,
                    k.sha, k.page
             from unnest($2::text[], $3::int[]) k(sha, page)
             join document d on d.blob_sha256 = decode(k.sha, 'hex')
             join document_page p on p.document_id = d.id and p.page_no = k.page
             where d.profile_id = $1 and d.status = 'active' and d.identity_match is distinct from 'mismatch'
               and (d.doc_type is not distinct from 'cycle') = false
             order by d.id, p.page_no",
        )
        .bind(profile)
        .bind(shas)
        .bind(numbers)
    };
    let mut pages: Vec<Page> = read().fetch_all(&mut *conn).await?;
    if approving {
        // Hold the source documents through the lock primitive (step 3), then read again under the
        // locks: a document that became a source meanwhile is locked on the next attempt.
        let mut held = HashSet::new();
        let mut attempts = 0;
        loop {
            let wanted: HashSet<Uuid> = pages.iter().map(|page| page.id).collect();
            if wanted.is_subset(&held) {
                break;
            }
            attempts += 1;
            if attempts > crate::lock_set::MAX_LOCK_ATTEMPTS {
                return Err(Error::Review(
                    "The archive sources changed. Refresh the preview.".into(),
                ));
            }
            let mut set = crate::lock_set::LockSet::new();
            for id in wanted.difference(&held) {
                set.document(*id, crate::lock_set::RowMode::Share);
            }
            let taken = crate::lock_set::lock_rows(&mut *conn, &set).await?;
            held.extend(set.documents().filter(|id| taken.has_row(*id)));
            pages = read().fetch_all(&mut *conn).await?;
        }
    }
    let ids: Vec<_> = pages
        .iter()
        .map(|page| page.id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let open = crate::documents::files_open(conn, perm, &ids).await?;
    Ok(Pages(
        pages
            .into_iter()
            .filter(|page| open.contains(&page.id))
            .map(|page| ((page.sha.clone(), page.page), page))
            .collect(),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct PageTarget {
    pub kind: RecordKind,
    pub target: Uuid,
    pub document: Uuid,
    pub page: i32,
}

pub async fn linked_pages(conn: &mut PgConnection, keys: &[PageTarget]) -> Result<HashSet<PageTarget>> {
    let mut linked = HashSet::new();
    for kind in RECORD_KINDS.iter().copied() {
        let keys: Vec<_> = keys
            .iter()
            .filter(|key| key.kind == kind)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if keys.is_empty() {
            continue;
        }
        let sql = format!(
            "select k.target, k.document, k.page
             from jsonb_to_recordset($1) k(target uuid, document uuid, page int)
             where exists (
                select 1 from src s where s.document_id = k.document and s.page_no = k.page
                and (exists (select 1 from {table} f where f.id = k.target and f.src_id = s.id)
                    or exists (select 1 from corroborated_fact c where c.src_id = s.id
                      and c.record_kind = $2 and c.record_id = k.target))
             )",
            table = kind.table(),
        );
        let rows: Vec<(Uuid, Uuid, i32)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(sqlx::types::Json(keys))
            .bind(kind.table())
            .fetch_all(&mut *conn)
            .await?;
        for (target, document, page) in rows {
            linked.insert(PageTarget {
                kind,
                target,
                document,
                page,
            });
        }
    }
    Ok(linked)
}

/// The profile's archive turn: one intake or approval of its clinical archive at a time. A path takes
/// it right after the profile and grant locks of step 1 of the review lock order (`lock_set.rs`) and
/// before any lock of a later step, so archive intake and archive review wait for each other in one
/// order. No other path takes it.
pub async fn lock_profile(conn: &mut PgConnection, profile: Uuid) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('ownhealth.archive:' || $1::uuid::text, 0))")
        .bind(profile)
        .execute(conn)
        .await?;
    Ok(())
}

struct Citation {
    key: PageTarget,
    profile: Uuid,
    source: SrcIn,
}

impl Citation {
    fn new(kind: RecordKind, target: Uuid, source: SrcIn) -> Result<Self> {
        let document = source
            .document_id
            .ok_or_else(|| Error::Review("Source document is unavailable.".into()))?;
        let page = source
            .page_no
            .ok_or_else(|| Error::Review("Source page is unavailable.".into()))?;
        let profile = source
            .profile_id
            .ok_or_else(|| Error::Review("Source profile is unavailable.".into()))?;
        Ok(Self {
            key: PageTarget {
                kind,
                target,
                document,
                page,
            },
            profile,
            source,
        })
    }
}

pub async fn link(conn: &mut PgConnection, kind: RecordKind, target: Uuid, source: SrcIn) -> Result<Option<String>> {
    Ok(link_many(conn, None, vec![(kind, target, source)]).await?.pop())
}

/// Add one citation per target and page. Lock the facts and check for existing citations before
/// inserting, within the profile's archive approval transaction.
pub async fn link_many(
    conn: &mut PgConnection,
    permission: Option<&Permission>,
    sources: Vec<(RecordKind, Uuid, SrcIn)>,
) -> Result<Vec<String>> {
    let citations = sources
        .into_iter()
        .map(|(kind, target, source)| Citation::new(kind, target, source))
        .collect::<Result<Vec<_>>>()?;
    let Some(profile) = citations.first().map(|cite| cite.profile) else {
        return Ok(Vec::new());
    };
    if permission.is_some_and(|perm| perm.profile.id != profile) || citations.iter().any(|cite| cite.profile != profile)
    {
        return Err(Error::Review("All archive sources need to be on this profile.".into()));
    }
    let mut sensitive_documents = HashSet::new();
    for kind in RECORD_KINDS.iter().copied() {
        let ids: HashSet<_> = citations
            .iter()
            .filter(|cite| cite.key.kind == kind)
            .map(|cite| cite.key.target)
            .collect();
        if ids.is_empty() {
            continue;
        }
        let rows: Vec<(Uuid, bool)> = sqlx::query_as(kind.lock_current_sql())
            .bind(profile)
            .bind(ids.iter().copied().collect::<Vec<_>>())
            .fetch_all(&mut *conn)
            .await?;
        if rows.len() != ids.len() {
            return Err(Error::Review("The saved record changed. Refresh the preview.".into()));
        }
        let sensitive: HashSet<_> = rows
            .into_iter()
            .filter_map(|(id, sensitive)| sensitive.then_some(id))
            .collect();
        if !sensitive.is_empty() && permission.is_some_and(|perm| !perm.may_read_sensitive(kind.scope())) {
            return Err(Error::Review("The saved record changed. Refresh the preview.".into()));
        }
        sensitive_documents.extend(
            citations
                .iter()
                .filter(|cite| cite.key.kind == kind && sensitive.contains(&cite.key.target))
                .map(|cite| cite.key.document),
        );
    }
    if !sensitive_documents.is_empty() {
        // The page can still hold sensitive material after the corroborated fact is revised.
        sqlx::query(
            "update document set flags = flags || '{\"sensitive\":true}' where profile_id = $1 and id = any($2)",
        )
        .bind(profile)
        .bind(sensitive_documents.into_iter().collect::<Vec<_>>())
        .execute(&mut *conn)
        .await?;
    }
    let keys: Vec<_> = citations.iter().map(|cite| cite.key).collect();
    let mut linked = linked_pages(conn, &keys).await?;
    let (keys, inputs): (Vec<_>, Vec<_>) = citations
        .into_iter()
        .filter_map(|cite| linked.insert(cite.key).then_some((cite.key, cite.source)))
        .unzip();
    let sources = create_sources(conn, inputs).await?;
    for kind in RECORD_KINDS.iter().copied() {
        let citations: Vec<_> = keys
            .iter()
            .zip(&sources)
            .filter(|(key, _)| key.kind == kind)
            .map(|(key, src)| serde_json::json!({"target": key.target, "src": src, "document": key.document}))
            .collect();
        if citations.is_empty() {
            continue;
        }
        let sql = if kind == RecordKind::Observation {
            "insert into observation_link (observation_id, src_id, document_id)
             select target, src, document from jsonb_to_recordset($1) as k(target uuid, src text, document uuid)"
        } else {
            "insert into archive_record_source (src_id, profile_id, record_kind, record_id)
             select src, $2, $3, target from jsonb_to_recordset($1) as k(target uuid, src text)"
        };
        let query = sqlx::query(sql).bind(sqlx::types::Json(citations));
        if kind == RecordKind::Observation {
            query.execute(&mut *conn).await?;
        } else {
            query.bind(profile).bind(kind.table()).execute(&mut *conn).await?;
        }
    }
    Ok(sources)
}

pub fn manifest_citation(
    profile_id: Uuid,
    actor_id: Uuid,
    page: &Page,
    locator: &Locator,
    manifest_sha: &str,
    line: usize,
) -> SrcIn {
    SrcIn {
        profile_id: Some(profile_id),
        document_id: Some(page.id),
        page_no: Some(locator.page),
        bbox: locator.bbox,
        label: Some(region_label_text(page.provider_name.as_deref(), locator.page, None)),
        import_ref: Some(format!("archive:{manifest_sha}#L{line}")),
        actor_id: Some(actor_id),
        actor_kind: "user".into(),
        ..SrcIn::new("document_region")
    }
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct AcceptedFact {
    pub id: Uuid,
    pub kind: String,
    pub label: Option<String>,
    /// The value and unit as this page printed them. Only the page the record was read from has its
    /// print; a page that corroborates the record printed its own, which is not stored.
    pub value: Option<String>,
    pub unit: Option<String>,
    /// The reading the record saved ([`Reading`]): a reviewer's edit can differ from the print. A
    /// reading without a number is its printed text.
    pub saved_cmp: Option<String>,
    pub saved_value: Option<String>,
    pub saved_unit: Option<String>,
    pub src_id: String,
    pub page: Option<i32>,
}

/// The SQL of the reading a saved record holds ([`Reading::saved`]), read from the JSON object `row`:
/// comparator, number and unit, or the printed text and unit when no number was saved.
fn saved_reading_sql(row: &str) -> [String; 3] {
    [
        format!("case when {row}->>'value_num' is not null then {row}->>'value_cmp' end"),
        format!("coalesce({row}->>'value_num', {row}->>'printed_value')"),
        format!("case when {row}->>'value_num' is not null then {row}->>'unit_ucum' else {row}->>'printed_unit' end"),
    ]
}

/// Only current accepted facts of the document's current owner. The caller checks file access.
pub async fn accepted_facts(conn: &mut PgConnection, perm: &Permission, document: Uuid) -> Result<Vec<AcceptedFact>> {
    let mut facts = Vec::new();
    for kind in RECORD_KINDS.iter().copied().filter(|k| perm.has(k.scope())) {
        let is_observation = matches!(kind, RecordKind::Observation);
        let saved = |row: &str| {
            let [cmp, value, unit] = saved_reading_sql(row);
            format!("{cmp} as saved_cmp, {value} as saved_value, {unit} as saved_unit")
        };
        let sql = format!(
            "select f.id, $3::text as kind, to_jsonb(f)->>'{label}' as label, to_jsonb(f)->>'printed_value' as value,
            to_jsonb(f)->>'printed_unit' as unit, {own}, s.id as src_id, s.page_no as page
            from {table} f join src s on s.id = f.src_id
            where s.document_id = $1 and s.profile_id = $2 and f.profile_id = $2 and f.status in ('current', 'provisional')
            and ($4 or cardinality(f.sensitivity) = 0) {lab}
            union all
            select c.record_id, c.record_kind, c.fields->>'{label}', null, null, {cited}, s.id, s.page_no
            from src s join corroborated_fact c on c.src_id = s.id
            where s.document_id = $1 and s.profile_id = $2 and c.profile_id = $2 and c.record_kind = $3
            and c.status in ('current', 'provisional') and ($4 or cardinality(c.sensitivity) = 0) {linked_lab}
            order by page nulls last, label, src_id",
            table = kind.table(), label = kind.label_field(), own = saved("to_jsonb(f)"), cited = saved("c.fields"),
            lab = if is_observation { "and f.category = 'laboratory'" } else { "" },
            linked_lab = if is_observation { "and c.category = 'laboratory'" } else { "" },
        );
        let rows = sqlx::query_as::<_, AcceptedFact>(AssertSqlSafe(sql))
            .bind(document)
            .bind(perm.profile.id)
            .bind(kind.table())
            .bind(perm.may_read_sensitive(kind.scope()))
            .fetch_all(&mut *conn)
            .await?;
        if !rows.is_empty() {
            perm.record_read(&[kind.scope()]);
        }
        facts.extend(rows);
    }
    Ok(facts)
}

#[derive(sqlx::FromRow)]
pub struct Corroboration {
    pub src_id: String,
    pub record_id: Uuid,
    pub profile_id: Uuid,
    pub document_id: Option<Uuid>,
    pub category: Option<String>,
    pub sensitivity: Vec<String>,
}

pub async fn visible_corroborations(
    conn: &mut PgConnection,
    perm: &Permission,
    record_ids: &[Uuid],
    at: Option<DateTime<Utc>>,
) -> Result<std::collections::HashMap<Uuid, Vec<String>>> {
    let rows = sqlx::query_as::<_, Corroboration>(
        "select c.src_id, c.record_id, c.profile_id, s.document_id, c.category, c.sensitivity
         from corroborated_fact c join src s on s.id = c.src_id
         join document d on d.id = s.document_id and d.profile_id = c.profile_id and d.status = 'active'
         where c.profile_id = $1 and s.profile_id = $1 and s.import_ref like 'archive:%' and c.record_id = any($2) and ($3::timestamptz is null or s.created_at <= $3)
         order by c.record_id, s.created_at, c.src_id",
    ).bind(perm.profile.id).bind(record_ids).bind(at).fetch_all(&mut *conn).await?;
    let docs: Vec<_> = rows.iter().filter_map(|r| r.document_id).collect();
    let open = crate::documents::files_open(conn, perm, &docs).await?;
    let mut out: std::collections::HashMap<Uuid, Vec<String>> = std::collections::HashMap::new();
    for row in rows {
        let scope = row
            .category
            .as_deref()
            .map_or("read:records", crate::observations::category_scope);
        if perm.has(scope)
            && (row.sensitivity.is_empty() || perm.may_read_sensitive(scope))
            && row.document_id.is_some_and(|id| open.contains(&id))
        {
            let sources = out.entry(row.record_id).or_default();
            if sources.len() < 50 {
                sources.push(row.src_id);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lab(value: &str, numeric: Option<i64>, normalized: bool) -> Lab {
        Lab {
            alias_group: "platelets".into(),
            date: NaiveDate::from_ymd_opt(2026, 9, 14).unwrap_or_default(),
            at: None,
            name: "Synthetic count".into(),
            value: value.into(),
            unit: Some("10*3/uL".into()),
            unit_code: None,
            comparator: None,
            range: None,
            flag: None,
            specimen: None,
            method: None,
            numeric_value: numeric.map(Decimal::from),
            unit_ucum: Some("10*3/uL".into()),
            timing: PrintedTiming::Date,
            normalized,
        }
    }

    fn saved(printed: &str, number: Value, cmp: Option<&str>) -> Value {
        serde_json::json!({
            "printed_value": printed, "value_num": number, "value_cmp": cmp, "printed_unit": "10*3/uL",
            "unit_ucum": "10*3/uL",
        })
    }

    #[test]
    fn a_pdf_row_compares_by_the_normalizers_reading_of_a_grouped_number() {
        let saved = saved("1,234", serde_json::json!(1234), None);
        assert!(lab_value_matches(&lab("1,234", Some(1234), true), &saved));
        // A sidecar's own number must say what its print says: `1,234` reads as 1.234 there.
        assert!(!lab_value_matches(&lab("1,234", Some(1234), false), &saved));
        assert!(lab_value_matches(&lab("1234", Some(1234), false), &saved));
    }

    #[test]
    fn a_sidecar_number_never_replaces_a_qualitative_print() {
        let saved = saved("92", serde_json::json!(92), None);
        assert!(!lab_value_matches(&lab("not detected", Some(92), false), &saved));
        assert!(lab_value_matches(&lab("92.0", Some(92), false), &saved));
        assert!(lab_value_matches(&lab("92", None, false), &saved));
    }

    #[test]
    fn a_printed_le_sign_keeps_its_comparator() {
        let saved = saved("<=5", serde_json::json!(5), Some("<="));
        assert!(lab_value_matches(&lab("≤5", Some(5), false), &saved));
        assert!(lab_value_matches(&lab("≤5", None, false), &saved));
        assert!(!lab_value_matches(&lab("5", Some(5), false), &saved));
    }

    #[test]
    fn a_value_with_a_second_comparator_needs_review() {
        let limit = saved(">92", serde_json::json!(92), Some(">"));
        assert!(lab_value_matches(&lab(">92", Some(92), false), &limit));
        assert!(lab_value_matches(&lab("> 92", None, false), &limit));
        for value in ["><92", ">>92", "<=<92", "≤ ≥92"] {
            let row = lab(value, None, false);
            assert!(!lab_value_matches(&row, &limit), "{value}");
            assert!(row.effective_comparator().is_err(), "{value}");
        }
        let at_most = saved("<=92", serde_json::json!(92), Some("<="));
        assert!(lab_value_matches(&lab("≤92", None, false), &at_most));
        // `=<` and `=>` are one sign each, as the normalizer reads them; a sign after them is a second one.
        assert!(lab_value_matches(&lab("=<92", None, false), &at_most));
        let at_least = saved(">=92", serde_json::json!(92), Some(">="));
        assert!(lab_value_matches(&lab("=> 92", Some(92), false), &at_least));
        for value in ["=<<92", "=>>92", "=<=92"] {
            assert!(lab(value, None, false).effective_comparator().is_err(), "{value}");
        }
    }

    #[test]
    fn an_edited_unit_compares_the_saved_number_in_its_own_unit() {
        // Printed 92 mg/dL; a reviewer saved 5 mmol/L. The print stays as evidence.
        let edited = serde_json::json!({
            "printed_value": "92", "printed_unit": "mg/dL", "value_num": 5, "unit_ucum": "mmol/L",
        });
        let row = |value: &str, unit: &str, ucum: &str| Lab {
            unit: Some(unit.into()),
            unit_ucum: Some(ucum.into()),
            ..lab(value, None, false)
        };
        assert!(!lab_value_matches(&row("5", "mg/dL", "mg/dL"), &edited));
        assert!(!lab_value_matches(&row("92", "mg/dL", "mg/dL"), &edited));
        // The saved reading is not what its page printed, so a page printing it needs a decision.
        assert!(!lab_value_matches(&row("5", "mmol/L", "mmol/L"), &edited));
        let unedited = serde_json::json!({
            "printed_value": "92", "printed_unit": "mg/dL", "value_num": 92, "unit_ucum": "mg/dL",
        });
        assert!(lab_value_matches(&row("92", "mg/dL", "mg/dL"), &unedited));
        assert!(!lab_value_matches(&row("92", "mg%", "mg/dL"), &unedited));
    }

    #[test]
    fn a_sidecar_date_in_another_form_skips_the_row() {
        let row = |fields: Value| {
            let line = serde_json::json!({
                "source": {"sha256": "a".repeat(64), "page": 1}, "kind": "condition", "fields": fields,
            });
            parse_row(&line.to_string()).map(|_| ())
        };
        assert_eq!(
            row(serde_json::json!({"text": "Dermatitis", "onset": "2026-09-14"})),
            Ok(())
        );
        assert_eq!(row(serde_json::json!({"text": "Dermatitis", "onset": null})), Ok(()));
        assert_eq!(row(serde_json::json!({"text": "Dermatitis"})), Ok(()));
        for onset in [
            serde_json::json!(20_260_914),
            serde_json::json!("14/09/2026"),
            serde_json::json!("0000-09-14"),
            serde_json::json!("2026-9-4"),
            serde_json::json!("2026-09-4"),
        ] {
            assert_eq!(
                row(serde_json::json!({"text": "Dermatitis", "onset": onset})),
                Err("invalid_line"),
                "{onset}"
            );
        }
        let visit = |at: &str| {
            let line = serde_json::json!({
                "source": {"sha256": "a".repeat(64), "page": 1}, "kind": "appointment",
                "fields": {"title": "Review", "starts_at": at},
            });
            parse_row(&line.to_string()).map(|_| ())
        };
        assert_eq!(visit("2026-09-14T08:15:00+02:00"), Ok(()));
        assert_eq!(visit("2026-09-14"), Err("invalid_line"));
    }

    #[test]
    fn an_unknown_or_missing_timing_reads_as_undated() {
        assert_eq!(
            PrintedTiming::of_payload(&serde_json::json!({})),
            PrintedTiming::Undated
        );
        assert_eq!(
            PrintedTiming::of_payload(&serde_json::json!({TIMING_KEY: "clock_dropped"})),
            PrintedTiming::ClockDropped
        );
    }

    /// #648: an answer dated the row and left the key as the import wrote it.
    #[test]
    fn a_row_that_an_answer_dated_is_not_undated() {
        let row = |ok: bool, precision: Option<&str>| {
            PrintedTiming::of_payload(&serde_json::json!({
                TIMING_KEY: "undated", "checks": [{"name": "dates", "ok": ok}], "effective_precision": precision
            }))
        };
        assert_eq!(row(true, Some("exact")), PrintedTiming::Exact);
        assert_eq!(row(true, Some("date")), PrintedTiming::ClockDropped);
        assert_eq!(row(true, None), PrintedTiming::ClockDropped);
        assert_eq!(row(false, None), PrintedTiming::Undated);
    }
}
