//! Values a person types in (`ingest/manual.py`). Provenance kind `manual`; accepted_by `person`,
//! never the auto-accept rule. A correction is a new version that supersedes the old one; nothing is
//! overwritten.

use chrono::{DateTime, FixedOffset, NaiveDate, TimeDelta, Utc};
use ownhealth_core::observations::{
    CommitOptions, Committed, Observation, ObservationIn, commit_observation, get_observation_for_profile,
    supersede_observation,
};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::titre::manual_text_code;
use ownhealth_core::{Error, Result};
use ownhealth_normalize as normalize;
pub use ownhealth_normalize::normalize_comparator;
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct ManualObservation<'a> {
    pub profile_id: Uuid,
    pub user_id: Uuid,
    pub name: &'a str,
    pub value: &'a str,
    pub unit: Option<&'a str>,
    pub effective_at: DateTime<FixedOffset>,
    pub note: Option<&'a str>,
    pub category: Option<&'a str>,
    pub loinc: Option<&'a str>,
    /// A coded answer (SNOMED CT) to the `loinc` question, such as a smoking status; `value` then holds
    /// the words the person saw, not a number.
    pub value_code: Option<&'a str>,
    /// The observation this one replaces (with `reason`).
    pub corrects: Option<Uuid>,
    pub reason: Option<&'a str>,
}

/// Full manual entry input shared by the HTTP route and `add_manual_observation`.
#[derive(Debug, Clone)]
pub struct ManualBuildIn<'a> {
    pub profile_id: Uuid,
    pub user_id: Uuid,
    pub name: &'a str,
    pub value: &'a str,
    pub value_cmp: Option<&'a str>,
    pub unit: Option<&'a str>,
    pub ref_low: Option<Decimal>,
    pub ref_high: Option<Decimal>,
    pub ref_text: Option<&'a str>,
    pub effective_at: DateTime<FixedOffset>,
    pub category: Option<&'a str>,
    pub loinc: Option<&'a str>,
    pub value_code: Option<&'a str>,
    pub previous: Option<&'a Observation>,
}

/// What kind of value a person typed by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualValueKind {
    Numeric {
        value: Decimal,
        comparator: Option<&'static str>,
        printed: String,
    },
    Qualitative {
        text_code: &'static str,
        printed: String,
    },
    Titre {
        comparator: Option<&'static str>,
        printed: String,
    },
}

/// Maximum raw length of a value or printed reference in the manual-entry form.
pub const MANUAL_RESULT_MAX_LENGTH: usize = 100;

/// Parse and validate a hand-entered observation value: a number (with optional leading or separate
/// comparator), a qualitative result in any shipped UI language, or a serology titre (`1/160`, `<1/80`,
/// `Positivo 1/320`). Uses one authoritative exact decimal parse (`parse_manual_decimal`) and never
/// falls back to lab-report thousands-separator heuristics.
pub fn parse_manual_value(value: &str, value_cmp: Option<&str>) -> std::result::Result<ManualValueKind, &'static str> {
    if value.len() > MANUAL_RESULT_MAX_LENGTH && value.encode_utf16().count() > MANUAL_RESULT_MAX_LENGTH {
        return Err("The value must be at most 100 characters.");
    }
    let v = value.trim();
    if v.is_empty() {
        return Err(
            "The value must be a number, comparator, qualitative result or titre (for example 5.4, <10, Negative or 1/160).",
        );
    }
    let ext_cmp = match value_cmp.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => Some(normalize_comparator(c).ok_or("Comparator must be <, <=, >, or >=.")?),
        None => None,
    };
    if let Some(code) = manual_text_code(v) {
        if ext_cmp.is_some() {
            return Err("A comparator cannot be used with a text result.");
        }
        return Ok(ManualValueKind::Qualitative {
            text_code: code,
            printed: v.to_string(),
        });
    }
    if let Some(titre) = normalize::parse_titre(v) {
        if titre.comparator.is_none() && v.starts_with('=') && ext_cmp.is_some() {
            return Err("Comparator does not match the value prefix.");
        }
        if titre.label.is_some() && titre.comparator.is_none() && ext_cmp.is_some() {
            return Err("A comparator cannot be used with a text result.");
        }
        if let (Some(a), Some(b)) = (titre.comparator, ext_cmp)
            && a != b
        {
            return Err("Comparator does not match the value prefix.");
        }
        let cmp = titre.comparator.or(ext_cmp);
        let printed = if titre.comparator.is_none()
            && let Some(c) = ext_cmp
        {
            format!("{c}{v}")
        } else {
            v.to_string()
        };
        return Ok(ManualValueKind::Titre {
            comparator: cmp,
            printed,
        });
    }
    let prefixes = [
        ("<=", "<="),
        (">=", ">="),
        ("=<", "<="),
        ("=>", ">="),
        ("≤", "<="),
        ("≥", ">="),
        ("<", "<"),
        (">", ">"),
    ];
    let (inline_cmp, rest) = prefixes
        .iter()
        .find_map(|(p, norm)| v.strip_prefix(p).map(|r| (Some(*norm), r.trim())))
        .unwrap_or((None, v));
    let Some(dec) = normalize::parse_manual_decimal(rest) else {
        return Err(
            "The value must be a number, comparator, qualitative result or titre (for example 5.4, <10, Negative or 1/160).",
        );
    };
    if let (Some(a), Some(b)) = (inline_cmp, ext_cmp)
        && a != b
    {
        return Err("Comparator does not match the value prefix.");
    }
    let cmp = inline_cmp.or(ext_cmp);
    let printed = if inline_cmp.is_none()
        && let Some(c) = ext_cmp
    {
        format!("{c}{rest}")
    } else {
        v.to_string()
    };
    Ok(ManualValueKind::Numeric {
        value: dec,
        comparator: cmp,
        printed,
    })
}

/// Why a typed value cannot be stored, or None when it can: the value must read as a number (with
/// optional comparator), a qualitative result or a titre, and the date may not be later than tomorrow
/// (a person in a time zone ahead of the server).
pub fn refusal(value: &str, effective_at: DateTime<FixedOffset>, now: DateTime<Utc>) -> Option<&'static str> {
    if let Err(why) = parse_manual_value(value, None) {
        return Some(why);
    }
    future(effective_at, now)
}

/// Why a value typed as a number cannot be stored: it must read as a number, with an optional
/// comparator; a text result or a titre is refused here.
pub fn value_refusal(value: &str) -> Option<&'static str> {
    match parse_manual_value(value, None) {
        Ok(ManualValueKind::Numeric { .. }) => None,
        Ok(_) => Some("The value is not a number. Type it as it is printed, for example 5,4."),
        Err(why) => Some(why),
    }
}

/// The date may not be later than tomorrow.
pub fn future(effective_at: DateTime<FixedOffset>, now: DateTime<Utc>) -> Option<&'static str> {
    (effective_at.with_timezone(&Utc) > now + TimeDelta::days(1))
        .then_some("The date is in the future. Use the day the value was measured.")
}

/// Build an `ObservationIn` for a hand-entered observation using one authoritative decimal parse,
/// anchored manual range grammar, and direct `normalize::derive` (never re-parsing manual numbers
/// through lab-report separator heuristics). Shared by both the HTTP route and `add_manual_observation`.
pub async fn prepare_manual_observation(conn: &mut PgConnection, input: &ManualBuildIn<'_>) -> Result<ObservationIn> {
    if let Some(why) = future(input.effective_at, Utc::now()) {
        return Err(Error::Invalid(why.into()));
    }
    let parsed_value = if input.value_code.is_none() {
        Some(parse_manual_value(input.value, input.value_cmp).map_err(|e| Error::Invalid(e.into()))?)
    } else {
        None
    };
    if input
        .ref_text
        .is_some_and(|r| r.encode_utf16().count() > MANUAL_RESULT_MAX_LENGTH)
    {
        return Err(Error::Invalid(
            "The reference range must be at most 100 characters.".into(),
        ));
    }
    let ref_text = input.ref_text.map(str::trim).filter(|s| !s.is_empty());
    if input.value_code.is_some()
        && (input.value_cmp.is_some() || ref_text.is_some() || input.ref_low.is_some() || input.ref_high.is_some())
    {
        return Err(Error::Invalid(
            "Coded answers cannot have comparators or reference ranges.".into(),
        ));
    }
    if ref_text.is_some() && (input.ref_low.is_some() || input.ref_high.is_some()) {
        return Err(Error::Invalid(
            "Send either numeric reference bounds or a text reference range, not both.".into(),
        ));
    }
    if let (Some(lo), Some(hi)) = (input.ref_low, input.ref_high)
        && lo >= hi
    {
        return Err(Error::Invalid(
            "Reference low must be lower than reference high.".into(),
        ));
    }
    let is_text_result = matches!(
        parsed_value,
        Some(ManualValueKind::Qualitative { .. } | ManualValueKind::Titre { .. })
    );
    if is_text_result && (input.ref_low.is_some() || input.ref_high.is_some()) {
        return Err(Error::Invalid(
            "Numeric reference bounds require a numeric value.".into(),
        ));
    }

    let unit = if is_text_result {
        None
    } else {
        input.unit.map(str::trim).filter(|u| !u.is_empty())
    };

    let lang: Option<String> = sqlx::query_scalar("select locale from app_user where id = $1")
        .bind(input.user_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    let lang = lang.filter(|l| !l.is_empty()).unwrap_or_else(|| "es".into());
    let (household_id, sex, birth_date): (Option<Uuid>, Option<String>, Option<NaiveDate>) =
        sqlx::query_as("select household_id, sex_at_birth, birth_date from profile where id = $1")
            .bind(input.profile_id)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or_default();

    // Corrections without an explicit range keep the previous printed range and stored numeric bounds.
    let (effective_range, printed_range, stored_low, stored_high, stored_applies) = if let Some(rt) = ref_text {
        let Some(parsed_r) = normalize::parse_manual_range(rt) else {
            return Err(Error::Invalid("Reference range could not be understood.".into()));
        };
        if let (Some(lo), Some(hi)) = (parsed_r.low, parsed_r.high)
            && lo >= hi
        {
            return Err(Error::Invalid(
                "Reference low must be lower than reference high.".into(),
            ));
        }
        if is_text_result && (parsed_r.low.is_some() || parsed_r.high.is_some()) {
            return Err(Error::Invalid(
                "Numeric reference bounds require a numeric value.".into(),
            ));
        }
        let lo = parsed_r.low;
        let hi = parsed_r.high;
        (Some(parsed_r), Some(rt.to_string()), lo, hi, None)
    } else if input.ref_low.is_some() || input.ref_high.is_some() {
        let printed = match (input.ref_low, input.ref_high) {
            (Some(lo), Some(hi)) => format!("{lo} - {hi}"),
            (None, Some(hi)) => format!("≤ {hi}"),
            (Some(lo), None) => format!("≥ {lo}"),
            (None, None) => unreachable!(),
        };
        let r = normalize::RefRange {
            low: input.ref_low,
            high: input.ref_high,
            text: printed.clone(),
            applies_to: json!({}),
            low_inclusive: true,
            high_inclusive: true,
            text_code: None,
        };
        (Some(r), Some(printed), input.ref_low, input.ref_high, None)
    } else if let Some(prev) = input.previous {
        let pr = prev.printed_ref_range.clone();
        let mut applies = prev.ref_applies.clone().filter(|v| !v.is_null());
        // the stored range is read in its own language, as MCP corrections and rederive read it
        let range_lang = normalize::range_language(&mut *conn, prev.document_id).await?;
        let printed = pr.as_deref().filter(|s| !s.trim().is_empty());
        // the printed range picked again with the unit the row will carry, as MCP corrections and
        // rederive pick it
        let picked = match printed {
            Some(pr_str) => {
                let ranges = normalize::parse_range(pr_str, range_lang, unit)?;
                let age = normalize::age_at(birth_date, input.effective_at.date_naive());
                normalize::pick_range(&ranges, sex.as_deref(), age).cloned()
            }
            None => None,
        };
        let r = if prev.ref_low.is_some() || prev.ref_high.is_some() {
            normalize::judging_range(prev, picked, range_lang, unit)?
        } else if let Some(pr_str) = printed {
            let manual = matches!(prev.source_kind.as_str(), "self_reported" | "agent_written")
                .then(|| normalize::parse_manual_range(pr_str))
                .flatten();
            let selected = manual.or(picked);
            applies = selected
                .as_ref()
                .map(|r| &r.applies_to)
                .filter(|a| a.as_object().is_some_and(|o| !o.is_empty()))
                .cloned();
            selected
        } else {
            None
        };
        (r, pr, prev.ref_low, prev.ref_high, applies)
    } else {
        (None, None, None, None, None)
    };

    let (printed_value, value_num, value_cmp, text_code, value_text) = match &parsed_value {
        Some(ManualValueKind::Numeric {
            value,
            comparator,
            printed,
        }) => (printed.clone(), Some(*value), *comparator, None, None),
        Some(ManualValueKind::Qualitative { text_code, printed }) => (
            printed.clone(),
            None,
            None,
            Some(*text_code),
            normalize::is_meaningful_text(printed).then(|| printed.clone()),
        ),
        Some(ManualValueKind::Titre { comparator, printed }) => (
            printed.clone(),
            None,
            *comparator,
            None,
            normalize::is_meaningful_text(printed).then(|| printed.clone()),
        ),
        None => (input.value.trim().to_string(), None, None, None, None),
    };

    let provider = normalize::report_provider(&mut *conn, input.previous.and_then(|p| p.document_id)).await?;
    let (derived, _res, _checks) = normalize::derive(
        Some(&mut *conn),
        &normalize::DeriveIn {
            printed_name: input.name.trim(),
            printed_unit: unit,
            value: value_num,
            comparator: value_cmp,
            text_code,
            printed_value: Some(&printed_value),
            range: effective_range.as_ref(),
            printed_flag: None,
            lang: &lang,
            specimen: input.previous.and_then(|row| row.specimen.as_deref()),
            method: input.previous.and_then(|row| row.method.as_deref()),
            provider: provider.as_deref(),
            loinc: input.loinc.filter(|l| !l.is_empty()),
            household_id,
        },
    )
    .await?;

    let category = input
        .category
        .filter(|c| !c.is_empty())
        .or_else(|| input.previous.map(|row| row.category.as_str()))
        .unwrap_or("laboratory")
        .to_string();
    let loinc = input
        .loinc
        .filter(|l| !l.is_empty())
        .map(String::from)
        .or(derived.loinc);

    let mut obs = ObservationIn {
        profile_id: input.profile_id,
        category,
        source_kind: "self_reported".into(),
        printed_name: input.name.trim().to_string(),
        printed_value,
        printed_unit: unit.map(String::from),
        printed_ref_range: printed_range,
        printed_flag: None,
        value_num,
        value_cmp: value_cmp.map(String::from),
        value_text,
        value_code: text_code.map(String::from),
        method: derived.method,
        ref_low: if is_text_result { None } else { stored_low },
        ref_high: if is_text_result { None } else { stored_high },
        ref_applies: stored_applies,
        specimen: derived.specimen,
        loinc,
        alias_group: derived.alias_group,
        unit_ucum: if is_text_result { None } else { derived.unit_ucum },
        value_canonical: if is_text_result { None } else { derived.value_canonical },
        unit_canonical: if is_text_result { None } else { derived.unit_canonical },
        interpretation: derived.interpretation,
        derivation_version: normalize::derivation_version(),
        effective_at: input.effective_at,
        // a correction stays on the report it corrects, with its sensitivity, as correct_observation
        // keeps them: rederive reads the range in that report's language
        document_id: input.previous.and_then(|p| p.document_id),
        candidate_row_id: input.previous.and_then(|p| p.candidate_row_id),
        report_key: input.previous.and_then(|p| p.report_key.clone()),
        sensitivity: input.previous.map(|p| p.sensitivity.clone()).unwrap_or_default(),
        fhir: None,
    };

    if let Some(code) = input.value_code {
        obs.value_code = Some(code.into());
        obs.value_num = None;
        obs.value_cmp = None;
        obs.value_canonical = None;
        obs.unit_canonical = None;
        obs.interpretation = None;
        // a coded answer has no numeric range: never inherit the bounds of the value it corrects
        obs.ref_low = None;
        obs.ref_high = None;
        obs.ref_applies = None;
        obs.printed_ref_range = None;
    }

    Ok(obs)
}

/// Commit one typed value. `corrects` names the observation this one replaces (with `reason`).
pub async fn add_manual_observation(conn: &mut PgConnection, m: &ManualObservation<'_>) -> Result<Committed> {
    let previous = if let Some(id) = m.corrects {
        Some(
            get_observation_for_profile(&mut *conn, m.profile_id, id)
                .await?
                .ok_or_else(|| Error::NotFound("No such observation.".into()))?,
        )
    } else {
        None
    };
    let obs = prepare_manual_observation(
        conn,
        &ManualBuildIn {
            profile_id: m.profile_id,
            user_id: m.user_id,
            name: m.name,
            value: m.value,
            value_cmp: None,
            unit: m.unit,
            ref_low: None,
            ref_high: None,
            ref_text: None,
            effective_at: m.effective_at,
            category: m.category,
            loinc: m.loinc,
            value_code: m.value_code,
            previous: previous.as_ref(),
        },
    )
    .await?;
    let src_in = SrcIn {
        profile_id: Some(m.profile_id),
        label: Some("manual".into()), // a code: the UI says "entered by hand" in its language
        ..SrcIn::manual(Some(m.user_id))
    };
    let src = SrcRef::New(src_in.clone());
    let committed = match m.corrects {
        Some(old) => {
            let reason = m.reason.filter(|r| !r.is_empty()).unwrap_or("corrected");
            supersede_observation(&mut *conn, old, &obs, &src, "person", reason, Some(m.user_id)).await?
        }
        None => {
            // the same fact already stored: cite this entry as one more source, as an import does.
            // A value stored at midnight UTC reads as date-only, as the matcher reads stored rows.
            // Only a current row stored with the same (unspecified) precision is reused.
            let time_known = m.effective_at.with_timezone(&Utc).time() != chrono::NaiveTime::MIN;
            let same = match ownhealth_core::dedup::match_observation(&mut *conn, &obs, None, time_known).await? {
                ownhealth_core::dedup::ObservationMatch::Same { observation_id } => {
                    ownhealth_core::observations::get_observation(&mut *conn, observation_id)
                        .await?
                        .filter(|row| {
                            row.status == "current"
                                && row.effective_precision
                                    == ownhealth_core::observations::EffectivePrecision::Unspecified.as_str()
                        })
                        .map(|row| row.id)
                }
                _ => None,
            };
            match same {
                Some(observation_id) => {
                    let src_id = ownhealth_core::provenance::create_src(&mut *conn, &src_in).await?;
                    ownhealth_core::dedup::link_observation(&mut *conn, observation_id, &src_id, None).await?;
                    Committed {
                        id: observation_id,
                        src_id,
                    }
                }
                None => {
                    commit_observation(
                        &mut *conn,
                        &obs,
                        &src,
                        CommitOptions {
                            reviewed_by: Some(m.user_id),
                            ..CommitOptions::new("person")
                        },
                    )
                    .await?
                }
            }
        }
    };
    if let Some(note) = m.note.map(str::trim).filter(|n| !n.is_empty()) {
        let lang: Option<String> = sqlx::query_scalar("select locale from app_user where id = $1")
            .bind(m.user_id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
        let lang = lang.filter(|l| !l.is_empty()).unwrap_or_else(|| "es".into());
        let body: String = note.chars().take(4000).collect();
        sqlx::query(
            "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, effective_at, src_id) \
             values ($1, 'journal', 'person', $2, $3, $4, $5, $6, $4)",
        )
        .bind(m.profile_id)
        .bind(m.user_id)
        .bind(&lang)
        .bind(&committed.src_id)
        .bind(body)
        .bind(m.effective_at)
        .execute(conn)
        .await?;
    }
    Ok(committed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn refuses_words_and_future_dates() {
        let now: DateTime<Utc> = "2026-11-10T12:00:00Z".parse().unwrap();
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap();
        let today = at("2026-11-10T08:00:00+01:00");
        for ok in ["81,4", "97", "5.4", "-2", "< 0,5", ">=200"] {
            assert_eq!(refusal(ok, today, now), None, "{ok}");
        }
        for bad in ["abc", "", "1,2,3", "NaN", "inf", "12 mg"] {
            assert!(refusal(bad, today, now).is_some(), "{bad}");
        }
        assert_eq!(refusal("97", at("2026-11-11T10:00:00+01:00"), now), None);
        assert!(refusal("97", at("2031-01-01T08:00:00Z"), now).is_some());
    }
}
