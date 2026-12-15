//! The facts of a shared ancestor, derived on read from its inputs
//! (`docs/design/shared-ancestor-sources.md`, section 5.4).
//!
//! Files and people only add inputs: an eligible publication says what one file said about the
//! ancestor, and an authored change says what a person set, cleared, released or chose for one
//! field. [`resolve`] is the one function that turns them into the facts every reader shows. It is
//! pure: no I/O, no clock, and the order of its inputs never changes its output.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{DatePrecision, FamilyCondition, Member, MemberIn, date_bounds};

/// The kind of namespace a source stream lives in (section 5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NsKind {
    ShcSigner,
    Connector,
    FhirBase,
    CcdaRoot,
}

impl NsKind {
    pub fn as_str(self) -> &'static str {
        match self {
            NsKind::ShcSigner => "shc_signer",
            NsKind::Connector => "connector",
            NsKind::FhirBase => "fhir_base",
            NsKind::CcdaRoot => "ccda_root",
        }
    }

    pub fn parse(s: &str) -> Option<NsKind> {
        [NsKind::ShcSigner, NsKind::Connector, NsKind::FhirBase, NsKind::CcdaRoot]
            .into_iter()
            .find(|k| k.as_str() == s)
    }
}

/// A source of support: one resource across the files and versions of a stream, or a standalone
/// observation and its copies (they share a `standalone_id`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Support {
    Stream {
        kind: NsKind,
        ns: String,
        patient: String,
        resource: String,
    },
    Standalone(Uuid),
}

impl Support {
    /// The `chosen` column of a `choose` operation.
    pub fn to_json(&self) -> Value {
        match self {
            Support::Stream {
                kind,
                ns,
                patient,
                resource,
            } => json!({"stream": [kind.as_str(), ns, patient, resource]}),
            Support::Standalone(id) => json!({"standalone": id}),
        }
    }

    pub fn from_json(value: &Value) -> Option<Support> {
        if let Some(parts) = value.get("stream").and_then(Value::as_array) {
            let s = |i: usize| parts.get(i).and_then(Value::as_str).map(str::to_string);
            return (parts.len() == 4).then_some(()).and_then(|()| {
                Some(Support::Stream {
                    kind: NsKind::parse(&s(0)?)?,
                    ns: s(1)?,
                    patient: s(2)?,
                    resource: s(3)?,
                })
            });
        }
        value
            .get("standalone")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
            .map(Support::Standalone)
    }

    /// The support of an observation row: its stream when all four parts are set, otherwise its
    /// standalone id.
    pub fn of_row(
        kind: Option<&str>,
        ns: Option<&str>,
        patient: Option<&str>,
        resource: Option<&str>,
        standalone: Option<Uuid>,
    ) -> Option<Support> {
        match (kind.and_then(NsKind::parse), ns, patient, resource) {
            (Some(kind), Some(ns), Some(patient), Some(resource)) => Some(Support::Stream {
                kind,
                ns: ns.into(),
                patient: patient.into(),
                resource: resource.into(),
            }),
            _ => standalone.map(Support::Standalone),
        }
    }
}

/// One field of an ancestor that a person can set, clear, release or choose on its own. A date and
/// its precision live in one unit, so they never mix from two sources (section 5.2).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Unit {
    DisplayName,
    SexAtBirth,
    Born,
    BornPlace,
    Death,
    DeathPlace,
    Notes,
    Sensitivity,
    /// Generic restriction without a clinical sensitivity category; carries `sensitive = true`
    /// without altering any displayed fact unit.
    Restricted,
    /// `system|code` for a coded condition, `text:<normalised text>` otherwise.
    Condition(String),
}

pub const SCALAR_UNITS: [Unit; 8] = [
    Unit::DisplayName,
    Unit::SexAtBirth,
    Unit::Born,
    Unit::BornPlace,
    Unit::Death,
    Unit::DeathPlace,
    Unit::Notes,
    Unit::Sensitivity,
];

impl fmt::Display for Unit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Unit::DisplayName => "display_name",
            Unit::SexAtBirth => "sex_at_birth",
            Unit::Born => "born",
            Unit::BornPlace => "born_place",
            Unit::Death => "death",
            Unit::DeathPlace => "death_place",
            Unit::Notes => "notes",
            Unit::Sensitivity => "sensitivity",
            Unit::Restricted => "restricted",
            Unit::Condition(slot) => return write!(f, "condition:{slot}"),
        };
        f.write_str(s)
    }
}

impl FromStr for Unit {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Unit, String> {
        if s == "restricted" {
            return Ok(Unit::Restricted);
        }
        if let Some(slot) = s.strip_prefix("condition:")
            && !slot.is_empty()
        {
            return Ok(Unit::Condition(slot.to_string()));
        }
        SCALAR_UNITS
            .into_iter()
            .find(|u| u.to_string() == s)
            .ok_or_else(|| format!("unknown unit {s:?}"))
    }
}

impl Serialize for Unit {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Unit {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Unit, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// The facts of an ancestor, one value per unit. A unit that is absent says nothing.
pub type Facts = BTreeMap<Unit, Value>;

/// The slot of a condition: its code system and code when it has a code, its normalised text
/// otherwise, its kind when it has neither. Each part is escaped (`\` `|` `#` take a leading `\`), so
/// the `|` between system and code and the `#n` that [`units_of`] appends to a second condition of
/// one slot are the only bare separators: two different tuples never share a slot, and a slot never
/// equals another slot plus a suffix. Migration 1394's `oh_condition_slot` computes the same string.
pub fn condition_slot(c: &FamilyCondition) -> String {
    match (c.code_system.as_deref(), c.code.as_deref()) {
        (Some(system), Some(code)) if !system.is_empty() && !code.is_empty() => {
            format!("{}|{}", slot_part(system), slot_part(code))
        }
        _ => match c.text.as_deref().map(normal_text) {
            Some(text) if !text.is_empty() => format!("text:{}", slot_part(&text)),
            _ => format!("kind:{}", slot_part(&c.kind)),
        },
    }
}

/// One escaped part of a slot.
fn slot_part(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '|' | '#') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Text as a slot compares it: ASCII letters lowercased, runs of Unicode white space made one space,
/// none at either end. Both rules are exact in SQL too (`oh_condition_slot`), so an imported and a
/// backfilled condition with one text share a slot.
fn normal_text(text: &str) -> String {
    text.split(char::is_whitespace)
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The units of one relative's fields, in the order a person entered them. Two conditions of one
/// relative that fall in one slot (two cancers coded with the catalog's one code) keep both: the
/// later ones get `#2`, `#3`. A slot escapes each `#` of its parts ([`condition_slot`]), so the
/// suffix is the only bare `#` in a unit name.
pub fn units_of(m: &MemberIn) -> Vec<(Unit, Value)> {
    let mut f = Vec::new();
    let text = |v: &Option<String>| v.as_ref().map(|s| json!(s));
    if let Some(v) = text(&m.display_name) {
        f.push((Unit::DisplayName, v));
    }
    if let Some(v) = text(&m.sex_at_birth) {
        f.push((Unit::SexAtBirth, v));
    }
    let born_date = m.born_date.clone().or_else(|| m.born_year.map(|y| format!("{y:04}")));
    if let Some(date) = born_date {
        let precision = m.born_precision.or_else(|| super::date_precision(&date));
        let mut born = Map::new();
        born.insert("date".into(), json!(date));
        if let Some(p) = precision {
            born.insert("precision".into(), json!(p));
        }
        if let Some(year) = m.born_year.or_else(|| date.get(..4).and_then(|y| y.parse().ok())) {
            born.insert("year".into(), json!(year));
        }
        f.push((Unit::Born, Value::Object(born)));
    }
    if let Some(v) = text(&m.born_place) {
        f.push((Unit::BornPlace, v));
    }
    if m.death_date.is_some() || m.death_age.is_some() {
        let mut death = Map::new();
        if let Some(date) = &m.death_date {
            death.insert("date".into(), json!(date));
            if let Some(p) = m.death_precision.or_else(|| super::date_precision(date)) {
                death.insert("precision".into(), json!(p));
            }
        }
        if let Some(age) = m.death_age {
            death.insert("age".into(), json!(age));
        }
        f.push((Unit::Death, Value::Object(death)));
    }
    if let Some(v) = text(&m.death_place) {
        f.push((Unit::DeathPlace, v));
    }
    if let Some(v) = text(&m.notes) {
        f.push((Unit::Notes, v));
    }
    // gate: labels, the units a version states, not a read
    if !m.sensitivity.is_empty() {
        let tags: BTreeSet<&String> = m.sensitivity.iter().collect();
        f.push((Unit::Sensitivity, json!(tags)));
    }
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for c in &m.conditions {
        let base = condition_slot(c);
        let n = seen.entry(base.clone()).or_default();
        *n += 1;
        let slot = if *n == 1 { base } else { format!("{base}#{n}") };
        f.push((Unit::Condition(slot), serde_json::to_value(c).unwrap_or(Value::Null)));
    }
    f
}

/// [`units_of`] as a map.
pub fn facts_of(m: &MemberIn) -> Facts {
    units_of(m).into_iter().collect()
}

/// `facts` as stored in JSONB: an object of unit to value.
pub fn facts_to_json(facts: &Facts) -> Value {
    Value::Object(facts.iter().map(|(u, v)| (u.to_string(), v.clone())).collect())
}

pub fn facts_from_json(value: &Value) -> Facts {
    value
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| k.parse::<Unit>().ok().map(|u| (u, v.clone())))
                .collect()
        })
        .unwrap_or_default()
}

fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

fn precision_of(v: Option<&Value>) -> Option<DatePrecision> {
    v.and_then(|p| serde_json::from_value(p.clone()).ok())
}

fn int_of(v: Option<&Value>) -> Option<i32> {
    v.and_then(Value::as_i64).and_then(|n| i32::try_from(n).ok())
}

/// Fill a shared relative's fields from resolved facts. `order` lists the condition units in the
/// order they show.
pub fn apply_facts(member: &mut Member, facts: &Facts, order: &[Unit]) {
    member.display_name = str_of(facts.get(&Unit::DisplayName));
    member.sex_at_birth = str_of(facts.get(&Unit::SexAtBirth));
    let born = facts.get(&Unit::Born);
    member.born_date = str_of(born.and_then(|b| b.get("date")));
    member.born_precision = precision_of(born.and_then(|b| b.get("precision")));
    member.born_year = int_of(born.and_then(|b| b.get("year")));
    let death = facts.get(&Unit::Death);
    member.death_date = str_of(death.and_then(|d| d.get("date")));
    member.death_precision = precision_of(death.and_then(|d| d.get("precision")));
    member.death_age = int_of(death.and_then(|d| d.get("age")));
    member.born_place = str_of(facts.get(&Unit::BornPlace));
    member.death_place = str_of(facts.get(&Unit::DeathPlace));
    member.notes = str_of(facts.get(&Unit::Notes));
    member.sensitivity = facts
        .get(&Unit::Sensitivity)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    member.conditions = sqlx::types::Json(
        order
            .iter()
            .filter_map(|u| facts.get(u))
            .filter_map(|v| serde_json::from_value(v.clone()).ok())
            .collect(),
    );
    member.deceased = true;
}

/// The fields of resolved facts as a new version would carry them, for a correction to compare.
pub fn member_in_of(profile_id: Uuid, relationship: &str, facts: &Facts, order: &[Unit]) -> MemberIn {
    let mut m = Member::shell(profile_id, relationship);
    apply_facts(&mut m, facts, order);
    let mut out = MemberIn::new(profile_id, relationship);
    out.display_name = m.display_name;
    out.sex_at_birth = m.sex_at_birth;
    out.born_year = m.born_year;
    out.deceased = true;
    out.death_age = m.death_age;
    out.conditions = m.conditions.0;
    out.sensitivity = m.sensitivity;
    out.born_date = m.born_date;
    out.born_precision = m.born_precision;
    out.born_place = m.born_place;
    out.death_date = m.death_date;
    out.death_precision = m.death_precision;
    out.death_place = m.death_place;
    out.notes = m.notes;
    out
}

/// A publication the eligibility view admits, as the resolver needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct EligiblePublication {
    pub id: Uuid,
    pub support: Support,
    /// The first acceptance rank of this version in the household.
    pub version_rank: i64,
    pub document_sensitive: bool,
    pub facts: Facts,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Set(Value),
    Clear,
    Release,
    Choose(Support),
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::Set(_) => "set",
            Op::Clear => "clear",
            Op::Release => "release",
            Op::Choose(_) => "choose",
        }
    }

    pub fn from_row(op: &str, value: Option<Value>, chosen: Option<&Value>) -> Option<Op> {
        Some(match op {
            "set" => Op::Set(value?),
            "clear" => Op::Clear,
            "release" => Op::Release,
            "choose" => Op::Choose(Support::from_json(chosen?)?),
            _ => return None,
        })
    }
}

/// One row of `family_authored_change`, as the resolver needs it. `sensitive` marks a value a
/// person kept or picked from sensitive support ([`authored_sensitive`]): the ancestor stays
/// sensitive while the row exists, as an authored sensitivity tag keeps it (#305 review round 2,
/// finding 3).
#[derive(Debug, Clone, PartialEq)]
pub struct AuthoredChange {
    pub seq: i64,
    pub unit: Unit,
    pub op: Op,
    pub sensitive: bool,
}

/// Whether `op` on `unit` carries a value only sensitive support holds, or held when a person kept
/// it: a `set` of a value an eligible publication of a sensitive file (or with sensitivity tags)
/// states for the unit, or that an earlier sensitive authored change set. Such a value keeps the
/// ancestor sensitive after that file leaves, so a review that keeps or pins a protected value never
/// makes it public (#305 review round 2, finding 3).
pub fn authored_sensitive(inputs: &Inputs, unit: &Unit, op: &Op) -> bool {
    let Op::Set(value) = op else {
        return false;
    };
    let protected = |p: &EligiblePublication| {
        p.document_sensitive
            || p.facts
                .get(&Unit::Sensitivity)
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
    };
    inputs
        .publications
        .iter()
        .any(|p| protected(p) && p.facts.get(unit) == Some(value))
        || inputs
            .authored
            .iter()
            .any(|a| a.sensitive && a.unit == *unit && a.op == *op)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inputs {
    pub publications: Vec<EligiblePublication>,
    pub authored: Vec<AuthoredChange>,
}

/// Where the value of one unit comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    Authored { seq: i64 },
    Sources(Vec<Uuid>),
}

/// One distinct value of a disputed unit and the supports that give it.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub value: Value,
    pub supports: Vec<Support>,
    pub publications: Vec<Uuid>,
    /// The lowest first-acceptance rank among its supports.
    pub rank: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub unit: Unit,
    /// The values of this unit to choose between; never another unit's.
    pub values: Vec<Candidate>,
    /// The other unit's value that withholds this one (a death before the kept birth), shown as the
    /// reason and never offered as a choice (#305 review round 4).
    pub withheld_by: Option<(Unit, Value)>,
}

/// A file value that validation dropped.
#[derive(Debug, Clone, PartialEq)]
pub struct Withheld {
    pub unit: Unit,
    pub value: Value,
    pub publications: Vec<Uuid>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub facts: Facts,
    pub provenance: BTreeMap<Unit, Provenance>,
    pub conflicts: Vec<Conflict>,
    pub withheld: Vec<Withheld>,
    pub sensitive: bool,
    /// The condition units in the order they show.
    pub condition_order: Vec<Unit>,
    pub digest: [u8; 32],
}

impl Resolved {
    /// The digest as the version token a client sends back with a correction.
    pub fn token(&self) -> Uuid {
        let mut b = [0u8; 16];
        b.copy_from_slice(&self.digest[..16]);
        Uuid::from_bytes(b)
    }

    /// The value candidates of `unit` a reviewer would compare, by support.
    pub fn conflict(&self, unit: &Unit) -> Option<&Conflict> {
        self.conflicts.iter().find(|c| &c.unit == unit)
    }
}

/// A test-only switch (`OWNHEALTH_MUTANT`) that swaps in a broken part, so the model tests can
/// prove they fail (design section 10.6). Builds without the `testing` feature never read it.
#[cfg(feature = "testing")]
pub fn mutant(name: &str) -> bool {
    std::env::var("OWNHEALTH_MUTANT").is_ok_and(|m| m == name)
}

#[cfg(not(feature = "testing"))]
pub fn mutant(_name: &str) -> bool {
    false
}

/// A canonical JSON encoding (sorted keys), so equal values hash and order alike.
pub fn canonical(value: &Value) -> String {
    match value {
        Value::Object(m) => {
            let sorted: BTreeMap<&String, String> = m.iter().map(|(k, v)| (k, canonical(v))).collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| format!("{}:{v}", Value::String(k.clone())))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

/// The input digest: sha256 over the sorted (publication id, document sensitive) pairs and the
/// highest authored seq. It changes whenever an input that can change the output does.
pub fn digest(inputs: &Inputs) -> [u8; 32] {
    let mut pubs: Vec<(Uuid, bool)> = inputs
        .publications
        .iter()
        .map(|p| (p.id, p.document_sensitive))
        .collect();
    pubs.sort();
    pubs.dedup();
    let mut h = Sha256::new();
    h.update(b"ownhealth family digest v1");
    for (id, sensitive) in pubs {
        h.update(id.as_bytes());
        h.update([u8::from(sensitive)]);
    }
    let seq = inputs.authored.iter().map(|a| a.seq).max().unwrap_or(0);
    h.update(seq.to_be_bytes());
    h.finalize().into()
}

/// One support's current version: its rank and the publications that cite it.
struct Chosen<'a> {
    rank: i64,
    facts: &'a Facts,
    publications: Vec<Uuid>,
}

fn chosen_versions(publications: &[EligiblePublication]) -> BTreeMap<&Support, Chosen<'_>> {
    let mut out: BTreeMap<&Support, Chosen<'_>> = BTreeMap::new();
    let mut sorted: Vec<&EligiblePublication> = publications.iter().collect();
    sorted.sort_by_key(|p| p.id);
    for p in sorted {
        match out.get_mut(&p.support) {
            Some(c) if c.rank > p.version_rank => {}
            Some(c) if c.rank == p.version_rank => c.publications.push(p.id),
            _ => {
                out.insert(
                    &p.support,
                    Chosen {
                        rank: p.version_rank,
                        facts: &p.facts,
                        publications: vec![p.id],
                    },
                );
            }
        }
    }
    out
}

/// The distinct values each support's chosen version gives `unit`, merged, lowest rank first.
fn candidates(chosen: &BTreeMap<&Support, Chosen<'_>>, unit: &Unit) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    for (support, c) in chosen {
        let Some(value) = c.facts.get(unit) else {
            continue;
        };
        match out.iter_mut().find(|x| &x.value == value) {
            Some(x) => {
                x.supports.push((*support).clone());
                x.publications.extend(&c.publications);
                x.rank = x.rank.min(c.rank);
            }
            None => out.push(Candidate {
                value: value.clone(),
                supports: vec![(*support).clone()],
                publications: c.publications.clone(),
                rank: c.rank,
            }),
        }
    }
    for c in &mut out {
        c.supports.sort();
        c.publications.sort();
    }
    out.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| canonical(&a.value).cmp(&canonical(&b.value)))
    });
    out
}

/// How a unit was decided, before validation.
#[derive(Clone)]
enum Decided {
    Authored(i64, Option<Value>),
    File(Candidate),
    Empty,
}

pub fn resolve(inputs: &Inputs) -> Resolved {
    let chosen = chosen_versions(&inputs.publications);
    let mut authored: Vec<&AuthoredChange> = inputs.authored.iter().collect();
    authored.sort_by_key(|a| a.seq);
    // The latest operation of each unit; M3 lets file values win over it.
    let mut latest: BTreeMap<&Unit, &AuthoredChange> = BTreeMap::new();
    let mut first_set: BTreeMap<&Unit, i64> = BTreeMap::new();
    for a in &authored {
        latest.insert(&a.unit, a);
        if matches!(a.op, Op::Set(_)) {
            first_set.entry(&a.unit).or_insert(a.seq);
        }
    }
    let mut units: BTreeSet<Unit> = latest.keys().map(|u| (*u).clone()).collect();
    for c in chosen.values() {
        units.extend(c.facts.keys().cloned());
    }
    units.remove(&Unit::Sensitivity);
    units.remove(&Unit::Restricted);

    let mut decided: BTreeMap<Unit, Decided> = BTreeMap::new();
    let mut conflicts = Vec::new();
    for unit in &units {
        let cands = candidates(&chosen, unit);
        let by_default = |conflicts: &mut Vec<Conflict>| match cands.len() {
            0 => Decided::Empty,
            1 => Decided::File(cands[0].clone()),
            _ => {
                conflicts.push(Conflict {
                    unit: unit.clone(),
                    values: cands.clone(),
                    withheld_by: None,
                });
                Decided::File(cands[0].clone())
            }
        };
        let d = match latest.get(unit).map(|a| (a.seq, &a.op)) {
            Some(_) if mutant("M3") && !cands.is_empty() => by_default(&mut conflicts),
            Some((seq, Op::Set(v))) => Decided::Authored(seq, Some(v.clone())),
            Some((seq, Op::Clear)) => Decided::Authored(seq, None),
            Some((_, Op::Choose(support))) => match cands.iter().find(|c| c.supports.contains(support)) {
                Some(c) => Decided::File(c.clone()),
                None => by_default(&mut conflicts),
            },
            Some((_, Op::Release)) | None => by_default(&mut conflicts),
        };
        decided.insert(unit.clone(), d);
    }

    // Validation: dates against their precision, death on or after birth, the age at death.
    let mut withheld = Vec::new();
    for unit in [Unit::Born, Unit::Death] {
        if let Some(Decided::File(c)) = decided.get(&unit)
            && !date_unit_valid(&unit, &c.value)
        {
            withheld.push(Withheld {
                unit: unit.clone(),
                value: c.value.clone(),
                publications: c.publications.clone(),
            });
            decided.insert(unit, Decided::Empty);
        }
    }
    let value_of = |d: Option<&Decided>| match d {
        Some(Decided::Authored(_, Some(v))) => Some(v.clone()),
        Some(Decided::File(c)) => Some(c.value.clone()),
        _ => None,
    };
    if let (Some(born), Some(death)) = (value_of(decided.get(&Unit::Born)), value_of(decided.get(&Unit::Death)))
        && !dates_agree(&born, &death)
    {
        let drop = match (decided.get(&Unit::Born), decided.get(&Unit::Death)) {
            (Some(Decided::Authored(..)), Some(Decided::File(_))) => Some(Unit::Death),
            (Some(Decided::File(_)), Some(Decided::Authored(..))) => Some(Unit::Born),
            (Some(Decided::File(b)), Some(Decided::File(d))) => {
                let higher = if b.rank > d.rank { Unit::Born } else { Unit::Death };
                if let Some(Decided::File(c)) = decided.get(&higher) {
                    let kept = if higher == Unit::Born { d } else { b };
                    let mut own = candidates(&chosen, &higher);
                    if !own.contains(c) {
                        own.insert(0, c.clone());
                    }
                    let other = if higher == Unit::Born { Unit::Death } else { Unit::Born };
                    conflicts.retain(|x| x.unit != higher);
                    conflicts.push(Conflict {
                        unit: higher.clone(),
                        values: own,
                        withheld_by: Some((other, kept.value.clone())),
                    });
                }
                Some(higher)
            }
            _ => None,
        };
        if let Some(unit) = drop
            && let Some(Decided::File(c)) = decided.get(&unit)
        {
            withheld.push(Withheld {
                unit: unit.clone(),
                value: c.value.clone(),
                publications: c.publications.clone(),
            });
            decided.insert(unit, Decided::Empty);
        }
    }

    let mut facts = Facts::new();
    let mut provenance = BTreeMap::new();
    for (unit, d) in &decided {
        match d {
            Decided::Authored(seq, value) => {
                if let Some(v) = value {
                    facts.insert(unit.clone(), v.clone());
                }
                provenance.insert(unit.clone(), Provenance::Authored { seq: *seq });
            }
            Decided::File(c) => {
                facts.insert(unit.clone(), c.value.clone());
                provenance.insert(unit.clone(), Provenance::Sources(c.publications.clone()));
            }
            Decided::Empty => {}
        }
    }

    // Sensitivity only ever grows: every eligible publication and every authored tag counts.
    let mut tags: BTreeSet<String> = BTreeSet::new();
    let mut tag_sources: BTreeSet<Uuid> = BTreeSet::new();
    let mut sensitive = false;
    for p in &inputs.publications {
        let own: Vec<&str> = p
            .facts
            .get(&Unit::Sensitivity)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !own.is_empty() {
            tag_sources.insert(p.id);
        }
        sensitive |= p.document_sensitive || !own.is_empty();
        tags.extend(own.into_iter().map(str::to_string));
    }
    // a value a person kept from sensitive support keeps the ancestor sensitive (finding 3)
    sensitive |= authored.iter().any(|a| a.sensitive);
    let mut tag_seq = None;
    for a in &authored {
        if a.unit == Unit::Sensitivity
            && let Op::Set(v) = &a.op
        {
            sensitive = true;
            tag_seq = Some(a.seq);
            tags.extend(
                v.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string),
            );
        }
    }
    if !tags.is_empty() {
        facts.insert(Unit::Sensitivity, json!(tags));
        provenance.insert(
            Unit::Sensitivity,
            match tag_seq {
                Some(seq) => Provenance::Authored { seq },
                None => Provenance::Sources(tag_sources.into_iter().collect()),
            },
        );
    }

    // Conditions show in the order people entered them, then the files' in rank order.
    let mut order: Vec<(u8, i64, String, Unit)> = Vec::new();
    for unit in facts.keys().filter(|u| matches!(u, Unit::Condition(_))) {
        let key = match (first_set.get(unit), decided.get(unit)) {
            (Some(seq), _) => (0, *seq),
            (None, Some(Decided::File(c))) => (1, c.rank),
            _ => (2, 0),
        };
        order.push((key.0, key.1, unit.to_string(), unit.clone()));
    }
    order.sort();
    conflicts.sort_by(|a, b| a.unit.cmp(&b.unit));
    withheld.sort_by(|a, b| a.unit.cmp(&b.unit));
    Resolved {
        facts,
        provenance,
        conflicts,
        withheld,
        sensitive,
        condition_order: order.into_iter().map(|(_, _, _, u)| u).collect(),
        digest: digest(inputs),
    }
}

/// A born or death value is well formed: its date matches its precision and its year, its age is
/// in range.
fn date_unit_valid(unit: &Unit, value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if let Some(date) = obj.get("date") {
        let Some((precision, first, _)) = date.as_str().and_then(date_bounds) else {
            return false;
        };
        if obj
            .get("precision")
            .is_some_and(|p| precision_of(Some(p)) != Some(precision))
        {
            return false;
        }
        if obj
            .get("year")
            .is_some_and(|y| y.as_i64() != Some(i64::from(chrono::Datelike::year(&first))))
        {
            return false;
        }
    } else if *unit == Unit::Born {
        return false;
    }
    match obj.get("age") {
        None => true,
        Some(a) => a.as_i64().is_some_and(|a| (0..=130).contains(&a)),
    }
}

/// Death on or after birth, and an age at death that both dates allow.
fn dates_agree(born: &Value, death: &Value) -> bool {
    let Some((_, first_birth, last_birth)) = born.get("date").and_then(Value::as_str).and_then(date_bounds) else {
        return true;
    };
    let Some((_, first_death, last_death)) = death.get("date").and_then(Value::as_str).and_then(date_bounds) else {
        return true;
    };
    let Some(max) = last_death.years_since(first_birth) else {
        return false;
    };
    let min = first_death.years_since(last_birth).unwrap_or(0);
    death
        .get("age")
        .and_then(Value::as_i64)
        .is_none_or(|a| u32::try_from(a).is_ok_and(|a| (min..=max).contains(&a)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(resource: &str) -> Support {
        Support::Stream {
            kind: NsKind::ShcSigner,
            ns: "https://issuer.labnorte.example".into(),
            patient: "urn:x|1".into(),
            resource: format!("FamilyMemberHistory/{resource}"),
        }
    }

    fn publication(n: u128, support: Support, rank: i64, facts: Facts) -> EligiblePublication {
        EligiblePublication {
            id: Uuid::from_u128(n),
            support,
            version_rank: rank,
            document_sensitive: false,
            facts,
        }
    }

    fn name(n: &str) -> Facts {
        Facts::from([(Unit::DisplayName, json!(n))])
    }

    fn born(date: &str) -> Value {
        json!({"date": date, "precision": super::super::date_precision(date), "year": date[..4].parse::<i32>().unwrap_or(0)})
    }

    #[test]
    fn units_round_trip_through_their_names() {
        for u in SCALAR_UNITS
            .into_iter()
            .chain([Unit::Condition("snomed|363346000".into())])
        {
            assert_eq!(u.to_string().parse::<Unit>(), Ok(u.clone()));
        }
        assert!("condition:".parse::<Unit>().is_err());
        assert!("deceased".parse::<Unit>().is_err());
    }

    #[test]
    fn supports_round_trip_through_the_chosen_column() {
        for s in [stream("1"), Support::Standalone(Uuid::from_u128(7))] {
            assert_eq!(Support::from_json(&s.to_json()), Some(s.clone()));
        }
    }

    #[test]
    fn the_highest_rank_of_a_stream_wins_and_equal_copies_cite_both() {
        let s = stream("1");
        let r = resolve(&Inputs {
            publications: vec![
                publication(1, s.clone(), 1, name("Rosa")),
                publication(2, s.clone(), 2, name("Rosa Vidal")),
                publication(3, s.clone(), 2, name("Rosa Vidal")),
            ],
            authored: vec![],
        });
        assert_eq!(r.facts.get(&Unit::DisplayName), Some(&json!("Rosa Vidal")));
        assert_eq!(
            r.provenance.get(&Unit::DisplayName),
            Some(&Provenance::Sources(vec![Uuid::from_u128(2), Uuid::from_u128(3)]))
        );
        assert!(r.conflicts.is_empty());
    }

    #[test]
    fn two_supports_that_disagree_show_the_earliest_accepted_with_a_conflict() {
        let r = resolve(&Inputs {
            publications: vec![
                publication(1, stream("1"), 5, name("Rosa")),
                publication(2, stream("2"), 3, name("Rosa V.")),
            ],
            authored: vec![],
        });
        assert_eq!(r.facts.get(&Unit::DisplayName), Some(&json!("Rosa V.")));
        assert_eq!(r.conflicts.len(), 1);
        assert_eq!(r.conflicts[0].values.len(), 2);
    }

    #[test]
    fn an_authored_value_wins_until_released_and_a_choice_follows_its_support() {
        let pubs = vec![
            publication(1, stream("1"), 1, name("Rosa")),
            publication(2, stream("2"), 2, name("Rosa V.")),
        ];
        let set = AuthoredChange {
            seq: 1,
            unit: Unit::DisplayName,
            op: Op::Set(json!("Rosa Vidal")),
            sensitive: false,
        };
        let r = resolve(&Inputs {
            publications: pubs.clone(),
            authored: vec![set.clone()],
        });
        assert_eq!(r.facts.get(&Unit::DisplayName), Some(&json!("Rosa Vidal")));
        assert!(r.conflicts.is_empty());
        let choose = AuthoredChange {
            seq: 2,
            unit: Unit::DisplayName,
            op: Op::Choose(stream("2")),
            sensitive: false,
        };
        let r = resolve(&Inputs {
            publications: pubs.clone(),
            authored: vec![choose.clone(), set.clone()],
        });
        assert_eq!(r.facts.get(&Unit::DisplayName), Some(&json!("Rosa V.")));
        // the chosen support disappears: default selection resumes
        let r = resolve(&Inputs {
            publications: vec![pubs[0].clone()],
            authored: vec![set.clone(), choose],
        });
        assert_eq!(r.facts.get(&Unit::DisplayName), Some(&json!("Rosa")));
        let clear = AuthoredChange {
            seq: 3,
            unit: Unit::DisplayName,
            op: Op::Clear,
            sensitive: false,
        };
        let r = resolve(&Inputs {
            publications: pubs.clone(),
            authored: vec![set.clone(), clear],
        });
        assert_eq!(r.facts.get(&Unit::DisplayName), None);
        assert_eq!(
            r.provenance.get(&Unit::DisplayName),
            Some(&Provenance::Authored { seq: 3 })
        );
        let release = AuthoredChange {
            seq: 4,
            unit: Unit::DisplayName,
            op: Op::Release,
            sensitive: false,
        };
        let r = resolve(&Inputs {
            publications: pubs,
            authored: vec![set, release],
        });
        assert_eq!(r.facts.get(&Unit::DisplayName), Some(&json!("Rosa")));
    }

    #[test]
    fn a_file_date_that_contradicts_an_authored_date_is_withheld() {
        let r = resolve(&Inputs {
            publications: vec![publication(
                1,
                stream("1"),
                1,
                Facts::from([(Unit::Death, json!({"date": "1900", "precision": "year"}))]),
            )],
            authored: vec![AuthoredChange {
                seq: 1,
                unit: Unit::Born,
                op: Op::Set(born("1931")),
                sensitive: false,
            }],
        });
        assert_eq!(r.facts.get(&Unit::Born), Some(&born("1931")));
        assert_eq!(r.facts.get(&Unit::Death), None);
        assert_eq!(r.withheld.len(), 1);
        assert_eq!(r.withheld[0].unit, Unit::Death);
    }

    #[test]
    fn two_file_dates_that_contradict_keep_the_lower_rank() {
        let r = resolve(&Inputs {
            publications: vec![
                publication(1, stream("1"), 2, Facts::from([(Unit::Born, born("1931"))])),
                publication(
                    2,
                    stream("2"),
                    1,
                    Facts::from([(Unit::Death, json!({"date": "1900", "precision": "year"}))]),
                ),
            ],
            authored: vec![],
        });
        assert_eq!(r.facts.get(&Unit::Born), None);
        assert!(r.facts.contains_key(&Unit::Death));
        assert_eq!(r.conflicts.len(), 1);
        assert_eq!(r.conflicts[0].unit, Unit::Born);
        // only birth values are on offer for the birth; the death that withholds it is the reason
        // (#305 review round 4)
        let offered: Vec<&Value> = r.conflicts[0].values.iter().map(|c| &c.value).collect();
        assert_eq!(offered, [&born("1931")]);
        assert_eq!(
            r.conflicts[0].withheld_by,
            Some((Unit::Death, json!({"date": "1900", "precision": "year"})))
        );
    }

    #[test]
    fn sensitivity_counts_every_eligible_publication_and_document() {
        let mut tagged = name("Rosa");
        tagged.insert(Unit::Sensitivity, json!(["mental_health"]));
        let r = resolve(&Inputs {
            publications: vec![
                publication(1, stream("1"), 1, tagged),
                publication(2, stream("1"), 2, name("Rosa Vidal")),
            ],
            authored: vec![],
        });
        assert!(r.sensitive);
        assert_eq!(r.facts.get(&Unit::Sensitivity), Some(&json!(["mental_health"])));
        let mut doc = publication(3, stream("3"), 1, name("Rosa"));
        doc.document_sensitive = true;
        let r = resolve(&Inputs {
            publications: vec![doc],
            authored: vec![],
        });
        assert!(r.sensitive);
        assert_eq!(r.facts.get(&Unit::Sensitivity), None);
    }

    #[test]
    fn the_output_does_not_depend_on_input_order() {
        let pubs = vec![
            publication(1, stream("1"), 2, name("A")),
            publication(2, stream("2"), 1, name("B")),
            publication(3, Support::Standalone(Uuid::from_u128(9)), 3, name("C")),
        ];
        let authored = vec![
            AuthoredChange {
                seq: 2,
                unit: Unit::Notes,
                op: Op::Set(json!("n")),
                sensitive: false,
            },
            AuthoredChange {
                seq: 1,
                unit: Unit::Notes,
                op: Op::Set(json!("m")),
                sensitive: false,
            },
        ];
        let a = resolve(&Inputs {
            publications: pubs.clone(),
            authored: authored.clone(),
        });
        let mut rp = pubs;
        rp.reverse();
        let mut ra = authored;
        ra.reverse();
        let b = resolve(&Inputs {
            publications: rp,
            authored: ra,
        });
        assert_eq!(a, b);
        assert_eq!(a.facts.get(&Unit::Notes), Some(&json!("n")));
    }

    #[test]
    fn two_conditions_in_one_slot_keep_both() {
        let mut m = MemberIn::new(Uuid::nil(), "GRMTH");
        for text in ["breast", "colon"] {
            m.conditions.push(FamilyCondition {
                kind: "cancer".into(),
                text: Some(text.into()),
                code_system: Some("snomed".into()),
                code: Some("363346000".into()),
                ..FamilyCondition::default()
            });
        }
        let f = facts_of(&m);
        assert!(f.contains_key(&Unit::Condition("snomed|363346000".into())));
        assert!(f.contains_key(&Unit::Condition("snomed|363346000#2".into())));
    }

    /// Two conditions coded X and a third whose own code is the literal `X#2` are three units: the
    /// second X's slot never equals the third's (#305 review, finding 12).
    #[test]
    fn a_code_that_ends_in_a_slot_suffix_keeps_its_own_unit() {
        let mut m = MemberIn::new(Uuid::nil(), "GRMTH");
        for (text, code) in [("first", "X"), ("second", "X"), ("third", "X#2")] {
            m.conditions.push(FamilyCondition {
                kind: "cancer".into(),
                text: Some(text.into()),
                code_system: Some("synthetic".into()),
                code: Some(code.into()),
                ..FamilyCondition::default()
            });
        }
        let f = facts_of(&m);
        let conditions: Vec<&Unit> = f.keys().filter(|u| matches!(u, Unit::Condition(_))).collect();
        assert_eq!(conditions.len(), 3, "{conditions:?}");
        let texts: BTreeSet<String> = f
            .values()
            .filter_map(|v| v.get("text").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert_eq!(texts, ["first", "second", "third"].map(String::from).into());
    }
}
