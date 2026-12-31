//! Family history (v0.3 Insight): one versioned row per relative of one profile, stored with its
//! FHIR R4 FamilyMemberHistory (migration 1110).
//!
//! Same lifecycle as records: add, supersede with a new version, retract with a reason. A relative's
//! conditions live inside the version, so a changed condition is a new version. The link to the
//! relative's own profile (`family_member_link`) sits outside the lifecycle trigger and is copied to
//! each new version in the same transaction. Nothing here enters the hashed state body.
//!
//! The vocabulary is shipped data: `data/family/relationships.yaml` (HL7 v3 RoleCode family codes, how
//! the pedigree places them) and `data/family/conditions.yaml` (condition kinds, SNOMED CT codes).
//! Every row carries an https `cite` and both es and en names; the loader refuses anything else.

use std::sync::OnceLock;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::fhir::{UCUM, system_url};
use crate::lifecycle;
use crate::observations::{ACCEPTED_BY, Committed, SENSITIVITY};
use crate::provenance::{SrcIn, SrcRef, ensure_src};

pub mod ancestors;
pub mod gate;
pub mod intake;
pub mod resolve;
pub mod shared;

pub const TABLE: &str = "family_member";
pub const EDGE_TABLE: &str = "family_edge";
pub const EDGE_PARENT_OF: &str = "parent_of";
pub const ROLE_CODE: &str = "http://terminology.hl7.org/CodeSystem/v3-RoleCode";
pub const GENDER: &str = "http://hl7.org/fhir/administrative-gender";
pub const SNOMED: &str = "http://snomed.info/sct";
/// Our exact sensitivity tag, kept in `meta.tag` beside the HL7 label, which is coarser.
pub const SENSITIVITY_TAG: &str = "urn:ownhealth:sensitivity";
/// The code of our generic restriction under [`SENSITIVITY_TAG`]: an exported shared relative that is
/// sensitive through its files with no category label of its own carries it ([`mark_restricted`]).
/// Our importer reads it as a sensitive entry, so the file it comes back in is sensitive and so is the
/// relative it restores; it adds no category (#305 review round 4).
pub const RESTRICTED: &str = "restricted";
const CONFIDENTIALITY: &str = "http://terminology.hl7.org/CodeSystem/v3-Confidentiality";
/// An approximate onset age travels as `onsetString` with this prefix (`~52`): FHIR R4 Age has no
/// "about" comparator.
pub const APPROX: &str = "~";
/// The catalog kind used to restore a condition from an OwnHealth export.
pub const CONDITION_KIND_EXTENSION: &str =
    "https://raw.githubusercontent.com/GeiserX/OwnHealth/main/data/family/fhir-condition-kind.json";
/// Explicit marker on an exported FHIR R4 `Range` representing 0 completed years (< 1 year),
/// distinguishing it from an external inclusive `[0 a, 1 a]` range.
pub const SUB_YEAR_AGE_EXTENSION: &str =
    "https://raw.githubusercontent.com/GeiserX/OwnHealth/main/data/family/fhir-sub-year-age.json";
pub const MAX_CONDITION_DETAIL_CHARS: usize = 200;
pub const MAX_PLACE_CHARS: usize = 200;
pub const MAX_NOTES_CHARS: usize = 2000;
pub const MAX_DOCUMENT_CHANGES: usize = 40;
const BIRTH_PLACE_NOTE: &str = "OwnHealth birth place: ";
const DEATH_PLACE_NOTE: &str = "OwnHealth death place: ";
const BIRTH_PLACE_EXTENSION: &str = "urn:ownhealth:family-member-birth-place";
const DEATH_PLACE_EXTENSION: &str = "urn:ownhealth:family-member-death-place";
const DEATH_AGE_NOTE: &str = "OwnHealth age at death: ";
const DEATH_AGE_EXTENSION: &str = "urn:ownhealth:family-member-death-age";
const CONDITION_SOURCE_NOTE: &str = "OwnHealth source: ";
const MEMBER_NOTE_ESCAPE: &str = "OwnHealth note: ";
const SEXES: [&str; 3] = ["female", "male", "unknown"];
const MAX_CONDITIONS: usize = 40;

const RELATIONSHIPS_YAML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../data/family/relationships.yaml"
));
const CONDITIONS_YAML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../data/family/conditions.yaml"
));

// ------------------------------------------------------------------ catalog ----

/// One relationship row of `relationships.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relationship {
    pub code: String,
    pub en: String,
    pub es: String,
    pub de: String,
    pub fr: String,
    pub ca: String,
    pub it: String,
    pub pt: String,
    pub generation: i32,
    pub side: String,
    pub degree: i32,
    pub sex: Option<String>,
    pub slot: i32,
    pub union: Option<String>,
    pub child_of: Option<String>,
    pub cite: String,
}

/// One condition kind of `conditions.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionKind {
    pub kind: String,
    pub en: String,
    pub es: String,
    pub de: String,
    pub fr: String,
    pub ca: String,
    pub it: String,
    pub pt: String,
    pub short_en: String,
    pub short_es: String,
    pub short_de: String,
    pub short_fr: String,
    pub short_ca: String,
    pub short_it: String,
    pub short_pt: String,
    pub group: String,
    pub code: Option<String>,
    pub cite: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct File<T> {
    version: String,
    rows: Vec<T>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Catalog {
    /// `relationships.yaml 0.1.0, conditions.yaml 0.1.0`
    pub version: String,
    pub relationships: Vec<Relationship>,
    pub conditions: Vec<ConditionKind>,
}

/// `(code, text)` rows for `langs::pick`: es and en, then the other languages the catalog carries.
fn rows<'a>(
    es_en: [(&'static str, &'a String); 2],
    more: &[(&'static str, &'a String)],
) -> Vec<(&'static str, &'a str)> {
    es_en.iter().chain(more).map(|(l, t)| (*l, t.as_str())).collect()
}

impl Relationship {
    /// The name in each language the catalog carries, for `langs::pick`.
    pub fn names(&self) -> Vec<(&'static str, &str)> {
        let es_en = [("es", &self.es), ("en", &self.en)];
        rows(
            es_en,
            &[
                ("de", &self.de),
                ("fr", &self.fr),
                ("ca", &self.ca),
                ("it", &self.it),
                ("pt", &self.pt),
            ],
        )
    }

    /// The `text` of the FHIR relationship we store: English, whatever language the person reads.
    pub fn fhir_text(&self) -> &str {
        &self.en
    }
}

impl ConditionKind {
    /// The name in each language the catalog carries, for `langs::pick`.
    pub fn names(&self) -> Vec<(&'static str, &str)> {
        let es_en = [("es", &self.es), ("en", &self.en)];
        rows(
            es_en,
            &[
                ("de", &self.de),
                ("fr", &self.fr),
                ("ca", &self.ca),
                ("it", &self.it),
                ("pt", &self.pt),
            ],
        )
    }

    /// The short name (the pedigree's label) in each language, for `langs::pick`.
    pub fn shorts(&self) -> Vec<(&'static str, &str)> {
        let es_en = [("es", &self.short_es), ("en", &self.short_en)];
        rows(
            es_en,
            &[
                ("de", &self.short_de),
                ("fr", &self.short_fr),
                ("ca", &self.short_ca),
                ("it", &self.short_it),
                ("pt", &self.short_pt),
            ],
        )
    }

    /// The `text` of the FHIR condition we store: English, whatever language the person reads.
    pub fn fhir_text(&self) -> &str {
        &self.en
    }
}

impl Catalog {
    /// Every name, short name included, that has no text in one of `langs`: the catalog's fields
    /// are es and en, so a registry language beyond them is named here (`tests/langs.rs`).
    pub fn missing_langs(&self, langs: &[&str]) -> Vec<String> {
        let mut out = Vec::new();
        let mut check = |what: String, texts: &[(&'static str, &str)]| {
            let have: Vec<&str> = texts
                .iter()
                .filter(|(_, t)| !t.trim().is_empty())
                .map(|(c, _)| *c)
                .collect();
            out.extend(
                crate::langs::missing(&have, langs)
                    .into_iter()
                    .map(|l| format!("{what} has no `{l}` text")),
            );
        };
        for r in &self.relationships {
            check(format!("relationship {}", r.code), &r.names());
        }
        for c in &self.conditions {
            check(format!("condition {}", c.kind), &c.names());
            check(format!("condition {} short", c.kind), &c.shorts());
        }
        out
    }

    pub fn relationship(&self, code: &str) -> Option<&Relationship> {
        self.relationships.iter().find(|r| r.code == code)
    }

    pub fn condition(&self, kind: &str) -> Option<&ConditionKind> {
        self.conditions.iter().find(|c| c.kind == kind)
    }

    /// The kind a received SNOMED code stands for.
    pub fn kind_for_code(&self, code: &str) -> Option<&ConditionKind> {
        self.conditions.iter().find(|c| c.code.as_deref() == Some(code))
    }
}

const SIDES: [&str; 4] = ["paternal", "maternal", "own", "partner"];
const GROUPS: [&str; 6] = [
    "cardiovascular",
    "metabolic",
    "cancer",
    "neurological",
    "respiratory",
    "other",
];
/// The couples of the drawing; the proband is in `self` and a child of `parents`.
const UNIONS: [&str; 5] = ["pgp", "mgp", "parents", "self", "inlaws"];

fn named(what: &str, key: &str, names: &[(&str, &str)], cite: &str) -> std::result::Result<(), String> {
    if !cite.starts_with("https://") {
        return Err(format!("{what} {key}: cite must be an https URL"));
    }
    if let Some((lang, _)) = names.iter().find(|(_, t)| t.trim().is_empty()) {
        return Err(format!("{what} {key}: needs a {lang} name"));
    }
    Ok(())
}

/// Parse and check both files. Public so tests can feed broken input.
pub fn load(relationships: &str, conditions: &str) -> std::result::Result<Catalog, String> {
    let rel: File<Relationship> =
        serde_yaml::from_str(relationships).map_err(|e| format!("relationships.yaml: {e}"))?;
    let cond: File<ConditionKind> = serde_yaml::from_str(conditions).map_err(|e| format!("conditions.yaml: {e}"))?;
    let mut seen = std::collections::BTreeSet::new();
    for r in &rel.rows {
        named("relationship", &r.code, &r.names(), &r.cite)?;
        if !seen.insert(r.code.clone()) {
            return Err(format!("relationship {} appears twice", r.code));
        }
        if !SIDES.contains(&r.side.as_str()) {
            return Err(format!("relationship {}: unknown side {}", r.code, r.side));
        }
        if r.sex.as_deref().is_some_and(|s| !SEXES.contains(&s)) {
            return Err(format!("relationship {}: unknown sex", r.code));
        }
        for u in [&r.union, &r.child_of].into_iter().flatten() {
            if !UNIONS.contains(&u.as_str()) {
                return Err(format!("relationship {}: unknown union {u}", r.code));
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut codes = std::collections::BTreeSet::new();
    for c in &cond.rows {
        named("condition", &c.kind, &c.names(), &c.cite)?;
        if let Some((lang, _)) = c.shorts().iter().find(|(_, t)| t.trim().is_empty()) {
            return Err(format!("condition {}: needs a {lang} short name", c.kind));
        }
        if !seen.insert(c.kind.clone()) {
            return Err(format!("condition {} appears twice", c.kind));
        }
        if !GROUPS.contains(&c.group.as_str()) {
            return Err(format!("condition {}: unknown group {}", c.kind, c.group));
        }
        if let Some(code) = &c.code
            && !codes.insert(code.clone())
        {
            return Err(format!("condition code {code} appears twice"));
        }
    }
    if !seen.contains("other") {
        return Err("conditions.yaml needs the kind other".into());
    }
    Ok(Catalog {
        version: format!("relationships.yaml {}, conditions.yaml {}", rel.version, cond.version),
        relationships: rel.rows,
        conditions: cond.rows,
    })
}

/// The shipped catalog, loaded once.
pub fn catalog() -> Result<&'static Catalog> {
    static CATALOG: OnceLock<std::result::Result<Catalog, String>> = OnceLock::new();
    CATALOG
        .get_or_init(|| load(RELATIONSHIPS_YAML, CONDITIONS_YAML))
        .as_ref()
        .map_err(|e| Error::Other(anyhow::anyhow!("family data: {e}")))
}

// ------------------------------------------------------------------- models ----

/// One condition of a relative, as stored in `family_member.conditions`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FamilyCondition {
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
    /// As received (an import), or `snomed` with the catalog code when a person picked the kind.
    #[serde(default)]
    pub code_system: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub onset_age: Option<i32>,
    #[serde(default)]
    pub onset_approx: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contributed_to_death: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_note: Option<String>,
}

/// Precision of a date recorded in ISO 8601 without a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum DatePrecision {
    Year,
    Month,
    Day,
}

/// Read ISO 8601 year, month, and day values without filling gaps in the stored date.
pub fn date_precision(value: &str) -> Option<DatePrecision> {
    date_bounds(value).map(|(precision, _, _)| precision)
}

fn date_bounds(value: &str) -> Option<(DatePrecision, NaiveDate, NaiveDate)> {
    let b = value.as_bytes();
    if !b.iter().enumerate().all(|(i, c)| match i {
        4 | 7 => *c == b'-',
        _ => c.is_ascii_digit(),
    }) {
        return None;
    }
    let year: i32 = value.get(..4)?.parse().ok()?;
    if year == 0 {
        return None;
    }
    match b.len() {
        4 => Some((
            DatePrecision::Year,
            NaiveDate::from_ymd_opt(year, 1, 1)?,
            NaiveDate::from_ymd_opt(year, 12, 31)?,
        )),
        7 => {
            let month: u32 = value[5..].parse().ok()?;
            let first = NaiveDate::from_ymd_opt(year, month, 1)?;
            let last = first.checked_add_months(chrono::Months::new(1))?.pred_opt()?;
            Some((DatePrecision::Month, first, last))
        }
        10 => {
            let day = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
            Some((DatePrecision::Day, day, day))
        }
        _ => None,
    }
}

fn normal_date(
    field: &str,
    date: Option<&str>,
    precision: &mut Option<DatePrecision>,
    today: NaiveDate,
) -> Result<Option<(NaiveDate, NaiveDate)>> {
    let invalid = || {
        Error::Invalid(format!(
            "{field}: expected YYYY, YYYY-MM or YYYY-MM-DD with matching precision"
        ))
    };
    let Some(date) = date else {
        return if precision.is_none() { Ok(None) } else { Err(invalid()) };
    };
    let (actual, first, last) = date_bounds(date).ok_or_else(invalid)?;
    if first > today || precision.is_some_and(|p| p != actual) {
        return Err(invalid());
    }
    *precision = Some(actual);
    Ok(Some((first, last.min(today))))
}

fn trim_text(field: &str, text: &mut Option<String>, limit: usize) -> Result<()> {
    *text = text.take().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if text
        .as_ref()
        .is_some_and(|s| s.chars().count() > limit || s.contains('\0'))
    {
        return Err(Error::Invalid(format!(
            "{field}: invalid text or more than {limit} characters"
        )));
    }
    Ok(())
}

/// A new version of a relative.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberIn {
    pub profile_id: Uuid,
    pub relationship: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub sex_at_birth: Option<String>,
    #[serde(default)]
    pub born_year: Option<i32>,
    #[serde(default)]
    pub deceased: bool,
    #[serde(default)]
    pub death_age: Option<i32>,
    #[serde(default)]
    pub conditions: Vec<FamilyCondition>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub born_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub born_precision: Option<DatePrecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub born_place: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub death_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub death_precision: Option<DatePrecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub death_place: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// The received FamilyMemberHistory (an import); otherwise built from the fields.
    #[serde(default)]
    pub fhir: Option<Value>,
    /// A local relative under our generic restriction ([`RESTRICTED`]): a reader needs read:sensitive,
    /// with no clinical label on it. A relative read from a file carrying the marker has it, and a
    /// correction keeps it (#305 review round 5).
    #[serde(default)]
    pub restricted: bool,
    /// A relative a release before 1.1 held for review, one read from a file whose age at death the
    /// years since its birth rule out, or a correction that keeps every date value of the stored
    /// version ([`MemberIn::normalized_correction`]): it is checked as 1.0.4 checked it, which never
    /// compared an age at death with the years since birth.
    #[serde(skip)]
    pub queued_before_dates: bool,
    /// A relative a release before 1.1 held for review: its condition ages are not weighed against
    /// the relative's age, which that release never did, so the item stays approvable as it came.
    /// Kept apart from `queued_before_dates`, which every correction that keeps the dates also sets.
    #[serde(skip)]
    pub queued_before_onset_limit: bool,
    /// A relative read from an imported file: a condition whose age at onset is above the relative's
    /// age loses that age instead of ruling the relative out, so the dates the file holds stay. The
    /// dropped ages land in `late_onsets` for the importer to flag; the received resource keeps them.
    #[serde(skip)]
    pub drop_late_onsets: bool,
    /// The ages at onset `drop_late_onsets` dropped, each with the relative's age.
    #[serde(skip)]
    pub late_onsets: Vec<(i32, i32)>,
    /// A relative read from an imported file, or a correction of one that kept the file's flag
    /// ([`Member::keeps_stated_deceased`]): its deceased flag is what the file states, as in 1.0.4,
    /// so a condition that contributed to death does not set it.
    #[serde(skip)]
    pub from_file: bool,
}

impl MemberIn {
    /// Whether a reader of this version needs `read:sensitive`: its own labels or the generic
    /// restriction. The same rule as [`Member::is_sensitive`] for a version not stored yet, and the
    /// local branch of `family_member_access.sensitive` in SQL.
    pub fn is_sensitive(&self) -> bool {
        // gate: labels, the one place they join the restriction
        !self.sensitivity.is_empty() || self.restricted
    }

    pub fn new(profile_id: Uuid, relationship: &str) -> MemberIn {
        MemberIn {
            profile_id,
            relationship: relationship.into(),
            display_name: None,
            sex_at_birth: None,
            born_year: None,
            deceased: false,
            death_age: None,
            conditions: Vec::new(),
            sensitivity: Vec::new(),
            born_date: None,
            born_precision: None,
            born_place: None,
            death_date: None,
            death_precision: None,
            death_place: None,
            notes: None,
            fhir: None,
            restricted: false,
            queued_before_dates: false,
            queued_before_onset_limit: false,
            drop_late_onsets: false,
            late_onsets: Vec::new(),
            from_file: false,
        }
    }

    /// The importer's rules this relative was read under ([`MemberIn::queued_before_dates`],
    /// [`MemberIn::queued_before_onset_limit`], [`MemberIn::drop_late_onsets`],
    /// [`MemberIn::from_file`]), which its JSON leaves out. A held relative keeps them beside it, so
    /// its approval checks it as the import did ([`MemberIn::with_file_rules`]).
    pub fn file_rules(&self) -> Value {
        serde_json::json!({
            "queued_before_dates": self.queued_before_dates,
            "queued_before_onset_limit": self.queued_before_onset_limit,
            "drop_late_onsets": self.drop_late_onsets,
            "from_file": self.from_file,
        })
    }

    /// This relative under the importer's rules `rules` kept ([`MemberIn::file_rules`]). Without them
    /// (an item written before they were kept) it is read as a relative from a file
    /// ([`MemberIn::read_from_file`]). The one way a held relative from a file gets its rules back
    /// (#328 review round 15); a relative a person typed never goes through here.
    pub fn with_file_rules(mut self, rules: Option<&Value>) -> MemberIn {
        let Some(rules) = rules.filter(|r| r.is_object()) else {
            return self.read_from_file();
        };
        let flag = |k: &str| rules.get(k).and_then(Value::as_bool).unwrap_or(false);
        self.queued_before_dates = flag("queued_before_dates");
        self.queued_before_onset_limit = flag("queued_before_onset_limit");
        self.drop_late_onsets = flag("drop_late_onsets");
        self.from_file = flag("from_file");
        self
    }

    /// This relative as the importer reads one from a file: its deceased flag as stated, a late
    /// age at onset dropped instead of ruling it out, and an age at death the years since its birth
    /// rule out kept under 1.0.4's checks, as the mapper keeps it. For a relative read back from a
    /// stored observation, which keeps the facts but not the rules.
    pub fn read_from_file(mut self) -> MemberIn {
        self.from_file = true;
        self.drop_late_onsets = true;
        if self.clone().normalized().is_err() {
            let mut kept = self.clone();
            kept.queued_before_dates = true;
            self.queued_before_dates = kept.normalized().is_ok();
        }
        self
    }

    /// Check every field and fill what a person leaves out: a trimmed name (empty is none), the sex
    /// the relationship implies, the catalog code of a picked condition kind.
    pub fn normalized(self) -> Result<MemberIn> {
        self.normalized_with_recorded_death_age(None)
    }

    /// Check a correction of `old`: the stored version as the caller sees it, `None` for a new
    /// relative or for a version the caller may not read. Both REST and MCP corrections use it.
    /// - A correction that keeps every date value of `old` (birth year and date, death date, age at
    ///   death) keeps them as stored, under the checks they were stored with: a relative 1.0.4
    ///   recorded with an age at death the years since birth rule out stays correctable, and keeps
    ///   that age. A correction that changes one of them is checked in full.
    /// - The deceased flag of a version read from a file stays as stated
    ///   ([`Member::keeps_stated_deceased`]). Nothing of a version the caller may not read decides it.
    ///
    /// `recorded` is the stored age at death a patch without one keeps, as in
    /// [`MemberIn::normalized_with_recorded_death_age`].
    pub fn normalized_correction(mut self, old: Option<&Member>, recorded: Option<i32>) -> Result<MemberIn> {
        if let Some(old) = old {
            let born =
                |date: &Option<String>, year: Option<i32>| date.clone().or_else(|| year.map(|y| format!("{y:04}")));
            self.queued_before_dates |= self.born_year.is_none_or(|y| old.born_year == Some(y))
                && born(&self.born_date, self.born_year) == born(&old.born_date, old.born_year)
                && self.death_date == old.death_date
                && self.death_age.or(recorded) == old.death_age;
        }
        self.from_file = old.is_some_and(Member::keeps_stated_deceased);
        self.normalized_with_recorded_death_age(recorded)
    }

    /// A patch without an explicit death age can keep the recorded age when the dates still permit it.
    pub fn normalized_with_recorded_death_age(mut self, recorded: Option<i32>) -> Result<MemberIn> {
        let cat = catalog()?;
        let invalid = |m: String| Err(Error::Invalid(m));
        let Some(rel) = cat.relationship(&self.relationship) else {
            return invalid(format!("relationship: unknown code {:?}", self.relationship));
        };
        self.display_name = self
            .display_name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        if self.display_name.as_ref().is_some_and(|n| n.chars().count() > 80) {
            return invalid("display_name: at most 80 characters".into());
        }
        if self.sex_at_birth.is_none() {
            self.sex_at_birth = rel.sex.clone();
        }
        if let Some(s) = &self.sex_at_birth
            && !SEXES.contains(&s.as_str())
        {
            return invalid(format!("sex_at_birth: unknown value {s:?}"));
        }
        let today = Utc::now().date_naive();
        let year = today.year();
        if self.born_year.is_some_and(|y| !(1..=year).contains(&y)) {
            return invalid(format!("born_year: between 1 and {year}"));
        }
        if self.born_date.is_none() {
            self.born_date = self.born_year.map(|y| format!("{y:04}"));
        }
        let born = normal_date("born_date", self.born_date.as_deref(), &mut self.born_precision, today)?;
        let death = normal_date(
            "death_date",
            self.death_date.as_deref(),
            &mut self.death_precision,
            today,
        )?;
        if let Some((first, _)) = born {
            if self.born_year.is_some_and(|y| y != first.year()) {
                return invalid("born_year: must match born_date".into());
            }
            self.born_year = Some(first.year());
        }
        if self.death_age.is_some_and(|a| !(0..=130).contains(&a)) {
            return invalid("death_age: between 0 and 130".into());
        }
        let mut recorded = recorded.filter(|age| (self.deceased || death.is_some()) && (0..=130).contains(age));
        if let (Some((first_birth, last_birth)), Some((first_death, last_death))) = (born, death) {
            let Some(max) = last_death.years_since(first_birth) else {
                return invalid("death_date: must be on or after birth".into());
            };
            let min = first_death.years_since(last_birth).unwrap_or(0);
            if self.death_age.is_some_and(|a| !(min..=max).contains(&(a as u32))) {
                return invalid("death_age: must agree with born_date and death_date".into());
            }
            recorded = recorded.filter(|&age| (min..=max).contains(&(age as u32)));
            if min == max && max <= 130 {
                self.death_age = Some(max as i32);
            }
        } else if let (Some((first_birth, _)), None) = (born, death) {
            let max = today.years_since(first_birth).unwrap_or(0);
            if !self.queued_before_dates {
                if self.death_age.is_some_and(|a| (a as u32) > max) {
                    return invalid("death_age: cannot exceed age since birth".into());
                }
                recorded = recorded.filter(|&age| (age as u32) <= max);
            }
        }
        self.death_age = self.death_age.or(recorded);
        // The oldest a relative is or was: the age at death, else the years from birth to death or to
        // today. A condition cannot start later in life than that (onset 99 for a father of 68).
        let age_limit = self.death_age.or_else(|| {
            let (first_birth, _) = born?;
            let until = death.map_or(today, |(_, last_death)| last_death);
            until.years_since(first_birth).and_then(|y| i32::try_from(y).ok())
        });
        trim_text("born_place", &mut self.born_place, MAX_PLACE_CHARS)?;
        trim_text("death_place", &mut self.death_place, MAX_PLACE_CHARS)?;
        trim_text("notes", &mut self.notes, MAX_NOTES_CHARS)?;
        self.deceased |= self.death_age.is_some()
            || death.is_some()
            || self.death_place.is_some()
            || (!self.from_file && self.conditions.iter().any(|c| c.contributed_to_death == Some(true)));
        if let Some(s) = self.sensitivity.iter().find(|s| !SENSITIVITY.contains(&s.as_str())) {
            return invalid(format!("sensitivity: unknown value {s:?}"));
        }
        if self.conditions.len() > MAX_CONDITIONS {
            return invalid(format!("conditions: at most {MAX_CONDITIONS}"));
        }
        for c in &mut self.conditions {
            let Some(kind) = cat.condition(&c.kind) else {
                return invalid(format!("conditions: unknown kind {:?}", c.kind));
            };
            c.text = c.text.take().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
            if c.text
                .as_ref()
                .is_some_and(|t| t.chars().count() > MAX_CONDITION_DETAIL_CHARS)
            {
                return invalid(format!(
                    "conditions: text at most {MAX_CONDITION_DETAIL_CHARS} characters"
                ));
            }
            if kind.kind == "other" && c.text.is_none() {
                return invalid("conditions: a condition of kind other needs its text".into());
            }
            trim_text("conditions.source_note", &mut c.source_note, MAX_NOTES_CHARS)?;
            if c.onset_age.is_some_and(|a| !(0..=130).contains(&a)) {
                return invalid("conditions: onset_age between 0 and 130".into());
            }
            if let (Some(onset), Some(limit)) = (c.onset_age, age_limit)
                && onset > limit
                && !self.queued_before_onset_limit
            {
                if !self.drop_late_onsets {
                    return invalid(format!(
                        "conditions: onset_age {onset} is above the relative's age ({limit})"
                    ));
                }
                self.late_onsets.push((onset, limit));
                c.onset_age = None;
            }
            if c.onset_age.is_none() {
                c.onset_approx = false;
            }
            if c.code.is_none() && c.code_system.is_none() && kind.code.is_some() {
                c.code_system = Some("snomed".into());
                c.code = kind.code.clone();
            }
        }
        Ok(self)
    }
}

/// What a new version does with the link to the relative's own profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkChange {
    Keep,
    To(Uuid),
    Remove,
}

/// Provenance of the hydrated shared facts. The pedigree link keeps its own source.
#[derive(Debug, Clone, Default, PartialEq)]
enum RevisionCitation {
    #[default]
    LinkSource,
    Available(String),
    Restricted,
}

/// A stored version, with its link.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct Member {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub relationship: String,
    pub display_name: Option<String>,
    pub sex_at_birth: Option<String>,
    pub born_year: Option<i32>,
    pub deceased: bool,
    pub death_age: Option<i32>,
    pub born_date: Option<String>,
    pub born_precision: Option<DatePrecision>,
    pub born_place: Option<String>,
    pub death_date: Option<String>,
    pub death_precision: Option<DatePrecision>,
    pub death_place: Option<String>,
    pub notes: Option<String>,
    pub conditions: Json<Vec<FamilyCondition>>,
    pub sensitivity: Vec<String>,
    pub src_id: String,
    pub status: String,
    pub status_reason: Option<String>,
    pub supersedes: Option<Uuid>,
    pub recorded_at: DateTime<Utc>,
    pub linked_profile_id: Option<Uuid>,
    pub ancestor_id: Option<Uuid>,
    /// A local relative's generic restriction ([`MemberIn::restricted`]); [`Member::is_sensitive`]
    /// reads it.
    #[sqlx(default)]
    pub restricted: bool,
    #[sqlx(skip)]
    pub ancestor_revision: Option<Uuid>,
    #[sqlx(skip)]
    #[serde(skip)]
    revision_citation: RevisionCitation,
    /// A shared relative's sensitivity as its resolved inputs give it (labels of its eligible files
    /// and their documents, authored labels), now or at the read, whichever is sensitive. Only the
    /// hydration sets it; [`Member::is_sensitive`] reads it.
    #[sqlx(skip)]
    #[serde(skip)]
    shared_sensitive: bool,
}

impl Member {
    /// An empty shared relative of `profile_id`, for facts to fill.
    pub fn shell(profile_id: Uuid, relationship: &str) -> Member {
        Member {
            id: Uuid::nil(),
            profile_id,
            relationship: relationship.into(),
            display_name: None,
            sex_at_birth: None,
            born_year: None,
            deceased: true,
            death_age: None,
            born_date: None,
            born_precision: None,
            born_place: None,
            death_date: None,
            death_precision: None,
            death_place: None,
            notes: None,
            conditions: Json(Vec::new()),
            sensitivity: Vec::new(),
            src_id: String::new(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            recorded_at: DateTime::<Utc>::MIN_UTC,
            linked_profile_id: None,
            ancestor_id: None,
            restricted: false,
            ancestor_revision: None,
            revision_citation: RevisionCitation::default(),
            shared_sensitive: false,
        }
    }

    /// Whether this version is living with a condition that contributed to death. Only a file gives
    /// that (a person's entry marks such a relative deceased), so a correction of it keeps the
    /// deceased flag as stated, unless the person sets it.
    pub fn keeps_stated_deceased(&self) -> bool {
        !self.deceased && self.conditions.0.iter().any(|c| c.contributed_to_death == Some(true))
    }

    /// Whether a reader needs `read:sensitive` to see this relative: its own labels or restriction, or, for a shared
    /// relative, the sensitivity of its resolved inputs (a sensitive file behind it with no label of
    /// its own on the relative). Every access check on a relative reads this, never the labels alone
    /// ([`gate`]).
    pub fn is_sensitive(&self) -> bool {
        // gate: labels, the one place they join the restriction and the inputs
        !self.sensitivity.is_empty() || self.restricted || self.shared_sensitive
    }

    /// Withhold the citation of a relative whose facts the reader may see but whose source they may
    /// not open.
    pub fn restrict_citation(&mut self) {
        self.revision_citation = RevisionCitation::Restricted;
    }

    pub fn citation(&self) -> Option<&str> {
        match &self.revision_citation {
            RevisionCitation::LinkSource => Some(&self.src_id),
            RevisionCitation::Available(source) => Some(source),
            RevisionCitation::Restricted => None,
        }
    }
}

// --------------------------------------------------------------------- FHIR ----

fn drop_empty(m: Map<String, Value>) -> Value {
    Value::Object(
        m.into_iter()
            .filter(|(_, v)| !(v.is_null() || v.as_array().is_some_and(Vec::is_empty)))
            .collect(),
    )
}

fn age(value: i32) -> Value {
    debug_assert!(value > 0, "FHIR R4 Age.value must be positive");
    json!({"value": value, "unit": "a", "system": UCUM, "code": "a"})
}

/// FHIR R4 Age.value must be positive, so represent 0 completed years (< 1 year) as a marked Range [0 a, 1 a].
fn sub_year_range() -> Value {
    json!({
        "extension": [{"url": SUB_YEAR_AGE_EXTENSION, "valueBoolean": true}],
        "low": {"value": 0, "unit": "a", "system": UCUM, "code": "a"},
        "high": {"value": 1, "unit": "a", "system": UCUM, "code": "a"},
    })
}

/// Build the conditions of a locally generated FamilyMemberHistory from the stored projection.
pub fn fhir_conditions(conditions: &[FamilyCondition]) -> Result<Vec<Value>> {
    let cat = catalog()?;
    Ok(conditions
        .iter()
        .map(|c| {
            let label = cat.condition(&c.kind).map_or(c.kind.as_str(), ConditionKind::fhir_text);
            let coding: Vec<Value> = match (system_url(c.code_system.as_deref()), &c.code) {
                (Some(system), Some(code)) => vec![json!({"system": system, "code": code})],
                _ => vec![],
            };
            // Catalog conditions carry their label and an optional note. For other, the detail
            // is the name of the condition.
            let (text, note) = match c.text.as_deref() {
                Some(t) if c.kind == "other" => (t, None),
                t => (label, t),
            };
            let mut code = Map::new();
            code.insert("coding".into(), json!(coding));
            code.insert("text".into(), json!(text));
            let mut out = Map::new();
            out.insert("code".into(), drop_empty(code));
            out.insert(
                "extension".into(),
                json!([{"url": CONDITION_KIND_EXTENSION, "valueString": c.kind}]),
            );
            let mut notes = Vec::new();
            if let Some(n) = note {
                notes.push(json!({"text": escape_note(n, &[CONDITION_SOURCE_NOTE])}));
            }
            if let Some(source) = &c.source_note {
                notes.push(json!({"text": format!("{CONDITION_SOURCE_NOTE}{source}")}));
            }
            if !notes.is_empty() {
                out.insert("note".into(), json!(notes));
            }
            if let Some(contributed) = c.contributed_to_death {
                out.insert("contributedToDeath".into(), json!(contributed));
            }
            match (c.onset_age, c.onset_approx) {
                (Some(a), true) => {
                    out.insert("onsetString".into(), json!(format!("{APPROX}{a}")));
                }
                (Some(a), false) if a > 0 => {
                    out.insert("onsetAge".into(), age(a));
                }
                (Some(0), false) => {
                    out.insert("onsetRange".into(), sub_year_range());
                }
                _ => {}
            }
            Value::Object(out)
        })
        .collect())
}

/// Whether `resource` carries our generic restriction ([`RESTRICTED`]).
pub fn restricted(resource: &Value) -> bool {
    resource
        .pointer("/meta/tag")
        .and_then(Value::as_array)
        .is_some_and(|tags| {
            tags.iter().any(|t| {
                t.get("system").and_then(Value::as_str) == Some(SENSITIVITY_TAG)
                    && t.get("code").and_then(Value::as_str) == Some(RESTRICTED)
            })
        })
}

/// Mark an exported FamilyMemberHistory restricted ([`RESTRICTED`]): HL7's `R` confidentiality for
/// other readers and our own tag for our importer, beside whatever `meta` it has.
pub fn mark_restricted(resource: &mut Value) {
    if !resource["meta"].is_object() {
        resource["meta"] = json!({});
    }
    let meta = &mut resource["meta"];
    for (key, label) in [
        ("security", json!({"system": CONFIDENTIALITY, "code": "R"})),
        ("tag", json!({"system": SENSITIVITY_TAG, "code": RESTRICTED})),
    ] {
        if !meta[key].is_array() {
            meta[key] = json!([]);
        }
        if let Some(list) = meta[key].as_array_mut()
            && !list.contains(&label)
        {
            list.push(label);
        }
    }
}

/// The FamilyMemberHistory we store for a version we create. The export adds `patient` and `meta`.
pub fn fhir(m: &MemberIn) -> Result<Value> {
    let cat = catalog()?;
    let rel = cat
        .relationship(&m.relationship)
        .ok_or_else(|| Error::Invalid(format!("relationship: unknown code {:?}", m.relationship)))?;
    let mut r = Map::new();
    r.insert("resourceType".into(), json!("FamilyMemberHistory"));
    // the sensitivity travels with the export, so an import of it stays hidden without read:sensitive
    let mut meta = Map::new();
    crate::fhir::local::label_sensitivity(&mut meta, &m.sensitivity);
    if !meta.is_empty() {
        r.insert("meta".into(), Value::Object(meta));
    }
    let mut r = Value::Object(r);
    if m.restricted {
        mark_restricted(&mut r);
    }
    let Value::Object(mut r) = r else {
        unreachable!("a FamilyMemberHistory is an object")
    };
    r.insert("status".into(), json!("completed"));
    r.insert(
        "relationship".into(),
        json!({"coding": [{"system": ROLE_CODE, "code": rel.code}], "text": rel.fhir_text()}),
    );
    r.insert("name".into(), json!(m.display_name));
    if let Some(s) = &m.sex_at_birth {
        r.insert("sex".into(), json!({"coding": [{"system": GENDER, "code": s}]}));
    }
    if let Some(date) = &m.born_date {
        r.insert("bornDate".into(), json!(date));
    } else if let Some(y) = m.born_year {
        r.insert("bornDate".into(), json!(format!("{y:04}")));
    }
    match (&m.death_date, m.deceased, m.death_age) {
        (Some(date), _, _) => {
            r.insert("deceasedDate".into(), json!(date));
        }
        (None, _, Some(a)) if a > 0 => {
            r.insert("deceasedAge".into(), age(a));
        }
        (None, _, Some(0)) => {
            // FHIR R4 Age.value must be positive; represent 0 completed years as a Range [0 a, 1 a].
            r.insert("deceasedRange".into(), sub_year_range());
        }
        (None, true, None) => {
            r.insert("deceasedBoolean".into(), json!(true));
        }
        _ => {}
    }
    let mut notes = Vec::new();
    if let Some(place) = &m.born_place {
        notes.push(json!({
            "text": format!("{BIRTH_PLACE_NOTE}{place}"),
            "extension": [{"url": BIRTH_PLACE_EXTENSION, "valueString": place}],
        }));
    }
    if let Some(place) = &m.death_place {
        notes.push(json!({
            "text": format!("{DEATH_PLACE_NOTE}{place}"),
            "extension": [{"url": DEATH_PLACE_EXTENSION, "valueString": place}],
        }));
    }
    if let (Some(_), Some(age)) = (&m.death_date, m.death_age) {
        notes.push(json!({
            "text": format!("{DEATH_AGE_NOTE}{age}"),
            "extension": [{"url": DEATH_AGE_EXTENSION, "valueInteger": age}],
        }));
    }
    if let Some(note) = &m.notes {
        notes.push(json!({"text": escape_note(note, &[BIRTH_PLACE_NOTE, DEATH_AGE_NOTE])}));
    }
    if !notes.is_empty() {
        r.insert("note".into(), json!(notes));
    }
    r.insert("condition".into(), json!(fhir_conditions(&m.conditions)?));
    Ok(drop_empty(r))
}

// These text markers keep places and source notes readable by ordinary FHIR clients.
fn escape_note(text: &str, prefixes: &[&str]) -> String {
    if text.starts_with(MEMBER_NOTE_ESCAPE) || prefixes.iter().any(|p| text.starts_with(p)) {
        format!("{MEMBER_NOTE_ESCAPE}{text}")
    } else {
        text.to_owned()
    }
}

fn annotation(note: &Value) -> Option<String> {
    let text = note.get("text").and_then(Value::as_str)?.trim();
    if text.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = ["authorString", "time"]
        .into_iter()
        .filter_map(|key| note.get(key).and_then(Value::as_str))
        .collect();
    parts.push(text);
    Some(parts.join(" · "))
}

fn joined_notes(parts: Vec<String>) -> Option<String> {
    let mut notes = String::new();
    let mut length = 0;
    for part in parts {
        let separator = if notes.is_empty() { "" } else { "\n\n" };
        let next_length = length + separator.len() + part.chars().count();
        if next_length <= MAX_NOTES_CHARS {
            notes.push_str(separator);
            notes.push_str(&part);
            length = next_length;
        }
    }
    (!notes.is_empty()).then_some(notes)
}

/// Map FHIR annotations from this app and from external records to member notes and places.
pub fn read_member_notes(member: &mut MemberIn, notes: &[Value]) {
    let mut plain = Vec::new();
    // Places come back only from our extensions: a note that merely starts like ours stays a note.
    let place_in = |entry: &Value, url: &str| {
        entry["extension"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|extension| extension["url"] == url)
            .and_then(|extension| extension["valueString"].as_str())
            .filter(|place| !place.trim().is_empty())
            .map(str::to_owned)
    };
    for entry in notes {
        // One annotation may carry several of our extensions and its own text: read each extension,
        // and keep the text unless it is the label we write beside them.
        let mut labels = Vec::new();
        if let Some(place) = place_in(entry, BIRTH_PLACE_EXTENSION) {
            labels.push(format!("{BIRTH_PLACE_NOTE}{place}"));
            member.born_place.get_or_insert(place);
        }
        if let Some(place) = place_in(entry, DEATH_PLACE_EXTENSION) {
            labels.push(format!("{DEATH_PLACE_NOTE}{place}"));
            member.death_place.get_or_insert(place);
        }
        // An age at death comes only from our extension: a note that reads like one stays a note.
        let age = entry["extension"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|extension| extension["url"] == DEATH_AGE_EXTENSION)
            .and_then(|extension| extension["valueInteger"].as_i64())
            .and_then(|age| i32::try_from(age).ok());
        if let Some(age) = age {
            labels.push(format!("{DEATH_AGE_NOTE}{age}"));
            if member.death_date.is_some() && member.death_age.is_none() {
                member.death_age = Some(age);
            }
        }
        let text = entry["text"].as_str().map(str::trim).unwrap_or_default();
        if !labels.is_empty() && (text.is_empty() || labels.iter().any(|label| label == text)) {
            continue;
        }
        let Some(note) = annotation(entry) else {
            continue;
        };
        plain.push(note.strip_prefix(MEMBER_NOTE_ESCAPE).unwrap_or(&note).to_owned());
    }
    member.notes = joined_notes(plain);
}

/// A marked OwnHealth condition can contain a legacy detail annotation plus a source annotation.
/// In other FHIR resources the annotations are the source notes.
pub fn read_condition_notes(notes: &[Value], has_local_detail: bool) -> (Option<String>, Option<String>) {
    let mut detail = None;
    let mut sources = Vec::new();
    for note in notes.iter().filter_map(annotation) {
        let unescaped = note.strip_prefix(MEMBER_NOTE_ESCAPE).unwrap_or(&note);
        if let Some(source) = note.strip_prefix(CONDITION_SOURCE_NOTE) {
            sources.push(source.to_owned());
        } else if has_local_detail && detail.is_none() && unescaped.chars().count() <= MAX_CONDITION_DETAIL_CHARS {
            detail = Some(unescaped.to_owned());
        } else {
            sources.push(note);
        }
    }
    (detail, joined_notes(sources))
}

// --------------------------------------------------------------- the store ----

pub const MEMBER_COLUMNS: &str = "m.id, m.profile_id, m.relationship, m.display_name, m.sex_at_birth, m.born_year, m.deceased, \
                       m.death_age, m.conditions, m.sensitivity, m.src_id, m.status, m.status_reason, m.supersedes, \
                       m.recorded_at, l.linked_profile_id, m.born_date, m.born_precision, m.born_place, \
                       m.death_date, m.death_precision, m.death_place, m.notes, m.ancestor_id, m.restricted";

/// A linked profile must be another profile of the same household.
async fn check_link(conn: &mut PgConnection, profile_id: Uuid, linked: Uuid) -> Result<()> {
    if linked == profile_id {
        return Err(Error::Invalid(
            "linked_profile: a profile cannot be its own relative".into(),
        ));
    }
    let same: Option<bool> = sqlx::query_scalar(
        "select a.household_id = b.household_id from profile a, profile b where a.id = $1 and b.id = $2",
    )
    .bind(profile_id)
    .bind(linked)
    .fetch_optional(&mut *conn)
    .await?;
    if same != Some(true) {
        return Err(Error::Invalid("linked_profile: not a profile of this household".into()));
    }
    Ok(())
}

/// Whether another current relative of this profile already links to the same profile.
pub async fn link_is_taken(
    conn: &mut PgConnection,
    profile_id: Uuid,
    link: Uuid,
    except: Option<Uuid>,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from family_member m join family_member_link l on l.family_member_id = m.id \
         where m.profile_id = $1 and m.status = 'current' and l.linked_profile_id = $2 \
         and m.id is distinct from $3)",
    )
    .bind(profile_id)
    .bind(link)
    .bind(except)
    .fetch_one(conn)
    .await?)
}

/// Insert a version (and its link). The caller has checked access.
pub async fn add(
    conn: &mut PgConnection,
    member: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    supersedes: Option<Uuid>,
    link: Option<Uuid>,
) -> Result<Committed> {
    add_version(conn, member, src, accepted_by, supersedes, link, None).await
}

async fn add_version(
    conn: &mut PgConnection,
    member: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    supersedes: Option<Uuid>,
    link: Option<Uuid>,
    ancestor_id: Option<Uuid>,
) -> Result<Committed> {
    add_endpoint(conn, member, src, accepted_by, supersedes, link, ancestor_id, None).await
}

/// [`add_version`], naming the kind of a shared endpoint: `manual` (a person linked it, the
/// default) or `file` (it shows while a file supports it).
#[allow(clippy::too_many_arguments)]
async fn add_endpoint(
    conn: &mut PgConnection,
    member: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    supersedes: Option<Uuid>,
    link: Option<Uuid>,
    ancestor_id: Option<Uuid>,
    link_kind: Option<&str>,
) -> Result<Committed> {
    if !ACCEPTED_BY.contains(&accepted_by) {
        return Err(Error::Invalid(format!("accepted_by: unknown value {accepted_by:?}")));
    }
    let member = if ancestor_id.is_some() {
        if catalog()?.relationship(&member.relationship).is_none() || link.is_some() {
            return Err(Error::Invalid(
                "invalid relationship or personal profile link for a shared ancestor".into(),
            ));
        }
        let mut shell = MemberIn::new(member.profile_id, &member.relationship);
        shell.deceased = true;
        shell
    } else {
        member.clone().normalized()?
    };
    let profile_id = member.profile_id;
    crate::access::lock_profile_for_update(&mut *conn, profile_id).await?;
    if let Some(l) = link {
        check_link(&mut *conn, profile_id, l).await?;
    }
    let src = match src {
        SrcRef::New(s) if s.profile_id.is_none() => SrcRef::New(SrcIn {
            profile_id: Some(profile_id),
            ..s.clone()
        }),
        other => other.clone(),
    };
    let src_id = ensure_src(&mut *conn, &src, Some(profile_id)).await?;
    // a local relative's generic restriction only grows: a file's marker sets it, and a correction
    // keeps the restriction of the version it replaces, in the row and in its stored FHIR, so an
    // export carries it (#305 review round 5)
    let mut member = member;
    if ancestor_id.is_none() && !member.restricted {
        member.restricted = member.fhir.as_ref().is_some_and(restricted)
            || match supersedes {
                Some(old) => sqlx::query_scalar("select restricted from family_member where id = $1")
                    .bind(old)
                    .fetch_optional(&mut *conn)
                    .await?
                    .unwrap_or(false),
                None => false,
            };
    }
    let resource = match &member.fhir {
        Some(r) => {
            let mut r = r.clone();
            if member.restricted && !restricted(&r) {
                mark_restricted(&mut r);
            }
            r
        }
        None => fhir(&member)?,
    };
    let restricted = ancestor_id.is_none() && member.restricted;
    let id: Uuid = sqlx::query_scalar(
        "insert into family_member (profile_id, relationship, display_name, sex_at_birth, born_year, deceased, \
         death_age, conditions, sensitivity, src_id, accepted_by, supersedes, fhir, born_date, born_precision, \
         born_place, death_date, death_precision, death_place, notes, ancestor_id, link_kind, restricted) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, \
         case when $21::uuid is not null then coalesce($22, 'manual') end, $23) returning id",
    )
    .bind(profile_id)
    .bind(&member.relationship)
    .bind(&member.display_name)
    .bind(&member.sex_at_birth)
    .bind(member.born_year)
    .bind(member.deceased)
    .bind(member.death_age)
    .bind(Json(&member.conditions))
    .bind(&member.sensitivity)
    .bind(&src_id)
    .bind(accepted_by)
    .bind(supersedes)
    .bind(&resource)
    .bind(&member.born_date)
    .bind(member.born_precision)
    .bind(&member.born_place)
    .bind(&member.death_date)
    .bind(member.death_precision)
    .bind(&member.death_place)
    .bind(&member.notes)
    .bind(ancestor_id)
    .bind(link_kind)
    .bind(restricted)
    .fetch_one(&mut *conn)
    .await?;
    if let Some(l) = link {
        sqlx::query("insert into family_member_link (family_member_id, linked_profile_id) values ($1, $2)")
            .bind(id)
            .bind(l)
            .execute(&mut *conn)
            .await?;
    }
    Ok(Committed { id, src_id })
}

/// A correction: the new version replaces the old one, which becomes superseded. The link moves to the
/// new version unless `link` changes it.
pub async fn supersede(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
    link: LinkChange,
) -> Result<Committed> {
    replace(conn, old_id, new, src, accepted_by, reason, link, false).await
}

/// An update of a relative from its source. The new version keeps the link and the sensitive labels of the old one and
/// adds its own labels (`lifecycle::labels_kept`). Only a correction by a person takes a label off. When the old
/// version was withdrawn, it stays withdrawn and the new one comes after it, without its link and its documents.
pub async fn supersede_from_source(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
) -> Result<Committed> {
    replace(conn, old_id, new, src, accepted_by, reason, LinkChange::Keep, true).await
}

#[allow(clippy::too_many_arguments)]
async fn replace(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
    link: LinkChange,
    keep_labels: bool,
) -> Result<Committed> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    crate::access::lock_profile_for_update(&mut tx, new.profile_id).await?;
    if keep_labels
        && let Some((last, labels)) = lifecycle::last_withdrawn(&mut tx, TABLE, old_id, new.profile_id).await?
        && !is_shared(&mut tx, last).await?
    {
        let mut member = new.clone();
        member.sensitivity = lifecycle::labels_added(labels, &new.sensitivity);
        let committed = add(&mut tx, &member, src, accepted_by, Some(last), None).await?;
        tx.commit().await?;
        return Ok(committed);
    }
    let old = lifecycle::lock_current(&mut tx, TABLE, old_id).await?;
    if old.get("profile_id").and_then(Value::as_str) != Some(new.profile_id.to_string().as_str()) {
        return Err(Error::Lifecycle(
            "a correction cannot move a relative to another profile".into(),
        ));
    }
    if old.get("ancestor_id").is_some_and(|id| !id.is_null()) {
        return Err(Error::Invalid(
            "a shared ancestor must be corrected through its editor access".into(),
        ));
    }
    let linked = match link {
        LinkChange::Keep => linked_profile(&mut tx, old_id).await?,
        LinkChange::To(p) => Some(p),
        LinkChange::Remove => None,
    };
    let mut new = new.clone();
    if keep_labels {
        new.sensitivity = lifecycle::labels_kept(&old, &new.sensitivity)?;
    }
    lifecycle::mark_superseded(&mut tx, TABLE, old_id, Some(reason)).await?;
    let committed = add(&mut tx, &new, src, accepted_by, Some(old_id), linked).await?;
    carry_relative(&mut tx, new.profile_id, old_id, committed.id, reason).await?;
    tx.commit().await?;
    Ok(committed)
}

/// A new version of a relative keeps the profile documents attached to the version it replaces,
/// whether it stays local (a correction) or becomes this profile's link to a shared ancestor (a
/// promotion). The links stay on this profile's rows, so no other profile sees them. A document
/// since moved to another profile stays behind: its old link no longer shows anywhere.
/// Everything of the profile's that hangs on relative `old` follows it to `new`, the row that
/// replaces it on the same profile: its private documents ([`carry_documents`]) and its pedigree
/// edges ([`repoint_edges_for_member`]). The one step for every replacement (a correction, a
/// promotion, an adoption, a manual link over a dormant file endpoint), so none carries one and
/// forgets the other. Returns the edges dropped because they would close a cycle.
async fn carry_relative(
    conn: &mut PgConnection,
    profile_id: Uuid,
    old: Uuid,
    new: Uuid,
    reason: &str,
) -> Result<Vec<Uuid>> {
    carry_documents(&mut *conn, old, new).await?;
    repoint_edges_for_member(conn, profile_id, old, new, reason).await
}

async fn carry_documents(conn: &mut PgConnection, from: Uuid, to: Uuid) -> Result<()> {
    sqlx::query(
        "insert into family_member_document (family_member_id, document_id)
         select $2, l.document_id from family_member_document l
         join family_member m on m.id = l.family_member_id
         join document d on d.id = l.document_id and d.profile_id = m.profile_id
         where l.family_member_id = $1
         on conflict do nothing",
    )
    .bind(from)
    .bind(to)
    .execute(conn)
    .await?;
    Ok(())
}

/// The documents among `ids` attached to member `member_id` as profile documents (not shared
/// evidence). A shared link can hold these after a promotion.
pub async fn attached_documents(conn: &mut PgConnection, member_id: Uuid, ids: &[Uuid]) -> Result<Vec<Uuid>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar(
        "select document_id from family_member_document where family_member_id = $1 and document_id = any($2)
         order by document_id",
    )
    .bind(member_id)
    .bind(ids)
    .fetch_all(conn)
    .await?)
}

/// The documents among `ids` that a detach on member `member_id` removes as this link's own profile
/// documents: attached to it and openable by the caller. Any other id is taken as shared evidence,
/// so a hidden attached document is refused exactly like one that is not attached or does not exist.
pub async fn own_attached_documents(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    member_id: Uuid,
    ids: &[Uuid],
) -> Result<Vec<Uuid>> {
    let attached = attached_documents(&mut *conn, member_id, ids).await?;
    let open = crate::documents::files_open(conn, perm, &attached).await?;
    Ok(attached.into_iter().filter(|id| open.contains(id)).collect())
}

/// Withdraw a relative (entered in error, removed by a person). Reason required; nothing is deleted.
pub async fn retract(conn: &mut PgConnection, member_id: Uuid, reason: &str) -> Result<()> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let link =
        sqlx::query_as::<_, (Uuid, Option<Uuid>)>("select profile_id, ancestor_id from family_member where id = $1")
            .bind(member_id)
            .fetch_optional(&mut *tx)
            .await?;
    let mut shared = None;
    if let Some((profile, ancestor)) = link {
        if ancestor.is_some() {
            // an unlink ends a shared link, which advances the history head: the head comes before
            // the profile (#305 review round 6)
            shared::lock_history_of_profile(&mut tx, profile).await?;
        }
        let household = crate::access::lock_profile(&mut tx, profile, crate::access::ProfileLock::NoKeyUpdate)
            .await?
            .ok_or_else(|| Error::NotFound("This profile is unavailable.".into()))?;
        if let Some(ancestor) = ancestor {
            ancestors::lock(&mut tx, &[ancestor]).await?;
            shared = Some((ancestor, household));
        }
    }
    withdraw_member(&mut tx, member_id, reason).await?;
    if let Some((ancestor, household)) = shared {
        ancestors::prune_links(&mut tx, &[ancestor], household).await?;
        // a conflict asked on this profile can no longer open there (#305 review round 5)
        intake::close_unshown_conflicts(&mut tx, ancestor).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Whether `member_id` is the link of its profile to a shared relative.
async fn is_shared(conn: &mut PgConnection, member_id: Uuid) -> Result<bool> {
    Ok(
        sqlx::query_scalar("select ancestor_id is not null from family_member where id = $1")
            .bind(member_id)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or(false),
    )
}

async fn withdraw_member(conn: &mut PgConnection, member_id: Uuid, reason: &str) -> Result<()> {
    if is_shared(&mut *conn, member_id).await? {
        // An explicit unlink of a shared endpoint: files cannot publish on it again until a person
        // links it again (docs/design/shared-ancestor-sources.md, section 5.7).
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(Error::Lifecycle("a retraction needs a reason".into()));
        }
        lifecycle::lock_current(&mut *conn, TABLE, member_id).await?;
        sqlx::query(
            "update family_member set status = 'retracted', status_reason = $2,
                 superseded_at = clock_timestamp(), unlinked_at = clock_timestamp() where id = $1",
        )
        .bind(member_id)
        .bind(reason)
        .execute(&mut *conn)
        .await?;
    } else {
        lifecycle::retract(&mut *conn, TABLE, member_id, reason).await?;
    }
    sqlx::query(
        "update family_edge set status = 'retracted', status_reason = $2, superseded_at = now()
         where status = 'current' and (from_member_id = $1 or to_member_id = $1)",
    )
    .bind(member_id)
    .bind(reason)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn linked_profile(conn: &mut PgConnection, member_id: Uuid) -> Result<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("select linked_profile_id from family_member_link where family_member_id = $1")
            .bind(member_id)
            .fetch_optional(conn)
            .await?,
    )
}

/// Which state a read of shared facts wants: the current one, a time (before the cutover to
/// resolved history it reads the retained revisions; a later past time is unsupported), or a
/// captured history version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cutoff {
    Now,
    Time(DateTime<Utc>),
    History(shared::History),
}

impl From<Option<DateTime<Utc>>> for Cutoff {
    fn from(t: Option<DateTime<Utc>>) -> Self {
        t.map_or(Cutoff::Now, Cutoff::Time)
    }
}

impl From<shared::History> for Cutoff {
    fn from(h: shared::History) -> Self {
        Cutoff::History(h)
    }
}

pub async fn get(conn: &mut PgConnection, member_id: Uuid) -> Result<Option<Member>> {
    get_at(conn, member_id, Cutoff::Now).await
}

/// Relative `member_id` with a shared relative's facts at `cutoff` ([`ancestors::hydrate_with_current_sensitivity`]):
/// [`Member::is_sensitive`] then reads its sensitivity now and at the cutoff. Readers outside this
/// module go through [`gate`], which also checks the caller's grant.
pub async fn get_at(conn: &mut PgConnection, member_id: Uuid, cutoff: impl Into<Cutoff>) -> Result<Option<Member>> {
    let cutoff = cutoff.into();
    let sql = format!(
        "select {MEMBER_COLUMNS} from family_member m left join family_member_link l on l.family_member_id = m.id \
         where m.id = $1"
    );
    let row = sqlx::query_as::<_, Member>(sqlx::AssertSqlSafe(sql))
        .bind(member_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(mut member) = row else {
        return Ok(None);
    };
    Ok(ancestors::hydrate_with_current_sensitivity(conn, &mut member, cutoff)
        .await?
        .map(|_| member))
}

/// The current relatives of a profile, oldest first. Rows with a sensitivity tag only with
/// `include_sensitive`. Readers outside this module go through [`gate`], which also checks the
/// caller's grant. The links and the facts they show come from one [`shared::Snapshot`] of the
/// family history (#305 review round 5).
pub async fn list(conn: &mut PgConnection, profile_id: Uuid, include_sensitive: bool) -> Result<Vec<Member>> {
    let households = shared::household_of_profile(&mut *conn, profile_id).await?;
    let mut snapshot = shared::Snapshot::begin(conn, &households).await?;
    loop {
        let rows = list_once(snapshot.conn(), profile_id, include_sensitive).await?;
        if snapshot.settled().await? {
            snapshot.finish().await?;
            return Ok(rows);
        }
    }
}

async fn list_once(conn: &mut PgConnection, profile_id: Uuid, include_sensitive: bool) -> Result<Vec<Member>> {
    let sql = format!(
        "select {MEMBER_COLUMNS}
         from family_member m left join family_member_link l on l.family_member_id = m.id
         join family_member_access access on access.id = m.id
         join profile p on p.id = m.profile_id
         left join family_ancestor a on a.id = m.ancestor_id and a.household_id = p.household_id
         where m.profile_id = $1 and m.status = 'current' and ($2 or not access.sensitive)
           and (m.ancestor_id is null
                or (a.id is not null and exists (select 1 from family_link_visible v where v.member_id = m.id)))
         order by m.recorded_at, m.id"
    );
    let rows = sqlx::query_as::<_, Member>(sqlx::AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(include_sensitive)
        .fetch_all(&mut *conn)
        .await?;
    let ancestors: Vec<Uuid> = rows.iter().filter_map(|m| m.ancestor_id).collect();
    #[cfg(any(test, feature = "testing"))]
    crate::testing::checkpoint("family.list.selected", profile_id).await;
    let resolved = shared::current(&mut *conn, &ancestors).await?;
    // The first statement chose the links; a file may have left or turned sensitive before the
    // resolver read the facts. As direct hydration does, each shared relative's link and present
    // sensitivity are read again in one statement after the resolver, so a link that went dormant
    // meanwhile is dropped and a sensitivity that arrived meanwhile counts (#305 review round 4).
    let shared_members: Vec<Uuid> = rows.iter().filter(|m| m.ancestor_id.is_some()).map(|m| m.id).collect();
    let access = shared::endpoint_access_many(&mut *conn, &shared_members).await?;
    let mut visible = Vec::with_capacity(rows.len());
    for mut member in rows {
        if let Some(ancestor) = member.ancestor_id {
            let Some((r, loaded)) = resolved.get(&ancestor) else {
                continue;
            };
            let Some(&(true, sensitive_now)) = access.get(&member.id) else {
                continue;
            };
            let sensitive = r.sensitive || sensitive_now;
            if sensitive && !include_sensitive {
                continue;
            }
            shared::hydrate(&mut member, r, loaded);
            member.shared_sensitive = sensitive;
        }
        if include_sensitive || !member.is_sensitive() {
            visible.push(member);
        }
    }
    Ok(visible)
}

/// The fields of a hydrated shared relative as a version would carry them (export, comparisons).
pub fn shared_member_in(m: &Member) -> MemberIn {
    MemberIn {
        display_name: m.display_name.clone(),
        sex_at_birth: m.sex_at_birth.clone(),
        born_year: m.born_year,
        deceased: true,
        death_age: m.death_age,
        conditions: m.conditions.0.clone(),
        sensitivity: m.sensitivity.clone(),
        born_date: m.born_date.clone(),
        born_precision: m.born_precision,
        born_place: m.born_place.clone(),
        death_date: m.death_date.clone(),
        death_precision: m.death_precision,
        death_place: m.death_place.clone(),
        notes: m.notes.clone(),
        ..MemberIn::new(m.profile_id, &m.relationship)
    }
}

/// A document's label is shown only on the same terms as its file.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct FamilyDocument {
    pub id: Uuid,
    pub filename: Option<String>,
    pub collected_at: Option<DateTime<Utc>>,
}

pub async fn visible_documents(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    member_id: Uuid,
) -> Result<Vec<FamilyDocument>> {
    Ok(visible_documents_for(conn, perm, &[member_id])
        .await?
        .remove(&member_id)
        .unwrap_or_default())
}

/// [`visible_documents`] for many members in two queries, keyed by member; a member with no
/// visible document has no entry.
pub async fn visible_documents_for(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    member_ids: &[Uuid],
) -> Result<std::collections::HashMap<Uuid, Vec<FamilyDocument>>> {
    #[derive(sqlx::FromRow)]
    struct Linked {
        member_id: Uuid,
        #[sqlx(flatten)]
        document: FamilyDocument,
    }
    let mut out = std::collections::HashMap::new();
    if member_ids.is_empty() {
        return Ok(out);
    }
    let linked = sqlx::query_as::<_, Linked>(
        "select l.family_member_id as member_id, d.id, d.filename, d.collected_at from family_member_document l
         join document d on d.id = l.document_id
         where l.family_member_id = any($1) and d.profile_id = $2 order by d.created_at, d.id",
    )
    .bind(member_ids)
    .bind(perm.profile.id)
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<Uuid> = linked.iter().map(|row| row.document.id).collect();
    let open = crate::documents::files_open(&mut *conn, perm, &ids).await?;
    for row in linked {
        if open.contains(&row.document.id) {
            out.entry(row.member_id).or_insert_with(Vec::new).push(row.document);
        }
    }
    Ok(out)
}

/// Apply an explicit delta after checking it against the caller's file permissions. The caller
/// holds the profile write lock and supplies the new member version in the same transaction.
pub async fn change_documents(
    conn: &mut PgConnection,
    member_id: Uuid,
    attach: &[Uuid],
    detach: &[Uuid],
    keep_existing: bool,
) -> Result<()> {
    if !keep_existing || !detach.is_empty() {
        sqlx::query(
            "delete from family_member_document where family_member_id = $1
             and (not $2 or document_id = any($3))",
        )
        .bind(member_id)
        .bind(keep_existing)
        .bind(detach)
        .execute(&mut *conn)
        .await?;
    }
    if !attach.is_empty() {
        sqlx::query(
            "insert into family_member_document (family_member_id, document_id)
             select $1, unnest($2::uuid[]) on conflict do nothing",
        )
        .bind(member_id)
        .bind(attach)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

// --------------------------------------------------------------- parent edges ----

/// One directed parent link (`from_member_id` is a parent of `to_member_id`, or of the subject when
/// `to_member_id` is `None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct FamilyEdge {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub from_member_id: Uuid,
    pub to_member_id: Option<Uuid>,
    pub relationship: String,
    pub src_id: String,
    pub accepted_by: String,
    pub status: String,
    pub status_reason: Option<String>,
    pub supersedes: Option<Uuid>,
    pub recorded_at: DateTime<Utc>,
}

/// Input for adding or correcting a parent link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeIn {
    pub profile_id: Uuid,
    pub from_member_id: Uuid,
    #[serde(default)]
    pub to_member_id: Option<Uuid>,
    #[serde(default = "default_edge_relationship")]
    pub relationship: String,
}

fn default_edge_relationship() -> String {
    EDGE_PARENT_OF.into()
}

const EDGE_COLUMNS: &str = "id, profile_id, from_member_id, to_member_id, relationship, src_id,                             accepted_by, status, status_reason, supersedes, recorded_at";

async fn ensure_current_member(conn: &mut PgConnection, profile_id: Uuid, member_id: Uuid, field: &str) -> Result<()> {
    let ok: Option<i32> =
        sqlx::query_scalar("select 1 from family_member where id = $1 and profile_id = $2 and status = 'current'")
            .bind(member_id)
            .bind(profile_id)
            .fetch_optional(&mut *conn)
            .await?;
    if ok.is_none() {
        return Err(Error::Invalid(format!(
            "{field}: must reference a current relative of this profile"
        )));
    }
    Ok(())
}

/// Returns true if adding `from -> to` would introduce a cycle among `edges` (excluding `ignore_id`).
pub fn would_cycle(
    edges: &[(Uuid, Uuid, Option<Uuid>)],
    from: Uuid,
    to: Option<Uuid>,
    ignore_id: Option<Uuid>,
) -> bool {
    let Some(target) = to else {
        return false;
    };
    if from == target {
        return true;
    }
    let mut stack = vec![target];
    let mut seen = std::collections::BTreeSet::new();
    while let Some(cur) = stack.pop() {
        if cur == from {
            return true;
        }
        if !seen.insert(cur) {
            continue;
        }
        for &(id, f, t) in edges {
            if Some(id) == ignore_id {
                continue;
            }
            if f == cur
                && let Some(next) = t
            {
                stack.push(next);
            }
        }
    }
    false
}

/// Insert a new `parent_of` edge. Rejects self-edges, cycles, duplicates, and cross-profile endpoints.
pub async fn add_edge(
    conn: &mut PgConnection,
    edge: &EdgeIn,
    src: &SrcRef,
    accepted_by: &str,
    supersedes: Option<Uuid>,
) -> Result<Committed> {
    if !ACCEPTED_BY.contains(&accepted_by) {
        return Err(Error::Invalid(format!("accepted_by: unknown value {accepted_by:?}")));
    }
    if edge.relationship != EDGE_PARENT_OF {
        return Err(Error::Invalid(format!(
            "relationship: only {EDGE_PARENT_OF:?} is supported"
        )));
    }
    if edge.to_member_id == Some(edge.from_member_id) {
        return Err(Error::Invalid(
            "family_edge: a relative cannot be their own parent".into(),
        ));
    }
    crate::access::lock_profile_for_update(&mut *conn, edge.profile_id).await?;
    ensure_current_member(&mut *conn, edge.profile_id, edge.from_member_id, "from_id").await?;
    if let Some(to_id) = edge.to_member_id {
        ensure_current_member(&mut *conn, edge.profile_id, to_id, "to_id").await?;
    }
    let existing: Vec<(Uuid, Uuid, Option<Uuid>)> = sqlx::query_as(
        "select id, from_member_id, to_member_id from family_edge          where profile_id = $1 and status = 'current'",
    )
    .bind(edge.profile_id)
    .fetch_all(&mut *conn)
    .await?;
    if existing
        .iter()
        .any(|&(id, f, t)| Some(id) != supersedes && f == edge.from_member_id && t == edge.to_member_id)
    {
        return Err(Error::Invalid("family_edge: this parent link already exists".into()));
    }
    if would_cycle(&existing, edge.from_member_id, edge.to_member_id, supersedes) {
        return Err(Error::Invalid("family_edge: parent link would create a cycle".into()));
    }
    let src = match src {
        SrcRef::New(s) if s.profile_id.is_none() => SrcRef::New(SrcIn {
            profile_id: Some(edge.profile_id),
            ..s.clone()
        }),
        other => other.clone(),
    };
    let src_id = ensure_src(&mut *conn, &src, Some(edge.profile_id)).await?;
    let id: Uuid = sqlx::query_scalar(
        "insert into family_edge (profile_id, from_member_id, to_member_id, relationship,          src_id, accepted_by, supersedes)          values ($1, $2, $3, $4, $5, $6, $7) returning id",
    )
    .bind(edge.profile_id)
    .bind(edge.from_member_id)
    .bind(edge.to_member_id)
    .bind(&edge.relationship)
    .bind(&src_id)
    .bind(accepted_by)
    .bind(supersedes)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Committed { id, src_id })
}

/// Supersede a current parent link with a corrected version.
pub async fn supersede_edge(
    conn: &mut PgConnection,
    old_id: Uuid,
    new: &EdgeIn,
    src: &SrcRef,
    accepted_by: &str,
    reason: &str,
) -> Result<Committed> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    crate::access::lock_profile_for_update(&mut tx, new.profile_id).await?;
    let row: Option<(Uuid, String)> =
        sqlx::query_as("select profile_id, status from family_edge where id = $1 for update")
            .bind(old_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((profile_id, status)) = row else {
        return Err(Error::Lifecycle(format!("{EDGE_TABLE} {old_id} not found")));
    };
    if status != "current" && status != "provisional" {
        return Err(Error::Lifecycle(format!(
            "{EDGE_TABLE} {old_id} is {status}, not current"
        )));
    }
    if profile_id != new.profile_id {
        return Err(Error::Lifecycle(
            "a correction cannot move a parent link to another profile".into(),
        ));
    }
    sqlx::query(
        "update family_edge set status = 'superseded', status_reason = $2, superseded_at = now()          where id = $1",
    )
    .bind(old_id)
    .bind(reason)
    .execute(&mut *tx)
    .await?;
    crate::migrate::refuse_newer_schema(&mut tx).await?;
    let committed = add_edge(&mut tx, new, src, accepted_by, Some(old_id)).await?;
    tx.commit().await?;
    Ok(committed)
}

/// Retract a current parent link with a required reason.
pub async fn retract_edge(conn: &mut PgConnection, edge_id: Uuid, reason: &str) -> Result<()> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(Error::Invalid("reason: required to retract a parent link".into()));
    }
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    if let Some(pid) = sqlx::query_scalar::<_, Uuid>("select profile_id from family_edge where id = $1")
        .bind(edge_id)
        .fetch_optional(&mut *tx)
        .await?
    {
        crate::access::lock_profile_for_update(&mut tx, pid).await?;
    }
    let status: Option<String> = sqlx::query_scalar("select status from family_edge where id = $1 for update")
        .bind(edge_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(status) = status else {
        return Err(Error::Lifecycle(format!("{EDGE_TABLE} {edge_id} not found")));
    };
    if status != "current" && status != "provisional" {
        return Err(Error::Lifecycle(format!(
            "{EDGE_TABLE} {edge_id} is {status}, not current"
        )));
    }
    sqlx::query(
        "update family_edge set status = 'retracted', status_reason = $2, superseded_at = now()          where id = $1",
    )
    .bind(edge_id)
    .bind(reason)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// What moving one current edge of a replaced relative to its new version does ([`edge_moves`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeMove {
    /// The edge moves to the new member, as `from -> to`.
    Moved { from: Uuid, to: Option<Uuid> },
    /// The new member holds the same edge already: it ends with no successor, and nothing of the
    /// pedigree is lost.
    Merged,
    /// The edge would close a cycle, a direct link between the old and the new member included (it
    /// would join the member to itself): it ends with no successor, its reason says why, and an
    /// adoption reports it (#328 review round 15).
    Dropped,
}

/// A current edge as the cycle check reads it: `(id, from, to, relationship)`.
type EdgeKey = (Uuid, Uuid, Option<Uuid>, String);

/// What moving each of `rows` (the current edges of `old`, in their order) to `new` does, against
/// `graph`, the profile's other current edges. Each edge is checked against `graph` and the edges
/// moved before it, so the result is acyclic, as [`add_edge`] keeps it; the new member's own edges
/// win. Pure, so the preview of an adoption and the adoption itself decide alike.
fn edge_moves(mut graph: Vec<EdgeKey>, rows: &[FamilyEdge], old: Uuid, new: Uuid) -> Vec<EdgeMove> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let from = if row.from_member_id == old {
            new
        } else {
            row.from_member_id
        };
        let to = match row.to_member_id {
            Some(id) if id == old => Some(new),
            other => other,
        };
        // a link between the two versions would join the member to itself: the link is lost, so
        // it is a drop the reviewer sees, never a merge (#328 review round 15)
        if to == Some(from) {
            out.push(EdgeMove::Dropped);
            continue;
        }
        let merged = graph
            .iter()
            .any(|(_, f, t, rel)| *f == from && *t == to && *rel == row.relationship);
        if merged {
            out.push(EdgeMove::Merged);
            continue;
        }
        let pairs: Vec<(Uuid, Uuid, Option<Uuid>)> = graph.iter().map(|(id, f, t, _)| (*id, *f, *t)).collect();
        if would_cycle(&pairs, from, to, None) {
            out.push(EdgeMove::Dropped);
            continue;
        }
        graph.push((row.id, from, to, row.relationship.clone()));
        out.push(EdgeMove::Moved { from, to });
    }
    out
}

/// The current edges of `old_member_id` and what moving each to `new_member_id` does, in a fixed
/// order (#328 review round 5, Gemini 5): by `recorded_at`, then id, as [`list_edges`] reads them,
/// so which of two edges that close a cycle together moves and which drops never depends on the
/// table's physical order. `lock` takes the edges `FOR UPDATE` for a writer.
async fn plan_edge_moves(
    conn: &mut PgConnection,
    profile_id: Uuid,
    old_member_id: Uuid,
    new_member_id: Uuid,
    lock: bool,
) -> Result<Vec<(FamilyEdge, EdgeMove)>> {
    // two whole statements, so the profile lock guard reads the lock clause where it stands
    let sql = if lock {
        format!(
            "select {EDGE_COLUMNS} from family_edge \
             where profile_id = $1 and status = 'current' and (from_member_id = $2 or to_member_id = $2) \
             order by recorded_at, id for update"
        )
    } else {
        format!(
            "select {EDGE_COLUMNS} from family_edge \
             where profile_id = $1 and status = 'current' and (from_member_id = $2 or to_member_id = $2) \
             order by recorded_at, id"
        )
    };
    let rows: Vec<FamilyEdge> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(old_member_id)
        .fetch_all(&mut *conn)
        .await?;
    if rows.is_empty() {
        // nothing to move: the rest of the profile's pedigree has nothing to check against
        return Ok(Vec::new());
    }
    let moving: std::collections::BTreeSet<Uuid> = rows.iter().map(|r| r.id).collect();
    let mut graph: Vec<EdgeKey> = sqlx::query_as(
        "select id, from_member_id, to_member_id, relationship from family_edge \
         where profile_id = $1 and status = 'current' order by recorded_at, id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    graph.retain(|(id, _, _, _)| !moving.contains(id));
    let moves = edge_moves(graph, &rows, old_member_id, new_member_id);
    Ok(rows.into_iter().zip(moves).collect())
}

/// The current edges that moving `old_member_id`'s edges to `new_member_id` would drop because they
/// would close a cycle ([`repoint_edges_for_member`]), read without a lock: what an adoption's
/// preview shows before the reviewer approves (#328 review round 5, Gemini 4).
async fn edges_a_move_drops(
    conn: &mut PgConnection,
    profile_id: Uuid,
    old_member_id: Uuid,
    new_member_id: Uuid,
) -> Result<Vec<FamilyEdge>> {
    Ok(plan_edge_moves(conn, profile_id, old_member_id, new_member_id, false)
        .await?
        .into_iter()
        .filter(|(_, m)| *m == EdgeMove::Dropped)
        .map(|(edge, _)| edge)
        .collect())
}

/// Re-point current edges when a relative is superseded by a new version so current edges stay
/// attached to current member IDs. When the new member already holds the same edge (an adoption into
/// an endpoint that has its own), the old edge ends with no successor instead of a duplicate. An edge
/// that would close a cycle, or join the member to itself, ends with no successor too,
/// and its `status_reason` says so (`"{reason}: would close a cycle"`): the new member's own edges
/// win, so an endpoint that is X's parent never becomes X's child through an adoption (#328 review
/// round 4). The edges are moved in a fixed order ([`plan_edge_moves`]), each checked against the
/// profile's other current edges and the edges moved before it, so the pedigree stays acyclic, as
/// [`add_edge`] keeps it. Returns the dropped edges.
async fn repoint_edges_for_member(
    conn: &mut PgConnection,
    profile_id: Uuid,
    old_member_id: Uuid,
    new_member_id: Uuid,
    reason: &str,
) -> Result<Vec<Uuid>> {
    let plan = plan_edge_moves(&mut *conn, profile_id, old_member_id, new_member_id, true).await?;
    let mut dropped = Vec::new();
    for (row, change) in plan {
        let why = if change == EdgeMove::Dropped {
            format!("{reason}: would close a cycle")
        } else {
            reason.to_string()
        };
        sqlx::query(
            "update family_edge set status = 'superseded', status_reason = $2, superseded_at = now() where id = $1",
        )
        .bind(row.id)
        .bind(&why)
        .execute(&mut *conn)
        .await?;
        crate::migrate::refuse_newer_schema(&mut *conn).await?;
        let (from_id, to_id) = match change {
            EdgeMove::Moved { from, to } => (from, to),
            EdgeMove::Dropped => {
                dropped.push(row.id);
                continue;
            }
            EdgeMove::Merged => continue,
        };
        sqlx::query(
            "insert into family_edge (profile_id, from_member_id, to_member_id, relationship, \
             src_id, accepted_by, supersedes) values ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(row.profile_id)
        .bind(from_id)
        .bind(to_id)
        .bind(&row.relationship)
        .bind(&row.src_id)
        .bind(&row.accepted_by)
        .bind(row.id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(dropped)
}

pub async fn get_edge(conn: &mut PgConnection, edge_id: Uuid) -> Result<Option<FamilyEdge>> {
    let sql = format!("select {EDGE_COLUMNS} from family_edge where id = $1");
    Ok(sqlx::query_as::<_, FamilyEdge>(sqlx::AssertSqlSafe(sql))
        .bind(edge_id)
        .fetch_optional(conn)
        .await?)
}

pub async fn list_edges(conn: &mut PgConnection, profile_id: Uuid) -> Result<Vec<FamilyEdge>> {
    let sql = format!(
        "select {EDGE_COLUMNS} from family_edge where profile_id = $1 and status = 'current'          order by recorded_at, id"
    );
    Ok(sqlx::query_as::<_, FamilyEdge>(sqlx::AssertSqlSafe(sql))
        .bind(profile_id)
        .fetch_all(conn)
        .await?)
}

/// Effective generation, degree, branch (`side`), and pedigree placement for one visible relative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedPlacement {
    pub generation: i32,
    pub degree: i32,
    pub side: String,
    pub slot: i32,
    pub union: Option<String>,
    pub child_of: Option<String>,
    pub derived: bool,
}

/// Derive generation, degree, and branch from the visible `parent_of` graph.
///
/// Only edges whose endpoints are both present in `members` (or whose target is `None`, the subject)
/// are considered, so hidden/sensitive branches never influence visible relatives. When no visible
/// edges exist, every relative keeps its exact catalog placement.
pub fn derive_placements(
    members: &[Member],
    edges: &[FamilyEdge],
    cat: &Catalog,
) -> std::collections::BTreeMap<Uuid, DerivedPlacement> {
    use std::collections::{BTreeMap, BTreeSet};

    let visible: BTreeMap<Uuid, &Member> = members.iter().map(|m| (m.id, m)).collect();
    let mut out: BTreeMap<Uuid, DerivedPlacement> = BTreeMap::new();
    for m in members {
        if let Some(rel) = cat.relationship(&m.relationship) {
            out.insert(
                m.id,
                DerivedPlacement {
                    generation: rel.generation,
                    degree: rel.degree,
                    side: rel.side.clone(),
                    slot: rel.slot,
                    union: rel.union.clone(),
                    child_of: rel.child_of.clone(),
                    derived: false,
                },
            );
        }
    }

    let vis_edges: Vec<&FamilyEdge> = edges
        .iter()
        .filter(|e| {
            e.relationship == EDGE_PARENT_OF
                && visible.contains_key(&e.from_member_id)
                && e.to_member_id.is_none_or(|t| visible.contains_key(&t))
        })
        .collect();
    if vis_edges.is_empty() {
        return out;
    }

    // Group outgoing parent_of edges by parent and incoming by child so we can assign stable slots.
    let mut parents_of: BTreeMap<Option<Uuid>, Vec<Uuid>> = BTreeMap::new();
    let mut children_of: BTreeMap<Uuid, Vec<Option<Uuid>>> = BTreeMap::new();
    for e in &vis_edges {
        parents_of.entry(e.to_member_id).or_default().push(e.from_member_id);
        children_of.entry(e.from_member_id).or_default().push(e.to_member_id);
    }

    // Nodes with no outgoing parent_of edge remain anchored to their catalog placement.
    // Iteratively relax parents from their anchored/derived children.
    let mut changed = true;
    let max_iters = members.len().saturating_add(1);
    for _ in 0..max_iters {
        if !changed {
            break;
        }
        changed = false;
        for (&parent_id, targets) in &children_of {
            let Some(parent_member) = visible.get(&parent_id) else {
                continue;
            };
            let rel = cat.relationship(&parent_member.relationship);
            let mut best: Option<(i32, i32, String, i32)> = None;
            let mut tied_sides: BTreeSet<String> = BTreeSet::new();

            for &target in targets {
                let (generation, deg, side, base_slot) = match target {
                    None => {
                        let s = match rel.map(|r| r.side.as_str()) {
                            Some("paternal") => "paternal",
                            Some("maternal") => "maternal",
                            _ => match parent_member.sex_at_birth.as_deref() {
                                Some("male") => "paternal",
                                Some("female") => "maternal",
                                _ => "own",
                            },
                        };
                        let slot = match s {
                            "paternal" => 15,
                            "maternal" => 35,
                            _ => 25,
                        };
                        (-1, 1, s.to_string(), slot)
                    }
                    Some(child_id) => {
                        let Some(c) = out.get(&child_id) else {
                            continue;
                        };
                        let deg = if c.degree > 0 { c.degree + 1 } else { 0 };
                        let siblings = parents_of.get(&Some(child_id)).map(Vec::as_slice).unwrap_or(&[]);
                        let idx = siblings.iter().position(|&id| id == parent_id).unwrap_or(0);
                        let offset = match parent_member.sex_at_birth.as_deref() {
                            Some("male") => -4,
                            Some("female") => 4,
                            _ => {
                                if idx % 2 == 0 {
                                    -4
                                } else {
                                    4
                                }
                            }
                        };
                        (c.generation - 1, deg, c.side.clone(), c.slot + offset)
                    }
                };
                match &best {
                    None => {
                        tied_sides.insert(side.clone());
                        best = Some((generation, deg, side, base_slot));
                    }
                    Some((bg, _, _, _)) if generation.abs() < bg.abs() => {
                        tied_sides.clear();
                        tied_sides.insert(side.clone());
                        best = Some((generation, deg, side, base_slot));
                    }
                    Some((bg, _, _, _)) if generation.abs() == bg.abs() => {
                        tied_sides.insert(side);
                    }
                    _ => {}
                }
            }

            if let Some((generation, mut deg, mut side, slot)) = best {
                if tied_sides.len() > 1 {
                    side = "own".into();
                }
                if rel.is_some_and(|r| r.side == "partner") {
                    deg = 0;
                    side = "partner".into();
                }
                let same_gen = rel.is_some_and(|r| r.generation == generation);
                let next = DerivedPlacement {
                    generation,
                    degree: deg,
                    side,
                    slot,
                    union: if same_gen {
                        rel.and_then(|r| r.union.clone())
                    } else {
                        None
                    },
                    child_of: if same_gen {
                        rel.and_then(|r| r.child_of.clone())
                    } else {
                        None
                    },
                    derived: true,
                };
                if out.get(&parent_id) != Some(&next) {
                    out.insert(parent_id, next);
                    changed = true;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another system's note that starts like ours stays a note: only our extension sets a place.
    #[test]
    fn a_note_that_only_looks_like_our_birth_place_stays_a_note() {
        let mut m = MemberIn::new(Uuid::nil(), "MTH");
        read_member_notes(&mut m, &[json!({"text": "OwnHealth birth place: unknown"})]);
        assert_eq!(m.born_place, None);
        assert_eq!(m.notes.as_deref(), Some("OwnHealth birth place: unknown"));
    }

    #[test]
    fn our_birth_and_death_places_come_back_from_their_extensions() {
        let mut m = MemberIn::new(Uuid::nil(), "MTH");
        m.deceased = true;
        m.born_place = Some("Valdeluz".into());
        m.death_place = Some("Puerto Claro".into());
        m.notes = Some("A fictional note".into());
        let r = fhir(&m).expect("fhir");
        let mut back = MemberIn::new(Uuid::nil(), "MTH");
        read_member_notes(&mut back, r["note"].as_array().expect("notes"));
        assert_eq!(back.born_place.as_deref(), Some("Valdeluz"));
        assert_eq!(back.death_place.as_deref(), Some("Puerto Claro"));
        assert_eq!(back.notes.as_deref(), Some("A fictional note"));
    }

    /// One annotation with both place extensions and text of its own gives both places and keeps
    /// the text.
    #[test]
    fn an_annotation_with_both_places_and_its_own_text_keeps_all_three() {
        let mut m = MemberIn::new(Uuid::nil(), "MTH");
        read_member_notes(
            &mut m,
            &[json!({"text": "Fictional parish register", "extension": [
                {"url": BIRTH_PLACE_EXTENSION, "valueString": "Valdeluz"},
                {"url": DEATH_PLACE_EXTENSION, "valueString": "Puerto Claro"},
            ]})],
        );
        assert_eq!(m.born_place.as_deref(), Some("Valdeluz"));
        assert_eq!(m.death_place.as_deref(), Some("Puerto Claro"));
        assert_eq!(m.notes.as_deref(), Some("Fictional parish register"));
    }

    /// A note that reads like our age at death stays a note: only our extension sets the age.
    #[test]
    fn a_note_that_only_looks_like_our_age_at_death_stays_a_note() {
        let mut m = MemberIn::new(Uuid::nil(), "MTH");
        m.death_date = Some("2020".into());
        read_member_notes(&mut m, &[json!({"text": "OwnHealth age at death: 60"})]);
        assert_eq!(m.death_age, None);
        assert_eq!(m.notes.as_deref(), Some("OwnHealth age at death: 60"));
    }

    #[test]
    fn our_age_at_death_comes_back_from_its_extension() {
        let mut m = MemberIn::new(Uuid::nil(), "MTH");
        m.deceased = true;
        m.born_date = Some("1950".into());
        m.death_date = Some("2020".into());
        m.death_age = Some(69);
        let r = fhir(&m).expect("fhir");
        let mut back = MemberIn::new(Uuid::nil(), "MTH");
        back.death_date = Some("2020".into());
        read_member_notes(&mut back, r["note"].as_array().expect("notes"));
        assert_eq!(back.death_age, Some(69));
        assert_eq!(back.notes, None);
    }

    #[test]
    fn the_shipped_catalog_loads() {
        let cat = catalog().expect("catalog");
        assert!(
            cat.relationship("FTH")
                .is_some_and(|r| r.generation == -1 && r.degree == 1)
        );
        assert_eq!(cat.kind_for_code("22298006").map(|k| k.kind.as_str()), Some("mi"));
        assert!(cat.version.starts_with("relationships.yaml 0.1.0"));
    }

    #[test]
    fn the_loader_refuses_a_row_without_https_cite_or_a_language() {
        let cond = "version: 0.1.0\nrows:\n  - {kind: other, en: other, es: otra, de: andere, fr: autre, ca: altra, it: altra, pt: outra, short_en: o, short_es: o, short_de: o, short_fr: o, short_ca: o, short_it: o, short_pt: o, group: other, code: null, cite: \"https://x.example\"}\n";
        let row = |cite: &str, es: &str| {
            format!(
                "version: 0.1.0\nrows:\n  - {{code: FTH, en: father, es: \"{es}\", de: Vater, fr: père, ca: pare, it: padre, pt: pai, generation: -1, side: paternal, degree: 1, sex: male, slot: 1, union: parents, child_of: null, cite: \"{cite}\"}}\n"
            )
        };
        assert!(load(&row("https://a.example", "padre"), cond).is_ok());
        assert!(matches!(load(&row("http://a.example", "padre"), cond), Err(e) if e.contains("https")));
        assert!(matches!(load(&row("https://a.example", " "), cond), Err(e) if e.contains("es name")));
    }

    /// A condition cannot start later in life than the relative has lived: a living father born 68
    /// years ago with an onset at 99, or a mother who died at 60 with an onset at 75, is refused with
    /// both ages named. An onset at the current age, or with no birth or death known, is fine.
    #[test]
    fn an_onset_older_than_the_relative_is_refused() {
        let pid = Uuid::nil();
        let year = Utc::now().date_naive().year();
        let with_onset = |rel: &str, onset: i32| {
            let mut m = MemberIn::new(pid, rel);
            m.conditions = vec![FamilyCondition {
                kind: "mi".into(),
                onset_age: Some(onset),
                ..FamilyCondition::default()
            }];
            m
        };
        let mut father = with_onset("FTH", 99);
        father.born_year = Some(year - 68);
        let err = father.clone().normalized().expect_err("refused");
        assert!(
            err.to_string()
                .contains("onset_age 99 is above the relative's age (68)"),
            "{err}"
        );
        father.conditions[0].onset_age = Some(68);
        assert!(father.normalized().is_ok());

        let mut mother = with_onset("MTH", 75);
        mother.death_age = Some(60);
        assert!(matches!(mother.clone().normalized(), Err(e) if e.to_string().contains("(60)")));
        mother.conditions[0].onset_age = Some(59);
        assert!(mother.normalized().is_ok());

        // no birth and no death: nothing to compare with
        assert!(with_onset("FTH", 99).normalized().is_ok());

        // an item a release before this one held is approved as it came
        let mut held = with_onset("FTH", 99);
        held.born_year = Some(year - 68);
        held.queued_before_onset_limit = true;
        assert!(held.normalized().is_ok());
        // a correction that keeps the dates is still checked: only the held item is spared
        let mut kept = with_onset("FTH", 99);
        kept.born_year = Some(year - 68);
        kept.queued_before_dates = true;
        assert!(kept.normalized().is_err());
    }

    #[test]
    fn a_member_fills_sex_and_codes_and_refuses_bad_values() {
        let pid = Uuid::nil();
        let mut m = MemberIn::new(pid, "FTH");
        m.display_name = Some("  ".into());
        m.death_age = Some(64);
        m.conditions = vec![FamilyCondition {
            kind: "mi".into(),
            text: None,
            code_system: None,
            code: None,
            onset_age: Some(52),
            onset_approx: false,
            ..FamilyCondition::default()
        }];
        let n = m.clone().normalized().expect("valid");
        assert_eq!(n.display_name, None);
        assert_eq!(n.sex_at_birth.as_deref(), Some("male"));
        assert!(n.deceased);
        assert_eq!(n.conditions[0].code.as_deref(), Some("22298006"));
        let r = fhir(&n).expect("fhir");
        assert_eq!(r["deceasedAge"]["value"], 64);
        assert_eq!(r["condition"][0]["onsetAge"]["value"], 52);
        assert_eq!(r["relationship"]["coding"][0]["code"], "FTH");

        let mut bad = m.clone();
        bad.relationship = "XYZ".into();
        assert!(bad.normalized().is_err());
        let mut bad = m.clone();
        bad.conditions[0].kind = "other".into();
        assert!(matches!(bad.normalized(), Err(e) if e.to_string().contains("needs its text")));
        let mut bad = m;
        bad.born_year = Some(0);
        assert!(bad.normalized().is_err());
    }

    #[test]
    fn vital_dates_keep_their_precision_and_check_the_legacy_fields() {
        let mut m = MemberIn::new(Uuid::nil(), "GGRPRN");
        m.born_date = Some("1791-04".into());
        m.death_date = Some("1869-02-20".into());
        let row = m.clone().normalized().expect("valid dates");
        assert_eq!(row.born_year, Some(1791));
        assert_eq!(row.born_precision, Some(DatePrecision::Month));
        assert_eq!(row.death_precision, Some(DatePrecision::Day));
        assert_eq!(row.death_age, Some(77));
        assert!(row.deceased);
        for invalid in ["1791-4", "1791-04-31", "1791-00", "0000"] {
            m.born_date = Some(invalid.into());
            assert!(m.clone().normalized().is_err(), "accepted {invalid}");
        }
        m.born_date = Some("1791-04".into());
        m.born_precision = Some(DatePrecision::Day);
        assert!(m.clone().normalized().is_err());
        m.born_precision = None;
        m.born_year = Some(1792);
        assert!(m.clone().normalized().is_err());
        m.born_year = Some(1791);
        m.death_date = Some("1790".into());
        assert!(m.clone().normalized().is_err());
        m.death_date = Some("1869".into());
        assert_eq!(m.clone().normalized().expect("valid dates").death_age, None);
        m.death_age = Some(78);
        assert_eq!(m.clone().normalized().expect("valid dates").death_age, Some(78));
        m.death_age = Some(79);
        assert!(m.normalized().is_err());
    }

    fn fake_member(id: Uuid, rel: &str, sex: Option<&str>) -> Member {
        Member {
            id,
            profile_id: Uuid::nil(),
            relationship: rel.into(),
            display_name: None,
            sex_at_birth: sex.map(str::to_string),
            born_year: None,
            born_date: None,
            born_precision: None,
            born_place: None,
            death_date: None,
            death_precision: None,
            death_place: None,
            notes: None,
            deceased: false,
            death_age: None,
            conditions: Json(Vec::new()),
            sensitivity: Vec::new(),
            src_id: "src:test".into(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            recorded_at: Utc::now(),
            linked_profile_id: None,
            ancestor_id: None,
            restricted: false,
            ancestor_revision: None,
            revision_citation: RevisionCitation::default(),
            shared_sensitive: false,
        }
    }

    fn fake_edge(id: Uuid, from: Uuid, to: Option<Uuid>) -> FamilyEdge {
        FamilyEdge {
            id,
            profile_id: Uuid::nil(),
            from_member_id: from,
            to_member_id: to,
            relationship: EDGE_PARENT_OF.into(),
            src_id: "src:test".into(),
            accepted_by: "person".into(),
            status: "current".into(),
            status_reason: None,
            supersedes: None,
            recorded_at: Utc::now(),
        }
    }

    #[test]
    fn derive_placements_keeps_flat_pedigrees_and_derives_deeper_ancestors() {
        let cat = catalog().expect("catalog");
        let pgpa = Uuid::new_v4();
        let ggpa = Uuid::new_v4();
        let gggpa = Uuid::new_v4();
        let unlinked = Uuid::new_v4();
        let members = vec![
            fake_member(pgpa, "PGRFTH", Some("male")),
            fake_member(ggpa, "PRN", Some("male")),
            fake_member(gggpa, "PRN", Some("female")),
            fake_member(unlinked, "MAUNT", Some("female")),
        ];

        // Without edges, every relative keeps its exact catalog placement.
        let flat = derive_placements(&members, &[], cat);
        assert_eq!(flat[&pgpa].generation, -2);
        assert_eq!(flat[&pgpa].union.as_deref(), Some("pgp"));
        assert!(!flat[&pgpa].derived);
        assert_eq!(flat[&ggpa].generation, -1);

        // With parent_of edges, great-grandparent (-3, degree 3, paternal) and great-great-grandparent
        // (-4, degree 4, paternal) are derived while unlinked relatives stay untouched.
        let edges = vec![
            fake_edge(Uuid::new_v4(), ggpa, Some(pgpa)),
            fake_edge(Uuid::new_v4(), gggpa, Some(ggpa)),
        ];
        let deep = derive_placements(&members, &edges, cat);
        assert_eq!(
            (deep[&pgpa].generation, deep[&pgpa].degree, deep[&pgpa].side.as_str()),
            (-2, 2, "paternal")
        );
        assert_eq!(
            (deep[&ggpa].generation, deep[&ggpa].degree, deep[&ggpa].side.as_str()),
            (-3, 3, "paternal")
        );
        assert!(deep[&ggpa].derived && deep[&ggpa].union.is_none());
        assert_eq!(
            (deep[&gggpa].generation, deep[&gggpa].degree, deep[&gggpa].side.as_str()),
            (-4, 4, "paternal")
        );
        assert_eq!(
            (
                deep[&unlinked].generation,
                deep[&unlinked].degree,
                deep[&unlinked].side.as_str()
            ),
            (-1, 2, "maternal")
        );
        assert!(!deep[&unlinked].derived);

        // Hidden-branch isolation: if pgpa is omitted from visible members, ggpa does not inherit paternal/-3.
        let visible_without_pgpa = vec![
            fake_member(ggpa, "PRN", Some("male")),
            fake_member(gggpa, "PRN", Some("female")),
        ];
        let masked = derive_placements(&visible_without_pgpa, &edges, cat);
        assert_eq!((masked[&ggpa].generation, masked[&ggpa].side.as_str()), (-1, "own"));
        assert_eq!((masked[&gggpa].generation, masked[&gggpa].side.as_str()), (-2, "own"));
    }

    /// Which moved edges drop never depends on the order they are read in (#328 review round 5,
    /// Gemini 5): from an acyclic profile, a new cycle runs through exactly one moved edge, so each
    /// edge's fate is decided by the graph alone. Every order of the moving edges gives each the
    /// same outcome.
    #[test]
    fn the_edges_an_adoption_drops_do_not_depend_on_their_order() {
        let [old, new, a, b, c, d] = std::array::from_fn(|_| Uuid::new_v4());
        let key = |f: Uuid, t: Uuid| (Uuid::new_v4(), f, Some(t), EDGE_PARENT_OF.to_string());
        // the new member is a's parent, a is b's parent; d is the new member's parent
        let graph = vec![key(new, a), key(a, b), key(d, new)];
        let rows = [
            fake_edge(Uuid::new_v4(), b, Some(old)), // b -> new closes new -> a -> b -> new
            fake_edge(Uuid::new_v4(), old, Some(d)), // new -> d closes d -> new
            fake_edge(Uuid::new_v4(), old, Some(c)), // moves
            fake_edge(Uuid::new_v4(), old, Some(a)), // the new member holds it already
        ];
        let fate = |order: &[usize]| {
            let picked: Vec<FamilyEdge> = order.iter().map(|&i| rows[i].clone()).collect();
            let mut out: Vec<(Uuid, bool)> = edge_moves(graph.clone(), &picked, old, new)
                .into_iter()
                .zip(&picked)
                .map(|(m, e)| (e.id, matches!(m, EdgeMove::Dropped)))
                .collect();
            out.sort();
            out
        };
        let first = fate(&[0, 1, 2, 3]);
        let dropped: Vec<Uuid> = first.iter().filter(|(_, d)| *d).map(|(id, _)| *id).collect();
        let mut want = vec![rows[0].id, rows[1].id];
        want.sort();
        assert_eq!(dropped, want, "the edges that close a cycle with the graph");
        let mut order = [0, 1, 2, 3];
        let mut differ = Vec::new();
        permute(&mut order, 0, &mut |o| {
            if fate(o) != first {
                differ.push(o.to_vec());
            }
        });
        assert!(differ.is_empty(), "the order decided which edges drop: {differ:?}");
    }

    /// Every way moving an edge can end, each named (#328 review round 15): only an edge the new
    /// member already holds merges silently; a direct link between the two versions, either way,
    /// and an edge that closes a cycle are drops, so an adoption reports them and a link drawn after
    /// its preview changes its digest.
    #[test]
    fn only_a_duplicate_edge_merges_and_every_other_lost_edge_is_a_drop() {
        let [old, new, a, b, c] = std::array::from_fn(|_| Uuid::new_v4());
        let key = |f: Uuid, t: Uuid| (Uuid::new_v4(), f, Some(t), EDGE_PARENT_OF.to_string());
        // the new member is a's parent, a is b's parent
        let graph = vec![key(new, a), key(a, b)];
        let cases = [
            ("moves", fake_edge(Uuid::new_v4(), old, Some(c)), "moved"),
            ("moves with no other end", fake_edge(Uuid::new_v4(), old, None), "moved"),
            (
                "the new member holds it",
                fake_edge(Uuid::new_v4(), old, Some(a)),
                "merged",
            ),
            ("old -> new", fake_edge(Uuid::new_v4(), old, Some(new)), "dropped"),
            ("new -> old", fake_edge(Uuid::new_v4(), new, Some(old)), "dropped"),
            ("closes a cycle", fake_edge(Uuid::new_v4(), b, Some(old)), "dropped"),
        ];
        for (name, row, want) in cases {
            let got = match edge_moves(graph.clone(), std::slice::from_ref(&row), old, new)[0] {
                EdgeMove::Moved { .. } => "moved",
                EdgeMove::Merged => "merged",
                EdgeMove::Dropped => "dropped",
            };
            assert_eq!(got, want, "{name}");
        }
    }

    fn permute(items: &mut [usize], k: usize, visit: &mut dyn FnMut(&[usize])) {
        if k == items.len() {
            visit(items);
            return;
        }
        for i in k..items.len() {
            items.swap(k, i);
            permute(items, k + 1, visit);
            items.swap(k, i);
        }
    }

    #[test]
    fn would_cycle_rejects_self_and_ancestor_loops() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let edges = vec![(e1, a, Some(b)), (e2, b, Some(c))];
        assert!(would_cycle(&edges, a, Some(a), None));
        assert!(would_cycle(&edges, c, Some(a), None));
        assert!(!would_cycle(&edges, a, Some(c), None));
        assert!(!would_cycle(&edges, c, None, None));
        // Replacing e1 with b -> a is allowed when e1 is ignored.
        assert!(!would_cycle(&edges, b, Some(a), Some(e1)));
    }

    #[test]
    fn clearing_death_date_bounds_or_drops_inherited_death_age() {
        let profile = Uuid::new_v4();

        // Born 2000 with death_date cleared cannot inherit age 80 (would imply death in 2080+).
        let mut moved_birth = MemberIn::new(profile, "GGRFTH");
        moved_birth.born_year = Some(2000);
        moved_birth.deceased = true;
        let normalized = moved_birth
            .normalized_with_recorded_death_age(Some(80))
            .expect("valid member");
        assert_eq!(normalized.death_age, None);

        // Marking the relative living drops the inherited age instead of flipping deceased back to true.
        let mut living = MemberIn::new(profile, "GGRFTH");
        living.born_year = Some(1900);
        living.deceased = false;
        let normalized = living
            .normalized_with_recorded_death_age(Some(80))
            .expect("valid member");
        assert!(!normalized.deceased);
        assert_eq!(normalized.death_age, None);

        // An inherited age still possible between earliest birth and today is kept.
        let mut plausible = MemberIn::new(profile, "GGRFTH");
        plausible.born_year = Some(1920);
        plausible.deceased = true;
        let normalized = plausible
            .normalized_with_recorded_death_age(Some(80))
            .expect("valid member");
        assert_eq!(normalized.death_age, Some(80));
    }

    #[test]
    fn explicit_death_age_must_not_exceed_age_since_birth() {
        let profile = Uuid::new_v4();

        let mut impossible = MemberIn::new(profile, "GGRFTH");
        impossible.born_year = Some(2000);
        impossible.death_age = Some(80);
        let err = impossible
            .normalized()
            .expect_err("explicit death_age 80 for born_year 2000 must fail");
        assert!(matches!(err, Error::Invalid(_)), "{err:?}");

        let mut plausible = MemberIn::new(profile, "GGRFTH");
        plausible.born_year = Some(1920);
        plausible.death_age = Some(80);
        let ok = plausible.normalized().expect("plausible explicit death_age");
        assert_eq!(ok.death_age, Some(80));
        assert!(ok.deceased);
    }

    #[test]
    fn a_correction_keeps_stored_dates_the_years_since_birth_rule_out() {
        let profile = Uuid::new_v4();
        // 1.0.4 stored this from a file: born 2000, died at 80, no death date.
        let mut old = fake_member(Uuid::new_v4(), "FTH", Some("male"));
        (old.born_year, old.born_date, old.born_precision) =
            (Some(2000), Some("2000".into()), Some(DatePrecision::Year));
        (old.deceased, old.death_age) = (true, Some(80));
        let mut same = MemberIn::new(profile, "FTH");
        (same.born_year, same.deceased, same.notes) = (Some(2000), true, Some("Checked.".into()));

        // every field sent again, as REST does
        let mut resent = same.clone();
        resent.death_age = Some(80);
        let kept = resent
            .normalized_correction(Some(&old), None)
            .expect("the stored dates");
        assert_eq!(
            (kept.born_year, kept.death_age, kept.deceased),
            (Some(2000), Some(80), true)
        );
        // the age left out and kept from the stored version, as MCP does
        let kept = same
            .clone()
            .normalized_correction(Some(&old), Some(80))
            .expect("the stored dates");
        assert_eq!(kept.death_age, Some(80));
        // a version stored with the flag checks again as stored
        assert_eq!(
            kept.clone().normalized().expect("stored as checked").death_age,
            Some(80)
        );

        // a correction that changes a date field is checked in full
        let mut moved = same.clone();
        (moved.born_year, moved.death_age) = (Some(2001), Some(80));
        assert!(moved.normalized_correction(Some(&old), None).is_err());
        let mut aged = same.clone();
        aged.death_age = Some(81);
        assert!(aged.normalized_correction(Some(&old), None).is_err());
        let mut dated = same.clone();
        (dated.death_date, dated.death_age) = (Some("2020".into()), Some(80));
        assert!(dated.normalized_correction(Some(&old), None).is_err());
        // and so is a new relative, or one whose stored version the caller may not read
        let mut fresh = same.clone();
        fresh.death_age = Some(80);
        assert!(fresh.clone().normalized_correction(None, None).is_err());
        assert!(fresh.normalized().is_err());
    }

    #[test]
    fn only_a_visible_stored_version_keeps_the_stated_deceased_flag() {
        let profile = Uuid::new_v4();
        let mut old = fake_member(Uuid::new_v4(), "FTH", Some("male"));
        old.conditions = Json(vec![FamilyCondition {
            kind: "mi".into(),
            contributed_to_death: Some(true),
            ..FamilyCondition::default()
        }]);
        assert!(old.keeps_stated_deceased());
        let mut next = MemberIn::new(profile, "FTH");
        next.conditions = old.conditions.0.clone();
        let living = next.clone().normalized_correction(Some(&old), None).expect("valid");
        assert!(!living.deceased);
        let hidden = next.normalized_correction(None, None).expect("valid");
        assert!(hidden.deceased, "a hidden version does not decide the flag");
    }
}
