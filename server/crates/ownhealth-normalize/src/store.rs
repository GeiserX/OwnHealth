//! The parts of `normalize/__init__.py` that read or write the database: `normalize_row` with its
//! duplicate check, household aliases, `rederive` and its job.

use chrono::{DateTime, Datelike, Duration, FixedOffset, Local, NaiveDate, TimeZone, Utc};
use futures::future::BoxFuture;
use ownhealth_core::acceptance::Check;
use ownhealth_core::fhir::received_ucum;
use ownhealth_core::jobs::{self, EnqueueOptions, Job, JobContext, JobError};
use ownhealth_core::observations::{CommitOptions, Observation, ObservationIn, supersede_observation_with_options};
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

/// One printed lab row to an ObservationIn plus every validator result (dimension, plausibility,
/// flag mismatch, range parse, duplicate, conflict). The caller adds grounding and identity checks
/// and routes the row through `core::review::route_fact`.
pub async fn normalize_row(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Normalized> {
    normalize_with_previous(conn, row, None, None, false).await
}

/// Normalize a lab PDF row, including literal values printed for qualitative analytes.
pub async fn normalize_pdf_row(conn: &mut PgConnection, row: &RowIn<'_>) -> Result<Normalized> {
    normalize_with_previous(conn, row, None, None, true).await
}

/// Normalize edited measurement fields using the stored parse for any unchanged value or range.
/// A validated value or ordinal-code edit can supply a fresh parse.
/// The language a stored row's printed range is read in: its document's, else English (rederive's rule).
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

pub async fn normalize_correction(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    previous: &Observation,
    corrected_value: Option<ParsedValue>,
) -> Result<Normalized> {
    normalize_with_previous(conn, row, Some(previous), corrected_value, false).await
}

async fn normalize_with_previous(
    conn: &mut PgConnection,
    row: &RowIn<'_>,
    previous: Option<&Observation>,
    corrected_value: Option<ParsedValue>,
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
    let on = row.effective_at.date_naive();
    let age_on = age_at(prof.birth_date, on);
    let literal_result = pdf && is_literal_result(row.printed_value);
    let mut resolved_prev: Option<ResolvedRange> = None;
    let mut range: Option<RefRange> = if let Some(old) = previous {
        // a correction reads the stored range in the language it was printed in, through the same
        // single resolver used by hand entry and rederive
        let range_lang = range_language(&mut *conn, old.document_id).await?;
        let received_bounds = has_fhir_bounds(&mut *conn, old.id).await?;
        let res = resolve_stored_range(
            old,
            range_lang,
            row.printed_unit,
            prof.sex_at_birth.as_deref(),
            age_on,
            received_bounds,
        )?;
        if let Some(c) = &res.check {
            checks.push(c.clone());
        }
        let r = res.range.clone();
        resolved_prev = Some(res);
        r
    } else {
        let ranges = match printed_range {
            Some(r) => parse_range(r, row.lang, row.printed_unit)?,
            None => Vec::new(),
        };
        let mut r: Option<RefRange> = if ranges.is_empty() {
            None
        } else {
            pick_range(&ranges, prof.sex_at_birth.as_deref(), age_on).cloned()
        };
        if let Some(pr) = printed_range.filter(|r| !r.trim().is_empty()) {
            if ranges.is_empty() {
                checks.push(fail(
                    "range",
                    "range_parse",
                    format!("cannot read the range {}", py_repr(pr)),
                ));
            } else if let Some(picked) = &r {
                if let (Some(lo), Some(hi)) = (picked.low, picked.high)
                    && lo >= hi
                {
                    checks.push(fail(
                        "range",
                        "range_parse",
                        format!("low {} is not below high {}", py_decimal_str(&lo), py_decimal_str(&hi)),
                    ));
                    r = None;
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
        r
    };
    if previous.is_none()
        && pdf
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
            row.effective_at,
            row.document_id,
        )
        .await?,
    );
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
        // a correction uses the resolved bounds from the single range resolver: stored hand-typed
        // bounds are kept, while age-banded bounds from printed_ref_range re-pick for the new date
        ref_low: match &resolved_prev {
            Some(res) => res.ref_low,
            None => range.as_ref().and_then(|r| r.low),
        },
        ref_high: match &resolved_prev {
            Some(res) => res.ref_high,
            None => range.as_ref().and_then(|r| r.high),
        },
        ref_applies: match &resolved_prev {
            Some(res) => res.ref_applies.clone(),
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
    if o.ref_low != r.ref_low {
        out.insert(
            "ref_low".into(),
            json!([json_of_decimal(o.ref_low), json_of_decimal(r.ref_low)]),
        );
    }
    if o.ref_high != r.ref_high {
        out.insert(
            "ref_high".into(),
            json!([json_of_decimal(o.ref_high), json_of_decimal(r.ref_high)]),
        );
    }
    let old_applies = o.ref_applies.as_ref().and_then(non_empty_applies);
    if old_applies != r.ref_applies {
        out.insert(
            "ref_applies".into(),
            json!([
                old_applies.unwrap_or(Value::Null),
                r.ref_applies.clone().unwrap_or(Value::Null),
            ]),
        );
    }
    out
}

/// Single authoritative range resolution for a stored observation, shared by hand-entry
/// corrections, MCP corrections, and `rederive`.
#[derive(Debug, Clone)]
pub struct ResolvedRange {
    /// The effective range used to judge the value.
    pub range: Option<RefRange>,
    /// Numeric lower bound to persist on the replacement row.
    pub ref_low: Option<Decimal>,
    /// Numeric upper bound to persist on the replacement row.
    pub ref_high: Option<Decimal>,
    /// `ref_applies` metadata to persist on the replacement row.
    pub ref_applies: Option<Value>,
    /// Range parse check for `normalize_correction` when `printed_ref_range` is non-empty.
    pub check: Option<Check>,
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

fn needs_unknown_demographic(applies: &Value, sex: Option<&str>, age: Option<i32>) -> bool {
    (applies.get("sex").is_some() && sex.is_none())
        || ((applies.get("age_min").is_some() || applies.get("age_max").is_some()) && age.is_none())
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

/// Resolve the judging range and persisted bounds for an existing stored observation.
///
/// `lang` is the language the row was printed in; `unit` is the row's printed unit as it is saved
/// now; `received_bounds` is true for rows whose numeric bounds are received truth (`fhir_import`).
/// Every path (hand entry, structured writer, MCP correction, and `rederive`) calls this function
/// so they never disagree on parser selection, `low >= high` rejection, operator recovery when a
/// unit is cleared, or re-picking an age/sex-banded range when the observation date or profile
/// moves.
pub fn resolve_stored_range(
    row: &Observation,
    lang: &str,
    unit: Option<&str>,
    sex: Option<&str>,
    age: Option<i32>,
    received_bounds: bool,
) -> Result<ResolvedRange> {
    let printed = row.printed_ref_range.as_deref().filter(|s| !s.trim().is_empty());
    let mut check: Option<Check> = None;
    let mut picked: Option<RefRange> = None;
    let mut same_reading_bands: Vec<RefRange> = Vec::new();

    if let Some(pr) = printed {
        let manual_picked = is_manual_range_source(row)
            .then(|| crate::text::parse_manual_range(pr))
            .flatten();
        if let Some(m) = manual_picked {
            same_reading_bands.push(m.clone());
            if let (Some(lo), Some(hi)) = (m.low, m.high)
                && lo >= hi
            {
                check = Some(fail(
                    "range",
                    "range_parse",
                    format!("low {} is not below high {}", py_decimal_str(&lo), py_decimal_str(&hi)),
                ));
            } else {
                check = Some(Check::pass("range"));
                picked = Some(m);
            }
        } else {
            let ranges = parse_range(pr, lang, unit)?;
            if ranges.is_empty() {
                check = Some(fail(
                    "range",
                    "range_parse",
                    format!("cannot read the range {}", py_repr(pr)),
                ));
            } else if let Some(r) = pick_range(&ranges, sex, age).cloned() {
                if let (Some(lo), Some(hi)) = (r.low, r.high)
                    && lo >= hi
                {
                    check = Some(fail(
                        "range",
                        "range_parse",
                        format!("low {} is not below high {}", py_decimal_str(&lo), py_decimal_str(&hi)),
                    ));
                } else {
                    check = Some(Check::pass("range"));
                    picked = Some(r);
                }
            } else {
                check = Some(fail(
                    "range",
                    "range_parse",
                    "no printed range applies to this profile's sex and age".into(),
                ));
            }
            same_reading_bands = ranges;
        }
    }

    let row_applies = row.ref_applies.as_ref().and_then(non_empty_applies);

    if row.ref_low.is_some() || row.ref_high.is_some() {
        // Re-pick only when: (1) bounds are not received truth (fhir_import), (2) stored bounds
        // match a band from the SAME reading that produced `picked`, and (3) `picked` succeeded.
        // Otherwise keep the stored bounds so clearing a unit or missing sex/birth date never
        // rewrites a scale or drops an H/L flag (#261).
        if !received_bounds && let Some(new_band) = &picked {
            let band_derived = match &row_applies {
                Some(applies) => {
                    !needs_unknown_demographic(applies, sex, age)
                        && same_reading_bands
                            .iter()
                            .any(|r| (r.low, r.high) == (row.ref_low, row.ref_high) && r.applies_to == *applies)
                }
                None => {
                    same_reading_bands.len() >= 2
                        && same_reading_bands.iter().any(|r| {
                            (r.low, r.high) == (row.ref_low, row.ref_high) && non_empty_applies(&r.applies_to).is_none()
                        })
                }
            };
            if band_derived {
                let keeps_stored = new_band.low.is_none() && new_band.high.is_none();
                return Ok(ResolvedRange {
                    ref_low: if keeps_stored { row.ref_low } else { new_band.low },
                    ref_high: if keeps_stored { row.ref_high } else { new_band.high },
                    ref_applies: if keeps_stored {
                        row_applies.clone()
                    } else {
                        non_empty_applies(&new_band.applies_to)
                    },
                    range: Some(new_band.clone()),
                    check,
                });
            }
        }
        let r = stored_numeric_range(row, picked, lang, unit)?;
        return Ok(ResolvedRange {
            range: Some(r),
            ref_low: row.ref_low,
            ref_high: row.ref_high,
            ref_applies: row_applies,
            check,
        });
    }

    if let Some(applies) = &row_applies
        && (picked.is_none() || needs_unknown_demographic(applies, sex, age))
    {
        let stored_band = same_reading_bands.iter().find(|r| r.applies_to == *applies).cloned();
        return Ok(ResolvedRange {
            ref_low: None,
            ref_high: None,
            ref_applies: row_applies,
            range: stored_band,
            check,
        });
    }

    Ok(ResolvedRange {
        ref_low: None,
        ref_high: None,
        ref_applies: picked.as_ref().and_then(|r| non_empty_applies(&r.applies_to)),
        range: picked,
        check,
    })
}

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
        let sex = row.sex_at_birth.as_deref();
        let age_then = age_at(row.birth_date, r.local_date());
        let resolved = resolve_stored_range(r, lang, r.printed_unit.as_deref(), sex, age_then, received_bounds)?;
        let range = resolved.range.clone();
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
            ref_low: resolved.ref_low,
            ref_high: resolved.ref_high,
            ref_applies: resolved.ref_applies,
            specimen: r.specimen.clone(),
            loinc: derived.loinc,
            alias_group: derived.alias_group,
            unit_ucum: derived.unit_ucum,
            value_canonical: derived.value_canonical,
            unit_canonical: derived.unit_canonical,
            interpretation: derived.interpretation,
            derivation_version: version.clone(),
            effective_at: r.preserved_effective_at(),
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
                effective_precision: r.precision(),
                effective_date: r.effective_date,
                ..CommitOptions::new(&r.accepted_by)
            },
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
