//! Records: conditions, medications (and supplements), allergies, immunizations, procedures and
//! visits (`core/records.py`; the visit kind is new in 0.4.0 and writes the `encounter` table).
//!
//! Same lifecycle as observations: add, supersede with a new version, retract with a reason. The
//! typed columns are the query source; `fhir` is built from them unless an importer passes the
//! received resource.

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::AssertSqlSafe;
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::access::Permission;
use crate::date_range;
use crate::error::{Error, Result};
use crate::lifecycle;
use crate::observations::{ACCEPTED_BY, Committed, SENSITIVITY};
use crate::provenance::{SrcIn, SrcRef, ensure_src};
use crate::pyjson;

/// Record kind -> table.
pub const KINDS: [(&str, &str); 6] = [
    ("condition", "condition"),
    ("medication", "medication_statement"),
    ("allergy", "allergy"),
    ("immunization", "immunization"),
    ("procedure", "procedure"),
    ("visit", "encounter"),
];

pub fn table_of(kind: &str) -> Result<&'static str> {
    KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, t)| *t)
        .ok_or_else(|| Error::Invalid(format!("unknown record kind {kind}")))
}

fn active() -> String {
    "active".into()
}
fn provisional() -> String {
    "provisional".into()
}
fn confirmed() -> String {
    "confirmed".into()
}
fn medication() -> String {
    "medication".into()
}

/// An optional text in which only spaces count as absent.
fn non_blank<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.filter(|s| !s.trim().is_empty()))
}

/// The fields every record has (`_Common`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Common {
    pub profile_id: Uuid,
    #[serde(default, with = "pyjson::opt_datetime")]
    pub effective_at: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
    #[serde(default)]
    pub fhir: Option<Value>,
}

impl Common {
    pub fn new(profile_id: Uuid) -> Common {
        Common {
            profile_id,
            effective_at: None,
            sensitivity: Vec::new(),
            fhir: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConditionIn {
    #[serde(flatten)]
    pub common: Common,
    pub text: String,
    #[serde(default)]
    pub code_system: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default = "active")]
    pub clinical_status: String,
    /// provisional | confirmed | refuted | unconfirmed | differential | entered-in-error
    #[serde(default = "provisional")]
    pub verification_status: String,
    #[serde(default)]
    pub onset: Option<NaiveDate>,
    #[serde(default)]
    pub abatement: Option<NaiveDate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MedicationIn {
    #[serde(flatten)]
    pub common: Common,
    /// medication | supplement
    #[serde(default = "medication")]
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub ingredient: Option<String>,
    #[serde(default)]
    pub strength: Option<String>,
    #[serde(default)]
    pub dose_text: Option<String>,
    #[serde(default)]
    pub code_system: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub started: Option<NaiveDate>,
    #[serde(default)]
    pub stopped: Option<NaiveDate>,
    /// active | stopped | on_hold
    #[serde(default = "active")]
    pub med_status: String,
    #[serde(default)]
    pub reason_text: Option<String>,
    // Migration 1100. Left out of the column list when absent, so a row without them is written as
    // before and reads them as null.
    /// When it is taken, as written ("twice daily").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_text: Option<String>,
    /// Who prescribed it, as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prescriber: Option<String>,
    /// Every coding the source sent, as received. The primary code stays in `code_system`/`code`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codes: Option<Vec<MedCode>>,
    // Migration 1872. `insert_record` names the column even when this is absent.
    /// When it is taken, as structure: days of the week and times of day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // boxed: RecordIn holds every kind, and a schedule's two lists would make the medication variant too large
    pub schedule: Option<Box<MedSchedule>>,
    // Migration 1101, left out of the column list when absent. The person's own choice, never advice; it
    // stays out of the state body.
    /// keep | stop | do_not_repurchase
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    /// Why, as the person wrote it. A blank reason is no reason, so it cannot stop a correction
    /// from keeping the recorded decision.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "non_blank")]
    pub decision_reason: Option<String>,
    /// The day the person decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_on: Option<NaiveDate>,
}

/// The decisions a person can record on a medicine or supplement.
pub const DECISIONS: [&str; 3] = ["keep", "stop", "do_not_repurchase"];

/// The `status_reason` of a version replaced by a new decision: a code, which the UI says in the
/// reader's language.
pub const DECISION_RECORDED: &str = "decision recorded";

/// The days of the week, as a medicine's schedule names them (FHIR `Timing.repeat.dayOfWeek`).
pub const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// When a medicine is taken: days of the week (none: every day) and times of day as `HH:MM`
/// (none: any time). At least one of them is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MedSchedule {
    #[serde(default)]
    pub days: Vec<String>,
    #[serde(default)]
    pub times: Vec<String>,
}

impl MedSchedule {
    /// Known days, each once and in week order; `HH:MM` times on a 24-hour clock, each once, sorted.
    pub fn validate(&self) -> Result<()> {
        if self.days.is_empty() && self.times.is_empty() {
            return Err(Error::Invalid("schedule: give days, times or both".into()));
        }
        let order: Vec<usize> = self
            .days
            .iter()
            .map(|d| WEEKDAYS.iter().position(|w| w == d))
            .collect::<Option<_>>()
            .ok_or_else(|| {
                Error::Invalid("schedule.days: each day is one of mon, tue, wed, thu, fri, sat, sun".into())
            })?;
        if order.windows(2).any(|w| w[0] >= w[1]) {
            return Err(Error::Invalid("schedule.days: each day once, in week order".into()));
        }
        let clock = |t: &str| {
            let b = t.as_bytes();
            b.len() == 5
                && b[2] == b':'
                && t[..2]
                    .parse::<u8>()
                    .is_ok_and(|h| h < 24 && b[0].is_ascii_digit() && b[1].is_ascii_digit())
                && t[3..]
                    .parse::<u8>()
                    .is_ok_and(|m| m < 60 && b[3].is_ascii_digit() && b[4].is_ascii_digit())
        };
        if self.times.len() > 12 || !self.times.iter().all(|t| clock(t)) {
            return Err(Error::Invalid("schedule.times: up to 12 times of day as HH:MM".into()));
        }
        if self.times.windows(2).any(|w| w[0] >= w[1]) {
            return Err(Error::Invalid("schedule.times: each time once, in order".into()));
        }
        Ok(())
    }
}

/// One coding of a medicine as the source sent it (system URL, code, display).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MedCode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllergyIn {
    #[serde(flatten)]
    pub common: Common,
    pub substance: String,
    #[serde(default)]
    pub code_system: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    /// low | high | unable-to-assess
    #[serde(default)]
    pub criticality: Option<String>,
    #[serde(default)]
    pub reaction_text: Option<String>,
    #[serde(default = "active")]
    pub clinical_status: String,
    #[serde(default = "confirmed")]
    pub verification_status: String,
}

/// The same range applies to manual entries, reviewed changes and clinical projections.
pub fn valid_dose_number(n: i64) -> bool {
    (1..=99).contains(&n)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImmunizationIn {
    #[serde(flatten)]
    pub common: Common,
    pub vaccine: String,
    #[serde(default)]
    pub code_system: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub occurred: Option<NaiveDate>,
    #[serde(default)]
    pub dose_number: Option<i32>,
    #[serde(default)]
    pub lot: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcedureIn {
    #[serde(flatten)]
    pub common: Common,
    pub text: String,
    #[serde(default)]
    pub code_system: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub performed: Option<NaiveDate>,
}

/// A visit to a clinician (a row of `encounter`). It always has a start, so it has a place on the
/// timeline; the other fields are as written or as the source sent them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisitIn {
    #[serde(flatten)]
    pub common: Common,
    /// The FHIR Encounter class code as received (AMB, EMER, IMP, VR ...).
    #[serde(default)]
    pub class: Option<String>,
    /// The clinic or clinician, as written.
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default, with = "pyjson::opt_datetime")]
    pub period_start: Option<DateTime<FixedOffset>>,
    #[serde(default, with = "pyjson::opt_datetime")]
    pub period_end: Option<DateTime<FixedOffset>>,
    /// Why the visit happened, as written ("Knee pain").
    #[serde(default)]
    pub reason_text: Option<String>,
    // Migration 1830. Left out of the column list when absent, so a row without them is written as
    // before and reads them as null.
    /// What to prepare, as written ("bring the last lab report").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep: Option<String>,
    /// planned | completed | cancelled
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visit_status: Option<String>,
    /// What came of the visit, as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

impl VisitIn {
    /// A visit later today is still today at the offset supplied with its start.
    pub fn needs_planned_status(&self) -> bool {
        self.visit_status.as_deref() != Some("planned")
            && self
                .period_start
                .is_some_and(|start| start.date_naive() > Utc::now().with_timezone(start.offset()).date_naive())
    }

    /// Whether this correction keeps the start of a stored version whose day needs no new check. A
    /// completed or cancelled visit had its day checked when it was saved, at the offset it was typed
    /// with. The stored start comes back in UTC, where a visit later today can already fall on
    /// tomorrow, so checking it again would refuse a correction of any other field until midnight UTC.
    /// A visit with no status can be older than the check: it keeps its start only while it still
    /// says nothing of whether it took place.
    fn keeps_checked_start(&self, previous: &Map<String, Value>) -> bool {
        let stored = |field: &str| previous.get(field).and_then(Value::as_str);
        let checked = match stored("visit_status") {
            Some("completed" | "cancelled") => true,
            None => self.visit_status.is_none(),
            _ => false,
        };
        checked
            && self.period_start.is_some()
            && self.period_start == stored("period_start").and_then(|start| DateTime::parse_from_rfc3339(start).ok())
    }
}

/// The statuses a visit can carry: the words an appointment uses.
pub const VISIT_STATUSES: [&str; 3] = ["planned", "completed", "cancelled"];

#[derive(Debug, Clone, PartialEq)]
pub enum RecordIn {
    Condition(ConditionIn),
    Medication(MedicationIn),
    Allergy(AllergyIn),
    Immunization(ImmunizationIn),
    Procedure(ProcedureIn),
    Visit(VisitIn),
}

fn check(field: &str, v: &str, allowed: &[&str]) -> Result<()> {
    if allowed.contains(&v) {
        Ok(())
    } else {
        Err(Error::Invalid(format!("{field}: unknown value {v:?}")))
    }
}

impl RecordIn {
    pub fn kind(&self) -> &'static str {
        match self {
            RecordIn::Condition(_) => "condition",
            RecordIn::Medication(_) => "medication",
            RecordIn::Allergy(_) => "allergy",
            RecordIn::Immunization(_) => "immunization",
            RecordIn::Procedure(_) => "procedure",
            RecordIn::Visit(_) => "visit",
        }
    }

    pub fn table(&self) -> &'static str {
        match self {
            RecordIn::Medication(_) => "medication_statement",
            RecordIn::Visit(_) => "encounter",
            _ => self.kind(),
        }
    }

    pub fn common(&self) -> &Common {
        match self {
            RecordIn::Condition(r) => &r.common,
            RecordIn::Medication(r) => &r.common,
            RecordIn::Allergy(r) => &r.common,
            RecordIn::Immunization(r) => &r.common,
            RecordIn::Procedure(r) => &r.common,
            RecordIn::Visit(r) => &r.common,
        }
    }

    pub fn common_mut(&mut self) -> &mut Common {
        match self {
            RecordIn::Condition(r) => &mut r.common,
            RecordIn::Medication(r) => &mut r.common,
            RecordIn::Allergy(r) => &mut r.common,
            RecordIn::Immunization(r) => &mut r.common,
            RecordIn::Procedure(r) => &mut r.common,
            RecordIn::Visit(r) => &mut r.common,
        }
    }

    /// `MODELS[kind].model_validate(data)`.
    pub fn from_json(kind: &str, v: Value) -> Result<RecordIn> {
        let r = RecordIn::parse_json(kind, v)?;
        r.validate()?;
        Ok(r)
    }

    /// [`Self::from_json`] for a correction of `previous`, the stored version.
    pub fn from_correction(kind: &str, v: Value, previous: Option<&Map<String, Value>>) -> Result<RecordIn> {
        let r = RecordIn::parse_json(kind, v)?;
        r.validate_correction(previous)?;
        Ok(r)
    }

    /// The record of a kind read from JSON, not yet validated (a caller that mends it first, such as
    /// [`Self::drop_reversed_end`], validates it after).
    pub fn parse_json(kind: &str, v: Value) -> Result<RecordIn> {
        let invalid = |e: serde_json::Error| Error::Invalid(e.to_string());
        let r = match kind {
            "condition" => RecordIn::Condition(serde_json::from_value(v).map_err(invalid)?),
            "medication" => RecordIn::Medication(serde_json::from_value(v).map_err(invalid)?),
            "allergy" => RecordIn::Allergy(serde_json::from_value(v).map_err(invalid)?),
            "immunization" => RecordIn::Immunization(serde_json::from_value(v).map_err(invalid)?),
            "procedure" => RecordIn::Procedure(serde_json::from_value(v).map_err(invalid)?),
            "visit" => RecordIn::Visit(serde_json::from_value(v).map_err(invalid)?),
            other => return Err(Error::Invalid(format!("unknown record kind {other}"))),
        };
        Ok(r)
    }

    /// Drops an end before the start (a diagnosis, a medicine or a visit) from the columns and from
    /// the stored resource, so the record passes [`date_range::check`] and an export never says a date
    /// the columns do not. Returns the end field it dropped. An import uses it and holds the record
    /// for review; the approval of an item held before imports did so uses it too, so the two never
    /// differ.
    pub fn drop_reversed_end(&mut self) -> Option<&'static str> {
        let (end, resource) = match self {
            RecordIn::Condition(c) if date_range::reversed(c.onset, c.abatement) => {
                c.abatement = None;
                ("abatement", &mut c.common.fhir)
            }
            RecordIn::Medication(m) if date_range::reversed(m.started, m.stopped) => {
                m.stopped = None;
                ("stopped", &mut m.common.fhir)
            }
            RecordIn::Visit(v) if date_range::reversed(v.period_start, v.period_end) => {
                v.period_end = None;
                ("period_end", &mut v.common.fhir)
            }
            _ => return None,
        };
        if let Some(Value::Object(r)) = resource {
            let period = match end {
                "abatement" => {
                    r.shift_remove("abatementDateTime");
                    r.shift_remove("abatementPeriod");
                    None
                }
                "stopped" if r.get("resourceType").and_then(Value::as_str) == Some("MedicationStatement") => {
                    r.get_mut("effectivePeriod")
                }
                "stopped" => r.get_mut("dispenseRequest").and_then(|d| d.get_mut("validityPeriod")),
                _ => r.get_mut("period"),
            };
            if let Some(Value::Object(period)) = period {
                period.shift_remove("end");
            }
        }
        Some(end)
    }

    /// The Literal checks of the pydantic models.
    pub fn validate(&self) -> Result<()> {
        self.validate_correction(None)
    }

    /// [`Self::validate`] for a correction of `previous`: a visit whose start did not change keeps the
    /// day that was checked when it was saved.
    fn validate_correction(&self, previous: Option<&Map<String, Value>>) -> Result<()> {
        if let Some(s) = self
            .common()
            .sensitivity
            .iter()
            .find(|s| !SENSITIVITY.contains(&s.as_str()))
        {
            return Err(Error::Invalid(format!("sensitivity: unknown value {s:?}")));
        }
        match self {
            RecordIn::Condition(c) => {
                check(
                    "verification_status",
                    &c.verification_status,
                    &[
                        "provisional",
                        "confirmed",
                        "refuted",
                        "unconfirmed",
                        "differential",
                        "entered-in-error",
                    ],
                )?;
                date_range::check("condition", c.onset, c.abatement)
            }
            RecordIn::Medication(m) => {
                check("kind", &m.kind, &["medication", "supplement"])?;
                if m.codes.iter().flatten().any(|c| c.code.trim().is_empty()) {
                    return Err(Error::Invalid("codes: a coding needs a code".into()));
                }
                if let Some(d) = &m.decision {
                    check("decision", d, &DECISIONS)?;
                } else if m.decision_on.is_some() || m.decision_reason.as_deref().is_some_and(|r| !r.trim().is_empty())
                {
                    // the export carries a reason and a day only with their decision
                    return Err(Error::Invalid("decision: a reason or a day needs a decision".into()));
                }
                check("med_status", &m.med_status, &["active", "stopped", "on_hold"])?;
                if let Some(schedule) = &m.schedule {
                    schedule.validate()?;
                }
                date_range::check("medication", m.started, m.stopped)
            }
            RecordIn::Allergy(a) => match &a.criticality {
                Some(c) => check("criticality", c, &["low", "high", "unable-to-assess"]),
                None => Ok(()),
            },
            RecordIn::Immunization(i) => match i.dose_number {
                Some(n) if !valid_dose_number(n.into()) => Err(Error::Invalid(format!(
                    "dose_number: {n} is not a dose; give 1 to 99 or leave it empty"
                ))),
                _ => Ok(()),
            },
            RecordIn::Visit(v) => match v.period_start {
                None => Err(Error::Invalid("period_start: a visit needs the day it happened".into())),
                start => {
                    if let Some(status) = &v.visit_status {
                        check("visit_status", status, &VISIT_STATUSES)?;
                    }
                    if v.needs_planned_status() && !previous.is_some_and(|p| v.keeps_checked_start(p)) {
                        return Err(Error::Invalid(
                            "period_start: only a planned visit can have a future day".into(),
                        ));
                    }
                    date_range::check("visit", start, v.period_end)
                }
            },
            _ => Ok(()),
        }
    }

    /// Whether this correction preserves the identity of the condition or allergy attested to
    /// by the previous source. The caller still checks the source's attestation and authority.
    pub fn same_attested_identity(&self, previous: &Map<String, Value>) -> bool {
        let (field, text, system, code) = match self {
            Self::Condition(r) => ("text", &r.text, &r.code_system, &r.code),
            Self::Allergy(r) => ("substance", &r.substance, &r.code_system, &r.code),
            _ => return false,
        };
        let stored = |field| previous.get(field).and_then(Value::as_str);
        stored(field).map(str::trim) == Some(text.trim())
            && stored("code_system") == system.as_deref()
            && stored("code") == code.as_deref()
    }

    fn build_fhir(&self) -> Value {
        match self {
            RecordIn::Condition(r) => crate::fhir::condition(r),
            RecordIn::Medication(r) => crate::fhir::medication_statement(r),
            RecordIn::Allergy(r) => crate::fhir::allergy(r),
            RecordIn::Immunization(r) => crate::fhir::immunization(r),
            RecordIn::Procedure(r) => crate::fhir::procedure(r),
            RecordIn::Visit(r) => crate::fhir::encounter(r),
        }
    }

    /// The typed columns as JSON (the model dump without `fhir`), in model order.
    fn columns(&self) -> Result<Map<String, Value>> {
        let v = match self {
            RecordIn::Condition(r) => serde_json::to_value(r)?,
            RecordIn::Medication(r) => serde_json::to_value(r)?,
            RecordIn::Allergy(r) => serde_json::to_value(r)?,
            RecordIn::Immunization(r) => serde_json::to_value(r)?,
            RecordIn::Procedure(r) => serde_json::to_value(r)?,
            RecordIn::Visit(r) => serde_json::to_value(r)?,
        };
        let Value::Object(mut m) = v else {
            return Err(Error::Invalid("a record model is not an object".into()));
        };
        m.shift_remove("fhir");
        Ok(m)
    }
}

/// Writable typed fields plus the common timing and sensitivity fields. Linked document
/// handles are resolved separately by the caller.
pub fn editable_fields(kind: &str) -> Result<impl Iterator<Item = &'static str>> {
    let specific: &[&str] = match kind {
        "condition" => &[
            "text",
            "code_system",
            "code",
            "clinical_status",
            "verification_status",
            "onset",
            "abatement",
        ],
        "medication" => &[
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
            "decision",
            "decision_reason",
            "decision_on",
        ],
        "allergy" => &[
            "substance",
            "code_system",
            "code",
            "criticality",
            "reaction_text",
            "clinical_status",
            "verification_status",
        ],
        "immunization" => &["vaccine", "code_system", "code", "occurred", "dose_number", "lot"],
        "procedure" => &["text", "code_system", "code", "performed"],
        "visit" => &[
            "class",
            "provider_name",
            "period_start",
            "period_end",
            "reason_text",
            "prep",
            "visit_status",
            "outcome",
        ],
        _ => return Err(Error::Invalid("Unknown record kind.".into())),
    };
    Ok(specific.iter().copied().chain(["effective_at", "sensitivity"]))
}

pub const CONDITION_STATUSES: &[&str] = &["active", "recurrence", "relapse", "inactive", "remission", "resolved"];
pub const ALLERGY_STATUSES: &[&str] = &["active", "inactive", "resolved"];

/// Validate a reviewed add or correction from its explicit fields. The previous version comes
/// from the scoped reader. Unmentioned fields survive, and null clears a nullable field.
pub fn prepare_record_patch(
    kind: &str,
    profile_id: Uuid,
    previous: Option<&Map<String, Value>>,
    patch: &Map<String, Value>,
) -> Result<RecordIn> {
    let invalid = || Error::Invalid("Invalid record fields.".into());
    let fields: Vec<_> = editable_fields(kind)?.collect();
    if patch.is_empty() || patch.keys().any(|key| !fields.contains(&key.as_str())) {
        return Err(invalid());
    }
    let stored = |field: &str| previous.and_then(|row| row.get(field));
    let mut merged: Map<String, Value> = fields
        .into_iter()
        .filter_map(|field| stored(field).map(|value| (field.to_owned(), value.clone())))
        .collect();
    for (field, value) in patch {
        let valid = match (field.as_str(), value) {
            (_, Value::Null) => field != "period_start",
            ("effective_at" | "period_start" | "period_end", Value::String(time)) => {
                DateTime::parse_from_rfc3339(time).is_ok()
            }
            (
                "onset" | "abatement" | "started" | "stopped" | "occurred" | "performed" | "decision_on",
                Value::String(date),
            ) => NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .is_ok_and(|parsed| parsed.format("%Y-%m-%d").to_string() == *date),
            ("clinical_status", Value::String(status)) => {
                let allowed = if kind == "condition" {
                    CONDITION_STATUSES
                } else {
                    ALLERGY_STATUSES
                };
                allowed.contains(&status.as_str()) || stored(field) == Some(value)
            }
            ("verification_status", Value::String(status)) if kind == "allergy" => {
                crate::fhir::ALLERGY_VERIFICATION.contains(&status.as_str()) || stored(field) == Some(value)
            }
            ("visit_status", Value::String(status)) => VISIT_STATUSES.contains(&status.as_str()),
            ("dose_number", _) => value.as_i64().is_some_and(valid_dose_number),
            ("codes", Value::Array(codes)) => codes.iter().all(valid_med_code),
            (_, Value::String(text)) => valid_patch_text(text),
            _ => true, // The typed model checks types, enum values and nested sensitivity.
        };
        if !valid {
            return Err(invalid());
        }
        merged.insert(field.clone(), value.clone());
    }
    merged.insert("profile_id".into(), serde_json::json!(profile_id));
    // an end before the start says which dates, so the caller can name them
    RecordIn::from_correction(kind, Value::Object(merged), previous).map_err(|e| match e {
        e @ Error::DateRange { .. } => e,
        _ => invalid(),
    })
}

fn valid_med_code(value: &Value) -> bool {
    value.as_object().is_some_and(|code| {
        code.iter().all(|(key, value)| match key.as_str() {
            "code" => value.as_str().is_some_and(valid_patch_text),
            "system" | "display" => value.is_null() || value.as_str().is_some_and(valid_patch_text),
            _ => false,
        })
    })
}

fn valid_patch_text(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= 500 && !text.contains('\0')
}

/// The SQL type a record column is cast to from its JSON text (`jsonb_populate_record` would need
/// a composite type per table; the casts keep one statement for every kind).
fn sql_type(column: &str) -> &'static str {
    match column {
        "profile_id" => "uuid",
        "effective_at" | "period_start" | "period_end" => "timestamptz",
        "sensitivity" => "text[]",
        "onset" | "abatement" | "started" | "stopped" | "occurred" | "performed" | "decision_on" => "date",
        "dose_number" => "int",
        "codes" | "schedule" => "jsonb",
        _ => "text",
    }
}

pub struct RecordOptions<'a> {
    pub accepted_by: &'a str,
    pub status: &'a str,
    pub supersedes: Option<Uuid>,
}

impl<'a> RecordOptions<'a> {
    pub fn new(accepted_by: &'a str) -> Self {
        RecordOptions {
            accepted_by,
            status: "current",
            supersedes: None,
        }
    }
}

/// Save a record version under the profile's record-writer lock of its table
/// ([`crate::lock_set::lock_record_writers`]), held until the caller's transaction ends: a check that
/// compares saved records (an archive batch's citation links) and holds that lock sees no new version
/// appear before it commits. Outside a transaction the save runs in its own.
pub async fn add_record(
    conn: &mut PgConnection,
    record: &RecordIn,
    src: &SrcRef,
    opts: RecordOptions<'_>,
) -> Result<Committed> {
    record.validate()?;
    save_record(conn, record, src, opts).await
}

/// [`add_record`] for a record its caller has validated.
async fn save_record(
    conn: &mut PgConnection,
    record: &RecordIn,
    src: &SrcRef,
    opts: RecordOptions<'_>,
) -> Result<Committed> {
    if !ACCEPTED_BY.contains(&opts.accepted_by) {
        return Err(Error::Invalid(format!(
            "accepted_by: unknown value {:?}",
            opts.accepted_by
        )));
    }
    let profile_id = record.common().profile_id;
    if conn.is_in_transaction() {
        crate::lock_set::lock_record_writers(&mut *conn, profile_id, &[record.table()]).await?;
        return insert_record(conn, record, src, opts).await;
    }
    let mut tx = conn.begin().await?;
    crate::lock_set::lock_record_writers(&mut tx, profile_id, &[record.table()]).await?;
    let committed = insert_record(&mut tx, record, src, opts).await?;
    tx.commit().await?;
    Ok(committed)
}

async fn insert_record(
    conn: &mut PgConnection,
    record: &RecordIn,
    src: &SrcRef,
    opts: RecordOptions<'_>,
) -> Result<Committed> {
    let profile_id = record.common().profile_id;
    let src = match src {
        SrcRef::New(s) if s.profile_id.is_none() => SrcRef::New(SrcIn {
            profile_id: Some(profile_id),
            ..s.clone()
        }),
        other => other.clone(),
    };
    let src_id = ensure_src(&mut *conn, &src, Some(profile_id)).await?;
    let mut resource = record.common().fhir.clone().unwrap_or_else(|| record.build_fhir());
    match record {
        RecordIn::Medication(m) => crate::fhir::set_medication_decision(&mut resource, m),
        // Review can change the status while keeping the rest of the received Encounter. A status
        // that already says the same (`in-progress` for a completed visit) or one we do not map
        // (`unknown`, unlisted, or missing) stays as received.
        RecordIn::Visit(v)
            if v.visit_status.is_some()
                && v.common.fhir.is_some()
                && resource.is_object()
                && crate::fhir::visit_status_of(resource["status"].as_str())
                    .is_some_and(|received| v.visit_status.as_deref() != Some(received)) =>
        {
            resource["status"] = Value::from(crate::fhir::encounter_status(v));
        }
        _ => {}
    }
    let cols = record.columns()?;
    // One jsonb parameter holds the typed columns; each is read back with its SQL type.
    let mut names: Vec<&str> = cols.keys().map(String::as_str).collect();
    // Always named, so an absent schedule is written as null: a writer that leaves the column out is an
    // older server, and the database keeps the replaced version's days and times for it (migration 1872).
    if matches!(record, RecordIn::Medication(_)) && !cols.contains_key("schedule") {
        names.push("schedule");
    }
    let values: Vec<String> = names
        .iter()
        .map(|c| match sql_type(c) {
            "text[]" => format!("array(select jsonb_array_elements_text($1->'{c}'))"),
            "jsonb" => format!("$1->'{c}'"),
            t => format!("($1->>'{c}')::{t}"),
        })
        .collect();
    let sql = format!(
        "insert into {} ({}, src_id, accepted_by, status, supersedes, fhir) values ({}, $2, $3, $4, $5, $6) returning id",
        record.table(),
        names.join(", "),
        values.join(", ")
    );
    let id: Uuid = sqlx::query_scalar(AssertSqlSafe(sql.as_str()))
        .bind(Value::Object(cols.clone()))
        .bind(&src_id)
        .bind(opts.accepted_by)
        .bind(opts.status)
        .bind(opts.supersedes)
        .bind(&resource)
        .fetch_one(conn)
        .await?;
    Ok(Committed { id, src_id })
}

/// A correction: the new version replaces the old one, which becomes superseded.
pub async fn supersede_record(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &RecordIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
) -> Result<Committed> {
    supersede_record_with_decision(conn, old_id, new, src, accepted_by, reason, true).await
}

/// An update of a record from its source. The new version keeps the sensitive labels of the old one and adds its own
/// (`lifecycle::labels_kept`). Only a correction by a person takes a label off. When the old version was withdrawn, it
/// stays withdrawn and the new one comes after it: the person who approves the update decides that.
pub async fn supersede_record_from_source(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &RecordIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
) -> Result<Committed> {
    replace_record(conn, old_id, new, src, accepted_by, reason, true, true).await
}

/// Version a record. An explicit decision patch is authoritative, including a null that clears it.
/// Legacy full-record writers carry the previous decision when the replacement has no decision fields.
pub async fn supersede_record_with_decision(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &RecordIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
    retain_decision: bool,
) -> Result<Committed> {
    replace_record(conn, old_id, new, src, accepted_by, reason, retain_decision, false).await
}

/// A new version of a medicine that says nothing of the decision (a source update, a correction from a form without
/// it) keeps the one that the person recorded on the version `old`.
fn keep_decision(new: &mut RecordIn, old: &Map<String, Value>) {
    let RecordIn::Medication(m) = new else {
        return;
    };
    if m.decision.is_some() || m.decision_reason.is_some() || m.decision_on.is_some() {
        return;
    }
    let text = |k: &str| old.get(k).and_then(Value::as_str).map(str::to_string);
    m.decision = text("decision");
    m.decision_reason = text("decision_reason");
    m.decision_on = text("decision_on").and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok());
}

#[allow(clippy::too_many_arguments)]
async fn replace_record(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &RecordIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
    retain_decision: bool,
    keep_labels: bool,
) -> Result<Committed> {
    let table = new.table();
    // One transaction (a savepoint inside the caller's), as in `supersede_observation`.
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    // The profile comes before the record, as a deletion takes them: the new version refers to the profile,
    // and the other way round the two wait for each other until the server aborts one.
    if !crate::access::lock_profile_for_key_share(&mut tx, new.common().profile_id).await? {
        return Err(Error::NotFound("No such record.".into()));
    }
    // The writer lock comes before the row lock, as an archive batch takes them: the other way round
    // the two wait for each other until the server aborts one.
    crate::lock_set::lock_record_writers(&mut tx, new.common().profile_id, &[table]).await?;
    if keep_labels
        && let Some((last, labels)) = lifecycle::last_withdrawn(&mut tx, table, old_id, new.common().profile_id).await?
    {
        let mut record = new.clone();
        record.common_mut().sensitivity = lifecycle::labels_added(labels, &new.common().sensitivity);
        if retain_decision && matches!(record, RecordIn::Medication(_)) {
            let old: sqlx::types::Json<Map<String, Value>> = sqlx::query_scalar(
                "select jsonb_build_object('decision', decision, 'decision_reason', decision_reason, \
                 'decision_on', decision_on) from medication_statement where id = $1",
            )
            .bind(last)
            .fetch_one(&mut *tx)
            .await?;
            keep_decision(&mut record, &old);
        }
        let options = RecordOptions {
            accepted_by,
            status: "current",
            supersedes: Some(last),
        };
        let committed = add_record(&mut tx, &record, src, options).await?;
        tx.commit().await?;
        return Ok(committed);
    }
    let old = lifecycle::lock_current(&mut tx, table, old_id).await?;
    if old.get("profile_id").and_then(Value::as_str) != Some(new.common().profile_id.to_string().as_str()) {
        return Err(Error::Lifecycle(
            "a correction cannot move a record to another profile".into(),
        ));
    }
    lifecycle::mark_superseded(&mut tx, table, old_id, Some(reason)).await?;
    // the recorded decision follows the medicine to its new version, as the label photos below do
    let carried;
    let new = if retain_decision && matches!(new, RecordIn::Medication(_)) {
        let mut record = new.clone();
        keep_decision(&mut record, &old);
        carried = record;
        &carried
    } else {
        new
    };
    let labelled;
    let new = if keep_labels {
        let mut record = new.clone();
        record.common_mut().sensitivity = lifecycle::labels_kept(&old, &new.common().sensitivity)?;
        labelled = record;
        &labelled
    } else {
        new
    };
    new.validate_correction(Some(&old))?;
    let committed = save_record(
        &mut tx,
        new,
        src,
        RecordOptions {
            accepted_by,
            status: "current",
            supersedes: Some(old_id),
        },
    )
    .await?;
    if table == "medication_statement" {
        // the label photos follow the record to its new version
        sqlx::query(
            "insert into medication_label (medication_id, document_id, created_at) \
             select $2, document_id, created_at from medication_label where medication_id = $1",
        )
        .bind(old_id)
        .bind(committed.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(committed)
}

/// Link a stored document (a label photo) to a medicine or supplement version.
pub async fn add_label(conn: &mut PgConnection, medication_id: Uuid, document_id: Uuid) -> Result<()> {
    sqlx::query("insert into medication_label (medication_id, document_id) values ($1, $2) on conflict do nothing")
        .bind(medication_id)
        .bind(document_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// The label photos of each medication version, newest first, leaving out retracted documents:
/// `(medication_id, [document_id])`.
pub async fn labels_of(conn: &mut PgConnection, medication_ids: &[Uuid]) -> Result<Vec<(Uuid, Vec<Uuid>)>> {
    labels_of_at(conn, medication_ids, None).await
}

async fn labels_of_at(
    conn: &mut PgConnection,
    medication_ids: &[Uuid],
    cutoff: Option<DateTime<Utc>>,
) -> Result<Vec<(Uuid, Vec<Uuid>)>> {
    Ok(sqlx::query_as(
        "select l.medication_id, array_agg(l.document_id order by l.created_at desc, l.document_id) \
         from medication_label l join document d on d.id = l.document_id \
         where l.medication_id = any($1) and d.status = 'active' \
         and ($2::timestamptz is null or l.created_at <= $2) group by l.medication_id",
    )
    .bind(medication_ids)
    .bind(cutoff)
    .fetch_all(conn)
    .await?)
}

/// Label photos that the caller can open on this profile.
pub async fn visible_labels(
    conn: &mut PgConnection,
    permission: &Permission,
    medication_ids: &[Uuid],
) -> Result<Vec<(Uuid, Vec<Uuid>)>> {
    visible_labels_at(conn, permission, medication_ids, None).await
}

/// Label photos from links already present at the cutoff, using current document permissions.
pub async fn visible_labels_at(
    conn: &mut PgConnection,
    permission: &Permission,
    medication_ids: &[Uuid],
    cutoff: Option<DateTime<Utc>>,
) -> Result<Vec<(Uuid, Vec<Uuid>)>> {
    let mut labels = labels_of_at(conn, medication_ids, cutoff).await?;
    for (_, documents) in &mut labels {
        let mut visible = Vec::with_capacity(documents.len());
        for &document_id in documents.iter() {
            if crate::documents::file_opens(conn, permission, document_id).await? {
                visible.push(document_id);
            }
        }
        *documents = visible;
    }
    Ok(labels)
}

pub async fn retract_record(conn: &mut PgConnection, kind: &str, record_id: Uuid, reason: &str) -> Result<()> {
    lifecycle::retract(conn, table_of(kind)?, record_id, reason).await
}

pub async fn get_record(conn: &mut PgConnection, kind: &str, record_id: Uuid) -> Result<Option<Map<String, Value>>> {
    let row = sqlx::query(AssertSqlSafe(format!(
        "select * from {} where id = $1",
        table_of(kind)?
    )))
    .bind(record_id)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(pyjson::row_to_json).transpose()
}

/// Without the rows a caller who reads no sensitive record may not read because of a later version
/// ([`lifecycle::closed_versions`]). A current row has no later version.
async fn without_closed(
    conn: &mut PgConnection,
    table: &str,
    mut rows: Vec<sqlx::postgres::PgRow>,
    include_sensitive: bool,
) -> Result<Vec<sqlx::postgres::PgRow>> {
    use sqlx::Row;
    if include_sensitive {
        return Ok(rows);
    }
    let mut replaced: Vec<Uuid> = Vec::new();
    for row in &rows {
        if row.try_get::<&str, _>("status")? != "current" {
            replaced.push(row.try_get("id")?);
        }
    }
    let closed = lifecycle::closed_versions(conn, table, &replaced, |_| false).await?;
    if !closed.is_empty() {
        rows.retain(|row| row.try_get("id").is_ok_and(|id: Uuid| !closed.contains(&id)));
    }
    Ok(rows)
}

/// Read one version on this profile. Unavailable and sensitive versions have the same result.
pub async fn get_record_for_profile(
    conn: &mut PgConnection,
    kind: &str,
    record_id: Uuid,
    profile_id: Uuid,
    include_sensitive: bool,
) -> Result<Option<Map<String, Value>>> {
    let table = table_of(kind)?;
    let row = sqlx::query(AssertSqlSafe(format!(
        "select * from {table} where id = $1 and profile_id = $2 and ($3 or sensitivity = '{{}}')"
    )))
    .bind(record_id)
    .bind(profile_id)
    .bind(include_sensitive)
    .fetch_all(&mut *conn)
    .await?;
    let row = without_closed(conn, table, row, include_sensitive).await?;
    row.first().map(pyjson::row_to_json).transpose()
}

pub async fn record_history(conn: &mut PgConnection, kind: &str, record_id: Uuid) -> Result<Vec<Map<String, Value>>> {
    lifecycle::history(conn, table_of(kind)?, record_id).await
}

/// Visible records of one kind for a profile (current view, or as of a past moment).
pub async fn list_records(
    conn: &mut PgConnection,
    kind: &str,
    profile_id: Uuid,
    as_of: Option<DateTime<Utc>>,
    include_sensitive: bool,
) -> Result<Vec<Map<String, Value>>> {
    let table = table_of(kind)?;
    let sql = format!(
        "select * from {table} where profile_id = $1 and {} and ($3 or sensitivity = '{{}}') order by recorded_at desc, id",
        lifecycle::visible_sql("", "$2")
    );
    let rows = sqlx::query(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(as_of)
        .bind(include_sensitive)
        .fetch_all(&mut *conn)
        .await?;
    let rows = without_closed(conn, table, rows, include_sensitive).await?;
    rows.iter().map(pyjson::row_to_json).collect()
}

/// Read approved versions in recorded order, without requiring a current successor to find history.
pub async fn list_record_versions(
    conn: &mut PgConnection,
    kind: &str,
    profile_id: Uuid,
    as_of: Option<DateTime<Utc>>,
    include_sensitive: bool,
    view: lifecycle::VersionView,
) -> Result<Vec<Map<String, Value>>> {
    let table = table_of(kind)?;
    let predicate = view.predicate("$2");
    let rows = sqlx::query(AssertSqlSafe(format!(
        "select * from {table} where profile_id = $1 and {predicate} \
         and ($3 or sensitivity = '{{}}') order by recorded_at desc, id"
    )))
    .bind(profile_id)
    .bind(as_of)
    .bind(include_sensitive)
    .fetch_all(&mut *conn)
    .await?;
    let rows = without_closed(conn, table, rows, include_sensitive).await?;
    rows.iter()
        .map(|row| {
            use sqlx::Row;
            let mut data = pyjson::row_to_json(row)?;
            if lifecycle::left_after(row.try_get("superseded_at")?, as_of) {
                data["status"] = Value::String("current".into());
                data["status_reason"] = Value::Null;
                data["superseded_at"] = Value::Null;
            }
            Ok(data)
        })
        .collect()
}

fn date_of(row: &Map<String, Value>, key: &str) -> Option<NaiveDate> {
    row.get(key)
        .and_then(Value::as_str)
        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
}

/// Medications taken on a date: med_status active, or started <= on < stopped.
/// `on` defaults to the date of `as_of`, else today (UTC). `kind`: medication | supplement.
pub async fn active_medications(
    conn: &mut PgConnection,
    profile_id: Uuid,
    on: Option<NaiveDate>,
    as_of: Option<DateTime<Utc>>,
    kind: Option<&str>,
    include_sensitive: bool,
) -> Result<Vec<Map<String, Value>>> {
    let on = on
        .or(as_of.map(|a| a.date_naive()))
        .unwrap_or_else(|| Utc::now().date_naive());
    let rows = list_records(conn, "medication", profile_id, as_of, include_sensitive).await?;
    let mut out: Vec<Map<String, Value>> = rows
        .into_iter()
        .filter(|r| kind.is_none_or(|k| r.get("kind").and_then(Value::as_str) == Some(k)))
        .filter(|r| {
            let started = date_of(r, "started");
            let stopped = date_of(r, "stopped");
            let status = r.get("med_status").and_then(Value::as_str).unwrap_or_default();
            let started_ok = started.is_none_or(|s| s <= on);
            let stopped_ok = stopped.is_none_or(|s| s > on);
            (status == "active" && started_ok && stopped_ok)
                || (status != "on_hold" && started.is_some() && started_ok && stopped.is_some() && stopped_ok)
        })
        .collect();
    let key = |r: &Map<String, Value>| {
        (
            r.get("name").and_then(Value::as_str).unwrap_or_default().to_lowercase(),
            r.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
        )
    };
    out.sort_by_key(key);
    Ok(out)
}

#[cfg(test)]
mod schedule_tests {
    use super::MedSchedule;

    fn sched(days: &[&str], times: &[&str]) -> MedSchedule {
        MedSchedule {
            days: days.iter().map(|d| d.to_string()).collect(),
            times: times.iter().map(|t| t.to_string()).collect(),
        }
    }

    #[test]
    fn a_schedule_names_known_days_in_order_and_clock_times() {
        assert!(sched(&["mon", "fri"], &["08:00", "23:59"]).validate().is_ok());
        assert!(sched(&[], &["00:00"]).validate().is_ok());
        assert!(sched(&["sun"], &[]).validate().is_ok());
        for bad in [
            sched(&[], &[]),
            sched(&["fri", "mon"], &[]),
            sched(&["mon", "mon"], &[]),
            sched(&["monday"], &[]),
            sched(&[], &["8:00"]),
            sched(&[], &["24:00"]),
            sched(&[], &["12:60"]),
            sched(&[], &["+1:00"]),
            sched(&[], &["20:00", "08:00"]),
            sched(&[], &["08:00", "08:00"]),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }
}
