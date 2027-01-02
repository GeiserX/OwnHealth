//! Values a person types in (`ingest/manual.py`). Provenance kind `manual`; accepted_by `person`,
//! never the auto-accept rule. A correction is a new version that supersedes the old one; nothing is
//! overwritten.

use chrono::{DateTime, FixedOffset, NaiveDate, TimeDelta, Utc};
use ownhealth_core::observations::{
    CommitOptions, Committed, EffectiveTiming, Observation, ObservationIn, commit_observation, correct_observation,
    get_observation_for_profile,
};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::titre::manual_text_code;
use ownhealth_core::{Error, Result};
use ownhealth_normalize as normalize;
pub use ownhealth_normalize::normalize_comparator;
use rust_decimal::Decimal;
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
    /// When the value was taken, exactly as it will be committed: the range is judged on its date.
    pub timing: EffectiveTiming,
    pub category: Option<&'a str>,
    pub loinc: Option<&'a str>,
    pub value_code: Option<&'a str>,
    pub previous: Option<&'a Observation>,
    /// Whether the writer may read the profile's reproductive facts. The row is always judged with
    /// them, a recorded pregnancy included; one who may not read them gets back the warnings of a
    /// judgement without a recorded pregnancy, so none tells a date a pregnancy covers (issue 432).
    pub reproductive_facts: bool,
    /// A correction that says the value has no reference range: the previous range, its bounds and
    /// the flag they gave are not carried over.
    pub clear_range: bool,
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
        return Err("The value is longer than 100 characters.");
    }
    let v = value.trim();
    if v.is_empty() {
        return Err(
            "The value is not read as a number, comparator, qualitative result or titre (for example 5.4, <10, Negative or 1/160).",
        );
    }
    let ext_cmp = match value_cmp.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => Some(normalize_comparator(c).ok_or("The comparator is not one of <, <=, > or >=.")?),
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
            "The value is not read as a number, comparator, qualitative result or titre (for example 5.4, <10, Negative or 1/160).",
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
        .then_some("The date is in the future. A value is dated on the day it was measured.")
}

/// Build an `ObservationIn` for a hand-entered observation using one authoritative decimal parse,
/// anchored manual range grammar, and direct `normalize::derive` (never re-parsing manual numbers
/// through lab-report separator heuristics). Shared by both the HTTP route and `add_manual_observation`.
/// Prepared manual observation and any non-blocking range warnings (e.g. a failed `range_parse`
/// check when stored bounds were kept because a band could not be re-selected).
#[derive(Debug, Clone)]
pub struct PreparedManualObservation {
    pub observation: ObservationIn,
    pub warnings: Vec<ownhealth_core::acceptance::Check>,
}

/// Committed manual observation and any non-blocking range warnings from preparation.
#[derive(Debug, Clone)]
pub struct ManualCommit {
    pub committed: Committed,
    pub warnings: Vec<ownhealth_core::acceptance::Check>,
}

/// Judge one typed value as it will be stored. Call it inside the transaction that stores the result: it
/// first locks the profile `FOR KEY SHARE`, so a correction of sex at birth or birth date, which locks
/// it `FOR UPDATE`, waits for that commit and its re-derivation finds the result; a correction already
/// under way is waited for, and its values judge the result (issue 523). They matter when a person
/// corrects a stored result whose report prints a range per sex or age. Imports, which hold the
/// profile `FOR NO KEY UPDATE`, block no entry. Outside a transaction the lock ends at once.
pub async fn prepare_manual_observation(
    conn: &mut PgConnection,
    input: &ManualBuildIn<'_>,
) -> Result<PreparedManualObservation> {
    ownhealth_core::access::lock_profile_for_key_share(&mut *conn, input.profile_id).await?;
    // what is stored never depends on a recorded pregnancy (issue 517)
    let mut prepared = prepare_judged(&mut *conn, input, false).await?;
    if input.reproductive_facts {
        // a writer who may read those facts is warned when a pregnancy leaves the result unjudged;
        // any other writer gets the same warnings inside and outside one (issue 432)
        prepared.warnings = prepare_judged(conn, input, true).await?.warnings;
    }
    Ok(prepared)
}

/// [`prepare_manual_observation`] judged with the profile's reproductive facts (`facts`), or as if
/// no pregnancy were recorded.
async fn prepare_judged(
    conn: &mut PgConnection,
    input: &ManualBuildIn<'_>,
    facts: bool,
) -> Result<PreparedManualObservation> {
    if let Some(why) = future(input.timing.at(), Utc::now()) {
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
            "The reference range is longer than 100 characters.".into(),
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
        return Err(Error::Invalid("Reference low is not lower than reference high.".into()));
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
    let ctx =
        normalize::JudgingContext::of_profile(&mut *conn, input.profile_id, input.timing, sex.as_deref(), birth_date)
            .await?
            .with_reproductive_facts(facts);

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

    let prev_with_basis = match input.previous {
        Some(prev) => Some((prev, normalize::stored_basis(&mut *conn, prev).await?)),
        None => None,
    };
    let renamed = input
        .previous
        .is_some_and(|prev| !ownhealth_core::observations::same_printed_name(&prev.printed_name, input.name));
    let identity_changed = input.previous.is_some_and(|prev| {
        renamed
            || input.loinc.map(str::trim).is_some_and(|l| {
                let next = (!l.is_empty()).then_some(l);
                next != prev.loinc.as_deref()
            })
    });
    let source_ucum = match input.previous {
        Some(prev) if prev.printed_unit.as_deref() == unit => normalize::stored_value_ucum(&mut *conn, prev).await?,
        _ => None,
    };
    let carried_ucum = normalize::carried_ucum_for(source_ucum.as_deref(), unit);
    let unit_input = normalize::UnitInput::from_pair(source_ucum.as_deref(), unit);
    let resolved_unit = unit_input.and_then(normalize::UnitInput::resolve);
    let keep_prev_identity = prev_with_basis.as_ref().is_some_and(|(_, b)| b.keep_identity) && !identity_changed;
    let prev_reexpressed = prev_with_basis.as_ref().is_some_and(|(_, b)| b.reexpressed);
    // where the method came from belongs to the row, not to its range: a new or a cleared range keeps it
    let prev_method_derived = prev_with_basis.as_ref().is_some_and(|(_, b)| b.method_derived);

    // A typed range (text or bounds) is read now on a typed basis using the same typed-range
    // reader as the review path; a correction without one keeps the previous range on the basis it
    // was stored with. Either way the range, bounds and flag come from the one resolver every
    // writer and rederive use, so the stored row is the row rederive stores.
    let typed_range: Option<String> = if let Some(rt) = ref_text {
        let Some(parsed_r) = normalize::parse_typed_bounds_text(rt, resolved_unit.as_deref()) else {
            return Err(Error::Invalid("Reference range could not be understood.".into()));
        };
        if let (Some(lo), Some(hi)) = (parsed_r.low, parsed_r.high)
            && lo >= hi
        {
            return Err(Error::Invalid("Reference low is not lower than reference high.".into()));
        }
        if is_text_result && (parsed_r.low.is_some() || parsed_r.high.is_some()) {
            return Err(Error::Invalid(
                "Numeric reference bounds require a numeric value.".into(),
            ));
        }
        Some(rt.to_string())
    } else {
        match (input.ref_low, input.ref_high) {
            (Some(lo), Some(hi)) => Some(format!("{lo} - {hi}")),
            (None, Some(hi)) => Some(format!("≤ {hi}")),
            (Some(lo), None) => Some(format!("≥ {lo}")),
            (None, None) => None,
        }
    };
    let (basis, resolved, printed_range) = if let Some(text) = typed_range {
        let mut basis = normalize::read_basis(normalize::BoundsSource::Typed, unit_input, &lang);
        if keep_prev_identity {
            basis.keep_identity = true;
        }
        basis.carried_ucum = carried_ucum;
        basis.reexpressed = prev_reexpressed && basis.carried_ucum.is_some();
        basis.method_derived = prev_method_derived;
        let typed = normalize::RangeInput::fresh(Some(&text), value_num, source_ucum.as_deref(), unit, &basis);
        let resolved = normalize::resolve_stored_range(&typed, &ctx)?;
        (basis, Some(resolved), Some(text))
    } else if let Some((prev, mut basis)) = prev_with_basis.filter(|_| !input.clear_range) {
        if identity_changed {
            basis.keep_identity = false;
        }
        basis.carried_ucum = carried_ucum;
        basis.reexpressed = prev_reexpressed && basis.carried_ucum.is_some();
        // judged as the row will be stored: the corrected value, in the unit saved now
        let stored = normalize::RangeInput::replacing_with_ucum(prev, &basis, value_num, source_ucum.as_deref(), unit);
        let resolved = normalize::resolve_stored_range(&stored, &ctx)?;
        (basis, Some(resolved), prev.printed_ref_range.clone())
    } else {
        // no range, or a cleared one: the row still keeps what its unit and identity carried, as above
        let mut basis = normalize::read_basis(normalize::BoundsSource::Typed, unit_input, &lang);
        if keep_prev_identity {
            basis.keep_identity = true;
        }
        basis.carried_ucum = carried_ucum;
        basis.reexpressed = prev_reexpressed && basis.carried_ucum.is_some();
        basis.method_derived = prev_method_derived;
        (basis, None, None)
    };
    let effective_range = resolved.as_ref().and_then(|r| r.range().cloned());
    let mut warnings = resolved.as_ref().map(|r| r.warnings()).unwrap_or_default();

    let provider = normalize::report_provider(&mut *conn, input.previous.and_then(|p| p.document_id)).await?;
    let (derive_printed_unit, derive_unit_ucum) = match unit_input {
        Some(normalize::UnitInput::Ucum(code)) => (unit, Some(code)),
        Some(normalize::UnitInput::Display(text)) => (Some(text), None),
        None => (None, None),
    };
    let received = match input.previous {
        Some(row) => normalize::row_received(&mut *conn, row).await?,
        None => false,
    };
    let stored_specimen = input.previous.and_then(|row| row.specimen.as_deref());
    let mut derive_in = normalize::DeriveIn {
        printed_name: input.name.trim(),
        printed_unit: derive_printed_unit,
        unit_ucum: derive_unit_ucum,
        value: value_num,
        comparator: value_cmp,
        text_code,
        printed_value: Some(&printed_value),
        range: effective_range.as_ref(),
        printed_flag: None,
        lang: &lang,
        specimen: stored_specimen,
        // a method the old unit's note implied goes with the note; a received code's method stays
        method: input.previous.and_then(|row| {
            normalize::units::source_method(row.method.as_deref(), row.printed_unit.as_deref(), received)
        }),
        provider: provider.as_deref(),
        loinc: input.loinc.filter(|l| !l.is_empty()),
        household_id,
        profile_id: Some(input.profile_id),
    };
    let (mut derived, _res, mut derive_checks) = normalize::derive(Some(&mut *conn), &derive_in).await?;
    // a correction keeps the code the result has where the new one would take it to another specimen
    if derive_in.loinc.is_none()
        && let Some(kept) = input.previous.and_then(|old| old.loinc.as_deref())
        && normalize::resolve::leaves_specimen(
            stored_specimen,
            Some(kept),
            derived.loinc.as_deref(),
            renamed.then_some(input.name),
        )
    {
        derive_in.loinc = Some(kept);
        (derived, _, derive_checks) = normalize::derive(Some(&mut *conn), &derive_in).await?;
        // a code that is not in the table names no specimen, and the result keeps the one it has
        derived.specimen = derived.specimen.or_else(|| stored_specimen.map(String::from));
    }
    // a range the judgement needs a person for (a positive titre cutoff) warns too; never blocks
    for check in derive_checks {
        if !check.ok && check.reason.as_deref() == Some("range_parse") && !warnings.contains(&check) {
            warnings.push(check);
        }
    }

    let category = input
        .category
        .filter(|c| !c.is_empty())
        .or_else(|| input.previous.map(|row| row.category.as_str()))
        .unwrap_or("laboratory")
        .to_string();
    let derived_identity = normalize::DerivedIdentity::from_derived(&derived);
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
        method: None,
        // a text result never gets typed bounds (refused above); the resolver keeps received ones
        ref_low: resolved.as_ref().and_then(|r| r.ref_low()),
        ref_high: resolved.as_ref().and_then(|r| r.ref_high()),
        ref_applies: resolved.as_ref().and_then(|r| r.ref_applies()),
        // the basis the range is read with, as the resolver read it
        ref_basis: Some(resolved.as_ref().map_or(basis, |r| r.basis().clone())),
        specimen: None,
        loinc: None,
        alias_group: String::new(),
        unit_ucum: None,
        value_canonical: None,
        unit_canonical: None,
        interpretation: derived.interpretation,
        derivation_version: String::new(),
        effective_at: input.timing.at(),
        // a correction stays on the report it corrects, with its sensitivity, as correct_observation
        // keeps them: rederive reads the range in that report's language
        document_id: input.previous.and_then(|p| p.document_id),
        candidate_row_id: input.previous.and_then(|p| p.candidate_row_id),
        report_key: input.previous.and_then(|p| p.report_key.clone()),
        sensitivity: input.previous.map(|p| p.sensitivity.clone()).unwrap_or_default(),
        fhir: None,
    };
    normalize::apply_derived_identity(&mut obs, &derived_identity, input.loinc, is_text_result, input.previous);
    // A code the person typed, or one the source sent that this correction keeps, is the row's own.
    // A later correction cannot tell it from one an alias or a unit note gave, so it is pinned: the
    // row keeps it and the method it names (issue 397). The form sends the row's code back with every
    // correction: that echo is typed only when it changes the code, and keeps a pin the row had.
    let typed_code = input
        .loinc
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .is_some_and(|l| input.previous.is_none_or(|p| p.loinc.as_deref() != Some(l)));
    if obs.loinc.is_some()
        && (typed_code || keep_prev_identity || (received && !identity_changed))
        && let Some(b) = obs.ref_basis.as_mut()
    {
        b.keep_identity = true;
    }
    if keep_prev_identity && let Some(prev) = input.previous {
        obs.loinc.clone_from(&prev.loinc);
        obs.alias_group.clone_from(&prev.alias_group);
        obs.method.clone_from(&prev.method);
        if !is_text_result {
            let value_unit = normalize::units::unit_of(source_ucum.as_deref(), unit);
            normalize::derive_canonical_fields(&mut obs, value_unit)?;
        }
    }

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

    Ok(PreparedManualObservation {
        observation: obs,
        warnings,
    })
}

/// Commit one typed value. `corrects` names the observation this one replaces (with `reason`).
pub async fn add_manual_observation(conn: &mut PgConnection, m: &ManualObservation<'_>) -> Result<Committed> {
    Ok(add_manual_observation_with_warnings(conn, m).await?.committed)
}

/// Commit one typed value and return any non-blocking range warnings produced during preparation.
pub async fn add_manual_observation_with_warnings(
    conn: &mut PgConnection,
    m: &ManualObservation<'_>,
) -> Result<ManualCommit> {
    let previous = if let Some(id) = m.corrects {
        Some(
            get_observation_for_profile(&mut *conn, m.profile_id, id)
                .await?
                .ok_or_else(|| Error::NotFound("No such observation.".into()))?,
        )
    } else {
        None
    };
    // a correction keeps the corrected row's precision; a new entry is stored without one
    let timing = previous.as_ref().map_or_else(
        || EffectiveTiming::unspecified(m.effective_at),
        |old| old.timing_at(m.effective_at),
    );
    let prepared = prepare_manual_observation(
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
            timing,
            category: m.category,
            loinc: m.loinc,
            value_code: m.value_code,
            previous: previous.as_ref(),
            // the person writes on their own behalf here, with every fact of the profile
            reproductive_facts: true,
            clear_range: false,
        },
    )
    .await?;
    let obs = prepared.observation;
    let warnings = prepared.warnings;
    let src = SrcRef::New(SrcIn {
        profile_id: Some(m.profile_id),
        label: Some("manual".into()), // a code: the UI says "entered by hand" in its language
        ..SrcIn::manual(Some(m.user_id))
    });
    let committed = match &previous {
        Some(old) => {
            let reason = m.reason.filter(|r| !r.is_empty()).unwrap_or("corrected");
            correct_observation(&mut *conn, old, obs, &src, reason, m.user_id, &timing).await?
        }
        None => {
            commit_observation(
                &mut *conn,
                &obs,
                &src,
                CommitOptions {
                    reviewed_by: Some(m.user_id),
                    ..CommitOptions::new("person")
                }
                .with_timing(&timing),
            )
            .await?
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
             values ($1, 'journal', 'person', $2, $3, $4, $5, $6, $7)",
        )
        .bind(m.profile_id)
        .bind(m.user_id)
        .bind(&lang)
        .bind(&committed.src_id)
        .bind(body)
        .bind(m.effective_at)
        .bind(&committed.src_id)
        .execute(conn)
        .await?;
    }
    Ok(ManualCommit { committed, warnings })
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
