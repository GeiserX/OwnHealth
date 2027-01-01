//! Observation commit API: insert, supersede, retract, confirm, query (`core/observations.py`).
//!
//! Every observation needs a source (`SrcIn` or an existing src id). The printed fields are the
//! truth layer and never change; the derived fields (loinc, unit_ucum, value_canonical,
//! interpretation) come from the normalizer (lane A) and carry `derivation_version`.

use std::collections::HashSet;

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::AssertSqlSafe;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::access::Permission;
use crate::error::{Error, Result};
use crate::issuer::group_without_issuer;
use crate::lifecycle;
use crate::provenance::{SrcRef, ensure_src};
use crate::pyjson::{self, row};
use crate::text::is_absent_unit;

pub const CATEGORIES: [&str; 5] = ["laboratory", "vital-signs", "survey", "exam", "activity"];
pub const SOURCE_KINDS: [&str; 5] = ["clinical", "consumer", "device", "self_reported", "agent_written"];
pub const ACCEPTED_BY: [&str; 3] = ["auto", "person", "import"];
pub const SENSITIVITY: [&str; 3] = ["mental_health", "reproductive", "sexual_health"];
pub const COMPARATORS: [&str; 4] = ["<", "<=", ">", ">="];
pub const INTERPRETATIONS: [&str; 6] = ["L", "N", "H", "LL", "HH", "A"];
pub const EFFECTIVE_PRECISIONS: [&str; 3] = ["date", "exact", "unspecified"];

/// The read scope required for a stored observation category.
pub fn category_scope(category: &str) -> &'static str {
    match category {
        "vital-signs" | "survey" | "exam" => "read:vitals",
        "activity" => "read:wearables",
        _ => "read:labs",
    }
}

/// Whether an observation's effective time carries an exact clock time with offset, a calendar
/// date only, or legacy unspecified precision (rows stored before migration 1310).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectivePrecision {
    Date,
    Exact,
    #[default]
    Unspecified,
}

impl EffectivePrecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Date => "date",
            Self::Exact => "exact",
            Self::Unspecified => "unspecified",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "date" => Some(Self::Date),
            "exact" => Some(Self::Exact),
            "unspecified" => Some(Self::Unspecified),
            _ => None,
        }
    }
}

/// When a fact happened, exactly as a writer will store it: the instant with its offset, the
/// precision, and for a date-only row the calendar date. `commit_observation` derives the stored
/// `effective_date` from this value, and the normalizer judges reference bands on
/// [`EffectiveTiming::calendar_date`], so a writer that holds one timing cannot judge one date and
/// store another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveTiming {
    at: DateTime<FixedOffset>,
    precision: EffectivePrecision,
    date: Option<NaiveDate>,
}

impl EffectiveTiming {
    /// An exact instant: the stored date is the calendar date at the instant's own offset.
    pub fn exact(at: DateTime<FixedOffset>) -> Self {
        EffectiveTiming {
            at,
            precision: EffectivePrecision::Exact,
            date: None,
        }
    }

    /// A calendar date only, kept at `at` (writers use noon UTC of the date).
    pub fn date_only(at: DateTime<FixedOffset>, date: NaiveDate) -> Self {
        EffectiveTiming {
            at,
            precision: EffectivePrecision::Date,
            date: Some(date),
        }
    }

    /// Legacy and import precision: no calendar date is stored, so readers use the UTC date.
    pub fn unspecified(at: DateTime<FixedOffset>) -> Self {
        EffectiveTiming {
            at,
            precision: EffectivePrecision::Unspecified,
            date: None,
        }
    }

    /// `at` with `precision`; a date-only timing keeps the calendar date of `at` at its offset.
    pub fn new(at: DateTime<FixedOffset>, precision: EffectivePrecision) -> Self {
        match precision {
            EffectivePrecision::Exact => Self::exact(at),
            EffectivePrecision::Date => Self::date_only(at, at.date_naive()),
            EffectivePrecision::Unspecified => Self::unspecified(at),
        }
    }

    pub fn at(&self) -> DateTime<FixedOffset> {
        self.at
    }

    pub fn precision(&self) -> EffectivePrecision {
        self.precision
    }

    /// The `effective_date` column a commit with this timing writes.
    pub fn stored_date(&self) -> Option<NaiveDate> {
        match self.precision {
            EffectivePrecision::Date => Some(self.date.unwrap_or_else(|| self.at.date_naive())),
            EffectivePrecision::Exact => Some(self.at.date_naive()),
            EffectivePrecision::Unspecified => None,
        }
    }

    /// The calendar date every reader sees once this timing is stored (`Observation::local_date`).
    pub fn calendar_date(&self) -> NaiveDate {
        self.stored_date()
            .unwrap_or_else(|| self.at.with_timezone(&Utc).date_naive())
    }
}

/// Where a lab row's numeric reference bounds come from. It decides whether a band picked from the
/// printed range may replace them and whether a text value keeps them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoundsSource {
    /// Sent by the source (FHIR `referenceRange.low/high`), or none sent. They are stored exactly as
    /// received whatever the value is, never re-picked from the printed text, and they judge only a
    /// number in their own unit when they are in order.
    Received,
    /// Typed by hand as a range on a hand-entry or agent form.
    Typed,
    /// Picked by us from the printed range. They follow the band the row is judged on, and a text
    /// value carries none.
    Printed,
}

/// What a lab row's reference range is read with, stored on the row so that every writer and
/// rederive read it the same way: where its bounds come from, the unit the range and its bounds
/// belong to (none when the row printed no unit), and the language its text is read in. A correction
/// that keeps the range keeps its basis; a new range brings its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefBasis {
    pub source: BoundsSource,
    #[serde(default)]
    pub unit: Option<String>,
    pub lang: String,
    /// When true, the retained `printed_ref_range` is evidence only (e.g. after an archive
    /// analyte change or a FHIR endpoint scale conflict) and never judges the row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inactive: bool,
    /// When true, the stored bounds are evidence only for now (issue 532): every range they can come
    /// from is for a sex or an age this profile is known not to have, or was sent with its ends on two
    /// scales. Every re-derivation decides it again, so a corrected profile takes it away.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unfit: bool,
    /// When true, the row was judged on the general band of a range that also has a band for
    /// pregnancy, with no pregnancy recorded: the judgment assumes the person is not pregnant
    /// (issue 432). A pregnancy recorded later makes `rederive` drop that judgment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub assumed_not_pregnant: bool,
    /// When true, the source sent a range for pregnancy, or one for people who are not pregnant,
    /// with the received bounds (issue 432). It
    /// belongs to the resource, so it survives every re-derivation: whatever the pregnancy record
    /// says on the row's date decides each time whether the bounds judge, assume, or stay unjudged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pregnancy_range_sent: bool,
    /// When true, the row's `loinc` and `alias_group` were explicitly chosen by a reviewer (e.g.
    /// archive approval identity edit or proposal accept) and are preserved across `rederive`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_identity: bool,
    /// Authoritative UCUM unit carried from a received FHIR value (or reviewer `unit_ucum` edit)
    /// when `printed_unit` alone does not resolve to the same unit, so later corrections that
    /// change provenance without editing the unit keep reading the value's UCUM code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried_ucum: Option<String>,
    /// When true, an archive approval explicitly re-expressed the row into `carried_ucum` while
    /// keeping the paper's `printed_unit` as evidence; display and FHIR export show `carried_ucum`
    /// only when this flag is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reexpressed: bool,
    /// When true, a reviewer explicitly cleared both `printed_unit` and `unit_ucum` on a received
    /// FHIR row, so `explicit_ucum` returns `None` instead of reviving the sent FHIR code on
    /// trend, rules, or rederive while leaving `source_fhir` untouched.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unit_cleared: bool,
    /// When true, `unit` is a display-only label that was neither received with a UCUM code nor
    /// resolved to UCUM during normalization, so FHIR export emits `unit` without `system` or
    /// `code`. False (omitted from JSON) for confirmed UCUM codes and unitless bases.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unit_display_only: bool,
    /// When true, the row's `method` was explicitly chosen by a reviewer in `ObservationEdit`, so
    /// `rederive` preserves it rather than dropping it via `source_method` when it matches a unit
    /// note such as `(calc)`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_method: bool,
    /// When true, the row's `method` was not the source's: an alias, a method word in the printed
    /// name or a note in the printed unit gave it. Replay and corrections then derive it again from
    /// the alias, name and unit in force instead of passing it back as the source's (issue 397).
    /// False (omitted) for a method the source sent, a reviewer chose, or a row stored before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub method_derived: bool,
}

impl RefBasis {
    /// Whether the source sent a range for pregnancy beside these received bounds: the resource's
    /// bit, or a judgement stored before the bit existed that assumed no pregnancy (issue 432).
    pub fn pregnancy_range_sent_beside(&self) -> bool {
        self.pregnancy_range_sent || self.assumed_not_pregnant
    }
}

fn laboratory() -> String {
    "laboratory".into()
}

fn clinical() -> String {
    "clinical".into()
}

/// One observation to commit. Field order is the pydantic model's, so `serde_json::to_value`
/// equals `ObservationIn.model_dump(mode="json")` (decimals as strings, datetimes with `Z`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationIn {
    pub profile_id: Uuid,
    #[serde(default = "laboratory")]
    pub category: String,
    #[serde(default = "clinical")]
    pub source_kind: String,
    // truth layer
    pub printed_name: String,
    pub printed_value: String,
    #[serde(default)]
    pub printed_unit: Option<String>,
    #[serde(default)]
    pub printed_ref_range: Option<String>,
    #[serde(default)]
    pub printed_flag: Option<String>,
    // parsed
    #[serde(default, with = "pyjson::opt_decimal")]
    pub value_num: Option<Decimal>,
    #[serde(default)]
    pub value_cmp: Option<String>,
    #[serde(default)]
    pub value_text: Option<String>,
    #[serde(default)]
    pub value_code: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default, with = "pyjson::opt_decimal")]
    pub ref_low: Option<Decimal>,
    #[serde(default, with = "pyjson::opt_decimal")]
    pub ref_high: Option<Decimal>,
    #[serde(default)]
    pub ref_applies: Option<Value>,
    /// What the reference range is read with ([`RefBasis`]); lane A sets it on every lab row it judges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_basis: Option<RefBasis>,
    #[serde(default)]
    pub specimen: Option<String>,
    // derived
    #[serde(default)]
    pub loinc: Option<String>,
    pub alias_group: String,
    #[serde(default)]
    pub unit_ucum: Option<String>,
    #[serde(default, with = "pyjson::opt_decimal")]
    pub value_canonical: Option<Decimal>,
    #[serde(default)]
    pub unit_canonical: Option<String>,
    #[serde(default)]
    pub interpretation: Option<String>,
    pub derivation_version: String,
    // time and links
    #[serde(with = "pyjson::datetime")]
    pub effective_at: DateTime<FixedOffset>,
    #[serde(default)]
    pub document_id: Option<Uuid>,
    #[serde(default)]
    pub candidate_row_id: Option<Uuid>,
    #[serde(default)]
    pub report_key: Option<String>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
    /// The resource a structured source sent, as sent ([`crate::fhir::Received`]: a reviewer's
    /// edits are recorded beside it); none for a row built from its columns. The stored resource is
    /// built from it and the row (`fhir::stored_observation`), and it is kept as the row's
    /// `source_fhir` exactly as sent.
    #[serde(default)]
    pub fhir: Option<crate::fhir::Received>,
}

impl ObservationIn {
    /// Outside the laboratory, a row whose code is a placeholder (`-`, `--`, `.`) has no code (issue
    /// 593). A laboratory row keeps the text for its judge, which refuses a code it cannot read.
    pub fn drop_placeholder_code(&mut self) {
        if self.category != "laboratory" && is_absent_unit(self.unit_ucum.as_deref()) {
            self.unit_ucum = None;
        }
    }

    /// The Literal checks of the pydantic model.
    pub fn validate(&self) -> Result<()> {
        let bad = |field: &str, v: &str| Err(Error::Invalid(format!("{field}: unknown value {v:?}")));
        if !CATEGORIES.contains(&self.category.as_str()) {
            return bad("category", &self.category);
        }
        if !SOURCE_KINDS.contains(&self.source_kind.as_str()) {
            return bad("source_kind", &self.source_kind);
        }
        if let Some(c) = &self.value_cmp
            && !COMPARATORS.contains(&c.as_str())
        {
            return bad("value_cmp", c);
        }
        if let Some(i) = &self.interpretation
            && !INTERPRETATIONS.contains(&i.as_str())
        {
            return bad("interpretation", i);
        }
        if let Some(s) = self.sensitivity.iter().find(|s| !SENSITIVITY.contains(&s.as_str())) {
            return bad("sensitivity", s);
        }
        Ok(())
    }

    /// Drop the reference range and everything derived from it: the numeric bounds and the
    /// interpretation of a numeric value, which only a range can give. A non-numeric value keeps
    /// its interpretation, since a printed qualitative result can carry one without a range.
    /// Returns whether the interpretation changed.
    pub fn clear_reference_range(&mut self) -> bool {
        self.printed_ref_range = None;
        self.ref_low = None;
        self.ref_high = None;
        self.ref_applies = None;
        self.ref_basis = None;
        self.value_num.is_some() && self.interpretation.take().is_some()
    }

    /// `ObservationIn.model_validate(dict)`.
    pub fn from_json(v: Value) -> Result<ObservationIn> {
        let obs: ObservationIn = serde_json::from_value(v).map_err(|e| Error::Invalid(e.to_string()))?;
        obs.validate()?;
        Ok(obs)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    pub id: Uuid,
    pub src_id: String,
}

/// An observation row as stored. `Serialize` gives the JSON FastAPI sent for the row dict
/// (decimals per `decimal_json`, timestamps per `py_isoformat`).
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct Observation {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub category: String,
    pub document_id: Option<Uuid>,
    pub candidate_row_id: Option<Uuid>,
    pub source_kind: String,
    pub printed_name: String,
    pub printed_value: String,
    pub printed_unit: Option<String>,
    pub printed_ref_range: Option<String>,
    pub printed_flag: Option<String>,
    #[serde(serialize_with = "row::decimal")]
    pub value_num: Option<Decimal>,
    pub value_cmp: Option<String>,
    pub value_text: Option<String>,
    pub value_code: Option<String>,
    pub method: Option<String>,
    #[serde(serialize_with = "row::decimal")]
    pub ref_low: Option<Decimal>,
    #[serde(serialize_with = "row::decimal")]
    pub ref_high: Option<Decimal>,
    pub ref_applies: Option<Value>,
    /// What the reference range is read with; none on rows stored before migration 1803.
    #[serde(skip_serializing)]
    #[sqlx(default)]
    pub ref_basis: Option<sqlx::types::Json<RefBasis>>,
    pub specimen: Option<String>,
    pub loinc: Option<String>,
    pub alias_group: String,
    pub unit_ucum: Option<String>,
    #[serde(serialize_with = "row::decimal")]
    pub value_canonical: Option<Decimal>,
    pub unit_canonical: Option<String>,
    pub interpretation: Option<String>,
    pub derivation_version: String,
    #[serde(serialize_with = "row::ts")]
    pub effective_at: DateTime<Utc>,
    pub effective_precision: String,
    pub effective_date: Option<NaiveDate>,
    pub effective_offset_minutes: Option<i16>,
    pub effective_dedup_key: String,
    #[serde(serialize_with = "row::ts")]
    pub recorded_at: DateTime<Utc>,
    pub src_id: String,
    pub report_key: Option<String>,
    pub accepted_by: String,
    pub reviewed_by: Option<Uuid>,
    #[serde(serialize_with = "row::opt_ts")]
    pub reviewed_at: Option<DateTime<Utc>>,
    pub status: String,
    pub status_reason: Option<String>,
    pub supersedes: Option<Uuid>,
    #[serde(serialize_with = "row::opt_ts")]
    pub superseded_at: Option<DateTime<Utc>>,
    pub sensitivity: Vec<String>,
    /// The resource as exported: built from the row, or what a source sent with the parts the
    /// row's judgment decides built from the row (`fhir::stored_observation`).
    pub fhir: Value,
    /// The resource exactly as its source sent it, for a row from a structured source written
    /// since migration 1804; none for a row built from its
    /// columns. Read it through [`Observation::source_resource`].
    #[serde(skip_serializing)]
    #[sqlx(default)]
    pub source_fhir: Option<Value>,
}

impl Observation {
    /// What the stored judgement of the value assumed about the person (#452): `not_pregnant` when
    /// the report printed a range for pregnancy and no pregnancy was recorded, so the general range
    /// judged it. Readers show it beside the verdict; empty when nothing was assumed.
    pub fn assumptions(&self) -> Vec<&'static str> {
        let basis = self.ref_basis.as_ref().map(|b| &b.0);
        if basis.is_some_and(|b| b.assumed_not_pregnant) {
            vec!["not_pregnant"]
        } else {
            Vec::new()
        }
    }

    /// Start a correction with the stored measurement, including its parsed and derived values.
    /// The writer builds a new FHIR resource from the corrected columns.
    pub fn correction_input(&self, effective_at: DateTime<FixedOffset>) -> ObservationIn {
        ObservationIn {
            profile_id: self.profile_id,
            category: self.category.clone(),
            source_kind: self.source_kind.clone(),
            printed_name: self.printed_name.clone(),
            printed_value: self.printed_value.clone(),
            printed_unit: self.printed_unit.clone(),
            printed_ref_range: self.printed_ref_range.clone(),
            printed_flag: self.printed_flag.clone(),
            value_num: self.value_num,
            value_cmp: self.value_cmp.clone(),
            value_text: self.value_text.clone(),
            value_code: self.value_code.clone(),
            method: self.method.clone(),
            ref_low: self.ref_low,
            ref_high: self.ref_high,
            ref_applies: self.ref_applies.clone(),
            ref_basis: self.basis().cloned(),
            specimen: self.specimen.clone(),
            loinc: self.loinc.clone(),
            alias_group: self.alias_group.clone(),
            unit_ucum: self.unit_ucum.clone(),
            value_canonical: self.value_canonical,
            unit_canonical: self.unit_canonical.clone(),
            interpretation: self.interpretation.clone(),
            derivation_version: self.derivation_version.clone(),
            effective_at,
            document_id: self.document_id,
            candidate_row_id: self.candidate_row_id,
            report_key: self.report_key.clone(),
            sensitivity: self.sensitivity.clone(),
            fhir: None,
        }
    }

    pub fn precision(&self) -> EffectivePrecision {
        EffectivePrecision::parse(&self.effective_precision).unwrap_or(EffectivePrecision::Unspecified)
    }

    /// The stored [`RefBasis`], or none for a row stored before migration 1803.
    pub fn basis(&self) -> Option<&RefBasis> {
        self.ref_basis.as_ref().map(|b| &b.0)
    }

    /// The resource as its source sent it: `source_fhir`, else (a row stored before migration
    /// 1804, whose `fhir` was stored as received) `fhir`. The source's UCUM code, language and
    /// version identity are read from this, never from the exported resource.
    pub fn source_resource(&self) -> &Value {
        self.source_fhir.as_ref().unwrap_or(&self.fhir)
    }

    /// The entered local calendar date when known, falling back to the UTC date of `effective_at`
    /// for legacy rows of unspecified precision.
    pub fn local_date(&self) -> NaiveDate {
        self.effective_date.unwrap_or_else(|| self.effective_at.date_naive())
    }

    /// Reconstruct the entered instant with its original UTC offset when `effective_precision` is
    /// `exact`.
    pub fn effective_at_with_offset(&self) -> Option<DateTime<FixedOffset>> {
        if self.precision() != EffectivePrecision::Exact {
            return None;
        }
        let mins = i32::from(self.effective_offset_minutes?);
        let offset = FixedOffset::east_opt(mins.checked_mul(60)?)?;
        Some(self.effective_at.with_timezone(&offset))
    }

    /// Reconstruct `effective_at` so re-committing this row with `self.precision()` keeps its
    /// exact instant and UTC offset unchanged. For `EffectivePrecision::Date` rows whose local
    /// `effective_date` differs from `effective_at.date_naive()`, callers should also pass
    /// `self.effective_date` via `CommitOptions::effective_date` to keep both instant and date.
    pub fn preserved_effective_at(&self) -> DateTime<FixedOffset> {
        match self.precision() {
            EffectivePrecision::Exact => self
                .effective_at_with_offset()
                .unwrap_or_else(|| self.effective_at.fixed_offset()),
            EffectivePrecision::Date | EffectivePrecision::Unspecified => self.effective_at.fixed_offset(),
        }
    }

    /// This row's timing exactly as stored, so re-committing it keeps instant, offset and date.
    pub fn timing(&self) -> EffectiveTiming {
        let at = self.preserved_effective_at();
        match self.precision() {
            EffectivePrecision::Date => EffectiveTiming::date_only(at, self.local_date()),
            EffectivePrecision::Exact => EffectiveTiming::exact(at),
            EffectivePrecision::Unspecified => EffectiveTiming::unspecified(at),
        }
    }

    /// The timing a correction stores when it keeps this row's precision and moves it to `at`. The
    /// row's own instant keeps its stored date; any other instant is a new date. An exact row also
    /// needs its own offset, because the offset decides its date. A date-only row stores no offset:
    /// the same instant written at another offset is still the row's own date.
    pub fn timing_at(&self, at: DateTime<FixedOffset>) -> EffectiveTiming {
        let own = self.preserved_effective_at();
        let same = match self.precision() {
            EffectivePrecision::Exact => at == own && at.offset() == own.offset(),
            EffectivePrecision::Date | EffectivePrecision::Unspecified => at == own,
        };
        if same {
            self.timing()
        } else {
            EffectiveTiming::new(at, self.precision())
        }
    }

    /// Distinct deduplication key separating date-only, exact-time, and unspecified records.
    pub fn dedup_key(&self) -> &str {
        &self.effective_dedup_key
    }
}

/// The UTC offset a timed (`exact`) row keeps, in minutes: a whole number of minutes from -14:00 to
/// +14:00, as FHIR and the `observation` table allow. An importer marks a time `exact` only when this
/// accepts its offset.
pub fn exact_offset_minutes(at: &DateTime<FixedOffset>) -> Result<i16> {
    let offset_secs = at.offset().local_minus_utc();
    if offset_secs % 60 != 0 {
        return Err(Error::Invalid(
            "effective_at offset must be a whole number of minutes".into(),
        ));
    }
    let mins = offset_secs / 60;
    if !(-840..=840).contains(&mins) {
        return Err(Error::Invalid(
            "effective_at offset must be between -14:00 and +14:00".into(),
        ));
    }
    Ok(mins as i16)
}

/// How a fact was accepted: `auto` (the auto-accept rule), `person` (a click or manual entry), `import`.
/// `status`: `current` or `provisional`.
pub struct CommitOptions<'a> {
    pub accepted_by: &'a str,
    pub status: &'a str,
    pub reviewed_by: Option<Uuid>,
    pub supersedes: Option<Uuid>,
    pub effective_precision: EffectivePrecision,
    /// Optional explicit local calendar date for `EffectivePrecision::Date` rows whose stored
    /// `effective_at` instant falls on a different UTC calendar date.
    pub effective_date: Option<NaiveDate>,
    /// When the row starts to count. None is the start of the transaction.
    pub recorded_at: Option<DateTime<Utc>>,
}

impl<'a> CommitOptions<'a> {
    pub fn new(accepted_by: &'a str) -> Self {
        CommitOptions {
            accepted_by,
            status: "current",
            reviewed_by: None,
            supersedes: None,
            effective_precision: EffectivePrecision::Unspecified,
            effective_date: None,
            recorded_at: None,
        }
    }

    /// Store `timing`'s precision and calendar date. The observation's `effective_at` must be
    /// `timing.at()`; writers that judged a range with `timing` commit with this.
    pub fn with_timing(self, timing: &EffectiveTiming) -> Self {
        CommitOptions {
            effective_precision: timing.precision,
            effective_date: timing.date,
            ..self
        }
    }
}

/// What a reviewer changed on an accept, as the judge reads it: which inputs of the range and the
/// unit are new. A row with nothing edited is judged on the basis it carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Edited {
    /// The value's unit changed: its display unit, its UCUM code or both.
    pub unit: bool,
    /// The UCUM code the reviewer gave for the value, when they gave one.
    pub ucum: Option<String>,
    /// True when the reviewer explicitly included `printed_unit` in the unit edit (so the judge
    /// checks its scale against `ucum`; false when `printed_unit` was synthesized from `ucum`).
    pub display_unit_sent: bool,
    /// The unit the row carried before a unit edit, when it had one.
    /// The UCUM code the row carried before a unit edit (when one was stored).
    pub previous_unit_ucum: Option<String>,
    /// The display unit (`printed_unit`) the row carried before a unit edit.
    pub previous_display: Option<String>,
    /// The reviewer changed `printed_name`.
    pub name: bool,
    /// The reviewer included `loinc` in the edit.
    pub loinc: bool,
    /// The reviewer included `alias_group` in the edit.
    pub alias_group: bool,
    /// The `alias_group` the row carried before an analyte identity edit.
    pub previous_alias_group: Option<String>,
    /// The printed range text changed (re-read as printed).
    pub range: bool,
    /// Numeric bounds were typed (stored as a typed range).
    pub bounds: bool,
    /// One bound was typed and the other kept. The judge refuses the pair when the kept bound's
    /// unit is not on the value's scale, since it would be stored and judged in the value's unit.
    pub kept_bound: Option<KeptBound>,
    /// The date changed: a range a structured source sent for an age is picked again for it.
    pub date: bool,
    /// Opt-in archive approval mode: convert printed bounds on a unit scale change, clear printed
    /// bounds on an analyte change, and keep a person-chosen `loinc`/`alias_group` identity.
    pub archive_reexpression: bool,
    /// Keep the row's already-resolved `loinc` and `alias_group` during this approval pass (for
    /// example an unchanged MCP proposal).
    pub keep_identity: bool,
    /// Also persist `ref_basis.keep_identity = true` so future `rederive` calls keep the
    /// reviewer's explicitly chosen `loinc` and `alias_group`.
    pub pin_identity: bool,
    /// The reviewer explicitly supplied `method` in the edit.
    pub method: bool,
    /// The row's method was derived (`RefBasis::method_derived`) before this edit, which may clear
    /// `ref_basis`: the judge carries the origin through range, bound and unit edits (issue 397).
    pub previous_method_derived: bool,
    /// Optional language override for analyte/range resolution (e.g. an MCP proposal's language).
    pub lang: Option<String>,
}

/// A stored bound a reviewer left beside one they typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptBound {
    /// The kept bound is the upper one.
    pub high: bool,
    pub value: Decimal,
    /// The unit of the basis it was read in (`Some(None)` for unitless bounds); none when the row
    /// carries no basis (an item queued before migration 1803), so the judge reads it from the
    /// range its source sent.
    pub unit: Option<Option<String>>,
}

/// The columns of a lab row a reviewer may change when accepting it from the review queue or as an
/// amended report: the value, its unit and UCUM code, the date and its offset, the printed range
/// and typed bounds, the name and (in archive approval mode, or when the derived layer keeps it)
/// the analyte identity (`loinc`, `alias_group`; an edit the derived layer would override is
/// refused with [`Error::Invalid`]). Nothing else can be set: an unknown key, a derived or
/// internal column (`ref_basis`, `ref_applies`, `interpretation`, `fhir`, `src`, ...) is refused
/// with [`Error::BadRequest`]. Every accept applies it with [`ObservationEdit::apply`] and runs
/// the result through [`judged`], the path a correction takes.
///
/// `shown_range` changes no column: it is the range the review card showed ([`ShownRange`]).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationEdit {
    #[serde(default)]
    shown_range: Option<ShownRange>,
    #[serde(default, deserialize_with = "edit::text")]
    printed_name: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    printed_value: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::decimal")]
    value_num: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "edit::text")]
    value_cmp: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    value_text: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    value_code: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    printed_unit: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    unit_ucum: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    printed_ref_range: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::decimal")]
    ref_low: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "edit::decimal")]
    ref_high: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "edit::text")]
    printed_flag: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    effective_at: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    loinc: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    alias_group: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    method: Option<Option<String>>,
    #[serde(default, deserialize_with = "edit::text")]
    specimen: Option<Option<String>>,
}

/// What a person reads in a stored result: every field that [`ObservationEdit`] can set, as the row holds it. Two
/// versions of a result with equal `ReadFields` say the same. As JSON it holds every difference that `==` finds.
///
/// Left out are the columns the server calculates (`value_canonical`, `unit_canonical`, `interpretation`,
/// `ref_basis`, `ref_applies`) and the labels in `sensitivity`: a label may be hidden from the reader, so a caller
/// that needs the labels compares them beside this.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReadFields {
    printed_value: String,
    /// A number is its exact text with no zeros at the end, so 1.0 and 1.00 are equal, here and as JSON.
    value_num: Option<String>,
    value_cmp: Option<String>,
    value_text: Option<String>,
    value_code: Option<String>,
    printed_unit: Option<String>,
    /// The code as stored: another spelling of the same unit counts as a difference.
    unit_ucum: Option<String>,
    #[serde(serialize_with = "row::ts")]
    effective_at: DateTime<Utc>,
    effective_precision: String,
    effective_offset_minutes: Option<i16>,
    /// The stored day. A row with a day and no time has no offset, so its instant alone does not give the day.
    effective_date: Option<NaiveDate>,
    printed_ref_range: Option<String>,
    ref_low: Option<String>,
    ref_high: Option<String>,
    printed_flag: Option<String>,
    printed_name: String,
    loinc: Option<String>,
    /// Without its lab part, which a reader may not be allowed to see.
    alias_group: String,
    specimen: Option<String>,
    method: Option<String>,
}

/// The [`ReadFields`] of a stored result.
pub fn read_fields(observation: &Observation) -> ReadFields {
    let number = |n: Option<Decimal>| n.map(|n| n.normalize().to_string());
    ReadFields {
        printed_value: observation.printed_value.clone(),
        value_num: number(observation.value_num),
        value_cmp: observation.value_cmp.clone(),
        value_text: observation.value_text.clone(),
        value_code: observation.value_code.clone(),
        printed_unit: observation.printed_unit.clone(),
        unit_ucum: observation.unit_ucum.clone(),
        effective_at: observation.effective_at,
        effective_precision: observation.effective_precision.clone(),
        effective_offset_minutes: observation.effective_offset_minutes,
        effective_date: observation.effective_date,
        printed_ref_range: observation.printed_ref_range.clone(),
        ref_low: number(observation.ref_low),
        ref_high: number(observation.ref_high),
        printed_flag: observation.printed_flag.clone(),
        printed_name: observation.printed_name.clone(),
        loinc: observation.loinc.clone(),
        alias_group: group_without_issuer(&observation.alias_group),
        specimen: observation.specimen.clone(),
        method: observation.method.clone(),
    }
}

/// Whether `later`, a later version of the stored result `earlier`, was only derived again and still reads the same.
/// A re-derivation keeps the source of the row. A correction by a person, an update and an amended report each bring
/// a source of their own.
pub fn only_derived_again(earlier: &Observation, later: &Observation) -> bool {
    earlier.src_id == later.src_id && read_fields(earlier) == read_fields(later)
}

/// The range a review card showed when its reviewer edited it, as the item's `observation` had it. The
/// profile can be corrected between the card and the accept, which picks another range: an edit made
/// against a range that is no longer the one shown is refused.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShownRange {
    #[serde(default, deserialize_with = "crate::pyjson::opt_decimal::deserialize")]
    ref_low: Option<Decimal>,
    #[serde(default, deserialize_with = "crate::pyjson::opt_decimal::deserialize")]
    ref_high: Option<Decimal>,
    #[serde(default)]
    printed_ref_range: Option<String>,
}

impl ShownRange {
    fn of(obs: &ObservationIn) -> Self {
        Self {
            ref_low: obs.ref_low,
            ref_high: obs.ref_high,
            printed_ref_range: obs.printed_ref_range.clone(),
        }
    }
}

/// The answer to an edit of a range that is no longer the one its reviewer was shown.
const RANGE_MOVED: &str = "The reference range of this result changed while it waited for review. Load the item \
    again. Then leave the limits out to keep the range it shows, or send your limits with that range as shown_range.";

/// Deserializers that tell a key left out (`None`) from a key set to null (`Some(None)`).
mod edit {
    use rust_decimal::Decimal;
    use serde::{Deserialize, Deserializer};

    pub fn text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
        Option::<String>::deserialize(d).map(Some)
    }

    pub fn decimal<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<Decimal>>, D::Error> {
        crate::pyjson::opt_decimal::deserialize(d).map(Some)
    }
}

/// Matching key for observation printed names: lower case, no accents (NFKD), `µ` as `u`, `ß` as
/// `ss`, `œ` as `oe`, dashes/NBSP/whitespace/punctuation folded, and trailing ` .:*` trimmed.
/// Shared by `tables::fold` and every writer (`ObservationEdit`, `normalize_with_previous`,
/// `manual`) so identity-change comparisons always match alias resolution.
pub fn fold_printed_name(text: &str) -> String {
    use std::sync::LazyLock;

    use regex::Regex;
    use unicode_normalization::UnicodeNormalization;
    use unicode_normalization::char::canonical_combining_class;

    static SPACE_AROUND_PUNCT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\s*([/(),:])\s*").expect("static regex"));
    static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s_]+").expect("static regex"));

    let s = text.replace(['µ', 'μ'], "u").replace('ß', "ss");
    let s: String = s.nfkd().filter(|c| canonical_combining_class(*c) == 0).collect();
    let s = s.to_lowercase();
    let s = s.replace('œ', "oe").replace(['–', '−'], "-").replace('\u{a0}', " ");
    let s = SPACE_AROUND_PUNCT.replace_all(&s, "$1");
    let s = SPACES.replace_all(&s, " ");
    s.trim_matches(|c| " .:*".contains(c))
        .replace("( ", "(")
        .replace(" )", ")")
}

/// True when two printed observation names are the same after [`fold_printed_name`].
pub fn same_printed_name(a: &str, b: &str) -> bool {
    fold_printed_name(a) == fold_printed_name(b)
}

/// One edited column: the new value when it differs from the one the item carries.
fn changed<T: PartialEq + Clone>(edit: &Option<Option<T>>, current: &Option<T>) -> Option<Option<T>> {
    edit.as_ref().filter(|new| *new != current).cloned()
}

/// A text column that cannot be cleared.
fn required(name: &str, edit: &Option<Option<String>>, current: &str) -> Result<Option<String>> {
    match edit {
        None => Ok(None),
        Some(None) => Err(Error::Invalid(format!("{name} cannot be empty."))),
        Some(Some(v)) if v.trim().is_empty() => Err(Error::Invalid(format!("{name} cannot be empty."))),
        Some(Some(v)) => Ok((v != current).then(|| v.clone())),
    }
}

impl ObservationEdit {
    /// The queued result `obs` with the range its reviewer was shown, `now` (what accepting it with no
    /// edits stores), when these edits touch the range: an edit is one against the card, so a limit typed
    /// over the shown one is kept, also when it is the one first queued, and the shown one sent back is no
    /// edit (issue 573). The range text cleared on a card that shows no range of the source's is an edit
    /// too: the reviewer wants none, whichever the profile would pick later.
    ///
    /// The profile can also be corrected after the card was shown, so `now` is not what the reviewer saw.
    /// An edit that says what it saw (`shown_range`) is refused when that is no longer the range. One that
    /// does not say it is refused when the range moved since the item was queued: what it typed, left out or
    /// sent back could be read against a range its reviewer never saw. A range that moved and came back is
    /// not told apart without it.
    ///
    /// `hidden` is what the reviewer's card shows in place of a range it hides (issue 586). The edits are then
    /// made on that: what it shows, sent back, is no edit, and the hidden range is replaced whole, so no limit
    /// the reviewer never saw is stored beside a typed one or refuses it. Edits that do not say what the card
    /// showed are made on what it shows now, whichever range was queued. Answers `obs` with the edits to apply to
    /// it.
    pub(crate) fn against_shown(
        mut self,
        mut obs: ObservationIn,
        now: ObservationIn,
        hidden: Option<ShownRange>,
    ) -> Result<(ObservationIn, ObservationEdit)> {
        let hides = hidden.is_some();
        let card = hidden.unwrap_or_else(|| ShownRange::of(&now));
        let shown = match &self.shown_range {
            Some(shown) => shown.clone(),
            None if hides => card.clone(),
            None => ShownRange::of(&obs),
        };
        if shown != card {
            return Err(Error::Review(RANGE_MOVED.into()));
        }
        if hides
            && self.printed_ref_range != Some(None)
            && changed(&self.printed_ref_range, &card.printed_ref_range).is_none()
            && changed(&self.ref_low, &card.ref_low).is_none()
            && changed(&self.ref_high, &card.ref_high).is_none()
        {
            (self.printed_ref_range, self.ref_low, self.ref_high) = (None, None, None);
        }
        if !self.touches_range() {
            return Ok((obs, self));
        }
        let received = now
            .ref_basis
            .as_ref()
            .is_some_and(|basis| basis.source == BoundsSource::Received);
        let picked_again =
            (now.ref_low, now.ref_high, &now.ref_applies) != (obs.ref_low, obs.ref_high, &obs.ref_applies);
        obs.printed_ref_range = card.printed_ref_range;
        if (received || hides) && self.printed_ref_range == Some(None) && obs.printed_ref_range.is_none() {
            // an empty text, so that clearing it differs from what is there
            obs.printed_ref_range = Some(String::new());
        }
        obs.ref_low = card.ref_low;
        obs.ref_high = card.ref_high;
        obs.ref_applies = now.ref_applies;
        // the limits of an item queued with no basis do not say their unit, and a basis judged now would
        // claim it is known: only limits picked again now bring theirs, when their source stated one. An
        // inactive basis is that of limits the source never sent, or sent on two scales
        let states_unit = |basis: &RefBasis| !basis.inactive && basis.unit.is_some();
        let unit_stated = picked_again && now.ref_basis.as_ref().is_some_and(states_unit);
        if obs.ref_basis.is_some() || unit_stated {
            obs.ref_basis = now.ref_basis;
        }
        Ok((obs, self))
    }

    /// Whether the edits name a reference limit or the range text.
    fn touches_range(&self) -> bool {
        self.printed_ref_range.is_some() || self.ref_low.is_some() || self.ref_high.is_some()
    }

    /// Whether the edits depend on the range the card showed.
    pub(crate) fn reads_shown_range(&self) -> bool {
        self.touches_range() || self.shown_range.is_some()
    }

    /// Read an accept's `edits`. A key outside the struct is refused (HTTP 400); a value a column
    /// it names cannot hold is an invalid edit (HTTP 422).
    pub fn from_json(edits: Option<&Value>) -> Result<ObservationEdit> {
        match edits {
            None | Some(Value::Null) => Ok(ObservationEdit::default()),
            Some(Value::Object(m)) => {
                // the keys alone first (every column takes null), so an unknown key is told apart
                // from a bad value whatever order they come in
                let keys: Map<String, Value> = m.keys().map(|k| (k.clone(), Value::Null)).collect();
                serde_json::from_value::<ObservationEdit>(Value::Object(keys))
                    .map_err(|e| Error::BadRequest(e.to_string()))?;
                serde_json::from_value(Value::Object(m.clone())).map_err(|e| Error::Invalid(e.to_string()))
            }
            Some(_) => Err(Error::BadRequest("edits must be an object".into())),
        }
    }

    /// `obs` with the edits applied, the columns that changed (by name, as the FHIR resource is
    /// rebuilt from them), and what the judge reads again. `precision` is the precision the row is
    /// stored with: the same instant written at another offset is no edit of a date-only row, and
    /// is an edit of an exact one (its offset decides its date).
    ///
    /// A UCUM code given without a display unit is the value's unit: it is stored as the display
    /// unit too, so the row and rederive read one unit. Bounds typed by the reviewer are a typed
    /// range; bounds out of order, or on a text value, are refused as on the form.
    pub fn apply(
        &self,
        obs: ObservationIn,
        precision: EffectivePrecision,
    ) -> Result<(ObservationIn, std::collections::BTreeSet<String>, Edited)> {
        self.apply_with_archive(obs, precision, false)
    }

    /// Like [`ObservationEdit::apply`], with `archive_reexpression` enabled for clinical archive
    /// PDF approvals: keeps the received `printed_unit` when re-expressing `unit_ucum` so the
    /// stored print still matches what the paper printed.
    pub fn apply_with_archive(
        &self,
        mut obs: ObservationIn,
        precision: EffectivePrecision,
        archive_reexpression: bool,
    ) -> Result<(ObservationIn, std::collections::BTreeSet<String>, Edited)> {
        let mut columns = std::collections::BTreeSet::new();
        let mut mark = |c: &str| {
            columns.insert(c.to_string());
        };
        let mut name_edited = false;
        if let Some(v) = required("printed_name", &self.printed_name, &obs.printed_name)? {
            name_edited = !same_printed_name(&obs.printed_name, &v);
            obs.printed_name = v;
            mark("printed_name");
        }
        if let Some(v) = required("printed_value", &self.printed_value, &obs.printed_value)? {
            obs.printed_value = v;
            mark("printed_value");
        }
        macro_rules! column {
            ($field:ident) => {
                if let Some(v) = changed(&self.$field, &obs.$field) {
                    obs.$field = v;
                    mark(stringify!($field));
                }
            };
        }
        column!(value_num);
        column!(value_cmp);
        column!(value_text);
        column!(value_code);
        column!(printed_flag);
        let prev_alias_group = obs.alias_group.clone();
        let mut loinc_edited = false;
        if let Some(v) = changed(&self.loinc, &obs.loinc) {
            obs.loinc = v;
            mark("loinc");
            loinc_edited = true;
        }
        let method_edited = self.method.is_some();
        column!(method);
        column!(specimen);
        let mut alias_group_edited = false;
        if let Some(v) = required("alias_group", &self.alias_group, &obs.alias_group)? {
            obs.alias_group = v;
            mark("alias_group");
            alias_group_edited = true;
        }
        let previous_alias_group = (loinc_edited || alias_group_edited).then_some(prev_alias_group);
        if let Some(c) = &obs.value_cmp
            && !COMPARATORS.contains(&c.as_str())
        {
            return Err(Error::Invalid(format!("value_cmp: unknown value {c:?}")));
        }
        // the date: the same instant is no edit, except an exact row's new offset
        let mut date_edited = false;
        if let Some(edit) = &self.effective_at {
            let text = edit
                .as_deref()
                .ok_or_else(|| Error::Invalid("effective_at cannot be empty.".into()))?;
            let at = pyjson::parse_datetime(text).map_err(|e| Error::Invalid(format!("effective_at: {e}")))?;
            let same = match precision {
                EffectivePrecision::Exact => at == obs.effective_at && at.offset() == obs.effective_at.offset(),
                EffectivePrecision::Date | EffectivePrecision::Unspecified => at == obs.effective_at,
            };
            if !same {
                obs.effective_at = at;
                date_edited = true;
                mark("effective_at");
            }
        }
        let mut edited = Edited {
            name: name_edited,
            loinc: loinc_edited,
            alias_group: alias_group_edited,
            previous_alias_group,
            date: date_edited,
            method: method_edited,
            archive_reexpression,
            ..Edited::default()
        };
        // the unit: a code alone is the value's unit, so the display follows it (the paper's
        // original printed unit stays on the candidate row and document). Never seed
        // `previous_unit_ucum` from derived `obs.unit_ucum`: only an explicit carried code is
        // authoritative; otherwise `previous_display` decides.
        let previous_unit_ucum = obs.ref_basis.as_ref().and_then(|b| b.carried_ucum.clone());
        let previous_display = obs.printed_unit.clone();
        // Outside the laboratory a placeholder (`-`, `--`, `.`) is no code (issue 593). A queued one is
        // dropped before the edit is compared with it, or clearing it would clear the printed unit
        // too; a typed one is a code the reviewer did not send. A blank code clears it, as null does.
        obs.drop_placeholder_code();
        let mut typed_code = self.unit_ucum.clone();
        if obs.category != "laboratory" {
            typed_code = match typed_code {
                Some(Some(c)) if c.trim().is_empty() => Some(None),
                Some(Some(c)) if is_absent_unit(Some(&c)) => None,
                sent => sent,
            };
        }
        let ucum = changed(&typed_code, &obs.unit_ucum).map(|c| c.filter(|c| !c.trim().is_empty()));
        let display = changed(&self.printed_unit, &obs.printed_unit);
        if ucum.is_some() || display.is_some() {
            edited.unit = true;
            edited.previous_unit_ucum = previous_unit_ucum;
            edited.previous_display = previous_display;
            // the code the reviewer sent with the edit, changed or not: the judge checks the pair
            // (a code it cannot read, or one on another scale than the display, is refused); a
            // display edited with no code sent drops the old code, which named the old display
            edited.ucum = typed_code.flatten().filter(|c| !c.trim().is_empty());
            edited.display_unit_sent = self.printed_unit.is_some();
            let prev_printed_unit = obs.printed_unit.clone();
            obs.printed_unit = match (&self.printed_unit, &ucum) {
                (Some(d), _) => d.clone(),
                (None, Some(_)) if archive_reexpression => obs.printed_unit,
                (None, Some(code)) => code.clone(),
                (None, None) => obs.printed_unit,
            };
            obs.unit_ucum = edited.ucum.clone();
            if obs.printed_unit != prev_printed_unit {
                mark("printed_unit");
            }
            mark("unit_ucum");
        }
        // the range: typed bounds are a typed range, a new text is read as printed.
        // Consolidate range/bound invariants here so every approval path (review queue, archive,
        // amended report) enforces them uniformly.
        if matches!(self.printed_ref_range, Some(None))
            && (matches!(self.ref_low, Some(Some(_))) || matches!(self.ref_high, Some(Some(_))))
        {
            return Err(Error::Invalid(
                "a cleared printed range cannot keep reference bounds".into(),
            ));
        }
        // Capture the reviewer-pinned analyte flag BEFORE `clear_reference_range()` clears
        // `ref_basis` when `printed_ref_range` is set to null.
        let had_keep_identity = obs.ref_basis.as_ref().is_some_and(|b| b.keep_identity);
        edited.previous_method_derived = obs.ref_basis.as_ref().is_some_and(|b| b.method_derived);
        let range = changed(&self.printed_ref_range, &obs.printed_ref_range);
        let low = changed(&self.ref_low, &obs.ref_low);
        let high = changed(&self.ref_high, &obs.ref_high);
        let resubmit_non_lab_bounds =
            obs.category != "laboratory" && range.is_some() && (self.ref_low.is_some() || self.ref_high.is_some());
        if low.is_some() || high.is_some() || resubmit_non_lab_bounds {
            // a bound the reviewer sent is typed, also when they sent it unchanged; a bound they
            // left out is kept, read in its basis's unit
            let kept = match (self.ref_low.is_some(), self.ref_high.is_some()) {
                (true, true) => None,
                (false, _) => obs.ref_low.map(|v| (false, v)),
                (_, false) => obs.ref_high.map(|v| (true, v)),
            };
            edited.kept_bound = kept.map(|(high, value)| KeptBound {
                high,
                value,
                unit: obs.ref_basis.as_ref().map(|b| b.unit.clone()),
            });
            obs.ref_low = low.unwrap_or(obs.ref_low);
            obs.ref_high = high.unwrap_or(obs.ref_high);
            if let (Some(lo), Some(hi)) = (obs.ref_low, obs.ref_high)
                && lo >= hi
            {
                return Err(Error::Invalid("Reference low is not lower than reference high.".into()));
            }
            if obs.value_num.is_none() && (obs.ref_low.is_some() || obs.ref_high.is_some()) {
                return Err(Error::Invalid(
                    "Numeric reference bounds require a numeric value.".into(),
                ));
            }
            let written = match (obs.ref_low, obs.ref_high) {
                (Some(lo), Some(hi)) => Some(format!("{lo} - {hi}")),
                (None, Some(hi)) => Some(format!("≤ {hi}")),
                (Some(lo), None) => Some(format!("≥ {lo}")),
                (None, None) => None,
            };
            // Use field presence on `self.printed_ref_range`: if the reviewer explicitly supplied
            // range text (even unchanged from the queued row), keep it so the judge validates it
            // against the edited bounds; auto-generate `written` only when the field was omitted.
            obs.printed_ref_range = match &self.printed_ref_range {
                Some(text) => text.clone(),
                None => written,
            };
            edited.bounds = true;
            mark("ref_low");
            mark("ref_high");
            mark("printed_ref_range");
        } else if let Some(text) = range {
            // Non-laboratory rows (e.g. vital-signs) are not reparsed by `judged`, so a text-only
            // range edit cannot rebuild numeric bounds: refuse it when numeric bounds exist rather
            // than silently clearing them.
            if obs.category != "laboratory" && text.is_some() && (obs.ref_low.is_some() || obs.ref_high.is_some()) {
                return Err(Error::Invalid(
                    "Editing printed_ref_range on a non-laboratory observation requires ref_low or ref_high bounds."
                        .into(),
                ));
            }
            obs.printed_ref_range = text;
            edited.range = true;
            mark("printed_ref_range");
            if obs.printed_ref_range.is_none() {
                if obs.clear_reference_range() {
                    mark("interpretation");
                }
                mark("ref_low");
                mark("ref_high");
                mark("ref_applies");
            }
        }
        if edited.range || edited.bounds {
            // Preserve a reviewer-pinned analyte identity before clearing `ref_basis` so editing
            // or clearing the range / typed bounds without changing the analyte does not drop the pin.
            if had_keep_identity && !name_edited && !loinc_edited && !alias_group_edited {
                edited.keep_identity = true;
                edited.pin_identity = true;
            }
            // a range read now: the bounds and applicability of the old reading go
            if !edited.bounds {
                obs.ref_low = None;
                obs.ref_high = None;
            }
            obs.ref_applies = None;
            obs.ref_basis = None;
        }
        Ok((obs, columns, edited))
    }
}

/// Lane A's judge (see [`register_judge`]): the lab row as it will be stored with `timing`, with the
/// reference range, flag and [`RefBasis`] rederive would give it. `received` is, for a row a FHIR
/// source sent, the part of its resource the row's value came from (read from the row's
/// `import_ref`, [`crate::fhir::ValuePart::of_import_ref`]), and none for a row from any other
/// source; `edited` says which of its inputs a reviewer changed, so they are read again.
pub type Judge = for<'c> fn(
    &'c mut PgConnection,
    ObservationIn,
    EffectiveTiming,
    Option<crate::fhir::ValuePart>,
    &'c Edited,
) -> futures::future::BoxFuture<'c, Result<ObservationIn>>;

static JUDGE: std::sync::RwLock<Option<Judge>> = std::sync::RwLock::new(None);

/// Install lane A's judge. Core commits rows it cannot judge itself (a review-queue accept, an
/// amended report); it runs them through this before they are stored.
pub fn register_judge(judge: Judge) {
    if let Ok(mut j) = JUDGE.write() {
        *j = Some(judge);
    }
}

/// `obs` judged as it will be committed with `timing`: a lab row goes through lane A's judge, so a
/// row committed from the review queue, with or without a reviewer's edits, is stored as every
/// other writer and rederive store it. Without a judge installed, or for another category, `obs`
/// is returned as it is.
pub async fn judged(
    conn: &mut PgConnection,
    obs: ObservationIn,
    timing: EffectiveTiming,
    received: Option<crate::fhir::ValuePart>,
    edited: &Edited,
) -> Result<ObservationIn> {
    let judge = JUDGE.read().ok().and_then(|j| *j);
    match judge {
        Some(judge) => judge(conn, obs, timing, received, edited).await,
        None => {
            if edited.bounds && obs.printed_ref_range.is_some() {
                return Err(Error::Invalid(
                    "Reference range could not be validated: no range validator is registered.".into(),
                ));
            }
            Ok(obs)
        }
    }
}

/// Insert one observation with its provenance. Use `supersede_observation` for corrections.
pub async fn commit_observation(
    conn: &mut PgConnection,
    obs: &ObservationIn,
    src: &SrcRef,
    opts: CommitOptions<'_>,
) -> Result<Committed> {
    obs.validate()?;
    if !ACCEPTED_BY.contains(&opts.accepted_by) {
        return Err(Error::Invalid(format!(
            "accepted_by: unknown value {:?}",
            opts.accepted_by
        )));
    }
    if opts.status != "current" && opts.status != "provisional" {
        return Err(Error::Invalid(format!("status: unknown value {:?}", opts.status)));
    }
    let timing = EffectiveTiming {
        at: obs.effective_at,
        precision: opts.effective_precision,
        date: opts
            .effective_date
            .filter(|_| opts.effective_precision == EffectivePrecision::Date),
    };
    let effective_date = timing.stored_date();
    let effective_offset_minutes = match opts.effective_precision {
        EffectivePrecision::Date | EffectivePrecision::Unspecified => None,
        EffectivePrecision::Exact => Some(exact_offset_minutes(&obs.effective_at)?),
    };
    let src = match src {
        SrcRef::New(s) if s.profile_id.is_none() => SrcRef::New(crate::provenance::SrcIn {
            profile_id: Some(obs.profile_id),
            ..s.clone()
        }),
        other => other.clone(),
    };
    let src_id = ensure_src(&mut *conn, &src, Some(obs.profile_id)).await?;
    // the resource is derived from the row as judged: a received one keeps what it sent apart from
    // the parts the row's judgment decides, which are built from the row; what arrived is kept as
    // `source_fhir`, the evidence version identity and the source's UCUM code are read from
    // the part of a received resource the row's value came from, as its importer named it
    let part = match (&obs.fhir, &src) {
        (None, _) => crate::fhir::ValuePart::Unknown,
        (Some(_), SrcRef::New(s)) => crate::fhir::ValuePart::of_import_ref(s.import_ref.as_deref()),
        (Some(_), SrcRef::Id(_)) => {
            let import_ref: Option<String> = sqlx::query_scalar("select import_ref from src where id = $1")
                .bind(&src_id)
                .fetch_optional(&mut *conn)
                .await?
                .flatten();
            crate::fhir::ValuePart::of_import_ref(import_ref.as_deref())
        }
    };
    let resource = crate::fhir::stored_observation(obs, opts.status, timing, part);
    let id: Uuid = sqlx::query_scalar(
        "insert into observation (profile_id, category, source_kind, printed_name, printed_value, printed_unit, \
         printed_ref_range, printed_flag, value_num, value_cmp, value_text, value_code, method, ref_low, ref_high, \
         ref_applies, specimen, loinc, alias_group, unit_ucum, value_canonical, unit_canonical, interpretation, \
         derivation_version, effective_at, effective_precision, effective_date, effective_offset_minutes, \
         document_id, candidate_row_id, report_key, sensitivity, src_id, \
         accepted_by, status, reviewed_by, supersedes, fhir, reviewed_at, ref_basis, source_fhir, recorded_at) values ($1, $2, $3, \
         $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, \
         $27, $28, $29, $30, $31, $32, $33, $34, $35, $36, $37, $38, case when $36::uuid is null then null else now() \
         end, $39, $40, coalesce($41, now())) returning id",
    )
    .bind(obs.profile_id)
    .bind(&obs.category)
    .bind(&obs.source_kind)
    .bind(&obs.printed_name)
    .bind(&obs.printed_value)
    .bind(&obs.printed_unit)
    .bind(&obs.printed_ref_range)
    .bind(&obs.printed_flag)
    .bind(obs.value_num)
    .bind(&obs.value_cmp)
    .bind(&obs.value_text)
    .bind(&obs.value_code)
    .bind(&obs.method)
    .bind(obs.ref_low)
    .bind(obs.ref_high)
    .bind(&obs.ref_applies)
    .bind(&obs.specimen)
    .bind(&obs.loinc)
    .bind(&obs.alias_group)
    .bind(&obs.unit_ucum)
    .bind(obs.value_canonical)
    .bind(&obs.unit_canonical)
    .bind(&obs.interpretation)
    .bind(&obs.derivation_version)
    .bind(obs.effective_at)
    .bind(opts.effective_precision.as_str())
    .bind(effective_date)
    .bind(effective_offset_minutes)
    .bind(obs.document_id)
    .bind(obs.candidate_row_id)
    .bind(&obs.report_key)
    .bind(&obs.sensitivity)
    .bind(&src_id)
    .bind(opts.accepted_by)
    .bind(opts.status)
    .bind(opts.reviewed_by)
    .bind(opts.supersedes)
    .bind(&resource)
    .bind(obs.ref_basis.as_ref().map(sqlx::types::Json))
    .bind(
        obs.fhir
            .as_ref()
            .and_then(crate::fhir::Received::evidence)
            .filter(|r| r.is_object()),
    )
    .bind(opts.recorded_at)
    .fetch_one(&mut *conn)
    .await?;
    // rules a newer version brought (a range for pregnancy, say) did not judge this result (#520)
    crate::migrate::refuse_newer_schema(conn).await?;
    Ok(Committed { id, src_id })
}

/// A correction or an amended report: the new row replaces the old, which becomes superseded.
pub async fn supersede_observation(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &ObservationIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
    reviewed_by: Option<Uuid>,
) -> Result<Committed> {
    supersede_observation_with_precision(
        conn,
        old_id,
        new,
        src,
        accepted_by,
        reason,
        reviewed_by,
        EffectivePrecision::Unspecified,
    )
    .await
}

/// Same as [`supersede_observation`], recording explicit date-only or exact-time precision on the
/// new version while leaving the superseded row unchanged.
#[allow(clippy::too_many_arguments)]
pub async fn supersede_observation_with_precision(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &ObservationIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
    reviewed_by: Option<Uuid>,
    effective_precision: EffectivePrecision,
) -> Result<Committed> {
    supersede_observation_with_options(
        conn,
        old_id,
        new,
        src,
        reason,
        &CommitOptions {
            reviewed_by,
            effective_precision,
            ..CommitOptions::new(accepted_by)
        },
    )
    .await
}

/// The labels of a result and those of the version it replaces, the old ones first. Nothing that replaces a
/// result takes a label away: an amended report or an update from its source mostly comes without one.
pub fn keep_labels(new: &mut ObservationIn, old: Vec<String>) {
    let added = std::mem::replace(&mut new.sensitivity, old);
    for label in added {
        if !new.sensitivity.contains(&label) {
            new.sensitivity.push(label);
        }
    }
}

/// Replace an observation while preserving the new reading's review status and provenance. The new version keeps
/// the sensitive labels of the old one ([`keep_labels`]).
pub async fn supersede_observation_with_options(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &ObservationIn,
    src: &SrcRef,
    reason: &str,
    options: &CommitOptions<'_>,
) -> Result<Committed> {
    // One transaction (a savepoint inside the caller's): a failed insert must not leave the old
    // row superseded with nothing replacing it, and the row lock must hold until the update.
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let old = lifecycle::lock_current(&mut tx, "observation", old_id).await?;
    if old.get("profile_id").and_then(Value::as_str) != Some(new.profile_id.to_string().as_str()) {
        return Err(Error::Lifecycle(
            "a correction cannot move a fact to another profile".into(),
        ));
    }
    let labels = old.get("sensitivity").cloned().unwrap_or_default();
    let labels = serde_json::from_value::<Option<Vec<String>>>(labels).map_err(|e| Error::Invalid(e.to_string()))?;
    let mut new = new.clone();
    keep_labels(&mut new, labels.unwrap_or_default());
    lifecycle::mark_superseded(&mut tx, "observation", old_id, Some(reason)).await?;
    let committed = commit_observation(
        &mut tx,
        &new,
        src,
        CommitOptions {
            supersedes: Some(old_id),
            ..*options
        },
    )
    .await?;
    // The pages cited for the old version cite its successor too (#424): a reviewer's approved
    // citation stays shown, and a PDF import still sees the other sample a cited page carries.
    crate::dedup::carry_observation_links(&mut tx, old_id, committed.id).await?;
    tx.commit().await?;
    Ok(committed)
}

/// Save a human or reviewed correction of a normalized measurement. Keep the original
/// import and sensitivity attached even when the replacement has its own author and source.
/// `timing` is the one the replacement was judged with; it is stored as given, so an explicit
/// corrected date always wins and a caller that keeps the old date passes `previous.timing()`.
pub async fn correct_observation(
    conn: &mut PgConnection,
    previous: &Observation,
    mut replacement: ObservationIn,
    source: &SrcRef,
    reason: &str,
    reviewer: Uuid,
    timing: &EffectiveTiming,
) -> Result<Committed> {
    replacement.effective_at = timing.at;
    replacement.document_id = previous.document_id;
    replacement.candidate_row_id = previous.candidate_row_id;
    replacement.report_key.clone_from(&previous.report_key);
    replacement.source_kind.clone_from(&previous.source_kind);

    let mut tx = sqlx::Connection::begin(conn).await?;
    crate::review_locks::lock_correction_documents(&mut tx, previous.id).await?;
    let saved = supersede_observation_with_options(
        &mut tx,
        previous.id,
        &replacement,
        source,
        reason,
        &CommitOptions {
            reviewed_by: Some(reviewer),
            ..CommitOptions::new("person")
        }
        .with_timing(timing),
    )
    .await?;
    if previous.document_id.is_some() || !matches!(previous.source_kind.as_str(), "self_reported" | "agent_written") {
        crate::dedup::link_observation(&mut tx, saved.id, &previous.src_id, previous.document_id).await?;
    }
    // a received range was picked for the sex and age the source row was judged with, and only a
    // re-derivation picks it again
    if replacement
        .ref_basis
        .as_ref()
        .is_some_and(|b| b.source == BoundsSource::Received)
    {
        crate::jobs::follow_rederivation(&mut tx, replacement.profile_id).await?;
    }
    tx.commit().await?;
    Ok(saved)
}

pub async fn retract_observation(conn: &mut PgConnection, obs_id: Uuid, reason: &str) -> Result<()> {
    lifecycle::retract(conn, "observation", obs_id, reason).await
}

pub async fn confirm_observation(conn: &mut PgConnection, obs_id: Uuid) -> Result<()> {
    lifecycle::confirm_provisional(conn, "observation", obs_id).await
}

pub async fn get_observation(conn: &mut PgConnection, obs_id: Uuid) -> Result<Option<Observation>> {
    Ok(sqlx::query_as("select * from observation where id = $1")
        .bind(obs_id)
        .fetch_optional(conn)
        .await?)
}

/// Resolve a correction target within the original profile before checking its category and source.
pub async fn get_observation_for_profile(
    conn: &mut PgConnection,
    profile_id: Uuid,
    id: Uuid,
) -> Result<Option<Observation>> {
    Ok(
        sqlx::query_as("select * from observation where profile_id = $1 and id = $2")
            .bind(profile_id)
            .bind(id)
            .fetch_optional(conn)
            .await?,
    )
}

/// Those of these results that carry a sensitive label the caller may not read, or that a later version puts one
/// on ([`lifecycle::closed_versions`]). `reads_sensitive` takes the read scope of a category.
pub async fn closed_observations(
    conn: &mut PgConnection,
    rows: &[Observation],
    reads_sensitive: impl Fn(&str) -> bool,
) -> Result<HashSet<Uuid>> {
    let mut closed: HashSet<Uuid> = rows
        .iter()
        .filter(|r| !r.sensitivity.is_empty() && !reads_sensitive(category_scope(&r.category)))
        .map(|r| r.id)
        .collect();
    // a current row has no later version
    let replaced: Vec<Uuid> = rows
        .iter()
        .filter(|r| r.status != "current" && !closed.contains(&r.id))
        .map(|r| r.id)
        .collect();
    let later = lifecycle::closed_versions(conn, "observation", &replaced, |category| {
        category.is_some_and(|c| reads_sensitive(category_scope(c)))
    });
    closed.extend(later.await?);
    Ok(closed)
}

/// Those of these results that left the profile with their file: it was deleted or belongs to another profile now.
/// A correction by a person cites a source of its own, so the file that the result names counts too. A deletion
/// clears that name, and then the versions before the correction tell where the result came from. A correction that
/// cites another file of the profile keeps the result when the first file is deleted: the file it cites holds the value.
pub async fn left_with_file(conn: &mut PgConnection, profile_id: Uuid, ids: &[Uuid]) -> Result<HashSet<Uuid>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let left: Vec<Uuid> = sqlx::query_scalar(
        "with recursive version as ( \
           select id as named, id, supersedes, src_id, document_id from observation where id = any($1) \
           union select v.named, p.id, p.supersedes, p.src_id, p.document_id from version v \
           join src s on s.id = v.src_id cross join lateral ( \
             select id, supersedes, src_id, document_id from observation where id = v.supersedes offset 0) p \
           where v.supersedes is not null and v.document_id is null and s.document_id is null and not s.document_detached) \
         select distinct v.named from version v join src s on s.id = v.src_id \
         left join document cited on cited.id = s.document_id left join document own on own.id = v.document_id \
         where s.document_detached or s.profile_id <> $2 \
           or (s.document_id is not null and cited.profile_id is distinct from $2) \
           or (v.document_id is not null and own.profile_id is distinct from $2)",
    )
    .bind(ids)
    .bind(profile_id)
    .fetch_all(conn)
    .await?;
    Ok(left.into_iter().collect())
}

/// Approved observation versions in recorded order. Callers apply any additional provider and
/// source visibility before filtering by date or paging.
pub async fn list_observation_versions(
    conn: &mut PgConnection,
    perm: &Permission,
    as_of: Option<DateTime<Utc>>,
    view: lifecycle::VersionView,
) -> Result<Vec<Observation>> {
    let categories: Vec<_> = CATEGORIES.into_iter().filter(|c| perm.has(category_scope(c))).collect();
    let sensitive: Vec<_> = categories
        .iter()
        .copied()
        .filter(|c| perm.may_read_sensitive(category_scope(c)))
        .collect();
    let predicate = view.predicate("$2");
    let mut rows: Vec<Observation> = sqlx::query_as(AssertSqlSafe(format!(
        "select * from observation where profile_id = $1 and {predicate} \
         and category = any($3) and (category = any($4) or sensitivity = '{{}}') \
         order by recorded_at desc, id"
    )))
    .bind(perm.profile.id)
    .bind(as_of)
    .bind(categories)
    .bind(sensitive)
    .fetch_all(&mut *conn)
    .await?;
    let closed = closed_observations(conn, &rows, |scope| perm.may_read_sensitive(scope)).await?;
    rows.retain(|row| !closed.contains(&row.id));
    for row in &mut rows {
        if lifecycle::left_after(row.superseded_at, as_of) {
            row.status = "current".into();
            row.status_reason = None;
            row.superseded_at = None;
        }
    }
    Ok(rows)
}

pub async fn observation_history(conn: &mut PgConnection, obs_id: Uuid) -> Result<Vec<Map<String, Value>>> {
    lifecycle::history(conn, "observation", obs_id).await
}

/// The filters of `list_observations`. Empty strings and lists filter nothing, as in Python.
#[derive(Debug, Clone, Default)]
pub struct ObservationQuery {
    pub alias_group: Option<String>,
    pub loinc: Vec<String>,
    pub category: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    /// What the store knew then (the current view when None).
    pub as_of: Option<DateTime<Utc>>,
    /// Callers that serve a token without read:sensitive pass false and count the withheld rows
    /// themselves.
    pub exclude_sensitive: bool,
    pub limit: Option<i64>,
}

/// Visible observations for one profile, newest first.
pub async fn list_observations(
    conn: &mut PgConnection,
    profile_id: Uuid,
    q: &ObservationQuery,
) -> Result<Vec<Observation>> {
    let sql = format!(
        "select * from observation where profile_id = $1 and {} \
         and ($3::text is null or alias_group = $3) and ($4::text[] is null or loinc = any($4)) \
         and ($5::text is null or category = $5) and ($6::timestamptz is null or effective_at >= $6) \
         and ($7::timestamptz is null or effective_at <= $7) and ($2::timestamptz is null or effective_at <= $2) \
         and (not $8 or sensitivity = '{{}}') order by effective_at desc, id limit $9",
        lifecycle::visible_sql("", "$2")
    );
    let loinc = (!q.loinc.is_empty()).then_some(&q.loinc);
    let limit = q.limit.filter(|l| *l != 0);
    let mut rows: Vec<Observation> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(q.as_of)
        .bind(q.alias_group.as_deref().filter(|s| !s.is_empty()))
        .bind(loinc)
        .bind(q.category.as_deref().filter(|s| !s.is_empty()))
        .bind(q.since)
        .bind(q.until)
        .bind(q.exclude_sensitive)
        // rows are left out below only for a past day (a current row has no later version): the limit then counts
        // what remains
        .bind(limit.filter(|_| !q.exclude_sensitive || q.as_of.is_none()))
        .fetch_all(&mut *conn)
        .await?;
    if q.exclude_sensitive {
        let closed = closed_observations(conn, &rows, |_| false).await?;
        rows.retain(|row| !closed.contains(&row.id));
        rows.truncate(limit.and_then(|l| usize::try_from(l).ok()).unwrap_or(usize::MAX));
    }
    Ok(rows)
}

/// The newest visible observation per alias_group.
pub async fn latest_per_group(
    conn: &mut PgConnection,
    profile_id: Uuid,
    as_of: Option<DateTime<Utc>>,
    category: Option<&str>,
) -> Result<Vec<Observation>> {
    let sql = format!(
        "select distinct on (alias_group) * from observation where profile_id = $1 and {} \
         and ($3::text is null or category = $3) and ($2::timestamptz is null or effective_at <= $2) \
         order by alias_group, effective_at desc, recorded_at desc",
        lifecycle::visible_sql("", "$2")
    );
    Ok(sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(as_of)
        .bind(category.filter(|c| !c.is_empty()))
        .fetch_all(conn)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued() -> ObservationIn {
        ObservationIn::from_json(serde_json::json!({
            "profile_id": "00000000-0000-0000-0000-000000000001",
            "category": "laboratory",
            "source_kind": "clinical",
            "printed_name": "Glucose",
            "printed_value": "120",
            "printed_unit": "milligrams per deciliter",
            "unit_ucum": "mg/dL",
            "value_num": "120",
            "alias_group": "glucose",
            "derivation_version": "test",
            "effective_at": "2026-12-07T12:00:00+00:00",
        }))
        .expect("observation")
    }

    /// A reviewer who fixes the display unit and sends the unchanged UCUM code with it keeps the
    /// code: the judge checks the pair, and nothing is cleared behind the reviewer's back.
    #[test]
    fn a_display_edit_keeps_the_ucum_code_sent_with_it() {
        let edit = ObservationEdit::from_json(Some(&serde_json::json!({
            "printed_unit": "milligram per decilitre",
            "unit_ucum": "mg/dL",
        })))
        .expect("edit");
        let (obs, columns, edited) = edit.apply(queued(), EffectivePrecision::Exact).expect("applied");
        assert_eq!(obs.printed_unit.as_deref(), Some("milligram per decilitre"));
        assert_eq!(obs.unit_ucum.as_deref(), Some("mg/dL"));
        assert!(edited.unit);
        assert_eq!(edited.ucum.as_deref(), Some("mg/dL"));
        assert!(columns.contains("printed_unit"));
        // a display edited with no code sent drops the old code, which named the old display
        let edit = ObservationEdit::from_json(Some(&serde_json::json!({"printed_unit": "mmol/L"}))).expect("edit");
        let (obs, _, edited) = edit.apply(queued(), EffectivePrecision::Exact).expect("applied");
        assert_eq!(obs.unit_ucum, None);
        assert_eq!(edited.ucum, None);
        // the same code resent with the same display is no edit at all
        let edit = ObservationEdit::from_json(Some(&serde_json::json!({
            "printed_unit": "milligrams per deciliter",
            "unit_ucum": "mg/dL",
        })))
        .expect("edit");
        let (obs, columns, edited) = edit.apply(queued(), EffectivePrecision::Exact).expect("applied");
        assert!(!edited.unit && columns.is_empty());
        assert_eq!(obs.unit_ucum.as_deref(), Some("mg/dL"));
    }

    /// An accept's edits name only columns a reviewer may change (HTTP 400 for any other key); a
    /// value one of those columns cannot hold is an invalid edit (HTTP 422).
    #[test]
    fn a_bad_value_of_an_editable_column_is_invalid() {
        let bad = ObservationEdit::from_json(Some(&serde_json::json!({"value_num": "not a number"})));
        assert!(matches!(bad, Err(Error::Invalid(_))), "{bad:?}");
        let bad = ObservationEdit::from_json(Some(&serde_json::json!({"loinc": 7})));
        assert!(matches!(bad, Err(Error::Invalid(_))), "{bad:?}");
        let unknown = ObservationEdit::from_json(Some(&serde_json::json!({"interpretation": "H"})));
        assert!(matches!(unknown, Err(Error::BadRequest(_))), "{unknown:?}");
        let mixed = ObservationEdit::from_json(Some(&serde_json::json!({"fhir": {}, "value_num": "x"})));
        assert!(matches!(mixed, Err(Error::BadRequest(_))), "{mixed:?}");
        assert!(matches!(
            ObservationEdit::from_json(Some(&serde_json::json!([]))),
            Err(Error::BadRequest(_))
        ));
    }

    #[test]
    fn observation_edit_enforces_range_bound_and_non_lab_rules() {
        // Cleared printed range combined with a numeric bound is refused in ObservationEdit itself.
        let edit = ObservationEdit::from_json(Some(&serde_json::json!({
            "printed_ref_range": null,
            "ref_high": "110",
        })))
        .expect("edit");
        assert!(matches!(
            edit.apply(queued(), EffectivePrecision::Exact),
            Err(Error::Invalid(_))
        ));

        // Explicitly resubmitted range text is preserved for judge validation even when equal to
        // the queued text, rather than being overwritten by auto-generated `written`.
        let mut q = queued();
        q.printed_ref_range = Some("< 5".into());
        q.ref_high = Some(Decimal::from(5));
        let edit = ObservationEdit::from_json(Some(&serde_json::json!({
            "ref_low": "1",
            "printed_ref_range": "< 5",
        })))
        .expect("edit");
        let (obs, _, edited) = edit.apply(q, EffectivePrecision::Exact).expect("applied");
        assert!(edited.bounds);
        assert_eq!(obs.printed_ref_range.as_deref(), Some("< 5"));

        // Text-only range edit on a non-laboratory row with numeric bounds is refused rather than
        // silently clearing bounds that `judged` will not rebuild.
        let mut vital = queued();
        vital.category = "vital-signs".into();
        vital.printed_ref_range = Some("100 - 130".into());
        vital.ref_low = Some(Decimal::from(100));
        vital.ref_high = Some(Decimal::from(130));
        let edit = ObservationEdit::from_json(Some(&serde_json::json!({
            "printed_ref_range": "100–130",
        })))
        .expect("edit");
        assert!(matches!(
            edit.apply(vital, EffectivePrecision::Exact),
            Err(Error::Invalid(_))
        ));
    }

    /// Issue 593: outside the laboratory a placeholder is no unit code, typed or queued.
    #[test]
    fn a_placeholder_code_on_a_non_lab_result_is_a_code_not_sent() {
        // (queued code, edits, printed unit and code stored, whether the unit counts as edited)
        let cases = [
            (
                "kg",
                serde_json::json!({"unit_ucum": "-"}),
                Some("kg"),
                Some("kg"),
                false,
            ),
            (
                "kg",
                serde_json::json!({"unit_ucum": "－"}),
                Some("kg"),
                Some("kg"),
                false,
            ),
            (
                "kg",
                serde_json::json!({"printed_unit": "g", "unit_ucum": "--"}),
                Some("g"),
                None,
                true,
            ),
            ("kg", serde_json::json!({"unit_ucum": null}), None, None, true),
            ("kg", serde_json::json!({"unit_ucum": " "}), None, None, true),
            ("kg", serde_json::json!({"unit_ucum": "g"}), Some("g"), Some("g"), true),
            // queued before the import read a placeholder as no code
            ("-", serde_json::json!({}), Some("kg"), None, false),
            ("-", serde_json::json!({"unit_ucum": "-"}), Some("kg"), None, false),
            ("-", serde_json::json!({"unit_ucum": null}), Some("kg"), None, false),
            ("-", serde_json::json!({"unit_ucum": ""}), Some("kg"), None, false),
            (
                "-",
                serde_json::json!({"printed_unit": "g", "unit_ucum": "-"}),
                Some("g"),
                None,
                true,
            ),
            (
                ".",
                serde_json::json!({"unit_ucum": "kg"}),
                Some("kg"),
                Some("kg"),
                true,
            ),
        ];
        for (code, edits, printed, stored, unit_edited) in cases {
            for archive in [false, true] {
                let mut vital = queued();
                vital.category = "vital-signs".into();
                vital.printed_unit = Some("kg".into());
                vital.unit_ucum = Some(code.into());
                let (obs, _, edited) = ObservationEdit::from_json(Some(&edits))
                    .expect("edit")
                    .apply_with_archive(vital, EffectivePrecision::Exact, archive)
                    .expect("applied");
                // an archive approval keeps what the paper printed when only the code is edited
                let code_alone = unit_edited && edits.get("printed_unit").is_none();
                let printed = if archive && code_alone { Some("kg") } else { printed };
                let what = format!("queued {code}, {edits}, archive {archive}");
                assert_eq!(obs.printed_unit.as_deref(), printed, "{what}");
                assert_eq!(obs.unit_ucum.as_deref(), stored, "{what}");
                assert_eq!(
                    edited.ucum.as_deref().filter(|_| edited.unit),
                    stored.filter(|_| unit_edited),
                    "{what}"
                );
                assert_eq!(edited.unit, unit_edited, "{what}");
            }
        }
        // a laboratory row keeps the text: its judge refuses a code it cannot read
        let edit = ObservationEdit::from_json(Some(&serde_json::json!({"unit_ucum": "-"}))).expect("edit");
        let (obs, _, edited) = edit.apply(queued(), EffectivePrecision::Exact).expect("applied");
        assert_eq!(
            (obs.unit_ucum.as_deref(), edited.ucum.as_deref()),
            (Some("-"), Some("-"))
        );
    }

    fn stored() -> Observation {
        let at = DateTime::parse_from_rfc3339("2026-05-05T12:00:00Z")
            .expect("time")
            .to_utc();
        Observation {
            id: Uuid::from_u128(1),
            profile_id: Uuid::from_u128(2),
            category: "laboratory".into(),
            document_id: None,
            candidate_row_id: None,
            source_kind: "clinical".into(),
            printed_name: "Ferritin".into(),
            printed_value: "150".into(),
            printed_unit: Some("ng/mL".into()),
            printed_ref_range: Some("10 - 291".into()),
            printed_flag: None,
            value_num: Some(Decimal::new(150, 0)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: Some(Decimal::new(10, 0)),
            ref_high: Some(Decimal::new(291, 0)),
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: Some("2276-4".into()),
            alias_group: "ferritin@labnorte".into(),
            unit_ucum: Some("ng/mL".into()),
            value_canonical: Some(Decimal::new(150, 0)),
            unit_canonical: Some("ng/mL".into()),
            interpretation: Some("N".into()),
            derivation_version: "test".into(),
            effective_at: at,
            effective_precision: "date".into(),
            effective_date: Some(at.date_naive()),
            effective_offset_minutes: None,
            effective_dedup_key: "2026-05-05".into(),
            recorded_at: at,
            src_id: "src:test".into(),
            report_key: None,
            accepted_by: "auto".into(),
            reviewed_by: None,
            reviewed_at: None,
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            superseded_at: None,
            sensitivity: vec![],
            fhir: Value::Null,
            source_fhir: None,
        }
    }

    /// Whether the two rows read the same, asked of the fields and of their JSON.
    fn reads_the_same(a: &Observation, b: &Observation) -> bool {
        let (a, b) = (read_fields(a), read_fields(b));
        let json = |fields: &ReadFields| serde_json::to_string(fields).expect("json");
        assert_eq!(
            a == b,
            json(&a) == json(&b),
            "the JSON must tell the same: {a:?}, {b:?}"
        );
        a == b
    }

    /// The stored row with one column set to another value.
    macro_rules! with {
        ($column:ident, $value:expr) => {{
            let mut row = stored();
            row.$column = $value;
            row
        }};
    }

    /// Each field a reviewer can edit is one a person reads. The macro takes `ObservationEdit` apart with no `..`, so
    /// a new field of it does not compile here until it has a value below.
    #[test]
    fn every_field_an_edit_can_set_is_a_read_field() {
        macro_rules! each_edit {
            ($($field:ident: $value:expr,)*) => {{
                // `shown_range` is no column: it repeats the range that the card showed
                let ObservationEdit { shown_range: _, $($field: _,)* } = ObservationEdit::default();
                [$((stringify!($field), with!($field, $value)),)*]
            }};
        }
        let text = || Some("other".to_string());
        let rows = each_edit! {
            printed_name: "Ferritin, serum".into(),
            printed_value: "150.5".into(),
            value_num: Some(Decimal::new(1505, 1)),
            value_cmp: Some("<".into()),
            value_text: text(),
            value_code: text(),
            printed_unit: text(),
            unit_ucum: Some("ug/L".into()),
            printed_ref_range: None,
            ref_low: Some(Decimal::new(11, 0)),
            ref_high: None,
            printed_flag: Some("H".into()),
            effective_at: stored().effective_at + chrono::Duration::minutes(1),
            loinc: None,
            alias_group: "transferrin@labnorte".into(),
            method: text(),
            specimen: text(),
        };
        assert!(reads_the_same(&stored(), &stored()));
        for (field, row) in rows {
            assert!(!reads_the_same(&stored(), &row), "{field}");
        }
    }

    /// The same instant read as a day, or at another offset, is another time.
    #[test]
    fn the_time_is_read_with_its_precision_offset_and_day() {
        let day = NaiveDate::from_ymd_opt(2026, 5, 6);
        for (what, row) in [
            ("precision", with!(effective_precision, "exact".into())),
            ("offset", with!(effective_offset_minutes, Some(120))),
            ("day", with!(effective_date, day)),
        ] {
            assert!(!reads_the_same(&stored(), &row), "{what}");
        }
    }

    /// Zeros at the end change no number. A digit that a float cannot hold does.
    #[test]
    fn numbers_are_read_by_their_exact_value() {
        let number = |text: &str| Some(text.parse::<Decimal>().expect("number"));
        for (value, low, high) in [("150.0", "10.0", "291.0"), ("150.00", "10.00", "291.00")] {
            assert!(reads_the_same(&stored(), &with!(value_num, number(value))), "{value}");
            assert!(reads_the_same(&stored(), &with!(ref_low, number(low))), "{low}");
            assert!(reads_the_same(&stored(), &with!(ref_high, number(high))), "{high}");
        }
        let (a, b) = (number("0.12345678901234567890"), number("0.12345678901234567891"));
        assert!(!reads_the_same(&with!(value_num, a), &with!(value_num, b)));
    }

    /// What the server calculates, the labels, and the lab part of the group are not in it.
    #[test]
    fn labels_calculated_columns_and_the_lab_are_not_read_fields() {
        let basis = serde_json::json!({"source": "typed", "lang": "en"});
        let basis = sqlx::types::Json(serde_json::from_value::<RefBasis>(basis).expect("basis"));
        for (what, row) in [
            ("labels", with!(sensitivity, vec!["reproductive".into()])),
            ("canonical value", with!(value_canonical, None)),
            ("canonical unit", with!(unit_canonical, None)),
            ("verdict", with!(interpretation, Some("H".into()))),
            ("range basis", with!(ref_basis, Some(basis))),
            (
                "range condition",
                with!(ref_applies, Some(serde_json::json!({"sex": "female"}))),
            ),
            ("lab", with!(alias_group, "ferritin@labsur".into())),
            ("id", with!(id, Uuid::from_u128(3))),
            ("derivation", with!(derivation_version, "later".into())),
        ] {
            assert!(reads_the_same(&stored(), &row), "{what}");
        }
        let json = serde_json::to_string(&read_fields(&stored())).expect("json");
        assert!(!json.contains("labnorte"), "{json}");
    }
}
