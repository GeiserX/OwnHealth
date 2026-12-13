//! Health log records through the shared engine: doses taken or skipped (core-data-28), and the
//! versioned write every health log kind uses.

use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, supersede_record};
use ownhealth_core::testing::TestDb;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

type R = anyhow::Result<()>;

async fn family(conn: &mut PgConnection) -> anyhow::Result<Family> {
    Ok(create_rivera_family(conn, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?)
}

fn manual(f: &Family, profile: Uuid) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile),
        label: Some("manual".into()),
        ..SrcIn::manual(Some(f.user("alex")))
    })
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

async fn course(c: &mut PgConnection, f: &Family, profile: Uuid, name: &str, labels: &[&str]) -> anyhow::Result<Uuid> {
    let record = RecordIn::from_json(
        "medication",
        json!({"profile_id": profile, "kind": "medication", "name": name, "strength": "400 mg",
               "dose_text": "1 tablet twice a day", "med_status": "active", "started": "2026-03-01",
               "sensitivity": labels}),
    )?;
    Ok(
        add_record(c, &record, &manual(f, profile), RecordOptions::new("person"))
            .await?
            .id,
    )
}

#[tokio::test]
async fn a_partial_dose_and_a_skip_survive_a_change_to_their_course() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let src = manual(&f, alex);
    let opts = WriteOptions::new("person", false);
    let spec = kinds::DOSE_EVENT;
    let course_v1 = course(&mut c, &f, alex, "Synthetic ibuprofen", &[]).await?;

    // Morning: half a tablet. Evening: an explicit skip. The midday dose is never logged.
    let half = log::add(
        &mut c,
        spec,
        alex,
        &obj(
            json!({"course_id": course_v1, "dose_state": "taken", "scheduled_at": "2026-03-02T08:00:00+01:00",
                    "occurred_at": "2026-03-02T08:20:00+01:00", "dose": "0.5", "unit": "tablet", "route": "oral"}),
        ),
        &[],
        &src,
        &opts,
    )
    .await?;
    let skip = log::add(
        &mut c,
        spec,
        alex,
        &obj(
            json!({"course_id": course_v1, "dose_state": "skipped", "scheduled_at": "2026-03-02T20:00:00+01:00",
                    "reason": "felt fine"}),
        ),
        &[],
        &src,
        &opts,
    )
    .await?;

    // The course changes: a new version with another dose. The logged doses keep the old version.
    let record = RecordIn::from_json(
        "medication",
        json!({"profile_id": alex, "kind": "medication", "name": "Synthetic ibuprofen", "strength": "600 mg",
               "dose_text": "1 tablet three times a day", "med_status": "active", "started": "2026-03-01"}),
    )?;
    let course_v2 = supersede_record(&mut c, course_v1, &record, &src, "person", "dose raised")
        .await?
        .id;
    assert_ne!(course_v1, course_v2);

    let rows = log::list(&mut c, spec, alex, None, false, VersionView::Current).await?;
    assert_eq!(
        rows.len(),
        2,
        "two logged events, nothing invented for the unlogged dose: {rows:?}"
    );
    assert_eq!(
        rows[0]["id"],
        json!(skip.id),
        "newest first by when it was due or taken"
    );
    assert_eq!(rows[0]["dose_state"], "skipped");
    assert_eq!(rows[0]["occurred_at"], Value::Null, "a skip has no time taken");
    assert_eq!(rows[1]["id"], json!(half.id));
    assert_eq!(rows[1]["dose"], json!(0.5));
    assert_eq!(rows[1]["unit"], "tablet");
    assert_eq!(rows[1]["occurred_at"], "2026-03-02T07:20:00Z");
    for row in &rows {
        assert_eq!(
            row["course_id"],
            json!(course_v1),
            "the version the dose was logged against"
        );
        assert_eq!(
            row["medicine"], "Synthetic ibuprofen",
            "the course name is kept on the record"
        );
    }

    // A correction is a patch: the amount changes, the unit, course and times stay.
    let fixed = log::correct(
        &mut c,
        spec,
        alex,
        half.id,
        &obj(json!({"dose": 1, "route": null})),
        None,
        &src,
        &opts,
        "whole tablet",
    )
    .await?;
    let row = log::get(&mut c, spec, alex, fixed.id, false)
        .await?
        .expect("new version");
    assert_eq!(row["dose"], json!(1));
    assert_eq!(row["unit"], "tablet");
    assert_eq!(row["route"], Value::Null, "an explicit null clears");
    assert_eq!(row["course_id"], json!(course_v1));
    assert_eq!(row["supersedes"], json!(half.id));
    let history = log::history(&mut c, spec, alex, fixed.id, false).await?;
    assert!(
        log::history(&mut c, spec, f.profile("sam"), fixed.id, true)
            .await?
            .is_empty()
    );
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["superseded_at"], history[1]["recorded_at"]);
    assert_eq!(history[0]["status"], "superseded");
    assert_eq!(history[0]["dose"], json!(0.5));
    assert_eq!(history[0]["status_reason"], "whole tablet");

    // The superseded version cannot be corrected again, and the other profile's id is refused.
    let again = log::correct(
        &mut c,
        spec,
        alex,
        half.id,
        &obj(json!({"dose": 2})),
        None,
        &src,
        &opts,
        "",
    )
    .await;
    assert!(again.is_err(), "only the current version changes");
    let other = log::correct(
        &mut c,
        spec,
        f.profile("sam"),
        fixed.id,
        &obj(json!({"dose": 2})),
        None,
        &src,
        &opts,
        "",
    )
    .await;
    assert!(other.is_err(), "another profile's record");

    log::retract(&mut c, spec, alex, skip.id, "logged by mistake").await?;
    let rows = log::list(&mut c, spec, alex, None, false, VersionView::Current).await?;
    assert_eq!(rows.len(), 1);
    let all = log::list(&mut c, spec, alex, None, false, VersionView::All).await?;
    assert_eq!(
        all.len(),
        3,
        "the retracted and the superseded versions stay in history"
    );

    let different = course(&mut c, &f, alex, "Synthetic replacement", &[]).await?;
    let relinked = log::correct(
        &mut c,
        spec,
        alex,
        fixed.id,
        &obj(json!({"course_id": different})),
        None,
        &src,
        &opts,
        "wrong course",
    )
    .await?;
    let row = log::get(&mut c, spec, alex, relinked.id, false)
        .await?
        .expect("relinked dose");
    assert_eq!(row["medicine"], "Synthetic replacement");
    assert_eq!(row["unit"], "tablet");
    Ok(())
}

#[tokio::test]
async fn a_dose_is_never_less_private_than_its_course() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let src = manual(&f, alex);
    let spec = kinds::DOSE_EVENT;
    let private = course(&mut c, &f, alex, "Synthetic sertraline", &["mental_health"]).await?;

    // A writer who cannot see sensitive records cannot link this course: it reads as unknown.
    let refused = log::add(
        &mut c,
        spec,
        alex,
        &obj(json!({"course_id": private, "dose_state": "taken", "occurred_at": "2026-03-02T08:00:00Z"})),
        &[],
        &src,
        &WriteOptions::new("person", false),
    )
    .await
    .expect_err("hidden course");
    assert!(
        refused.to_string().starts_with("course_id: unknown or unavailable"),
        "{refused}"
    );

    // A writer who can: the dose carries the course's label though the writer named none.
    let dose = log::add(
        &mut c,
        spec,
        alex,
        &obj(json!({"course_id": private, "dose_state": "taken", "occurred_at": "2026-03-02T08:00:00Z"})),
        &[],
        &src,
        &WriteOptions::new("person", true),
    )
    .await?;
    let row = log::get(&mut c, spec, alex, dose.id, true).await?.expect("dose");
    assert_eq!(row["sensitivity"], json!(["mental_health"]));
    assert!(
        log::get(&mut c, spec, alex, dose.id, false).await?.is_none(),
        "hidden from a reader without read:sensitive"
    );
    assert!(
        log::list(&mut c, spec, alex, None, false, VersionView::All)
            .await?
            .is_empty()
    );

    // Clearing the labels on a correction cannot drop the course's label while the link stays.
    let fixed = log::correct(
        &mut c,
        spec,
        alex,
        dose.id,
        &obj(json!({"note": "with breakfast"})),
        Some(&[]),
        &src,
        &WriteOptions::new("person", true),
        "",
    )
    .await?;
    let row = log::get(&mut c, spec, alex, fixed.id, true).await?.expect("dose");
    assert_eq!(row["sensitivity"], json!(["mental_health"]));
    assert_eq!(row["note"], "with breakfast");
    assert!(log::history(&mut c, spec, alex, fixed.id, false).await?.is_empty());
    assert_eq!(log::history(&mut c, spec, alex, fixed.id, true).await?.len(), 2);

    // A link into another profile is refused even for a writer who sees everything.
    let sams = course(&mut c, &f, f.profile("sam"), "Synthetic sam course", &[]).await?;
    let foreign = log::add(
        &mut c,
        spec,
        alex,
        &obj(json!({"course_id": sams, "dose_state": "taken", "occurred_at": "2026-03-02T08:00:00Z"})),
        &[],
        &src,
        &WriteOptions::new("person", true),
    )
    .await;
    assert!(foreign.is_err(), "same-profile references only");
    let failed = log::correct(
        &mut c,
        spec,
        alex,
        fixed.id,
        &obj(json!({"course_id": sams})),
        None,
        &src,
        &WriteOptions::new("person", true),
        "incorrect course",
    )
    .await;
    assert!(failed.is_err(), "a correction cannot move the link to another profile");
    let kept = log::get(&mut c, spec, alex, fixed.id, true)
        .await?
        .expect("old version");
    assert_eq!(kept["status"], "current");
    assert_eq!(kept["course_id"], json!(private));
    Ok(())
}

#[tokio::test]
async fn health_log_rows_are_immutable_except_for_their_lifecycle() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let dose = log::add(
        &mut c,
        kinds::DOSE_EVENT,
        alex,
        &obj(json!({"medicine": "Synthetic paracetamol", "dose_state": "unknown", "scheduled_at": "2026-03-02T08:00:00Z"})),
        &[],
        &manual(&f, alex),
        &WriteOptions::new("person", false),
    )
    .await?;
    let r = sqlx::query("update dose_event set dose_state = 'taken' where id = $1")
        .bind(dose.id)
        .execute(&mut *c)
        .await;
    assert!(r.is_err(), "the lifecycle guard refuses a direct edit");
    Ok(())
}

#[tokio::test]
async fn a_kept_course_may_be_retracted_but_a_new_link_cannot_be() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let pid = f.profile("alex");
    let src = manual(&f, pid);
    let spec = kinds::DOSE_EVENT;
    let opts = WriteOptions::new("person", true);
    let linked = course(&mut c, &f, pid, "Synthetic course", &["mental_health"]).await?;
    let fields = obj(json!({"course_id": linked, "dose_state":"taken", "occurred_at":"2026-03-02T08:00:00Z"}));
    let dose = log::add(&mut c, spec, pid, &fields, &[], &src, &opts).await?;
    ownhealth_core::lifecycle::retract(&mut c, "medication_statement", linked, "duplicate").await?;
    assert!(log::add(&mut c, spec, pid, &fields, &[], &src, &opts).await.is_err());
    let patch = obj(json!({"occurred_at":"2026-03-02T08:15:00Z"}));
    let fixed = log::correct(&mut c, spec, pid, dose.id, &patch, Some(&[]), &src, &opts, "time").await?;
    let row = log::get(&mut c, spec, pid, fixed.id, true)
        .await?
        .expect("corrected dose");
    assert_eq!(row["course_id"], json!(linked));
    assert_eq!(row["sensitivity"], json!(["mental_health"]));
    assert_eq!(row["occurred_at"], "2026-03-02T08:15:00Z");
    Ok(())
}

#[test]
fn unknown_and_skipped_preserve_occurrence_separately_from_schedule() -> R {
    let spec = kinds::DOSE_EVENT;
    for state in ["unknown", "skipped"] {
        for due in [None, Some("2026-03-02T08:00:00Z")] {
            let raw = obj(
                json!({"medicine":"Synthetic course", "dose_state":state, "scheduled_at":due,
                "occurred_at":"2026-03-02T08:15:00Z"}),
            );
            let resource = log::fhir_resource(spec, &raw);
            let back = (spec.from_fhir)(&resource).expect("valid administration");
            let normalized = log::normalize(spec, &back, None)?;
            assert_eq!(normalized["occurred_at"], raw["occurred_at"], "{state}");
            assert_eq!(normalized["scheduled_at"], raw["scheduled_at"], "{state}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn nested_item_links_check_profile_visibility_and_inherit_labels() -> R {
    use log::{Field, KindSpec, LinkTarget, Ty};
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let pid = f.profile("alex");
    let src = manual(&f, pid);
    // Exercise an unregistered kind without installing a production migration.
    sqlx::query("create temporary table item_log (like dose_event including defaults, items jsonb)")
        .execute(&mut *c)
        .await?;
    const CHILD: Field = Field::req(
        "course_id",
        Ty::Link(LinkTarget {
            table: "medication_statement",
            mcp_kind: Some("medication"),
            copy: Some(("name", "medicine")),
        }),
    );
    const FIELDS: &[Field] = &[
        Field::req("dose_state", Ty::Enum(kinds::DOSE_STATES)),
        Field::req(
            "items",
            Ty::Items {
                fields: &[Field::req(
                    "parts",
                    Ty::Items {
                        fields: &[CHILD, Field::opt("medicine", Ty::Text(500))],
                        max: 3,
                    },
                )],
                max: 3,
            },
        ),
    ];
    let spec = &KindSpec {
        table: "item_log",
        fields: FIELDS,
        check: |_| Ok(()),
        ..*kinds::DOSE_EVENT
    };
    let fields = |id| obj(json!({"dose_state":"unknown","items":[{"parts":[{"course_id":id}]}]}));
    let other = course(&mut c, &f, f.profile("sam"), "Synthetic other", &[]).await?;
    let private = course(&mut c, &f, pid, "Synthetic private", &["mental_health"]).await?;
    let full = WriteOptions::new("person", true);
    let limited = WriteOptions::new("person", false);
    for (id, opts) in [(other, &full), (private, &limited)] {
        let err = log::add(&mut c, spec, pid, &fields(id), &[], &src, opts)
            .await
            .expect_err("unavailable link");
        assert!(err.to_string().contains("unknown or unavailable"), "{err}");
    }
    let saved = log::add(&mut c, spec, pid, &fields(private), &[], &src, &full).await?;
    let row = log::get(&mut c, spec, pid, saved.id, true).await?.expect("included");
    assert_eq!(row["sensitivity"], json!(["mental_health"]));
    assert_eq!(row["items"][0]["parts"][0]["medicine"], "Synthetic private");
    assert!(log::get(&mut c, spec, pid, saved.id, false).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn live_course_labels_protect_snapshots_history_and_new_links() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let pid = f.profile("alex");
    let src = manual(&f, pid);
    let spec = kinds::DOSE_EVENT;
    let opts = WriteOptions::new("person", false);
    let v1 = course(&mut c, &f, pid, "Synthetic course", &[]).await?;
    let fields = obj(json!({"course_id":v1, "dose_state":"taken", "occurred_at":"2026-03-02T08:00:00Z"}));
    let dose = log::add(&mut c, spec, pid, &fields, &[], &src, &opts).await?;
    let cutoff = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *c)
        .await?;
    let med = RecordIn::from_json(
        "medication",
        json!({"profile_id":pid,"name":"Synthetic course","sensitivity":["mental_health"]}),
    )?;
    supersede_record(&mut c, v1, &med, &src, "person", "private").await?;
    assert!(log::get(&mut c, spec, pid, dose.id, false).await?.is_none());
    assert!(
        log::list(&mut c, spec, pid, Some(cutoff), false, VersionView::All)
            .await?
            .is_empty()
    );
    assert!(log::history(&mut c, spec, pid, dose.id, false).await?.is_empty());
    let row = log::get(&mut c, spec, pid, dose.id, true).await?.expect("allowed");
    assert_eq!(row["sensitivity"], json!(["mental_health"]));
    assert_eq!(row["course_id"], json!(v1));
    assert!(log::add(&mut c, spec, pid, &fields, &[], &src, &opts).await.is_err());
    Ok(())
}

#[tokio::test]
async fn copied_course_names_use_the_medicine_length_limit() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let pid = f.profile("alex");
    let linked = course(&mut c, &f, pid, &"x".repeat(501), &[]).await?;
    let fields = obj(json!({"course_id": linked, "dose_state":"taken", "occurred_at":"2026-03-02T08:00:00Z"}));
    let err = log::add(
        &mut c,
        kinds::DOSE_EVENT,
        pid,
        &fields,
        &[],
        &manual(&f, pid),
        &WriteOptions::new("person", true),
    )
    .await
    .expect_err("invalid copy");
    assert!(
        matches!(err, ownhealth_core::Error::Invalid(ref s) if s.starts_with("medicine:") && s.contains("500")),
        "{err}"
    );
    Ok(())
}

// ------------------------------------------------------------- device_use --

async fn procedure(
    c: &mut PgConnection,
    f: &Family,
    profile: Uuid,
    text: &str,
    performed: &str,
    labels: &[&str],
) -> anyhow::Result<Uuid> {
    let record = RecordIn::from_json(
        "procedure",
        json!({"profile_id": profile, "kind": "procedure", "text": text, "performed": performed,
               "sensitivity": labels}),
    )?;
    Ok(
        add_record(c, &record, &manual(f, profile), RecordOptions::new("person"))
            .await?
            .id,
    )
}

fn with_identifier<'a>(rows: &'a [Map<String, Value>], identifier: &str) -> Vec<&'a Map<String, Value>> {
    rows.iter().filter(|r| r["identifier"] == identifier).collect()
}

#[tokio::test]
async fn two_devices_of_one_model_stay_apart_through_removal_and_replacement() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let src = manual(&f, alex);
    let opts = WriteOptions::new("person", false);
    let spec = kinds::DEVICE_USE;
    let placement = procedure(&mut c, &f, alex, "Synthetic lead placement", "2024-05-02", &[]).await?;

    let device = |identifier: &str, placed: &str| {
        obj(
            json!({"device_type": "Neurostimulator", "manufacturer": "Synthetic Medical", "model": "SM-100",
                   "identifier": identifier, "site": "lower back", "placed_on": placed,
                   "placement_procedure_id": placement}),
        )
    };
    let first = log::add(&mut c, spec, alex, &device("SN-A", "2024-05-02"), &[], &src, &opts).await?;
    let second = log::add(&mut c, spec, alex, &device("SN-B", "2024-05-02"), &[], &src, &opts).await?;
    assert_ne!(first.id, second.id, "the same model twice is two records");

    // Removal is a correction of that one device; the other stays in place.
    let removal = procedure(&mut c, &f, alex, "Synthetic device removal", "2026-03-01", &[]).await?;
    let early = log::correct(
        &mut c,
        spec,
        alex,
        first.id,
        &obj(json!({"removed_on": "2024-05-01"})),
        None,
        &src,
        &opts,
        "removed",
    )
    .await
    .expect_err("removed before it was placed");
    assert!(early.to_string().starts_with("removed_on:"), "{early}");
    let removed = log::correct(
        &mut c,
        spec,
        alex,
        first.id,
        &obj(json!({"removed_on": "2026-03-01", "removal_procedure_id": removal})),
        None,
        &src,
        &opts,
        "removed",
    )
    .await?;
    let replacement = log::add(&mut c, spec, alex, &device("SN-C", "2026-03-01"), &[], &src, &opts).await?;

    let current = log::list(&mut c, spec, alex, None, false, VersionView::Current).await?;
    assert_eq!(current.len(), 3, "{current:?}");
    assert_eq!(current[0]["id"], json!(replacement.id), "newest placement first");
    let a = with_identifier(&current, "SN-A");
    assert_eq!(a.len(), 1);
    assert_eq!(a[0]["id"], json!(removed.id));
    assert_eq!(a[0]["removed_on"], "2026-03-01");
    assert_eq!(a[0]["placed_on"], "2024-05-02", "kept from the first version");
    assert_eq!(a[0]["placement_procedure_id"], json!(placement));
    assert_eq!(a[0]["removal_procedure_id"], json!(removal));
    let b = with_identifier(&current, "SN-B");
    assert_eq!(b.len(), 1);
    assert_eq!(b[0]["id"], json!(second.id));
    assert_eq!(b[0]["removed_on"], Value::Null, "the other device is still in place");

    let all = log::list(&mut c, spec, alex, None, false, VersionView::All).await?;
    let history = with_identifier(&all, "SN-A");
    assert_eq!(history.len(), 2, "both versions of the removed device");
    assert!(
        history
            .iter()
            .any(|r| r["status"] == "superseded" && r["removed_on"].is_null())
    );
    assert_eq!(log::history(&mut c, spec, alex, removed.id, false).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_device_is_never_less_private_than_the_procedure_it_links() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let src = manual(&f, alex);
    let spec = kinds::DEVICE_USE;
    let private = procedure(
        &mut c,
        &f,
        alex,
        "Synthetic IUD placement",
        "2025-01-10",
        &["reproductive"],
    )
    .await?;
    let fields = obj(json!({"device_type": "Intrauterine device", "placed_on": "2025-01-10",
                            "placement_procedure_id": private}));

    let refused = log::add(
        &mut c,
        spec,
        alex,
        &fields,
        &[],
        &src,
        &WriteOptions::new("person", false),
    )
    .await
    .expect_err("hidden procedure");
    assert!(
        refused
            .to_string()
            .starts_with("placement_procedure_id: unknown or unavailable"),
        "{refused}"
    );
    let device = log::add(
        &mut c,
        spec,
        alex,
        &fields,
        &[],
        &src,
        &WriteOptions::new("person", true),
    )
    .await?;
    let row = log::get(&mut c, spec, alex, device.id, true).await?.expect("device");
    assert_eq!(row["sensitivity"], json!(["reproductive"]));
    assert!(log::get(&mut c, spec, alex, device.id, false).await?.is_none());

    let sams = procedure(
        &mut c,
        &f,
        f.profile("sam"),
        "Synthetic sam procedure",
        "2025-01-10",
        &[],
    )
    .await?;
    let foreign = log::add(
        &mut c,
        spec,
        alex,
        &obj(json!({"device_type": "Hearing implant", "removal_procedure_id": sams})),
        &[],
        &src,
        &WriteOptions::new("person", true),
    )
    .await;
    assert!(foreign.is_err(), "same-profile procedures only");
    Ok(())
}
