//! The local facts our FHIR export carries beside each resource, and how the import reads them back.
//!
//! A stored resource is what a source sent or what a builder wrote; the typed columns beside it can
//! say more (a privacy label set by the person, a supplement's separate strength and ingredient).
//! Each such field is defined here once: [`annotate`] writes it onto the exported resource and the
//! matching reader takes it back on import, so an archive moved into another profile keeps it.

use serde_json::{Map, Value, json};

use crate::family::SENSITIVITY_TAG;
use crate::observations::SENSITIVITY;

pub const ACT_CODE: &str = "http://terminology.hl7.org/CodeSystem/v3-ActCode";

/// The typed fields of a medicine or supplement: `kind`, `name`, `strength`, `ingredient`.
pub const MEDICATION_EXTENSION: &str = "urn:ownhealth:medication";

/// Marks an exported FHIR `referenceRange` whose stored basis was explicitly unitless (`unit: None`)
/// beside a unit-bearing value, so reimport does not substitute the value's unit.
pub const REF_BASIS_UNITLESS_EXTENSION: &str = "urn:ownhealth:ref-basis-unitless";

/// Marks an exported FHIR `referenceRange` whose stored basis was inactive (`inactive: true`, e.g.
/// evidence-only after an archive analyte change or endpoint scale conflict), so reimport keeps it
/// inactive instead of re-judging against the retained text.
pub const REF_BASIS_INACTIVE_EXTENSION: &str = "urn:ownhealth:ref-basis-inactive";

/// Carries the printed range text of an evidence-only (`inactive`) `referenceRange` inside an
/// extension rather than `referenceRange.text`, so an older importer that ignores our extensions
/// has no text or numeric bounds to judge from while our importer still restores the evidence.
pub const REF_BASIS_INACTIVE_TEXT_EXTENSION: &str = "urn:ownhealth:ref-basis-inactive-text";

/// The HL7 v3-ActCode label external readers understand for one of our sensitivity tags. HL7 SEX
/// covers sexual and reproductive health; our exact tag rides in `meta.tag` beside it.
pub fn hl7_label(tag: &str) -> Option<&'static str> {
    match tag {
        "mental_health" => Some("PSY"),
        "sexual_health" | "reproductive" => Some("SEX"),
        _ => None,
    }
}

fn entries<'a>(meta: &'a Map<String, Value>, key: &str) -> impl Iterator<Item = &'a Value> {
    meta.get(key).and_then(Value::as_array).into_iter().flatten()
}

fn has(meta: &Map<String, Value>, key: &str, system: &str, code: &str) -> bool {
    entries(meta, key).any(|e| e["system"] == system && e["code"] == code)
}

fn push(meta: &mut Map<String, Value>, key: &str, entry: Value) {
    match meta.get_mut(key) {
        Some(Value::Array(a)) => a.push(entry),
        _ => {
            meta.insert(key.into(), Value::Array(vec![entry]));
        }
    }
}

/// Add each local sensitivity to `meta` as an HL7 security label and as our exact tag. Labels the
/// resource already carries stay; nothing is added twice.
pub fn label_sensitivity(meta: &mut Map<String, Value>, sensitivity: &[String]) {
    let mut tags: Vec<&str> = sensitivity.iter().map(String::as_str).collect();
    tags.sort_unstable();
    tags.dedup();
    let mut labels: Vec<&str> = tags.iter().filter_map(|t| hl7_label(t)).collect();
    labels.sort_unstable();
    labels.dedup();
    for code in labels {
        if !has(meta, "security", ACT_CODE, code) {
            push(meta, "security", json!({"system": ACT_CODE, "code": code}));
        }
    }
    for tag in tags {
        if !has(meta, "tag", SENSITIVITY_TAG, tag) {
            push(meta, "tag", json!({"system": SENSITIVITY_TAG, "code": tag}));
        }
    }
}

/// Our exact sensitivity tags on a resource, and any code under our tag system we do not know (a
/// newer export, or a hand edit): the caller holds those for a person instead of guessing. A shared
/// relative's generic restriction (`family::RESTRICTED`) is in neither list on a FamilyMemberHistory:
/// it is known there, it names no category, and `family::restricted` reads it. On any other resource
/// it is unknown, so the resource is held instead of landing with no label.
pub fn exported_sensitivity(resource: &Value) -> (Vec<String>, Vec<String>) {
    let mut known = Vec::new();
    let mut unknown = Vec::new();
    let tags = resource
        .get("meta")
        .and_then(|m| m.get("tag"))
        .and_then(Value::as_array);
    for t in tags.into_iter().flatten().filter(|t| t["system"] == SENSITIVITY_TAG) {
        let code = t["code"].as_str().unwrap_or_default().to_string();
        if code == crate::family::RESTRICTED && resource["resourceType"] == "FamilyMemberHistory" {
            continue;
        }
        let bucket = if SENSITIVITY.contains(&code.as_str()) {
            &mut known
        } else {
            &mut unknown
        };
        if !bucket.contains(&code) {
            bucket.push(code);
        }
    }
    (known, unknown)
}

/// The typed fields of a medicine as our export wrote them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalMedication {
    pub kind: String,
    pub name: String,
    pub strength: Option<String>,
    pub ingredient: Option<String>,
}

fn row_text(row: &Map<String, Value>, key: &str) -> Option<String> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
}

/// Write the medicine's typed fields as one extension, replacing any an earlier export left in a
/// re-imported resource. The display name the resource shows external readers stays as it is.
fn annotate_medication(res: &mut Map<String, Value>, row: &Map<String, Value>) {
    let Some(name) = row_text(row, "name") else {
        return;
    };
    let mut parts = vec![
        json!({"url": "kind", "valueCode": row_text(row, "kind").unwrap_or_else(|| "medication".into())}),
        json!({"url": "name", "valueString": name}),
    ];
    for key in ["strength", "ingredient"] {
        if let Some(v) = row_text(row, key) {
            parts.push(json!({"url": key, "valueString": v}));
        }
    }
    let mut ext: Vec<Value> = res
        .get("extension")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| e["url"] != MEDICATION_EXTENSION)
        .cloned()
        .collect();
    ext.push(json!({"url": MEDICATION_EXTENSION, "extension": parts}));
    res.insert("extension".into(), Value::Array(ext));
}

/// The typed fields our export wrote on a MedicationStatement, if it carries them with a name.
pub fn exported_medication(resource: &Value) -> Option<LocalMedication> {
    let ext = resource
        .get("extension")
        .and_then(Value::as_array)?
        .iter()
        .find(|e| e["url"] == MEDICATION_EXTENSION)?;
    let part = |url: &str, key: &str| {
        ext.get("extension")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|p| p["url"] == url)
            .and_then(|p| p.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
    };
    let kind = part("kind", "valueCode").filter(|k| k == "medication" || k == "supplement");
    Some(LocalMedication {
        kind: kind.unwrap_or_else(|| "medication".into()),
        name: part("name", "valueString")?,
        strength: part("strength", "valueString"),
        ingredient: part("ingredient", "valueString"),
    })
}

/// Put every local fact of a stored row of `table` on its exported resource. `row` is the row's
/// columns (without `fhir`). Call it before the lifecycle tag is appended, which stays last.
pub fn annotate(table: &str, row: &Map<String, Value>, res: &mut Map<String, Value>) {
    // A stored row's own labels, written as they are; a shared relative's restriction is the
    // family export's. gate: labels
    let sensitivity: Vec<String> = row
        .get("sensitivity")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect();
    // gate: labels, the same labels, only written when there are any
    if !sensitivity.is_empty() {
        let mut meta = match res.get("meta") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        label_sensitivity(&mut meta, &sensitivity);
        res.insert("meta".into(), Value::Object(meta));
    }
    // The archive starts with the stored resource, even for legacy rows and outside sources.
    // Omit impossible numbers only in the export copy, keeping other protocol details intact.
    if table == "immunization"
        && let Some(Value::Array(protocols)) = res.get_mut("protocolApplied")
    {
        protocols.retain_mut(|protocol| {
            let Some(fields) = protocol.as_object_mut() else {
                return true;
            };
            if fields
                .get("doseNumberPositiveInt")
                .is_some_and(|dose| !dose.as_i64().is_some_and(crate::records::valid_dose_number))
            {
                fields.shift_remove("doseNumberPositiveInt");
                return !fields.is_empty();
            }
            true
        });
        if protocols.is_empty() {
            res.shift_remove("protocolApplied");
        }
    }
    if table == "medication_statement" {
        annotate_medication(res, row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn sensitivity_round_trips_through_the_meta_it_writes() {
        let mut res = Map::new();
        let r = row(json!({"sensitivity": ["reproductive", "mental_health"]}));
        annotate("condition", &r, &mut res);
        annotate("condition", &r, &mut res);
        let res = Value::Object(res);
        assert_eq!(res["meta"]["security"].as_array().map(Vec::len), Some(2));
        assert_eq!(res["meta"]["tag"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            exported_sensitivity(&res),
            (vec!["mental_health".into(), "reproductive".into()], vec![])
        );
    }

    #[test]
    fn a_received_label_stays_beside_ours() {
        let mut res = row(json!({"meta": {"security": [{"system": ACT_CODE, "code": "HIV"}]}}));
        annotate("condition", &row(json!({"sensitivity": ["mental_health"]})), &mut res);
        let codes: Vec<&str> = res["meta"]["security"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["code"].as_str())
            .collect();
        assert_eq!(codes, ["HIV", "PSY"]);
    }

    #[test]
    fn an_unknown_tag_of_ours_is_reported_not_dropped() {
        let res = json!({"meta": {"tag": [{"system": SENSITIVITY_TAG, "code": "genetic"}]}});
        assert_eq!(exported_sensitivity(&res), (vec![], vec!["genetic".into()]));
    }

    #[test]
    fn a_shared_relatives_restriction_is_neither_a_label_nor_unknown() {
        let mut res = json!({"resourceType": "FamilyMemberHistory"});
        crate::family::mark_restricted(&mut res);
        assert!(
            crate::family::restricted(&res),
            "positive control: the restriction is there"
        );
        assert_eq!(exported_sensitivity(&res), (vec![], vec![]));
        // on any other resource the restriction names nothing this version can place
        for kind in ["Observation", "Condition", "Bundle"] {
            let mut other = json!({"resourceType": kind});
            crate::family::mark_restricted(&mut other);
            assert_eq!(
                exported_sensitivity(&other),
                (vec![], vec![crate::family::RESTRICTED.to_string()]),
                "{kind}"
            );
        }
    }

    #[test]
    fn medication_fields_round_trip_and_replace_an_earlier_export() {
        let mut res = row(json!({"extension": [{"url": MEDICATION_EXTENSION, "extension": []}, {"url": "x"}]}));
        let r = row(json!({"kind": "supplement", "name": "Blend 7", "strength": "10 mg", "ingredient": "magnesium"}));
        annotate("medication_statement", &r, &mut res);
        let res = Value::Object(res);
        assert_eq!(res["extension"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            exported_medication(&res),
            Some(LocalMedication {
                kind: "supplement".into(),
                name: "Blend 7".into(),
                strength: Some("10 mg".into()),
                ingredient: Some("magnesium".into()),
            })
        );
    }
}
