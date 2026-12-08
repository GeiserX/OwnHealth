//! The parts of `normalize/__init__.py` that read or write the database: `normalize_row` with its
//! duplicate check, household aliases, `rederive` and its job.

use chrono::{DateTime, Datelike, Duration, FixedOffset, Local, NaiveDate, TimeZone, Utc};
use futures::future::BoxFuture;
use ownhealth_core::acceptance::Check;
use ownhealth_core::fhir::received_ucum;
use ownhealth_core::jobs::{self, EnqueueOptions, Job, JobContext, JobError};
use ownhealth_core::observations::{
    CommitOptions, EffectiveTiming, Observation, ObservationIn, supersede_observation_with_options,
};
use ownhealth_core::provenance::SrcRef;
use ownhealth_core::pyjson::py_decimal_str;
use ownhealth_core::review::{ReviewItemIn, create_item};
use ownhealth_core::{Error, Result};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::text::{is_literal_result, looks_like_range, py_repr};
use crate::{
    DeriveIn, Derived, Normalized, ParsedValue, RefRange, RowIn, derivation_version, derive, derive_measurement,
    parse_range, parse_value, pick_range, tables,
};

const LANE: &str = "lane A (ownhealth-normalize)";

fn fail(name: &str, reason: &str, detail: String) -> Check {
    Check {
        detail: Some(detail),
        ..Check::fail(name, reason)
    }
}

#[derive(sqlx::FromRow, Default)]
struct ProfileFacts {
    household_id: Option<Uuid>,
    sex_at_birth: Option<String>,
    birth_date: Option<NaiveDate>,
}

async fn profile(conn: &mut PgConnection, profile_id: Uuid) -> Result<ProfileFacts> {
    Ok(
        sqlx::query_as("select household_id, sex_at_birth, birth_date from profile where id = $1")
            .bind(profile_id)
            .fetch_optional(conn)
            .await?
            .unwrap_or_default(),
    )
}

/// Age in completed calendar years on the observation date.
pub fn age_at(birth: Option<NaiveDate>, on: NaiveDate) -> Option<i32> {
    let b = birth?;
    Some(on.year() - b.year() - i32::from((on.month(), on.day()) < (b.month(), b.day())))
}

/// A profile's sex at birth as reference bands read it: `female` or `male`, else unknown. The stored
/// value `unknown` and a blank are both missing, never a third sex that matches unlabelled bands.
pub fn known_sex(sex_at_birth: Option<&str>) -> Option<&'static str> {
    match sex_at_birth.map(str::trim) {
        Some("female") => Some("female"),
        Some("male") => Some("male"),
        _ => None,
    }
}

/// Everything a reference band is picked by, derived once from the timing the row will be stored
/// with: the calendar date readers will see, the known sex, and the age on that date. Fields are
/// private and the only constructor takes the stored timing, so no writer can judge a result on
/// one date or sex and store another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JudgingContext {
    timing: EffectiveTiming,
    sex: Option<&'static str>,
    age: Option<i32>,
}

impl JudgingContext {
    pub fn new(timing: EffectiveTiming, sex_at_birth: Option<&str>, birth_date: Option<NaiveDate>) -> Self {
        JudgingContext {
            timing,
            sex: known_sex(sex_at_birth),
            age: age_at(birth_date, timing.calendar_date()),
        }
    }

    /// The context for `timing` with the profile's facts read from the database.
    pub async fn load(conn: &mut PgConnection, profile_id: Uuid, timing: EffectiveTiming) -> Result<Self> {
        let prof = profile(conn, profile_id).await?;
        Ok(Self::new(timing, prof.sex_at_birth.as_deref(), prof.birth_date))
    }

    /// The timing this context was derived from: commit with exactly this.
    pub fn timing(&self) -> EffectiveTiming {
        self.timing
    }

    /// The calendar date the row will be stored on, and judged on.
    pub fn date(&self) -> NaiveDate {
        self.timing.calendar_date()
    }

    pub fn sex(&self) -> Option<&'static str> {
        self.sex
    }

    pub fn age(&self) -> Option<i32> {
        self.age
    }
}

/// One printed lab row to an ObservationIn plus every validator result (dimension, plausibility,
/// flag mismatch, range parse, duplicate, conflict). The caller adds grounding and identity checks
/// and routes the row through `core::review::route_fact`.
pub async fn normalize_row(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Normalized> {
    normalize_with_previous(conn, row, None, None, None, false).await
}

/// Normalize a lab PDF row, including literal values printed for qualitative analytes.
pub async fn normalize_pdf_row(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Normalized> {
    normalize_with_previous(conn, row, None, None, None, true).await
}

/// The lab of a stored row's report. A correction keeps its report, so it resolves an unmapped
/// name with this lab, as the import and rederive do; otherwise it lands in another trend series.
pub async fn report_provider(conn: &mut PgConnection, document_id: Option<Uuid>) -> Result<Option<String>> {
    Ok(match document_id {
        Some(id) => sqlx::query_scalar("select provider_name from document where id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten(),
        None => None,
    })
}

/// The language a stored row's printed range is read in: its document's, else English (rederive's rule).
pub async fn range_language(conn: &mut PgConnection, document_id: Option<Uuid>) -> Result<&'static str> {
    let doc_lang: Option<String> = match document_id {
        Some(id) => sqlx::query_scalar("select language from document where id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten(),
        None => None,
    };
    Ok(
        match doc_lang
            .as_deref()
            .and_then(|l| tables::LANGS.iter().copied().find(|known| *known == l))
        {
            Some(known) => known,
            _ => "en",
        },
    )
}

/// True when `obs_id` or any observation it superseded came from `fhir_import`, so its stored
/// numeric reference bounds are received truth and must never be re-picked from printed text.
pub async fn has_fhir_bounds(conn: &mut PgConnection, obs_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "with recursive chain (id, src_id, supersedes) as ( \
             select id, src_id, supersedes from observation where id = $1 \
             union \
             select p.id, p.src_id, p.supersedes from observation p join chain c on p.id = c.supersedes \
         ) \
         select exists (select 1 from chain c join src s on s.id = c.src_id where s.kind = 'fhir_import')",
    )
    .bind(obs_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// Normalize edited measurement fields using the stored parse for any unchanged value or range.
/// A validated value or ordinal-code edit can supply a fresh parse.
pub async fn normalize_correction(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    previous: &Observation,
    corrected_value: Option<ParsedValue>,
) -> Result<Normalized> {
    normalize_with_previous(conn, row, Some(previous), corrected_value, None, false).await
}

/// Normalize a row a structured source sent (FHIR): its value and its numeric reference bounds are
/// the received ones, so it is judged on exactly what it stores.
pub async fn normalize_received_row(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    received: &crate::Received,
) -> Result<Normalized> {
    // the printed text still says whether it reads two ways ("1.200" in a Spanish resource)
    let printed = parse_value(row.printed_value, row.lang, row.printed_unit)?;
    let value = ParsedValue {
        printed: row.printed_value.to_string(),
        value: received.value_num,
        comparator: received.value_cmp.clone(),
        text_code: received.value_code.clone(),
        reason: printed.reason,
    };
    normalize_with_previous(conn, row, None, Some(value), Some(received), false).await
}

async fn normalize_with_previous(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    previous: Option<&Observation>,
    corrected_value: Option<ParsedValue>,
    received: Option<&crate::Received>,
    pdf: bool,
) -> Result<Normalized> {
    let prof = profile(&mut *conn, row.profile_id).await?;
    let unchanged_value = previous.filter(|old| corrected_value.is_none() && old.printed_value == row.printed_value);
    let pv = if let Some(parsed) = corrected_value {
        parsed
    } else if let Some(old) = unchanged_value {
        ParsedValue {
            printed: old.printed_value.clone(),
            value: old.value_num,
            comparator: old.value_cmp.clone(),
            text_code: old.value_code.clone(),
            reason: None,
        }
    } else {
        parse_value(row.printed_value, row.lang, row.printed_unit)?
    };
    let mut checks: Vec<Check> = Vec::new();
    let value_is_range = looks_like_range(row.printed_value);
    let is_titre = crate::text::printed_titre(row.printed_value).is_some();
    if let Some(reason) = &pv.reason
        && (!pdf || !value_is_range)
    {
        checks.push(fail(
            "value",
            reason,
            format!(
                "the value {} reads two ways in a {} report",
                py_repr(row.printed_value),
                row.lang
            ),
        ));
    }
    if value_is_range {
        checks.push(fail(
            "value_is_range",
            "value_is_range",
            format!("the value {} looks like a range", py_repr(row.printed_value)),
        ));
    } else if !pdf
        && pv.value.is_none()
        && crate::text::known_text_code(pv.text_code.as_deref(), pv.value, Some(row.printed_value)).is_none()
        && !is_titre
    {
        checks.push(fail(
            "value",
            "implausible",
            format!("no number or known result in {}", py_repr(row.printed_value)),
        ));
    }

    let printed_range = row.printed_range.filter(|r| !r.is_empty());
    let ctx = JudgingContext::new(row.timing, prof.sex_at_birth.as_deref(), prof.birth_date);
    let literal_result = pdf && is_literal_result(row.printed_value);
    // judged as the row will be stored: the value it stores, in the unit saved now, with bounds from
    // the source the row's bounds come from (see `RangeInput`)
    let (stored, range_lang) = match (previous, received) {
        (Some(old), _) => {
            // a correction reads the stored range in the language it was printed in
            let range_lang = range_language(&mut *conn, old.document_id).await?;
            let received_bounds = has_fhir_bounds(&mut *conn, old.id).await?;
            (
                RangeInput::replacing(old, received_bounds, pv.value, row.printed_unit),
                range_lang,
            )
        }
        (None, Some(rc)) => (
            RangeInput::received(
                printed_range,
                rc.ref_low,
                rc.ref_high,
                pv.value,
                rc.printed_unit.as_deref(),
            ),
            row.lang,
        ),
        (None, None) => (RangeInput::fresh(printed_range, pv.value, row.printed_unit), row.lang),
    };
    let resolved = resolve_stored_range(&stored, range_lang, &ctx)?;
    if let Some(c) = resolved.check() {
        checks.push(c.clone());
    }
    let range: Option<RefRange> = resolved.range().cloned();
    let (derived, _res, dchecks) = derive_measurement(
        Some(&mut *conn),
        &DeriveIn {
            printed_name: row.printed_name,
            printed_unit: row.printed_unit,
            value: pv.value,
            comparator: pv.comparator.as_deref(),
            text_code: pv.text_code.as_deref(),
            printed_value: Some(row.printed_value),
            range: range.as_ref(),
            printed_flag: row.printed_flag,
            lang: row.lang,
            specimen: row.specimen,
            method: row.method,
            provider: row.provider,
            loinc: row.loinc,
            household_id: prof.household_id,
        },
        pdf,
    )
    .await?;
    checks.extend(dchecks);
    let value_text = if let Some(old) = unchanged_value {
        old.value_text.clone()
    } else if pdf {
        let loinc = derived.loinc.as_ref().and_then(|code| tables::loinc_codes().get(code));
        let has_text = row.printed_value.chars().any(char::is_alphanumeric) && !row.printed_value.contains("(cid:");
        let qualitative = loinc.is_some_and(|code| matches!(code.scale.as_str(), "Ord" | "Nom"));
        let recognizable = pv.text_code.is_some() || literal_result;
        let text_allowed = match loinc {
            Some(code) if code.property == "Titr" => literal_result,
            Some(_) if qualitative => recognizable,
            Some(_) => false,
            None => recognizable,
        };
        let unparsed = pv.value.is_none() && pv.reason.is_none() && !value_is_range;
        // Derive already flags coded text on quantitative LOINCs.
        if (unparsed && !text_allowed && pv.text_code.is_none() && !is_titre)
            || (qualitative && pv.value.is_some() && pv.reason.is_none() && !recognizable)
        {
            checks.push(fail(
                "value",
                "implausible",
                format!("no number or known result in {}", py_repr(row.printed_value)),
            ));
        }
        (unparsed && text_allowed && has_text).then(|| row.printed_value.to_string())
    } else {
        (pv.text_code.is_some() || is_titre)
            .then(|| row.printed_value.trim().to_string())
            .filter(|s| crate::text::is_meaningful_text(s))
    };
    checks.extend(
        duplicates(
            &mut *conn,
            row.profile_id,
            &derived,
            &pv,
            row.timing.at(),
            row.document_id,
        )
        .await?,
    );
    let observation = ObservationIn {
        profile_id: row.profile_id,
        category: "laboratory".into(),
        source_kind: "clinical".into(),
        printed_name: row.printed_name.into(),
        printed_value: row.printed_value.into(),
        printed_unit: row.printed_unit.map(String::from),
        printed_ref_range: row.printed_range.map(String::from),
        printed_flag: row.printed_flag.map(String::from),
        value_num: pv.value,
        value_cmp: pv.comparator.clone(),
        value_text,
        value_code: pv.text_code.clone(),
        method: derived.method,
        // the bounds that judge the value are the bounds that are stored (`resolve_stored_range`)
        ref_low: resolved.ref_low(),
        ref_high: resolved.ref_high(),
        ref_applies: resolved.ref_applies(),
        specimen: derived.specimen,
        loinc: derived.loinc,
        alias_group: derived.alias_group,
        unit_ucum: derived.unit_ucum,
        value_canonical: derived.value_canonical,
        unit_canonical: derived.unit_canonical,
        interpretation: derived.interpretation,
        derivation_version: derivation_version(),
        effective_at: row.timing.at(),
        document_id: None,
        candidate_row_id: None,
        report_key: None,
        sensitivity: Vec::new(),
        fhir: None,
    };
    Ok(Normalized { observation, checks })
}

#[derive(sqlx::FromRow)]
struct Accepted {
    id: Uuid,
    value_canonical: Option<Decimal>,
    value_num: Option<Decimal>,
    value_code: Option<String>,
    value_cmp: Option<String>,
    method: Option<String>,
    document_id: Option<Uuid>,
}

fn blank(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// One fact from two sources (architecture.md, dedup): same alias group and day, equal value, the
/// same comparator and the same method (both empty counts as equal), from another source. A direct
/// and a calculated LDL are two analytes, not a conflict; `<5` beside `5` is a conflict; rows of one
/// source are never merged.
async fn duplicates(
    conn: &mut PgConnection,
    profile_id: Uuid,
    derived: &Derived,
    pv: &ParsedValue,
    effective_at: DateTime<FixedOffset>,
    document_id: Option<Uuid>,
) -> Result<Vec<Check>> {
    let rows: Vec<Accepted> = sqlx::query_as(
        "select id, value_canonical, value_num, value_code, value_cmp, method, document_id from observation \
         where profile_id = $1 and alias_group = $2 and status in ('current', 'provisional') \
         and superseded_at is null and effective_at between $3 and $4 order by effective_at, id",
    )
    .bind(profile_id)
    .bind(&derived.alias_group)
    .bind(effective_at - Duration::days(1))
    .bind(effective_at + Duration::days(1))
    .fetch_all(conn)
    .await?;
    let rows: Vec<Accepted> = rows
        .into_iter()
        .filter(|r| blank(&r.method) == blank(&derived.method))
        .collect();
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mine = derived.value_canonical.or(pv.value);
    let tolerance = Decimal::new(1, 6);
    let mut conflict: Option<Uuid> = None;
    for r in &rows {
        let theirs = r.value_canonical.or(r.value_num);
        let same_number = match (mine, theirs) {
            (Some(a), Some(b)) => match (a.checked_sub(b), b.abs().checked_mul(tolerance)) {
                (Some(diff), Some(limit)) => diff.abs() <= limit,
                _ => false,
            },
            _ => false,
        };
        let same_code = pv
            .text_code
            .as_deref()
            .is_some_and(|c| !c.is_empty() && Some(c) == r.value_code.as_deref());
        if (same_number || same_code) && blank(&r.value_cmp) == pv.comparator.as_deref().filter(|c| !c.is_empty()) {
            if document_id.is_some() && r.document_id == document_id {
                continue; // the same source twice: never merged
            }
            return Ok(vec![fail(
                "duplicate",
                "duplicate",
                format!("the same value is already accepted as observation {}", r.id),
            )]);
        }
        conflict = conflict.or(Some(r.id));
    }
    Ok(match conflict {
        None => Vec::new(),
        Some(id) => vec![fail(
            "conflict",
            "conflict",
            format!("another value for this analyte and day is accepted ({id})"),
        )],
    })
}

// -------------------------------------------------------------------- aliases ----

#[derive(Debug, Clone, Default)]
pub struct AliasIn<'a> {
    pub household_id: Uuid,
    pub alias: &'a str,
    pub alias_group: &'a str,
    pub lang: Option<&'a str>,
    pub added_by: Option<Uuid>,
    pub unit: Option<&'a str>,
    pub specimen: Option<&'a str>,
    pub loinc: Option<&'a str>,
}

/// A household's own alias ("add alias" from the review queue). The group must be a curated one.
/// Python's `AliasError` is `Error::Invalid` here.
pub async fn add_alias(conn: &mut PgConnection, a: &AliasIn<'_>) -> Result<Uuid> {
    if !tables::groups().contains_key(a.alias_group) {
        return Err(Error::Invalid(format!(
            "unknown alias_group {}",
            py_repr(a.alias_group)
        )));
    }
    if let Some(l) = a.loinc.filter(|l| !l.is_empty())
        && tables::loinc_codes()
            .get(l)
            .is_none_or(|c| c.alias_group != a.alias_group)
    {
        return Err(Error::Invalid(format!("LOINC {l} is not a code of {}", a.alias_group)));
    }
    let norm = tables::fold(a.alias);
    if norm.is_empty() || tables::panels().contains(&norm) {
        return Err(Error::Invalid("a panel or category name cannot be an alias".into()));
    }
    Ok(sqlx::query_scalar(
        "insert into analyte_alias (household_id, alias, alias_norm, lang, alias_group, loinc, unit, specimen, \
         added_by) values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         on conflict (coalesce(household_id::text, ''), alias_norm, coalesce(lang, ''), coalesce(unit, ''), \
         coalesce(specimen, '')) do update set alias_group = excluded.alias_group, loinc = excluded.loinc, \
         alias = excluded.alias, added_by = excluded.added_by returning id",
    )
    .bind(a.household_id)
    .bind(a.alias)
    .bind(&norm)
    .bind(a.lang)
    .bind(a.alias_group)
    .bind(a.loinc)
    .bind(a.unit)
    .bind(a.specimen)
    .bind(a.added_by)
    .fetch_one(conn)
    .await?)
}

// ------------------------------------------------------------------- rederive ----

#[derive(sqlx::FromRow)]
struct RederiveRow {
    #[sqlx(flatten)]
    o: Observation,
    doc_lang: Option<String>,
    provider_name: Option<String>,
    household_id: Uuid,
    sex_at_birth: Option<String>,
    birth_date: Option<NaiveDate>,
    src_kind: Option<String>,
}

/// `_json`: decimals as their `str`, everything else as it is.
fn json_of_decimal(v: Option<Decimal>) -> Value {
    v.map_or(Value::Null, |d| Value::String(py_decimal_str(&d)))
}

fn json_of_str(v: &Option<String>) -> Value {
    v.as_ref().map_or(Value::Null, |s| Value::String(s.clone()))
}

/// The derived columns (and any re-picked reference band columns) that changed, as `[old, new]` pairs.
fn diff(o: &Observation, d: &Derived, r: &ResolvedRange) -> Map<String, Value> {
    let mut out = Map::new();
    let mut text = |k: &str, a: &Option<String>, b: &Option<String>| {
        if a != b {
            out.insert(k.into(), json!([json_of_str(a), json_of_str(b)]));
        }
    };
    text("loinc", &o.loinc, &d.loinc);
    let group = Some(o.alias_group.clone());
    text("alias_group", &group, &Some(d.alias_group.clone()));
    text("method", &o.method, &d.method);
    text("unit_ucum", &o.unit_ucum, &d.unit_ucum);
    if o.value_canonical != d.value_canonical {
        out.insert(
            "value_canonical".into(),
            json!([json_of_decimal(o.value_canonical), json_of_decimal(d.value_canonical)]),
        );
    }
    let mut text = |k: &str, a: &Option<String>, b: &Option<String>| {
        if a != b {
            out.insert(k.into(), json!([json_of_str(a), json_of_str(b)]));
        }
    };
    text("unit_canonical", &o.unit_canonical, &d.unit_canonical);
    text("interpretation", &o.interpretation, &d.interpretation);
    if o.ref_low != r.ref_low() {
        out.insert(
            "ref_low".into(),
            json!([json_of_decimal(o.ref_low), json_of_decimal(r.ref_low())]),
        );
    }
    if o.ref_high != r.ref_high() {
        out.insert(
            "ref_high".into(),
            json!([json_of_decimal(o.ref_high), json_of_decimal(r.ref_high())]),
        );
    }
    let old_applies = o.ref_applies.as_ref().and_then(non_empty_applies);
    if old_applies != r.ref_applies() {
        out.insert(
            "ref_applies".into(),
            json!([
                old_applies.unwrap_or(Value::Null),
                r.ref_applies().unwrap_or(Value::Null),
            ]),
        );
    }
    out
}

/// Single authoritative range resolution for a stored observation, shared by hand-entry
/// corrections, MCP corrections, and `rederive`.
///
/// The fields are private and every constructor derives the stored bounds from the band that
/// judges the value, so the range a result is judged against always carries exactly the numeric
/// bounds that are stored with it.
#[derive(Debug, Clone)]
pub struct ResolvedRange {
    outcome: RangeOutcome,
    check: Option<Check>,
}

/// What the resolver decided for a stored row. Each variant fixes both the range that judges the
/// value and the bounds that are stored, so the two can never come from different bands, dates or
/// profiles.
#[derive(Debug, Clone, PartialEq)]
pub enum RangeOutcome {
    /// No band judges the value and no bounds are stored.
    None,
    /// A band of the printed range was picked for this profile on the stored date: it judges the
    /// value, and its bounds and applicability are stored.
    Band(RefRange),
    /// The stored numeric bounds are kept and judge the value, read with their printed operator.
    KeptStored(RefRange),
    /// A text result judged by the text of the band picked now (`Negative`, a titre cutoff), or by
    /// nothing when no text band applies. The row's numeric bounds never judge a text result; they
    /// are kept as stored.
    TextBand {
        band: Option<RefRange>,
        low: Option<Decimal>,
        high: Option<Decimal>,
        applies: Option<Value>,
    },
    /// The row stores no numeric bounds: the band picked from its printed range judges it, and only
    /// the band's applicability is stored (an import that stored no bounds never gains them).
    PrintedBand(RefRange),
    /// The row stores no numeric bounds and its band's sex or age is now unknown or matches no
    /// band: its stored applicability stays, and the historical band judges only when it is valid.
    KeptApplies { applies: Value, band: Option<RefRange> },
}

impl ResolvedRange {
    /// The decision, for callers that report which path was taken.
    pub fn outcome(&self) -> &RangeOutcome {
        &self.outcome
    }

    /// The range the value is judged against.
    pub fn range(&self) -> Option<&RefRange> {
        match &self.outcome {
            RangeOutcome::None => None,
            RangeOutcome::Band(r) | RangeOutcome::KeptStored(r) | RangeOutcome::PrintedBand(r) => Some(r),
            RangeOutcome::TextBand { band, .. } | RangeOutcome::KeptApplies { band, .. } => band.as_ref(),
        }
    }

    /// Numeric lower bound to persist on the replacement row.
    pub fn ref_low(&self) -> Option<Decimal> {
        match &self.outcome {
            RangeOutcome::Band(r) | RangeOutcome::KeptStored(r) => r.low,
            RangeOutcome::TextBand { low, .. } => *low,
            RangeOutcome::None | RangeOutcome::PrintedBand(_) | RangeOutcome::KeptApplies { .. } => None,
        }
    }

    /// Numeric upper bound to persist on the replacement row.
    pub fn ref_high(&self) -> Option<Decimal> {
        match &self.outcome {
            RangeOutcome::Band(r) | RangeOutcome::KeptStored(r) => r.high,
            RangeOutcome::TextBand { high, .. } => *high,
            RangeOutcome::None | RangeOutcome::PrintedBand(_) | RangeOutcome::KeptApplies { .. } => None,
        }
    }

    /// `ref_applies` metadata to persist on the replacement row.
    pub fn ref_applies(&self) -> Option<Value> {
        match &self.outcome {
            RangeOutcome::None => None,
            RangeOutcome::Band(r) | RangeOutcome::KeptStored(r) | RangeOutcome::PrintedBand(r) => {
                non_empty_applies(&r.applies_to)
            }
            RangeOutcome::TextBand { applies, .. } => applies.clone(),
            RangeOutcome::KeptApplies { applies, .. } => Some(applies.clone()),
        }
    }

    /// The range check (`range` pass, or a failed `range_parse`) when the row has a printed range.
    pub fn check(&self) -> Option<&Check> {
        self.check.as_ref()
    }

    /// Failed checks only: the non-blocking warnings a correction shows.
    pub fn warnings(&self) -> Vec<Check> {
        self.check.iter().filter(|c| !c.ok).cloned().collect()
    }
}

/// True when the row's printed range originated from a hand-entry / agent form rather than a
/// report or structured import. Keyed on provenance (`document_id` and original `source_kind`),
/// never on the latest correction's author.
fn is_manual_range_source(row: &Observation) -> bool {
    row.document_id.is_none() && matches!(row.source_kind.as_str(), "self_reported" | "agent_written")
}

fn non_empty_applies(v: &Value) -> Option<Value> {
    v.as_object().is_some_and(|o| !o.is_empty()).then(|| v.clone())
}

fn needs_unknown_demographic(applies: &Value, ctx: &JudgingContext) -> bool {
    (applies.get("sex").is_some() && ctx.sex().is_none())
        || ((applies.get("age_min").is_some() || applies.get("age_max").is_some()) && ctx.age().is_none())
}

/// A band is usable only when its bounds are in order; the same rule rejects a freshly picked
/// band and a historical band recovered for a profile whose sex or age is now unknown.
fn inverted(r: &RefRange) -> Option<Check> {
    match (r.low, r.high) {
        (Some(lo), Some(hi)) if lo >= hi => Some(fail(
            "range",
            "range_parse",
            format!("low {} is not below high {}", py_decimal_str(&lo), py_decimal_str(&hi)),
        )),
        _ => None,
    }
}

fn find_matching_band(
    text: &str,
    lang: &str,
    unit: Option<&str>,
    matches_bounds: impl Fn(&RefRange) -> bool,
) -> Result<Option<RefRange>> {
    if text.is_empty() {
        return Ok(None);
    }
    if let Some(range) = parse_range(text, lang, unit)?.into_iter().find(&matches_bounds) {
        return Ok(Some(range));
    }
    if let Some(range) = crate::text::parse_manual_range(text).filter(&matches_bounds) {
        return Ok(Some(range));
    }
    for l in tables::LANGS {
        if let Some(range) = parse_range(text, l, unit)?.into_iter().find(&matches_bounds) {
            return Ok(Some(range));
        }
    }
    // Count-unit fallback: if the unit was cleared (e.g. Spanish `/uL` -> None), recover the
    // exact band and strictness operator (`<` vs `<=`) from the count-unit reading.
    if let Some(range) = parse_range(text, lang, Some("/uL"))?.into_iter().find(&matches_bounds) {
        return Ok(Some(range));
    }
    for l in tables::LANGS {
        if let Some(range) = parse_range(text, l, Some("/uL"))?.into_iter().find(&matches_bounds) {
            return Ok(Some(range));
        }
    }
    Ok(None)
}

/// Where a row's numeric reference bounds come from. It decides whether a new band can replace
/// them and whether a text value keeps them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundsSource {
    /// Sent by the source (FHIR `referenceRange.low/high`), or none sent. They are stored exactly
    /// as received whatever the value is, never re-picked from the printed text, and they judge a
    /// number only.
    Received,
    /// Typed by hand as a range on a hand-entry or agent form.
    Typed,
    /// Picked by us from the printed range. They follow the band the row is judged on, and a text
    /// value carries none.
    Printed,
}

/// The columns of a row, as it will be stored, that decide its reference range: the range truth it
/// carries (printed range, stored bounds and applicability, and where the bounds came from) and the
/// value and unit it stores.
///
/// The fields are private and every constructor takes the value that will be stored, so a writer
/// can never judge a row on the type of the value it replaces, and each rule below lives here once:
///
/// - **value kind**: numeric bounds judge a number only. A text value keeps received bounds as
///   received, and carries no printed or typed bounds.
/// - **bounds source**: received bounds are never re-picked ([`BoundsSource`]).
/// - **unit**: the stored bounds were read in `bounds_unit`. A band picked now replaces them only
///   when it reads the same in that unit, in the unit stored now, and, for a row with no unit, as
///   a count (`2.234` is 2234 per µL in a Spanish report); see [`resolve_stored_range`].
#[derive(Debug, Clone, Copy)]
pub struct RangeInput<'a> {
    printed_ref_range: Option<&'a str>,
    ref_low: Option<Decimal>,
    ref_high: Option<Decimal>,
    ref_applies: Option<&'a Value>,
    source: BoundsSource,
    numeric_value: bool,
    unit: Option<&'a str>,
    bounds_unit: Option<&'a str>,
    /// A new row with no decision stored yet: its bounds are those of the band picked now.
    fresh: bool,
}

fn stored_source(row: &Observation, received_bounds: bool) -> BoundsSource {
    if received_bounds {
        BoundsSource::Received
    } else if is_manual_range_source(row) {
        BoundsSource::Typed
    } else {
        BoundsSource::Printed
    }
}

impl<'a> RangeInput<'a> {
    /// A stored row stored again as it is (`rederive`): its own value, unit and bounds.
    /// `received_bounds` is true when the row or a row it corrects came from `fhir_import`.
    pub fn stored(row: &'a Observation, received_bounds: bool) -> Self {
        Self {
            printed_ref_range: row.printed_ref_range.as_deref(),
            ref_low: row.ref_low,
            ref_high: row.ref_high,
            ref_applies: row.ref_applies.as_ref(),
            source: stored_source(row, received_bounds),
            numeric_value: row.value_num.is_some(),
            unit: row.printed_unit.as_deref(),
            bounds_unit: row.printed_unit.as_deref(),
            fresh: false,
        }
    }

    /// The row that replaces `previous`: it keeps the previous printed range, bounds and their
    /// source, and stores `value_num` in `unit`. A text value keeps received bounds and drops any
    /// other numeric bounds (hand entry refuses them on a text result), so the printed band picked
    /// now judges the text.
    pub fn replacing(
        previous: &'a Observation,
        received_bounds: bool,
        value_num: Option<Decimal>,
        unit: Option<&'a str>,
    ) -> Self {
        let numeric_value = value_num.is_some();
        let source = stored_source(previous, received_bounds);
        let keep = numeric_value || source == BoundsSource::Received;
        Self {
            printed_ref_range: previous.printed_ref_range.as_deref(),
            ref_low: previous.ref_low.filter(|_| keep),
            ref_high: previous.ref_high.filter(|_| keep),
            ref_applies: previous.ref_applies.as_ref(),
            source,
            numeric_value,
            unit,
            bounds_unit: previous.printed_unit.as_deref(),
            fresh: false,
        }
    }

    /// A new row read from a printed report: the band picked now judges it, and a number stores that
    /// band's bounds.
    pub fn fresh(printed_ref_range: Option<&'a str>, value_num: Option<Decimal>, unit: Option<&'a str>) -> Self {
        Self {
            printed_ref_range,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            source: BoundsSource::Printed,
            numeric_value: value_num.is_some(),
            unit,
            bounds_unit: unit,
            fresh: true,
        }
    }

    /// A new row with the bounds its source sent (FHIR), or none: they are stored as received.
    pub fn received(
        printed_ref_range: Option<&'a str>,
        ref_low: Option<Decimal>,
        ref_high: Option<Decimal>,
        value_num: Option<Decimal>,
        unit: Option<&'a str>,
    ) -> Self {
        Self {
            printed_ref_range,
            ref_low,
            ref_high,
            ref_applies: None,
            source: BoundsSource::Received,
            numeric_value: value_num.is_some(),
            unit,
            bounds_unit: unit,
            fresh: false,
        }
    }
}

/// Whether two readings of one printed range give a band the same numbers and applicability.
fn same_band(a: &RefRange, b: &RefRange) -> bool {
    (a.low, a.high, a.low_inclusive, a.high_inclusive) == (b.low, b.high, b.low_inclusive, b.high_inclusive)
        && a.applies_to == b.applies_to
}

/// Resolve the judging range and persisted bounds for a row.
///
/// `row` is the row as it will be stored (see [`RangeInput`], which also says where its bounds came
/// from); `lang` is the language the row was printed in; `ctx` is derived from the timing the row
/// will be stored with. Every writer (hand entry, structured writer, MCP correction, imports and
/// `rederive`) calls this function so they never disagree on parser selection, `low >= high`
/// rejection, operator recovery when a unit is cleared, or re-picking an age/sex-banded range when
/// the observation date or profile moves.
pub fn resolve_stored_range(row: &RangeInput<'_>, lang: &str, ctx: &JudgingContext) -> Result<ResolvedRange> {
    let unit = row.unit;
    let printed = row.printed_ref_range.filter(|s| !s.trim().is_empty());
    let mut check: Option<Check> = None;
    let mut picked: Option<RefRange> = None;
    let mut same_reading_bands: Vec<RefRange> = Vec::new();
    // the bands as the stored bounds were read: in the unit they were stored with
    let mut bounds_reading: Vec<RefRange> = Vec::new();
    // every reading the stored bounds may come from; a band replaces them only when it reads the
    // same in all of them
    let mut scale_readings: Vec<Vec<RefRange>> = Vec::new();

    if let Some(pr) = printed {
        let manual_picked = (row.source == BoundsSource::Typed)
            .then(|| crate::text::parse_manual_range(pr))
            .flatten();
        if let Some(m) = manual_picked {
            same_reading_bands.push(m.clone());
            bounds_reading.push(m.clone());
            scale_readings.push(vec![m.clone()]);
            check = Some(inverted(&m).unwrap_or_else(|| Check::pass("range")));
            picked = inverted(&m).is_none().then_some(m);
        } else {
            let ranges = parse_range(pr, lang, unit)?;
            if ranges.is_empty() {
                check = Some(fail(
                    "range",
                    "range_parse",
                    format!("cannot read the range {}", py_repr(pr)),
                ));
            } else if let Some(r) = pick_range(&ranges, ctx.sex(), ctx.age()).cloned() {
                check = Some(inverted(&r).unwrap_or_else(|| Check::pass("range")));
                picked = inverted(&r).is_none().then_some(r);
            } else {
                check = Some(fail(
                    "range",
                    "range_parse",
                    "no printed range applies to this profile's sex and age".into(),
                ));
            }
            bounds_reading = if row.bounds_unit == unit {
                ranges.clone()
            } else {
                parse_range(pr, lang, row.bounds_unit)?
            };
            scale_readings.push(ranges.clone());
            if row.bounds_unit != unit {
                scale_readings.push(bounds_reading.clone());
            }
            if crate::units::is_absent_unit(unit) {
                // a row with no unit may have been read as a count (`2.234` is 2234 per µL in a
                // Spanish report), so its stored bounds can be on either scale
                scale_readings.push(parse_range(pr, lang, Some("/uL"))?);
            }
            same_reading_bands = ranges;
        }
    }

    let row_applies = row.ref_applies.and_then(non_empty_applies);
    let numeric_value = row.numeric_value;

    if row.fresh {
        // a new printed row: the band picked now judges it, and a number stores its bounds
        let outcome = match picked {
            Some(band) if numeric_value => RangeOutcome::Band(band),
            Some(band) => RangeOutcome::PrintedBand(band),
            None => RangeOutcome::None,
        };
        return Ok(ResolvedRange { outcome, check });
    }

    if row.ref_low.is_some() || row.ref_high.is_some() {
        if !numeric_value && row.source == BoundsSource::Received {
            // received bounds stay as received; only a text band picked now judges a text value
            return Ok(ResolvedRange {
                outcome: RangeOutcome::TextBand {
                    band: picked.filter(|b| b.low.is_none() && b.high.is_none()),
                    low: row.ref_low,
                    high: row.ref_high,
                    applies: row_applies,
                },
                check,
            });
        }
        // Re-pick only when: (1) bounds are not received truth (fhir_import), (2) stored bounds
        // match a band of the reading they were stored in, (3) `picked` succeeded, (4) the new band
        // can judge the value, and (5) for a number, the new band reads the same in the unit the
        // bounds were stored in. Otherwise keep the stored bounds and judge with them, so clearing
        // a unit, missing sex/birth date or a text-only band never rewrites a scale or drops an
        // H/L flag (#261).
        if row.source != BoundsSource::Received
            && let Some(new_band) = &picked
        {
            let band_derived = match &row_applies {
                Some(applies) => {
                    !needs_unknown_demographic(applies, ctx)
                        && bounds_reading
                            .iter()
                            .any(|r| (r.low, r.high) == (row.ref_low, row.ref_high) && r.applies_to == *applies)
                }
                None => {
                    bounds_reading.len() >= 2
                        && bounds_reading.iter().any(|r| {
                            (r.low, r.high) == (row.ref_low, row.ref_high) && non_empty_applies(&r.applies_to).is_none()
                        })
                }
            };
            let numeric_band = new_band.low.is_some() || new_band.high.is_some();
            let same_scale = scale_readings
                .iter()
                .all(|reading| reading.iter().any(|r| same_band(r, new_band)));
            if band_derived && numeric_band && same_scale {
                return Ok(ResolvedRange {
                    outcome: RangeOutcome::Band(new_band.clone()),
                    check,
                });
            }
            if band_derived && !numeric_value {
                return Ok(ResolvedRange {
                    outcome: RangeOutcome::TextBand {
                        band: Some(new_band.clone()),
                        low: row.ref_low,
                        high: row.ref_high,
                        applies: row_applies,
                    },
                    check,
                });
            }
            // a numeric result cannot be judged by a text-only band, or by a band on another scale:
            // the stored numbers judge it
        }
        let r = stored_numeric_range(row, picked, lang)?;
        return Ok(ResolvedRange {
            outcome: RangeOutcome::KeptStored(r),
            check,
        });
    }

    if let Some(applies) = &row_applies
        && (picked.is_none() || needs_unknown_demographic(applies, ctx))
    {
        // The historical band of this applicability judges only when it is still a valid band: a
        // band the resolver rejected above (`low >= high`) is never recovered here.
        let band = same_reading_bands
            .iter()
            .find(|r| r.applies_to == *applies && inverted(r).is_none())
            .cloned();
        return Ok(ResolvedRange {
            outcome: RangeOutcome::KeptApplies {
                applies: applies.clone(),
                band,
            },
            check,
        });
    }

    Ok(ResolvedRange {
        outcome: picked.map_or(RangeOutcome::None, RangeOutcome::PrintedBand),
        check,
    })
}

fn stored_numeric_range(row: &RangeInput<'_>, parsed: Option<RefRange>, lang: &str) -> Result<RefRange> {
    let unit = row.unit;
    let applies_to = row
        .ref_applies
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let matches_bounds = |r: &RefRange| (r.low, r.high) == (row.ref_low, row.ref_high) && r.applies_to == applies_to;
    if let Some(range) = parsed.as_ref().filter(|range| matches_bounds(range)) {
        return Ok(range.clone());
    }

    // The bounds already stored for this row identify its printed range. Recover its operator
    // even if the correction's locale or unit reads the printed number differently.
    let text = row.printed_ref_range.unwrap_or_default();
    if let Some(range) = find_matching_band(text, lang, unit, matches_bounds)? {
        return Ok(range);
    }
    let (low_inclusive, high_inclusive) = parsed
        .filter(|r| {
            r.applies_to == applies_to
                && r.low.is_some() == row.ref_low.is_some()
                && r.high.is_some() == row.ref_high.is_some()
        })
        .map_or((true, true), |r| (r.low_inclusive, r.high_inclusive));
    Ok(RefRange {
        low: row.ref_low,
        high: row.ref_high,
        text: text.into(),
        applies_to,
        low_inclusive,
        high_inclusive,
        text_code: None,
    })
}

/// Recompute the derived layer (loinc, alias group, canonical, interpretation) after a table change.
///
/// Observation rows are immutable, so a changed row is superseded by a copy with the new derived
/// layer and the same source; truth columns never change, except that age/sex-banded `ref_low`,
/// `ref_high`, and `ref_applies` parsed from `printed_ref_range` (never received FHIR bounds or
/// hand-typed bounds) may be re-picked when the profile or date matches a different band. Only
/// current rows are touched (a provisional row waits for its final report). One `rederive_diff`
/// review item lists what changed, and each touched profile gets a `state.rebuild` job. Returns
/// the changed count.
pub async fn rederive(conn: &mut PgConnection, profile_id: Option<Uuid>, since: Option<NaiveDate>) -> Result<i64> {
    let version = derivation_version();
    let since = since.and_then(|d| {
        let midnight = d.and_hms_opt(0, 0, 0)?;
        Local
            .from_local_datetime(&midnight)
            .earliest()
            .map(|t| t.with_timezone(&Utc))
    });
    let sql = "select o.*, d.language as doc_lang, d.provider_name, p.household_id as household_id, \
               p.sex_at_birth, p.birth_date, s.kind as src_kind \
               from observation o join profile p on p.id = o.profile_id left join src s on s.id = o.src_id \
               left join document d on d.id = o.document_id where o.status = 'current' and o.superseded_at is null \
               and o.category = 'laboratory' and ($1::uuid is null or o.profile_id = $1) \
               and ($2::timestamptz is null or o.effective_at >= $2) \
               order by o.profile_id, o.effective_at, o.id for update of o";
    let rows: Vec<RederiveRow> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(since)
        .fetch_all(&mut *conn)
        .await?;
    let mut changes: indexmap::IndexMap<Uuid, (Uuid, Vec<Value>)> = indexmap::IndexMap::new();
    for row in rows {
        let r = &row.o;
        let lang = match row.doc_lang.as_deref() {
            Some(l) if tables::LANGS.contains(&l) => l,
            _ => "en",
        };
        // a structured source's LOINC, UCUM code, and ref bounds are truth: keep them
        let fhir_import = row.src_kind.as_deref() == Some("fhir_import");
        let received_bounds = fhir_import
            || (r.supersedes.is_some()
                && (r.ref_low.is_some() || r.ref_high.is_some())
                && has_fhir_bounds(&mut *conn, r.id).await?);
        // rederive stores the row's own timing again, so it judges on that timing's date
        let ctx = JudgingContext::new(r.timing(), row.sex_at_birth.as_deref(), row.birth_date);
        let resolved = resolve_stored_range(&RangeInput::stored(r, received_bounds), lang, &ctx)?;
        let range = resolved.range().cloned();
        let received = r.accepted_by == "import" || fhir_import;
        let keep_code = r
            .loinc
            .as_deref()
            .filter(|l| received && tables::loinc_codes().contains_key(*l));
        let keep_unit = if fhir_import {
            received_ucum(Some(&r.fhir), r.loinc.as_deref())
        } else {
            None
        };
        let printed_unit = keep_unit
            .as_deref()
            .filter(|u| !u.is_empty())
            .or(r.printed_unit.as_deref());
        let method = r.method.as_deref().filter(|m| matches!(*m, "direct" | "calculated"));
        let (derived, _res, _) = derive(
            Some(&mut *conn),
            &DeriveIn {
                printed_name: &r.printed_name,
                printed_unit,
                value: r.value_num,
                comparator: r.value_cmp.as_deref(),
                text_code: r.value_code.as_deref(),
                printed_value: Some(&r.printed_value),
                range: range.as_ref(),
                printed_flag: r.printed_flag.as_deref(),
                lang,
                specimen: r.specimen.as_deref(),
                method,
                provider: row.provider_name.as_deref(),
                loinc: keep_code,
                household_id: Some(row.household_id),
            },
        )
        .await?;
        if derived.loinc.is_none() && r.loinc.is_some() {
            continue; // never lose a code a row already had
        }
        let changed = diff(r, &derived, &resolved);
        if changed.is_empty() {
            continue;
        }
        let new = ObservationIn {
            profile_id: r.profile_id,
            category: r.category.clone(),
            source_kind: r.source_kind.clone(),
            printed_name: r.printed_name.clone(),
            printed_value: r.printed_value.clone(),
            printed_unit: r.printed_unit.clone(),
            printed_ref_range: r.printed_ref_range.clone(),
            printed_flag: r.printed_flag.clone(),
            value_num: r.value_num,
            value_cmp: r.value_cmp.clone(),
            value_text: r.value_text.clone(),
            value_code: r.value_code.clone(),
            method: derived.method,
            ref_low: resolved.ref_low(),
            ref_high: resolved.ref_high(),
            ref_applies: resolved.ref_applies(),
            specimen: r.specimen.clone(),
            loinc: derived.loinc,
            alias_group: derived.alias_group,
            unit_ucum: derived.unit_ucum,
            value_canonical: derived.value_canonical,
            unit_canonical: derived.unit_canonical,
            interpretation: derived.interpretation,
            derivation_version: version.clone(),
            effective_at: ctx.timing().at(),
            document_id: r.document_id,
            candidate_row_id: r.candidate_row_id,
            report_key: r.report_key.clone(),
            sensitivity: r.sensitivity.clone(),
            fhir: if received { Some(r.fhir.clone()) } else { None },
        };
        let committed = supersede_observation_with_options(
            &mut *conn,
            r.id,
            &new,
            &SrcRef::Id(r.src_id.clone()),
            &format!("rederive {version}"),
            &CommitOptions {
                reviewed_by: r.reviewed_by,
                ..CommitOptions::new(&r.accepted_by)
            }
            .with_timing(&ctx.timing()),
        )
        .await?;
        changes
            .entry(r.profile_id)
            .or_insert_with(|| (row.household_id, Vec::new()))
            .1
            .push(json!({
                "old": r.id.to_string(),
                "new": committed.id.to_string(),
                "src": r.src_id,
                "changed": Value::Object(changed),
            }));
    }
    let mut total = 0i64;
    for (pid, (household_id, items)) in changes {
        total += items.len() as i64;
        create_item(
            &mut *conn,
            &ReviewItemIn {
                kind: "rederive_diff".into(),
                household_id: Some(household_id),
                profile_id: Some(pid),
                payload: json!({"derivation_version": version, "rows": items}),
                ..Default::default()
            },
        )
        .await?;
        let key = format!("state.rebuild:{pid}");
        jobs::enqueue(
            &mut *conn,
            "state.rebuild",
            &json!({"profile_id": pid.to_string()}),
            EnqueueOptions::dedupe(&key),
        )
        .await?;
    }
    Ok(total)
}

/// Job `normalize.rederive`: re-derive one profile's observations, or every profile's, with the
/// tables in force. Rows whose derived layer changed are superseded; the printed layer never changes.
fn rederive_job(ctx: JobContext, job: Job) -> BoxFuture<'static, jobs::HandlerResult> {
    Box::pin(async move {
        let profile_id = match job.payload.get("profile_id") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .ok_or_else(|| JobError::permanent("payload has no valid profile_id"))?,
            ),
        };
        let mut tx = ctx.pool.begin().await?;
        let changed = rederive(&mut tx, profile_id, None).await?;
        tx.commit().await?;
        Ok(Some(json!({"changed": changed})))
    })
}

/// Register lane A's job handler (`normalize.rederive`). Lane A has no demo hook.
pub fn register() {
    tracing::debug!(lane = LANE, "register");
    jobs::register_handler("normalize.rederive", rederive_job);
}
