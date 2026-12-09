//! Build the FHIR R4-shaped JSON we store in `fhir` from the typed columns (`core/fhir.py`).
//!
//! Imported resources keep the received JSON instead; these builders are for rows we create
//! (document extraction, manual entry, demo seed). Keys come out in the order the Python builders
//! wrote them; Postgres jsonb reorders them anyway.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use crate::observations::{EffectivePrecision, EffectiveTiming, Observation, ObservationIn, RefBasis};
use crate::pyjson::{py_date, py_isoformat, py_num};
use crate::records::{AllergyIn, ConditionIn, ImmunizationIn, MedicationIn, ProcedureIn, VisitIn};

pub mod time;
pub mod versions;

pub const UCUM: &str = "http://unitsofmeasure.org";

/// `_drop_none`: leave out None, [] and {}.
fn drop_none(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        let empty = match &v {
            Value::Null => true,
            Value::Array(a) => a.is_empty(),
            Value::Object(o) => o.is_empty(),
            _ => false,
        };
        if !empty {
            m.insert(k.to_string(), v);
        }
    }
    Value::Object(m)
}

fn s(v: Option<&str>) -> Value {
    v.map_or(Value::Null, |x| Value::String(x.to_string()))
}

fn num(v: Option<&Decimal>) -> Value {
    v.map_or(Value::Null, py_num)
}

fn date(v: Option<&chrono::NaiveDate>) -> Value {
    v.map_or(Value::Null, |d| Value::String(py_date(d)))
}

fn code(system_url: Option<&str>, code: Option<&str>, display: &str) -> Value {
    let coding = match code.filter(|c| !c.is_empty()) {
        Some(c) => vec![drop_none(vec![
            ("system", s(system_url)),
            ("code", s(Some(c))),
            ("display", s(Some(display))),
        ])],
        None => vec![],
    };
    drop_none(vec![("coding", Value::Array(coding)), ("text", s(Some(display)))])
}

/// The code systems we name by a short key in `code_system`.
pub fn system_url(code_system: Option<&str>) -> Option<String> {
    let cs = code_system?;
    Some(
        match cs.to_lowercase().as_str() {
            "loinc" => "http://loinc.org",
            "snomed" => "http://snomed.info/sct",
            "icd10" => "http://hl7.org/fhir/sid/icd-10",
            "rxnorm" => "http://www.nlm.nih.gov/research/umls/rxnorm",
            "cvx" => "http://hl7.org/fhir/sid/cvx",
            "atc" => "http://www.whocc.no/atc",
            _ => cs,
        }
        .to_string(),
    )
}

/// `status` is the row status (`provisional` gives `preliminary`, anything else `final`).
pub fn observation(o: &ObservationIn, status: &str, precision: EffectivePrecision) -> Value {
    observation_with_date(o, status, precision, None)
}

pub fn observation_with_date(
    o: &ObservationIn,
    status: &str,
    precision: EffectivePrecision,
    effective_date: Option<NaiveDate>,
) -> Value {
    let timing = match precision {
        EffectivePrecision::Date => EffectiveTiming::date_only(
            o.effective_at,
            effective_date.unwrap_or_else(|| o.effective_at.date_naive()),
        ),
        EffectivePrecision::Exact => EffectiveTiming::exact(o.effective_at),
        EffectivePrecision::Unspecified => EffectiveTiming::unspecified(o.effective_at),
    };
    let judged = Judged::of_new(o, timing);
    let mut value: Vec<(&str, Value)> = Vec::new();
    if o.value_num.is_some() {
        let mut quantity = vec![
            ("value", num(o.value_num.as_ref())),
            ("comparator", s(o.value_cmp.as_deref())),
        ];
        quantity.extend(judged.quantity_unit());
        value.push(("valueQuantity", drop_none(quantity)));
    } else if let Some(c) = &o.value_code {
        value.push(("valueCodeableConcept", json!({"text": c})));
    } else {
        let text = o
            .value_text
            .as_deref()
            .filter(|t| !t.is_empty())
            .unwrap_or(&o.printed_value);
        value.push(("valueString", s(Some(text))));
    }
    let mut pairs: Vec<(&str, Value)> = vec![
        ("resourceType", json!("Observation")),
        (
            "status",
            json!(if status == "provisional" {
                "preliminary"
            } else {
                "final"
            }),
        ),
        (
            "category",
            json!([{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": o.category}]}]),
        ),
        (
            "code",
            code(Some("http://loinc.org"), o.loinc.as_deref(), &o.printed_name),
        ),
        ("effectiveDateTime", judged.effective()),
    ];
    pairs.extend(value);
    pairs.push(("interpretation", judged.interpretation()));
    pairs.push(("referenceRange", judged.reference_range()));
    pairs.push((
        "method",
        o.method
            .as_deref()
            .filter(|m| !m.is_empty())
            .map_or(Value::Null, |m| json!({"text": m})),
    ));
    drop_none(pairs)
}

/// The unit the stored bounds are exported in. A basis keeps three cases apart, and so does this
/// match: a row stored before migration 1394 has no basis, and its bounds were read in the value's
/// unit; a basis with no unit holds unitless bounds, exported with no unit whatever unit the value
/// has; a basis with a unit holds bounds in that unit (the value's display unit when it is the
/// value's UCUM unit).
fn bounds_unit<'a>(basis: Option<&'a RefBasis>, display: Option<&'a str>, ucum: Option<&str>) -> Option<&'a str> {
    match basis {
        None => display,
        Some(RefBasis { unit: None, .. }) => None,
        Some(RefBasis { unit: Some(u), .. }) if Some(u.as_str()) == ucum => display,
        Some(RefBasis { unit: Some(u), .. }) => Some(u.as_str()),
    }
}

/// The columns of a lab row, as it is stored, that the judgment-dependent parts of its FHIR
/// Observation are built from: the flag, the bounds with their basis and printed text, the value's
/// unit and UCUM code, and the timing. Every stored resource carries exactly the parts these build
/// ([`stored_observation`], [`rederived_observation`]), so no reader of the resource sees a flag,
/// range, unit or date the row does not store.
#[derive(Debug, Clone, Copy)]
pub struct Judged<'a> {
    interpretation: Option<&'a str>,
    ref_low: Option<&'a Decimal>,
    ref_high: Option<&'a Decimal>,
    printed_ref_range: Option<&'a str>,
    printed_unit: Option<&'a str>,
    unit_ucum: Option<&'a str>,
    basis: Option<&'a RefBasis>,
    loinc: Option<&'a str>,
    timing: EffectiveTiming,
}

impl<'a> Judged<'a> {
    /// A row about to be committed with `timing`.
    pub fn of_new(o: &'a ObservationIn, timing: EffectiveTiming) -> Self {
        Judged {
            interpretation: o.interpretation.as_deref(),
            ref_low: o.ref_low.as_ref(),
            ref_high: o.ref_high.as_ref(),
            printed_ref_range: o.printed_ref_range.as_deref(),
            printed_unit: o.printed_unit.as_deref(),
            unit_ucum: o.unit_ucum.as_deref(),
            basis: o.ref_basis.as_ref(),
            loinc: o.loinc.as_deref(),
            timing,
        }
    }

    /// A stored row, with the timing it is stored with.
    pub fn of_stored(o: &'a Observation) -> Self {
        Judged {
            interpretation: o.interpretation.as_deref(),
            ref_low: o.ref_low.as_ref(),
            ref_high: o.ref_high.as_ref(),
            printed_ref_range: o.printed_ref_range.as_deref(),
            printed_unit: o.printed_unit.as_deref(),
            unit_ucum: o.unit_ucum.as_deref(),
            basis: o.basis(),
            loinc: o.loinc.as_deref(),
            timing: o.timing(),
        }
    }

    /// `interpretation`: the row's flag, or none.
    fn interpretation(&self) -> Value {
        match self.interpretation.filter(|i| !i.is_empty()) {
            Some(i) => {
                json!([{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ObservationInterpretation", "code": i}]}])
            }
            None => Value::Null,
        }
    }

    /// `referenceRange`: the stored bounds, each endpoint in the unit of its basis, and the printed
    /// text; none when the row stores neither.
    fn reference_range(&self) -> Value {
        let unit = bounds_unit(self.basis, self.printed_unit, self.unit_ucum);
        // an endpoint is written only with its value: a unit alone states no bound
        let endpoint = |v: Option<&Decimal>| match v {
            Some(_) => drop_none(vec![("value", num(v)), ("unit", s(unit))]),
            None => Value::Null,
        };
        let reference = drop_none(vec![
            ("low", endpoint(self.ref_low)),
            ("high", endpoint(self.ref_high)),
            ("text", s(self.printed_ref_range)),
        ]);
        if reference.as_object().is_none_or(Map::is_empty) {
            Value::Null
        } else {
            Value::Array(vec![reference])
        }
    }

    /// `valueQuantity` `unit`, `system` and `code`: the display unit, and the UCUM code when the row
    /// stores one.
    fn quantity_unit(&self) -> [(&'static str, Value); 3] {
        [
            ("unit", s(self.printed_unit)),
            (
                "system",
                if self.unit_ucum.is_some_and(|u| !u.is_empty()) {
                    s(Some(UCUM))
                } else {
                    Value::Null
                },
            ),
            ("code", s(self.unit_ucum)),
        ]
    }

    /// `effectiveDateTime` as the row is stored: its date for a date-only row, its instant at its
    /// own offset for an exact one, and its instant in UTC when the precision is unspecified (no
    /// offset is stored then).
    fn effective(&self) -> Value {
        let at = self.timing.at();
        Value::String(match self.timing.precision() {
            EffectivePrecision::Date => py_date(&self.timing.calendar_date()),
            EffectivePrecision::Exact => py_isoformat(&at),
            EffectivePrecision::Unspecified => py_isoformat(&at.with_timezone(&chrono::Utc).fixed_offset()),
        })
    }

    /// `resource` with every part this builds set from the row: the effective time on the resource,
    /// the flag, range and quantity unit on the part the row's value came from (the resource, or the
    /// one component coded with the row's LOINC). A part the row stores none of is removed. When
    /// the part cannot be told (several valued components, none coded with the row's LOINC), only
    /// the effective time is set.
    pub fn apply(&self, mut resource: Map<String, Value>) -> Map<String, Value> {
        // the resource's own time (a partial date, a period, an instant at its offset) stays while
        // it states the row's timing, read as the importer reads it; the row's is written otherwise
        let states_row = time::resource_timing(&resource)
            .is_some_and(|t| Judged { timing: t, ..*self }.effective() == self.effective());
        if !states_row {
            for k in [
                "effectiveDateTime",
                "effectiveInstant",
                "effectivePeriod",
                "effectiveTiming",
            ] {
                resource.shift_remove(k);
            }
            resource.insert("effectiveDateTime".into(), self.effective());
        }
        let Some(part) = value_part(&mut resource, self.loinc) else {
            return resource;
        };
        put(part, "interpretation", self.interpretation());
        put(part, "referenceRange", self.reference_range());
        if let Some(Value::Object(q)) = part.get_mut("valueQuantity") {
            for (k, v) in self.quantity_unit() {
                put(q, k, v);
            }
        }
        resource
    }
}

/// Set `key` to `v`, or remove it when `v` is null, an empty list or an empty object.
fn put(m: &mut Map<String, Value>, key: &str, v: Value) {
    let empty = match &v {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    };
    if empty {
        m.shift_remove(key);
    } else {
        m.insert(key.to_string(), v);
    }
}

/// The part of an Observation a row's value came from: the resource itself when no component has
/// a value; else the one valued part (the resource or a component) coded with `loinc`; else the
/// only valued part. None when it cannot be told.
fn value_part<'r>(resource: &'r mut Map<String, Value>, loinc: Option<&str>) -> Option<&'r mut Map<String, Value>> {
    const VALUE_X: [&str; 3] = ["valueQuantity", "valueCodeableConcept", "valueString"];
    let valued = |m: &Map<String, Value>| VALUE_X.iter().any(|k| m.contains_key(*k));
    let components: Vec<(usize, Option<String>)> = resource
        .get("component")
        .and_then(Value::as_array)
        .map(|cs| {
            cs.iter()
                .enumerate()
                .filter_map(|(i, c)| {
                    c.as_object()
                        .filter(|c| valued(c))
                        .map(|c| (i, loinc_of(c.get("code"))))
                })
                .collect()
        })
        .unwrap_or_default();
    if components.is_empty() {
        return Some(resource);
    }
    let top = valued(resource).then(|| loinc_of(resource.get("code")));
    // None: the resource; Some(i): component i
    let mut parts: Vec<(Option<usize>, Option<String>)> = top.into_iter().map(|c| (None, c)).collect();
    parts.extend(components.into_iter().map(|(i, c)| (Some(i), c)));
    let coded: Vec<Option<usize>> = parts
        .iter()
        .filter(|(_, c)| loinc.is_some() && c.as_deref() == loinc)
        .map(|(i, _)| *i)
        .collect();
    let pick = match (coded.as_slice(), parts.as_slice()) {
        ([one], _) => *one,
        ([], [(only, _)]) => *only,
        _ => return None,
    };
    match pick {
        None => Some(resource),
        Some(i) => resource
            .get_mut("component")
            .and_then(Value::as_array_mut)
            .and_then(|cs| cs.get_mut(i))
            .and_then(Value::as_object_mut),
    }
}

/// The resource a row is stored with: a received resource (`o.fhir`) with every judgment-dependent
/// part built from the row ([`Judged::apply`]), else the resource built from the row. Every writer
/// stores this through `commit_observation`, after the row was judged.
pub fn stored_observation(o: &ObservationIn, status: &str, timing: EffectiveTiming) -> Value {
    match &o.fhir {
        Some(Value::Object(received)) => Value::Object(Judged::of_new(o, timing).apply(received.clone())),
        _ => observation_with_date(
            o,
            status,
            timing.precision(),
            timing
                .stored_date()
                .filter(|_| timing.precision() == EffectivePrecision::Date),
        ),
    }
}

/// A stored row's resource with its judgment-dependent parts built again from its columns. A row
/// written through `commit_observation` stores exactly this; a different value means a writer
/// stored a part the row does not say (a stale flag, range, unit or date).
pub fn rederived_observation(o: &Observation) -> Value {
    match &o.fhir {
        Value::Object(stored) => Value::Object(Judged::of_stored(o).apply(stored.clone())),
        other => other.clone(),
    }
}

pub fn condition(c: &ConditionIn) -> Value {
    drop_none(vec![
        ("resourceType", json!("Condition")),
        (
            "clinicalStatus",
            json!({"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": c.clinical_status}]}),
        ),
        (
            "verificationStatus",
            json!({"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": c.verification_status}]}),
        ),
        (
            "code",
            code(
                system_url(c.code_system.as_deref()).as_deref(),
                c.code.as_deref(),
                &c.text,
            ),
        ),
        ("onsetDateTime", date(c.onset.as_ref())),
        ("abatementDateTime", date(c.abatement.as_ref())),
    ])
}

pub fn medication_statement(m: &MedicationIn) -> Value {
    let status = match m.med_status.as_str() {
        "stopped" => "stopped",
        "on_hold" => "on-hold",
        _ => "active",
    };
    let display: Vec<&str> = [Some(m.name.as_str()), m.strength.as_deref()]
        .into_iter()
        .flatten()
        .filter(|x| !x.is_empty())
        .collect();
    let primary_system = system_url(m.code_system.as_deref());
    let mut concept = code(primary_system.as_deref(), m.code.as_deref(), &display.join(" "));
    // Every other coding the source sent, after the primary one, as received.
    let extra: Vec<Value> = m
        .codes
        .iter()
        .flatten()
        .filter(|c| !(Some(c.code.as_str()) == m.code.as_deref() && c.system == primary_system))
        .map(|c| {
            drop_none(vec![
                ("system", s(c.system.as_deref())),
                ("code", s(Some(&c.code))),
                ("display", s(c.display.as_deref())),
            ])
        })
        .collect();
    if !extra.is_empty()
        && let Some(obj) = concept.as_object_mut()
    {
        let mut coding = obj.get("coding").and_then(Value::as_array).cloned().unwrap_or_default();
        coding.extend(extra);
        let text = obj.shift_remove("text");
        obj.insert("coding".into(), Value::Array(coding));
        if let Some(t) = text {
            obj.insert("text".into(), t);
        }
    }
    let text = |v: Option<&str>| v.filter(|x| !x.is_empty()).map(|x| x.to_string());
    let dosage = drop_none(vec![
        ("text", s(text(m.dose_text.as_deref()).as_deref())),
        (
            "timing",
            text(m.schedule_text.as_deref()).map_or(Value::Null, |t| json!({"code": {"text": t}})),
        ),
    ]);
    drop_none(vec![
        ("resourceType", json!("MedicationStatement")),
        ("status", json!(status)),
        ("medicationCodeableConcept", concept),
        (
            "effectivePeriod",
            drop_none(vec![
                ("start", date(m.started.as_ref())),
                ("end", date(m.stopped.as_ref())),
            ]),
        ),
        (
            "dosage",
            if dosage.as_object().is_none_or(Map::is_empty) {
                Value::Null
            } else {
                Value::Array(vec![dosage])
            },
        ),
        (
            "informationSource",
            text(m.prescriber.as_deref()).map_or(Value::Null, |p| json!({"display": p})),
        ),
        (
            "reasonCode",
            text(m.reason_text.as_deref()).map_or(Value::Null, |r| json!([{"text": r}])),
        ),
        (
            "category",
            if m.kind == "supplement" {
                json!({"text": "supplement"})
            } else {
                Value::Null
            },
        ),
    ])
}

/// The extension that carries the person's recorded decision on a medicine or supplement (migration
/// 1101): `code` (keep | stop | do_not_repurchase), `reason` and `date`.
pub const DECISION_EXTENSION: &str = "urn:ownhealth:decision";

/// Put the person's recorded decision on a stored MedicationStatement, so the export keeps it. Any
/// decision extension already in the resource (a re-imported export) is replaced by the columns'.
pub fn set_medication_decision(resource: &mut Value, m: &MedicationIn) {
    let Some(obj) = resource.as_object_mut() else {
        return;
    };
    let had = obj.get("extension").and_then(Value::as_array).is_some_and(|a| {
        a.iter()
            .any(|e| e.get("url").and_then(Value::as_str) == Some(DECISION_EXTENSION))
    });
    if m.decision.is_none() && !had {
        // nothing to say and nothing stale: the resource stays exactly as built or received
        return;
    }
    let mut ext: Vec<Value> = obj
        .get("extension")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| e.get("url").and_then(Value::as_str) != Some(DECISION_EXTENSION))
        .cloned()
        .collect();
    if let Some(code) = m.decision.as_deref() {
        let mut parts = vec![json!({"url": "code", "valueCode": code})];
        if let Some(r) = m.decision_reason.as_deref().filter(|r| !r.is_empty()) {
            parts.push(json!({"url": "reason", "valueString": r}));
        }
        if let Some(d) = m.decision_on.as_ref() {
            parts.push(json!({"url": "date", "valueDate": d.format("%Y-%m-%d").to_string()}));
        }
        ext.push(json!({"url": DECISION_EXTENSION, "extension": parts}));
    }
    if ext.is_empty() {
        obj.shift_remove("extension");
    } else {
        obj.insert("extension".into(), Value::Array(ext));
    }
}

pub const ALLERGY_VERIFICATION: [&str; 5] = ["unconfirmed", "presumed", "confirmed", "refuted", "entered-in-error"];

pub fn allergy(a: &AllergyIn) -> Value {
    let ver = if a.verification_status.is_empty() {
        "confirmed"
    } else {
        a.verification_status.as_str()
    };
    // a free string: an unknown code is left out
    let ver = ALLERGY_VERIFICATION.contains(&ver).then_some(ver);
    drop_none(vec![
        ("resourceType", json!("AllergyIntolerance")),
        (
            // FHIR ait-1: no clinicalStatus on an entered-in-error allergy.
            "clinicalStatus",
            if ver == Some("entered-in-error") {
                Value::Null
            } else {
                json!({"coding": [{"system": "http://terminology.hl7.org/CodeSystem/allergyintolerance-clinical", "code": a.clinical_status}]})
            },
        ),
        (
            "verificationStatus",
            ver.map_or(Value::Null, |v| {
                json!({"coding": [{"system": "http://terminology.hl7.org/CodeSystem/allergyintolerance-verification", "code": v}]})
            }),
        ),
        ("code", code(system_url(a.code_system.as_deref()).as_deref(), a.code.as_deref(), &a.substance)),
        ("criticality", s(a.criticality.as_deref())),
        (
            "reaction",
            a.reaction_text
                .as_deref()
                .filter(|r| !r.trim().is_empty())
                .map_or(Value::Null, |r| json!([{"description": r, "manifestation": [{"text": r}]}])),
        ),
    ])
}

pub fn immunization(i: &ImmunizationIn) -> Value {
    drop_none(vec![
        ("resourceType", json!("Immunization")),
        ("status", json!("completed")),
        (
            "vaccineCode",
            code(
                system_url(i.code_system.as_deref()).as_deref(),
                i.code.as_deref(),
                &i.vaccine,
            ),
        ),
        ("occurrenceDateTime", date(i.occurred.as_ref())),
        ("lotNumber", s(i.lot.as_deref())),
        (
            "protocolApplied",
            i.dose_number
                .filter(|n| *n != 0)
                .map_or(Value::Null, |n| json!([{"doseNumberPositiveInt": n}])),
        ),
    ])
}

pub fn procedure(p: &ProcedureIn) -> Value {
    drop_none(vec![
        ("resourceType", json!("Procedure")),
        ("status", json!("completed")),
        (
            "code",
            code(
                system_url(p.code_system.as_deref()).as_deref(),
                p.code.as_deref(),
                &p.text,
            ),
        ),
        ("performedDateTime", date(p.performed.as_ref())),
    ])
}

/// A visit as a FHIR R4 Encounter. R4 needs a class: a visit typed by hand is ambulatory (AMB).
pub fn encounter(v: &VisitIn) -> Value {
    let class = v.class.as_deref().filter(|c| !c.is_empty()).unwrap_or("AMB");
    drop_none(vec![
        ("resourceType", json!("Encounter")),
        ("status", json!("finished")),
        (
            "class",
            json!({"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": class}),
        ),
        (
            "period",
            drop_none(vec![
                (
                    "start",
                    v.period_start.as_ref().map_or(Value::Null, |d| json!(py_isoformat(d))),
                ),
                (
                    "end",
                    v.period_end.as_ref().map_or(Value::Null, |d| json!(py_isoformat(d))),
                ),
            ]),
        ),
        (
            "serviceProvider",
            v.provider_name
                .as_deref()
                .filter(|p| !p.is_empty())
                .map_or(Value::Null, |p| json!({"display": p})),
        ),
        (
            "reasonCode",
            v.reason_text
                .as_deref()
                .filter(|r| !r.is_empty())
                .map_or(Value::Null, |r| json!([{"text": r}])),
        ),
    ])
}

/// The LOINC code of a FHIR CodeableConcept (`ingest.fhir.mapping.loinc_of`).
pub fn loinc_of(concept: Option<&Value>) -> Option<String> {
    let codings = concept?.get("coding")?.as_array()?;
    codings.iter().find_map(|c| {
        let system = c.get("system")?.as_str()?;
        let code = c.get("code")?.as_str().filter(|v| !v.is_empty())?;
        (system == "http://loinc.org").then(|| code.to_string())
    })
}

/// The UCUM code a stored Observation sent (valueQuantity.code with the UCUM system): on the
/// resource, or on the component coded `loinc`. Truth like the received LOINC, so `rederive` keeps
/// it. (Lane C's `received_ucum`, here because lane A needs it too.)
pub fn received_ucum(resource: Option<&Value>, loinc: Option<&str>) -> Option<String> {
    let resource = resource?.as_object()?;
    let mut parts: Vec<&Map<String, Value>> = vec![resource];
    if let Some(components) = resource.get("component").and_then(Value::as_array) {
        parts.extend(components.iter().filter_map(Value::as_object));
    }
    let mut found: Vec<(Option<String>, String)> = Vec::new();
    for part in parts {
        let Some(q) = part.get("valueQuantity").and_then(Value::as_object) else {
            continue;
        };
        let is_ucum = q.get("system").and_then(Value::as_str) == Some(UCUM);
        let unit = q.get("code").and_then(Value::as_str).filter(|c| !c.is_empty());
        let has_value = q.get("value").is_some_and(|v| !v.is_null());
        if let (true, Some(u), true) = (is_ucum, unit, has_value) {
            found.push((loinc_of(part.get("code")), u.to_string()));
        }
    }
    if let Some(want) = loinc
        && let Some((_, u)) = found.iter().find(|(c, _)| c.as_deref() == Some(want))
    {
        return Some(u.clone());
    }
    if found.len() == 1 {
        found.pop().map(|(_, u)| u)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lab(basis: Value) -> ObservationIn {
        ObservationIn::from_json(json!({
            "profile_id": "00000000-0000-0000-0000-000000000001",
            "category": "laboratory",
            "source_kind": "clinical",
            "printed_name": "Creatinine",
            "printed_value": "0.9",
            "printed_unit": "mg/dL",
            "unit_ucum": "mg/dL",
            "value_num": "0.9",
            "ref_low": "0.6",
            "ref_high": "1.2",
            "ref_basis": basis,
            "alias_group": "creatinine",
            "derivation_version": "test",
            "effective_at": "2026-12-07T12:00:00+00:00",
        }))
        .expect("observation")
    }

    fn endpoint_units(o: &ObservationIn) -> (Value, Value) {
        let r = observation(o, "current", EffectivePrecision::Unspecified);
        let range = &r["referenceRange"][0];
        (range["low"]["unit"].clone(), range["high"]["unit"].clone())
    }

    /// Bounds whose basis has no unit are exported with no unit, whatever unit the value has; a
    /// row stored before the basis existed still exports the value's display unit, and a basis in
    /// another unit exports that unit.
    #[test]
    fn a_unitless_basis_exports_unitless_endpoints() {
        let unitless = lab(json!({"source": "received", "unit": null, "lang": "en"}));
        assert_eq!(endpoint_units(&unitless), (Value::Null, Value::Null));
        let legacy = lab(Value::Null);
        assert_eq!(endpoint_units(&legacy), (json!("mg/dL"), json!("mg/dL")));
        let same = lab(json!({"source": "received", "unit": "mg/dL", "lang": "en"}));
        assert_eq!(endpoint_units(&same), (json!("mg/dL"), json!("mg/dL")));
        let other = lab(json!({"source": "received", "unit": "mmol/L", "lang": "en"}));
        assert_eq!(endpoint_units(&other), (json!("mmol/L"), json!("mmol/L")));
    }

    /// A received resource keeps its own time while it states the row's timing (a period, a
    /// partial date); a row dated otherwise writes its own date. An endpoint with no value is not
    /// written.
    #[test]
    fn a_received_time_stays_while_it_states_the_rows_timing() {
        let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).expect("instant");
        let mut o = lab(json!({"source": "received", "unit": "mg/dL", "lang": "en"}));
        o.ref_low = None;
        let period = json!({"start": "2026-12-07T13:00:00+01:00", "end": "2026-12-07T14:00:00+01:00"});
        let Value::Object(sent) = json!({"resourceType": "Observation", "effectivePeriod": period,
                                        "valueQuantity": {"value": 0.9}})
        else {
            return;
        };
        let exact = EffectiveTiming::exact(at("2026-12-07T13:00:00+01:00"));
        let kept = Judged::of_new(&o, exact).apply(sent.clone());
        assert_eq!(kept["effectivePeriod"], period);
        assert!(!kept.contains_key("effectiveDateTime"));
        assert_eq!(
            kept["referenceRange"],
            json!([{"high": {"value": 1.2, "unit": "mg/dL"}}])
        );
        let day = at("2026-12-08T12:00:00+00:00");
        let moved = Judged::of_new(&o, EffectiveTiming::date_only(day, day.date_naive())).apply(sent);
        assert_eq!(moved["effectiveDateTime"], "2026-12-08");
        assert!(!moved.contains_key("effectivePeriod"));
        let Value::Object(month) = json!({"resourceType": "Observation", "effectiveDateTime": "2026-11"}) else {
            return;
        };
        let first = EffectiveTiming::unspecified(at("2026-11-01T00:00:00+00:00"));
        assert_eq!(Judged::of_new(&o, first).apply(month)["effectiveDateTime"], "2026-11");
    }
}
