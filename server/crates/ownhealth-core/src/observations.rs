//! Observation commit API: insert, supersede, retract, confirm, query (`core/observations.py`).
//!
//! Every observation needs a source (`SrcIn` or an existing src id). The printed fields are the
//! truth layer and never change; the derived fields (loinc, unit_ucum, value_canonical,
//! interpretation) come from the normalizer (lane A) and carry `derivation_version`.

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::AssertSqlSafe;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::access::Permission;
use crate::error::{Error, Result};
use crate::lifecycle;
use crate::provenance::{SrcRef, ensure_src};
use crate::pyjson::{self, row};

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
    /// The received resource for imports; built from the columns otherwise.
    #[serde(default)]
    pub fhir: Option<Value>,
}

impl ObservationIn {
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
    /// What the reference range is read with; none on rows stored before migration 1394.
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
    pub fhir: Value,
}

impl Observation {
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

    /// The stored [`RefBasis`], or none for a row stored before migration 1394.
    pub fn basis(&self) -> Option<&RefBasis> {
        self.ref_basis.as_ref().map(|b| &b.0)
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

/// Lane A's judge (see [`register_judge`]): the lab row as it will be stored with `timing`, with the
/// reference range, flag and [`RefBasis`] rederive would give it. `received` marks a row from a
/// structured source, for a row that carries no basis yet.
pub type Judge = for<'c> fn(
    &'c mut PgConnection,
    ObservationIn,
    EffectiveTiming,
    bool,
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
    received: bool,
) -> Result<ObservationIn> {
    let judge = JUDGE.read().ok().and_then(|j| *j);
    match judge {
        Some(judge) if obs.category == "laboratory" => judge(conn, obs, timing, received).await,
        _ => Ok(obs),
    }
}

/// `obs` with the bounds a reviewer typed on an accept stored as a typed range, as hand entry stores
/// typed bounds: the range text is written from them (`lo - hi`, `≤ hi`, `≥ lo`) and read on a typed
/// basis, which reads the same in every unit. A no-op unless `edited` names a bound and not the
/// range text. Bounds out of order, or on a text value, are refused, as on the form.
pub fn typed_bounds(mut obs: ObservationIn, edited: &std::collections::BTreeSet<String>) -> Result<ObservationIn> {
    let bounds = edited.contains("ref_low") || edited.contains("ref_high");
    if !bounds || edited.contains("printed_ref_range") {
        return Ok(obs);
    }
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
    obs.printed_ref_range = match (obs.ref_low, obs.ref_high) {
        (Some(lo), Some(hi)) => Some(format!("{lo} - {hi}")),
        (None, Some(hi)) => Some(format!("≤ {hi}")),
        (Some(lo), None) => Some(format!("≥ {lo}")),
        (None, None) => None,
    };
    obs.ref_applies = None;
    obs.ref_basis = Some(RefBasis {
        source: BoundsSource::Typed,
        unit: obs.printed_unit.clone(),
        lang: "en".into(),
    });
    Ok(obs)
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
        EffectivePrecision::Exact => {
            let offset_secs = obs.effective_at.offset().local_minus_utc();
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
            Some(mins as i16)
        }
    };
    let src = match src {
        SrcRef::New(s) if s.profile_id.is_none() => SrcRef::New(crate::provenance::SrcIn {
            profile_id: Some(obs.profile_id),
            ..s.clone()
        }),
        other => other.clone(),
    };
    let src_id = ensure_src(&mut *conn, &src, Some(obs.profile_id)).await?;
    let resource = obs.fhir.clone().unwrap_or_else(|| {
        crate::fhir::observation_with_date(obs, opts.status, opts.effective_precision, effective_date)
    });
    let id: Uuid = sqlx::query_scalar(
        "insert into observation (profile_id, category, source_kind, printed_name, printed_value, printed_unit, \
         printed_ref_range, printed_flag, value_num, value_cmp, value_text, value_code, method, ref_low, ref_high, \
         ref_applies, specimen, loinc, alias_group, unit_ucum, value_canonical, unit_canonical, interpretation, \
         derivation_version, effective_at, effective_precision, effective_date, effective_offset_minutes, \
         document_id, candidate_row_id, report_key, sensitivity, src_id, \
         accepted_by, status, reviewed_by, supersedes, fhir, reviewed_at, ref_basis) values ($1, $2, $3, $4, $5, $6, \
         $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, \
         $29, $30, $31, $32, $33, $34, $35, $36, $37, $38, case when $36::uuid is null then null else now() end, $39) \
         returning id",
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
    .fetch_one(conn)
    .await?;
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

/// Replace an observation while preserving the new reading's review status and provenance.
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
    lifecycle::mark_superseded(&mut tx, "observation", old_id, Some(reason)).await?;
    let committed = commit_observation(
        &mut tx,
        new,
        src,
        CommitOptions {
            supersedes: Some(old_id),
            ..*options
        },
    )
    .await?;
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
    replacement.sensitivity.clone_from(&previous.sensitivity);

    let mut tx = sqlx::Connection::begin(conn).await?;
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
    .fetch_all(conn)
    .await?;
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
    Ok(sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(q.as_of)
        .bind(q.alias_group.as_deref().filter(|s| !s.is_empty()))
        .bind(loinc)
        .bind(q.category.as_deref().filter(|s| !s.is_empty()))
        .bind(q.since)
        .bind(q.until)
        .bind(q.exclude_sensitive)
        .bind(q.limit.filter(|l| *l != 0))
        .fetch_all(conn)
        .await?)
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
