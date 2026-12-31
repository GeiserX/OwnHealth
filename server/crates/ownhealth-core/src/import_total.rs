//! What a FHIR, C-CDA, Apple Health or health card import tells a reader of its counts (issue 631).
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

/// The scopes a file can need that such an import compares its entries with (`documents::scope_for`). It never
/// compares them with a genome file.
const FILE_SCOPES: [&str; 3] = ["read:records", "read:labs", "read:wearables"];

/// The reasons that are about the file itself: it was imported before, it was not read, or it waits for a person.
const ABOUT_THE_FILE: [&str; 6] = [
    "already_imported",
    "birth_date_one_day",
    "encrypted_original",
    "moved",
    "not_assigned_or_retracted",
    "retracted",
];

/// The jobs that read a device's file. Their counts are not covered here (issue 682).
const DEVICE_JOBS: [&str; 6] = [
    "import.fit",
    "import.cgm_csv",
    "import.gadgetbridge",
    "import.garmin_zip",
    "import.strava_zip",
    "import.fitbit_takeout",
];

/// Whether a reader with `perms`, every permission they hold ([`crate::access::accessible_profiles`]), manages a
/// profile and may open every file of the household, sensitive ones included, with their own rights. Emergency access
/// does not count, and a token counts by its own profiles and scopes. Every earlier file that is still in the household
/// is open to such a reader. One limit stays: an earlier file that was deleted with its profile is not, and the
/// breakdown can still show that some file held the same entries.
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

/// `summary`, an [`ImportSummary`](crate::ingest::ImportSummary) as stored, with its total in place of its counts, and
/// only the reasons that are about the file itself. A summary that does not hold all three counts gets no total.
pub fn total_alone(summary: &Value) -> Value {
    let Some(told) = summary.as_object() else {
        return summary.clone();
    };
    let mut out = Map::new();
    if let Some(document) = told.get("document_id") {
        out.insert("document_id".into(), document.clone());
    }
    let counts: Option<i64> = ["accepted", "queued", "skipped"]
        .iter()
        .map(|count| told.get(*count).and_then(Value::as_i64))
        .sum();
    if let Some(total) = counts {
        out.insert("total".into(), json!(total));
    }
    let mut reasons = told
        .get("reasons")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    reasons.retain(|reason, _| ABOUT_THE_FILE.contains(&reason.as_str()));
    out.insert("reasons".into(), Value::Object(reasons));
    Value::Object(out)
}

/// The same for the `flags` of a document of type `mime`: its import summary, and what an Apple Health export says of
/// its samples. A device's file keeps its counts.
pub fn total_alone_in_flags(mime: Option<&str>, flags: &mut Map<String, Value>) {
    if mime
        .and_then(crate::documents::stored_job)
        .is_some_and(|job| DEVICE_JOBS.contains(&job))
    {
        return;
    }
    if let Some(import) = flags.get_mut("import") {
        *import = total_alone(import);
    }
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
        assert_eq!((total_alone(&met), total_alone(&fresh)), (told.clone(), told));
    }

    #[test]
    fn a_reason_about_the_file_itself_stays() {
        for reason in ABOUT_THE_FILE {
            let stored = json!({"accepted": 0, "queued": 1, "skipped": 0, "reasons": {reason: 1, "duplicate": 1}});
            assert_eq!(total_alone(&stored), json!({"total": 1, "reasons": {reason: 1}}));
        }
    }

    #[test]
    fn a_summary_without_every_count_gets_no_total() {
        assert_eq!(total_alone(&json!({"accepted": 3})), json!({"reasons": {}}));
        assert_eq!(total_alone(&Value::Null), Value::Null);
    }

    /// A card can be stored as a photo or as a file of its own type, which no import reads.
    #[test]
    fn only_a_devices_file_keeps_its_counts() {
        let import = json!({"accepted": 1, "queued": 0, "skipped": 2, "reasons": {"duplicate": 2}});
        let apple = json!({"samples": 5, "duplicates": 7, "metrics": ["steps"], "not_imported": {}});
        let stored = Map::from_iter([("import".to_string(), import), ("apple_health".to_string(), apple)]);
        let told = json!({
            "import": {"total": 3, "reasons": {}},
            "apple_health": {"total": 12, "metrics": ["steps"], "not_imported": {}},
        });
        for mime in [
            None,
            Some("application/fhir+json"),
            Some("application/fhir+ndjson"),
            Some("application/hl7-cda+xml"),
            Some("application/zip"),
            Some("application/smart-health-card"),
            Some("image/png"),
        ] {
            let mut flags = stored.clone();
            total_alone_in_flags(mime, &mut flags);
            assert_eq!(Value::Object(flags), told, "{mime:?}");
        }
        for kind in [
            "fit",
            "fit_gz",
            "gadgetbridge_db",
            "libreview_csv",
            "dexcom_clarity_csv",
            "garmin_zip",
            "strava_zip",
            "fitbit_takeout",
        ] {
            let mut flags = stored.clone();
            total_alone_in_flags(crate::documents::stored_mime(kind), &mut flags);
            assert_eq!(flags, stored, "{kind}");
        }
    }
}
