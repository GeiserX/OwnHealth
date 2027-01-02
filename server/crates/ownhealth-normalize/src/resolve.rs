//! Analyte resolution from name + unit + specimen, never name alone (`normalize/_resolve.py`,
//! ingestion.md 8.2).
//!
//! 1. Fold the printed name; refuse panel and category names.
//! 2. Find alias groups for the name: the shipped tables, then the household's own aliases, with the
//!    name as printed, without specimen words, without a parenthesis, and the parenthesis alone.
//! 3. Move to the specimen twin (creatinine read in urine is urine_creatinine) and the unit twin
//!    (Neutrófilos in % is neutrophils_pct).
//! 4. Inside the group, the unit's dimension picks the LOINC property (LDL in mg/dL is MCnc, in
//!    mmol/L SCnc), the specimen picks the system, and the method picks between calculated and direct.

use std::collections::HashSet;
use std::sync::LazyLock;

use indexmap::IndexMap;
use ownhealth_core::Result;
use regex::Regex;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::Candidate;
use crate::tables::{self as t, Alias, LoincCode, fold, strip_chars};
use crate::units::{self as u, Dims, ZERO};

// All invocations use fixed patterns defined in this module.
macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new(&$pat).expect("static regex"));
    };
}

/// LOINC property -> the unit dimensions it accepts (8.3). Ord / Nom scales carry no unit.
pub fn property_dims(prop: &str) -> Option<&'static [Dims]> {
    Some(match prop {
        "MCnc" | "EntMCnc" => &[u::D_MASS_CONC],
        "SCnc" => &[u::D_SUBST_CONC, u::D_EQ_CONC],
        "ACnc" => &[u::D_IU_CONC, u::D_ARB_CONC],
        "CCnc" => &[u::D_CAT_CONC],
        "NCnc" => &[u::D_NUM_CONC],
        "MFr" | "NFr" | "VFr" | "SFr" | "MRto" | "RelTime" | "SpGrav" | "DistWidth" | "Titr" => &[ZERO],
        "Ratio" => &[ZERO, u::D_MASS_PER_MOL],
        "EntMass" => &[u::D_MASS],
        "EntMeanVol" | "Vol" => &[u::D_VOL],
        "ArVRat" | "VRat" => &[u::D_VOL_RATE],
        "Osmol" => &[u::D_OSMOL],
        "PPres" | "Pres" => &[u::D_PRESSURE],
        "LsCnc" => &[u::D_PH],
        "Time" => &[u::D_TIME],
        "Sedimentation Rate" => &[u::D_SPEED],
        "Naric" => &[u::D_PER_HPF],
        "MRat" => &[u::D_MASS_RATE],
        _ => return None,
    })
}

pub const UNITLESS_CANONICAL: [&str; 4] = ["{INR}", "{ratio}", "{Spec_grav}", "[pH]"];

const SPECIMEN_HINTS: [(&str, &str); 3] = [
    (
        "Urine",
        r"\b(?:orina|urine|urin|urinaire|urinario|urinaria|harn|u-)\b|^u ",
    ),
    (
        "Bld",
        r"\b(?:sangre total|whole blood|vollblut|sang total|capilar|capillary|kapillar)\b",
    ),
    (
        "Ser/Plas",
        r"\b(?:suero|serum|plasma|serico|serica|serique|plasmatico|s-|p-)\b|^[sp] ",
    ),
];
static SPECIMEN_HINT_RES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    SPECIMEN_HINTS
        .iter()
        // The patterns come from the constant method table above.
        .map(|(code, p)| (*code, Regex::new(p).expect("static regex")))
        .collect()
});
re!(
    SPECIMEN_WORDS,
    r"\b(?:en|in|im|de|dans|del|la|le|les)?\s*\(?\b(?:orina|urine|urin|suero|serum|plasma|sangre|blood|blut|sang)\b\)?|^[spu]-\s*|^[spu] "
);

/// Free-text specimen hints from importers.
fn specimen_free(folded: &str) -> Option<&'static str> {
    Some(match folded {
        "urine" | "orina" | "urin" | "ur" => "Urine",
        "blood" | "bld" | "sangre" | "whole blood" | "blut" | "sang" => "Bld",
        "serum" | "suero" | "plasma" | "ser/plas" | "ser" | "plas" | "ppp" | "serum or plasma" => "Ser/Plas",
        _ => return None,
    })
}

fn systems(specimen: &str) -> Option<&'static [&'static str]> {
    Some(match specimen {
        "Urine" => &["Urine", "Urine sed", "Urine+Ser/Plas"],
        "Bld" => &["Bld", "BldA", "RBC", "Ser/Plas/Bld"],
        "Ser/Plas" => &["Ser/Plas", "Ser", "Plas", "PPP", "Ser/Plas/Bld", "Urine+Ser/Plas"],
        _ => return None,
    })
}

pub fn specimen_code(hint: Option<&str>) -> Option<String> {
    let hint = hint.filter(|h| !h.is_empty())?;
    if let Some(c) = specimen_free(&fold(hint)) {
        return Some(c.into());
    }
    systems(hint).map(|_| hint.to_string())
}

/// The specimen a LOINC code is measured in, for a code in the table.
fn code_specimen(loinc: Option<&str>) -> Option<&'static str> {
    t::loinc_codes().get(loinc?).map(|code| code.system.as_str())
}

/// The specimens a report names. Each covers the specimens [`systems`] lists.
const NAMED_SPECIMENS: [&str; 3] = ["Urine", "Bld", "Ser/Plas"];

/// The specimen a report names over a result with the code `loinc`: `Urine` for cells counted in its sediment.
pub fn named_specimen(loinc: Option<&str>) -> Option<&'static str> {
    let system = code_specimen(loinc)?;
    NAMED_SPECIMENS
        .into_iter()
        .find(|named| system_fits(system, Some(named)))
}

/// Whether the code `new`, found by the name of a stored result, would take it out of the specimen it is stored
/// with. That happens where no report names the stored specimen, so that the search did not use it. Such a result
/// keeps the code `old`. Two specimens go together when one a report names covers both.
///
/// A name a person has just given (`new_name`) decides where it says the specimen of the new code, or where it is
/// the name of another test.
pub fn leaves_specimen(stored: Option<&str>, old: Option<&str>, new: Option<&str>, new_name: Option<&str>) -> bool {
    let (Some(stored), Some(found)) = (
        stored.filter(|s| !s.is_empty()),
        new.and_then(|code| t::loinc_codes().get(code)),
    ) else {
        return false;
    };
    let together = stored == found.system
        || NAMED_SPECIMENS
            .iter()
            .any(|named| system_fits(stored, Some(named)) && system_fits(&found.system, Some(named)));
    if together || code_specimen(old) == Some(found.system.as_str()) || specimen_code(Some(stored)).is_some() {
        return false;
    }
    new_name.is_none_or(|name| {
        let same_test = old
            .and_then(|code| t::loinc_codes().get(code))
            .is_some_and(|code| twin(&found.alias_group, named_specimen(old), None, false) == code.alias_group);
        same_test && !says_specimen(&fold(name), &found.system)
    })
}

/// Whether a name says the specimen `system`.
fn says_specimen(folded: &str, system: &str) -> bool {
    match specimen_from_name(folded) {
        Some(stated) => system_fits(system, Some(stated)),
        None => !system_fits(system, Some("Urine")) && says_blood(folded),
    }
}

re!(BLOOD_WORDS, r"\b(?:sangre|blood|blut|sang)\b");
re!(BLOOD_CELLS, r"\b(?:white|red)[ -]blood\b|\bblood[ -]cells?\b");

/// Whether a name has a word for blood that is not part of the name of a cell: "Leucocitos, sangre" and "Blood WBC",
/// but not "White blood cells".
pub fn says_blood(folded: &str) -> bool {
    BLOOD_WORDS.is_match(&BLOOD_CELLS.replace_all(folded, " "))
}

// A name in the systematic (NPU) form some labs print: the specimen, a dash, the analyte, then the
// kind of quantity after a semicolon (`Srm-Ferritina; c.masa`, `U-Creatinina; c.sust.`,
// `P-Glucose; subst.c.`). The analyte alone is the name, and the specimen is a hint as a printed
// one is.
re!(
    NPU_NAME,
    r"^(?:(srm|ser|pl|plas|p|s|sng|sang|b|u|orina)\s*[-—]\s*)?([^;]+?)\s*;\s*(?:c|fr|mass|subst|cat|arb|num)\b[a-z .]*$"
);

/// The specimen an NPU prefix names (`Srm-`, `U-`, `Sng-`), read only on a name in that form:
/// `B-HCG` alone is beta-hCG, not blood.
fn npu_specimen(folded: &str) -> Option<&'static str> {
    Some(match NPU_NAME.captures(folded)?.get(1)?.as_str() {
        "srm" | "ser" | "pl" | "plas" | "p" | "s" => "Ser/Plas",
        "sng" | "sang" | "b" => "Bld",
        "u" | "orina" => "Urine",
        _ => return None,
    })
}

pub fn specimen_from_name(folded: &str) -> Option<&'static str> {
    if let Some(spec) = npu_specimen(folded) {
        return Some(spec);
    }
    SPECIMEN_HINT_RES
        .iter()
        .find(|(_, re)| re.is_match(folded))
        .map(|(code, _)| *code)
}

re!(SUBSTANCE_FRACTION, r"mol/(?:[a-z]?)mol$");
re!(UCUM_ANNOTATION, r"\{[^}]*\}");

fn is_substance_fraction(ucum: &str) -> bool {
    let without_annotations = UCUM_ANNOTATION.replace_all(ucum, "");
    let stripped: String = without_annotations
        .chars()
        .filter(|c| !matches!(c, '(' | ')' | ' '))
        .collect();
    SUBSTANCE_FRACTION.is_match(&stripped)
}

/// The unit's dimension matches the LOINC property. mmol/mol is a substance fraction (SFr) only.
pub fn unit_fits(prop: &str, ucum: Option<&str>) -> bool {
    if prop == "Titr" {
        // a dilution has no unit or a dimensionless one; mmol/mol (including parenthesized
        // spellings like `(mmol/mol)`) cancels to no dimension too but is a substance fraction,
        // never a titre
        return ucum.is_none() || (u::dims_of(ucum) == Some(ZERO) && !is_substance_fraction(ucum.unwrap_or("")));
    }
    let Some(allowed) = property_dims(prop) else {
        return true;
    };
    let Some(dims) = u::dims_of(ucum) else {
        return false;
    };
    if !allowed.contains(&dims) {
        return false;
    }
    if dims == ZERO && matches!(prop, "SFr" | "MFr" | "NFr" | "VFr") {
        return (prop == "SFr") == is_substance_fraction(ucum.unwrap_or(""));
    }
    true
}

pub fn system_fits(system: &str, specimen: Option<&str>) -> bool {
    match specimen {
        None => true,
        Some(s) => systems(s).is_none_or(|set| set.contains(&system)),
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `re.sub(r"(?<![\w\[])([kmu]?)U(?![\w\]])", r"\1" + atom, ucum)` without look-around.
fn replace_printed_u(ucum: &str, atom: &str) -> String {
    let chars: Vec<char> = ucum.chars().collect();
    let behind_ok = |i: usize| i == 0 || !(is_word(chars[i - 1]) || chars[i - 1] == '[');
    let ahead_ok = |i: usize| i >= chars.len() || !(is_word(chars[i]) || chars[i] == ']');
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if behind_ok(i) {
            if matches!(c, 'k' | 'm' | 'u') && chars.get(i + 1) == Some(&'U') && ahead_ok(i + 2) {
                out.push(c);
                out.push_str(atom);
                i += 2;
                continue;
            }
            if c == 'U' && ahead_ok(i + 1) {
                out.push_str(atom);
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// How the code reads a printed U or IU. Units never convert between [IU] and U (that stays in
/// `units`); this only decides what a label meant, from the code's property:
///   * ACnc with an [arb'U] example (CA 125): U/mL is [arb'U]/mL;
///   * ACnc with an [IU] example (TSH, FSH): mU/L is m[IU]/L, as the German "mU/l" means;
///   * CCnc (enzymes): UI/L is U/L, the enzyme unit that was named the international unit.
pub fn unit_reading(ucum: Option<&str>, code: Option<&LoincCode>) -> Option<String> {
    let ucum = ucum?;
    let Some(code) = code.filter(|_| !ucum.is_empty()) else {
        return Some(ucum.to_string());
    };
    if code.property == "ACnc" && code.example_ucum.contains("[arb'U]") {
        return Some(replace_printed_u(ucum, "[arb'U]"));
    }
    if code.property == "ACnc" && code.example_ucum.contains("[IU]") {
        return Some(replace_printed_u(ucum, "[IU]"));
    }
    if code.property == "CCnc" {
        return Some(ucum.replace("[IU]", "U"));
    }
    Some(ucum.to_string())
}

const METHOD_WORDS: [(&str, &str); 2] = [
    (
        "calculated",
        r"calculad[oa]|calculated|calc\.?|berechnet|calcule|friedewald|nih|martin",
    ),
    ("direct", r"direct[oa]?|direkt|directe|homogeneo|homogeneous"),
];
/// A key at or above this is the printed name up to specimen and method words.
pub const EXACT: f64 = 0.95;

static METHOD_WORD_RES: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    METHOD_WORDS
        .iter()
        // The alternatives come from the constant marker table above.
        .map(|(m, p)| (*m, Regex::new(&format!(r"\b(?:{p})(?:\b|$)")).expect("static regex")))
        .collect()
});
re!(
    METHOD_RE,
    format!(
        r"\(?\b(?:{})(?:\b|$)\)?",
        METHOD_WORDS.iter().map(|(_, p)| *p).collect::<Vec<_>>().join("|")
    )
);
re!(SPACES, r"\s+");
re!(PARENS, r"[()]");
re!(PAREN_GROUP, r"\([^)]*\)");
re!(PAREN_INNER, r"\(([^)]*)\)");
re!(NOT_SLUG, r"[^a-z0-9]+");

pub fn method_from_name(folded: &str) -> Option<&'static str> {
    METHOD_WORD_RES
        .iter()
        .find(|(_, re)| re.is_match(folded))
        .map(|(m, _)| *m)
}

/// `_squash` strips with Python's `str.strip(" ,-()")`, which keeps other whitespace.
fn squash_exact(s: &str) -> String {
    let s = SPACES.replace_all(s, " ");
    strip_chars(&s, " ,-()").to_string()
}

/// The methods a group's LOINC codes tell apart (LDL: calculated, direct); empty for most groups.
pub fn group_methods(group: &str) -> HashSet<&'static str> {
    t::codes_by_group()
        .get(group)
        .map(|codes| {
            codes
                .iter()
                .filter(|c| !c.method.is_empty())
                .map(|c| c.method.as_str())
                .collect()
        })
        .unwrap_or_default()
}

/// (key, confidence, stripped method). The name as printed; then without specimen or method words
/// and with parentheses unwrapped (still exact); then, as partial matches that never auto-accept,
/// without a parenthesis or the parenthesis alone. A key with a method word stripped names that
/// method: it is exact only for a group whose codes have it (LDL direct), never for "Bilirubin,
/// direkt", where the word names another analyte.
pub fn name_keys(folded: &str) -> Vec<(String, f64, Option<&'static str>)> {
    let mut keys: Vec<(String, f64, Option<&'static str>)> = vec![(folded.to_string(), 1.0, None)];
    if let Some(npu) = NPU_NAME.captures(folded) {
        // a systematic name reads as its analyte, never above an exact match
        keys.extend(
            name_keys(npu[2].trim())
                .into_iter()
                .map(|(k, conf, method)| (k, conf.min(EXACT), method)),
        );
        let mut seen = HashSet::new();
        return keys.into_iter().filter(|(k, _, _)| seen.insert(k.clone())).collect();
    }
    let unwrapped = squash_exact(&PARENS.replace_all(folded, " "));
    keys.push((unwrapped.clone(), 0.98, None));
    let no_spec = squash_exact(&SPECIMEN_WORDS.replace_all(folded, " "));
    keys.push((no_spec.clone(), EXACT, None));
    for base in [&unwrapped, &no_spec] {
        let stripped = squash_exact(&METHOD_RE.replace_all(base, " "));
        let method = if &stripped != base {
            method_from_name(base)
        } else {
            None
        };
        keys.push((stripped, EXACT, method));
    }
    for (base, conf) in [(folded, 0.9), (no_spec.as_str(), 0.88)] {
        // partial: below EXACT
        let outside = PAREN_GROUP.replace_all(base, " ");
        let outside = SPACES.replace_all(&outside, " ");
        keys.push((strip_chars(&outside, " ,-").to_string(), conf, None));
        for inner in PAREN_INNER.captures_iter(base) {
            keys.push((inner[1].trim().to_string(), conf - 0.05, None));
        }
    }
    let mut seen = HashSet::new();
    keys.into_iter()
        .filter(|(k, _, _)| !k.is_empty() && seen.insert(k.clone()))
        .collect()
}

/// The household aliases for `key` that apply to this row. An alias saved with a unit or a specimen
/// applies only to rows on that scale and specimen; a row that does not say its unit or specimen
/// meets no such constraint. A name lookup (`Query::lookup`) states no measurement, so there a
/// constraint the lookup leaves unstated neither excludes the alias nor ranks it. The most specific
/// aliases win (one saved for the profile over a shared one, then more constraints met over fewer,
/// then the query's language or none over another language); when the winners name different
/// groups, nothing here can tell which is meant, so none applies and the row goes to review as any
/// unknown name does.
async fn user_aliases(
    conn: Option<&mut PgConnection>,
    q: &Query<'_>,
    key: &str,
    spec: Option<&str>,
) -> Result<Option<Vec<Alias>>> {
    let (Some(conn), Some(h)) = (conn, q.household_id) else {
        return Ok(Some(Vec::new()));
    };
    type Row = (String, String, String, String, Option<String>, Option<String>, bool);
    let rows: Vec<Row> = sqlx::query_as(
        "select alias, alias_group, coalesce(lang, '') as lang, coalesce(loinc, '') as loinc, unit, specimen, \
         profile_id is not null as own from analyte_alias \
         where alias_norm = $1 and (household_id = $2 or household_id is null) \
         and (profile_id is null or profile_id = $3) order by created_at",
    )
    .bind(key)
    .bind(h)
    .bind(q.profile_id)
    .fetch_all(conn)
    .await?;
    let fits_unit = |unit: &str| {
        let Some(want) = u::read_unit(Some(unit), u::UnitOrigin::DisplayUcum) else {
            return false;
        };
        q.unit_ucum.is_some_and(|have| u::same_ucum_scale(have, &want))
    };
    let fits_specimen =
        |specimen: &str| spec.is_some_and(|have| specimen_code(Some(specimen)).as_deref() == Some(have));
    // Some(1) a constraint the row meets, Some(0) none saved or one a lookup leaves unstated, None unmet
    let met =
        |saved: Option<&str>, stated: bool, fits: &dyn Fn(&str) -> bool| match saved.filter(|c| !c.trim().is_empty()) {
            None => Some(0),
            Some(_) if q.lookup && !stated => Some(0),
            Some(c) => fits(c).then_some(1),
        };
    let applicable: Vec<((bool, usize, bool), Row)> = rows
        .into_iter()
        .filter_map(|r| {
            let constraints = met(r.4.as_deref(), q.unit_ucum.is_some(), &fits_unit)?
                + met(r.5.as_deref(), spec.is_some(), &fits_specimen)?;
            let lang = r.2.is_empty() || r.2 == q.lang;
            Some(((r.6, constraints, lang), r))
        })
        .collect();
    let Some(best) = applicable.iter().map(|(rank, _)| *rank).max() else {
        return Ok(Some(Vec::new()));
    };
    let winners: Vec<Row> = applicable
        .into_iter()
        .filter(|(rank, _)| *rank == best)
        .map(|(_, r)| r)
        .collect();
    if winners.iter().any(|r| r.1 != winners[0].1) {
        return Ok(None); // a tie must not fall back to a curated alias or a partial name
    }
    let codes = t::loinc_codes();
    Ok(Some(
        winners
            .into_iter()
            .map(|(alias, alias_group, lang, loinc, ..)| Alias {
                method: codes.get(&loinc).map(|c| c.method.clone()).unwrap_or_default(),
                alias,
                alias_group,
                lang,
                source: "user".into(),
                loinc,
            })
            .collect(),
    ))
}

pub fn twin(group: &str, specimen: Option<&str>, dims: Option<Dims>, text_result: bool) -> String {
    let twins = t::specimen_twins();
    let mut group = group.to_string();
    if let Some(s) = specimen.filter(|s| !s.is_empty())
        && let Some(tw) = twins.get(&(group.clone(), s.to_string()))
    {
        group = tw.clone();
    }
    if text_result && let Some(tw) = twins.get(&(group.clone(), "text".to_string())) {
        group = tw.clone();
    }
    if let Some(dims) = dims {
        let twin = if let Some(stem) = group.strip_suffix("_abs")
            && dims == ZERO
        {
            format!("{stem}_pct")
        } else if let Some(stem) = group.strip_suffix("_pct")
            && dims == u::D_NUM_CONC
        {
            format!("{stem}_abs")
        } else {
            group.clone()
        };
        if t::groups().contains_key(&twin) {
            group = twin;
        }
    }
    group
}

/// The unit as the code reads it: unitless groups need none, CA 125 reads U as [arb'U]. `unread`
/// says the unit cell holds text we cannot read (`units::read_unit_cell`): that is not an empty cell,
/// so a unitless group does not take its canonical unit from it (issue 383).
pub fn effective_unit(group: &str, unit_ucum: Option<&str>, unread: bool, code: Option<&LoincCode>) -> Option<String> {
    match unit_ucum {
        None if unread => None,
        None => t::groups()
            .get(group)
            .filter(|g| UNITLESS_CANONICAL.contains(&g.canonical.as_str()))
            .map(|g| g.canonical.clone()),
        Some(_) => unit_reading(unit_ucum, code),
    }
}

/// The best LOINC code of a group for this unit, specimen and method -> (code, unit_ok, specimen_ok).
pub fn pick_code(
    group: &str,
    unit_ucum: Option<&str>,
    unread: bool,
    specimen: Option<&str>,
    method: Option<&str>,
    text_result: bool,
) -> (Option<&'static LoincCode>, bool, bool) {
    let Some(codes) = t::codes_by_group().get(group).filter(|c| !c.is_empty()) else {
        return (None, false, false);
    };
    let score = |c: &LoincCode| {
        let ok_unit = if text_result {
            // Negativo, trazas: the presence code, never the quantitative one
            matches!(c.scale.as_str(), "Ord" | "Nom")
        } else if matches!(c.scale.as_str(), "Qn" | "SemiQn") {
            unit_fits(
                &c.property,
                effective_unit(group, unit_ucum, unread, Some(c)).as_deref(),
            )
        } else {
            unit_ucum.is_none()
        };
        (
            ok_unit,
            system_fits(&c.system, specimen),
            matches!(c.status.as_str(), "ACTIVE" | "TRIAL"),
            match method.filter(|m| !m.is_empty()) {
                Some(m) => c.method == m,
                None => c.method.is_empty(),
            },
            c.method.is_empty(),
        )
    };
    // max keeps the first of equals: file order breaks ties
    let mut best = &codes[0];
    let mut best_score = score(best);
    for c in &codes[1..] {
        let s = score(c);
        if s > best_score {
            best = c;
            best_score = s;
        }
    }
    (Some(best), best_score.0, best_score.1)
}

/// Python's `round(x, 3)` for a float: the correctly rounded decimal, ties to even.
pub fn round3(x: f64) -> f64 {
    format!("{x:.3}").parse().unwrap_or(x)
}

pub struct Query<'a> {
    pub lang: &'a str,
    pub unit_ucum: Option<&'a str>,
    /// The unit cell holds text we cannot read: see `effective_unit`.
    pub unit_unread: bool,
    pub specimen: Option<&'a str>,
    pub method: Option<&'a str>,
    /// The method a note in the unit column names (`mg/dL (calc)`): the last choice, after the
    /// source's method, the alias's own method and a method word in the name.
    pub unit_method: Option<&'a str>,
    pub household_id: Option<Uuid>,
    /// Adds the aliases saved for this profile only.
    pub profile_id: Option<Uuid>,
    pub text_result: bool,
    /// A name lookup (search, trend code), not a measured row: see `user_aliases`.
    pub lookup: bool,
}

/// Every candidate, best first; (candidates, refused, folded_name).
pub async fn resolve(
    mut conn: Option<&mut PgConnection>,
    printed_name: &str,
    q: &Query<'_>,
) -> Result<(Vec<Candidate>, bool, String)> {
    let folded = fold(printed_name);
    if t::panels().contains(&folded) {
        return Ok((Vec::new(), true, folded));
    }
    let spec = specimen_code(q.specimen).or_else(|| specimen_from_name(&folded).map(String::from));
    let spec = spec.as_deref();
    let dims = u::dims_of(q.unit_ucum);
    let named_method = method_from_name(&folded);
    let mut found: IndexMap<String, Candidate> = IndexMap::new();
    for (key, name_conf, stripped) in name_keys(&folded) {
        let Some(mut rows) = user_aliases(conn.as_deref_mut(), q, &key, spec).await? else {
            return Ok((Vec::new(), false, folded));
        };
        rows.extend(t::aliases().get(&key).cloned().unwrap_or_default());
        for a in &rows {
            let group = twin(&a.alias_group, spec, dims, q.text_result);
            let valid = group_methods(&group);
            let m = [q.method, Some(a.method.as_str()), named_method, q.unit_method]
                .into_iter()
                .flatten()
                .find(|x| !x.is_empty() && valid.contains(x));
            let (code, unit_ok, spec_ok) = pick_code(&group, q.unit_ucum, q.unit_unread, spec, m, q.text_result);
            let mut conf = name_conf
                * (if a.lang == q.lang || a.lang.is_empty() {
                    1.0
                } else {
                    0.9
                })
                * (if a.source == "user" { 1.0 } else { 0.99 });
            conf *= if unit_ok { 1.0 } else { 0.5 };
            conf *= if spec_ok { 1.0 } else { 0.7 };
            let method = m
                .map(String::from)
                .or_else(|| code.map(|c| c.method.clone()))
                .filter(|s| !s.is_empty());
            let cand = Candidate {
                alias_group: group.clone(),
                loinc: code.map(|c| c.code.clone()),
                property: code.map(|c| c.property.clone()),
                method,
                confidence: round3(conf),
                matched: a.alias.clone(),
                unit_ok,
                specimen_ok: spec_ok,
                partial: name_conf < EXACT || stripped.is_some_and(|s| !valid.contains(s)),
            };
            match found.get(&group) {
                Some(old) if old.confidence >= cand.confidence => {}
                _ => {
                    found.insert(group, cand);
                }
            }
        }
        if !found.is_empty() && name_conf >= EXACT && found.values().any(|c| c.unit_ok && c.specimen_ok && !c.partial) {
            break;
        }
    }
    let groups: Vec<String> = found.keys().cloned().collect();
    for group in groups {
        let Some(cand) = found.get(&group).filter(|c| c.partial).cloned() else {
            continue;
        };
        if glossed(conn.as_deref_mut(), q, &folded, &group, spec, dims).await? {
            found.insert(
                group,
                Candidate {
                    partial: false,
                    confidence: round3(cand.confidence / 0.9 * EXACT),
                    ..cand
                },
            );
        }
    }
    let mut cands: Vec<Candidate> = found.into_values().collect();
    // stable, like Python's sorted(key=-confidence)
    cands.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok((cands, false, folded))
}

/// "GPT (ALT)": the name and its parenthesis are each a name of the same group, so the whole name
/// is that group, not a partial match.
async fn glossed(
    mut conn: Option<&mut PgConnection>,
    q: &Query<'_>,
    folded: &str,
    group: &str,
    spec: Option<&str>,
    dims: Option<Dims>,
) -> Result<bool> {
    let text_result = q.text_result;
    let outside = squash_exact(&PAREN_GROUP.replace_all(folded, " "));
    let mut parts: Vec<String> = vec![outside];
    parts.extend(PAREN_INNER.captures_iter(folded).map(|c| c[1].to_string()));
    let parts: Vec<String> = parts
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 2 {
        return Ok(false);
    }
    for part in &parts {
        let Some(mut rows) = user_aliases(conn.as_deref_mut(), q, part, spec).await? else {
            return Ok(false);
        };
        rows.extend(t::aliases().get(part).cloned().unwrap_or_default());
        if !rows
            .iter()
            .any(|a| twin(&a.alias_group, spec, dims, text_result) == group)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn unmapped_group(folded: &str, provider: Option<&str>) -> String {
    let mut slug = strip_chars(&NOT_SLUG.replace_all(folded, "_"), "_").to_string();
    if slug.is_empty() {
        slug = "unnamed".into();
    }
    if let Some(p) = provider.filter(|p| !p.is_empty()) {
        let folded_p = fold(p);
        let ps = NOT_SLUG.replace_all(&folded_p, "_");
        let ps = strip_chars(&ps, "_");
        slug.push('@');
        slug.push_str(if ps.is_empty() { "provider" } else { ps });
    }
    slug.chars().take(120).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_u_is_replaced_like_the_python_regex() {
        assert_eq!(replace_printed_u("mU/L", "[IU]"), "m[IU]/L");
        assert_eq!(replace_printed_u("U/mL", "[arb'U]"), "[arb'U]/mL");
        assert_eq!(replace_printed_u("m[IU]/L", "[IU]"), "m[IU]/L");
        assert_eq!(replace_printed_u("kU/L", "[IU]"), "k[IU]/L");
        assert_eq!(replace_printed_u("xmU/L", "[IU]"), "xmU/L");
    }

    #[test]
    fn a_titre_takes_no_unit_or_a_dimensionless_one_but_never_a_substance_fraction() {
        assert!(unit_fits("Titr", None));
        assert!(unit_fits("Titr", Some("1")));
        assert!(!unit_fits("Titr", Some("mmol/mol")));
        assert!(!unit_fits("Titr", Some("(mmol/mol)")));
        assert!(!unit_fits("Titr", Some("mmol/(mol)")));
        assert!(!unit_fits("Titr", Some("(mmol)/(mol)")));
        assert!(unit_fits("SFr", Some("mmol/(mol)")));
        assert!(!unit_fits("Titr", Some("mol/mol")));
        assert!(!unit_fits("Titr", Some("mg/dL")));
    }

    #[test]
    fn is_substance_fraction_strips_ucum_annotations() {
        assert!(is_substance_fraction("mmol/mol{ratio}"));
        assert!(is_substance_fraction("mmol/mol{Hb}"));
        assert!(!is_substance_fraction("1"));
        assert!(!is_substance_fraction("{ratio}"));
    }

    #[test]
    fn round3_is_pythons_round() {
        assert_eq!(round3(0.8500000000000001), 0.85);
        assert_eq!(round3(0.9 * 0.99), 0.891);
        assert_eq!(round3(0.0005), 0.001);
        assert_eq!(round3(0.0625), 0.062); // an exact tie goes to even, as in Python
        assert_eq!(round3(0.1875), 0.188);
    }
}
