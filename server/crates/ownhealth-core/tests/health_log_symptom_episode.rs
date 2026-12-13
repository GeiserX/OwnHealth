//! Precision, interval checks and patches for symptom episodes (core-data-29).

use ownhealth_core::health_log::{fhir_resource, kind_for_fhir, kinds::SYMPTOM_EPISODE, normalize};
use serde_json::{Value, json};

#[test]
fn endpoints_are_unambiguous_and_ordered_at_the_available_precision() {
    for (fields, field) in [
        (json!({}), "started_on"),
        (
            json!({"started_on":"2026-06-01","started_at":"2026-06-01T09:30:00Z"}),
            "started_on",
        ),
        (
            json!({"started_on":"2026-06-01","ended_on":"2026-06-01","ended_at":"2026-06-01T09:30:00Z"}),
            "ended_on",
        ),
        (json!({"started_on":"2026-06-02","ended_on":"2026-06-01"}), "ended_on"),
        (
            json!({"started_on":"2026-06-02","ended_at":"2026-06-01T09:30:00Z"}),
            "ended_at",
        ),
        (
            json!({"started_at":"2026-06-02T09:00:00Z","ended_on":"2026-06-01"}),
            "ended_on",
        ),
        (
            json!({"started_at":"2026-06-02T08:00:00Z","ended_at":"2026-06-02T09:30:00+02:00"}),
            "ended_at",
        ),
        (json!({"started_on":"2026-06-02","intensity":11}), "intensity"),
        (json!({"started_on":"2026-06-02","intensity":-1}), "intensity"),
        (json!({"started_on":"2026-06-02","intensity":3.5}), "intensity"),
        (
            json!({"started_on":"2026-06-02","triggers":(0..21).map(|n| n.to_string()).collect::<Vec<_>>()}),
            "triggers",
        ),
    ] {
        let mut raw = fields;
        raw["symptom"] = json!("Headache");
        let err = normalize(SYMPTOM_EPISODE, raw.as_object().expect("fields"), None).expect_err("invalid episode");
        assert!(err.to_string().starts_with(field), "{err}");
    }
}

#[test]
fn switching_precision_clears_the_previous_endpoint_and_retains_omitted_fields() {
    let fields = json!({"symptom":"Headache","started_on":"2026-06-01","ended_on":"2026-06-01","intensity":10});
    let old = normalize(SYMPTOM_EPISODE, fields.as_object().expect("fields"), None).expect("episode");
    let patch = json!({"started_at":"2026-06-01T08:00:00Z","started_on":null,"ended_on":null});
    let row = normalize(SYMPTOM_EPISODE, patch.as_object().expect("patch"), Some(&old)).expect("correction");
    assert_eq!(row["started_on"], Value::Null);
    assert_eq!(row["intensity"], 10);
    let mut resource = fhir_resource(SYMPTOM_EPISODE, &row);
    assert_eq!(kind_for_fhir(&resource), Some(SYMPTOM_EPISODE));
    assert_eq!(resource["effectivePeriod"], json!({"start":"2026-06-01T08:00:00Z"}));
    resource["category"] = json!([]);
    assert!(
        kind_for_fhir(&resource).is_none(),
        "ordinary observations stay ordinary"
    );
}
