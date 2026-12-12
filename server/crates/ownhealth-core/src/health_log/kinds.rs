//! The health log record kinds. Each one is a [`KindSpec`] and a migration; the shared engine in
//! the parent module does the rest.

use serde_json::{Map, Value, json};

use super::{Field, KindSpec, LinkTarget, Ty};
use crate::error::{Error, Result};

/// Every health log kind, in the order the app lists them.
pub static KINDS: &[&KindSpec] = &[DOSE_EVENT, DEVICE_USE];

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
    fhir_claim: None,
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

// ------------------------------------------------------------- device_use --

/// The date a device was placed, carried on the exported Device.
pub const PLACED_ON_URL: &str = "urn:ownhealth:fhir:device-placed-on";
/// The date a device was removed.
pub const REMOVED_ON_URL: &str = "urn:ownhealth:fhir:device-removed-on";
/// Where on the body the device sits.
pub const BODY_SITE_URL: &str = "urn:ownhealth:fhir:device-body-site";
/// The procedure that placed the device.
pub const PLACEMENT_PROCEDURE_URL: &str = "urn:ownhealth:fhir:device-placement-procedure";
/// The procedure that removed the device.
pub const REMOVAL_PROCEDURE_URL: &str = "urn:ownhealth:fhir:device-removal-procedure";

pub const DEVICE_USE: &KindSpec = &KindSpec {
    kind: "device_use",
    table: "device_use",
    path: "device-uses",
    fields: &[
        Field::req("device_type", Ty::Text(200)),
        Field::opt("manufacturer", Ty::Text(200)),
        Field::opt("model", Ty::Text(200)),
        // A serial number or UDI. It tells two devices of one model apart; it never names a record.
        Field::opt("identifier", Ty::Text(200)),
        Field::opt("site", Ty::Text(200)),
        Field::opt("placed_on", Ty::Date),
        Field::opt("removed_on", Ty::Date),
        Field::opt(
            "placement_procedure_id",
            Ty::Link(LinkTarget {
                table: "procedure",
                mcp_kind: Some("procedure"),
                copy: None,
            }),
        ),
        Field::opt(
            "removal_procedure_id",
            Ty::Link(LinkTarget {
                table: "procedure",
                mcp_kind: Some("procedure"),
                copy: None,
            }),
        ),
        Field::opt("note", Ty::Text(4000)),
    ],
    title_field: "device_type",
    when_fields: &["placed_on", "removed_on"],
    forced_labels: &[],
    check: device_check,
    fhir_type: "Device",
    fhir_marker: None,
    fhir_claim: Some(device_claim),
    to_fhir: device_to_fhir,
    from_fhir: device_from_fhir,
};

fn device_check(f: &Map<String, Value>) -> Result<()> {
    let date = |k: &str| f.get(k).and_then(Value::as_str);
    // ISO dates compare as text.
    if let (Some(placed), Some(removed)) = (date("placed_on"), date("removed_on"))
        && removed < placed
    {
        return Err(Error::Invalid(
            "removed_on: must be on or after placed_on (the day the device was placed)".into(),
        ));
    }
    Ok(())
}

/// A received Device is a device in or on this person only when it names the patient it is
/// affixed to. Any other Device (a lab analyser, the watch behind a reading) stays context.
fn device_claim(r: &Value) -> bool {
    r["patient"]["reference"].as_str().is_some_and(|s| !s.trim().is_empty())
}

fn device_to_fhir(row: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    out.insert(
        "status".into(),
        json!(if some(row, "removed_on").is_some() {
            "inactive"
        } else {
            "active"
        }),
    );
    put(&mut out, "type", some(row, "device_type").map(|t| text_concept(&t)));
    put(&mut out, "manufacturer", some(row, "manufacturer"));
    put(&mut out, "modelNumber", some(row, "model"));
    put(
        &mut out,
        "identifier",
        some(row, "identifier").map(|i| json!([{"value": i}])),
    );
    let mut extension = Vec::new();
    if let Some(placed) = some(row, "placed_on") {
        extension.push(json!({"url": PLACED_ON_URL, "valueDate": placed}));
    }
    if let Some(removed) = some(row, "removed_on") {
        extension.push(json!({"url": REMOVED_ON_URL, "valueDate": removed}));
    }
    if let Some(site) = some(row, "site") {
        extension.push(json!({"url": BODY_SITE_URL, "valueCodeableConcept": text_concept(&site)}));
    }
    for (field, url) in [
        ("placement_procedure_id", PLACEMENT_PROCEDURE_URL),
        ("removal_procedure_id", REMOVAL_PROCEDURE_URL),
    ] {
        if let Some(Value::String(id)) = some(row, field) {
            extension.push(json!({"url": url, "valueReference": {"reference": format!("Procedure/{id}")}}));
        }
    }
    if !extension.is_empty() {
        out.insert("extension".into(), Value::Array(extension));
    }
    put(&mut out, "note", some(row, "note").map(|n| json!([{"text": n}])));
    Value::Object(out)
}

fn device_from_fhir(r: &Value) -> std::result::Result<Map<String, Value>, String> {
    if r["status"] == "entered-in-error" {
        return Err("entered in error".into());
    }
    let device_type = concept_text(&r["type"])
        .or_else(|| {
            r["deviceName"]
                .as_array()?
                .iter()
                .find_map(|n| n["name"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .ok_or("no device type")?;
    let text = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| json!(s));
    let identifier = r["identifier"]
        .as_array()
        .and_then(|ids| ids.iter().find_map(|i| text(&i["value"])))
        .or_else(|| text(&r["serialNumber"]))
        .or_else(|| {
            r["udiCarrier"]
                .as_array()
                .and_then(|u| u.iter().find_map(|c| text(&c["deviceIdentifier"])))
        });
    let mut out = Map::new();
    out.insert("device_type".into(), json!(device_type));
    put(&mut out, "manufacturer", text(&r["manufacturer"]));
    put(&mut out, "model", text(&r["modelNumber"]));
    put(&mut out, "identifier", identifier);
    put(
        &mut out,
        "site",
        extension_value(r, BODY_SITE_URL, "valueCodeableConcept")
            .and_then(concept_text)
            .map(Value::String),
    );
    put(
        &mut out,
        "placed_on",
        extension_value(r, PLACED_ON_URL, "valueDate").cloned(),
    );
    put(
        &mut out,
        "removed_on",
        extension_value(r, REMOVED_ON_URL, "valueDate").cloned(),
    );
    // The procedure references name records of the sender's system: never read them as local links.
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

    #[test]
    fn a_device_round_trips_through_device_without_its_local_links() {
        let row = json!({"id": "00000000-0000-0000-0000-000000000003", "device_type": "Pacemaker",
               "manufacturer": "Synthetic Medical", "model": "SM-100", "identifier": "SN-0001",
               "site": "left chest", "placed_on": "2024-05-02", "removed_on": "2026-03-01",
               "placement_procedure_id": "00000000-0000-0000-0000-0000000000aa",
               "removal_procedure_id": null, "note": "checked yearly", "sensitivity": []});
        let row = row.as_object().expect("object").clone();
        let resource = fhir_resource(DEVICE_USE, &row);
        assert_eq!(resource["resourceType"], "Device");
        assert_eq!(resource["status"], "inactive", "a removed device");
        assert_eq!(
            resource["extension"][3]["valueReference"]["reference"],
            "Procedure/00000000-0000-0000-0000-0000000000aa"
        );
        let back = device_from_fhir(&resource).expect("valid FHIR");
        let back = normalize(DEVICE_USE, &back, None).expect("valid device");
        for key in [
            "device_type",
            "manufacturer",
            "model",
            "identifier",
            "site",
            "placed_on",
            "removed_on",
            "note",
        ] {
            assert_eq!(back[key], row[key], "{key}");
        }
        assert_eq!(
            back["placement_procedure_id"],
            Value::Null,
            "a foreign id is never a local link"
        );
    }

    #[test]
    fn only_a_device_affixed_to_the_patient_is_a_device_use() {
        let analyser = json!({"resourceType": "Device", "type": {"text": "Synthetic analyser"}});
        assert!(crate::health_log::kind_for_fhir(&analyser).is_none());
        let mut implant = analyser.clone();
        implant["patient"] = json!({"reference": "Patient/example"});
        assert_eq!(crate::health_log::kind_for_fhir(&implant), Some(DEVICE_USE));
        assert!(device_from_fhir(&json!({"status": "active"})).is_err(), "no type");
        assert!(device_from_fhir(&json!({"status": "entered-in-error", "type": {"text": "x"}})).is_err());
    }

    #[test]
    fn a_device_is_not_removed_before_it_was_placed() {
        let err = normalize(
            DEVICE_USE,
            json!({"device_type": "Insulin pump", "placed_on": "2026-03-02", "removed_on": "2026-03-01"})
                .as_object()
                .expect("object"),
            None,
        )
        .expect_err("removal first")
        .to_string();
        assert!(err.starts_with("removed_on:"), "{err}");
        let err = normalize(DEVICE_USE, json!({"model": "X"}).as_object().expect("object"), None)
            .expect_err("no type")
            .to_string();
        assert!(err.starts_with("device_type:"), "{err}");
    }
}
