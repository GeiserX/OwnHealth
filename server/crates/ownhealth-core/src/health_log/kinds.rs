//! The health log record kinds. Each one is a [`KindSpec`] and a migration; the shared engine in
//! the parent module does the rest.

use serde_json::{Map, Value, json};

use super::{Field, KindSpec, LinkTarget, Ty};
use crate::error::{Error, Result};

/// Every health log kind, in the order the app lists them.
pub static KINDS: &[&KindSpec] = &[DOSE_EVENT, SYMPTOM_EPISODE];

/// The text of a FHIR CodeableConcept: its text, else its first coding's display or code.
pub fn concept_text(concept: &Value) -> Option<String> {
    concept["text"]
        .as_str()
        .or_else(|| {
            concept["coding"]
                .as_array()?
                .iter()
                .find_map(|c| c["display"].as_str().or_else(|| c["code"].as_str()))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn text_concept(text: &Value) -> Value {
    json!({"text": text})
}

fn put(out: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value.filter(|v| !v.is_null()) {
        out.insert(key.into(), value);
    }
}

fn some(row: &Map<String, Value>, key: &str) -> Option<Value> {
    row.get(key).filter(|v| !v.is_null()).cloned()
}

fn extension_value<'a>(resource: &'a Value, url: &str, key: &str) -> Option<&'a Value> {
    resource["extension"]
        .as_array()?
        .iter()
        .find(|e| e["url"] == url)
        .and_then(|e| e.get(key))
}

// ------------------------------------------------------------- dose_event --

pub const DOSE_STATES: &[&str] = &["taken", "skipped", "unknown"];

/// The time a dose was due, carried on the exported MedicationAdministration.
pub const SCHEDULED_AT_URL: &str = "urn:ownhealth:fhir:scheduled-at";

const OCCURRED_AT_URL: &str = "urn:ownhealth:fhir:occurred-at";

pub const DOSE_EVENT: &KindSpec = &KindSpec {
    kind: "dose_event",
    table: "dose_event",
    lock_row: "select id from dose_event where id = $1 for update",
    path: "dose-events",
    fields: &[
        Field::opt(
            "course_id",
            Ty::Link(LinkTarget {
                table: "medication_statement",
                mcp_kind: Some("medication"),
                copy: Some(("name", "medicine")),
            }),
        ),
        Field::opt("medicine", Ty::Text(500)),
        Field::req("dose_state", Ty::Enum(DOSE_STATES)),
        Field::opt("scheduled_at", Ty::DateTime),
        Field::opt("occurred_at", Ty::DateTime),
        Field::opt("dose", Ty::Number { min: Some(0.0) }),
        Field::opt("unit", Ty::Text(50)),
        Field::opt("route", Ty::Text(100)),
        Field::opt("reason", Ty::Text(500)),
        Field::opt("note", Ty::Text(4000)),
    ],
    title_field: "medicine",
    when_fields: &["occurred_at", "scheduled_at"],
    forced_labels: &[],
    check: dose_check,
    fhir_type: "MedicationAdministration",
    fhir_marker: None,
    to_fhir: dose_to_fhir,
    from_fhir: dose_from_fhir,
};

fn dose_check(f: &Map<String, Value>) -> Result<()> {
    let has = |k: &str| f.get(k).is_some_and(|v| !v.is_null());
    if !has("course_id") && !has("medicine") {
        return Err(Error::Invalid("medicine: required when course_id is not given".into()));
    }
    if !has("scheduled_at") && !has("occurred_at") {
        return Err(Error::Invalid(
            "occurred_at: required when scheduled_at is not given (when the dose was due or taken)".into(),
        ));
    }
    if has("dose") && !has("unit") {
        return Err(Error::Invalid(
            "unit: required with dose (for example tablet, mg or mL)".into(),
        ));
    }
    if f["dose_state"] == "taken" && !has("occurred_at") {
        return Err(Error::Invalid("occurred_at: required for a dose that was taken".into()));
    }
    Ok(())
}

fn dose_to_fhir(row: &Map<String, Value>) -> Value {
    let state = row.get("dose_state").and_then(Value::as_str).unwrap_or("unknown");
    let mut out = Map::new();
    out.insert(
        "status".into(),
        json!(match state {
            "taken" => "completed",
            "skipped" => "not-done",
            _ => "unknown",
        }),
    );
    put(
        &mut out,
        "medicationCodeableConcept",
        some(row, "medicine").map(|m| text_concept(&m)),
    );
    put(
        &mut out,
        "effectiveDateTime",
        some(row, "occurred_at").or_else(|| some(row, "scheduled_at")),
    );
    let mut extensions = Vec::new();
    if let Some(scheduled) = some(row, "scheduled_at") {
        extensions.push(json!({"url": SCHEDULED_AT_URL, "valueDateTime": scheduled}));
    }
    if state != "taken"
        && let Some(occurred) = some(row, "occurred_at")
    {
        extensions.push(json!({"url": OCCURRED_AT_URL, "valueDateTime": occurred}));
    }
    if !extensions.is_empty() {
        out.insert("extension".into(), Value::Array(extensions));
    }
    if let Some(reason) = some(row, "reason") {
        let key = if state == "skipped" {
            "statusReason"
        } else {
            "reasonCode"
        };
        out.insert(key.into(), json!([text_concept(&reason)]));
    }
    let mut dosage = Map::new();
    if let Some(dose) = some(row, "dose") {
        dosage.insert("dose".into(), json!({"value": dose, "unit": some(row, "unit")}));
    }
    put(&mut dosage, "route", some(row, "route").map(|r| text_concept(&r)));
    if !dosage.is_empty() {
        out.insert("dosage".into(), Value::Object(dosage));
    }
    put(&mut out, "note", some(row, "note").map(|n| json!([{"text": n}])));
    if let Some(course) = some(row, "course_id") {
        out.insert(
            "supportingInformation".into(),
            json!([{"reference": format!("MedicationStatement/{}", course.as_str().unwrap_or_default())}]),
        );
    }
    Value::Object(out)
}

fn dose_from_fhir(r: &Value) -> std::result::Result<Map<String, Value>, String> {
    let state = match r["status"].as_str() {
        Some("completed") => "taken",
        Some("not-done") => "skipped",
        Some("unknown") => "unknown",
        Some("entered-in-error") => return Err("entered in error".into()),
        Some(other) => return Err(format!("status {other} is not a dose that happened or was skipped")),
        None => return Err("no status".into()),
    };
    let medicine = concept_text(&r["medicationCodeableConcept"])
        .or_else(|| r["medicationReference"]["display"].as_str().map(ToOwned::to_owned));
    let effective = r["effectiveDateTime"]
        .as_str()
        .or_else(|| r["effectivePeriod"]["start"].as_str())
        .map(ToOwned::to_owned);
    let scheduled = extension_value(r, SCHEDULED_AT_URL, "valueDateTime")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    // An external not-done usually has an effective time but no OwnHealth extension.
    // Never display that timestamp as a time the person took the medicine.
    let (occurred, scheduled) =
        if let Some(at) = extension_value(r, OCCURRED_AT_URL, "valueDateTime").and_then(Value::as_str) {
            (Some(at.to_owned()), scheduled)
        } else if state == "taken" {
            (effective, scheduled)
        } else {
            (None, scheduled.or(effective))
        };
    let reason = r[if state == "skipped" {
        "statusReason"
    } else {
        "reasonCode"
    }]
    .as_array()
    .and_then(|a| a.first())
    .and_then(concept_text);
    let dosage = &r["dosage"];
    let mut out = Map::new();
    out.insert("dose_state".into(), json!(state));
    put(&mut out, "medicine", medicine.map(Value::String));
    put(&mut out, "occurred_at", occurred.map(Value::String));
    put(&mut out, "scheduled_at", scheduled.map(Value::String));
    put(&mut out, "dose", dosage["dose"].get("value").cloned());
    put(
        &mut out,
        "unit",
        dosage["dose"]["unit"]
            .as_str()
            .or_else(|| dosage["dose"]["code"].as_str())
            .map(|u| json!(u)),
    );
    put(&mut out, "route", concept_text(&dosage["route"]).map(Value::String));
    put(&mut out, "reason", reason.map(Value::String));
    put(
        &mut out,
        "note",
        r["note"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|n| n["text"].as_str())
            .map(|n| json!(n)),
    );
    Ok(out)
}

// --------------------------------------------------------- symptom_episode --

pub const SYMPTOM_EPISODE: &KindSpec = &KindSpec {
    kind: "symptom_episode",
    table: "symptom_episode",
    lock_row: "select id from symptom_episode where id = $1 for update",
    path: "symptom-episodes",
    fields: &[
        Field::req("symptom", Ty::Text(500)),
        Field::opt("started_on", Ty::Date),
        Field::opt("started_at", Ty::DateTime),
        Field::opt("ended_on", Ty::Date),
        Field::opt("ended_at", Ty::DateTime),
        Field::opt("site", Ty::Text(200)),
        Field::opt("intensity", Ty::Int { min: 0, max: 10 }),
        Field::opt("scale", Ty::Text(100)),
        Field::opt("triggers", Ty::TextList { items: 20, len: 200 }),
        Field::opt(
            "condition_id",
            Ty::Link(LinkTarget {
                table: "condition",
                mcp_kind: Some("condition"),
                copy: None,
            }),
        ),
        // The cycle table requires reproductive sensitivity. Its browser-only view uses
        // read:records plus read:sensitive on the same grant, just like labelled episodes.
        Field::opt(
            "cycle_entry_id",
            Ty::Link(LinkTarget {
                table: "cycle_entry",
                mcp_kind: None,
                copy: None,
            }),
        ),
        Field::opt("note", Ty::Text(4000)),
    ],
    title_field: "symptom",
    when_fields: &["started_at", "started_on"],
    forced_labels: &[],
    check: symptom_check,
    fhir_type: "Observation",
    fhir_marker: Some("symptom_episode"),
    to_fhir: symptom_to_fhir,
    from_fhir: symptom_from_fhir,
};

fn symptom_check(f: &Map<String, Value>) -> Result<()> {
    if f["started_on"].is_null() == f["started_at"].is_null() {
        return Err(Error::Invalid(
            "started_on: provide exactly one of started_on or started_at".into(),
        ));
    }
    if !f["ended_on"].is_null() && !f["ended_at"].is_null() {
        return Err(Error::Invalid(
            "ended_on: provide only one of ended_on or ended_at".into(),
        ));
    }
    // Compare instants with their offsets. With only a date on either side, compare UTC
    // calendar days so the decision stays the same after a timestamptz round trip.
    let instant = |key: &str| f[key].as_str().and_then(|s| crate::pyjson::parse_datetime(s).ok());
    let day = |key: &str| f[key].as_str().and_then(|s| s.parse::<chrono::NaiveDate>().ok());
    let start = instant("started_at");
    let end = instant("ended_at");
    let backwards = match (start, end) {
        (Some(a), Some(b)) => b < a,
        _ => {
            let a = day("started_on").or_else(|| start.map(|v| v.naive_utc().date()));
            let b = day("ended_on").or_else(|| end.map(|v| v.naive_utc().date()));
            a.zip(b).is_some_and(|(a, b)| b < a)
        }
    };
    if backwards {
        let field = if end.is_some() { "ended_at" } else { "ended_on" };
        return Err(Error::Invalid(format!("{field}: must not be before the start")));
    }
    Ok(())
}

const SCALE_URL: &str = "urn:ownhealth:fhir:symptom-scale";
const TRIGGER_URL: &str = "urn:ownhealth:fhir:symptom-trigger";

fn symptom_to_fhir(row: &Map<String, Value>) -> Value {
    let mut period = Map::new();
    put(
        &mut period,
        "start",
        some(row, "started_at").or_else(|| some(row, "started_on")),
    );
    put(
        &mut period,
        "end",
        some(row, "ended_at").or_else(|| some(row, "ended_on")),
    );
    let mut out = Map::new();
    out.insert("status".into(), json!("final"));
    out.insert(
        "category".into(),
        json!([{"coding": [{"system": super::RECORD_KIND_SYSTEM, "code": SYMPTOM_EPISODE.kind}]}]),
    );
    out.insert("code".into(), text_concept(&row["symptom"]));
    out.insert("effectivePeriod".into(), Value::Object(period));
    put(&mut out, "bodySite", some(row, "site").map(|s| text_concept(&s)));
    put(&mut out, "valueInteger", some(row, "intensity"));
    put(&mut out, "note", some(row, "note").map(|n| json!([{"text": n}])));
    let mut extensions = Vec::new();
    if let Some(scale) = some(row, "scale") {
        extensions.push(json!({"url": SCALE_URL, "valueString": scale}));
    }
    if let Some(triggers) = row.get("triggers").and_then(Value::as_array) {
        for trigger in triggers {
            extensions.push(json!({"url": TRIGGER_URL, "valueString": trigger}));
        }
    }
    if !extensions.is_empty() {
        out.insert("extension".into(), Value::Array(extensions));
    }
    Value::Object(out)
}

fn symptom_from_fhir(r: &Value) -> std::result::Result<Map<String, Value>, String> {
    match r["status"].as_str() {
        Some("final" | "amended" | "corrected") => {}
        Some("entered-in-error") => return Err("entered in error".into()),
        _ => return Err("expected a final, amended or corrected symptom observation".into()),
    }
    let mut out = Map::new();
    put(&mut out, "symptom", concept_text(&r["code"]).map(Value::String));
    for (key, date, time) in [("start", "started_on", "started_at"), ("end", "ended_on", "ended_at")] {
        if let Some(value) = r["effectivePeriod"].get(key) {
            let text = value.as_str().ok_or_else(|| format!("invalid effectivePeriod.{key}"))?;
            let field = if text.contains('T') { time } else { date };
            out.insert(field.into(), value.clone());
        }
    }
    put(&mut out, "site", concept_text(&r["bodySite"]).map(Value::String));
    put(&mut out, "intensity", r.get("valueInteger").cloned());
    put(&mut out, "note", r["note"][0].get("text").cloned());
    put(&mut out, "scale", extension_value(r, SCALE_URL, "valueString").cloned());
    let triggers: Vec<_> = r["extension"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["url"] == TRIGGER_URL)
        .map(|e| e["valueString"].clone())
        .collect();
    if !triggers.is_empty() {
        out.insert("triggers".into(), Value::Array(triggers));
    }
    // Local record versions only travel in the native archive. A foreign id is not a local link.
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health_log::{fhir_resource, normalize};

    #[test]
    fn a_dose_round_trips_through_medication_administration() {
        for row in [
            json!({"id": "00000000-0000-0000-0000-000000000001", "medicine": "Ibuprofen", "dose_state": "taken",
                   "scheduled_at": "2026-03-01T07:00:00Z", "occurred_at": "2026-03-01T08:10:00Z",
                   "dose": 0.5, "unit": "tablet", "route": "oral", "reason": null, "note": "with food",
                   "course_id": null, "sensitivity": []}),
            json!({"id": "00000000-0000-0000-0000-000000000002", "medicine": "Ibuprofen", "dose_state": "skipped",
                   "scheduled_at": "2026-03-01T20:00:00Z", "occurred_at": null, "dose": null, "unit": null,
                   "route": null, "reason": "felt fine", "note": null, "course_id": null,
                   "sensitivity": ["mental_health"]}),
        ] {
            let row = row.as_object().expect("object").clone();
            let resource = fhir_resource(DOSE_EVENT, &row);
            assert_eq!(resource["resourceType"], "MedicationAdministration");
            let back = dose_from_fhir(&resource).expect("valid FHIR");
            let back = normalize(DOSE_EVENT, &back, None).expect("valid dose");
            for key in [
                "medicine",
                "dose_state",
                "scheduled_at",
                "occurred_at",
                "unit",
                "route",
                "reason",
                "note",
            ] {
                assert_eq!(back[key], row[key], "{key}");
            }
            assert_eq!(back["dose"].as_f64(), row["dose"].as_f64());
            assert_eq!(
                crate::health_log::fhir_labels(&resource),
                crate::health_log::row_labels(&row)
            );
        }
    }

    #[test]
    fn an_external_skip_never_invents_a_taken_time() {
        let raw = json!({"status": "not-done", "effectiveDateTime": "2026-03-01T08:10:00Z",
            "medicationCodeableConcept": {"text": "Synthetic tablets"}});
        let fields = dose_from_fhir(&raw).expect("not-done");
        assert_eq!(fields["scheduled_at"], raw["effectiveDateTime"]);
        assert!(!fields.contains_key("occurred_at"));
    }

    #[test]
    fn a_taken_dose_needs_the_time_it_was_taken_and_a_dose_needs_a_unit() {
        let err = |v: Value| {
            normalize(DOSE_EVENT, v.as_object().expect("object"), None)
                .expect_err("incomplete dose")
                .to_string()
        };
        assert!(
            err(json!({"medicine": "A", "dose_state": "taken", "scheduled_at": "2026-03-01T07:00:00Z"}))
                .starts_with("occurred_at:")
        );
        assert!(
            err(json!({"medicine": "A", "dose_state": "taken", "occurred_at": "2026-03-01T07:00:00Z", "dose": 1}))
                .starts_with("unit:")
        );
        assert!(err(json!({"dose_state": "skipped", "scheduled_at": "2026-03-01T07:00:00Z"})).starts_with("medicine:"));
    }
}
