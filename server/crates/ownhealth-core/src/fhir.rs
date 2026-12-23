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

pub mod file;
pub mod local;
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

/// The unit the stored bounds are exported in, as a display unit and a UCUM code. A basis keeps
/// three cases apart, and so does this match: a row stored before migration 1803 has no basis, and
/// its bounds were read in the value's unit; a basis with no unit holds unitless bounds, exported
/// with no unit whatever unit the value has; a basis with a unit holds bounds in that unit. Bounds
/// in the value's UCUM unit carry its code with the display unit the value shows (the code alone
/// when the value has no display unit), so a reader takes them on the value's scale whatever the
/// display says.
fn bounds_unit<'a>(
    basis: Option<&'a RefBasis>,
    display: Option<&'a str>,
    ucum: Option<&'a str>,
) -> (Option<&'a str>, Option<&'a str>) {
    let ucum = ucum.filter(|u| !u.is_empty());
    match basis {
        None => (display.or(ucum), ucum),
        Some(RefBasis { unit: None, .. }) => (None, None),
        Some(RefBasis { unit: Some(u), .. }) if Some(u.as_str()) == ucum => (display.or(ucum), ucum),
        Some(RefBasis {
            unit: Some(u),
            unit_display_only,
            ..
        }) => {
            let code = (!*unit_display_only && !u.is_empty()).then_some(u.as_str());
            (Some(u.as_str()), code)
        }
    }
}

/// The parts of a received resource a reviewer's edit replaced: each is built from the row when
/// the row is stored ([`stored_observation`]), on the part of the resource the row's value came
/// from. The resource as sent stays as sent ([`Received::sent`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rebuilt {
    /// `value[x]`: the value, its comparator and its unit.
    pub value: bool,
    /// `valueQuantity` unit/code changed (`printed_unit` or `unit_ucum`); when false on a value
    /// rebuild, an existing non-UCUM `system`/`code` on `valueQuantity` is preserved.
    pub unit: bool,
    /// `code`: the analyte's LOINC and name.
    pub code: bool,
    /// `category`.
    pub category: bool,
    /// The effective time.
    pub effective: bool,
}

impl Rebuilt {
    /// The parts an edited column feeds.
    pub fn of_column(&mut self, column: &str) {
        match column {
            "value_num" | "value_cmp" | "value_code" | "value_text" | "printed_value" => {
                self.value = true;
            }
            "printed_unit" | "unit_ucum" => {
                self.value = true;
                self.unit = true;
            }
            "loinc" | "printed_name" => self.code = true,
            "category" => self.category = true,
            "effective_at" => self.effective = true,
            _ => {}
        }
    }

    fn any(&self) -> bool {
        self.value || self.code || self.category || self.effective
    }
}

/// A resource a structured source sent, exactly as it sent it: what a row keeps as `source_fhir`,
/// and reads its version identity, its UCUM code and its language from. It cannot be changed in
/// place. A reviewer's edit is recorded beside it ([`Received::rebuilding`]) and lands only in the
/// stored resource, which [`stored_observation`] builds from it and the row. Serialized, it is the
/// resource as sent and nothing else.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Received {
    sent: Value,
    /// `sent` is known to be the resource as sent, so the row stores it as `source_fhir`. Only a
    /// row stored before migration 1804 whose resource as sent could not be recovered reads its
    /// own stored resource in its place, and never stores it as sent ([`Received::of_row`]).
    #[serde(skip, default = "known")]
    evidence: bool,
    /// The resource a stored row carries (its reviewer's edits included), which a row stored
    /// again from it continues; none for a resource just received.
    #[serde(skip)]
    stored: Option<Value>,
    #[serde(skip)]
    rebuilt: Rebuilt,
}

fn known() -> bool {
    true
}

impl Received {
    /// A resource as a source sent it.
    pub fn new(sent: Value) -> Self {
        Received {
            sent,
            evidence: true,
            stored: None,
            rebuilt: Rebuilt::default(),
        }
    }

    /// A stored row's resource, to store the row again (rederive), continuing the resource the row
    /// is stored with, so a reviewer's earlier edit stays. As sent: its `source_fhir`. A row stored
    /// before migration 1804 has none, and its `fhir` may hold a reviewer's edit, so it is never
    /// taken as sent: `recovered` is the resource as sent when its writer's evidence still holds it
    /// (the accepted review item, or an import that stored it unedited); without it the row's own
    /// resource is read in its place and the new row stores no `source_fhir`.
    pub fn of_row(o: &Observation, recovered: Option<Value>) -> Self {
        let (sent, evidence) = match (&o.source_fhir, recovered) {
            (Some(sent), _) => (sent.clone(), true),
            (None, Some(sent)) => (sent, true),
            (None, None) => (o.fhir.clone(), false),
        };
        Received {
            sent,
            evidence,
            stored: Some(o.fhir.clone()),
            rebuilt: Rebuilt::default(),
        }
    }

    /// The resource as its source sent it (see [`Received::evidence`]).
    pub fn sent(&self) -> &Value {
        &self.sent
    }

    /// The resource as sent, when it is known to be: what the row stores as `source_fhir`.
    pub fn evidence(&self) -> Option<&Value> {
        self.evidence.then_some(&self.sent)
    }

    /// This resource with `parts` built from the row when it is stored, as a reviewer edited them.
    pub fn rebuilding(mut self, parts: Rebuilt) -> Self {
        self.rebuilt = parts;
        self
    }

    /// The resource the stored one is built from.
    fn base(&self) -> &Value {
        self.stored.as_ref().unwrap_or(&self.sent)
    }
}

/// The part of a received Observation a row's value came from, as its importer named it in the
/// row's `import_ref` (`<bundle>/Observation/<id>` for the resource's own value,
/// `...#component<n>` for a component).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ValuePart {
    /// Not named: told by the row's LOINC ([`Judged::apply`]).
    #[default]
    Unknown,
    /// The resource's own value.
    Resource,
    /// Component `n`.
    Component(usize),
}

impl ValuePart {
    pub fn of_import_ref(import_ref: Option<&str>) -> Self {
        let Some(reference) = import_ref.filter(|r| !r.is_empty()) else {
            return ValuePart::Unknown;
        };
        match reference.rsplit_once('#') {
            None => ValuePart::Resource,
            Some((_, fragment)) => fragment
                .strip_prefix("component")
                .and_then(|n| n.parse().ok())
                .map_or(ValuePart::Unknown, ValuePart::Component),
        }
    }
}

/// The columns of a lab row, as it is stored, that the judgment-dependent parts of its FHIR
/// Observation are built from: the flag, the bounds with their basis and printed text, the value's
/// unit and UCUM code, and the timing; and the part of a received resource the row's value came
/// from. Every stored resource carries exactly the parts these build ([`stored_observation`],
/// [`rederived_observation`]), so no reader of the resource sees a flag, range, unit or date the
/// row does not store.
#[derive(Debug, Clone, Copy)]
pub struct Judged<'a> {
    interpretation: Option<&'a str>,
    ref_low: Option<&'a Decimal>,
    ref_high: Option<&'a Decimal>,
    ref_applies: Option<&'a Value>,
    printed_ref_range: Option<&'a str>,
    printed_unit: Option<&'a str>,
    unit_ucum: Option<&'a str>,
    basis: Option<&'a RefBasis>,
    loinc: Option<&'a str>,
    timing: EffectiveTiming,
    part: ValuePart,
}

impl<'a> Judged<'a> {
    /// A row about to be committed with `timing`.
    pub fn of_new(o: &'a ObservationIn, timing: EffectiveTiming) -> Self {
        Judged {
            interpretation: o.interpretation.as_deref(),
            ref_low: o.ref_low.as_ref(),
            ref_high: o.ref_high.as_ref(),
            ref_applies: o.ref_applies.as_ref(),
            printed_ref_range: o.printed_ref_range.as_deref(),
            printed_unit: o.printed_unit.as_deref(),
            unit_ucum: o.unit_ucum.as_deref(),
            basis: o.ref_basis.as_ref(),
            loinc: o.loinc.as_deref(),
            timing,
            part: ValuePart::Unknown,
        }
    }

    /// A stored row, with the timing it is stored with.
    pub fn of_stored(o: &'a Observation) -> Self {
        Judged {
            interpretation: o.interpretation.as_deref(),
            ref_low: o.ref_low.as_ref(),
            ref_high: o.ref_high.as_ref(),
            ref_applies: o.ref_applies.as_ref(),
            printed_ref_range: o.printed_ref_range.as_deref(),
            printed_unit: o.printed_unit.as_deref(),
            unit_ucum: o.unit_ucum.as_deref(),
            basis: o.basis(),
            loinc: o.loinc.as_deref(),
            timing: o.timing(),
            part: ValuePart::Unknown,
        }
    }

    /// The row whose value came from `part` of its received resource.
    pub fn from_part(self, part: ValuePart) -> Self {
        Judged { part, ..self }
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

    /// Effective display unit for this row's value and same-scale range endpoints: `carried_ucum`
    /// only when an archive approval explicitly re-expressed the row while keeping `printed_unit`
    /// as evidence, else `printed_unit`.
    fn display_unit(&self) -> Option<&'a str> {
        self.basis
            .filter(|b| b.reexpressed)
            .and_then(|b| b.carried_ucum.as_deref())
            .or(self.printed_unit)
    }

    /// `referenceRange`: the stored bounds, each endpoint in the unit of its basis ([`bounds_unit`]),
    /// the selected range's age/sex applicability (`ref_applies`), and the printed text; none when
    /// the row stores neither.
    fn reference_range(&self) -> Value {
        let (unit, code) = bounds_unit(self.basis, self.display_unit(), self.unit_ucum);
        // an endpoint is written only with its value: a unit alone states no bound
        let endpoint = |v: Option<&Decimal>| match v {
            Some(_) => drop_none(vec![
                ("value", num(v)),
                ("unit", s(unit)),
                ("system", s(code.map(|_| UCUM))),
                ("code", s(code)),
            ]),
            None => Value::Null,
        };
        let (age, applies_to) = self.ref_applies.and_then(Value::as_object).map_or(
            (Value::Null, Value::Null),
            |applies| {
                let age_end = |keys: [(&str, &str); 5]| {
                    keys.into_iter().find_map(|(k, u)| {
                        applies.get(k).filter(|v| !v.is_null()).map(|v| {
                            json!({"value": v, "unit": u, "system": UCUM, "code": u})
                        })
                    })
                };
                let low = age_end([
                    ("age_min", "a"),
                    ("age_min_months", "mo"),
                    ("age_min_days", "d"),
                    ("age_min_hours", "h"),
                    ("age_min_minutes", "min"),
                ]);
                let high = age_end([
                    ("age_max", "a"),
                    ("age_max_months", "mo"),
                    ("age_max_days", "d"),
                    ("age_max_hours", "h"),
                    ("age_max_minutes", "min"),
                ]);
                let age = drop_none(vec![
                    ("low", low.unwrap_or(Value::Null)),
                    ("high", high.unwrap_or(Value::Null)),
                ]);
                let age = if age.as_object().is_none_or(Map::is_empty) {
                    Value::Null
                } else {
                    age
                };
                let concept = |code: &str, display: &str| {
                    json!({"coding": [{"system": "http://snomed.info/sct", "code": code, "display": display}]})
                };
                let sex = match applies.get("sex").and_then(Value::as_str) {
                    Some("female") => Some(concept("248152002", "Female")),
                    Some("male") => Some(concept("248153007", "Male")),
                    _ => None,
                };
                // read back without it, the range would judge a recorded pregnancy (issue 432)
                let not_pregnant = (applies.get("pregnancy") == Some(&Value::Bool(false)))
                    .then(|| concept("60001007", "Not pregnant"));
                let applies_to: Vec<Value> = sex.into_iter().chain(not_pregnant).collect();
                let applies_to = if applies_to.is_empty() {
                    Value::Null
                } else {
                    Value::Array(applies_to)
                };
                (age, applies_to)
            },
        );
        // When a range is evidence-only (`inactive` or `unfit`), emit no `low`, `high`, or `referenceRange.text`
        // so an older importer that ignores our extensions has nothing to judge from. Carry the
        // inactive marker and evidence text solely in our extensions so our importer restores them.
        if self.basis.is_some_and(|b| b.inactive || b.unfit) {
            let mut extensions = Vec::new();
            if self.printed_ref_range.is_some() || self.ref_low.is_some() || self.ref_high.is_some() {
                extensions.push(json!({"url": local::REF_BASIS_INACTIVE_EXTENSION, "valueBoolean": true}));
                if let Some(t) = self.printed_ref_range.filter(|t| !t.is_empty()) {
                    extensions.push(json!({"url": local::REF_BASIS_INACTIVE_TEXT_EXTENSION, "valueString": t}));
                }
            }
            if extensions.is_empty() {
                return Value::Null;
            }
            return Value::Array(vec![json!({"extension": extensions})]);
        }
        // Write `REF_BASIS_UNITLESS_EXTENSION` only when the value actually carries a real unit
        // (skip dimensionless UCUM codes like `1`, `{INR}`, and `[pH]` when `printed_unit` is
        // absent, so unitless analytes survive an export->import round trip and keep judging).
        let is_dimensionless_code =
            |u: &str| u.is_empty() || u == "1" || u == "[pH]" || (u.starts_with('{') && u.ends_with('}'));
        let has_real_unit = self.printed_unit.is_some_and(|u| !u.is_empty())
            || self.unit_ucum.is_some_and(|u| !is_dimensionless_code(u));
        let mut extensions = Vec::new();
        if self.basis.is_some_and(|b| b.unit.is_none())
            && (self.ref_low.is_some() || self.ref_high.is_some())
            && has_real_unit
        {
            extensions.push(json!({"url": local::REF_BASIS_UNITLESS_EXTENSION, "valueBoolean": true}));
        }
        let range_extensions = if extensions.is_empty() {
            Value::Null
        } else {
            Value::Array(extensions)
        };
        let reference = drop_none(vec![
            ("low", endpoint(self.ref_low)),
            ("high", endpoint(self.ref_high)),
            ("appliesTo", applies_to),
            ("age", age),
            ("text", s(self.printed_ref_range)),
            ("extension", range_extensions),
        ]);
        if reference.as_object().is_none_or(Map::is_empty) {
            Value::Null
        } else {
            Value::Array(vec![reference])
        }
    }

    /// `valueQuantity` `unit`, `system` and `code`: the display unit (or `carried_ucum` only when
    /// an archive approval explicitly re-expressed the row while keeping the paper's `printed_unit`
    /// as evidence), and the UCUM code when the row stores one.
    fn quantity_unit(&self) -> [(&'static str, Value); 3] {
        let display = self.display_unit();
        [
            ("unit", s(display)),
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

    /// Write the row's effective time on `resource`, in place of any it has.
    fn put_effective(&self, resource: &mut Map<String, Value>) {
        for k in EFFECTIVE_X {
            resource.shift_remove(k);
        }
        resource.insert("effectiveDateTime".into(), self.effective());
    }

    /// `resource` with every part this builds set from the row: the effective time on the resource,
    /// and the flag, range and quantity unit on the part the row's value came from ([`Judged::part`]).
    /// A part the row stores none of is removed. See [`Judged::try_apply`] for a part that cannot be
    /// told.
    pub fn apply(&self, resource: Map<String, Value>) -> Map<String, Value> {
        match self.try_apply(resource) {
            Ok(r) | Err((r, _)) => r,
        }
    }

    /// [`Judged::apply`], telling when the part the row's value came from cannot be told (no part
    /// named, several valued parts, none coded with the row's LOINC): then no part states the row's
    /// judgment, so none keeps a flag or range either, and the error says so.
    pub fn try_apply(
        &self,
        mut resource: Map<String, Value>,
    ) -> std::result::Result<Map<String, Value>, (Map<String, Value>, String)> {
        // the resource's own time (a partial date, a period, an instant at its offset) stays while
        // it states the row's timing, at the row's precision, read as the importer reads it; the
        // row's is written otherwise. A resource that sent no time gets none: the row's is then a
        // storage fallback, the import clock, unless a reviewer gave one (`Rebuilt::effective`)
        if let Some(sent) = time::resource_timing(&resource) {
            let states_row = sent.precision() == self.timing.precision()
                && Judged { timing: sent, ..*self }.effective() == self.effective();
            if !states_row {
                self.put_effective(&mut resource);
            }
        }
        match locate(&resource, self.part, self.loinc) {
            Ok(at) => {
                if let Some(part) = part_mut(&mut resource, at) {
                    put(part, "interpretation", self.interpretation());
                    put(part, "referenceRange", self.reference_range());
                    if let Some(Value::Object(q)) = part.get_mut("valueQuantity") {
                        let qty_display = q
                            .get("unit")
                            .and_then(Value::as_str)
                            .or_else(|| q.get("code").and_then(Value::as_str));
                        let keep_non_ucum = self.unit_ucum.is_none_or(str::is_empty)
                            && qty_display == self.printed_unit
                            && q.get("system")
                                .and_then(Value::as_str)
                                .is_some_and(|sys| !sys.is_empty() && sys != UCUM);
                        if !keep_non_ucum {
                            for (k, v) in self.quantity_unit() {
                                put(q, k, v);
                            }
                        }
                    }
                }
                Ok(resource)
            }
            Err(candidates) => {
                for at in &candidates {
                    if let Some(part) = part_mut(&mut resource, *at) {
                        part.shift_remove("interpretation");
                        part.shift_remove("referenceRange");
                    }
                }
                let why = format!(
                    "the part of the resource the row's value came from cannot be told ({:?}, LOINC {:?}, {} valued parts)",
                    self.part,
                    self.loinc,
                    candidates.len()
                );
                Err((resource, why))
            }
        }
    }
}

const EFFECTIVE_X: [&str; 4] = [
    "effectiveDateTime",
    "effectiveInstant",
    "effectivePeriod",
    "effectiveTiming",
];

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

/// A part of an Observation holds a value: any `value[x]`.
fn valued(m: &Map<String, Value>) -> bool {
    m.keys().any(|k| k.starts_with("value"))
}

/// Where in an Observation a row's value came from: `Ok(None)` the resource itself, `Ok(Some(i))`
/// component `i`. The part the importer named ([`ValuePart`]) when the resource has it; else the
/// resource itself when no component has a value; else the one valued part coded with `loinc`;
/// else the only valued part. `Err` with every valued part when it cannot be told.
fn locate(
    resource: &Map<String, Value>,
    part: ValuePart,
    loinc: Option<&str>,
) -> std::result::Result<Option<usize>, Vec<Option<usize>>> {
    let components = resource.get("component").and_then(Value::as_array);
    match part {
        ValuePart::Component(n) if components.and_then(|cs| cs.get(n)).is_some_and(Value::is_object) => {
            return Ok(Some(n));
        }
        ValuePart::Resource if valued(resource) => return Ok(None),
        _ => {}
    }
    let valued_components: Vec<(usize, Option<String>)> = components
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
    if valued_components.is_empty() {
        return Ok(None);
    }
    let top = valued(resource).then(|| loinc_of(resource.get("code")));
    let mut parts: Vec<(Option<usize>, Option<String>)> = top.into_iter().map(|c| (None, c)).collect();
    parts.extend(valued_components.into_iter().map(|(i, c)| (Some(i), c)));
    let coded: Vec<Option<usize>> = parts
        .iter()
        .filter(|(_, c)| loinc.is_some() && c.as_deref() == loinc)
        .map(|(i, _)| *i)
        .collect();
    match (coded.as_slice(), parts.as_slice()) {
        ([one], _) => Ok(*one),
        ([], [(only, _)]) => Ok(*only),
        _ => Err(parts.into_iter().map(|(i, _)| i).collect()),
    }
}

/// The part [`locate`] found: the resource, or component `i`.
fn part_mut(resource: &mut Map<String, Value>, at: Option<usize>) -> Option<&mut Map<String, Value>> {
    match at {
        None => Some(resource),
        Some(i) => resource
            .get_mut("component")
            .and_then(Value::as_array_mut)
            .and_then(|cs| cs.get_mut(i))
            .and_then(Value::as_object_mut),
    }
}

/// The resource a row is stored with. For a received resource (`o.fhir`): the resource it
/// continues ([`Received`]), with the parts a reviewer edited built from the row on the part its
/// value came from (`part`), and every judgment-dependent part built from the row
/// ([`Judged::apply`]). Else the resource built from the row. Every writer stores this through
/// `commit_observation`, after the row was judged.
pub fn stored_observation(o: &ObservationIn, status: &str, timing: EffectiveTiming, part: ValuePart) -> Value {
    let Some((received, Value::Object(base))) = o.fhir.as_ref().map(|r| (r, r.base())) else {
        return built_observation(o, status, timing);
    };
    let mut resource = base.clone();
    let rebuilt = received.rebuilt;
    if rebuilt.any() {
        let Value::Object(built) = built_observation(o, status, timing) else {
            unreachable!("an Observation is built as an object");
        };
        if rebuilt.category {
            put(
                &mut resource,
                "category",
                built.get("category").cloned().unwrap_or(Value::Null),
            );
        }
        if rebuilt.effective {
            Judged::of_new(o, timing).put_effective(&mut resource);
        }
        // the value and code edits go on the part the row's value came from; when it cannot be
        // told they stay on the row's columns only, and the commit removes the flag and range the
        // candidates carry (`Judged::try_apply`)
        if (rebuilt.value || rebuilt.code)
            && let Ok(at) = locate(&resource, part, o.loinc.as_deref())
            && let Some(target) = part_mut(&mut resource, at)
        {
            if rebuilt.value {
                let preserved_non_ucum = if !rebuilt.unit {
                    target.get("valueQuantity").and_then(Value::as_object).and_then(|q| {
                        let sys = q.get("system").and_then(Value::as_str)?;
                        (sys != UCUM).then(|| (sys.to_string(), q.get("code").cloned()))
                    })
                } else {
                    None
                };
                target.retain(|k, _| !k.starts_with("value"));
                for (k, v) in built.iter().filter(|(k, _)| k.starts_with("value")) {
                    target.insert(k.clone(), v.clone());
                }
                if let Some((sys, code)) = preserved_non_ucum
                    && let Some(q) = target.get_mut("valueQuantity").and_then(Value::as_object_mut)
                {
                    q.insert("system".into(), Value::String(sys));
                    if let Some(code) = code {
                        q.insert("code".into(), code);
                    } else {
                        q.shift_remove("code");
                    }
                }
            }
            if rebuilt.code {
                put(target, "code", built.get("code").cloned().unwrap_or(Value::Null));
            }
        }
    }
    Value::Object(Judged::of_new(o, timing).from_part(part).apply(resource))
}

/// The resource built from a row's columns alone.
fn built_observation(o: &ObservationIn, status: &str, timing: EffectiveTiming) -> Value {
    observation_with_date(
        o,
        status,
        timing.precision(),
        timing
            .stored_date()
            .filter(|_| timing.precision() == EffectivePrecision::Date),
    )
}

/// A stored row's resource with its judgment-dependent parts built again from its columns, the
/// row's value read from the part of the resource its `import_ref` names. A row written through
/// `commit_observation` stores exactly this; a different value means a writer stored a part the row
/// does not say (a stale flag, range, unit or date). An error when the stored resource is no
/// Observation, or the part the row's value came from cannot be told, so no check passes on a
/// resource it could not read.
pub fn rederived_observation(o: &Observation, import_ref: Option<&str>) -> std::result::Result<Value, String> {
    let Value::Object(stored) = &o.fhir else {
        return Err(format!("the stored resource is not an object: {}", o.fhir));
    };
    if stored.get("resourceType").and_then(Value::as_str) != Some("Observation") {
        return Err(format!("the stored resource is not an Observation: {}", o.fhir));
    }
    Judged::of_stored(o)
        .from_part(ValuePart::of_import_ref(import_ref))
        .try_apply(stored.clone())
        .map(Value::Object)
        .map_err(|(_, why)| why)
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
            drop_none(vec![
                (
                    "code",
                    text(m.schedule_text.as_deref()).map_or(Value::Null, |t| json!({"text": t})),
                ),
                (
                    "repeat",
                    m.schedule.as_ref().map_or(Value::Null, |sc| {
                        drop_none(vec![
                            (
                                "dayOfWeek",
                                if sc.days.is_empty() {
                                    Value::Null
                                } else {
                                    json!(sc.days)
                                },
                            ),
                            (
                                "timeOfDay",
                                if sc.times.is_empty() {
                                    Value::Null
                                } else {
                                    json!(sc.times.iter().map(|t| format!("{t}:00")).collect::<Vec<_>>())
                                },
                            ),
                        ])
                    }),
                ),
            ]),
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
                .filter(|n| crate::records::valid_dose_number(i64::from(*n)))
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

/// A visit status and the FHIR R4 Encounter status that exports it. Any other visit took place:
/// `finished`.
const ENCOUNTER_STATUSES: [(&str, &str); 2] = [("planned", "planned"), ("cancelled", "cancelled")];

/// FHIR R4 Encounter statuses that mean the visit took place.
const COMPLETED_ENCOUNTER_STATUSES: [&str; 5] = ["arrived", "triaged", "in-progress", "onleave", "finished"];

pub(crate) fn encounter_status(v: &VisitIn) -> &'static str {
    ENCOUNTER_STATUSES
        .iter()
        .find(|(visit, _)| v.visit_status.as_deref() == Some(*visit))
        .map_or("finished", |&(_, status)| status)
}

/// The visit status a received FHIR R4 Encounter status says: `planned`, `cancelled`, or
/// `completed` for statuses that mean the visit took place (`arrived`, `triaged`, `in-progress`,
/// `onleave`, `finished`). Returns `None` for `unknown`, unlisted values, or a missing status.
pub fn visit_status_of(encounter_status: Option<&str>) -> Option<&'static str> {
    let status = encounter_status?;
    if let Some(&(visit, _)) = ENCOUNTER_STATUSES.iter().find(|(_, s)| *s == status) {
        return Some(visit);
    }
    COMPLETED_ENCOUNTER_STATUSES.contains(&status).then_some("completed")
}

/// A visit as a FHIR R4 Encounter. R4 needs a class: a visit typed by hand is ambulatory (AMB).
pub fn encounter(v: &VisitIn) -> Value {
    let class = v.class.as_deref().filter(|c| !c.is_empty()).unwrap_or("AMB");
    let status = encounter_status(v);
    drop_none(vec![
        ("resourceType", json!("Encounter")),
        ("status", json!(status)),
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

/// The part of a received Observation a row's value came from: the resource, or the component its
/// importer named; told as the row's judgment is written on it ([`locate`]). None when it cannot be
/// told. What the row's value was sent with (its unit, its ranges) is read on this part only.
pub fn value_part<'r>(resource: &'r Value, part: ValuePart, loinc: Option<&str>) -> Option<&'r Map<String, Value>> {
    let resource = resource.as_object()?;
    match locate(resource, part, loinc).ok()? {
        None => Some(resource),
        Some(i) => resource.get("component")?.as_array()?.get(i)?.as_object(),
    }
}

/// [`value_part`] to change: the part the row's judgment is written on. None when it cannot be told,
/// and then no part holds that judgment ([`Judged::try_apply`]).
pub fn value_part_mut<'r>(
    resource: &'r mut Value,
    part: ValuePart,
    loinc: Option<&str>,
) -> Option<&'r mut Map<String, Value>> {
    let resource = resource.as_object_mut()?;
    let at = locate(resource, part, loinc).ok()?;
    part_mut(resource, at)
}

/// The UCUM code a received Observation sent with the value of the part a row's value came from:
/// that part's `valueQuantity.code` when its `system` is UCUM. The part is the one the row's
/// judgment is written on ([`locate`], from the part its importer named and the row's `loinc`), so
/// the code another part sent never answers: none when the part cannot be told or sent no code.
/// Rows read it only through `ownhealth_normalize::value_ucum`, which also reads a reviewer's
/// correction (a scan in `ownhealth-api/tests/value_unit_readers.rs` refuses any other reader).
pub fn sent_ucum(resource: &Value, part: ValuePart, loinc: Option<&str>) -> Option<String> {
    let q = value_part(resource, part, loinc)?.get("valueQuantity")?.as_object()?;
    let has_value = q.get("value").is_some_and(|v| !v.is_null());
    let is_ucum = q.get("system").and_then(Value::as_str) == Some(UCUM);
    (has_value && is_ucum)
        .then(|| q.get("code").and_then(Value::as_str).filter(|c| !c.is_empty()))
        .flatten()
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::RecordIn;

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
            json!([{"high": {"value": 1.2, "unit": "mg/dL", "system": UCUM, "code": "mg/dL"}}])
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

    /// The endpoints of a range in the value's UCUM unit carry that code with the display unit the
    /// value shows, so the range is read in the value's unit wherever the resource goes; with no
    /// display unit the code is the unit.
    #[test]
    fn endpoints_in_the_values_ucum_unit_carry_its_code() {
        let mut o = lab(json!({"source": "received", "unit": "mg/dL", "lang": "en"}));
        o.printed_unit = Some("milligrams per deciliter".into());
        let r = observation(&o, "current", EffectivePrecision::Unspecified);
        for end in ["low", "high"] {
            let q = &r["referenceRange"][0][end];
            assert_eq!(q["unit"], "milligrams per deciliter", "{q}");
            assert_eq!((&q["system"], &q["code"]), (&json!(UCUM), &json!("mg/dL")), "{q}");
        }
        o.printed_unit = None;
        let r = observation(&o, "current", EffectivePrecision::Unspecified);
        let q = &r["referenceRange"][0]["low"];
        assert_eq!((&q["unit"], &q["code"]), (&json!("mg/dL"), &json!("mg/dL")), "{q}");
        let legacy = lab(Value::Null);
        let q = &observation(&legacy, "current", EffectivePrecision::Unspecified)["referenceRange"][0]["high"];
        assert_eq!((&q["unit"], &q["code"]), (&json!("mg/dL"), &json!("mg/dL")), "{q}");
    }

    /// A partial date states only a time of that precision: an exact instant at its first moment is
    /// another timing, and is written.
    #[test]
    fn an_exact_instant_replaces_the_partial_date_it_falls_on() {
        let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).expect("instant");
        let o = lab(json!({"source": "received", "unit": "mg/dL", "lang": "en"}));
        for partial in ["2026-11", "2026"] {
            let Value::Object(sent) = json!({"resourceType": "Observation", "effectiveDateTime": partial}) else {
                return;
            };
            let first = if partial == "2026" {
                "2026-01-01T00:00:00+00:00"
            } else {
                "2026-11-01T00:00:00+00:00"
            };
            let exact = Judged::of_new(&o, EffectiveTiming::exact(at(first))).apply(sent);
            assert_eq!(exact["effectiveDateTime"], first, "{partial}");
        }
    }

    /// A resource that sent no time gets none from the row: the time the row holds is a storage
    /// fallback (the import clock), which no source or reviewer gave.
    #[test]
    fn a_resource_with_no_time_is_given_none() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-09T10:11:12+00:00").expect("instant");
        let o = lab(json!({"source": "received", "unit": "mg/dL", "lang": "en"}));
        let Value::Object(sent) = json!({"resourceType": "Observation", "valueQuantity": {"value": 0.9}}) else {
            return;
        };
        let stored = Judged::of_new(&o, EffectiveTiming::unspecified(at)).apply(sent);
        assert!(
            ["effectiveDateTime", "effectiveInstant", "effectivePeriod"]
                .iter()
                .all(|k| !stored.contains_key(*k)),
            "{stored:?}"
        );
    }

    fn panel() -> Map<String, Value> {
        let flag = |c: &str| json!([{"coding": [{"code": c}]}]);
        let Value::Object(m) = json!({
            "resourceType": "Observation",
            "effectiveDateTime": "2026-12-07T12:00:00+00:00",
            "component": [
                {"code": {"coding": [{"system": "http://loinc.org", "code": "2160-0"}]},
                 "valueQuantity": {"value": 0.9, "unit": "mg/dL"}, "interpretation": flag("L")},
                {"code": {"coding": [{"system": "http://loinc.org", "code": "2160-0"}]},
                 "valueQuantity": {"value": 1.9, "unit": "mg/dL"}, "interpretation": flag("L")},
                {"code": {"coding": [{"system": "http://loinc.org", "code": "5821-4"}]},
                 "valueInteger": 9, "interpretation": flag("L")},
            ],
        }) else {
            unreachable!()
        };
        m
    }

    /// The importer names the part a row's value came from; that part takes the row's judgment
    /// whatever its code (two components with one LOINC) or value type, and no other part changes.
    #[test]
    fn the_named_component_takes_the_rows_judgment() {
        assert_eq!(
            ValuePart::of_import_ref(Some("b/Observation/x#component2")),
            ValuePart::Component(2)
        );
        assert_eq!(ValuePart::of_import_ref(Some("b/Observation/x")), ValuePart::Resource);
        assert_eq!(ValuePart::of_import_ref(None), ValuePart::Unknown);
        let mut o = lab(json!({"source": "received", "unit": "mg/dL", "lang": "en"}));
        o.interpretation = Some("H".into());
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-07T12:00:00+00:00").expect("instant");
        let timing = EffectiveTiming::unspecified(at);
        for n in 0..3 {
            let sent = panel();
            let stored = Judged::of_new(&o, timing)
                .from_part(ValuePart::Component(n))
                .try_apply(sent.clone())
                .expect("the named part");
            for (i, c) in stored["component"].as_array().expect("components").iter().enumerate() {
                if i == n {
                    assert_eq!(c["interpretation"][0]["coding"][0]["code"], "H", "component {n}");
                    assert_eq!(c["referenceRange"][0]["high"]["value"], 1.2, "component {n}");
                } else {
                    assert_eq!(c, &sent["component"][i], "component {n} changed component {i}");
                }
            }
        }
    }

    /// When the part a row's value came from cannot be told, no part keeps a flag or range the row
    /// may not store, and the rederive check is told so instead of passing.
    #[test]
    fn an_untold_part_keeps_no_flag_and_fails_the_check() {
        let mut o = lab(json!({"source": "received", "unit": "mg/dL", "lang": "en"}));
        o.interpretation = Some("H".into());
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-07T12:00:00+00:00").expect("instant");
        let Err((stored, why)) = Judged::of_new(&o, EffectiveTiming::unspecified(at)).try_apply(panel()) else {
            panic!("two components coded with the row's LOINC were told apart");
        };
        assert!(why.contains("cannot be told"), "{why}");
        for c in stored["component"].as_array().expect("components").iter().take(2) {
            assert!(
                c.get("interpretation").is_none() && c.get("referenceRange").is_none(),
                "{c}"
            );
        }
    }

    /// A reviewer's edit of a component's value is built on that component of the stored resource;
    /// the resource as sent is kept as sent, and serializes as nothing else.
    #[test]
    fn an_edit_lands_on_its_component_and_never_on_the_resource_as_sent() {
        let mut o = lab(json!({"source": "received", "unit": "mg/dL", "lang": "en"}));
        o.value_num = Some(Decimal::new(25, 1));
        o.printed_value = "2.5".into();
        let sent = Value::Object(panel());
        let mut parts = Rebuilt::default();
        parts.of_column("value_num");
        o.fhir = Some(Received::new(sent.clone()).rebuilding(parts));
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-07T12:00:00+00:00").expect("instant");
        let stored = stored_observation(&o, "current", EffectiveTiming::unspecified(at), ValuePart::Component(1));
        assert_eq!(stored["component"][1]["valueQuantity"]["value"], 2.5, "{stored}");
        assert!(stored.get("valueQuantity").is_none(), "{stored}");
        assert_eq!(stored["component"][0], sent["component"][0]);
        let received = o.fhir.as_ref().expect("received");
        assert_eq!(received.sent(), &sent);
        assert_eq!(serde_json::to_value(received).expect("json"), sent);
    }

    /// The code a part sent is read on that part only: a display-only component beside a coded
    /// one, or a component sharing its LOINC with another, never takes the other's code.
    #[test]
    fn the_code_sent_is_read_on_the_rows_own_part() {
        let q = |v: f64, code: Option<&str>| match code {
            Some(c) => json!({"value": v, "unit": c, "system": UCUM, "code": c}),
            None => json!({"value": v, "unit": "mg/dL"}),
        };
        let coded = |loinc: &str| json!({"coding": [{"system": "http://loinc.org", "code": loinc}]});
        let panel = |a: Value, b: Value| json!({"resourceType": "Observation", "component": [a, b]});
        let display = panel(
            json!({"code": coded("8480-6"), "valueQuantity": q(120.0, Some("mm[Hg]"))}),
            json!({"code": coded("2345-7"), "valueQuantity": q(120.0, None)}),
        );
        let first = ValuePart::of_import_ref(Some("b/Observation/p#component0"));
        let second = ValuePart::of_import_ref(Some("b/Observation/p#component1"));
        assert_eq!(sent_ucum(&display, second, Some("2345-7")), None);
        assert_eq!(sent_ucum(&display, ValuePart::Unknown, Some("2345-7")), None);
        assert_eq!(sent_ucum(&display, first, Some("8480-6")).as_deref(), Some("mm[Hg]"));
        let same = panel(
            json!({"code": coded("2160-0"), "valueQuantity": q(0.9, Some("mg/dL"))}),
            json!({"code": coded("2160-0"), "valueQuantity": q(80.0, Some("umol/L"))}),
        );
        assert_eq!(sent_ucum(&same, second, Some("2160-0")).as_deref(), Some("umol/L"));
        assert_eq!(sent_ucum(&same, first, Some("2160-0")).as_deref(), Some("mg/dL"));
        // two parts with the row's LOINC and none named: the part cannot be told
        assert_eq!(sent_ucum(&same, ValuePart::Unknown, Some("2160-0")), None);
        let single =
            json!({"resourceType": "Observation", "code": coded("2345-7"), "valueQuantity": q(5.5, Some("mmol/L"))});
        let resource = ValuePart::of_import_ref(Some("b/Observation/s"));
        assert_eq!(sent_ucum(&single, resource, Some("2345-7")).as_deref(), Some("mmol/L"));
        assert_eq!(sent_ucum(&single, ValuePart::Unknown, None).as_deref(), Some("mmol/L"));
    }

    #[test]
    fn a_dose_number_is_one_to_ninety_nine_or_absent_everywhere() {
        let vaccine = |dose: Value| {
            RecordIn::from_json(
                "immunization",
                json!({"profile_id": uuid::Uuid::nil(), "vaccine": "Synthetic flu", "dose_number": dose}),
            )
        };
        for bad in [json!(-1), json!(0), json!(100)] {
            let err = vaccine(bad.clone()).expect_err("refused").to_string();
            assert!(err.contains("dose_number"), "{bad}: {err}");
        }
        for good in [json!(null), json!(1), json!(99)] {
            assert!(vaccine(good.clone()).is_ok(), "{good}");
        }
        // a legacy row read back with a number outside the range exports no dose
        let legacy = ImmunizationIn {
            common: crate::records::Common {
                profile_id: uuid::Uuid::nil(),
                effective_at: None,
                sensitivity: Vec::new(),
                fhir: None,
            },
            vaccine: "Synthetic flu".into(),
            code_system: None,
            code: None,
            occurred: None,
            dose_number: Some(-1),
            lot: None,
        };
        assert_eq!(immunization(&legacy).get("protocolApplied"), None);
        let first = ImmunizationIn {
            dose_number: Some(1),
            ..legacy
        };
        assert_eq!(
            immunization(&first)["protocolApplied"],
            json!([{"doseNumberPositiveInt": 1}])
        );
    }

    fn sample_judged_obs() -> (ObservationIn, EffectiveTiming) {
        let at = chrono::DateTime::parse_from_rfc3339("2026-09-14T08:00:00Z").expect("at");
        let timing = EffectiveTiming::exact(at);
        let obs = ObservationIn::from_json(json!({
            "profile_id": uuid::Uuid::nil(),
            "printed_name": "Glucose",
            "printed_value": "92",
            "printed_unit": "mg/dL",
            "unit_ucum": "mg/dL",
            "value_num": "92",
            "printed_ref_range": "70 - 110",
            "ref_low": "70",
            "ref_high": "110",
            "ref_applies": {"age_min": 18, "sex": "female"},
            "ref_basis": {"source": "received", "unit": null, "lang": "en"},
            "alias_group": "glucose",
            "derivation_version": "test",
            "effective_at": "2026-09-14T08:00:00+00:00",
        }))
        .expect("obs");
        (obs, timing)
    }

    #[test]
    fn judged_fhir_exports_ref_applies_and_unitless_extension() {
        let (obs, timing) = sample_judged_obs();
        let rr = Judged::of_new(&obs, timing).reference_range();
        assert_eq!(rr[0]["age"]["low"]["value"], json!(18));
        assert_eq!(rr[0]["age"]["low"]["code"], json!("a"));
        assert_eq!(rr[0]["appliesTo"][0]["coding"][0]["code"], json!("248152002"));
        assert_eq!(rr[0]["extension"][0]["url"], json!(local::REF_BASIS_UNITLESS_EXTENSION));
        assert_eq!(rr[0]["extension"][0]["valueBoolean"], json!(true));
    }

    /// Issue 432: a range for people who are not pregnant keeps saying so in an export, beside its
    /// sex, so a reimport does not judge a recorded pregnancy with it.
    #[test]
    fn judged_fhir_exports_that_a_range_is_for_people_who_are_not_pregnant() {
        let (mut obs, timing) = sample_judged_obs();
        obs.ref_applies = Some(json!({"sex": "female", "pregnancy": false}));
        let rr = Judged::of_new(&obs, timing).reference_range();
        let codes: Vec<&str> = rr[0]["appliesTo"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["coding"][0]["code"].as_str())
            .collect();
        assert_eq!(codes, ["248152002", "60001007"], "{rr}");
    }

    #[test]
    fn judged_fhir_omits_unitless_extension_for_dimensionless_analytes() {
        let (obs, timing) = sample_judged_obs();
        for code in ["{INR}", "[pH]", "1"] {
            let mut unitless = obs.clone();
            unitless.printed_unit = None;
            unitless.unit_ucum = Some(code.into());
            let rr = Judged::of_new(&unitless, timing).reference_range();
            assert!(
                rr[0].get("extension").is_none(),
                "{code} must not emit REF_BASIS_UNITLESS_EXTENSION: {rr}"
            );
        }
    }

    #[test]
    fn judged_fhir_exports_inactive_extension() {
        let (obs, timing) = sample_judged_obs();
        let mut inactive_obs = obs;
        inactive_obs.ref_low = None;
        inactive_obs.ref_high = None;
        inactive_obs.printed_ref_range = Some("70 - 110".into());
        inactive_obs.ref_basis = Some(RefBasis {
            source: crate::observations::BoundsSource::Printed,
            unit: Some("mg/dL".into()),
            lang: "en".into(),
            inactive: true,
            unfit: false,
            assumed_not_pregnant: false,
            pregnancy_range_sent: false,
            keep_identity: false,
            carried_ucum: None,
            reexpressed: false,
            unit_cleared: false,
            unit_display_only: false,
            keep_method: false,
            method_derived: false,
        });
        let rr_inactive = Judged::of_new(&inactive_obs, timing).reference_range();
        assert!(
            rr_inactive[0].get("text").is_none(),
            "evidence-only range must not emit referenceRange.text: {rr_inactive}"
        );
        assert!(
            rr_inactive[0].get("low").is_none() && rr_inactive[0].get("high").is_none(),
            "evidence-only range must not emit numeric endpoints: {rr_inactive}"
        );
        assert_eq!(
            rr_inactive[0]["extension"][0]["url"],
            json!(local::REF_BASIS_INACTIVE_EXTENSION)
        );
        assert_eq!(rr_inactive[0]["extension"][0]["valueBoolean"], json!(true));
        assert_eq!(
            rr_inactive[0]["extension"][1]["url"],
            json!(local::REF_BASIS_INACTIVE_TEXT_EXTENSION)
        );
        assert_eq!(rr_inactive[0]["extension"][1]["valueString"], json!("70 - 110"));
    }

    #[test]
    fn judged_fhir_preserves_non_ucum_quantity_on_value_only_edit() {
        let (mut obs, timing) = sample_judged_obs();
        obs.unit_ucum = None;
        obs.printed_unit = Some("custom-u".into());
        let sent = serde_json::from_value::<Map<String, Value>>(json!({
            "resourceType": "Observation",
            "effectiveDateTime": "2026-09-14T08:00:00+00:00",
            "valueQuantity": {
                "value": 92,
                "unit": "custom-u",
                "system": "http://example.org/units",
                "code": "CU"
            }
        }))
        .expect("sent");
        let applied = Judged::of_new(&obs, timing).from_part(ValuePart::Resource).apply(sent);
        assert_eq!(applied["valueQuantity"]["system"], json!("http://example.org/units"));
        assert_eq!(applied["valueQuantity"]["code"], json!("CU"));

        // Non-UCUM valueQuantity with `code` only (no `unit`) keeps system/code.
        let mut code_only_obs = obs.clone();
        code_only_obs.printed_unit = Some("CU".into());
        let sent_code_only: Map<String, Value> = serde_json::from_value(json!({
            "resourceType": "Observation",
            "status": "final",
            "effectiveDateTime": "2026-09-14T08:00:00+00:00",
            "valueQuantity": {
                "value": 92,
                "system": "http://example.org/units",
                "code": "CU"
            }
        }))
        .expect("sent_code_only");
        let applied_code_only = Judged::of_new(&code_only_obs, timing)
            .from_part(ValuePart::Resource)
            .apply(sent_code_only);
        assert_eq!(
            applied_code_only["valueQuantity"]["system"],
            json!("http://example.org/units")
        );
        assert_eq!(applied_code_only["valueQuantity"]["code"], json!("CU"));

        // 4936134450: value-only edit preserves non-UCUM system/code; unit edit replaces them.
        let sent_obs = json!({
            "resourceType": "Observation",
            "status": "final",
            "effectiveDateTime": "2026-09-14T08:00:00+00:00",
            "valueQuantity": {
                "value": 92,
                "unit": "custom-u",
                "system": "http://example.org/units",
                "code": "CU"
            }
        });
        let mut value_only = obs.clone();
        value_only.value_num = Some(rust_decimal::Decimal::from(99));
        value_only.printed_value = "99".into();
        let mut r_val = Rebuilt::default();
        r_val.of_column("value_num");
        value_only.fhir = Some(Received::new(sent_obs.clone()).rebuilding(r_val));
        let stored_val = stored_observation(&value_only, "final", timing, ValuePart::Resource);
        assert_eq!(stored_val["valueQuantity"]["value"], json!(99));
        assert_eq!(stored_val["valueQuantity"]["system"], json!("http://example.org/units"));
        assert_eq!(stored_val["valueQuantity"]["code"], json!("CU"));

        let mut unit_edited = value_only;
        unit_edited.printed_unit = Some("mg/dL".into());
        unit_edited.unit_ucum = Some("mg/dL".into());
        let mut r_unit = Rebuilt::default();
        r_unit.of_column("printed_unit");
        unit_edited.fhir = Some(Received::new(sent_obs).rebuilding(r_unit));
        let stored_unit = stored_observation(&unit_edited, "final", timing, ValuePart::Resource);
        assert_eq!(stored_unit["valueQuantity"]["system"], json!(UCUM));
        assert_eq!(stored_unit["valueQuantity"]["code"], json!("mg/dL"));
    }

    #[test]
    fn reexpressed_archive_fhir_bounds_use_effective_display_unit() {
        // CR 4964162880: an archive re-expressed glucose row (printed mg/dL, re-expressed to mmol/L)
        // must label same-scale FHIR referenceRange endpoints with mmol/L (never mg/dL beside code mmol/L),
        // while keeping the basis unit when bounds are on a different scale.
        let (mut obs, timing) = sample_judged_obs();
        obs.printed_unit = Some("mg/dL".into());
        obs.unit_ucum = Some("mmol/L".into());
        obs.value_num = Some(rust_decimal::Decimal::new(51, 1));
        obs.ref_low = Some(rust_decimal::Decimal::new(39, 1));
        obs.ref_high = Some(rust_decimal::Decimal::new(56, 1));
        obs.ref_basis = Some(RefBasis {
            source: crate::observations::BoundsSource::Printed,
            unit: Some("mmol/L".into()),
            lang: "en".into(),
            inactive: false,
            unfit: false,
            assumed_not_pregnant: false,
            pregnancy_range_sent: false,
            keep_identity: false,
            carried_ucum: Some("mmol/L".into()),
            reexpressed: true,
            unit_cleared: false,
            unit_display_only: false,
            keep_method: false,
            method_derived: false,
        });
        let exported = stored_observation(&obs, "final", timing, ValuePart::Resource);
        assert_eq!(
            exported["referenceRange"][0]["low"]["unit"],
            json!("mmol/L"),
            "same-scale re-expressed bounds must use effective display unit mmol/L: {exported}"
        );
        assert_eq!(exported["referenceRange"][0]["low"]["code"], json!("mmol/L"));
        assert_eq!(exported["referenceRange"][0]["high"]["unit"], json!("mmol/L"));
        assert_eq!(exported["valueQuantity"]["unit"], json!("mmol/L"));

        // Different-scale basis (mg/dL or mS/cm bounds next to mmol/L value) keeps the basis unit
        // AND emits its UCUM code so re-import reads it strictly (e.g. mS/cm stays millisiemens/cm).
        obs.ref_basis.as_mut().expect("basis").unit = Some("mS/cm".into());
        let diff_scale = stored_observation(&obs, "final", timing, ValuePart::Resource);
        assert_eq!(diff_scale["referenceRange"][0]["low"]["unit"], json!("mS/cm"));
        assert_eq!(
            diff_scale["referenceRange"][0]["low"]["code"],
            json!("mS/cm"),
            "cross-scale basis must emit UCUM code alongside unit: {diff_scale}"
        );
        assert_eq!(diff_scale["referenceRange"][0]["low"]["system"], json!(UCUM));

        // Display-only basis unit (e.g. `"custom pressure"` or printable ASCII `"custom-u"`) must
        // keep its display label without emitting a UCUM `code` or `system`.
        for label in ["custom pressure", "custom-u"] {
            let basis = obs.ref_basis.as_mut().expect("basis");
            basis.unit = Some(label.into());
            basis.unit_display_only = true;
            let display_only = stored_observation(&obs, "final", timing, ValuePart::Resource);
            assert_eq!(display_only["referenceRange"][0]["low"]["unit"], json!(label));
            assert_eq!(
                display_only["referenceRange"][0]["low"]["code"],
                Value::Null,
                "display-only label {label:?} must not emit a UCUM code: {display_only}"
            );
            assert_eq!(
                display_only["referenceRange"][0]["low"]["system"],
                Value::Null,
                "display-only label {label:?} must not emit UCUM system: {display_only}"
            );
        }
    }
}
