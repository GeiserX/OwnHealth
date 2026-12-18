//! Lane A: normalization (`normalize/`, docs/design/ingestion.md 8, architecture.md 10).
//!
//! Printed value, unit and range stay the truth layer; everything here is derived and
//! recomputable. Importers (lanes B and C) and `propose` (lane F) call these functions; nobody
//! else parses units.
//!
//! Tables (`data/terminology`, embedded unchanged at build time): a LOINC
//! 2.83 subset (NOTICE.md, LOINC License), the alias groups with canonical units and plausibility
//! limits, aliases in es/en/de/fr, refused panel names, specimen twins and a cited molar-mass table.
//! `derivation_version()` carries a hash of every table, so a table edit changes it and `rederive`
//! recomputes the derived layer.

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{Signed, Zero};
use ownhealth_core::Result;
use ownhealth_core::acceptance::Check;
use ownhealth_core::observations::{Observation, ObservationIn};
use ownhealth_core::pyjson::py_decimal_str;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

/// SNOMED CT answers to LOINC 72166-2 (tobacco smoking status), and what each means: the calculators
/// read them, manual entry accepts only them, and an import stores them as values.
pub const SMOKING: [(&str, &str); 8] = [
    ("77176002", "current"),
    ("449868002", "current"),
    ("428041000124106", "current"),
    ("428061000124105", "current"),
    ("428071000124103", "current"),
    ("65568007", "current"),
    ("8517006", "former"),
    ("266919005", "never"),
];
pub const SMOKING_LOINC: &str = "72166-2";

pub mod resolve;
mod store;
pub mod tables;
pub mod text;
pub mod units;

pub use store::{
    AliasIn, add_alias, age_at, judging_range, normalize_coded_row, normalize_correction, normalize_pdf_row,
    normalize_row, range_language, rederive, register, report_provider, stored_numeric_range,
};

pub const NORMALIZER_VERSION: &str = "0.1.1";

/// `norm-<NORMALIZER_VERSION>+t<hash of every table>`, the same string Python computes.
pub fn derivation_version() -> String {
    format!("norm-{NORMALIZER_VERSION}+t{}", tables::tables_hash())
}

/// es | en | de | fr
pub type Locale = str;

/// A fallback lets us display a reading, but cannot settle ambiguous separators.
pub struct PrintedLanguage<'a> {
    pub locale: &'a str,
    pub known: bool,
}

/// Values and ranges copied from a report use its separators whenever its language is supported.
pub fn printed_language<'a>(report: Option<&str>, fallback: &'a str) -> PrintedLanguage<'a> {
    let known = tables::LANGS.into_iter().find(|&lang| Some(lang) == report);
    PrintedLanguage {
        locale: known.unwrap_or(fallback),
        known: known.is_some(),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedValue {
    pub printed: String,
    /// None for text results.
    pub value: Option<Decimal>,
    /// <, >, <=, >=
    pub comparator: Option<String>,
    /// negative | positive | not_detected | trace
    pub text_code: Option<String>,
    /// A review code when the parse is not trusted (ambiguous_separator ...).
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RefRange {
    pub low: Option<Decimal>,
    pub high: Option<Decimal>,
    pub text: String,
    /// {sex, age_min, age_max, pregnancy}
    pub applies_to: Value,
    /// "> 90" is exclusive, "90 - 120" inclusive
    pub low_inclusive: bool,
    /// "< 130" is exclusive
    pub high_inclusive: bool,
    /// Expected text result: "Negativo" -> negative
    pub text_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub alias_group: String,
    pub loinc: Option<String>,
    pub property: Option<String>,
    pub method: Option<String>,
    pub confidence: f64,
    /// The alias row that matched, or "loinc" for a given code.
    pub matched: String,
    pub unit_ok: bool,
    pub specimen_ok: bool,
    /// Only part of the printed name matched: never auto-accepted.
    pub partial: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Resolution {
    /// Always set: an uncoded row stays usable under its group.
    pub alias_group: String,
    pub loinc: Option<String>,
    /// MCnc, SCnc, ... of the resolved code
    pub property: Option<String>,
    /// calculated | direct | ...
    pub method: Option<String>,
    /// A panel or category name, never coded as an analyte.
    pub refused: bool,
    /// unmapped name_partial unit_dimension_mismatch method_uncertain
    pub reasons: Vec<String>,
    /// 0..1 for the chosen candidate
    pub confidence: f64,
    /// Every group the name could be, best first.
    pub candidates: Vec<Candidate>,
}

impl Resolution {
    fn unmapped(alias_group: String, refused: bool) -> Resolution {
        Resolution {
            alias_group,
            loinc: None,
            property: None,
            method: None,
            refused,
            reasons: vec!["unmapped".into()],
            confidence: 0.0,
            candidates: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Normalized {
    pub observation: ObservationIn,
    pub checks: Vec<Check>,
}

/// What `resolve_analyte` needs besides the printed name.
#[derive(Debug, Clone, Default)]
pub struct ResolveQuery<'a> {
    pub lang: &'a str,
    /// The unit as printed (or UCUM).
    pub unit: Option<&'a str>,
    pub specimen: Option<&'a str>,
    pub method: Option<&'a str>,
    pub provider: Option<&'a str>,
    /// Adds that household's own aliases.
    pub household_id: Option<Uuid>,
    /// Adds the aliases saved for this profile only.
    pub profile_id: Option<Uuid>,
    /// Negativo, trazas: picks the group's ordinal code.
    pub text_result: bool,
    /// A name lookup (search, trend code), not a measured row: an alias saved for a unit or a
    /// specimen still applies when the lookup states none.
    pub lookup: bool,
}

/// One printed row to normalize (`normalize_row` keyword arguments).
#[derive(Debug, Clone)]
pub struct RowIn<'a> {
    pub profile_id: Uuid,
    pub printed_name: &'a str,
    pub printed_value: &'a str,
    pub printed_unit: Option<&'a str>,
    pub printed_range: Option<&'a str>,
    pub printed_flag: Option<&'a str>,
    pub effective_at: chrono::DateTime<chrono::FixedOffset>,
    pub effective_precision: ownhealth_core::observations::EffectivePrecision,
    pub lang: &'a str,
    pub specimen: Option<&'a str>,
    pub provider: Option<&'a str>,
    /// A code a structured source sent.
    pub loinc: Option<&'a str>,
    pub method: Option<&'a str>,
    /// The source the row comes from: rows of one source are never duplicates.
    pub document_id: Option<Uuid>,
}

// --------------------------------------------------------------------- values ----

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

pub fn parse_value(printed: &str, locale: &Locale, unit: Option<&str>) -> Result<ParsedValue> {
    let ucum = non_empty(unit).and_then(to_ucum);
    let v = text::parse_value(printed, locale, ucum.as_deref());
    Ok(ParsedValue {
        printed: printed.to_string(),
        value: v.value,
        comparator: v.comparator.map(String::from),
        text_code: v.text_code.map(String::from),
        reason: v.reason.map(String::from),
    })
}

pub fn to_ucum(printed_unit: &str) -> Option<String> {
    units::to_ucum(Some(printed_unit))
}

pub fn canonical_unit(alias_group: &str) -> Option<String> {
    tables::groups().get(alias_group).map(|g| g.canonical.clone())
}

/// `{canonical, si, conventional}` for a group, for the `units` preference: the pairs in that order.
pub fn group_units(alias_group: &str) -> Option<Vec<(String, String)>> {
    let g = tables::groups().get(alias_group)?;
    Some(vec![
        ("canonical".into(), g.canonical.clone()),
        ("si".into(), g.si.clone()),
        ("conventional".into(), g.conventional.clone()),
    ])
}

pub fn display_name(alias_group: &str, lang: &str) -> Option<String> {
    let g = tables::groups().get(alias_group)?;
    Some(ownhealth_core::langs::pick(&g.names(), lang).to_string())
}

fn pow10(n: u32) -> BigInt {
    BigInt::from(10u8).pow(n)
}

/// `_to_decimal`: the exact fraction rounded to 12 significant digits (half even), trailing zeros
/// dropped, never an exponent (Python formats it with "f"). Beyond rust_decimal's 28 decimal places
/// the value is rounded there; beyond its range there is no value.
pub fn fraction_to_decimal(x: &BigRational) -> Option<Decimal> {
    if x.is_zero() {
        return Some(Decimal::ZERO);
    }
    let negative = x.is_negative();
    let a = x.abs();
    let (n, d) = (a.numer().clone(), a.denom().clone());
    // adjusted exponent e: 10^e <= a < 10^(e+1)
    let mut e = n.to_string().len() as i64 - d.to_string().len() as i64;
    let at_least = |e: i64| {
        if e >= 0 {
            n >= &d * pow10(e as u32)
        } else {
            &n * pow10((-e) as u32) >= d
        }
    };
    if !at_least(e) {
        e -= 1;
    }
    let k = (11 - e).min(28);
    let (num, den) = if k >= 0 {
        (&n * pow10(k as u32), d.clone())
    } else {
        (n.clone(), &d * pow10((-k) as u32))
    };
    let mut q = &num / &den;
    let twice = (&num % &den) * 2u8;
    if twice > den || (twice == den && (&q % 2u8) == BigInt::from(1u8)) {
        q += 1u8;
    }
    let (mantissa, scale) = if k >= 0 {
        (q, k as u32)
    } else {
        (q * pow10((-k) as u32), 0)
    };
    let mantissa = if negative { -mantissa } else { mantissa };
    let m = i128::try_from(mantissa).ok()?;
    Decimal::try_from_i128_with_scale(m, scale).ok().map(|d| d.normalize())
}

/// None when the conversion is not possible (the row then gets `unit_unconvertible`).
pub fn convert(value: Decimal, from_ucum: &str, to_ucum: &str, alias_group: &str) -> Result<Option<Decimal>> {
    if from_ucum == to_ucum {
        return Ok(Some(value));
    }
    let m = tables::molar().get(alias_group);
    let out = units::convert_fraction(
        &tables::decimal_fraction(&value),
        from_ucum,
        to_ucum,
        alias_group,
        m.and_then(|m| m.g_per_mol.as_ref()),
        m.and_then(|m| m.valence),
    );
    Ok(out.and_then(|f| fraction_to_decimal(&f)))
}

pub fn parse_range(printed: &str, locale: &Locale, unit: Option<&str>) -> Result<Vec<RefRange>> {
    let ucum = non_empty(unit).and_then(to_ucum);
    Ok(text::parse_range(printed, locale, ucum.as_deref()))
}

pub fn pick_range<'r>(ranges: &'r [RefRange], sex: Option<&str>, age_years: Option<i32>) -> Option<&'r RefRange> {
    text::pick_range(ranges, sex, age_years)
}

/// HL7 ObservationInterpretation from the printed range only: L, N, H, A. None without a range.
pub fn interpret(
    value: Option<Decimal>,
    text_code: Option<&str>,
    r: Option<&RefRange>,
    comparator: Option<&str>,
) -> Option<&'static str> {
    text::interpret(value, text_code, r, comparator)
}

/// The interpretation with the lab's printed critical flag: `HH` or `LL` only when the lab printed it
/// and the range gives the same direction (`H` or `L`). Otherwise the interpretation stands.
pub fn with_printed_critical(interp: Option<&'static str>, printed_flag: Option<&str>) -> Option<&'static str> {
    match text::printed_flag_code(printed_flag) {
        Some(flag @ ("HH" | "LL")) if interp == Some(&flag[..1]) => Some(flag),
        _ => interp,
    }
}

pub use text::{
    ParsedTitre, interpret_titre, is_meaningful_text, normalize_comparator, parse_manual_decimal, parse_manual_range,
    parse_titre,
};

// ----------------------------------------------------------------- resolution ----

/// Name + unit + specimen to an alias group and a LOINC code, with every candidate scored.
///
/// A match on only part of the name (a parenthesis dropped) carries reason name_partial and is
/// never auto-accepted.
pub async fn resolve_analyte(
    conn: Option<&mut PgConnection>,
    printed_name: &str,
    q: &ResolveQuery<'_>,
) -> Result<Resolution> {
    let ucum = non_empty(q.unit).and_then(to_ucum);
    resolve_read(conn, printed_name, q, ucum).await
}

/// `resolve_analyte` with the unit already read: a received code is read by `units::read_code`.
async fn resolve_read(
    conn: Option<&mut PgConnection>,
    printed_name: &str,
    q: &ResolveQuery<'_>,
    ucum: Option<String>,
) -> Result<Resolution> {
    // A note in the unit column (`mg/dL (calc)`) names the method only when nothing else does: a
    // method the source sent, or a method word in the name (`LDL direct`), is never overruled.
    let method = q.method.filter(|m| !m.is_empty()).or_else(|| {
        non_empty(q.unit)
            .and_then(units::method_note)
            .filter(|_| resolve::method_from_name(&tables::fold(printed_name)).is_none())
    });
    let query = resolve::Query {
        lang: q.lang,
        unit_ucum: ucum.as_deref(),
        specimen: q.specimen,
        method,
        household_id: q.household_id,
        profile_id: q.profile_id,
        text_result: q.text_result,
        lookup: q.lookup,
    };
    let (cands, refused, folded) = resolve::resolve(conn, printed_name, &query).await?;
    if refused {
        return Ok(Resolution::unmapped(resolve::unmapped_group(&folded, q.provider), true));
    }
    let Some(best) = cands.first() else {
        let mut group = resolve::unmapped_group(&folded, q.provider);
        if tables::groups().contains_key(&group) {
            group.push_str(":unmapped");
        }
        return Ok(Resolution::unmapped(group, false));
    };
    let mut reasons = Vec::new();
    if best.partial {
        reasons.push("name_partial".to_string());
    }
    if !best.unit_ok {
        reasons.push("unit_dimension_mismatch".to_string());
    }
    if best.method.as_deref() == Some("ckd-epi") {
        reasons.push("method_uncertain".to_string()); // eGFR with no formula year printed: never assume 2021
    }
    Ok(Resolution {
        alias_group: best.alias_group.clone(),
        loinc: best.loinc.clone(),
        property: best.property.clone(),
        method: best.method.clone(),
        refused: false,
        reasons,
        confidence: best.confidence,
        candidates: cands.clone(),
    })
}

// ---------------------------------------------------------------------- a row ----

fn ok(name: &str) -> Check {
    Check::pass(name)
}

fn fail(name: &str, reason: &str, detail: String) -> Check {
    Check {
        detail: Some(detail),
        ..Check::fail(name, reason)
    }
}

/// The derived layer of one row: what `rederive` recomputes.
#[derive(Debug, Clone, PartialEq)]
pub struct Derived {
    pub loinc: Option<String>,
    pub alias_group: String,
    pub method: Option<String>,
    pub unit_ucum: Option<String>,
    pub value_canonical: Option<Decimal>,
    pub unit_canonical: Option<String>,
    pub interpretation: Option<String>,
    pub specimen: Option<String>,
}

/// The derived identity fields copied as one set whenever an observation's normalization is
/// refreshed.
#[derive(Debug, Clone)]
pub struct DerivedIdentity {
    pub loinc: Option<String>,
    pub alias_group: String,
    pub method: Option<String>,
    pub specimen: Option<String>,
    pub unit_ucum: Option<String>,
    pub value_canonical: Option<Decimal>,
    pub unit_canonical: Option<String>,
    pub derivation_version: String,
}

impl DerivedIdentity {
    pub fn from_derived(derived: &Derived) -> Self {
        Self {
            loinc: derived.loinc.clone(),
            alias_group: derived.alias_group.clone(),
            method: derived.method.clone(),
            specimen: derived.specimen.clone(),
            unit_ucum: derived.unit_ucum.clone(),
            value_canonical: derived.value_canonical,
            unit_canonical: derived.unit_canonical.clone(),
            derivation_version: derivation_version(),
        }
    }

    pub fn from_observation(obs: &ObservationIn) -> Self {
        Self {
            loinc: obs.loinc.clone(),
            alias_group: obs.alias_group.clone(),
            method: obs.method.clone(),
            specimen: obs.specimen.clone(),
            unit_ucum: obs.unit_ucum.clone(),
            value_canonical: obs.value_canonical,
            unit_canonical: obs.unit_canonical.clone(),
            derivation_version: obs.derivation_version.clone(),
        }
    }
}

/// Apply the full derived identity (`loinc`, `alias_group`, `method`, `specimen`, `unit_ucum`,
/// `value_canonical`, `unit_canonical`, `derivation_version`) onto `target` as one set.
/// `explicit_loinc` wins over the derived LOINC when non-empty; `clear_units` clears
/// unit/canonical fields for text results. When `previous` is supplied and value, printed unit,
/// printed name, derived alias group, and resolved LOINC are unchanged (and `previous` has stored
/// UCUM/canonical values), keep `previous`'s stored `unit_ucum`, `value_canonical`, and
/// `unit_canonical` instead of overwriting them with a re-parse of the display unit.
pub fn apply_derived_identity(
    target: &mut ObservationIn,
    identity: &DerivedIdentity,
    explicit_loinc: Option<&str>,
    clear_units: bool,
    previous: Option<&Observation>,
) {
    target.loinc = explicit_loinc
        .filter(|l| !l.is_empty())
        .map(String::from)
        .or_else(|| identity.loinc.clone());
    target.alias_group = identity.alias_group.clone();
    target.method = identity.method.clone();
    target.specimen = identity.specimen.clone();
    let preserve_units = !clear_units
        && previous.is_some_and(|prev| {
            let has_stored_units =
                prev.unit_ucum.is_some() || prev.value_canonical.is_some() || prev.unit_canonical.is_some();
            let value_unchanged = prev.value_num == target.value_num
                && prev.value_cmp == target.value_cmp
                && prev.value_code == target.value_code
                && (prev.value_num.is_some() || prev.printed_value == target.printed_value);
            let unit_unchanged = prev.printed_unit.as_deref().filter(|u| !u.is_empty())
                == target.printed_unit.as_deref().filter(|u| !u.is_empty());
            let analyte_unchanged = prev.loinc == target.loinc
                && prev.printed_name == target.printed_name
                && prev.alias_group == target.alias_group;
            has_stored_units && value_unchanged && unit_unchanged && analyte_unchanged
        });
    if clear_units {
        target.unit_ucum = None;
        target.value_canonical = None;
        target.unit_canonical = None;
    } else if let Some(prev) = previous.filter(|_| preserve_units) {
        target.unit_ucum = prev.unit_ucum.clone();
        target.value_canonical = prev.value_canonical;
        target.unit_canonical = prev.unit_canonical.clone();
    } else {
        target.unit_ucum = identity.unit_ucum.clone();
        target.value_canonical = identity.value_canonical;
        target.unit_canonical = identity.unit_canonical.clone();
    }
    target.derivation_version = identity.derivation_version.clone();
}

/// The truth and parsed layers `derive` reads.
pub struct DeriveIn<'a> {
    pub printed_name: &'a str,
    pub printed_unit: Option<&'a str>,
    /// A UCUM code a structured source sent. When present it is the unit, read by
    /// `units::read_code`: a valid code keeps its meaning and no printed spelling rereads it.
    pub unit_ucum: Option<&'a str>,
    pub value: Option<Decimal>,
    pub comparator: Option<&'a str>,
    pub text_code: Option<&'a str>,
    /// Printed value text (used to interpret serology titres against a range during derive and rederive).
    pub printed_value: Option<&'a str>,
    pub range: Option<&'a RefRange>,
    pub printed_flag: Option<&'a str>,
    pub lang: &'a str,
    pub specimen: Option<&'a str>,
    pub method: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub loinc: Option<&'a str>,
    pub household_id: Option<Uuid>,
    /// The profile the row belongs to: its own aliases apply too.
    pub profile_id: Option<Uuid>,
}

fn py_opt_decimal(d: Option<Decimal>) -> String {
    d.map_or_else(|| "None".into(), |d| py_decimal_str(&d))
}

/// The derived layer of one row from its truth and parsed layers: what `rederive` recomputes.
pub async fn derive(conn: Option<&mut PgConnection>, x: &DeriveIn<'_>) -> Result<(Derived, Resolution, Vec<Check>)> {
    derive_measurement(conn, x, false).await
}

async fn derive_measurement(
    conn: Option<&mut PgConnection>,
    x: &DeriveIn<'_>,
    pdf: bool,
) -> Result<(Derived, Resolution, Vec<Check>)> {
    use text::py_repr;
    let mut checks: Vec<Check> = Vec::new();
    let text_result = x.value.is_none() && x.text_code.is_some();
    let printed_ucum = match non_empty(x.unit_ucum) {
        Some(code) => units::read_code(code),
        None => non_empty(x.printed_unit).and_then(to_ucum),
    };
    // Text in the unit cell that we cannot read is not an empty cell. A test with no unit of its own
    // (a ratio, an INR, a pH) takes its canonical unit only when nothing is printed; unread text may
    // be a flag, part of a range or a unit we do not know yet, so the row waits in review as any
    // other test's would. A received unit code is the unit: display text beside it holds nothing.
    let unread = non_empty(x.unit_ucum).is_none() && non_empty(x.printed_unit).is_some_and(units::is_unread);
    let effective_unit = |group: &str, code: Option<&tables::LoincCode>| {
        if unread {
            None
        } else {
            resolve::effective_unit(group, printed_ucum.as_deref(), code)
        }
    };
    let mut res = resolve_read(
        conn,
        x.printed_name,
        &ResolveQuery {
            lang: x.lang,
            unit: x.printed_unit,
            specimen: x.specimen,
            method: x.method,
            provider: x.provider,
            household_id: x.household_id,
            profile_id: x.profile_id,
            text_result,
            lookup: false,
        },
        printed_ucum.clone(),
    )
    .await?;
    let codes = tables::loinc_codes();
    let given = non_empty(x.loinc);
    let code = given.and_then(|l| codes.get(l));
    if let (Some(l), None) = (given, code) {
        // A structured source can supply a valid code with no local mapping. A candidate
        // group suggested by the name needs a separate identity check even in that case.
        let check = if res.candidates.is_empty() {
            "loinc"
        } else {
            "loinc_identity"
        };
        checks.push(fail(
            check,
            "loinc_unknown",
            format!("LOINC {l} is not in the shipped cut"),
        ));
        // A code we cannot verify never pairs with the group the name suggests: the source said
        // one thing and the name another, and nothing here tells which is right. The row stays
        // unmapped, with the name's groups kept as candidates, until a person confirms one.
        let candidates = std::mem::take(&mut res.candidates);
        // A plain slug like "glucose" can itself be a trusted group. Keep unverified
        // codes in separate series, even when their printed names are identical.
        let name = resolve::unmapped_group(&tables::fold(x.printed_name), x.provider);
        res = Resolution {
            candidates,
            ..Resolution::unmapped(format!("{name}:loinc:{l}"), false)
        };
    } else if let Some(code) = code {
        // a structured import brought its own code: keep it, check it like any other
        let eff = effective_unit(&code.alias_group, Some(code));
        let fits = resolve::unit_fits(&code.property, eff.as_deref());
        let quantitative = matches!(code.scale.as_str(), "Qn" | "SemiQn");
        res = Resolution {
            alias_group: code.alias_group.clone(),
            loinc: Some(code.code.clone()),
            property: Some(code.property.clone()),
            method: non_empty(Some(&code.method)).map(String::from),
            refused: false,
            reasons: if fits || !quantitative {
                Vec::new()
            } else {
                vec!["unit_dimension_mismatch".into()]
            },
            confidence: 1.0,
            candidates: std::mem::take(&mut res.candidates),
        };
    }
    let c = codes.get(res.loinc.as_deref().unwrap_or(""));
    if res.refused {
        checks.push(fail(
            "loinc",
            "unmapped",
            "a panel or category name, not an analyte".into(),
        ));
    } else if c.is_none() {
        if checks.is_empty() {
            // loinc_unknown already says it
            checks.push(fail("loinc", "unmapped", "no alias matches this name".into()));
        }
    } else if res.reasons.iter().any(|r| r == "name_partial") {
        checks.push(fail(
            "loinc",
            "unmapped",
            format!("only part of the printed name matched {}", res.alias_group),
        ));
    } else if let Some(c) = c.filter(|c| c.status == "DEPRECATED") {
        checks.push(fail(
            "loinc",
            "loinc_deprecated",
            format!("LOINC {} is deprecated", c.code),
        ));
    } else if checks.is_empty() {
        checks.push(ok("loinc"));
    }
    let ucum = effective_unit(&res.alias_group, c);
    let quantitative = c.is_none_or(|c| matches!(c.scale.as_str(), "Qn" | "SemiQn"));
    if let Some(c) = c
        && quantitative
        && x.value.is_some()
    {
        if res.reasons.iter().any(|r| r == "unit_dimension_mismatch") || ucum.is_none() {
            let what = match non_empty(x.printed_unit) {
                Some(pu) => format!(
                    "unit {} ({})",
                    py_repr(pu),
                    units::dims_name(units::dims_of(ucum.as_deref()))
                ),
                None => "no unit".into(),
            };
            checks.push(fail(
                "unit_dimension",
                "unit_dimension_mismatch",
                format!("{what} does not fit LOINC {} property {}", c.code, c.property),
            ));
        } else {
            checks.push(ok("unit_dimension"));
        }
    }
    let titre_result = x.value.is_none() && x.printed_value.is_some_and(|v| parse_titre(v).is_some());
    if let Some(c) = c {
        // PDF reports may print a dilution as part of an ordinal or nominal result.
        let pdf_text = pdf && matches!(c.scale.as_str(), "Ord" | "Nom");
        if titre_result && c.property != "Titr" && !pdf_text {
            checks.push(fail(
                "plausibility",
                "implausible",
                format!("a titre result on LOINC {} with property {}", c.code, c.property),
            ));
        } else if !titre_result && quantitative && text_result {
            checks.push(fail(
                "plausibility",
                "implausible",
                format!("a text result on quantitative LOINC {}", c.code),
            ));
        }
    }
    let canonical_u = canonical_unit(&res.alias_group).filter(|u| !u.is_empty());
    let mut canonical_v = None;
    if let (Some(v), Some(from), Some(to)) = (x.value, ucum.as_deref().filter(|u| !u.is_empty()), &canonical_u) {
        canonical_v = convert(v, from, to, &res.alias_group)?;
    }
    if let (Some(_), Some(cu), true) = (x.value, &canonical_u, quantitative) {
        if canonical_v.is_none() {
            checks.push(fail(
                "converts",
                "unit_unconvertible",
                format!(
                    "{} does not convert to {cu} for {}",
                    non_empty(x.printed_unit).unwrap_or("no unit"),
                    res.alias_group
                ),
            ));
        } else {
            checks.push(ok("converts"));
        }
    }
    if let (Some(v), Some(g)) = (canonical_v, tables::groups().get(&res.alias_group))
        && (g.plaus_low.is_some() || g.plaus_high.is_some())
    {
        checks.extend(plausibility(v, g, canonical_u.as_deref().unwrap_or("")));
    }
    let mut interp = interpret(x.value, x.text_code, x.range, x.comparator);
    if interp.is_none()
        && x.value.is_none()
        && let (Some(pv), Some(r)) = (x.printed_value, x.range)
    {
        interp = text::interpret_titre_with_code(pv, &r.text, r.text_code.as_deref());
    }
    if interp.is_none()
        && x.value.is_none()
        && let (Some(printed), Some(code)) = (x.printed_value, x.text_code)
    {
        // The printed qualitative result can supply the interpretation during import or rederive.
        interp = text::annotation_interpretation(printed, code);
    }
    if x.range
        .and_then(|r| text::range_titre(&r.text))
        .is_some_and(|r| r.label == Some("positive"))
    {
        checks.push(fail(
            "range",
            "range_parse",
            "a positive titre cutoff needs review".into(),
        ));
        interp = None;
    }
    if let Some(printed) = x.printed_value
        && text::annotation_disagrees(printed, x.text_code)
    {
        checks.push(fail(
            "flag",
            "flag_mismatch",
            format!("the printed pattern disagrees with the result in {}", py_repr(printed)),
        ));
        interp = None;
    }
    let flag = text::printed_flag_code(x.printed_flag);
    interp = with_printed_critical(interp, x.printed_flag); // critical only when the lab prints it
    if text::flag_disagrees(flag, interp) {
        checks.push(fail(
            "flag",
            "flag_mismatch",
            format!(
                "printed flag {} but the printed range gives {}",
                x.printed_flag.map_or_else(|| "None".into(), py_repr),
                interp.unwrap_or("None")
            ),
        ));
    } else if flag.is_some() && interp.is_some() {
        checks.push(ok("flag"));
    }
    let derived = Derived {
        loinc: res.loinc.clone(),
        alias_group: res.alias_group.clone(),
        method: res.method.clone(),
        unit_ucum: ucum,
        value_canonical: canonical_v,
        unit_canonical: if canonical_v.is_some() {
            canonical_unit(&res.alias_group)
        } else {
            None
        },
        interpretation: interp.map(String::from),
        specimen: match c {
            Some(c) => Some(c.system.clone()),
            None => resolve::specimen_code(x.specimen),
        },
    };
    Ok((derived, res, checks))
}

fn plausibility(v: Decimal, g: &tables::Group, unit: &str) -> Vec<Check> {
    let inside = |x: Decimal| g.plaus_low.is_none_or(|lo| x >= lo) && g.plaus_high.is_none_or(|hi| x <= hi);
    if inside(v) {
        return vec![ok("plausibility")];
    }
    let (lo, hi) = (py_opt_decimal(g.plaus_low), py_opt_decimal(g.plaus_high));
    let mut out = vec![fail(
        "plausibility",
        "implausible",
        format!("{} {unit} is outside {lo}-{hi} {unit}", py_decimal_str(&v)),
    )];
    for factor in [Decimal::from(1000), Decimal::new(1, 3)] {
        if let Some(scaled) = v.checked_mul(factor)
            && inside(scaled)
        {
            out.push(fail(
                "factor_1000",
                "suspect_separator",
                format!(
                    "{} {unit} would be plausible: a thousands or decimal separator misread?",
                    py_decimal_str(&scaled)
                ),
            ));
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frac(n: i64, d: i64) -> BigRational {
        BigRational::new(BigInt::from(n), BigInt::from(d))
    }

    #[test]
    fn twelve_significant_digits_like_python() {
        let s = |x: BigRational| fraction_to_decimal(&x).map(|d| d.to_string());
        assert_eq!(s(frac(1, 60)), Some("0.0166666666667".into()));
        assert_eq!(s(frac(60, 1)), Some("60".into()));
        assert_eq!(s(frac(1000, 180156)).as_deref(), Some("0.00555074490997"));
        assert_eq!(s(frac(-5, 2)), Some("-2.5".into()));
        assert_eq!(s(frac(1_234_567_890_123_456, 1)), Some("1234567890120000".into()));
        // half even at the twelfth digit
        assert_eq!(s(frac(1_000_000_000_005, 10)), Some("100000000000".into()));
        assert_eq!(s(frac(1_000_000_000_015, 10)), Some("100000000002".into()));
    }

    #[test]
    fn apply_derived_identity_refreshes_units_when_name_or_alias_group_changes() {
        let now = chrono::Utc::now();
        let prev = Observation {
            id: Uuid::new_v4(),
            profile_id: Uuid::new_v4(),
            category: "laboratory".into(),
            document_id: None,
            candidate_row_id: None,
            source_kind: "clinical".into(),
            printed_name: "Glucose".into(),
            printed_value: "95".into(),
            printed_unit: Some("milligrams per deciliter".into()),
            printed_ref_range: None,
            printed_flag: None,
            value_num: Some(Decimal::new(95, 0)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            specimen: None,
            loinc: None,
            alias_group: "glucose".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(Decimal::new(527, 2)),
            unit_canonical: Some("mmol/L".into()),
            interpretation: None,
            derivation_version: "0".into(),
            effective_at: now,
            effective_precision: "day".into(),
            effective_date: None,
            effective_offset_minutes: None,
            effective_dedup_key: "k".into(),
            recorded_at: now,
            src_id: "src".into(),
            report_key: None,
            accepted_by: "user".into(),
            reviewed_by: None,
            reviewed_at: None,
            status: "active".into(),
            status_reason: None,
            supersedes: None,
            superseded_at: None,
            sensitivity: Vec::new(),
            fhir: serde_json::Value::Null,
        };

        // 1. Renamed observation (no LOINC): must refresh/clear units instead of keeping old analyte values.
        let mut renamed = prev.correction_input(now.into());
        renamed.printed_name = "Custom Unmapped Biomarker".into();
        let new_identity = DerivedIdentity {
            loinc: None,
            alias_group: "unmapped:custom_unmapped_biomarker".into(),
            method: None,
            specimen: None,
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            derivation_version: derivation_version(),
        };
        apply_derived_identity(&mut renamed, &new_identity, None, false, Some(&prev));
        assert_eq!(renamed.alias_group, "unmapped:custom_unmapped_biomarker");
        assert_eq!(renamed.unit_ucum, None);
        assert_eq!(renamed.value_canonical, None);
        assert_eq!(renamed.unit_canonical, None);

        // 2. Same printed_name, same value/unit, no LOINC, but alias_group changed: must refresh units.
        let mut regrouped = prev.correction_input(now.into());
        let regrouped_identity = DerivedIdentity {
            loinc: None,
            alias_group: "cholesterol_total".into(),
            method: None,
            specimen: None,
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(Decimal::new(246, 2)),
            unit_canonical: Some("mmol/L".into()),
            derivation_version: derivation_version(),
        };
        apply_derived_identity(&mut regrouped, &regrouped_identity, None, false, Some(&prev));
        assert_eq!(regrouped.alias_group, "cholesterol_total");
        assert_eq!(regrouped.unit_ucum.as_deref(), Some("mg/dL"));
        assert_eq!(regrouped.value_canonical, Some(Decimal::new(246, 2)));
        assert_eq!(regrouped.unit_canonical.as_deref(), Some("mmol/L"));

        // 3. Same printed_name, same alias_group, same LOINC, same value/unit (timing-only): preserves stored units.
        let mut timing_only = prev.correction_input(now.into());
        let same_identity = DerivedIdentity {
            loinc: None,
            alias_group: "glucose".into(),
            method: None,
            specimen: None,
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            derivation_version: derivation_version(),
        };
        apply_derived_identity(&mut timing_only, &same_identity, None, false, Some(&prev));
        assert_eq!(timing_only.unit_ucum.as_deref(), Some("mg/dL"));
        assert_eq!(timing_only.value_canonical, Some(Decimal::new(527, 2)));
        assert_eq!(timing_only.unit_canonical.as_deref(), Some("mmol/L"));
    }
}
