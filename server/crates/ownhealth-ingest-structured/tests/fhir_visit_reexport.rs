//! A visit whose end was corrected in review stays corrected when the same issuer sends the
//! same Encounter again (#239). Synthetic data only.

mod common;

use common::{Env, JSON, R, backend, family, fhir_file, store_doc};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, list_records, retract_record, supersede_record};
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_ingest_structured::fhir::{HELD_FUTURE_VISIT, HELD_UNKNOWN_VISIT_STATUS, import_fhir};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

const ISSUER: &str = "urn:synthetic-issuer-x";
const BAD_END: &str = "2026-05-11T09:00:00+02:00";

fn encounter(end: &str) -> anyhow::Result<Value> {
    let bundle: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let entries = bundle["entry"].as_array().expect("fixture entries");
    let mut enc = entries
        .iter()
        .find(|e| e["resource"]["resourceType"] == "Encounter")
        .expect("synthetic encounter")["resource"]
        .clone();
    enc["period"]["end"] = json!(end);
    Ok(enc)
}

fn bundle(issuer: &str, export: &str, enc: Value) -> anyhow::Result<Vec<u8>> {
    let source: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let mut patient = source["entry"]
        .as_array()
        .expect("fixture entries")
        .iter()
        .find(|e| e["resource"]["resourceType"] == "Patient")
        .expect("synthetic patient")["resource"]
        .clone();
    patient["identifier"] = json!([{"system": issuer, "value": "synthetic-alex"}]);
    Ok(serde_json::to_vec(&json!({
        "resourceType": "Bundle", "id": export, "type": "collection",
        "entry": [{"resource": patient}, {"resource": enc}],
    }))?)
}

async fn import(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
    issuer: &str,
    export: &str,
    enc: Value,
) -> anyhow::Result<(Uuid, ImportSummary)> {
    let doc = store_doc(
        conn,
        &env.blobs,
        fam,
        "alex",
        &bundle(issuer, export, enc)?,
        "visit.json",
        JSON,
    )
    .await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

async fn held_visits(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<ReviewItem>> {
    Ok(review::list_items(
        conn,
        &ItemQuery {
            document_id: Some(doc),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?
    .into_iter()
    .filter(|i| i.payload["record_kind"] == "visit")
    .collect())
}

#[tokio::test]
async fn accepting_a_held_visit_updates_the_status_in_the_received_encounter() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut enc = encounter(BAD_END)?;
    assert_eq!(enc["status"], "finished");
    enc["language"] = json!("es");
    let (doc, _) = import(&mut tx, &env, &fam, ISSUER, "held", enc).await?;
    let held = held_visits(&mut tx, doc).await?;
    assert_eq!(held.len(), 1);
    let edits = json!({"visit_status": "cancelled"});
    let id = review::accept(&mut tx, held[0].id, fam.user("alex"), Some(&edits)).await?[0];
    let (status, fhir): (String, Value) = sqlx::query_as("select visit_status, fhir from encounter where id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(status, "cancelled");
    assert_eq!(fhir["status"], status);
    assert_eq!(fhir["language"], "es");
    Ok(())
}

#[tokio::test]
async fn a_finished_encounter_in_the_future_waits_for_review_instead_of_failing_the_import() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut enc = encounter(BAD_END)?;
    enc["period"] = json!({"start": "2099-05-12T12:00:00Z"});
    let (doc, _) = import(&mut tx, &env, &fam, ISSUER, "future", enc).await?;
    let held = held_visits(&mut tx, doc).await?;
    assert_eq!(held.len(), 1);
    let edits = json!({"visit_status": "planned"});
    let id = review::accept(&mut tx, held[0].id, fam.user("alex"), Some(&edits)).await?[0];
    let status: String = sqlx::query_scalar("select fhir->>'status' from encounter where id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(status, "planned");
    Ok(())
}

#[tokio::test]
async fn a_planned_encounter_in_the_future_is_saved_as_a_planned_visit() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut enc = encounter(BAD_END)?;
    enc["status"] = json!("planned");
    enc["period"] = json!({"start": "2099-05-12T12:00:00Z"});
    let (doc, _) = import(&mut tx, &env, &fam, ISSUER, "planned", enc).await?;
    assert!(held_visits(&mut tx, doc).await?.is_empty());
    let saved: Vec<(String, String)> = sqlx::query_as(
        "select visit_status, fhir->>'status' from encounter where profile_id = $1 \
         and period_start > now() and superseded_at is null",
    )
    .bind(fam.profile("alex"))
    .fetch_all(&mut *tx)
    .await?;
    assert_eq!(saved, [("planned".to_string(), "planned".to_string())]);
    Ok(())
}

#[tokio::test]
async fn a_held_future_visit_is_refused_as_it_came_and_accepted_with_its_real_day() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut enc = encounter(BAD_END)?;
    enc["period"] = json!({"start": "2099-05-12T12:00:00Z"});
    let (doc, _) = import(&mut tx, &env, &fam, ISSUER, "future-day", enc).await?;
    let held = held_visits(&mut tx, doc).await?;
    assert_eq!(held.len(), 1);
    let refused = review::accept(&mut tx, held[0].id, fam.user("alex"), None)
        .await
        .expect_err("a visit that took place cannot start on a future day");
    assert_eq!(refused.coded_code(), Some(HELD_FUTURE_VISIT), "{refused}");
    let edits = json!({"period_start": "2026-05-10T09:00:00+02:00"});
    let id = review::accept(&mut tx, held[0].id, fam.user("alex"), Some(&edits)).await?[0];
    let (status, start): (String, String) =
        sqlx::query_as("select visit_status, fhir->'period'->>'start' from encounter where id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(status, "completed");
    assert!(start.starts_with("2026-05-10"), "{start}");
    Ok(())
}

#[tokio::test]
async fn an_encounter_with_unknown_status_waits_for_review_and_keeps_its_received_status() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut enc = encounter("2026-05-12T10:00:00+02:00")?;
    enc["status"] = json!("unknown");
    let (doc, summary) = import(&mut tx, &env, &fam, ISSUER, "unknown-status", enc).await?;
    assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
    let held = held_visits(&mut tx, doc).await?;
    assert_eq!(held.len(), 1);
    let refused = review::accept(&mut tx, held[0].id, fam.user("alex"), None)
        .await
        .expect_err("an encounter with unknown status must not be accepted silently");
    assert_eq!(refused.coded_code(), Some(HELD_UNKNOWN_VISIT_STATUS), "{refused}");
    let edits = json!({"visit_status": "completed"});
    let id = review::accept(&mut tx, held[0].id, fam.user("alex"), Some(&edits)).await?[0];
    let (status, fhir_status): (String, String) =
        sqlx::query_as("select visit_status, fhir->>'status' from encounter where id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(status, "completed");
    assert_eq!(fhir_status, "unknown");
    Ok(())
}

#[tokio::test]
async fn a_visit_writer_started_before_a_schema_upgrade_refuses_the_correction() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let saved = manually_edited_visit(&mut tx, &env, &fam).await?;
    sqlx::query("insert into schema_migrations (version, name, checksum) values (9999, 'future', 'synthetic')")
        .execute(&mut *tx)
        .await?;
    let error = edit_visit_end(&mut tx, profile, fam.user("alex"), saved, "2026-05-12T08:00:00Z")
        .await
        .expect_err("an older writer cannot safely replace the visit");
    assert!(error.to_string().contains("newer than the code"), "{error}");
    let current = list_records(&mut tx, "visit", profile, None, true).await?;
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["id"], json!(saved));
    Ok(())
}

#[tokio::test]
async fn a_corrected_visit_end_survives_an_unchanged_reexport() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");

    // the visit ends before it starts: held without its end, then corrected in review
    let (d1, _) = import(&mut tx, &env, &fam, ISSUER, "export-1", encounter(BAD_END)?).await?;
    let held = held_visits(&mut tx, d1).await?;
    assert_eq!(held.len(), 1);
    let edits = json!({"period_end": "2026-05-12T09:15:00+02:00"});
    review::accept(&mut tx, held[0].id, fam.user("alex"), Some(&edits)).await?;
    let corrected = json!("2026-05-12T07:15:00+00:00");

    // the same issuer sends the identical Encounter again: a duplicate, nothing to review
    let (d2, again) = import(&mut tx, &env, &fam, ISSUER, "export-2", encounter(BAD_END)?).await?;
    assert_eq!(again.reasons.get("duplicate"), Some(&1), "{again:?}");
    assert!(!again.reasons.contains_key("conflict"), "{again:?}");
    assert!(held_visits(&mut tx, d2).await?.is_empty());
    let visits = list_records(&mut tx, "visit", p, None, true).await?;
    assert_eq!(visits.len(), 1);
    assert_eq!(visits[0]["period_end"], corrected);

    // control: a changed end is a new upstream version and waits as a conflict
    let (d3, changed) = import(
        &mut tx,
        &env,
        &fam,
        ISSUER,
        "export-3",
        encounter("2026-05-12T10:00:00+02:00")?,
    )
    .await?;
    assert!(!changed.reasons.contains_key("duplicate"), "{changed:?}");
    let held = held_visits(&mut tx, d3).await?;
    assert_eq!(held.len(), 1);
    assert!(
        held[0].payload["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .any(|c| c["name"] == "upstream_version" && c["reason"] == "conflict"),
        "{:?}",
        held[0].payload
    );
    assert_eq!(held[0].payload["supersedes"], json!(visits[0]["id"]));
    Ok(())
}

#[tokio::test]
async fn a_visit_accepted_without_edits_is_skipped_on_reexport() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (doc, _) = import(&mut tx, &env, &fam, ISSUER, "original", encounter(BAD_END)?).await?;
    let held = held_visits(&mut tx, doc).await?;
    assert_eq!(held.len(), 1);
    review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;

    for (export, end) in [
        ("unchanged", BAD_END),
        ("different-bad-end", "2026-05-10T09:00:00+02:00"),
    ] {
        let (doc, summary) = import(&mut tx, &env, &fam, ISSUER, export, encounter(end)?).await?;
        assert_eq!(summary.reasons.get("duplicate"), Some(&1), "{summary:?}");
        assert!(held_visits(&mut tx, doc).await?.is_empty());
    }
    let visits = list_records(&mut tx, "visit", fam.profile("alex"), None, true).await?;
    assert_eq!(visits.len(), 1);
    assert!(visits[0]["period_end"].is_null());
    Ok(())
}

#[tokio::test]
async fn the_same_visit_from_another_issuer_is_skipped() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (doc, _) = import(&mut tx, &env, &fam, ISSUER, "original", encounter(BAD_END)?).await?;
    let held = held_visits(&mut tx, doc).await?;
    assert_eq!(held.len(), 1);
    review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;

    let (doc, summary) = import(
        &mut tx,
        &env,
        &fam,
        "urn:synthetic-issuer-y",
        "reexport",
        encounter(BAD_END)?,
    )
    .await?;
    assert_eq!(summary.reasons.get("duplicate"), Some(&1), "{summary:?}");
    assert!(held_visits(&mut tx, doc).await?.is_empty());
    let visits = list_records(&mut tx, "visit", fam.profile("alex"), None, true).await?;
    assert_eq!(visits.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_manual_visit_edit_keeps_its_import_identity() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let current_id = manually_edited_visit(&mut tx, &env, &fam).await?;

    let (again, summary) = import(&mut tx, &env, &fam, ISSUER, "reexport", encounter(BAD_END)?).await?;
    assert_eq!(summary.reasons.get("duplicate"), Some(&1), "{summary:?}");
    assert!(held_visits(&mut tx, again).await?.is_empty());
    let current = list_records(&mut tx, "visit", profile, None, true).await?;
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["id"], json!(current_id));
    assert_eq!(current[0]["period_end"], "2026-05-12T07:45:00+00:00");

    let (changed, _) = import(
        &mut tx,
        &env,
        &fam,
        ISSUER,
        "changed",
        encounter("2026-05-12T10:00:00+02:00")?,
    )
    .await?;
    let held = held_visits(&mut tx, changed).await?;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].payload["supersedes"], json!(current_id));
    let approved = review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?[0];
    let current = list_records(&mut tx, "visit", profile, None, true).await?;
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["id"], json!(approved));
    assert_eq!(current[0]["supersedes"], json!(current_id));
    Ok(())
}

async fn manually_edited_visit(
    conn: &mut PgConnection,
    env: &Env,
    fam: &ownhealth_core::demo::Family,
) -> anyhow::Result<Uuid> {
    let profile = fam.profile("alex");
    let (first, _) = import(&mut *conn, env, fam, ISSUER, "original", encounter(BAD_END)?).await?;
    let held = held_visits(&mut *conn, first).await?;
    let original = review::accept(&mut *conn, held[0].id, fam.user("alex"), None).await?[0];

    let mut current_id = original;
    for end in ["2026-05-12T07:15:00Z", "2026-05-12T07:45:00Z"] {
        current_id = edit_visit_end(conn, profile, fam.user("alex"), current_id, end).await?;
    }
    Ok(current_id)
}

#[tokio::test]
async fn reviewed_encounter_reexports_resolve_to_the_manual_visit_version() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let manual = manually_edited_visit(&mut tx, &env, &fam).await?;
    for (export, end) in [
        ("reviewed-unchanged", BAD_END),
        ("reviewed-changed", "2026-05-12T10:00:00+02:00"),
    ] {
        let doc = store_doc(
            &mut tx,
            &env.blobs,
            &fam,
            "alex",
            &bundle(ISSUER, export, encounter(end)?)?,
            "visit.json",
            JSON,
        )
        .await?;
        ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc).await?;
        let summary = import_fhir(&mut tx, &env.blobs, doc).await?;
        assert_eq!((summary.accepted, summary.queued), (0, 1), "{summary:?}");
        let held = held_visits(&mut tx, doc).await?;
        assert_eq!(held.len(), 1);
        assert!(held[0].payload["supersedes"].is_null());

        let ids = review::accept(&mut tx, held[0].id, fam.user("alex"), None).await?;
        let current = list_records(&mut tx, "visit", profile, None, true).await?;
        assert_eq!(current.len(), 1, "approval added a second visit for {export}");
        if end == BAD_END {
            assert!(ids.is_empty());
            assert_eq!(current[0]["id"], json!(manual));
            assert_eq!(current[0]["period_end"], "2026-05-12T07:45:00+00:00");
        } else {
            assert_eq!(ids.len(), 1);
            assert_eq!(current[0]["id"], json!(ids[0]));
            assert_eq!(current[0]["supersedes"], json!(manual));
            assert_eq!(current[0]["period_end"], "2026-05-12T08:00:00+00:00");
        }
    }
    Ok(())
}

async fn edit_visit_end(
    conn: &mut PgConnection,
    profile: Uuid,
    user: Uuid,
    current: Uuid,
    end: &str,
) -> anyhow::Result<Uuid> {
    let mut fields = list_records(&mut *conn, "visit", profile, None, true)
        .await?
        .into_iter()
        .find(|row| row["id"] == json!(current))
        .expect("current visit");
    fields.shift_remove("fhir");
    fields.insert("period_end".into(), json!(end));
    let record = RecordIn::from_json("visit", Value::Object(fields))?;
    Ok(supersede_record(
        conn,
        current,
        &record,
        &SrcRef::New(SrcIn::manual(Some(user))),
        "person",
        "corrected",
    )
    .await?
    .id)
}

#[tokio::test]
async fn a_queued_visit_correction_follows_a_later_manual_edit() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let user = fam.user("alex");
    let saved = manually_edited_visit(&mut tx, &env, &fam).await?;

    let (doc, _) = import(
        &mut tx,
        &env,
        &fam,
        ISSUER,
        "changed",
        encounter("2026-05-12T10:00:00+02:00")?,
    )
    .await?;
    let held = held_visits(&mut tx, doc).await?;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].payload["supersedes"], json!(saved));

    let (reexport, skipped) = import(
        &mut tx,
        &env,
        &fam,
        ISSUER,
        "newer-change",
        encounter("2026-05-12T11:00:00+02:00")?,
    )
    .await?;
    assert_eq!(skipped.reasons.get("duplicate"), Some(&1), "{skipped:?}");
    assert!(held_visits(&mut tx, reexport).await?.is_empty());
    assert_eq!(held_visits(&mut tx, doc).await?[0].payload, held[0].payload);

    let latest = edit_visit_end(&mut tx, profile, user, saved, "2026-05-12T07:55:00Z").await?;
    let item = held[0].id;

    {
        use sqlx::Connection as _;

        // A correction queued before this feature still uses the saved version.
        let mut legacy = tx.begin().await?;
        sqlx::query("update review_item set payload = payload - 'follow_visit_edits' where id = $1")
            .bind(item)
            .execute(&mut *legacy)
            .await?;
        assert!(matches!(
            review::accept(&mut legacy, item, user, None).await,
            Err(ownhealth_core::Error::Lifecycle(_))
        ));
        legacy.rollback().await?;

        // A withdrawn lineage does not turn a correction into a separate visit: it comes after the withdrawn one.
        let mut removed = tx.begin().await?;
        ownhealth_core::lifecycle::retract(&mut removed, "encounter", latest, "corrected in error").await?;
        let stored = review::accept(&mut removed, item, user, None).await?;
        let visits = list_records(&mut removed, "visit", profile, None, true).await?;
        assert_eq!(visits.len(), 1, "{visits:?}");
        assert_eq!(visits[0]["id"], json!(stored[0]));
        assert_eq!(visits[0]["supersedes"], json!(latest));
        removed.rollback().await?;
    }

    let approved = review::accept(&mut tx, item, user, None).await?[0];
    let current = list_records(&mut tx, "visit", profile, None, true).await?;
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["id"], json!(approved));
    assert_eq!(current[0]["supersedes"], json!(latest));
    assert_eq!(current[0]["period_end"], "2026-05-12T08:00:00+00:00");
    Ok(())
}

#[tokio::test]
async fn visit_approval_follows_a_manual_edit_that_commits_while_it_waits() -> R {
    use std::time::Duration;

    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let user = fam.user("alex");
    let saved = manually_edited_visit(&mut tx, &env, &fam).await?;
    let (doc, _) = import(
        &mut tx,
        &env,
        &fam,
        ISSUER,
        "changed",
        encounter("2026-05-12T10:00:00+02:00")?,
    )
    .await?;
    let held = held_visits(&mut tx, doc).await?.remove(0);
    assert_eq!(held.payload["supersedes"], json!(saved));
    tx.commit().await?;

    let mut edit = env.tx().await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *edit)
        .await?;
    let latest = edit_visit_end(&mut edit, profile, user, saved, "2026-05-12T07:55:00Z").await?;
    let mut approve = env.tx().await?;
    let reviewer: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *approve)
        .await?;
    let (approved, ()) = tokio::try_join!(
        async {
            let ids = review::accept(&mut approve, held.id, user, None).await?;
            approve.commit().await?;
            Ok::<_, anyhow::Error>(ids)
        },
        async {
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let waiting: bool = sqlx::query_scalar("select $2 = any(pg_blocking_pids($1))")
                        .bind(reviewer)
                        .bind(blocker)
                        .fetch_one(&env.db.pool)
                        .await?;
                    if waiting {
                        return Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await??;
            edit.commit().await?;
            Ok(())
        }
    )?;

    let mut tx = env.tx().await?;
    let visits = list_records(&mut tx, "visit", profile, None, true).await?;
    assert_eq!(visits.len(), 1);
    assert_eq!(visits[0]["id"], json!(approved[0]));
    assert_eq!(visits[0]["supersedes"], json!(latest));
    Ok(())
}

/// An approval and a correction by hand of the same visit take their locks in one order. The correction here
/// already holds the lock that every new version of a visit takes first. An approval that held the stored visit by
/// then would wait for the correction while the correction waits for it, until the database stops one of them.
#[tokio::test]
async fn an_approval_and_a_correction_of_one_visit_never_wait_for_each_other() -> R {
    // the held visit names its stored version, or it comes from a reviewed file and names none
    for reviewed in [false, true] {
        let env = Env::new().await?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let (profile, user) = (fam.profile("alex"), fam.user("alex"));
        let saved = manually_edited_visit(&mut tx, &env, &fam).await?;
        let file = bundle(ISSUER, "changed", encounter("2026-05-12T10:00:00+02:00")?)?;
        let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &file, "visit.json", JSON).await?;
        if reviewed {
            ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc).await?;
        }
        import_fhir(&mut tx, &env.blobs, doc).await?;
        let held = held_visits(&mut tx, doc).await?.remove(0);
        assert_eq!(held.payload["supersedes"].is_null(), reviewed);
        tx.commit().await?;

        let mut correcting = env.tx().await?;
        // the database stops the correction, never the approval, if the two wait for each other
        sqlx::query("set local deadlock_timeout = '10ms'")
            .execute(&mut *correcting)
            .await?;
        let holder = backend(&mut correcting).await?;
        ownhealth_core::lock_set::lock_record_writers(&mut correcting, profile, &["encounter"]).await?;
        let mut approving = env.tx().await?;
        sqlx::query("set local deadlock_timeout = '60s'")
            .execute(&mut *approving)
            .await?;
        let waiter = backend(&mut approving).await?;
        let (approved, corrected) = tokio::join!(review::accept(&mut approving, held.id, user, None), async {
            waits_for(&env.db.pool, waiter, holder).await?;
            let id = edit_visit_end(&mut correcting, profile, user, saved, "2026-05-12T07:55:00Z").await?;
            correcting.commit().await?;
            anyhow::Ok(id)
        });
        assert!(corrected.is_ok(), "the correction failed: {corrected:?}");
        // what the approval does with the corrected visit is not this test's: it may refuse to replace it
        assert!(!format!("{approved:?}").contains("deadlock"), "{approved:?}");
        if approved.is_ok() {
            approving.commit().await?;
        } else {
            approving.rollback().await?;
        }
        let visits = list_records(&mut *env.tx().await?, "visit", profile, None, true).await?;
        assert_eq!(visits.len(), 1, "{visits:?}");
    }
    Ok(())
}

/// A withdrawal takes the stored visit alone, so an approval can wait for one. Once it commits, the approval stores the
/// update after the withdrawn visit, which stays withdrawn, as it does for a result (issue 684). A refusal would leave
/// a question that nobody can answer with yes, and the open question holds back every later file of the visit.
#[tokio::test]
async fn visit_approval_follows_a_withdrawal_that_commits_while_it_waits() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (profile, user) = (fam.profile("alex"), fam.user("alex"));
    let saved = manually_edited_visit(&mut tx, &env, &fam).await?;
    let changed = encounter("2026-05-12T10:00:00+02:00")?;
    let (doc, _) = import(&mut tx, &env, &fam, ISSUER, "changed", changed).await?;
    let held = held_visits(&mut tx, doc).await?.remove(0);
    assert_eq!(held.payload["supersedes"], json!(saved));
    tx.commit().await?;

    let mut withdrawing = env.tx().await?;
    let holder = backend(&mut withdrawing).await?;
    retract_record(&mut withdrawing, "visit", saved, "synthetic entry error").await?;
    let mut approving = env.tx().await?;
    let waiter = backend(&mut approving).await?;
    let (approved, withdrawn) = tokio::join!(review::accept(&mut approving, held.id, user, None), async {
        waits_for(&env.db.pool, waiter, holder).await?;
        withdrawing.commit().await?;
        anyhow::Ok(())
    });
    withdrawn?;
    let stored = approved?;
    approving.commit().await?;

    let mut tx = env.tx().await?;
    let visits = list_records(&mut tx, "visit", profile, None, true).await?;
    assert_eq!(visits.len(), 1, "{visits:?}");
    assert_eq!(visits[0]["id"], json!(stored[0]));
    assert_eq!(visits[0]["supersedes"], json!(saved));
    let old: String = sqlx::query_scalar("select status from encounter where id = $1")
        .bind(saved)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(old, "retracted");
    Ok(())
}

/// Answer once backend `waiter` waits for a lock that backend `holder` has. An error after 30 s.
async fn waits_for(pool: &sqlx::PgPool, waiter: i32, holder: i32) -> R {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let waits: bool = sqlx::query_scalar("select $1 = any(pg_blocking_pids($2))")
                .bind(holder)
                .bind(waiter)
                .fetch_one(pool)
                .await?;
            if waits {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the approval never waited"))?
}
