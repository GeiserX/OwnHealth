//! What an import tells a reader of its counts: a FHIR, C-CDA, Apple Health or health card file (issue 631), and a
//! device's file (issue 682).
//!
//! The import counts the entries it found in an earlier file, so its breakdown tells of that file, which may have
//! left the profile since. The stored summary names no file, so nothing can tell which one it was. The breakdown
//! therefore goes only to a reader who may open every file of the household ([`opens_every_file`]). Everybody else
//! gets the number of entries that were read ([`total_alone`], [`total_alone_in_flags`]), with or without an earlier
//! file. This is settled at each read; the stored rows do not change.

use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::Result;
use crate::access::Permission;

/// The scopes a file can need that such an import compares its entries with (`documents::scope_for`), and the ones its
/// results can need (`observations::category_scope`): vital signs, surveys and exams have a scope of their own. It
/// never compares them with a genome file.
const FILE_SCOPES: [&str; 4] = ["read:records", "read:labs", "read:vitals", "read:wearables"];

/// The reasons that are about the file itself: it was imported before, it was not read, or it waits for a person.
const ABOUT_THE_FILE: [&str; 6] = [
    "already_imported",
    "birth_date_one_day",
    "encrypted_original",
    "moved",
    "not_assigned_or_retracted",
    "retracted",
];

/// The same for a device's file: its times, its values, whose readings it holds, and what became of the file.
const ABOUT_A_DEVICE_FILE: [&str; 15] = [
    "above_sensor_range",
    "ambiguous_time",
    "bad_time",
    "bad_value",
    "below_sensor_range",
    "cut_row",
    // `store::INVALID_VALUE`: a value no body or device could produce
    "invalid_value",
    "moved",
    "nonexistent_time",
    "other_sport_distance",
    "over_limit",
    "repeated_time",
    "retracted",
    "several_people",
    "unknown_device",
];

/// What the details of an activity export say of the archive alone.
const ABOUT_AN_ARCHIVE: &[&str] = &[
    "files_imported",
    "files_without_row",
    "gps_left_out",
    "not_imported",
    "not_imported_more",
    "rows_left_out",
    "rows_without_file",
    "values_rejected",
];

/// The jobs that read a device's file: the key of its details, in the result and in the document's flags, and the
/// details that say something of the file itself. Every other detail stays out, one that is added later too: a count
/// of new, known or held readings gives the breakdown back once the total is known.
const DEVICES: [(&str, &str, &[&str]); 6] = [
    ("import.fit", "fit", &["activities", "device", "gps_left_out"]),
    (
        "import.cgm_csv",
        "cgm_csv",
        &[
            "date_order_assumed",
            "devices",
            "markers",
            "other_rows",
            "timezone",
            "unit",
            "unknown_columns",
            "vendor",
        ],
    ),
    (
        "import.gadgetbridge",
        "gadgetbridge",
        &["devices", "not_imported", "tables", "user_check_passed"],
    ),
    ("import.garmin_zip", "garmin", ABOUT_AN_ARCHIVE),
    ("import.strava_zip", "strava", ABOUT_AN_ARCHIVE),
    ("import.fitbit_takeout", "fitbit_takeout", ABOUT_AN_ARCHIVE),
];

/// Whether a reader with `perms`, every permission they hold ([`crate::access::accessible_profiles`]), manages a
/// profile and may open every file of the household and read every kind of result in it, sensitive ones included, with
/// their own rights. Emergency access does not count, and a token counts by its own profiles and scopes. Every earlier
/// file that is still in the household is open to such a reader. One limit stays: an earlier file that was deleted with
/// its profile is not, and the breakdown can still show that some file held the same entries.
pub async fn opens_every_file(conn: &mut PgConnection, perms: &[Permission]) -> Result<bool> {
    let own: Vec<Permission> = perms
        .iter()
        .filter(|perm| perm.has_ordinary_grant)
        .map(Permission::own_only)
        .collect();
    let Some(managed) = own.iter().find(|perm| perm.can_manage()) else {
        return Ok(false);
    };
    let open: Vec<Uuid> = own
        .iter()
        .filter(|perm| FILE_SCOPES.iter().all(|scope| perm.may_read_sensitive(scope)))
        .map(|perm| perm.profile.id)
        .collect();
    Ok(
        sqlx::query_scalar("select not exists (select 1 from profile where household_id = $1 and id <> all($2))")
            .bind(managed.profile.household_id)
            .bind(&open)
            .fetch_one(conn)
            .await?,
    )
}

/// `summary`, an [`ImportSummary`](crate::ingest::ImportSummary) that the import `job` stored, with its total in place
/// of its counts, and only the reasons and the device details that are about the file itself. A summary that does not
/// hold all three counts gets no total.
pub fn total_alone(job: Option<&str>, summary: &Value) -> Value {
    let Some(told) = summary.as_object() else {
        return summary.clone();
    };
    let mut out = Map::new();
    if let Some(document) = told.get("document_id") {
        out.insert("document_id".into(), document.clone());
    }
    let device = DEVICES.iter().find(|(kind, ..)| Some(*kind) == job);
    // an activity export without a reading is answered without `queued`: those imports queue nothing
    let queues_nothing = device.is_some_and(|(_, _, kept)| *kept == ABOUT_AN_ARCHIVE);
    let counts: Option<i64> = ["accepted", "queued", "skipped"]
        .iter()
        .map(|count| match told.get(*count) {
            None if queues_nothing && *count == "queued" => Some(0),
            n => n.and_then(Value::as_i64),
        })
        .sum();
    if let Some(total) = counts {
        out.insert("total".into(), json!(total));
    }
    let mut reasons = told
        .get("reasons")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let about_the_file: &[&str] = if device.is_some() {
        &ABOUT_A_DEVICE_FILE
    } else {
        &ABOUT_THE_FILE
    };
    reasons.retain(|reason, _| about_the_file.contains(&reason.as_str()));
    out.insert("reasons".into(), Value::Object(reasons));
    if let Some((_, key, _)) = device
        && let Some(details) = told.get(*key)
    {
        out.insert((*key).into(), details.clone());
    }
    leave_out_counts(&mut out);
    Value::Object(out)
}

/// Leaves only what the details of a device's file say of the file itself, wherever `told` has them.
fn leave_out_counts(told: &mut Map<String, Value>) {
    for (_, key, kept) in DEVICES {
        if let Some(details) = told.get_mut(key).and_then(Value::as_object_mut) {
            details.retain(|detail, _| kept.contains(&detail.as_str()));
        }
    }
}

/// The same for the `flags` of a document of type `mime`: its import summary, the details of a device's file, and what
/// an Apple Health export says of its samples.
pub fn total_alone_in_flags(mime: Option<&str>, flags: &mut Map<String, Value>) {
    if let Some(import) = flags.get_mut("import") {
        *import = total_alone(mime.and_then(crate::documents::stored_job), import);
    }
    leave_out_counts(flags);
    if let Some(apple) = flags.get_mut("apple_health").and_then(Value::as_object_mut) {
        let new = apple.shift_remove("samples").and_then(|n| n.as_i64());
        let known = apple.shift_remove("duplicates").and_then(|n| n.as_i64());
        if let (Some(new), Some(known)) = (new, known) {
            apple.insert("total".into(), json!(new + known));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_total_is_the_same_whatever_the_import_met() {
        let met = json!({"document_id": "d", "accepted": 1, "queued": 2, "skipped": 40, "reasons": {"duplicate": 40}});
        let fresh = json!({"document_id": "d", "accepted": 41, "queued": 2, "skipped": 0, "reasons": {"unmapped": 2}});
        let told = json!({"document_id": "d", "total": 43, "reasons": {}});
        assert_eq!(
            (total_alone(None, &met), total_alone(None, &fresh)),
            (told.clone(), told)
        );
    }

    #[test]
    fn a_reason_about_the_file_itself_stays() {
        for reason in ABOUT_THE_FILE {
            let stored = json!({"accepted": 0, "queued": 1, "skipped": 0, "reasons": {reason: 1, "duplicate": 1}});
            assert_eq!(total_alone(None, &stored), json!({"total": 1, "reasons": {reason: 1}}));
        }
    }

    #[test]
    fn a_summary_without_every_count_gets_no_total() {
        assert_eq!(total_alone(None, &json!({"accepted": 3})), json!({"reasons": {}}));
        assert_eq!(total_alone(None, &Value::Null), Value::Null);
    }

    #[test]
    fn a_device_file_tells_its_total_and_what_is_about_the_file() {
        for (job, key, kept) in DEVICES {
            let details = Map::from_iter(
                kept.iter()
                    .chain(&["readings", "added_later"])
                    .map(|d| (d.to_string(), json!(7))),
            );
            let about = Map::from_iter(kept.iter().map(|d| (d.to_string(), json!(7))));
            let met = json!({"document_id": "d", "accepted": 1, "queued": 0, "skipped": 42,
                "reasons": {"duplicate": 40, "bad_time": 2, "local_day_collision": 1, "legacy_export_unreadable": 1},
                key: details});
            let told = json!({"document_id": "d", "total": 43, "reasons": {"bad_time": 2}, key: about});
            assert_eq!(total_alone(Some(job), &met), told, "{job}");
        }
    }

    /// A Garmin, Strava or Fitbit export without a reading is stored without `queued`.
    #[test]
    fn only_an_activity_export_may_leave_queued_out() {
        let empty = json!({"accepted": 0, "skipped": 0, "reasons": {}});
        for (job, _, kept) in DEVICES {
            let total = total_alone(Some(job), &empty).get("total").cloned();
            assert_eq!(total, (kept == ABOUT_AN_ARCHIVE).then(|| json!(0)), "{job}");
        }
    }

    /// The reasons of a device's file say nothing new of another import, whose own list decides.
    #[test]
    fn each_import_keeps_the_reasons_of_its_own_list() {
        let stored =
            json!({"accepted": 0, "queued": 0, "skipped": 2, "reasons": {"bad_value": 1, "already_imported": 1}});
        for (job, reason) in [("import.fhir_bundle", "already_imported"), ("import.fit", "bad_value")] {
            assert_eq!(
                total_alone(Some(job), &stored),
                json!({"total": 2, "reasons": {reason: 1}}),
                "{job}"
            );
        }
    }

    /// A card can be stored as a photo or as a file of its own type, which no import reads.
    #[test]
    fn a_document_of_every_type_tells_its_total() {
        let stored = json!({
            "import": {"accepted": 1, "queued": 0, "skipped": 2, "reasons": {"duplicate": 2}},
            "apple_health": {"samples": 5, "duplicates": 7, "metrics": ["steps"], "not_imported": {}},
            "fit": {"activities": 1, "heart_rate_minutes": 30, "device": "Watch"},
        });
        let told = json!({
            "import": {"total": 3, "reasons": {}},
            "apple_health": {"total": 12, "metrics": ["steps"], "not_imported": {}},
            "fit": {"activities": 1, "device": "Watch"},
        });
        let of_a_device = [
            "fit",
            "fit_gz",
            "gadgetbridge_db",
            "libreview_csv",
            "dexcom_clarity_csv",
            "garmin_zip",
            "strava_zip",
            "fitbit_takeout",
        ];
        for mime in [
            None,
            Some("application/fhir+json"),
            Some("application/fhir+ndjson"),
            Some("application/hl7-cda+xml"),
            Some("application/zip"),
            Some("application/smart-health-card"),
            Some("image/png"),
        ]
        .into_iter()
        .chain(of_a_device.map(crate::documents::stored_mime))
        {
            let mut flags = stored.as_object().cloned().unwrap_or_default();
            total_alone_in_flags(mime, &mut flags);
            assert_eq!(Value::Object(flags), told, "{mime:?}");
        }
    }
}
