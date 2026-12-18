//! The parts of `normalize/__init__.py` that read or write the database: `normalize_row` with its
//! duplicate check, household aliases, `rederive` and its job.

use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone, Utc};
use futures::future::BoxFuture;
use ownhealth_core::acceptance::Check;
use ownhealth_core::access::Permission;
use ownhealth_core::fhir::received_ucum;
use ownhealth_core::jobs::{self, EnqueueOptions, Job, JobContext, JobError};
use ownhealth_core::observations::{Observation, ObservationIn, supersede_observation_with_precision};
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
    parse_range, parse_value, pick_range, printed_language, tables,
};

const LANE: &str = "lane A (ownhealth-normalize)";

#[derive(Clone, Copy)]
enum ComparisonContext<'a> {
    Other,
    FhirImport,
    FhirReview(&'a Permission),
}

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

/// One printed lab row to an ObservationIn plus every validator result (dimension, plausibility,
/// flag mismatch, range parse, duplicate, conflict). The caller adds grounding and identity checks
/// and routes the row through `core::review::route_fact`.
pub async fn normalize_row(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Normalized> {
    normalize_with_previous(conn, row, None, None, false, None, ComparisonContext::Other).await
}

/// Normalize a row from a structured source that sent a UCUM code: the code is the unit, read by
/// `units::read_code`, so a printed spelling never changes what a valid code means.
/// FHIR callers use this entry point even when the resource has no UCUM code.
pub async fn normalize_coded_row(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    unit_ucum: Option<&str>,
) -> Result<Normalized> {
    normalize_with_previous(conn, row, None, None, false, unit_ucum, ComparisonContext::FhirImport).await
}

/// Normalize a held FHIR row, comparing only accepted observations the reviewer may read.
pub async fn normalize_coded_row_for_review(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    unit_ucum: Option<&str>,
    permission: &Permission,
) -> Result<Normalized> {
    normalize_with_previous(
        conn,
        row,
        None,
        None,
        false,
        unit_ucum,
        ComparisonContext::FhirReview(permission),
    )
    .await
}

/// Normalize a lab PDF row, including literal values printed for qualitative analytes.
pub async fn normalize_pdf_row(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Normalized> {
    normalize_with_previous(conn, row, None, None, true, None, ComparisonContext::Other).await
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
    Ok(printed_language(doc_lang.as_deref(), "en").locale)
}

/// Normalize edited measurement fields using the stored parse for any unchanged value or range.
/// A validated value or ordinal-code edit can supply a fresh parse.
pub async fn normalize_correction(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    previous: &Observation,
    corrected_value: Option<ParsedValue>,
) -> Result<Normalized> {
    normalize_with_previous(
        conn,
        row,
        Some(previous),
        corrected_value,
        false,
        None,
        ComparisonContext::Other,
    )
    .await
}

async fn normalize_with_previous(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    previous: Option<&Observation>,
    corrected_value: Option<ParsedValue>,
    pdf: bool,
    unit_ucum: Option<&str>,
    comparison_context: ComparisonContext<'_>,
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
    let is_titre = crate::text::parse_titre(row.printed_value).is_some();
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
    } else if !pdf && pv.value.is_none() && pv.text_code.is_none() && !is_titre {
        checks.push(fail(
            "value",
            "implausible",
            format!("no number or known result in {}", py_repr(row.printed_value)),
        ));
    }

    let printed_range = row.printed_range.filter(|r| !r.is_empty());
    // Even a replacement range is copied from the report. Only an unchanged range reuses
    // stored bounds. Without a report, use the entry language.
    let kept_range = previous.filter(|old| old.printed_ref_range.as_deref().filter(|r| !r.is_empty()) == printed_range);
    let range_lang = match previous.and_then(|old| old.document_id) {
        Some(id) => range_language(&mut *conn, Some(id)).await?,
        None => row.lang,
    };
    let ranges = match printed_range {
        Some(r) => parse_range(r, range_lang, row.printed_unit)?,
        None => Vec::new(),
    };
    let on = row.effective_at.date_naive();
    let mut range: Option<RefRange> = if ranges.is_empty() {
        None
    } else {
        pick_range(&ranges, prof.sex_at_birth.as_deref(), age_at(prof.birth_date, on)).cloned()
    };
    if let Some(pr) = printed_range.filter(|r| !r.trim().is_empty()) {
        if ranges.is_empty() {
            checks.push(fail(
                "range",
                "range_parse",
                format!("cannot read the range {}", py_repr(pr)),
            ));
        } else if let Some(r) = &range {
            if let (Some(lo), Some(hi)) = (r.low, r.high)
                && lo >= hi
            {
                checks.push(fail(
                    "range",
                    "range_parse",
                    format!("low {} is not below high {}", py_decimal_str(&lo), py_decimal_str(&hi)),
                ));
                range = None;
            } else {
                checks.push(Check::pass("range"));
            }
        } else {
            checks.push(fail(
                "range",
                "range_parse",
                "no printed range applies to this profile's sex and age".into(),
            ));
        }
    }

    let literal_result = pdf && is_literal_result(row.printed_value);
    if let Some(old) = kept_range {
        range = judging_range(old, range, range_lang, row.printed_unit)?;
    } else if pdf
        && pv.value.is_none()
        && (pv.text_code.is_some() || literal_result)
        && let Some(r) = &mut range
    {
        // Numeric reference limits on a qualitative slip are only printed context.
        r.low = None;
        r.high = None;
    }
    let (derived, _res, dchecks) = derive_measurement(
        Some(&mut *conn),
        &DeriveIn {
            printed_name: row.printed_name,
            printed_unit: row.printed_unit,
            unit_ucum,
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
            profile_id: Some(row.profile_id),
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
    checks.extend(duplicates(&mut *conn, row, &derived, &pv, comparison_context).await?);
    let ref_applies = range
        .as_ref()
        .map(|r| r.applies_to.clone())
        .filter(|a| a.as_object().is_some_and(|o| !o.is_empty()));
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
        // a correction that keeps the range keeps the bounds the row stored, as rederive does: the range
        // picked again only judges the value, it never adds numeric bounds the row did not have
        ref_low: match kept_range {
            Some(old) => old.ref_low,
            None => range.as_ref().and_then(|r| r.low),
        },
        ref_high: match kept_range {
            Some(old) => old.ref_high,
            None => range.as_ref().and_then(|r| r.high),
        },
        ref_applies: match kept_range {
            Some(old) if old.ref_low.is_some() || old.ref_high.is_some() => old.ref_applies.clone(),
            // a range without stored bounds was picked again for this date: keep what it applies to
            Some(_) => range
                .as_ref()
                .map(|r| r.applies_to.clone())
                .filter(|a| a.as_object().is_some_and(|o| !o.is_empty())),
            None => ref_applies,
        },
        specimen: derived.specimen,
        loinc: derived.loinc,
        alias_group: derived.alias_group,
        unit_ucum: derived.unit_ucum,
        value_canonical: derived.value_canonical,
        unit_canonical: derived.unit_canonical,
        interpretation: derived.interpretation,
        derivation_version: derivation_version(),
        effective_at: row.effective_at,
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
    unit_canonical: Option<String>,
    value_num: Option<Decimal>,
    unit_ucum: Option<String>,
    printed_unit: Option<String>,
    value_code: Option<String>,
    value_cmp: Option<String>,
    method: Option<String>,
    document_id: Option<Uuid>,
    category: String,
    sensitivity: Vec<String>,
}

/// True when two units read on one scale: the same UCUM code, or codes of one dimension that convert
/// by a factor of exactly 1. Two units we cannot read are never the same scale.
fn one_scale(a_ucum: Option<&str>, a_printed: Option<&str>, b_ucum: Option<&str>, b_printed: Option<&str>) -> bool {
    let code = |ucum: Option<&str>, printed: Option<&str>| {
        ucum.filter(|u| !u.is_empty())
            .map(String::from)
            .or_else(|| crate::units::to_ucum(printed))
    };
    match (code(a_ucum, a_printed), code(b_ucum, b_printed)) {
        (Some(a), Some(b)) => crate::units::same_scale(&a, &b),
        _ => a_ucum.is_none() && b_ucum.is_none() && a_printed.is_none() && b_printed.is_none(),
    }
}

fn blank(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// One fact from two sources (architecture.md, dedup): same alias group and collection, equal value, the
/// same comparator and the same method (both empty counts as equal), from another source. A direct
/// and a calculated LDL are two analytes, not a conflict; `<5` beside `5` is a conflict; rows of one
/// source are never merged.
async fn duplicates(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    derived: &Derived,
    pv: &ParsedValue,
    comparison_context: ComparisonContext<'_>,
) -> Result<Vec<Check>> {
    let (profile_id, effective_at, document_id) = (row.profile_id, row.effective_at, row.document_id);
    // Two FHIR exact times match only by instant. Other sources keep the same wall-clock
    // compatibility below for PDFs. Exact times match by instant, or by the same wall-clock
    // time when at least one side is stored at +00:00 (a PDF prints its time without a zone and is
    // stored there); two times with real, different zones never match by wall clock. Any other
    // pair matches by calendar day. A legacy row ('unspecified', on either side) has no zone, so no
    // day rule is right for it: it keeps the old rule, 24 hours either side of the incoming
    // instant, bound as fixed instants so the session's time zone never changes the window.
    let rows: Vec<Accepted> = sqlx::query_as(
        "select id, value_canonical, unit_canonical, value_num, unit_ucum, printed_unit, value_code, value_cmp, \
         method, document_id, category, sensitivity from observation \
         where profile_id = $1 and alias_group = $2 and status in ('current', 'provisional') \
         and superseded_at is null and case \
           when effective_precision = 'unspecified' or $4 = 'unspecified' then effective_at between $5 and $6 \
           when effective_precision = 'exact' and $4 = 'exact' then effective_at = $3 \
             or ((not $10 or not exists (select 1 from src where src.id = observation.src_id and src.kind = 'fhir_import')) \
               and (effective_offset_minutes = 0 or $9 = 0) \
               and (effective_at at time zone 'UTC') + effective_offset_minutes * interval '1 minute' = $7) \
           else effective_date = $8 end \
         order by effective_at, id",
    )
    .bind(profile_id)
    .bind(&derived.alias_group)
    .bind(effective_at)
    .bind(row.effective_precision.as_str())
    .bind(effective_at - Duration::hours(24))
    .bind(effective_at + Duration::hours(24))
    .bind(effective_at.naive_local())
    .bind(effective_at.date_naive())
    .bind(effective_at.offset().local_minus_utc() / 60)
    .bind(!matches!(comparison_context, ComparisonContext::Other))
    .fetch_all(conn)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let tolerance = Decimal::new(1, 6);
    let mut conflict: Option<Uuid> = None;
    let mut uncertain: Option<Uuid> = None;
    for r in &rows {
        if let ComparisonContext::FhirReview(permission) = comparison_context {
            let scope = ownhealth_core::observations::category_scope(&r.category);
            if !permission.has(scope) || (!r.sensitivity.is_empty() && !permission.may_read_sensitive(scope)) {
                continue;
            }
        }
        if blank(&r.method) != blank(&derived.method) {
            continue;
        }
        // two quantities compare only on one scale: canonical values in the same canonical unit, else
        // the values as printed when their units read on one scale
        let pair = match (derived.value_canonical, r.value_canonical) {
            (Some(a), Some(b)) if derived.unit_canonical.is_some() && derived.unit_canonical == r.unit_canonical => {
                Some((a, b))
            }
            _ => match (pv.value, r.value_num) {
                (Some(a), Some(b))
                    if one_scale(
                        derived.unit_ucum.as_deref(),
                        row.printed_unit.filter(|u| !u.trim().is_empty()),
                        blank(&r.unit_ucum),
                        blank(&r.printed_unit),
                    ) =>
                {
                    Some((a, b))
                }
                _ => None,
            },
        };
        let same_number = pair.is_some_and(|(a, b)| match (a.checked_sub(b), b.abs().checked_mul(tolerance)) {
            (Some(diff), Some(limit)) => diff.abs() <= limit,
            _ => false,
        });
        if pair.is_none() && pv.value.is_some() && (r.value_num.is_some() || r.value_canonical.is_some()) {
            uncertain = uncertain.or(Some(r.id));
            continue;
        }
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
    Ok(match (conflict, uncertain) {
        (Some(id), _) => vec![fail(
            "conflict",
            "conflict",
            format!("another value for this analyte and day is accepted ({id})"),
        )],
        (None, Some(id)) => vec![fail(
            "conflict",
            "conflict",
            format!(
                "another value for this analyte and day is accepted in a unit this one cannot be compared with ({id})"
            ),
        )],
        (None, None) => Vec::new(),
    })
}

// -------------------------------------------------------------------- aliases ----

#[derive(Debug, Clone, Default)]
pub struct AliasIn<'a> {
    pub household_id: Uuid,
    /// The one profile the alias is for; None shares it with the whole household.
    pub profile_id: Option<Uuid>,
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
         added_by, profile_id) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         on conflict (coalesce(household_id::text, ''), coalesce(profile_id::text, ''), alias_norm, \
         coalesce(lang, ''), coalesce(unit, ''), coalesce(specimen, '')) do update set \
         alias_group = excluded.alias_group, loinc = excluded.loinc, alias = excluded.alias, \
         added_by = excluded.added_by returning id",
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
    .bind(a.profile_id)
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

/// The derived columns that changed, in `_DERIVED` order, as `[old, new]` pairs.
fn diff(o: &Observation, d: &Derived) -> Map<String, Value> {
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
    // A row stored before import read its code (`K/uL`) has the same unit as its canonical code.
    let stored_ucum = o.unit_ucum.as_deref().map(crate::units::received_code);
    text("unit_ucum", &stored_ucum, &d.unit_ucum);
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
    out
}

/// `lang` is the language the row was printed in: its reading wins over any other that also matches.
/// `unit` is the row's printed unit as it is saved now, so a unit edit reads the range as rederive will.
/// The range a stored row is judged by, the same for a correction and for rederive: its stored bounds
/// when it has them (with the operator its printed range gives them), else the range picked again from
/// its printed text. The stored bounds themselves are never changed here.
pub fn judging_range(
    row: &Observation,
    picked: Option<RefRange>,
    lang: &str,
    unit: Option<&str>,
) -> Result<Option<RefRange>> {
    if row.ref_low.is_some() || row.ref_high.is_some() {
        return Ok(Some(stored_numeric_range(row, picked, lang, unit)?));
    }
    Ok(picked)
}

pub fn stored_numeric_range(
    row: &Observation,
    parsed: Option<RefRange>,
    lang: &str,
    unit: Option<&str>,
) -> Result<RefRange> {
    let applies_to = row
        .ref_applies
        .clone()
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| Value::Object(Map::new()));
    let matches_bounds = |r: &RefRange| (r.low, r.high) == (row.ref_low, row.ref_high) && r.applies_to == applies_to;
    if let Some(range) = parsed.as_ref().filter(|range| matches_bounds(range)) {
        return Ok(range.clone());
    }

    // The bounds already stored for this row identify its printed range. Recover its operator
    // even if the correction's locale or unit reads the printed number differently.
    let text = row.printed_ref_range.as_deref().unwrap_or_default();
    if !text.is_empty() {
        if let Some(range) = parse_range(text, lang, unit)?.into_iter().find(matches_bounds) {
            return Ok(range);
        }
        // a range typed by hand ("<.5", "<= 1,234") is read the way the form reads it
        if let Some(range) = crate::text::parse_manual_range(text).filter(matches_bounds) {
            return Ok(range);
        }
        for lang in tables::LANGS {
            if let Some(range) = parse_range(text, lang, unit)?.into_iter().find(matches_bounds) {
                return Ok(range);
            }
        }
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

fn reparse(
    printed: &str,
    lang: &str,
    unit: Option<&str>,
    sex: Option<&str>,
    age: Option<i32>,
) -> Result<Option<RefRange>> {
    let ranges = parse_range(printed, lang, unit)?;
    Ok(pick_range(&ranges, sex, age).cloned())
}

/// Recompute the derived layer (loinc, alias group, canonical, interpretation) after a table change.
///
/// Observation rows are immutable, so a changed row is superseded by a copy with the new derived
/// layer and the same source; truth and parsed columns never change. Only current rows are touched
/// (a provisional row waits for its final report). One `rederive_diff` review item lists what
/// changed, and each touched profile gets a `state.rebuild` job. Returns the changed count.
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
        let lang = printed_language(row.doc_lang.as_deref(), "en").locale;
        let sex = row.sex_at_birth.as_deref();
        let age_then = age_at(row.birth_date, r.local_date());
        let printed_range = r.printed_ref_range.as_deref().filter(|s| !s.is_empty());
        let parsed = printed_range
            .map(|pr| reparse(pr, lang, r.printed_unit.as_deref(), sex, age_then))
            .transpose()?
            .flatten();
        let range = judging_range(r, parsed, lang, r.printed_unit.as_deref())?;
        // a structured source's LOINC and UCUM code are truth: keep them, whoever accepted the row
        let fhir_import = row.src_kind.as_deref() == Some("fhir_import");
        let received = r.accepted_by == "import" || fhir_import;
        // A supplied code outside the cut is still evidence. Never replace it by guessing
        // from the name when an unrelated alias triggers re-derivation.
        let keep_code = r
            .loinc
            .as_deref()
            .filter(|l| received || !tables::loinc_codes().contains_key(*l));
        // The received code is read exactly as the import read it, so replay and import agree.
        let keep_unit = if fhir_import {
            received_ucum(Some(&r.fhir), r.loinc.as_deref()).map(|u| crate::units::received_code(&u))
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
                unit_ucum: keep_unit.as_deref().filter(|u| !u.is_empty()),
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
                profile_id: Some(r.profile_id),
            },
        )
        .await?;
        if derived.loinc.is_none() && r.loinc.is_some() {
            continue; // never lose a code a row already had
        }
        let changed = diff(r, &derived);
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
            ref_low: r.ref_low,
            ref_high: r.ref_high,
            ref_applies: r.ref_applies.clone().filter(|v| !v.is_null()),
            specimen: r.specimen.clone(),
            loinc: derived.loinc,
            alias_group: derived.alias_group,
            unit_ucum: derived.unit_ucum,
            value_canonical: derived.value_canonical,
            unit_canonical: derived.unit_canonical,
            interpretation: derived.interpretation,
            derivation_version: version.clone(),
            effective_at: r
                .effective_at_with_offset()
                .unwrap_or_else(|| r.effective_at.fixed_offset()),
            document_id: r.document_id,
            candidate_row_id: r.candidate_row_id,
            report_key: r.report_key.clone(),
            sensitivity: r.sensitivity.clone(),
            fhir: if received { Some(r.fhir.clone()) } else { None },
        };
        let committed = supersede_observation_with_precision(
            &mut *conn,
            r.id,
            &new,
            &SrcRef::Id(r.src_id.clone()),
            &r.accepted_by,
            &format!("rederive {version}"),
            r.reviewed_by,
            r.precision(),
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
