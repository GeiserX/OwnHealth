//! The health log record kinds. Each one is a [`KindSpec`] and a migration; the shared engine in
//! the parent module does the rest.

use serde_json::{Map, Value, json};

use super::{Field, KindSpec, LinkTarget, RECORD_KIND_SYSTEM, Ty};
use crate::error::{Error, Result};

/// Every health log kind, in the order the app lists them.
pub static KINDS: &[&KindSpec] = &[DOSE_EVENT, PREGNANCY_EPISODE];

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

// ------------------------------------------------------ pregnancy_episode --

pub const PREGNANCY_OUTCOMES: &[&str] = &[
    "live_birth",
    "miscarriage",
    "termination",
    "stillbirth",
    "ectopic",
    "other",
    "unknown",
];
pub const DATING_SOURCES: &[&str] = &["lmp", "ultrasound", "assisted_reproduction", "clinician", "other"];
/// How much of `start_on` is known: the day, only the month (stored as its first day), or only
/// the year (stored as 1 January).
pub const START_PRECISIONS: &[&str] = &["day", "month", "year"];

/// The estimated due date, carried on the exported EpisodeOfCare.
pub const ESTIMATED_DUE_ON_URL: &str = "urn:ownhealth:fhir:pregnancy-estimated-due-on";
/// How the pregnancy ended.
pub const PREGNANCY_OUTCOME_URL: &str = "urn:ownhealth:fhir:pregnancy-outcome";
/// What the dates were worked out from.
pub const DATING_SOURCE_URL: &str = "urn:ownhealth:fhir:pregnancy-dating-source";
/// How much of the start date is known.
pub const START_PRECISION_URL: &str = "urn:ownhealth:fhir:pregnancy-start-precision";
/// A free note (EpisodeOfCare has no note element).
pub const NOTE_URL: &str = "urn:ownhealth:fhir:note";

/// A pregnancy a person or a source stated. It always carries the reproductive label, and it is
/// only ever recorded: nothing infers one (from missing cycle logs or anything else) and nothing
/// reads it to choose a reference range.
pub const PREGNANCY_EPISODE: &KindSpec = &KindSpec {
    kind: "pregnancy_episode",
    table: "pregnancy_episode",
    lock_row: "select id from pregnancy_episode where id = $1 for update",
    path: "pregnancy-episodes",
    fields: &[
        Field::opt("start_on", Ty::Date),
        Field::opt("start_precision", Ty::Enum(START_PRECISIONS)),
        Field::opt("estimated_due_on", Ty::Date),
        Field::opt("ended_on", Ty::Date),
        Field::opt("outcome", Ty::Enum(PREGNANCY_OUTCOMES)),
        Field::opt("dating_source", Ty::Enum(DATING_SOURCES)),
        Field::opt("note", Ty::Text(4000)),
    ],
    title_field: "start_on",
    when_fields: &["start_on", "estimated_due_on", "ended_on"],
    forced_labels: &["reproductive"],
    check: pregnancy_check,
    fhir_type: "EpisodeOfCare",
    // Any other EpisodeOfCare (a course of physiotherapy, a hospital stay) is never a pregnancy.
    fhir_marker: Some("pregnancy_episode"),
    to_fhir: pregnancy_to_fhir,
    from_fhir: pregnancy_from_fhir,
};

fn pregnancy_check(f: &Map<String, Value>) -> Result<()> {
    let date = |k: &str| f.get(k).and_then(Value::as_str);
    let start = date("start_on");
    if start.is_none() && date("estimated_due_on").is_none() {
        return Err(Error::Invalid(
            "start_on: required when estimated_due_on is not given (when the pregnancy started, or its due date)"
                .into(),
        ));
    }
    match (date("start_precision"), start) {
        (Some(_), None) => {
            return Err(Error::Invalid("start_on: required with start_precision".into()));
        }
        (Some("month"), Some(start)) if !start.ends_with("-01") => {
            return Err(Error::Invalid(
                "start_on: with start_precision month, give the first day of the month (YYYY-MM-01)".into(),
            ));
        }
        (Some("year"), Some(start)) if !start.ends_with("-01-01") => {
            return Err(Error::Invalid(
                "start_on: with start_precision year, give 1 January of that year (YYYY-01-01)".into(),
            ));
        }
        _ => {}
    }
    // ISO dates compare as text.
    if let Some(start) = start {
        for key in ["estimated_due_on", "ended_on"] {
            if date(key).is_some_and(|d| d < start) {
                return Err(Error::Invalid(format!("{key}: must be on or after start_on")));
            }
        }
    }
    if date("outcome").is_some() && date("ended_on").is_none() {
        return Err(Error::Invalid(
            "ended_on: required with outcome (the day the pregnancy ended)".into(),
        ));
    }
    Ok(())
}

/// `start_on` as a FHIR date of its precision: `2026-03` for a month, `2026` for a year.
fn partial_date(start: &str, precision: Option<&str>) -> String {
    match precision {
        Some("year") => start.chars().take(4).collect(),
        Some("month") => start.chars().take(7).collect(),
        _ => start.to_string(),
    }
}

fn pregnancy_to_fhir(row: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    out.insert(
        "status".into(),
        json!(if some(row, "ended_on").is_some() {
            "finished"
        } else {
            "active"
        }),
    );
    out.insert(
        "type".into(),
        json!([{"coding": [{"system": RECORD_KIND_SYSTEM, "code": "pregnancy_episode", "display": "Pregnancy"}],
                "text": "Pregnancy"}]),
    );
    let precision = row.get("start_precision").and_then(Value::as_str);
    let mut period = Map::new();
    put(
        &mut period,
        "start",
        row.get("start_on")
            .and_then(Value::as_str)
            .map(|s| json!(partial_date(s, precision))),
    );
    put(&mut period, "end", some(row, "ended_on"));
    if !period.is_empty() {
        out.insert("period".into(), Value::Object(period));
    }
    let mut extension = Vec::new();
    if let Some(due) = some(row, "estimated_due_on") {
        extension.push(json!({"url": ESTIMATED_DUE_ON_URL, "valueDate": due}));
    }
    for (field, url) in [
        ("start_precision", START_PRECISION_URL),
        ("outcome", PREGNANCY_OUTCOME_URL),
        ("dating_source", DATING_SOURCE_URL),
    ] {
        if let Some(code) = some(row, field) {
            extension.push(json!({"url": url, "valueCode": code}));
        }
    }
    if let Some(note) = some(row, "note") {
        extension.push(json!({"url": NOTE_URL, "valueString": note}));
    }
    if !extension.is_empty() {
        out.insert("extension".into(), Value::Array(extension));
    }
    Value::Object(out)
}

/// A FHIR date or dateTime as a day and how much of it was given.
fn received_date(text: &str) -> (String, Option<&'static str>) {
    match text.len() {
        4 => (format!("{text}-01-01"), Some("year")),
        7 => (format!("{text}-01"), Some("month")),
        _ => (text.chars().take(10).collect(), None),
    }
}

fn pregnancy_from_fhir(r: &Value) -> std::result::Result<Map<String, Value>, String> {
    if r["status"] == "entered-in-error" {
        return Err("entered in error".into());
    }
    let text = |v: &Value| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let code = |url: &str| extension_value(r, url, "valueCode").and_then(text);
    let mut out = Map::new();
    let start = text(&r["period"]["start"]).map(|s| received_date(&s));
    let date_precision = start.as_ref().and_then(|(_, p)| p.map(str::to_owned));
    let precision = match (date_precision, code(START_PRECISION_URL)) {
        (Some(partial), Some(stated)) if stated != partial => {
            return Err(format!(
                "period.start: precision {partial} conflicts with start-precision {stated}"
            ));
        }
        (Some(partial), _) => Some(partial),
        (None, stated) => stated,
    };
    put(&mut out, "start_on", start.map(|(day, _)| json!(day)));
    put(&mut out, "start_precision", precision.map(Value::String));
    put(
        &mut out,
        "estimated_due_on",
        extension_value(r, ESTIMATED_DUE_ON_URL, "valueDate")
            .and_then(text)
            .map(Value::String),
    );
    if let Some(end) = text(&r["period"]["end"]) {
        let (day, precision) = received_date(&end);
        if precision.is_some() {
            return Err("period.end: a pregnancy end must include a full day".into());
        }
        out.insert("ended_on".into(), json!(day));
    }
    put(&mut out, "outcome", code(PREGNANCY_OUTCOME_URL).map(Value::String));
    put(&mut out, "dating_source", code(DATING_SOURCE_URL).map(Value::String));
    put(
        &mut out,
        "note",
        extension_value(r, NOTE_URL, "valueString")
            .and_then(text)
            .map(Value::String),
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
    fn a_pregnancy_round_trips_through_episode_of_care_with_its_uncertain_start() {
        for row in [
            json!({"id": "00000000-0000-0000-0000-000000000003", "start_on": "2026-03-01", "start_precision": "month",
                   "estimated_due_on": "2026-12-05", "ended_on": "2026-11-28", "outcome": "live_birth",
                   "dating_source": "ultrasound", "note": "synthetic note", "sensitivity": ["reproductive"]}),
            json!({"id": "00000000-0000-0000-0000-000000000004", "start_on": null, "start_precision": null,
                   "estimated_due_on": "2027-02-10", "ended_on": null, "outcome": null, "dating_source": "lmp",
                   "note": null, "sensitivity": ["mental_health", "reproductive"]}),
            json!({"id": "00000000-0000-0000-0000-000000000005", "start_on": "2024-01-01", "start_precision": "year",
                   "estimated_due_on": null, "ended_on": "2024-03-02", "outcome": "miscarriage",
                   "dating_source": null, "note": null, "sensitivity": ["reproductive"]}),
        ] {
            let row = row.as_object().expect("object").clone();
            let resource = fhir_resource(PREGNANCY_EPISODE, &row);
            assert_eq!(resource["resourceType"], "EpisodeOfCare");
            assert_eq!(crate::health_log::kind_for_fhir(&resource), Some(PREGNANCY_EPISODE));
            let back = pregnancy_from_fhir(&resource).expect("valid FHIR");
            let back = normalize(PREGNANCY_EPISODE, &back, None).expect("valid episode");
            for key in [
                "start_on",
                "start_precision",
                "estimated_due_on",
                "ended_on",
                "outcome",
                "dating_source",
                "note",
            ] {
                assert_eq!(back[key], row[key], "{key}");
            }
            assert_eq!(
                crate::health_log::fhir_labels(&resource),
                crate::health_log::row_labels(&row)
            );
        }
        let month = fhir_resource(
            PREGNANCY_EPISODE,
            json!({"start_on": "2026-03-01", "start_precision": "month"})
                .as_object()
                .expect("object"),
        );
        assert_eq!(month["period"]["start"], "2026-03", "only the month is known");
        assert_eq!(month["status"], "active");
    }

    #[test]
    fn only_a_marked_episode_of_care_is_a_pregnancy() {
        let care = json!({"resourceType": "EpisodeOfCare", "status": "active",
                          "type": [{"text": "Synthetic physiotherapy"}], "period": {"start": "2026-03-01"}});
        assert!(crate::health_log::kind_for_fhir(&care).is_none());
        // A start given only as a month keeps its precision.
        let mut marked = care.clone();
        marked["type"] = json!([{"coding": [{"system": RECORD_KIND_SYSTEM, "code": "pregnancy_episode"}]}]);
        marked["period"]["start"] = json!("2026-03");
        assert_eq!(crate::health_log::kind_for_fhir(&marked), Some(PREGNANCY_EPISODE));
        let fields = pregnancy_from_fhir(&marked).expect("marked");
        assert_eq!(fields["start_on"], "2026-03-01");
        assert_eq!(fields["start_precision"], "month");
        marked["status"] = json!("entered-in-error");
        assert!(pregnancy_from_fhir(&marked).is_err());
    }

    #[test]
    fn a_pregnancy_needs_a_date_and_dates_in_order() {
        let err = |v: Value| {
            normalize(PREGNANCY_EPISODE, v.as_object().expect("object"), None)
                .expect_err("incomplete episode")
                .to_string()
        };
        assert!(err(json!({"dating_source": "lmp"})).starts_with("start_on: required"));
        assert!(err(json!({"estimated_due_on": "2026-12-01", "start_precision": "day"})).starts_with("start_on:"));
        assert!(err(json!({"start_on": "2026-03-17", "start_precision": "month"})).starts_with("start_on:"));
        assert!(err(json!({"start_on": "2026-03-01", "start_precision": "year"})).starts_with("start_on:"));
        assert!(
            err(json!({"start_on": "2026-03-01", "estimated_due_on": "2026-02-01"})).starts_with("estimated_due_on:")
        );
        assert!(err(json!({"start_on": "2026-03-01", "ended_on": "2026-02-01"})).starts_with("ended_on:"));
        assert!(err(json!({"start_on": "2026-03-01", "outcome": "live_birth"})).starts_with("ended_on: required"));
        assert!(
            err(json!({"start_on": "2026-03-01", "outcome": "maybe", "ended_on": "2026-04-01"}))
                .contains("live_birth, miscarriage")
        );
        for ok in [
            json!({"estimated_due_on": "2026-12-01"}),
            json!({"start_on": "2026-01-01", "start_precision": "year"}),
            json!({"start_on": "2026-03-01", "ended_on": "2026-04-01"}),
        ] {
            normalize(PREGNANCY_EPISODE, ok.as_object().expect("object"), None).expect("valid");
        }
    }

    #[test]
    fn a_pregnancy_rejects_a_partial_fhir_end_date() {
        let resource = json!({
            "resourceType": "EpisodeOfCare",
            "status": "finished",
            "type": [{"coding": [{"system": RECORD_KIND_SYSTEM, "code": "pregnancy_episode"}]}],
            "period": {"start": "2026-01-01", "end": "2026-03"}
        });
        let err = pregnancy_from_fhir(&resource).expect_err("a month is not an end day");
        assert!(err.contains("full day"), "{err}");
    }

    #[test]
    fn a_pregnancy_rejects_a_start_precision_that_conflicts_with_partial_fhir_start() {
        let with = |start: &str, precision: &str| {
            json!({
                "resourceType": "EpisodeOfCare",
                "status": "active",
                "type": [{"coding": [{"system": RECORD_KIND_SYSTEM, "code": "pregnancy_episode"}]}],
                "period": {"start": start},
                "extension": [{"url": START_PRECISION_URL, "valueCode": precision}]
            })
        };
        for (start, precision) in [
            ("2026", "month"),
            ("2026", "day"),
            ("2026-03", "day"),
            ("2026-01", "year"),
        ] {
            let err = pregnancy_from_fhir(&with(start, precision))
                .expect_err("a partial start date must not accept a conflicting precision");
            assert!(err.contains("conflicts"), "{start} / {precision}: {err}");
        }
        for (start, precision, expected_day) in [
            ("2026", "year", "2026-01-01"),
            ("2026-03", "month", "2026-03-01"),
            ("2026-03-01", "month", "2026-03-01"),
            ("2026-03-09", "day", "2026-03-09"),
        ] {
            let fields = pregnancy_from_fhir(&with(start, precision)).expect("matching precision");
            assert_eq!(fields["start_on"], expected_day);
            assert_eq!(fields["start_precision"], precision);
        }
    }
}
