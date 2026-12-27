//! FHIR R4 resource -> internal rows (`ingest/fhir/mapping.py`, architecture.md 9). Pure functions,
//! no database.
//!
//! Codes arrive as received; the received JSON is kept in `fhir`. Each mapper returns a `Mapped`
//! (rows plus the structural checks that decide auto-accept). A resource type with no projection is
//! stored and listed in review as "stored, not projected" by the importer.

use std::collections::{BTreeSet, HashSet};

use chrono::{DateTime, FixedOffset, NaiveDate};
use ownhealth_core::acceptance::Check;
use ownhealth_core::family::{self, FamilyCondition, MemberIn};
use ownhealth_core::fhir::{loinc_of, visit_status_of};
use ownhealth_core::observations::EffectiveTiming;
use ownhealth_core::pyjson::py_decimal_str;
use ownhealth_core::records::{
    AllergyIn, Common, ConditionIn, ImmunizationIn, MedCode, MedSchedule, MedicationIn, ProcedureIn, RecordIn, VisitIn,
    WEEKDAYS,
};
use ownhealth_normalize as normalize;
use ownhealth_normalize::units::{is_absent_unit, received_code};
use rust_decimal::Decimal;
use serde_json::{Map, Value};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

use crate::py::{self, get_truthy, list, truthy};

pub const LOINC: &str = "http://loinc.org";
pub const UCUM: &str = "http://unitsofmeasure.org";
pub(crate) const SNOMED: &str = "http://snomed.info/sct";
const RXNORM: &str = "http://www.nlm.nih.gov/research/umls/rxnorm";

/// `core.fhir.CODE_SYSTEMS`, read backwards: URL -> our short name.
const SYSTEM_NAMES: [(&str, &str); 6] = [
    ("http://loinc.org", "loinc"),
    ("http://snomed.info/sct", "snomed"),
    ("http://hl7.org/fhir/sid/icd-10", "icd10"),
    ("http://www.nlm.nih.gov/research/umls/rxnorm", "rxnorm"),
    ("http://hl7.org/fhir/sid/cvx", "cvx"),
    ("http://www.whocc.no/atc", "atc"),
];

/// The IPS code system whose codes say a section has nothing to show ("no information about
/// allergies", "no known problems"): such an entry is a statement about the list, never a row.
pub const ABSENT_UNKNOWN: &str = "http://hl7.org/fhir/uv/ips/CodeSystem/absent-unknown-uv-ips";

fn absent(cc: Option<&Value>) -> bool {
    list(cc, "coding")
        .iter()
        .any(|c| c.get("system").and_then(Value::as_str) == Some(ABSENT_UNKNOWN))
}

/// Resources that give context to others and are kept in the bundle blob only.
pub const SUPPORTING: [&str; 7] = [
    "Patient",
    "Composition",
    "Medication",
    "Organization",
    "Practitioner",
    "PractitionerRole",
    "Device",
];

/// The sensitivity labels among `labels`, one per code in first-seen order, each as a short
/// v3-ActCode coding: what a labelled Bundle hands to each of its entries. Only the code is read
/// (and it is one of the few `security_tag` knows), so whatever else a label carries stays in the
/// stored Bundle and the copy per entry stays small.
pub fn sensitive_labels(labels: &[Value]) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    labels
        .iter()
        .filter_map(|l| l.get("code").and_then(Value::as_str))
        .filter(|c| security_tag(c).is_some() && seen.insert(c.to_string()))
        .map(|c| serde_json::json!({"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": c}))
        .collect()
}

/// v3-ActCode confidentiality / sensitivity labels -> our sensitivity tags.
fn security_tag(code: &str) -> Option<&'static str> {
    Some(match code {
        "PSY" | "PSYTHPN" | "MH" | "SUD" | "ETH" => "mental_health",
        // SDV is sexual assault, abuse or domestic violence: the closest bucket is sexual_health
        "SEX" | "STD" | "HIV" | "SDV" => "sexual_health",
        _ => return None,
    })
}

/// Our observation category for a FHIR category code (`social-history` is a survey, `imaging` and
/// `procedure` are exams); None for a code we do not read. An Observation with none is a lab value.
pub fn category_of(code: &str) -> Option<&'static str> {
    Some(match code {
        "laboratory" => "laboratory",
        "vital-signs" => "vital-signs",
        "activity" => "activity",
        "survey" | "social-history" => "survey",
        "exam" | "imaging" | "procedure" => "exam",
        _ => return None,
    })
}

const INTERP: [&str; 6] = ["L", "N", "H", "LL", "HH", "A"];

/// One observation row before normalization. `suffix` tells components apart in import_ref.
#[derive(Debug, Clone, PartialEq)]
pub struct ObsRow {
    pub suffix: String,
    pub category: String,
    pub printed_name: String,
    pub printed_value: String,
    pub printed_unit: Option<String>,
    pub printed_ref_range: Option<String>,
    pub value_num: Option<Decimal>,
    pub value_cmp: Option<String>,
    pub value_text: Option<String>,
    pub value_code: Option<String>,
    pub ref_low: Option<Decimal>,
    pub ref_high: Option<Decimal>,
    /// The unit sent with `ref_low` and `ref_high`, when the source sent one.
    pub ref_unit: Option<String>,
    /// Every normal reference range the source sent, in order, with what it applies to. The first
    /// one fills `printed_ref_range`, `ref_low`, `ref_high` and `ref_unit`; when there are several, or
    /// one is for a sex or an age, the importer picks the one that applies ([`SentRange`]).
    pub ref_ranges: Vec<SentRange>,
    pub loinc: Option<String>,
    pub unit_ucum: Option<String>,
    pub interpretation: Option<String>,
    pub effective_at: Option<DateTime<FixedOffset>>,
    /// How the source dated the row ([`parse_timing`]): it is judged and stored with this.
    pub timing: Option<EffectiveTiming>,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Mapped {
    Observations(Vec<ObsRow>),
    Record {
        record: Box<RecordIn>,
        checks: Vec<Check>,
    },
    /// A relative of the profile (FamilyMemberHistory, v0.3).
    Family {
        member: Box<MemberIn>,
        checks: Vec<Check>,
    },
    /// A health log record (a dose taken or skipped, ...): the kind and its fields, checked.
    Log {
        spec: &'static ownhealth_core::health_log::KindSpec,
        fields: Map<String, Value>,
        labels: Vec<String>,
    },
    /// entered-in-error, not-done ...: counted, never projected.
    Skip(String),
    /// Project nothing; queue as stored-not-projected with this note.
    Unmapped(String),
}

/// A health log resource: its kind's fields, checked against the kind, and its labels (the
/// standard security codes and OwnHealth's own).
pub fn health_log(r: &Value, medication: Option<&Value>) -> Option<Mapped> {
    use ownhealth_core::health_log as log;
    let rtype = r["resourceType"].as_str()?;
    let spec = log::kind_for_fhir(r)?;
    if not_current(r) {
        return Some(skip("lifecycle_not_current"));
    }
    let mut fields = match (spec.from_fhir)(r) {
        Ok(fields) => fields,
        Err(why) if why == "entered in error" => return Some(skip("entered-in-error")),
        Err(why) => return Some(unmapped(format!("{rtype}: {why}"))),
    };
    let mut labels = sensitivity(r);
    if spec == log::kinds::DOSE_EVENT
        && let Some(med) = medication.filter(|m| m["resourceType"] == "Medication")
    {
        if let Some(name) = log::kinds::concept_text(&med["code"]) {
            fields.insert("medicine".into(), Value::String(name));
        }
        labels.extend(sensitivity(med));
        labels.sort();
        labels.dedup();
    }
    let fields = match log::normalize(spec, &fields, None) {
        Ok(fields) => fields,
        Err(e) => return Some(unmapped(format!("{rtype}: {e}"))),
    };
    Some(Mapped::Log { spec, fields, labels })
}

fn skip(reason: &str) -> Mapped {
    Mapped::Skip(reason.into())
}

fn unmapped(note: impl Into<String>) -> Mapped {
    Mapped::Unmapped(note.into())
}

// --------------------------------------------------------------- primitives ----

/// Format plus the LOINC mod-10 check digit, so a typo or a shifted column is caught.
pub fn loinc_valid(code: Option<&str>) -> bool {
    let Some(code) = code else { return false };
    let Some((body, check)) = code.split_once('-') else {
        return false;
    };
    if body.is_empty() || body.len() > 7 || check.len() != 1 {
        return false;
    }
    if !body.bytes().chain(check.bytes()).all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut total = 0u32;
    for (i, ch) in body.bytes().rev().enumerate() {
        let mut d = u32::from(ch - b'0');
        if i % 2 == 0 {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        total += d;
    }
    (10 - total % 10) % 10 == u32::from(check.as_bytes()[0] - b'0')
}

fn text_of(v: &Value) -> String {
    py::py_str(Some(v))
}

pub fn concept_text(cc: Option<&Value>) -> Option<String> {
    let cc = cc.filter(|c| truthy(Some(c)))?;
    if let Some(t) = get_truthy(Some(cc), "text") {
        return Some(text_of(t));
    }
    let codings = list(Some(cc), "coding");
    for key in ["display", "code"] {
        if let Some(v) = codings.iter().find_map(|c| get_truthy(Some(c), key)) {
            return Some(text_of(v));
        }
    }
    None
}

/// (short code system name or URL, code) of the preferred system, else the first coding.
pub fn first_coding(cc: Option<&Value>, prefer: Option<&str>) -> (Option<String>, Option<String>) {
    let mut codings: Vec<&Value> = list(cc, "coding").iter().filter(|c| truthy(c.get("code"))).collect();
    if let Some(p) = prefer {
        codings.sort_by_key(|c| c.get("system").and_then(Value::as_str) != Some(p));
    }
    let Some(c) = codings.first() else {
        return (None, None);
    };
    let system = c.get("system").filter(|s| !s.is_null()).map(text_of);
    let system = system.map(|s| {
        SYSTEM_NAMES
            .iter()
            .find(|(url, _)| *url == s)
            .map_or(s.clone(), |(_, name)| (*name).to_string())
    });
    (system, c.get("code").map(text_of))
}

pub use ownhealth_core::fhir::time::{parse_datetime, parse_timing};

pub fn parse_date(v: Option<&Value>) -> Option<NaiveDate> {
    parse_datetime(v).map(|d| d.date_naive())
}

/// Sensitive questions and assessments that can arrive as unlabelled Social History.
fn social_history_sensitivity(code: &str) -> Option<&'static str> {
    Some(match code {
        // Sexual orientation and activity history (including the FPAR questions).
        "64728-9" | "76690-7" | "83314-5" | "83315-2" | "83316-0" | "86646-7" | "86647-5" | "86648-3" => {
            "sexual_health"
        }
        // Pregnancy status, intent, dates and contraception.
        "8665-2" | "11449-6" | "11778-8" | "82810-3" | "86642-6" | "86645-9" | "86649-1" | "86650-9" => "reproductive",
        // PHQ-2, PHQ-9 and GAD-7 panels and scores.
        "44249-1" | "44261-6" | "55757-9" | "55758-7" | "69737-5" | "70274-6" => "mental_health",
        _ => return None,
    })
}

/// The same concepts by SNOMED CT code, as a Social History question or as its coded answer.
fn social_history_snomed_sensitivity(code: &str) -> Option<&'static str> {
    Some(match code {
        // Sexual orientation: the observable and the US Core answers.
        "66621004" | "20430005" | "38628009" | "42035005" | "765288000" => "sexual_health",
        // 285058000 "Finding relating to sexual activity" and every concept under it (30 codes, SNOMED
        // CT International, expanded on tx.fhir.org): an answer matches by exact code only.
        "285058000" | "14286004" | "86785008" | "162171002" | "162172009" | "162173004" | "162174005" | "162175006"
        | "162176007" | "225518001" | "228452000" | "228453005" | "228460004" | "228461000" | "267068004"
        | "365950003" | "365951004" | "414254005" | "472951008" | "472952001" | "472986005" | "472987001"
        | "472988006" | "472998000" | "472999008" | "473000009" | "473022002" | "714093000" | "714095007"
        | "714096008" => "sexual_health",
        // Pregnancy (the observable and the US Core pregnancy status answers).
        "364320009" | "77386006" | "60001007" | "102874004" => "reproductive",
        _ => return None,
    })
}

/// Word stems that name a sensitive concept in a Social History question or answer, in English and
/// Spanish. They cover a local code or a free-text answer that no code list can know ("Sexual
/// activity: active, two partners"). A stem matches anywhere in a word ("bisexual", "nonpregnant"),
/// so a longer word fails closed. "Sex" alone (sex assigned at birth) is not one.
const SOCIAL_HISTORY_WORDS: [(&str, &str); 5] = [
    ("sexual", "sexual_health"),
    ("pregnan", "reproductive"),
    ("embaraz", "reproductive"),
    ("contracep", "reproductive"),
    ("anticoncep", "reproductive"),
];

/// The [`SOCIAL_HISTORY_WORDS`] tags of the words of `text`.
fn social_history_words_sensitivity(text: &str) -> Vec<&'static str> {
    let mut tags = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        let word = word.to_lowercase();
        tags.extend(
            SOCIAL_HISTORY_WORDS
                .iter()
                .filter(|(stem, _)| word.contains(stem))
                .map(|(_, tag)| *tag),
        );
    }
    tags
}

/// Whether a FHIR resource as received is sensitive: a category label of its own ([`sensitivity`]),
/// or the generic restriction OwnHealth's export writes for a relative that is sensitive through its
/// files ([`family::restricted`]). The one rule for a raw resource: the file's `sensitive` count, a
/// held resource in the review list and a C-CDA file's count all read it (#328 review round 4). A
/// code under our tag system that this release does not know fails closed: it counts as sensitive.
pub fn is_sensitive(resource: &Value) -> bool {
    // gate: labels, the one place a raw resource's labels join the restriction
    !sensitivity(resource).is_empty()
        || family::restricted(resource)
        || !ownhealth_core::fhir::local::exported_sensitivity(resource).1.is_empty()
}

/// A resource's sensitivity tags. Our own export carries the exact tags beside the HL7 labels: keep
/// the exact tags, and add any HL7 label they do not cover (we export reproductive as SEX, so SEX is
/// covered by it). Any other source gives the HL7 labels and, for Social History, what it asks.
pub fn sensitivity(resource: &Value) -> Vec<String> {
    let (exact, _) = ownhealth_core::fhir::local::exported_sensitivity(resource);
    let has_reproductive = exact.iter().any(|t| t == "reproductive");
    let mut tags: BTreeSet<&str> = list(resource.get("meta"), "security")
        .iter()
        .filter_map(|s| s.get("code").and_then(Value::as_str))
        .filter(|code| !(has_reproductive && *code == "SEX"))
        .filter_map(security_tag)
        .collect();
    tags.extend(exact.iter().map(String::as_str));
    if resource["resourceType"] == "Observation"
        && list(Some(resource), "category").iter().any(|category| {
            list(Some(category), "coding")
                .iter()
                .any(|coding| coding["code"] == "social-history")
        })
    {
        for observation in std::iter::once(resource).chain(list(Some(resource), "component")) {
            // the question by its LOINC or SNOMED CT code, then a SNOMED CT coded answer: an
            // "ASSERTION" question says nothing, its answer does
            let question = list(observation.get("code"), "coding").iter().filter_map(|coding| {
                let code = coding["code"].as_str()?;
                if coding["system"] == LOINC {
                    social_history_sensitivity(code)
                } else if coding["system"] == SNOMED {
                    social_history_snomed_sensitivity(code)
                } else {
                    None
                }
            });
            let answer = list(observation.get("valueCodeableConcept"), "coding")
                .iter()
                .filter(|coding| coding["system"] == SNOMED)
                .filter_map(|coding| coding["code"].as_str().and_then(social_history_snomed_sensitivity));
            tags.extend(question.chain(answer).collect::<Vec<_>>());
            // then the words of both, for a local code or an answer in words
            let concept_words = |cc: Option<&Value>| {
                std::iter::once(cc.and_then(|c| c.get("text")))
                    .chain(list(cc, "coding").iter().map(|coding| coding.get("display")))
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect::<Vec<_>>()
            };
            let words = concept_words(observation.get("code"))
                .into_iter()
                .chain(concept_words(observation.get("valueCodeableConcept")))
                .chain(observation.get("valueString").and_then(Value::as_str).map(String::from));
            for text in words {
                tags.extend(social_history_words_sensitivity(&text));
            }
        }
    }
    // Held or unprojectable health log entries still protect the original file.
    let mut labels: BTreeSet<String> = tags.into_iter().map(String::from).collect();
    if let Some(spec) = ownhealth_core::health_log::kind_for_fhir(resource) {
        labels.extend(ownhealth_core::health_log::fhir_labels(resource));
        labels.extend(spec.forced_labels.iter().map(|s| (*s).to_string()));
    }
    labels.into_iter().collect()
}

pub fn status_code(cc: Option<&Value>, default: &str) -> String {
    list(cc, "coding")
        .iter()
        .find_map(|c| get_truthy(Some(c), "code"))
        .map_or_else(|| default.to_string(), text_of)
}

/// NFKD, ASCII only, lower case, split on anything not a letter or digit, tokens longer than one.
pub fn name_tokens(s: &str) -> BTreeSet<String> {
    let ascii: String = s.nfkd().filter(char::is_ascii).collect::<String>().to_lowercase();
    ascii
        .split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .filter(|t| t.len() >= 2)
        .map(String::from)
        .collect()
}

fn patient_names(
    patient: &Value,
    tokenize: fn(&str) -> BTreeSet<String>,
) -> impl Iterator<Item = BTreeSet<String>> + '_ {
    list(Some(patient), "name").iter().map(move |name| {
        let mut parts: Vec<String> = list(Some(name), "given").iter().map(text_of).collect();
        for key in ["family", "text"] {
            parts.push(get_truthy(Some(name), key).map(text_of).unwrap_or_default());
        }
        tokenize(&parts.join(" "))
    })
}

/// Keep Unicode letters and initials. Strip combining accents in the common diacritics block,
/// and keep marks from other blocks, which can carry letters' vowel sounds or other distinctions.
fn smart_name_tokens(s: &str) -> BTreeSet<String> {
    let name = s
        .nfd()
        .filter(|c| !matches!(c, '\u{0300}'..='\u{036f}'))
        .collect::<String>()
        .to_lowercase();
    if !name.chars().any(|c| c.is_alphabetic() && !is_combining_mark(c)) {
        return BTreeSet::new();
    }
    name.split(|c: char| !c.is_alphanumeric() && !is_combining_mark(c))
        .filter(|t| t.chars().any(|c| c.is_alphanumeric() && !is_combining_mark(c)))
        .map(String::from)
        .collect()
}

/// The tokens of one HumanName for SMART verification: its given and family parts when it has any,
/// else its `text`, which renders the whole name and never adds parts to a structured one.
fn smart_human_name(name: &Value) -> BTreeSet<String> {
    let mut parts: Vec<String> = list(Some(name), "given").iter().map(text_of).collect();
    parts.extend(get_truthy(Some(name), "family").map(text_of));
    if parts.iter().any(|part| !part.trim().is_empty()) {
        return smart_name_tokens(&parts.join(" "));
    }
    smart_name_tokens(&get_truthy(Some(name), "text").map(text_of).unwrap_or_default())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PatientIdentity {
    Verified,
    Mismatch,
    Unverified,
}

/// Identity proof for an automatic SMART pull. A single HumanName must cover the profile's name,
/// and the birth date must be precise to the day.
pub(crate) fn smart_patient_identity(
    patient: &Value,
    display_name: &str,
    birth_date: Option<NaiveDate>,
) -> PatientIdentity {
    use PatientIdentity::{Mismatch, Unverified, Verified};

    let Some(birth_date) = birth_date else {
        return Unverified;
    };
    if patient["birthDate"] != birth_date.to_string() {
        return Mismatch;
    }
    let want = smart_name_tokens(display_name);
    if want.is_empty() {
        return Unverified;
    }
    let mut contradicts = false;
    for name in list(Some(patient), "name").iter().map(smart_human_name) {
        if want.is_subset(&name) {
            return Verified;
        }
        contradicts |= !name.is_subset(&want);
    }
    if contradicts { Mismatch } else { Unverified }
}

/// Identity of a bundle against the profile it is imported into: matched | hinted | mismatch | missing.
///
/// Matched needs both the name and the birth date. A different birth date is a mismatch even when
/// the name agrees; one of the two alone is only a hint.
pub fn match_patient(patient: Option<&Value>, display_name: &str, birth_date: Option<NaiveDate>) -> &'static str {
    let Some(patient) = patient else {
        return "missing";
    };
    let tokens: BTreeSet<String> = patient_names(patient, name_tokens).flatten().collect();
    let want = name_tokens(display_name);
    let name_ok = !tokens.is_empty() && !want.is_empty() && (want.is_subset(&tokens) || tokens.is_subset(&want));
    let pdob = parse_date(patient.get("birthDate"));
    if let (Some(p), Some(b)) = (pdob, birth_date)
        && p != b
    {
        return "mismatch";
    }
    let dob_ok = pdob.is_some() && pdob == birth_date;
    match (name_ok, dob_ok) {
        (true, true) => "matched",
        (true, false) | (false, true) => "hinted",
        _ if !tokens.is_empty() => "mismatch",
        _ => "missing",
    }
}

// ------------------------------------------------------------- observations ----

#[derive(Default)]
struct ValueFields {
    printed_value: String,
    printed_unit: Option<String>,
    value_num: Option<Decimal>,
    value_cmp: Option<String>,
    value_text: Option<String>,
    value_code: Option<String>,
    unit_ucum: Option<String>,
    checks: Vec<Check>,
}

/// A Quantity's number as sent, with its comparator, and the unit shown beside it. None without a
/// value that [`value`] reads as a number.
fn quantity_text(q: Option<&Value>) -> Option<(String, Option<String>)> {
    let number = q?.get("value").filter(|v| py::dec(Some(v)).is_some())?;
    let comparator = get_truthy(q, "comparator").map(text_of).unwrap_or_default();
    let unit = get_truthy(q, "unit")
        .or_else(|| get_truthy(q, "code"))
        .map(text_of)
        .filter(|u| u != "1" && !is_absent_unit(Some(u)));
    Some((format!("{comparator}{}", py::num_text(Some(number))), unit))
}

/// A number with its unit, or `?` for an end the source did not send.
fn end_text(end: Option<(String, Option<String>)>) -> String {
    match end {
        Some((number, Some(unit))) => format!("{number} {unit}"),
        Some((number, None)) => number,
        None => "?".into(),
    }
}

/// A Ratio as text: `1:160`, or `30 mg : 1 g` when an end has a unit. None without a number.
fn ratio_text(ratio: &Value) -> Option<String> {
    let ends = ["numerator", "denominator"].map(|end| quantity_text(ratio.get(end)));
    if ends.iter().all(Option::is_none) {
        return None;
    }
    let units = ends.iter().flatten().any(|(_, unit)| unit.is_some());
    Some(ends.map(end_text).join(if units { " : " } else { ":" }))
}

/// A Range as text: `5 - 10 mg/L`, with each end's own unit when they differ. FHIR reads a missing
/// end as not known, so it stays `?` and never becomes a limit. None without a number.
fn range_text(range: &Value) -> Option<String> {
    match (quantity_text(range.get("low")), quantity_text(range.get("high"))) {
        (None, None) => None,
        (Some((low, low_unit)), Some((high, unit))) if low_unit == unit => {
            Some(format!("{low} - {}", end_text(Some((high, unit)))))
        }
        (low, high) => Some(format!("{} - {}", end_text(low), end_text(high))),
    }
}

/// Value fields of an Observation or one of its components; None when there is no value it reads.
fn value(src: &Value) -> Option<ValueFields> {
    if let Some(q) = src.get("valueQuantity").filter(|q| !q.is_null())
        && q.get("value").is_some_and(|v| !v.is_null())
    {
        let code = (q.get("system").and_then(Value::as_str) == Some(UCUM))
            .then(|| q.get("code").filter(|c| !c.is_null()).map(text_of))
            .flatten()
            // a placeholder (`-`, `--`, `.`) is no code (issue 431)
            .filter(|c| !is_absent_unit(Some(c)));
        // The received code is evidence. A valid UCUM code keeps its meaning (`uS`, `m/uL`), with
        // the litre spelled `L` (`mg/dl` is `mg/dL`); only a code UCUM rejects is read as a printed
        // unit, so `bil/L` is stored as `10*9/L`, never as sent.
        let ucum = code.map(|c| received_code(&c));
        let mut checks = Vec::new();
        if ucum.is_none() {
            checks.push(Check {
                detail: Some("no UCUM code".into()),
                ..Check::fail("ucum_unit", "unit_unconvertible")
            });
        }
        let comparator = get_truthy(Some(q), "comparator").map(text_of);
        return Some(ValueFields {
            printed_value: format!(
                "{}{}",
                comparator.clone().unwrap_or_default(),
                py::num_text(q.get("value"))
            ),
            printed_unit: get_truthy(Some(q), "unit")
                .or_else(|| get_truthy(Some(q), "code"))
                .map(text_of),
            value_num: py::dec(q.get("value")),
            value_cmp: comparator.filter(|c| ["<", "<=", ">", ">="].contains(&c.as_str())),
            unit_ucum: ucum,
            checks,
            ..Default::default()
        });
    }
    if let Some(cc) = src.get("valueCodeableConcept").filter(|c| !c.is_null()) {
        let txt = concept_text(Some(cc)).unwrap_or_default();
        let code = first_coding(Some(cc), None).1.filter(|c| !c.is_empty());
        return Some(ValueFields {
            value_code: Some(code.unwrap_or_else(|| txt.clone())),
            printed_value: txt,
            ..Default::default()
        });
    }
    // A ratio or a range is not one number: it stays text, and a range always waits for a person.
    if let Some(text) = src.get("valueRatio").and_then(ratio_text) {
        return Some(ValueFields {
            printed_value: text.clone(),
            value_text: Some(text),
            ..Default::default()
        });
    }
    if let Some(text) = src.get("valueRange").and_then(range_text) {
        return Some(ValueFields {
            printed_value: text.clone(),
            value_text: Some(text),
            checks: vec![Check {
                detail: Some("the source sent a range, not one value".into()),
                ..Check::fail("value_is_range", "value_is_range")
            }],
            ..Default::default()
        });
    }
    for key in [
        "valueString",
        "valueBoolean",
        "valueInteger",
        "valueDateTime",
        "valueTime",
    ] {
        let Some(raw) = src.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        let text = text_of(raw);
        if key == "valueInteger" {
            return Some(ValueFields {
                value_num: py::dec(Some(raw)),
                printed_value: text,
                ..Default::default()
            });
        }
        return Some(ValueFields {
            printed_value: if key == "valueBoolean" {
                text.to_lowercase()
            } else {
                text.clone()
            },
            value_text: Some(text),
            ..Default::default()
        });
    }
    None
}

/// One FHIR `referenceRange` as sent: read here, picked by `normalize::pick_sent_range`.
pub use normalize::SentRange;

/// The unit of a range endpoint: its UCUM code when `system` is UCUM, else its display unit
/// (`unit`, else `code`), as `normalize::units::unit_of` reads them.
fn quantity_unit(q: Option<&Value>) -> Option<String> {
    let q = q?;
    let code = (q.get("system").and_then(Value::as_str) == Some(UCUM))
        .then(|| get_truthy(Some(q), "code").map(text_of))
        .flatten();
    let display = get_truthy(Some(q), "unit")
        .or_else(|| get_truthy(Some(q), "code"))
        .map(text_of);
    normalize::units::unit_of(code.as_deref(), display.as_deref())
}

/// SNOMED CT findings for a pregnancy: pregnant, and the first, second and third trimester.
const PREGNANCY_CODES: [&str; 4] = ["77386006", "255246003", "255247007", "255248004"];

fn sent_applies(rr: &Value) -> Option<serde_json::Map<String, Value>> {
    let mut applies = serde_json::Map::new();
    if let Some(age) = rr.get("age").filter(|a| truthy(Some(a))) {
        for (end, key) in [("low", "age_min"), ("high", "age_max")] {
            // an age the importer cannot read (an unknown unit) makes the range one it cannot pick
            if let Some(q) = age.get(end).filter(|q| truthy(Some(q))) {
                let (key, n) = age_bound(key, q)?;
                applies.insert(key, n);
            }
        }
    }
    for cc in list(Some(rr), "appliesTo") {
        let codes: Vec<String> = list(Some(cc), "coding")
            .iter()
            .filter_map(|c| c.get("code").and_then(Value::as_str))
            .map(str::to_lowercase)
            .chain(get_truthy(Some(cc), "text").map(|t| text_of(t).to_lowercase()))
            .collect();
        // a range for pregnancy (SNOMED pregnant or a trimester, or said in its text), or one for
        // people who are not pregnant, which never judges a recorded pregnancy (issue 432)
        let negated = |c: &str| {
            ["non-pregnan", "non pregnan", "nonpregnan", "not pregnan", "no embaraz"]
                .iter()
                .any(|n| c.contains(n))
        };
        if codes.iter().any(|c| c == "60001007" || negated(c)) {
            if applies.insert("pregnancy".into(), serde_json::json!(false)).is_some() {
                return None;
            }
            continue;
        }
        if codes.iter().any(|c| {
            PREGNANCY_CODES.contains(&c.as_str())
                || ["pregnan", "trimester", "embaraz", "gestaci"]
                    .iter()
                    .any(|w| c.contains(w))
        }) {
            if applies.insert("pregnancy".into(), serde_json::json!(true)).is_some() {
                return None;
            }
            continue;
        }
        let sex = if codes.iter().any(|c| c == "248153007" || c == "male") {
            "male"
        } else if codes.iter().any(|c| c == "248152002" || c == "female") {
            "female"
        } else {
            return None;
        };
        if applies.insert("sex".into(), serde_json::json!(sex)).is_some() {
            return None;
        }
    }
    Some(applies)
}

/// The `referenceRange`s of `src`, an Observation or one of its components, as sent. Installed in
/// lane A with `normalize::register_sent_ranges`, so a review accept reads them as the import did.
pub fn ref_ranges(src: &Value) -> Vec<SentRange> {
    list(Some(src), "referenceRange")
        .iter()
        .filter(|r| truthy(Some(r)))
        .map(|rr| {
            let low_val = py::dec(rr.get("low").and_then(|l| l.get("value")));
            let high_val = py::dec(rr.get("high").and_then(|h| h.get("value")));
            let low_unit = low_val.and_then(|_| quantity_unit(rr.get("low").filter(|q| truthy(Some(q)))));
            let high_unit = high_val.and_then(|_| quantity_unit(rr.get("high").filter(|q| truthy(Some(q)))));
            // endpoints on two scales (70 mg/dL and 5.6 mmol/L) are no range of one scale: no
            // numeric bounds are read from them
            let one_scale = match (&low_unit, &high_unit) {
                (Some(l), Some(h)) => normalize::units::same_scale(Some(l), Some(h)),
                _ => true,
            };
            let (low, high) = if one_scale { (low_val, high_val) } else { (None, None) };
            let mut text = get_truthy(Some(rr), "text").map(text_of);
            if text.is_none() {
                text = match (&low, &high) {
                    (Some(l), Some(h)) => Some(format!("{} - {}", py_decimal_str(l), py_decimal_str(h))),
                    (None, Some(h)) => Some(format!("< {}", py_decimal_str(h))),
                    (Some(l), None) => Some(format!("> {}", py_decimal_str(l))),
                    (None, None) => None,
                };
            }
            let text_unit = text.as_deref().and_then(range_text_unit);
            let unit = if one_scale { low_unit.or(high_unit) } else { text_unit };
            let normal = rr.get("type").filter(|t| truthy(Some(t))).is_none_or(|t| {
                list(Some(t), "coding")
                    .iter()
                    .any(|c| c.get("code").and_then(Value::as_str) == Some("normal"))
            });
            let extensions = list(Some(rr), "extension");
            let has_bool_ext = |url: &str| {
                extensions.iter().any(|e| {
                    e.get("url").and_then(Value::as_str) == Some(url)
                        && e.get("valueBoolean").and_then(Value::as_bool) == Some(true)
                })
            };
            let unitless_bounds = has_bool_ext(ownhealth_core::fhir::local::REF_BASIS_UNITLESS_EXTENSION);
            let inactive = has_bool_ext(ownhealth_core::fhir::local::REF_BASIS_INACTIVE_EXTENSION);
            let inactive_text = extensions.iter().find_map(|e| {
                (e.get("url").and_then(Value::as_str)
                    == Some(ownhealth_core::fhir::local::REF_BASIS_INACTIVE_TEXT_EXTENSION))
                .then(|| e.get("valueString").and_then(Value::as_str))
                .flatten()
                .map(str::to_string)
            });
            let text = text.or(inactive_text);
            SentRange {
                text,
                low,
                high,
                unit,
                applies: sent_applies(rr),
                normal,
                scale_conflict: !one_scale,
                conflicting: low_val.zip(high_val).filter(|_| !one_scale),
                unitless_bounds,
                inactive,
            }
        })
        .collect()
}

/// Extract a trailing unit from a FHIR `referenceRange.text` string when its endpoints conflicted
/// in scale. Strips trailing parenthetical qualifiers (e.g. `"mg/dL (fasting)"`) and punctuation
/// (`"mg/dL."`), rejects tokens starting with a digit unless they are a ten-power unit (`10*`,
/// `10^`, `10e`), and resolves via the shared display unit reader.
fn range_text_unit(text: &str) -> Option<String> {
    let mut s = text.trim();
    // Strip trailing parenthetical qualifiers like "(fasting)" when preceded by text.
    while s.ends_with(')') {
        let Some(open) = s.rfind('(') else { break };
        let before = s[..open].trim_end();
        if before.is_empty() {
            break;
        }
        s = before;
    }
    let tail = s.split_whitespace().last()?;
    let tail = tail.trim_end_matches(['.', ',', ';', ':']);
    if tail.is_empty() {
        return None;
    }
    if tail.starts_with('(') && tail.ends_with(')') {
        return None;
    }
    if tail.as_bytes()[0].is_ascii_digit() {
        let low = tail.to_ascii_lowercase();
        let is_ten_power = low.starts_with("10*") || low.starts_with("10^") || low.starts_with("10e");
        if !is_ten_power {
            return None;
        }
    }
    normalize::units::read_unit(Some(tail), normalize::units::UnitOrigin::DisplayUcum)
}

fn interp(src: &Value) -> Option<String> {
    list(Some(src), "interpretation").iter().find_map(|cc| {
        list(Some(cc), "coding")
            .iter()
            .filter_map(|c| c.get("code").and_then(Value::as_str))
            .find(|c| INTERP.contains(c))
            .map(String::from)
    })
}

fn obs_row(
    suffix: &str,
    category: &str,
    code: Option<&Value>,
    src: &Value,
    timing: Option<EffectiveTiming>,
) -> Option<ObsRow> {
    let when = timing.map(|t| t.at());
    let val = value(src)?;
    let name = concept_text(code)
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "unnamed".into());
    let loinc = loinc_of(code);
    let mut checks = val.checks;
    // The shipped LOINC cut has no diastolic group. Use the same broad pressure limits as
    // the Garmin importer until this code has a terminology mapping. These are input checks,
    // not reference ranges; values outside them need a person's review.
    if loinc.as_deref() == Some("8462-4")
        && val.unit_ucum.as_deref() == Some("mm[Hg]")
        && val
            .value_num
            .is_some_and(|value| value < Decimal::from(15) || value > Decimal::from(300))
    {
        checks.push(Check::fail("plausibility", "implausible"));
    }
    if !loinc_valid(loinc.as_deref()) {
        checks.push(Check {
            detail: Some(loinc.clone().unwrap_or_else(|| "no LOINC coding".into())),
            ..Check::fail("loinc_code", "loinc_unknown")
        });
    }
    if when.is_none() {
        checks.push(Check::fail("effective_date", "date_invalid"));
    }
    let ref_ranges = ref_ranges(src);
    let first = ref_ranges.first().cloned().unwrap_or_default();
    Some(ObsRow {
        suffix: suffix.into(),
        category: category.into(),
        printed_name: name,
        printed_value: val.printed_value,
        printed_unit: val.printed_unit,
        printed_ref_range: first.text,
        value_num: val.value_num,
        value_cmp: val.value_cmp,
        value_text: val.value_text,
        value_code: val.value_code,
        ref_low: first.low,
        ref_high: first.high,
        ref_unit: first.unit,
        ref_ranges,
        loinc,
        unit_ucum: val.unit_ucum,
        interpretation: interp(src),
        effective_at: when,
        timing,
        checks,
    })
}

fn status(r: &Value) -> Option<String> {
    r.get("status").filter(|s| !s.is_null()).map(text_of)
}

/// The category the importer gives an Observation: the first `category` whose first code
/// ([`status_code`]) is one it reads ([`category_of`]), else `laboratory`.
pub fn observation_category(r: &Value) -> &'static str {
    list(Some(r), "category")
        .iter()
        .find_map(|cc| category_of(&status_code(Some(cc), "")))
        .unwrap_or("laboratory")
}

const PANEL_GROUPING: &str = "panel_grouping";

/// Value types [`value`] does not read.
const UNREAD_VALUES: [&str; 4] = ["valueSampledData", "valuePeriod", "valueAttachment", "valueReference"];

/// Why each component that gave no row in `mapped`, the reading of the Observation `r`, gave none,
/// one reason per component. Empty when the whole resource has one outcome (a review item, or
/// skipped for its status), which covers its components.
pub fn unread_components(r: &Value, mapped: &Mapped) -> Vec<String> {
    match mapped {
        Mapped::Observations(_) => {}
        Mapped::Skip(why) if why == PANEL_GROUPING => {}
        _ => return Vec::new(),
    }
    list(Some(r), "component")
        .iter()
        .filter(|c| value(c).is_none())
        .map(|c| {
            if let Some(key) = UNREAD_VALUES.iter().find(|key| truthy(c.get(**key))) {
                format!("component_{key}")
            } else if truthy(c.get("dataAbsentReason")) {
                "component_absent".into()
            } else {
                "component_no_value".into()
            }
        })
        .collect()
}

pub fn observation(r: &Value) -> Mapped {
    if let Some(s) = status(r).filter(|s| s == "entered-in-error" || s == "cancelled") {
        return skip(&format!("status_{s}"));
    }
    let cat = observation_category(r);
    let when = ownhealth_core::fhir::time::observation_timing(r);
    let mut rows = Vec::new();
    if let Some(main) = obs_row("", cat, r.get("code"), r, when) {
        rows.push(main);
    }
    for (i, comp) in list(Some(r), "component").iter().enumerate() {
        if let Some(row) = obs_row(&format!("#component{i}"), cat, comp.get("code"), comp, when) {
            rows.push(row);
        }
    }
    if rows.is_empty() {
        if truthy(r.get("hasMember")) {
            return skip(PANEL_GROUPING); // its members arrive as their own resources
        }
        return unmapped("Observation without a value");
    }
    Mapped::Observations(rows)
}

// ------------------------------------------------------------------ records ----

fn effective(r: &Value, keys: &[&str]) -> Option<DateTime<FixedOffset>> {
    keys.iter()
        .find_map(|k| get_truthy(Some(r), k))
        .and_then(|v| parse_datetime(Some(v)))
}

fn code_check(code: &Option<String>) -> Vec<Check> {
    if code.as_deref().is_some_and(|c| !c.is_empty()) {
        Vec::new()
    } else {
        vec![Check {
            detail: Some("no coded concept".into()),
            ..Check::fail("code", "unmapped")
        }]
    }
}

fn common(profile_id: Uuid, effective_at: Option<DateTime<FixedOffset>>, r: &Value) -> Common {
    Common {
        profile_id,
        effective_at,
        sensitivity: sensitivity(r),
        fhir: Some(r.clone()),
    }
}

/// Every mapped record passes here: an end before its start is dropped and flagged
/// ([`reversed_end_check`]), so the record waits in review instead of being refused.
fn record(mut record: RecordIn, mut checks: Vec<Check>) -> Mapped {
    checks.extend(reversed_end_check(&mut record));
    Mapped::Record {
        record: Box::new(record),
        checks,
    }
}

/// A diagnosis, medicine or visit whose end is before its start loses the end (from the columns and
/// the stored resource, [`RecordIn::drop_reversed_end`]) and gets the failed check that holds it in
/// review. An import and the approval of an item held before imports did this share it.
pub(crate) fn reversed_end_check(record: &mut RecordIn) -> Option<Check> {
    let (field, detail) = match record.drop_reversed_end()? {
        "abatement" => ("abatement", "the condition ends before it starts"),
        "stopped" => ("stopped", "the medicine stops before it starts"),
        _ => ("period", "the visit ends before it starts"),
    };
    Some(Check {
        detail: Some(detail.into()),
        ..Check::fail(field, "date_invalid")
    })
}

/// `x.get(a) or (x.get(b) or {}).get(c)`.
fn or_period<'a>(r: &'a Value, direct: &str, period: &str, key: &str) -> Option<&'a Value> {
    get_truthy(Some(r), direct).or_else(|| r.get(period).and_then(|p| p.get(key)))
}

pub fn condition(r: &Value, profile_id: Uuid) -> Mapped {
    if absent(r.get("code")) {
        return skip("absent_unknown");
    }
    let mut ver = status_code(r.get("verificationStatus"), "unconfirmed");
    if ver == "entered-in-error" {
        return skip("status_entered-in-error");
    }
    if !["provisional", "confirmed", "refuted", "unconfirmed", "differential"].contains(&ver.as_str()) {
        ver = "unconfirmed".into();
    }
    let (code_system, code) = first_coding(r.get("code"), Some(SNOMED));
    let Some(text) = concept_text(r.get("code")).filter(|t| !t.is_empty()) else {
        return unmapped("Condition without a code or text");
    };
    let checks = code_check(&code);
    // an end before the start is dropped and the condition waits in review (record)
    record(
        RecordIn::Condition(ConditionIn {
            common: common(profile_id, effective(r, &["recordedDate", "onsetDateTime"]), r),
            text,
            code_system,
            code,
            clinical_status: status_code(r.get("clinicalStatus"), "active"),
            verification_status: ver,
            onset: parse_date(or_period(r, "onsetDateTime", "onsetPeriod", "start")),
            abatement: parse_date(or_period(r, "abatementDateTime", "abatementPeriod", "start")),
        }),
        checks,
    )
}

pub fn allergy(r: &Value, profile_id: Uuid) -> Mapped {
    if absent(r.get("code")) {
        return skip("absent_unknown");
    }
    if status_code(r.get("verificationStatus"), "") == "entered-in-error" {
        return skip("status_entered-in-error");
    }
    let Some(substance) = concept_text(r.get("code")).filter(|t| !t.is_empty()) else {
        return unmapped("AllergyIntolerance without a substance");
    };
    let (code_system, code) = first_coding(r.get("code"), None);
    let reaction = reactions(r);
    let criticality = r
        .get("criticality")
        .and_then(Value::as_str)
        .filter(|c| ["low", "high", "unable-to-assess"].contains(c))
        .map(String::from);
    let checks = code_check(&code);
    record(
        RecordIn::Allergy(AllergyIn {
            common: common(profile_id, effective(r, &["recordedDate", "onsetDateTime"]), r),
            substance,
            code_system,
            code,
            criticality,
            reaction_text: reaction,
            clinical_status: status_code(r.get("clinicalStatus"), "active"),
            verification_status: status_code(r.get("verificationStatus"), "confirmed"),
        }),
        checks,
    )
}

/// Every reaction episode of an allergy, in source order, one per `; `: its manifestations, then a
/// description that says something they do not, then its severity. The same episode said twice is
/// kept once. None when no reaction says anything.
fn reactions(r: &Value) -> Option<String> {
    // FHIR sets no upper bound on reactions or manifestations, so each list keeps a set beside it
    // for the duplicate check (case-blind ASCII for the words, exact for an episode).
    let mut episodes: Vec<String> = Vec::new();
    let mut seen_episodes: HashSet<String> = HashSet::new();
    for rx in list(Some(r), "reaction") {
        let mut parts: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let words = list(Some(rx), "manifestation")
            .iter()
            .filter_map(|m| concept_text(Some(m)))
            .chain(get_truthy(Some(rx), "description").map(text_of));
        for p in words {
            let p = p.trim().to_string();
            if !p.is_empty() && seen.insert(p.to_ascii_lowercase()) {
                parts.push(p);
            }
        }
        if parts.is_empty() {
            continue;
        }
        let mut episode = parts.join(", ");
        if let Some(sev) = rx
            .get("severity")
            .and_then(Value::as_str)
            .filter(|v| ["mild", "moderate", "severe"].contains(v))
        {
            episode = format!("{episode} ({sev})");
        }
        if seen_episodes.insert(episode.clone()) {
            episodes.push(episode);
        }
    }
    (!episodes.is_empty()).then(|| episodes.join("; "))
}

pub fn immunization(r: &Value, profile_id: Uuid) -> Mapped {
    if absent(r.get("vaccineCode")) {
        return skip("absent_unknown");
    }
    match status(r).as_deref() {
        Some("entered-in-error") => return skip("status_entered-in-error"),
        Some("not-done") => return unmapped("Immunization not given (status not-done)"),
        _ => {}
    }
    let Some(vaccine) = concept_text(r.get("vaccineCode")).filter(|t| !t.is_empty()) else {
        return unmapped("Immunization without a vaccine code");
    };
    let (code_system, code) = first_coding(r.get("vaccineCode"), None);
    let mut dose = None;
    for pa in list(Some(r), "protocolApplied") {
        // a number outside 1..99 is not a dose we can show: the stored resource keeps it, and it
        // never clears a valid dose another entry gives
        if let Some(n) = pa
            .get("doseNumberPositiveInt")
            .and_then(Value::as_i64)
            .filter(|n| ownhealth_core::records::valid_dose_number(*n))
            .and_then(|n| i32::try_from(n).ok())
        {
            dose = Some(n);
        }
    }
    let occurred = parse_date(r.get("occurrenceDateTime"));
    let mut checks = code_check(&code);
    if occurred.is_none() {
        checks.push(Check::fail("occurrence", "date_invalid"));
    }
    record(
        RecordIn::Immunization(ImmunizationIn {
            common: common(profile_id, effective(r, &["occurrenceDateTime", "recorded"]), r),
            vaccine,
            code_system,
            code,
            occurred,
            dose_number: dose,
            lot: r.get("lotNumber").filter(|l| !l.is_null()).map(text_of),
        }),
        checks,
    )
}

pub fn procedure(r: &Value, profile_id: Uuid) -> Mapped {
    if absent(r.get("code")) {
        return skip("absent_unknown");
    }
    if let Some(s) = status(r).filter(|s| s == "entered-in-error" || s == "not-done") {
        return skip(&format!("status_{s}"));
    }
    let Some(text) = concept_text(r.get("code")).filter(|t| !t.is_empty()) else {
        return unmapped("Procedure without a code or text");
    };
    let (code_system, code) = first_coding(r.get("code"), Some(SNOMED));
    let performed = or_period(r, "performedDateTime", "performedPeriod", "start");
    let checks = code_check(&code);
    record(
        RecordIn::Procedure(ProcedureIn {
            common: common(profile_id, parse_datetime(performed), r),
            text,
            code_system,
            code,
            performed: parse_date(performed),
        }),
        checks,
    )
}

/// The lifecycle our own export tagged a version with. The export appends its tag after any it stored
/// from an earlier import, so the last one is the authoritative one. None for any other source.
pub fn exported_lifecycle(r: &Value) -> Option<&str> {
    list(r.get("meta"), "tag")
        .iter()
        .rfind(|t| t.get("system").and_then(Value::as_str) == Some("urn:ownhealth:lifecycle"))
        .and_then(|t| t.get("code").and_then(Value::as_str))
}

/// Our own export holds every version, tagged; only the current one is a fact.
fn not_current(r: &Value) -> bool {
    matches!(exported_lifecycle(r), Some("superseded" | "retracted"))
}

/// What our export's own tags say a resource is before any type reads it: a replaced or withdrawn
/// version is skipped, whatever its type; a version not yet confirmed, a lifecycle or a privacy
/// label this version does not know is held for a person. None lets the type's own reading decide.
pub fn archive_screen(r: &Value) -> Option<Mapped> {
    if not_current(r) {
        return Some(skip("lifecycle_not_current"));
    }
    let (_, unknown) = ownhealth_core::fhir::local::exported_sensitivity(r);
    if let Some(label) = unknown.first() {
        return Some(unmapped(format!(
            "OwnHealth privacy label {label:?} is not one this version knows"
        )));
    }
    match exported_lifecycle(r) {
        None | Some("current") => None,
        Some("provisional") => Some(unmapped(
            "OwnHealth version still waiting for review where it was exported",
        )),
        Some(other) => Some(unmapped(format!(
            "OwnHealth lifecycle {other:?} is not one this version knows"
        ))),
    }
}

/// A visit. One that was cancelled, entered in error, or a no-show never happened; one with an
/// unknown, unlisted, or missing status waits in review for a person to pick its status. The
/// reason is the first reasonCode, else the visit type; the provider is the service provider, else
/// the first participant, as received.
pub fn encounter(r: &Value, profile_id: Uuid) -> Mapped {
    let received_status = status(r);
    if let Some(s @ ("entered-in-error" | "cancelled" | "noshow")) = received_status.as_deref() {
        return skip(&format!("status_{s}"));
    }
    if not_current(r) {
        return skip("lifecycle_not_current");
    }
    let period = r.get("period");
    let Some(start) = parse_datetime(get_truthy(period, "start")) else {
        return unmapped("Encounter without a start date");
    };
    let mut checks = Vec::new();
    let visit_status = visit_status_of(received_status.as_deref());
    if visit_status.is_none() {
        let detail = match received_status.as_deref() {
            Some(s) => format!("Encounter status {s:?} does not say whether the visit took place"),
            None => "Encounter has no status".into(),
        };
        checks.push(Check {
            detail: Some(detail),
            ..Check::fail("visit_status", "unmapped")
        });
    }
    let raw_end = get_truthy(period, "end");
    let mut end = parse_datetime(raw_end);
    let problem = if raw_end.is_some() && end.is_none() {
        Some("the visit's end date cannot be read")
    } else if end.is_some_and(|e| e < start) {
        Some("the visit ends before it starts")
    } else {
        None
    };
    // the stored resource says what the columns say: a rejected end leaves both
    let mut kept = r.clone();
    if let Some(p) = problem {
        end = None;
        if let Some(Value::Object(period)) = kept.get_mut("period") {
            period.shift_remove("end");
        }
        checks.push(Check {
            detail: Some(p.into()),
            ..Check::fail("period", "date_invalid")
        });
    }
    let first_text = |key: &str| {
        list(Some(r), key)
            .iter()
            .find_map(|c| concept_text(Some(c)).filter(|t| !t.is_empty()))
    };
    let provider_name = get_truthy(r.get("serviceProvider"), "display")
        .or_else(|| {
            list(Some(r), "participant")
                .iter()
                .find_map(|p| get_truthy(p.get("individual"), "display"))
        })
        .map(text_of)
        .filter(|t| !t.is_empty());
    record(
        RecordIn::Visit(VisitIn {
            common: common(profile_id, Some(start), &kept),
            class: get_truthy(r.get("class"), "code").map(text_of),
            provider_name,
            period_start: Some(start),
            period_end: end,
            reason_text: first_text("reasonCode").or_else(|| first_text("type")),
            prep: None,
            // validation reads the status: only a planned visit can start on a future day
            visit_status: visit_status.map(Into::into),
            outcome: None,
        }),
        checks,
    )
}

fn med_status(status: &str) -> Option<&'static str> {
    Some(match status {
        "active" | "intended" => "active",
        "completed" | "stopped" | "cancelled" => "stopped",
        "on-hold" => "on_hold",
        _ => return None,
    })
}

/// Every coding of a medication concept that has a code, as received (`MedicationIn.codes`).
fn med_codes(concept: Option<&Value>) -> Option<Vec<MedCode>> {
    let field = |c: &Value, k: &str| get_truthy(Some(c), k).map(text_of);
    let codes: Vec<MedCode> = list(concept, "coding")
        .iter()
        .filter_map(|c| {
            Some(MedCode {
                system: field(c, "system"),
                // a blank code is junk from the source: drop the coding, keep the bundle
                code: field(c, "code").filter(|s| !s.trim().is_empty())?,
                display: field(c, "display"),
            })
        })
        .collect();
    (!codes.is_empty()).then_some(codes)
}

/// MedicationStatement and MedicationRequest; a request becomes a statement with the source status.
/// `resolve(reference)` returns a contained or bundled resource (for medicationReference).
pub fn medication<'a>(r: &'a Value, profile_id: Uuid, resolve: impl Fn(Option<&str>) -> Option<&'a Value>) -> Mapped {
    let rtype = r.get("resourceType").and_then(Value::as_str).unwrap_or_default();
    let mut concept = r.get("medicationCodeableConcept").filter(|c| !c.is_null());
    // the Medication the name comes from: its sensitivity labels go with the record
    let mut named_by = None;
    if concept.is_none() && truthy(r.get("medicationReference")) {
        let reference = r["medicationReference"].get("reference").and_then(Value::as_str);
        named_by = resolve(reference);
        concept = named_by.and_then(|m| m.get("code"));
    }
    // an IPS "no information" entry, inline or through the Medication it references
    if absent(concept) {
        return skip("absent_unknown");
    }
    let raw_status = status(r);
    if raw_status.as_deref() == Some("entered-in-error") {
        return skip("status_entered-in-error");
    }
    if not_current(r) {
        return skip("lifecycle_not_current");
    }
    let Some(status) = raw_status.as_deref().and_then(med_status) else {
        return unmapped(format!("{rtype} with status {}", py::py_str(r.get("status"))));
    };
    let Some(name) = concept_text(concept).filter(|t| !t.is_empty()) else {
        return unmapped(format!("{rtype} without a medication code"));
    };
    let (code_system, code) = first_coding(concept, Some(RXNORM));
    let (started, mut stopped, dosage, effective_at) = if rtype == "MedicationStatement" {
        let period = r.get("effectivePeriod");
        let start = get_truthy(period, "start").or_else(|| r.get("effectiveDateTime"));
        let asserted = get_truthy(Some(r), "dateAsserted")
            .or_else(|| get_truthy(period, "start"))
            .or_else(|| r.get("effectiveDateTime"));
        (
            parse_date(start),
            parse_date(period.and_then(|p| p.get("end"))),
            list(Some(r), "dosage"),
            parse_datetime(asserted),
        )
    } else {
        let validity = r
            .get("dispenseRequest")
            .and_then(|d| d.get("validityPeriod"))
            .filter(|v| truthy(Some(v)));
        let start = get_truthy(validity, "start").or_else(|| r.get("authoredOn"));
        (
            parse_date(start),
            if status == "stopped" {
                parse_date(validity.and_then(|v| v.get("end")))
            } else {
                None
            },
            list(Some(r), "dosageInstruction"),
            parse_datetime(r.get("authoredOn")),
        )
    };
    let dose_text = dosage.iter().find_map(|d| get_truthy(Some(d), "text")).map(text_of);
    let schedule_text = dosage
        .iter()
        .find_map(|d| concept_text(d.get("timing").and_then(|t| t.get("code"))).filter(|t| !t.is_empty()));
    let who = if rtype == "MedicationStatement" {
        "informationSource"
    } else {
        "requester"
    };
    // informationSource is whoever reported the statement, often the patient; a requester can be
    // the patient too. A source that names a patient, relative or device is not a prescriber. A
    // display with no reference and no type is kept: in practice it names the clinician. The
    // referenced entry decides first, because IPS documents reference it by fullUrl (urn:uuid:...).
    let prescriber = r
        .get(who)
        .filter(|w| {
            let reference = w.get("reference").and_then(Value::as_str);
            let kind = resolve(reference)
                .and_then(|t| t.get("resourceType"))
                .and_then(Value::as_str)
                .or_else(|| reference.and_then(|r| r.rsplit('/').nth(1)))
                .or_else(|| w.get("type").and_then(Value::as_str));
            !matches!(kind, Some("Patient" | "RelatedPerson" | "Device"))
        })
        .and_then(|w| get_truthy(Some(w), "display"))
        .map(text_of)
        .filter(|t| !t.is_empty());
    let codes = med_codes(concept);
    if status == "stopped" && stopped.is_none() {
        stopped = if rtype == "MedicationStatement" {
            parse_date(r.get("dateAsserted"))
        } else {
            None
        };
    }
    let reason_text = list(Some(r), "reasonCode")
        .iter()
        .find_map(|c| concept_text(Some(c)).filter(|t| !t.is_empty()));
    // an end before the start is dropped and the medicine waits in review (record)
    let checks = code_check(&code);
    let (decision, decision_reason, decision_on) = recorded_decision(r);
    // our own export carries the typed fields the display name joins; any other source has only the
    // name, and a supplement category if it says so
    let local = ownhealth_core::fhir::local::exported_medication(r);
    let supplement = list(Some(r), "category")
        .iter()
        .chain(r.get("category").filter(|c| c.is_object()))
        .any(|c| {
            c.get("text").and_then(Value::as_str) == Some("supplement")
                || list(Some(c), "coding").iter().any(|k| k["code"] == "supplement")
        });
    let (kind, name, strength, ingredient) = match local {
        Some(l) => (l.kind, l.name, l.strength, l.ingredient),
        None => (
            if supplement { "supplement" } else { "medication" }.to_string(),
            name,
            None,
            None,
        ),
    };
    let mut common = common(profile_id, effective_at, r);
    if let Some(medication) = named_by {
        let tags: BTreeSet<String> = common.sensitivity.drain(..).chain(sensitivity(medication)).collect();
        common.sensitivity = tags.into_iter().collect();
    }
    record(
        RecordIn::Medication(MedicationIn {
            common,
            kind,
            name,
            ingredient,
            strength,
            dose_text,
            code_system,
            code,
            started,
            stopped,
            med_status: status.into(),
            reason_text,
            schedule_text,
            prescriber,
            codes,
            schedule: med_schedule(dosage),
            decision,
            decision_reason,
            decision_on,
        }),
        checks,
    )
}

/// The days and times of the one dosage, as our own export writes them (`Timing.repeat.dayOfWeek` and
/// `timeOfDay`). A schedule holds nothing else, so a timing that says anything more (a period, a
/// frequency, bounds, "when", a coded frequency such as QOD), a dose taken as needed, a second dosage
/// or a time with seconds gives none: part of a schedule would read as the whole one. The text is
/// kept either way.
fn med_schedule(dosage: &[Value]) -> Option<Box<MedSchedule>> {
    let [dose] = dosage else { return None };
    if ["asNeededBoolean", "asNeededCodeableConcept", "modifierExtension"]
        .iter()
        .any(|k| truthy(dose.get(*k)))
    {
        return None;
    }
    let only = |v: &Value, keys: &[&str]| {
        v.as_object()
            .is_some_and(|m| m.keys().all(|k| keys.contains(&k.as_str())))
    };
    let timing = dose.get("timing").filter(|t| only(t, &["code", "repeat"]))?;
    if timing.get("code").is_some_and(|c| !only(c, &["text"])) {
        return None;
    }
    let repeat = timing.get("repeat").filter(|r| only(r, &["dayOfWeek", "timeOfDay"]))?;
    let texts = |key: &str| -> Option<BTreeSet<&str>> {
        match repeat.get(key) {
            None => Some(BTreeSet::new()),
            Some(v) => v.as_array()?.iter().map(Value::as_str).collect(),
        }
    };
    let (days, times) = (texts("dayOfWeek")?, texts("timeOfDay")?);
    if !days.iter().all(|d| WEEKDAYS.contains(d)) {
        return None;
    }
    let schedule = MedSchedule {
        days: WEEKDAYS
            .iter()
            .filter(|d| days.contains(**d))
            .map(|d| d.to_string())
            .collect(),
        times: times
            .iter()
            .map(|t| t.strip_suffix(":00").map(str::to_string))
            .collect::<Option<_>>()?,
    };
    schedule.validate().is_ok().then(|| Box::new(schedule))
}

/// The person's decision as our own export wrote it (`urn:ownhealth:decision`), so a re-imported
/// export keeps it. A code outside the three is left out with its reason and day.
fn recorded_decision(r: &Value) -> (Option<String>, Option<String>, Option<NaiveDate>) {
    let Some(parts) = list(Some(r), "extension")
        .iter()
        .find(|e| e.get("url").and_then(Value::as_str) == Some(ownhealth_core::fhir::DECISION_EXTENSION))
        .map(|e| list(Some(e), "extension"))
    else {
        return (None, None, None);
    };
    let part = |url: &str, key: &str| {
        parts
            .iter()
            .find(|p| p.get("url").and_then(Value::as_str) == Some(url))
            .and_then(|p| p.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let Some(code) = part("code", "valueCode").filter(|c| ownhealth_core::records::DECISIONS.contains(&c.as_str()))
    else {
        return (None, None, None);
    };
    let on = part("date", "valueDate").and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok());
    (Some(code), part("reason", "valueString").filter(|t| !t.is_empty()), on)
}

// ------------------------------------------------------------- family (v0.3) ----

/// An age (`Age`: UCUM units `a`, `mo`, `wk`, `d`, `h`, `min`) in years, and whether its unit is
/// years. Negative values are rejected.
fn age_years(v: Option<&Value>) -> Option<(f64, bool)> {
    let v = v?;
    let n = v.get("value")?.as_f64()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let unit = v
        .get("code")
        .or_else(|| v.get("unit"))
        .and_then(Value::as_str)
        .unwrap_or("a");
    let (years, in_years) = match unit {
        "a" | "yr" | "year" | "years" => (n, true),
        "mo" | "month" | "months" => (n / 12.0, false),
        "wk" | "week" | "weeks" => (n * 7.0 / 365.25, false),
        "d" | "day" | "days" => (n / 365.25, false),
        "h" | "hour" | "hours" => (n / (24.0 * 365.25), false),
        "min" | "minute" | "minutes" => (n / (1440.0 * 365.25), false),
        _ => return None,
    };
    (0.0..=130.0).contains(&years).then_some((years, in_years))
}

/// One end of a range's `age`, as a `ref_applies` key and the exact number it stores
/// (`normalize::pick_range_at` compares it in that key's unit). Each bound keeps its own unit, read
/// as the decimal it is written as: whole years as `age_min`/`age_max`, months as `_months`, days
/// as `_days` (a week is 7 days), hours as `_hours`, minutes as `_minutes`. A fraction of a year is
/// counted in months when it is a whole number of months, else in days (a UCUM year is 365.25 d).
/// None for an age it cannot read.
fn age_bound(key: &str, q: &Value) -> Option<(String, Value)> {
    use normalize::AgeUnit;
    // the same checks as every other age: a known unit, not negative, at most 130 years
    age_years(Some(q))?;
    let n = normalize::exact_decimal(q.get("value")?)?;
    let unit = q
        .get("code")
        .or_else(|| q.get("unit"))
        .and_then(Value::as_str)
        .unwrap_or("a");
    let (n, unit) = match unit {
        "a" | "yr" | "year" | "years" if n.fract().is_zero() => (n, AgeUnit::Years),
        "a" | "yr" | "year" | "years" if (n * Decimal::from(12)).fract().is_zero() => {
            (n * Decimal::from(12), AgeUnit::Months)
        }
        "a" | "yr" | "year" | "years" => (n * Decimal::new(36525, 2), AgeUnit::Days),
        "mo" | "month" | "months" => (n, AgeUnit::Months),
        "wk" | "week" | "weeks" => (n * Decimal::from(7), AgeUnit::Days),
        "d" | "day" | "days" => (n, AgeUnit::Days),
        "h" | "hour" | "hours" => (n, AgeUnit::Hours),
        "min" | "minute" | "minutes" => (n, AgeUnit::Minutes),
        _ => return None,
    };
    Some((format!("{key}{}", unit.suffix()), exact_number(n)?))
}

/// A decimal as the JSON number written with the same digits, so it reads back as the same
/// decimal (`normalize::exact_decimal`).
fn exact_number(n: Decimal) -> Option<Value> {
    serde_json::from_str(&n.normalize().to_string()).ok()
}

fn years_f64(v: Option<&Value>) -> Option<f64> {
    age_years(v).map(|(years, _)| years)
}

/// An age in whole years. An age in years rounds, as 1.0.4 stored it; an age in a smaller unit,
/// which 1.0.4 did not read, counts completed years.
fn years(v: Option<&Value>) -> Option<i32> {
    age_years(v).map(|(years, in_years)| (if in_years { years.round() } else { years.floor() }) as i32)
}

/// An age in completed years, as `years_since` counts them.
fn completed_years(v: Option<&Value>) -> Option<i32> {
    years_f64(v).map(|years| years.floor() as i32)
}

/// Whether a FHIR R4 Range carries OwnHealth's explicit sub-year (< 1 year / age 0) marker.
/// External unmarked ranges like [0 a, 1 a] are inclusive in FHIR and keep their previous handling.
fn is_marked_sub_year_range(v: Option<&Value>) -> bool {
    let Some(v) = v else {
        return false;
    };
    years_f64(v.get("low")) == Some(0.0)
        && years_f64(v.get("high")) == Some(1.0)
        && list(Some(v), "extension").iter().any(|e| {
            e.get("url").and_then(Value::as_str) == Some(family::SUB_YEAR_AGE_EXTENSION)
                && e.get("valueBoolean").and_then(Value::as_bool) == Some(true)
        })
}

/// Check a relative read from a file. A death age in years rounds as in 1.0.4; when the dates rule
/// the rounded age out, the completed years may still fit them.
fn normalized_with_completed_age(m: &MemberIn, completed: Option<i32>) -> ownhealth_core::Result<MemberIn> {
    match m.clone().normalized() {
        Err(_) if completed.is_some() && completed != m.death_age => {
            let mut m = m.clone();
            m.death_age = completed;
            m.normalized()
        }
        result => result,
    }
}

/// A file 1.0.4 could read always imports. When this release's date checks rule the relative out,
/// the fields they added give way, one at a time, and the relative keeps what 1.0.4 stored: first
/// the death date goes, then the birth date below its year, and last the relative is read as 1.0.4
/// read it (its birth year, an age at death in years, without comparing the two). The received
/// resource keeps every dropped value. Anything 1.0.4 also refused stays unmapped.
fn normalized_from_file(
    mut m: MemberIn,
    completed: Option<i32>,
    legacy_born_year: Option<i32>,
    legacy_death_age: Option<i32>,
) -> ownhealth_core::Result<MemberIn> {
    let refused = match normalized_with_completed_age(&m, completed) {
        Ok(m) => return Ok(m),
        Err(e) => e,
    };
    if m.death_date.is_some() {
        m.death_date = None;
        m.death_precision = None;
        if let Ok(m) = normalized_with_completed_age(&m, completed) {
            return Ok(m);
        }
    }
    // A birth date the mapper kept is a valid ISO date, so its first four characters are its year.
    let born_year = m
        .born_date
        .as_deref()
        .filter(|d| d.len() > 4)
        .and_then(|d| d.get(..4))
        .and_then(|y| y.parse().ok());
    if born_year.is_some() {
        m.born_date = None;
        m.born_precision = None;
        m.born_year = born_year;
        if let Ok(m) = normalized_with_completed_age(&m, completed) {
            return Ok(m);
        }
    }
    m.born_date = None;
    m.born_precision = None;
    m.born_year = legacy_born_year;
    m.death_age = legacy_death_age;
    m.queued_before_dates = true;
    m.normalized().map_err(|_| refused)
}

/// FamilyMemberHistory -> one relative. The relationship must be an HL7 v3 RoleCode family code we
/// draw. A condition uses the declared OwnHealth kind, a matching SNOMED code or its concept text.
pub fn family_member_history(r: &Value, profile_id: Uuid) -> Mapped {
    if status(r).as_deref() == Some("entered-in-error") {
        return skip("status_entered-in-error");
    }
    if not_current(r) {
        return skip("lifecycle_not_current");
    }
    let Ok(cat) = family::catalog() else {
        return unmapped("family data not loaded");
    };
    let code = list(r.get("relationship"), "coding")
        .iter()
        .filter(|c| c.get("system").and_then(Value::as_str) == Some(family::ROLE_CODE))
        .find_map(|c| {
            c.get("code")
                .and_then(Value::as_str)
                .filter(|c| cat.relationship(c).is_some())
        });
    let Some(code) = code else {
        return unmapped("FamilyMemberHistory with a relationship we do not draw");
    };
    let mut m = MemberIn::new(profile_id, code);
    m.display_name = get_truthy(Some(r), "name").map(text_of);
    m.sex_at_birth = list(r.get("sex"), "coding")
        .iter()
        .find_map(|c| match c.get("code").and_then(Value::as_str)? {
            s @ ("female" | "male" | "unknown") => Some(s.to_string()),
            "other" => Some("unknown".into()),
            _ => None,
        });
    let iso_date = |value: Option<&Value>| {
        value.and_then(Value::as_str).and_then(|s| {
            let s = s.trim();
            family::date_precision(s).map(|_| s.to_owned())
        })
    };
    // The birth year as 1.0.4 read it: the first four characters of bornDate, else of the start of
    // bornPeriod. A bornDate that is not a valid date (such as `1940-13`) still gives its year.
    let legacy_born_year: Option<i32> = r
        .get("bornDate")
        .or_else(|| r.get("bornPeriod").and_then(|p| p.get("start")))
        .and_then(Value::as_str)
        .and_then(|s| s.get(..4))
        .and_then(|y| y.parse().ok());
    // The age at death as 1.0.4 read it: an age in years, rounded.
    let legacy_death_age = age_years(r.get("deceasedAge"))
        .filter(|&(_, in_years)| in_years)
        .map(|(years, _)| years.round() as i32);
    m.born_date = iso_date(r.get("bornDate").or_else(|| r.get("bornString")));
    m.death_date = iso_date(r.get("deceasedDate").or_else(|| r.get("deceasedString")));
    if m.born_date.is_none() {
        m.born_year = legacy_born_year;
    }
    m.death_age = years(r.get("deceasedAge")).or_else(|| is_marked_sub_year_range(r.get("deceasedRange")).then_some(0));
    family::read_member_notes(&mut m, list(Some(r), "note"));
    m.deceased = m.death_age.is_some()
        || r.get("deceasedBoolean").and_then(Value::as_bool).unwrap_or(false)
        || ["deceasedAge", "deceasedDate", "deceasedString", "deceasedRange"]
            .iter()
            .any(|k| truthy(r.get(*k)));
    for c in list(Some(r), "condition") {
        let (code_system, code) = first_coding(c.get("code"), Some(SNOMED));
        let mut text = concept_text(c.get("code")).filter(|t| !t.is_empty());
        let declared_kind = list(Some(c), "extension")
            .iter()
            .filter(|e| e.get("url").and_then(Value::as_str) == Some(family::CONDITION_KIND_EXTENSION))
            .filter_map(|e| e.get("valueString").and_then(Value::as_str))
            .find_map(|kind| cat.condition(kind));
        let known = declared_kind.or_else(|| match (code_system.as_deref(), code.as_deref()) {
            (Some("snomed"), Some(code)) => cat.kind_for_code(code),
            _ => None,
        });
        let label_matches = known.is_some_and(|k| k.kind != "other" && text.as_deref() == Some(k.fhir_text()));
        let (detail, source_note) =
            family::read_condition_notes(list(Some(c), "note"), declared_kind.is_some() && label_matches);
        if label_matches {
            text = detail;
        }
        // 1.0.4 ignored this element, so a value that is not a boolean is ignored, not refused.
        let contributed_to_death = c.get("contributedToDeath").and_then(Value::as_bool);
        let kind = known.map_or("other", |k| k.kind.as_str());
        if kind == "other" && text.is_none() {
            return unmapped("FamilyMemberHistory condition without a code or text");
        }
        let approx = c
            .get("onsetString")
            .and_then(Value::as_str)
            .and_then(|s| s.trim().strip_prefix(family::APPROX))
            .and_then(|n| n.trim().parse::<i32>().ok());
        let exact_onset =
            years(c.get("onsetAge")).or_else(|| is_marked_sub_year_range(c.get("onsetRange")).then_some(0));
        let range = c.get("onsetRange").and_then(|r| years(r.get("low")));
        let (onset_age, onset_approx) = match (exact_onset, approx.or(range)) {
            (Some(a), _) => (Some(a), false),
            (None, Some(a)) => (Some(a), true),
            _ => (None, false),
        };
        m.conditions.push(FamilyCondition {
            kind: kind.into(),
            text,
            code_system,
            code,
            onset_age,
            onset_approx,
            source_note,
            contributed_to_death,
        });
    }
    m.sensitivity = sensitivity(r);
    m.restricted = family::restricted(r);
    m.fhir = Some(r.clone());
    m.from_file = true;
    // An age at onset above the relative's age is the condition's fault, not the dates': it is
    // dropped and flagged, so the relative waits in review with every date the file holds.
    m.drop_late_onsets = true;
    match normalized_from_file(
        m,
        completed_years(r.get("deceasedAge")),
        legacy_born_year,
        legacy_death_age,
    ) {
        Ok(m) => {
            let checks = m
                .late_onsets
                .iter()
                .map(|(onset, age)| Check {
                    detail: Some(format!("age at onset {onset} is above the relative's age ({age})")),
                    ..Check::fail("conditions.onset_age", "implausible")
                })
                .collect();
            Mapped::Family {
                member: Box::new(m),
                checks,
            }
        }
        Err(e) => unmapped(format!("FamilyMemberHistory not readable: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The precision of an Observation describes its `effective*` value only when that value parsed.
    /// A time taken from `issued` instead states nothing about the measurement's timing.
    #[test]
    fn observation_precision_comes_only_from_a_parsed_effective_time() {
        use ownhealth_core::observations::EffectivePrecision;
        let issued = "2026-06-03T09:15:00+02:00";
        let precision_and_time = |effective: &str| {
            let r = json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
                "effectiveDateTime": effective,
                "issued": issued,
                "valueQuantity": {"value": 95, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
            });
            match observation(&r) {
                Mapped::Observations(rows) => (
                    rows[0]
                        .timing
                        .map_or(EffectivePrecision::Unspecified, |t| t.precision()),
                    rows[0].effective_at,
                ),
                other => panic!("{other:?}"),
            }
        };
        let at = |s: &str| DateTime::parse_from_rfc3339(s).ok();
        // controls: a parsed time is exact, a parsed date is a date
        assert_eq!(
            precision_and_time("2026-06-02T08:00:00+02:00"),
            (EffectivePrecision::Exact, at("2026-06-02T08:00:00+02:00"))
        );
        assert_eq!(precision_and_time("2026-06-02").0, EffectivePrecision::Date);
        // an offset the record cannot keep: the instant stays, its timing is unstated
        for (odd, utc) in [
            ("2026-06-02T08:00:00+15:00", "2026-06-01T17:00:00Z"),
            ("2026-06-02T08:00:00+01:00:30", "2026-06-02T06:59:30Z"),
        ] {
            let (precision, time) = precision_and_time(odd);
            assert_eq!(precision, EffectivePrecision::Unspecified, "{odd}");
            assert_eq!(time.map(|t| t.to_utc()), at(utc).map(|t| t.to_utc()), "{odd}");
        }
        // a time or a date that does not parse falls back to `issued`, with no stated timing
        for bad in [
            "2026-13-45T99:00:00Z",
            "not a real timestamp",
            "2026-02-30",
            "02/06/2026",
        ] {
            assert_eq!(
                precision_and_time(bad),
                (EffectivePrecision::Unspecified, at(issued)),
                "{bad}"
            );
        }
    }

    #[test]
    fn smart_name_keeps_non_ascii_letters_and_initials() {
        let born = NaiveDate::from_ymd_opt(1990, 2, 3);
        let verifies = |profile, surname| {
            let patient = json!({
                "name": [{"given": ["Sam"], "family": surname}],
                "birthDate": "1990-02-03",
            });
            smart_patient_identity(&patient, profile, born) == PatientIdentity::Verified
        };
        assert_eq!(
            [
                verifies("Sam 李", "王"),
                verifies("Sam Иванов", "Петров"),
                verifies("Sam Ξένος", "Δήμος"),
                verifies("Sam करण", "किरण"),
                verifies("Sam 李", "李"),
                verifies("Sam иванов", "Иванов"),
                verifies("Sam ξενος", "ΞΈΝΟΣ"),
                verifies("Sam Nuñez", "Núñez"),
                verifies("Sam 2", "3"),
                verifies("Sam 2", "2"),
            ],
            [false, false, false, false, true, true, true, true, false, true]
        );
    }

    /// `text` renders the whole name: it never adds parts to a structured name, and it counts only
    /// when the HumanName has no given or family part.
    #[test]
    fn smart_name_checks_the_structured_name_or_the_text_never_both_together() {
        let born = NaiveDate::from_ymd_opt(1990, 2, 3);
        let identity = |name: Value| {
            let patient = json!({"name": [name], "birthDate": "1990-02-03"});
            smart_patient_identity(&patient, "Sam Rivera", born)
        };
        assert_eq!(
            identity(json!({"given": ["Alex"], "family": "Rivera", "text": "Sam"})),
            PatientIdentity::Mismatch
        );
        assert_eq!(
            identity(json!({"family": "Rivera", "text": "Sam Rivera"})),
            PatientIdentity::Unverified
        );
        assert_eq!(
            identity(json!({"given": ["Sam"], "family": "Rivera", "text": "Alex"})),
            PatientIdentity::Verified
        );
        assert_eq!(identity(json!({"text": "Sam Rivera"})), PatientIdentity::Verified);
    }

    #[test]
    fn smart_name_requires_at_least_one_letter() {
        let born = NaiveDate::from_ymd_opt(1990, 2, 3);
        for name in ["李", "Мир", "Ίρις"] {
            let patient = json!({"name": [{"text": name}], "birthDate": "1990-02-03"});
            assert_eq!(
                smart_patient_identity(&patient, name, born),
                PatientIdentity::Verified,
                "{name}"
            );
        }
        for name in ["🌀", "123", "́"] {
            let patient = json!({"name": [{"text": name}], "birthDate": "1990-02-03"});
            assert_eq!(
                smart_patient_identity(&patient, name, born),
                PatientIdentity::Unverified,
                "{name}"
            );
        }
    }

    /// An IPS "no information" medicine is skipped whether it is inline or a referenced Medication.
    #[test]
    fn a_referenced_no_information_medicine_is_skipped() {
        let none = json!({"coding": [{"system": ABSENT_UNKNOWN, "code": "no-medication-info"}]});
        let med = json!({"resourceType": "Medication", "id": "m", "code": none});
        for status in ["active", "unknown"] {
            let r = json!({
                "resourceType": "MedicationStatement",
                "status": status,
                "medicationReference": {"reference": "#m"}
            });
            let got = medication(&r, Uuid::nil(), |_| Some(&med));
            assert!(matches!(&got, Mapped::Skip(why) if why == "absent_unknown"), "{status}");
        }
    }

    #[test]
    fn a_re_imported_export_keeps_the_recorded_decision() {
        let ext = json!([{"url": ownhealth_core::fhir::DECISION_EXTENSION, "extension": [
            {"url": "code", "valueCode": "do_not_repurchase"},
            {"url": "reason", "valueString": "Upset stomach"},
            {"url": "date", "valueDate": "2026-04-02"}
        ]}]);
        let r = json!({
            "resourceType": "MedicationStatement",
            "status": "active",
            "medicationCodeableConcept": {"text": "Iron bisglycinate"},
            "extension": ext
        });
        let Mapped::Record { record, .. } = medication(&r, Uuid::nil(), |_| None) else {
            panic!("not mapped");
        };
        let RecordIn::Medication(m) = *record else {
            panic!("not a medicine");
        };
        assert_eq!(
            (m.decision.as_deref(), m.decision_reason.as_deref(), m.decision_on),
            (
                Some("do_not_repurchase"),
                Some("Upset stomach"),
                NaiveDate::from_ymd_opt(2026, 4, 2)
            )
        );
        // a code we do not know is no decision
        let mut odd = r.clone();
        odd["extension"][0]["extension"][0]["valueCode"] = json!("buy_more");
        let Mapped::Record { record, .. } = medication(&odd, Uuid::nil(), |_| None) else {
            panic!("not mapped");
        };
        let RecordIn::Medication(m) = *record else {
            panic!("not a medicine");
        };
        assert_eq!((m.decision, m.decision_reason), (None, None));
        // an earlier version in the export, with its earlier decision, is not a second medicine
        let mut old = r.clone();
        old["meta"] = json!({"tag": [{"system": "urn:ownhealth:lifecycle", "code": "superseded"}]});
        assert_eq!(medication(&old, Uuid::nil(), |_| None), skip("lifecycle_not_current"));
    }

    #[test]
    fn a_death_age_in_months_still_marks_the_relative_deceased() {
        let r = json!({
            "resourceType": "FamilyMemberHistory",
            "status": "completed",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "BRO"}]},
            "deceasedAge": {"value": 3, "unit": "mo", "code": "mo"}
        });
        let Mapped::Family { member, .. } = family_member_history(&r, Uuid::nil()) else {
            panic!("not mapped");
        };
        assert_eq!((member.deceased, member.death_age), (true, Some(0)));
    }

    /// An age in years rounds as in 1.0.4; an age in months or days counts completed years.
    #[test]
    fn fhir_ages_in_years_round_smaller_units_floor_and_negatives_are_rejected() {
        let map_age = |age: Value| {
            let r = json!({
                "resourceType": "FamilyMemberHistory",
                "status": "completed",
                "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "BRO"}]},
                "deceasedAge": age,
            });
            let Mapped::Family { member, .. } = family_member_history(&r, Uuid::nil()) else {
                panic!("not mapped");
            };
            (member.deceased, member.death_age)
        };
        assert_eq!(
            map_age(json!({"value": 18, "unit": "mo", "code": "mo"})),
            (true, Some(1))
        );
        assert_eq!(
            map_age(json!({"value": 400, "unit": "d", "code": "d"})),
            (true, Some(1))
        );
        assert_eq!(
            map_age(json!({"value": 0.75, "unit": "a", "code": "a"})),
            (true, Some(1))
        );
        assert_eq!(
            map_age(json!({"value": 9, "unit": "mo", "code": "mo"})),
            (true, Some(0))
        );
        assert_eq!(map_age(json!({"value": -1, "unit": "a", "code": "a"})), (true, None));
        assert_eq!(map_age(json!({"value": -6, "unit": "mo", "code": "mo"})), (true, None));
        assert_eq!(map_age(json!({"value": -10, "unit": "d", "code": "d"})), (true, None));
    }

    /// Neonatal bands sent in days, weeks, hours and fractional years land each of the first 60 days
    /// of life in the band its count says: `28 d` and `4 wk` both hold on day 28 and not on day 29,
    /// `1 wk` on day 7, `2 wk` on day 14. The bounds are stored exactly, never through years.
    #[test]
    fn neonatal_age_bands_place_every_day_of_the_first_sixty_exactly() {
        use chrono::Days;
        let q = |value: Value, code: &str| json!({"value": value, "unit": code, "system": "http://unitsofmeasure.org", "code": code});
        let band = |low: Option<Value>, high: Option<Value>, n: i64| {
            let mut age = json!({});
            if let Some(l) = low {
                age["low"] = l;
            }
            if let Some(h) = high {
                age["high"] = h;
            }
            let applies = sent_applies(&json!({"age": age})).expect("readable ages");
            normalize::RefRange {
                low: None,
                high: Some(Decimal::from(n)),
                text: String::new(),
                applies_to: Value::Object(applies),
                low_inclusive: true,
                high_inclusive: true,
                text_code: None,
            }
        };
        // a named set of bands, and the band each day of life falls in
        type Set = (&'static str, Vec<normalize::RefRange>, fn(u64) -> i64);
        let sets: [Set; 4] = [
            (
                "days",
                vec![
                    band(None, Some(q(json!(28), "d")), 1),
                    band(Some(q(json!(29), "d")), None, 2),
                ],
                |n| if n <= 28 { 1 } else { 2 },
            ),
            (
                "weeks",
                vec![
                    band(None, Some(q(json!(1), "wk")), 1),
                    band(Some(q(json!(8), "d")), Some(q(json!(2), "wk")), 2),
                    band(Some(q(json!(15), "d")), Some(q(json!(4), "wk")), 3),
                    band(Some(q(json!(29), "d")), Some(q(json!(9), "wk")), 4),
                ],
                |n| match n {
                    0..=7 => 1,
                    8..=14 => 2,
                    15..=28 => 3,
                    _ => 4,
                },
            ),
            (
                "hours",
                vec![
                    band(None, Some(q(json!(48), "h")), 1),
                    band(Some(q(json!(49), "h")), None, 2),
                ],
                |n| if n <= 2 { 1 } else { 2 },
            ),
            (
                // 0.1 a is 36.525 days
                "fraction of a year",
                vec![
                    band(None, Some(q(json!(0.1), "a")), 1),
                    band(Some(q(json!(37), "d")), None, 2),
                ],
                |n| if n <= 36 { 1 } else { 2 },
            ),
        ];
        let born = NaiveDate::from_ymd_opt(2026, 1, 31).expect("date");
        for (name, bands, want) in &sets {
            for n in 0..=60u64 {
                let age = normalize::Age::on(born, born + Days::new(n)).expect("born before the date");
                let picked = normalize::pick_range_at(bands, None, Some(&age)).and_then(|r| r.high);
                assert_eq!(picked, Some(Decimal::from(want(n))), "{name} band on day {n}");
            }
        }
        // the stored keys and numbers, exactly as sent
        let applies = sent_applies(&json!({"age": {"low": q(json!(29), "d"), "high": q(json!(4), "wk")}}))
            .expect("readable ages");
        assert_eq!(Value::Object(applies), json!({"age_min_days": 29, "age_max_days": 28}));
    }

    /// An age at onset above the age the relative reached is the condition's fault: the onset goes
    /// and a failed check holds the relative in review, with the birth and death dates the file
    /// holds. Dropping the death date instead would let the onset pass against today's age.
    #[test]
    fn an_onset_above_the_relative_s_age_is_flagged_and_keeps_the_dates() {
        let r = json!({
            "resourceType": "FamilyMemberHistory",
            "status": "completed",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "FTH"}]},
            "bornDate": "1930-06-15",
            "deceasedDate": "2000-06-15",
            "condition": [{"code": {"coding": [{"system": SNOMED, "code": "22298006"}]},
                           "onsetAge": {"value": 80, "unit": "a", "code": "a"}}],
        });
        let Mapped::Family { member, checks } = family_member_history(&r, Uuid::nil()) else {
            panic!("not mapped");
        };
        assert_eq!(member.born_date.as_deref(), Some("1930-06-15"));
        assert_eq!(member.death_date.as_deref(), Some("2000-06-15"));
        assert_eq!(member.death_age, Some(70));
        assert_eq!(member.conditions.first().map(|c| c.onset_age), Some(None));
        assert_eq!(
            checks
                .iter()
                .map(|c| (c.name.as_str(), c.ok, c.reason.as_deref()))
                .collect::<Vec<_>>(),
            vec![("conditions.onset_age", false, Some("implausible"))]
        );
        // an onset within the relative's age passes as it came, with no check
        let mut ok = r.clone();
        ok["condition"][0]["onsetAge"]["value"] = json!(60);
        let Mapped::Family { member, checks } = family_member_history(&ok, Uuid::nil()) else {
            panic!("not mapped");
        };
        assert_eq!(member.conditions.first().and_then(|c| c.onset_age), Some(60));
        assert!(checks.is_empty());
    }

    /// FHIR R4's common age units include weeks, hours and minutes: the same age in any of them
    /// maps to the same completed years, for a death age and for a condition's onset.
    #[test]
    fn an_age_in_weeks_hours_or_minutes_matches_the_same_age_in_days() {
        let mapped = |age: Value| {
            let r = json!({
                "resourceType": "FamilyMemberHistory",
                "status": "completed",
                "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "BRO"}]},
                "deceasedAge": age,
                "condition": [{"code": {"coding": [{"system": "http://snomed.info/sct", "code": "22298006"}]}, "onsetAge": age}],
            });
            let Mapped::Family { member, .. } = family_member_history(&r, Uuid::nil()) else {
                panic!("not mapped");
            };
            (member.death_age, member.conditions.first().and_then(|c| c.onset_age))
        };
        let days = mapped(json!({"value": 21, "unit": "d", "code": "d"}));
        assert_eq!(days, (Some(0), Some(0)));
        for age in [
            json!({"value": 3, "unit": "wk", "code": "wk"}),
            json!({"value": 504, "unit": "h", "code": "h"}),
            json!({"value": 30240, "unit": "min", "code": "min"}),
        ] {
            assert_eq!(mapped(age.clone()), days, "{age}");
        }
        assert_eq!(
            mapped(json!({"value": 60, "unit": "wk", "code": "wk"})),
            mapped(json!({"value": 420, "unit": "d", "code": "d"}))
        );
    }

    /// A resource that 1.0.4 could read maps to the relative 1.0.4 stored. The expected values are
    /// 1.0.4's: an age in years rounds (onset 42.8 is 43, a range from 59.6 is 60, death at 80.5 is
    /// 81, at 79.6 is 80), and the deceased flag is what the resource states, whatever a condition
    /// says about contributing to death. A contributedToDeath that is not a boolean is ignored.
    #[test]
    fn a_resource_without_this_release_s_fields_maps_as_in_1_0_4() {
        let mi = json!({"coding": [{"system": SNOMED, "code": "22298006"}]});
        let cases = [
            (
                json!({"relationship": {"coding": [{"system": family::ROLE_CODE, "code": "FTH"}]},
                       "condition": [{"code": mi, "onsetAge": {"value": 42.8, "unit": "a"},
                                      "contributedToDeath": true}]}),
                (None, false, None, vec![(Some(43), false)]),
            ),
            (
                json!({"relationship": {"coding": [{"system": family::ROLE_CODE, "code": "MTH"}]},
                       "deceasedAge": {"value": 80.5, "code": "a"},
                       "condition": [{"code": {"text": "Fictional condition"},
                                      "onsetRange": {"low": {"value": 59.6, "unit": "a"}}}]}),
                (None, true, Some(81), vec![(Some(60), true)]),
            ),
            (
                json!({"relationship": {"coding": [{"system": family::ROLE_CODE, "code": "BRO"}]},
                       "deceasedBoolean": false,
                       "condition": [{"code": mi, "onsetAge": {"value": 51.5, "code": "a"},
                                      "contributedToDeath": "yes"}]}),
                (None, false, None, vec![(Some(52), false)]),
            ),
            (
                json!({"relationship": {"coding": [{"system": family::ROLE_CODE, "code": "MGRMTH"}]},
                       "bornDate": "1940-05-01", "deceasedAge": {"value": 79.6, "unit": "yr"}}),
                (Some(1940), true, Some(80), vec![]),
            ),
        ];
        for (mut resource, v1_0_4) in cases {
            resource["resourceType"] = json!("FamilyMemberHistory");
            resource["status"] = json!("completed");
            let Mapped::Family { member, .. } = family_member_history(&resource, Uuid::nil()) else {
                panic!("not mapped: {resource}");
            };
            let onsets: Vec<_> = member
                .conditions
                .iter()
                .map(|c| (c.onset_age, c.onset_approx))
                .collect();
            assert_eq!(
                (member.born_year, member.deceased, member.death_age, onsets),
                v1_0_4,
                "{resource}"
            );
        }
    }

    /// Map a FamilyMemberHistory of a father with `fields`, as (birth year, deceased, death age,
    /// birth date, death date).
    fn father_from_file(fields: Value) -> (Option<i32>, bool, Option<i32>, Option<String>, Option<String>) {
        let mut resource = fields;
        resource["resourceType"] = json!("FamilyMemberHistory");
        resource["status"] = json!("completed");
        resource["relationship"] = json!({"coding": [{"system": family::ROLE_CODE, "code": "FTH"}]});
        let Mapped::Family { member, .. } = family_member_history(&resource, Uuid::nil()) else {
            panic!("not mapped: {resource}");
        };
        (
            member.born_year,
            member.deceased,
            member.death_age,
            member.born_date,
            member.death_date,
        )
    }

    /// A file 1.0.4 could read imports even when the years since the birth date rule out its age at
    /// death. The relative keeps what 1.0.4 stored (the birth year and the age at death in years),
    /// and the new fields that disagree are left out: a death date that contradicts the age, and a
    /// death age in months, which 1.0.4 did not read. A person typing the same facts is refused.
    #[test]
    fn a_death_age_the_dates_rule_out_still_maps_as_in_1_0_4() {
        let cases = [
            (
                json!({"bornDate": "2000", "deceasedAge": {"value": 80, "unit": "a"}}),
                (Some(2000), true, Some(80), Some("2000".into()), None),
            ),
            (
                json!({"bornDate": "1940-05-01", "deceasedDate": "2020-01-01",
                       "deceasedAge": {"value": 50, "unit": "a"}}),
                (Some(1940), true, Some(50), Some("1940-05-01".into()), None),
            ),
            (
                json!({"bornDate": "2000", "deceasedAge": {"value": 960, "unit": "mo"}}),
                (Some(2000), true, None, Some("2000".into()), None),
            ),
        ];
        for (fields, v1_0_4) in cases {
            assert_eq!(father_from_file(fields.clone()), v1_0_4, "{fields}");
        }
        let mut typed = MemberIn::new(Uuid::nil(), "FTH");
        typed.born_year = Some(2000);
        typed.death_age = Some(80);
        assert!(typed.normalized().is_err());
    }

    /// A malformed bornDate gives its year, as 1.0.4 read it; the precise date is simply absent. A
    /// person typing the same date is refused.
    #[test]
    fn a_malformed_born_date_still_gives_its_year_as_in_1_0_4() {
        assert_eq!(
            father_from_file(json!({"bornDate": "1940-13"})),
            (Some(1940), false, None, Some("1940".into()), None)
        );
        assert_eq!(
            father_from_file(json!({"bornDate": "1940-02-30", "deceasedAge": {"value": 79.6, "unit": "a"}})),
            (Some(1940), true, Some(80), Some("1940".into()), None)
        );
        let mut typed = MemberIn::new(Uuid::nil(), "FTH");
        typed.born_date = Some("1940-13".into());
        assert!(typed.normalized().is_err());
    }

    /// A coded condition's detail comes from its note when the text is the kind's own name (our
    /// export), and from the text when that says more (an older export, another system).
    #[test]
    fn a_coded_condition_keeps_its_detail_from_the_note_or_the_text() {
        let cond = |code: Value| {
            let mut r = json!({
                "resourceType": "FamilyMemberHistory",
                "status": "completed",
                "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "MTH"}]},
                "condition": [{"code": {"coding": [{"system": SNOMED, "code": "363346000"}]}}]
            });
            r["condition"][0] = code;
            let Mapped::Family { member, .. } = family_member_history(&r, Uuid::nil()) else {
                panic!("not mapped");
            };
            let c = &member.conditions[0];
            (c.kind.clone(), c.text.clone())
        };
        let coding = json!([{"system": SNOMED, "code": "363346000"}]);
        let marker = json!([{"url": family::CONDITION_KIND_EXTENSION, "valueString": "cancer_other"}]);
        let ours = json!({"code": {"coding": coding, "text": "cancer (other site)"},
                          "extension": marker, "note": [{"text": "lung"}]});
        assert_eq!(cond(ours), ("cancer_other".into(), Some("lung".into())));
        let older = json!({"code": {"coding": coding, "text": "lung"}});
        assert_eq!(cond(older), ("cancer_other".into(), Some("lung".into())));
        let plain = json!({"code": {"coding": coding, "text": "cancer (other site)"}});
        assert_eq!(cond(plain), ("cancer_other".into(), None));
        // a blank note is skipped, not taken as the detail
        let blank = json!({"code": {"coding": coding, "text": "cancer (other site)"},
                           "extension": marker, "note": [{"text": "   "}, {"text": "lung"}]});
        assert_eq!(cond(blank), ("cancer_other".into(), Some("lung".into())));
        // A marked export keeps its kind even when the clinical code is from another system.
        let mut relative = MemberIn::new(Uuid::nil(), "MTH");
        relative.conditions.push(FamilyCondition {
            kind: "cancer_other".into(),
            text: Some("lung".into()),
            code_system: Some("icd10".into()),
            code: Some("C34.9".into()),
            onset_age: None,
            onset_approx: false,
            ..FamilyCondition::default()
        });
        let exported = family::fhir(&relative).expect("exported");
        assert_eq!(
            cond(exported["condition"][0].clone()),
            ("cancer_other".into(), Some("lung".into()))
        );
        // an exported other carries no code, so a text that is a catalog name stays other with that text
        let other = json!({"code": {"text": "asthma"}});
        assert_eq!(cond(other), ("other".into(), Some("asthma".into())));
    }

    #[test]
    fn an_exported_other_with_an_icd_code_keeps_its_kind_and_detail() {
        let mut relative = MemberIn::new(Uuid::nil(), "MTH");
        let condition = FamilyCondition {
            kind: "other".into(),
            text: Some("asthma".into()),
            code_system: Some("icd10".into()),
            code: Some("J45.9".into()),
            onset_age: None,
            onset_approx: false,
            ..FamilyCondition::default()
        };
        relative.conditions.push(condition.clone());
        let exported = family::fhir(&relative).expect("exported");
        let Mapped::Family { member, .. } = family_member_history(&exported, Uuid::nil()) else {
            panic!("not mapped");
        };
        assert_eq!(member.conditions, [condition]);
    }

    #[test]
    fn a_long_external_note_stays_in_fhir_without_blocking_the_coded_condition() {
        let r = json!({
            "resourceType": "FamilyMemberHistory",
            "status": "completed",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "MTH"}]},
            "condition": [{
                "code": {"coding": [{"system": SNOMED, "code": "195967001"}], "text": "asthma"},
                "note": [{"text": "é".repeat(221)}]
            }]
        });
        let mapped = family_member_history(&r, Uuid::nil());
        let Mapped::Family { member, .. } = mapped else {
            panic!("not mapped: {mapped:?}");
        };
        let condition = &member.conditions[0];
        assert_eq!(condition.kind, "asthma");
        assert_eq!(condition.code.as_deref(), Some("195967001"));
        assert_eq!(condition.text, None);
        assert_eq!(member.fhir, Some(r));
    }

    #[test]
    fn an_external_bundle_keeps_its_clinical_codings_and_annotations() {
        let relative = json!({
            "resourceType": "FamilyMemberHistory",
            "status": "completed",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "MTH"}]},
            "condition": [
                {
                    "code": {"coding": [{"system": "http://hl7.org/fhir/sid/icd-10", "code": "J45.9"}],
                             "text": "asthma"},
                    "note": [{"text": "Diagnosed in childhood"}]
                },
                {
                    "code": {"coding": [{"system": SNOMED, "code": "195967001"}], "text": "asthma"},
                    "note": [{"text": "é".repeat(221)}]
                }
            ]
        });
        let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [{"resource": relative}]});
        let bytes = serde_json::to_vec(&bundle).expect("serialize the external bundle");
        let (_, entries) = super::super::read_entries(&bytes, false).expect("read the external bundle");
        let Mapped::Family { member, .. } = family_member_history(&entries[0].resource, Uuid::nil()) else {
            panic!("not mapped");
        };
        let [icd, snomed] = member.conditions.as_slice() else {
            panic!("expected both conditions");
        };
        assert_eq!(
            (
                icd.kind.as_str(),
                icd.text.as_deref(),
                icd.code_system.as_deref(),
                icd.code.as_deref()
            ),
            ("other", Some("asthma"), Some("icd10"), Some("J45.9"))
        );
        assert_eq!(
            (
                snomed.kind.as_str(),
                snomed.text.as_deref(),
                snomed.code_system.as_deref(),
                snomed.code.as_deref()
            ),
            ("asthma", None, Some("snomed"), Some("195967001"))
        );
        assert_eq!(member.fhir, Some(relative));
    }

    #[test]
    fn an_hl7_label_our_exact_tags_do_not_cover_is_kept() {
        let r = json!({
            "resourceType": "FamilyMemberHistory",
            "status": "completed",
            "meta": {
                "security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}],
                "tag": [{"system": family::SENSITIVITY_TAG, "code": "reproductive"}]
            },
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "MTH"}]}
        });
        let Mapped::Family { member, .. } = family_member_history(&r, Uuid::nil()) else {
            panic!("not mapped");
        };
        assert_eq!(member.sensitivity, ["mental_health", "reproductive"]);
    }

    /// An IPS "no information about ..." entry says a list is empty: it never becomes a row, and a
    /// MedicationStatement of status unknown is not left unprojected for it.
    #[test]
    fn an_ips_no_information_entry_is_skipped_not_imported() {
        let no = |code: &str| json!({"coding": [{"system": ABSENT_UNKNOWN, "code": code}]});
        let pid = Uuid::nil();
        for m in [
            condition(
                &json!({"resourceType": "Condition", "code": no("no-problem-info")}),
                pid,
            ),
            allergy(
                &json!({"resourceType": "AllergyIntolerance", "code": no("no-allergy-info")}),
                pid,
            ),
            immunization(
                &json!({"resourceType": "Immunization", "status": "completed", "vaccineCode": no("no-immunization-info")}),
                pid,
            ),
            procedure(
                &json!({"resourceType": "Procedure", "status": "completed", "code": no("no-procedure-info")}),
                pid,
            ),
            medication(
                &json!({"resourceType": "MedicationStatement", "status": "unknown", "medicationCodeableConcept": no("no-medication-info")}),
                pid,
                |_| None,
            ),
        ] {
            assert_eq!(m, Mapped::Skip("absent_unknown".into()));
        }
        // a real code from another system still maps
        let m = condition(
            &json!({"resourceType": "Condition", "code": {"coding": [{"system": SNOMED, "code": "38341003"}]}}),
            pid,
        );
        assert!(matches!(m, Mapped::Record { .. }), "{m:?}");
    }

    #[test]
    fn sdv_imports_as_sexual_health_not_reproductive() {
        let r = json!({"meta": {"security": [{"code": "SDV"}]}});
        assert_eq!(sensitivity(&r), ["sexual_health"]);
    }

    #[test]
    fn loinc_check_digit() {
        for (code, ok) in [
            (Some("718-7"), true),
            (Some("13457-7"), true),
            (Some("4548-4"), true),
            (Some("2345-8"), false),
            (Some("2345"), false),
            (None, false),
        ] {
            assert_eq!(loinc_valid(code), ok, "{code:?}");
        }
    }

    #[test]
    fn match_patient_rules() {
        let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd);
        let pat = json!({"name": [{"given": ["Lucia"], "family": "Rivera"}], "birthDate": "2017-06-21"});
        assert_eq!(match_patient(Some(&pat), "Lucía Rivera", d(2017, 6, 21)), "matched"); // accents ignored
        assert_eq!(match_patient(Some(&pat), "Lucía Rivera", d(2017, 6, 22)), "mismatch");
        let names = json!({"name": pat["name"]});
        assert_eq!(match_patient(Some(&names), "Lucía Rivera", d(2017, 6, 21)), "hinted");
        let dob = json!({"birthDate": "2017-06-21"});
        assert_eq!(match_patient(Some(&dob), "Lucía Rivera", d(2017, 6, 21)), "hinted");
        let other = json!({"name": [{"family": "Ortega"}]});
        assert_eq!(match_patient(Some(&other), "Lucía Rivera", None), "mismatch");
        assert_eq!(match_patient(None, "Lucía Rivera", None), "missing");
    }

    /// An imported diagnosis or medicine whose end is before its start keeps its start, drops the end
    /// (from the columns and from the stored resource) and waits in review, as a visit does: the
    /// record models refuse the pair, so the import never stores it.
    #[test]
    fn a_reversed_condition_or_medicine_end_is_dropped_for_review() {
        let pid = Uuid::nil();
        let cond = json!({"resourceType": "Condition", "code": {"text": "Asthma", "coding": [{"system": SNOMED, "code": "195967001"}]},
                          "onsetDateTime": "2020-02-01", "abatementDateTime": "2019-01-01"});
        let Mapped::Record { record, checks } = condition(&cond, pid) else {
            panic!("a condition")
        };
        let RecordIn::Condition(c) = *record else {
            panic!("a condition")
        };
        assert_eq!(c.onset, NaiveDate::from_ymd_opt(2020, 2, 1));
        assert_eq!(c.abatement, None);
        assert!(
            c.common
                .fhir
                .as_ref()
                .is_some_and(|f| f.get("abatementDateTime").is_none())
        );
        assert_eq!(checks.len(), 1);
        assert!(RecordIn::Condition(c).validate().is_ok());
        // the same day is a range, not an error
        let same = json!({"resourceType": "Condition", "code": {"text": "Asthma", "coding": [{"system": SNOMED, "code": "195967001"}]},
                          "onsetDateTime": "2020-02-01", "abatementDateTime": "2020-02-01"});
        let Mapped::Record { checks, .. } = condition(&same, pid) else {
            panic!("a condition")
        };
        assert!(checks.is_empty());

        let med = json!({"resourceType": "MedicationStatement", "status": "completed",
                         "medicationCodeableConcept": {"text": "Levothyroxine", "coding": [{"system": RXNORM, "code": "10582"}]},
                         "effectivePeriod": {"start": "2020-03-01", "end": "2020-01-01"}});
        let Mapped::Record { record, checks } = medication(&med, pid, |_| None) else {
            panic!("a medicine")
        };
        let RecordIn::Medication(m) = *record else {
            panic!("a medicine")
        };
        assert_eq!(m.started, NaiveDate::from_ymd_opt(2020, 3, 1));
        assert_eq!(m.stopped, None);
        assert!(
            m.common
                .fhir
                .as_ref()
                .is_some_and(|f| f["effectivePeriod"].get("end").is_none())
        );
        assert_eq!(checks.len(), 1);
        assert!(RecordIn::Medication(m).validate().is_ok());
    }

    #[test]
    fn encounters_become_visits() {
        let pid = Uuid::nil();
        let enc = |extra: Value| {
            let mut r = json!({"resourceType": "Encounter", "status": "finished", "class": {"code": "EMER"},
                               "period": {"start": "2026-05-12"}});
            if let (Some(m), Value::Object(e)) = (r.as_object_mut(), extra) {
                m.extend(e);
            }
            encounter(&r, pid)
        };
        let Mapped::Record { record, checks } = enc(json!({
            "type": [{"text": "Emergency visit"}],
            "participant": [{"individual": {"display": "Dra. Ortega"}}]
        })) else {
            panic!("a visit")
        };
        let RecordIn::Visit(v) = *record else { panic!("a visit") };
        assert!(checks.is_empty());
        assert_eq!(
            (v.class.as_deref(), v.reason_text.as_deref(), v.provider_name.as_deref()),
            (Some("EMER"), Some("Emergency visit"), Some("Dra. Ortega"))
        );
        assert_eq!(
            v.period_start.map(|d| d.to_rfc3339()),
            Some("2026-05-12T00:00:00+00:00".into())
        );
        assert_eq!(enc(json!({"status": "cancelled"})), skip("status_cancelled"));
        assert_eq!(
            enc(json!({"status": "entered-in-error"})),
            skip("status_entered-in-error")
        );
        let Mapped::Record { record, .. } = enc(json!({"status": "planned"})) else {
            panic!("a planned visit")
        };
        assert!(matches!(*record, RecordIn::Visit(VisitIn { visit_status: Some(ref s), .. }) if s == "planned"));
        assert!(matches!(
            enc(json!({"period": {"end": "2026-05-12"}})),
            Mapped::Unmapped(_)
        ));
        // an end before the start is dropped and the visit waits in review
        let Mapped::Record { record, checks } = enc(json!({"period": {"start": "2026-05-12", "end": "2026-05-11"}}))
        else {
            panic!("a visit")
        };
        assert!(matches!(*record, RecordIn::Visit(VisitIn { period_end: None, .. })));
        assert_eq!(checks.len(), 1);
        // an end we cannot read is not silently dropped: the visit waits in review
        let Mapped::Record { record, checks } = enc(json!({"period": {"start": "2026-05-12", "end": "not a date"}}))
        else {
            panic!("a visit")
        };
        assert!(matches!(*record, RecordIn::Visit(VisitIn { period_end: None, .. })));
        assert_eq!(checks.len(), 1);
        // our own export keeps every version, tagged: only the last tag counts
        let tag = |code: &str| json!({"system": "urn:ownhealth:lifecycle", "code": code});
        assert_eq!(
            enc(json!({"meta": {"tag": [tag("current"), tag("superseded")]}})),
            skip("lifecycle_not_current")
        );
        assert_eq!(
            enc(json!({"meta": {"tag": [tag("retracted")]}})),
            skip("lifecycle_not_current")
        );
        assert!(matches!(
            enc(json!({"meta": {"tag": [tag("superseded"), tag("current")]}})),
            Mapped::Record { .. }
        ));
    }

    fn encounter_with_status(status: Option<&str>) -> Mapped {
        let mut r = json!({
            "resourceType": "Encounter",
            "class": {"code": "AMB"},
            "period": {"start": "2026-05-12"}
        });
        if let Some(s) = status {
            r["status"] = json!(s);
        }
        encounter(&r, Uuid::nil())
    }

    fn assert_encounter_maps_to_visit_status(received: &str, expected: &str) {
        let Mapped::Record { record, checks } = encounter_with_status(Some(received)) else {
            panic!("expected a visit for Encounter status {received:?}");
        };
        let RecordIn::Visit(v) = *record else {
            panic!("expected a VisitIn");
        };
        assert!(checks.is_empty(), "unexpected checks for {received:?}: {checks:?}");
        assert_eq!(v.visit_status.as_deref(), Some(expected));
    }

    fn assert_encounter_held_for_status(received: Option<&str>) {
        let Mapped::Record { record, checks } = encounter_with_status(received) else {
            panic!("expected a held visit for Encounter status {received:?}");
        };
        let RecordIn::Visit(v) = *record else {
            panic!("expected a VisitIn");
        };
        assert_eq!(v.visit_status, None, "must not default {received:?} to a visit status");
        assert!(
            checks
                .iter()
                .any(|c| c.name == "visit_status" && !c.ok && c.reason.as_deref() == Some("unmapped")),
            "expected a failing visit_status check for {received:?}, got {checks:?}"
        );
    }

    #[test]
    fn planned_encounter_maps_to_planned_visit() {
        assert_encounter_maps_to_visit_status("planned", "planned");
    }

    #[test]
    fn arrived_encounter_maps_to_completed_visit() {
        assert_encounter_maps_to_visit_status("arrived", "completed");
    }

    #[test]
    fn triaged_encounter_maps_to_completed_visit() {
        assert_encounter_maps_to_visit_status("triaged", "completed");
    }

    #[test]
    fn in_progress_encounter_maps_to_completed_visit() {
        assert_encounter_maps_to_visit_status("in-progress", "completed");
    }

    #[test]
    fn onleave_encounter_maps_to_completed_visit() {
        assert_encounter_maps_to_visit_status("onleave", "completed");
    }

    #[test]
    fn finished_encounter_maps_to_completed_visit() {
        assert_encounter_maps_to_visit_status("finished", "completed");
    }

    #[test]
    fn cancelled_encounter_is_skipped() {
        assert_eq!(encounter_with_status(Some("cancelled")), skip("status_cancelled"));
    }

    #[test]
    fn entered_in_error_encounter_is_skipped() {
        assert_eq!(
            encounter_with_status(Some("entered-in-error")),
            skip("status_entered-in-error")
        );
    }

    #[test]
    fn noshow_encounter_is_skipped() {
        assert_eq!(encounter_with_status(Some("noshow")), skip("status_noshow"));
    }

    #[test]
    fn unknown_encounter_status_is_held_for_review() {
        assert_encounter_held_for_status(Some("unknown"));
    }

    #[test]
    fn unlisted_encounter_status_is_held_for_review() {
        assert_encounter_held_for_status(Some("discontinued"));
    }

    #[test]
    fn missing_encounter_status_is_held_for_review() {
        assert_encounter_held_for_status(None);
    }

    #[test]
    fn a_result_keeps_the_date_and_offset_it_was_sent_with() {
        use ownhealth_core::observations::EffectivePrecision;
        let t = |s: &str| parse_timing(Some(&json!(s))).map(|t| (t.precision(), t.calendar_date().to_string()));
        // 00:30 at +01:00 is still 6 December in UTC; the result is of 7 December
        assert_eq!(
            t("2026-12-07T00:30:00+01:00"),
            Some((EffectivePrecision::Exact, "2026-12-07".into()))
        );
        assert_eq!(
            t("2026-12-07T00:30:00Z"),
            Some((EffectivePrecision::Exact, "2026-12-07".into()))
        );
        assert_eq!(t("2026-12-07"), Some((EffectivePrecision::Date, "2026-12-07".into())));
        assert_eq!(
            t("2026-12"),
            Some((EffectivePrecision::Unspecified, "2026-12-01".into()))
        );
        assert_eq!(t("2026"), Some((EffectivePrecision::Unspecified, "2026-01-01".into())));
        assert_eq!(t("2026-12-07T00:30:00"), None);
        let Mapped::Observations(rows) = observation(&json!({
            "resourceType": "Observation", "status": "final",
            "code": {"text": "Synthetic"}, "effectiveDateTime": "2026-12-07T00:30:00+01:00",
            "valueQuantity": {"value": 5.9}
        })) else {
            panic!("an observation")
        };
        assert_eq!(
            rows[0].timing.map(|t| (t.precision(), t.calendar_date().to_string())),
            Some((EffectivePrecision::Exact, "2026-12-07".into()))
        );
    }

    #[test]
    fn a_ratio_or_a_range_is_text_and_never_a_number() {
        let row = |key: &str, value: Value| {
            let mut resource = json!({
                "resourceType": "Observation", "status": "final",
                "code": {"text": "Synthetic"}, "effectiveDateTime": "2026-12-07T00:30:00+01:00",
            });
            resource[key] = value;
            match observation(&resource) {
                Mapped::Observations(rows) => Some(rows[0].clone()),
                _ => None,
            }
        };
        let mg = |n: i64| json!({"value": n, "unit": "mg"});
        for (key, value, text) in [
            (
                "valueRatio",
                json!({"numerator": {"value": 1}, "denominator": {"value": 160}}),
                "1:160",
            ),
            (
                "valueRatio",
                json!({"numerator": {"value": 1, "comparator": "<"}, "denominator": {"value": 80, "unit": "1"}}),
                "<1:80",
            ),
            (
                "valueRatio",
                json!({"numerator": mg(30), "denominator": {"value": 1, "code": "g"}}),
                "30 mg : 1 g",
            ),
            ("valueRatio", json!({"numerator": {"value": 1}}), "1:?"),
            ("valueRange", json!({"low": mg(5), "high": mg(10)}), "5 - 10 mg"),
            (
                "valueRange",
                json!({"low": {"value": 5}, "high": {"value": 10}}),
                "5 - 10",
            ),
            (
                "valueRange",
                json!({"low": mg(5), "high": {"value": 1, "unit": "g"}}),
                "5 mg - 1 g",
            ),
            ("valueRange", json!({"low": mg(5)}), "5 mg - ?"),
            ("valueRange", json!({"high": mg(10)}), "? - 10 mg"),
        ] {
            let row = row(key, value).unwrap_or_else(|| panic!("no row for {text}"));
            assert_eq!(row.printed_value, text);
            assert_eq!(row.value_text.as_deref(), Some(text));
            assert_eq!(
                (row.value_num, row.value_cmp, row.unit_ucum),
                (None, None, None),
                "{text}"
            );
            // a range is never one result: it waits for a person
            assert_eq!(
                row.checks
                    .iter()
                    .any(|c| !c.ok && c.reason.as_deref() == Some("value_is_range")),
                key == "valueRange",
                "{text}"
            );
        }
        // no number in either end is no value
        assert_eq!(row("valueRatio", json!({"numerator": {"unit": "mg"}})), None);
        assert_eq!(row("valueRange", json!({"low": {"unit": "mg"}})), None);
        // and neither is an end whose value is not one
        for odd in [json!(""), json!("high"), json!(true), json!({}), json!([1])] {
            let end = json!({"value": odd, "unit": "mg"});
            assert_eq!(row("valueRatio", json!({"numerator": end})), None, "{end}");
            assert_eq!(row("valueRange", json!({"high": end})), None, "{end}");
            let half = row("valueRange", json!({"low": mg(5), "high": end})).map(|r| r.printed_value);
            assert_eq!(half.as_deref(), Some("5 mg - ?"), "{end}");
        }
    }

    #[test]
    fn dates_and_values() {
        let p = |s: &str| parse_datetime(Some(&json!(s))).map(|d| d.to_rfc3339());
        assert_eq!(p("2015-03"), Some("2015-03-01T00:00:00+00:00".into()));
        assert_eq!(p("2015"), Some("2015-01-01T00:00:00+00:00".into()));
        assert_eq!(p("2026-10-02T07:30:00-04:00"), Some("2026-10-02T07:30:00-04:00".into()));
        assert_eq!(p("2026-10-02T07:30:00Z"), Some("2026-10-02T07:30:00+00:00".into()));
        assert_eq!(p("2026-10-02T07:30:00"), None);
        let Mapped::Observations(rows) = observation(&json!({
            "resourceType": "Observation", "status": "final",
            "code": {"coding": [{"system": LOINC, "code": "4548-4", "display": "Hemoglobin A1c"}]},
            "effectiveDateTime": "2026-05-12T09:00:00+02:00",
            "valueQuantity": {"value": 5.9, "unit": "%", "system": UCUM, "code": "%"},
            "referenceRange": [{"low": {"value": 4.0}, "high": {"value": 5.6}}]
        })) else {
            panic!("an observation")
        };
        let r = &rows[0];
        assert_eq!((r.printed_value.as_str(), r.unit_ucum.as_deref()), ("5.9", Some("%")));
        assert_eq!(r.printed_ref_range.as_deref(), Some("4.0 - 5.6"));
        assert!(r.checks.is_empty());
        assert_eq!(
            name_tokens("Ñandú  O'Brien-x 7"),
            ["brien", "nandu"].iter().map(|s| s.to_string()).collect()
        );
    }

    fn allergy_with(reactions: Value) -> Option<String> {
        let r = json!({
            "resourceType": "AllergyIntolerance",
            "code": {"text": "Synthetic shellfish"},
            "reaction": reactions,
        });
        let Mapped::Record { record, .. } = allergy(&r, Uuid::nil()) else {
            panic!("an allergy")
        };
        let RecordIn::Allergy(a) = *record else {
            panic!("an allergy")
        };
        a.reaction_text
    }

    #[test]
    fn every_reaction_episode_reaches_the_allergy_in_either_order() {
        let itching = json!({"manifestation": [{"text": "Itching"}], "severity": "mild"});
        let breathing = json!({"description": "Throat tightness", "severity": "severe",
            "manifestation": [{"coding": [{"system": "http://snomed.info/sct", "code": "267036007",
                "display": "Difficulty breathing"}]}]});
        assert_eq!(
            allergy_with(json!([itching, breathing])).as_deref(),
            Some("Itching (mild); Difficulty breathing, Throat tightness (severe)")
        );
        assert_eq!(
            allergy_with(json!([breathing, itching])).as_deref(),
            Some("Difficulty breathing, Throat tightness (severe); Itching (mild)")
        );
        // what our builder writes (one description, the same words as its manifestation) stays one
        assert_eq!(
            allergy_with(json!([{"description": "Hives", "manifestation": [{"text": "Hives"}]}])).as_deref(),
            Some("Hives")
        );
        assert_eq!(allergy_with(json!([{}, {"manifestation": []}])), None);
        // repeats are dropped in source order: words case-blind, a whole episode exactly
        let rash = json!({"manifestation": [{"text": "Rash"}, {"text": "Swelling"}, {"text": "rash"},
            {"text": " SWELLING "}], "description": "Swelling", "severity": "moderate"});
        let rash_again = json!({"manifestation": [{"text": "rash"}, {"text": "Swelling"}], "severity": "moderate"});
        assert_eq!(
            allergy_with(json!([rash, itching, rash_again, rash, itching])).as_deref(),
            Some("Rash, Swelling (moderate); Itching (mild); rash, Swelling (moderate)")
        );
        // a source allergy with very many distinct manifestations keeps every one, in order
        let many: Vec<Value> = (0..20_000).map(|i| json!({"text": format!("Sign {i}")})).collect();
        let text = allergy_with(json!([{"manifestation": many}])).expect("reactions");
        assert!(text.starts_with("Sign 0, Sign 1, Sign 2"), "{}", &text[..40]);
        assert!(text.ends_with("Sign 19998, Sign 19999"));
        assert_eq!(text.matches(", ").count(), 19_999);
    }

    #[test]
    fn a_dose_number_outside_one_to_ninety_nine_is_not_a_dose() {
        let dose = |n: Value| {
            let r = json!({"resourceType": "Immunization", "vaccineCode": {"text": "Synthetic flu"},
                "occurrenceDateTime": "2025-10-01", "protocolApplied": [{"doseNumberPositiveInt": n}]});
            let Mapped::Record { record, .. } = immunization(&r, Uuid::nil()) else {
                panic!("a vaccine")
            };
            let RecordIn::Immunization(i) = *record else {
                panic!("a vaccine")
            };
            i.dose_number
        };
        assert_eq!(dose(json!(2)), Some(2));
        assert_eq!(dose(json!(0)), None);
        assert_eq!(dose(json!(-1)), None);
        assert_eq!(dose(json!(100)), None);
        // an invalid entry beside a valid one, in either order, keeps the valid dose
        let doses = |list: Value| {
            let r = json!({"resourceType": "Immunization", "vaccineCode": {"text": "Synthetic flu"},
                "occurrenceDateTime": "2025-10-01", "protocolApplied": list});
            let Mapped::Record { record, .. } = immunization(&r, Uuid::nil()) else {
                panic!("a vaccine")
            };
            let RecordIn::Immunization(i) = *record else {
                panic!("a vaccine")
            };
            i.dose_number
        };
        let entry = |n: i64| json!({"doseNumberPositiveInt": n});
        assert_eq!(doses(json!([entry(2), entry(100)])), Some(2));
        assert_eq!(doses(json!([entry(100), entry(2)])), Some(2));
        assert_eq!(doses(json!([entry(0), entry(100)])), None);
    }

    #[test]
    fn a_medicine_reads_its_typed_fields_and_supplement_category_back() {
        let med = |extra: Value| {
            let mut r = json!({"resourceType": "MedicationStatement", "status": "active",
                "medicationCodeableConcept": {"text": "Blend 7 Plus 10 mg"}});
            if let (Some(o), Value::Object(e)) = (r.as_object_mut(), extra) {
                o.extend(e);
            }
            let Mapped::Record { record, .. } = medication(&r, Uuid::nil(), |_| None) else {
                panic!("a medicine")
            };
            let RecordIn::Medication(m) = *record else {
                panic!("a medicine")
            };
            (m.kind, m.name, m.strength, m.ingredient)
        };
        let ours = json!({"extension": [{"url": ownhealth_core::fhir::local::MEDICATION_EXTENSION, "extension": [
            {"url": "kind", "valueCode": "supplement"}, {"url": "name", "valueString": "Blend 7 Plus"},
            {"url": "strength", "valueString": "10 mg"}, {"url": "ingredient", "valueString": "magnesium"}]}]});
        assert_eq!(
            med(ours),
            (
                "supplement".into(),
                "Blend 7 Plus".into(),
                Some("10 mg".into()),
                Some("magnesium".into())
            )
        );
        // another source's name is never split; its supplement category is read
        assert_eq!(
            med(json!({"category": {"text": "supplement"}})),
            ("supplement".into(), "Blend 7 Plus 10 mg".into(), None, None)
        );
        assert_eq!(
            med(json!({})),
            ("medication".into(), "Blend 7 Plus 10 mg".into(), None, None)
        );
    }

    #[test]
    fn our_exact_privacy_tags_are_read_on_every_type() {
        let r = json!({"resourceType": "Condition", "code": {"text": "Synthetic visit"},
            "meta": {"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "SEX"}],
                     "tag": [{"system": family::SENSITIVITY_TAG, "code": "reproductive"}]}});
        assert_eq!(sensitivity(&r), ["reproductive"]);
        let mut mixed = r;
        mixed["meta"]["security"] = json!([{"code":"SEX"}, {"code":"HIV"}]);
        assert_eq!(sensitivity(&mixed), ["reproductive", "sexual_health"]);
        let r = json!({"meta": {"tag": [{"system": family::SENSITIVITY_TAG, "code": "mental_health"}]}});
        assert_eq!(sensitivity(&r), ["mental_health"]);
    }

    #[test]
    fn the_archive_screen_holds_every_type_to_the_last_lifecycle_tag() {
        let tag = |code: &str| json!({"system": "urn:ownhealth:lifecycle", "code": code});
        for kind in [
            "Observation",
            "Condition",
            "AllergyIntolerance",
            "Immunization",
            "Procedure",
        ] {
            let with = |tags: Value| json!({"resourceType": kind, "meta": {"tag": tags}});
            assert_eq!(
                archive_screen(&with(json!([tag("current"), tag("retracted")]))),
                Some(skip("lifecycle_not_current")),
                "{kind}"
            );
            assert_eq!(
                archive_screen(&with(json!([tag("current"), tag("superseded")]))),
                Some(skip("lifecycle_not_current")),
                "{kind}"
            );
            assert_eq!(
                archive_screen(&with(json!([tag("retracted"), tag("current")]))),
                None,
                "{kind}"
            );
            assert_eq!(archive_screen(&with(json!([]))), None, "{kind}");
            assert!(matches!(
                archive_screen(&with(json!([tag("provisional")]))),
                Some(Mapped::Unmapped(_))
            ));
            assert!(matches!(
                archive_screen(&with(json!([tag("archived")]))),
                Some(Mapped::Unmapped(_))
            ));
            assert!(matches!(
                archive_screen(&with(json!([{"system": family::SENSITIVITY_TAG, "code": "genetic"}]))),
                Some(Mapped::Unmapped(_))
            ));
        }
    }

    #[test]
    fn diastolic_pressures_outside_the_existing_device_limits_need_review() {
        for (value, implausible) in [
            (1, true),
            (14, true),
            (15, false),
            (83, false),
            (300, false),
            (301, true),
        ] {
            let resource = json!({"resourceType": "Observation", "status": "final",
                "code": {"coding": [{"system": LOINC, "code": "8462-4"}]},
                "effectiveDateTime": "2026-02-01T09:00:00Z",
                "valueQuantity": {"value": value, "code": "mm[Hg]", "system": UCUM}});
            let Mapped::Observations(rows) = observation(&resource) else {
                panic!("pressure row");
            };
            assert_eq!(
                rows[0]
                    .checks
                    .iter()
                    .any(|check| check.reason.as_deref() == Some("implausible")),
                implausible,
                "{value}"
            );
        }
    }

    #[test]
    fn range_text_unit_handles_digits_qualifiers_and_punctuation() {
        assert_eq!(range_text_unit("70 - 100"), None);
        assert_eq!(range_text_unit("< 5%"), None);
        assert_eq!(range_text_unit("Hasta 1/80"), None);
        assert_eq!(range_text_unit("(100)"), None);
        assert_eq!(range_text_unit("70 - 100 mg/dL (fasting)").as_deref(), Some("mg/dL"));
        assert_eq!(range_text_unit("70 - 100 mg/dL.").as_deref(), Some("mg/dL"));
        assert_eq!(range_text_unit("4.0 - 10.0 10*3/uL").as_deref(), Some("10*3/uL"));
    }

    #[test]
    fn ref_ranges_ignores_valueless_endpoint_unit_and_reads_inactive_extension() {
        // 4944597946: an endpoint with a unit but no numeric value must not invalidate the other bound.
        let src = json!({
            "referenceRange": [{
                "low": {"unit": "mmol/L"},
                "high": {"value": 100, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"}
            }]
        });
        let ranges = ref_ranges(&src);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].low, None);
        assert_eq!(ranges[0].high, Some(rust_decimal::Decimal::from(100)));
        assert_eq!(ranges[0].unit.as_deref(), Some("mg/dL"));
        assert!(!ranges[0].scale_conflict);

        // 4944597905 + CR Round 8 item 13: REF_BASIS_INACTIVE_EXTENSION maps to SentRange.inactive = true,
        // and REF_BASIS_INACTIVE_TEXT_EXTENSION restores the evidence text when referenceRange.text and
        // numeric endpoints are omitted so older importers have nothing to judge from.
        let inactive_src = json!({
            "referenceRange": [{
                "extension": [
                    {"url": ownhealth_core::fhir::local::REF_BASIS_INACTIVE_EXTENSION, "valueBoolean": true},
                    {"url": ownhealth_core::fhir::local::REF_BASIS_INACTIVE_TEXT_EXTENSION, "valueString": "70 - 110"}
                ]
            }]
        });
        let inactive = ref_ranges(&inactive_src);
        assert_eq!(inactive.len(), 1);
        assert!(inactive[0].inactive);
        assert_eq!(inactive[0].text.as_deref(), Some("70 - 110"));
        assert_eq!(inactive[0].low, None);
        assert_eq!(inactive[0].high, None);
    }
}
