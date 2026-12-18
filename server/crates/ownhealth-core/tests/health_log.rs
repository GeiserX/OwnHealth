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

/// A reviewed change locks the row it rewrites with the kind's own fixed statement, which the review
/// lock guard can read in full. Each kind's statement locks a row of that kind's own table.
#[test]
fn each_kind_locks_its_own_table_with_a_fixed_statement() {
    for spec in log::KINDS {
        assert_eq!(
            spec.lock_row,
            format!("select id from {} where id = $1 for update", spec.table),
            "{}",
            spec.kind
        );
    }
}

// ------------------------------------------------------ pregnancy_episode --

#[tokio::test]
async fn two_pregnancies_and_an_uncertain_start_keep_their_history_and_their_label() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let sam = f.profile("sam");
    let src = manual(&f, sam);
    let opts = WriteOptions::new("person", true);
    let spec = kinds::PREGNANCY_EPISODE;

    // An earlier pregnancy known only by its year, and the current one by its month.
    let earlier = log::add(
        &mut c,
        spec,
        sam,
        &obj(
            json!({"start_on": "2024-01-01", "start_precision": "year", "ended_on": "2024-03-02",
                    "outcome": "miscarriage", "dating_source": "clinician"}),
        ),
        &[],
        &src,
        &opts,
    )
    .await?;
    let first = log::add(
        &mut c,
        spec,
        sam,
        &obj(
            json!({"start_on": "2026-03-01", "start_precision": "month", "estimated_due_on": "2026-12-05",
                    "dating_source": "lmp"}),
        ),
        &[],
        &src,
        &opts,
    )
    .await?;
    let rows = log::list(&mut c, spec, sam, None, true, VersionView::Current).await?;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["id"], json!(first.id), "newest start first");
    assert_eq!(rows[1]["id"], json!(earlier.id));
    for row in &rows {
        assert_eq!(row["sensitivity"], json!(["reproductive"]), "the writer named no label");
    }
    assert_eq!(rows[1]["start_precision"], "year");
    assert_eq!(rows[1]["outcome"], "miscarriage");

    // Strict visibility: a reader without read:sensitive sees no pregnancy at all.
    assert!(
        log::list(&mut c, spec, sam, None, false, VersionView::All)
            .await?
            .is_empty()
    );
    assert!(log::get(&mut c, spec, sam, first.id, false).await?.is_none());

    let before: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *c)
        .await?;
    std::thread::sleep(std::time::Duration::from_millis(20));

    // An ultrasound dates it to the day. The correction cannot drop the label, even asked to.
    let dated = log::correct(
        &mut c,
        spec,
        sam,
        first.id,
        &obj(
            json!({"start_on": "2026-03-09", "start_precision": "day", "estimated_due_on": "2026-12-14",
                    "dating_source": "ultrasound"}),
        ),
        Some(&[]),
        &src,
        &opts,
        "dated by ultrasound",
    )
    .await?;
    let row = log::get(&mut c, spec, sam, dated.id, true).await?.expect("new version");
    assert_eq!(row["sensitivity"], json!(["reproductive"]));
    assert_eq!(row["start_on"], "2026-03-09");
    assert_eq!(row["supersedes"], json!(first.id));

    // The day it ends, with its outcome, is a patch: the dates stay.
    let refused = log::correct(
        &mut c,
        spec,
        sam,
        dated.id,
        &obj(json!({"outcome": "live_birth"})),
        None,
        &src,
        &opts,
        "",
    )
    .await
    .expect_err("an outcome needs the day it ended");
    assert!(refused.to_string().starts_with("ended_on:"), "{refused}");
    let ended = log::correct(
        &mut c,
        spec,
        sam,
        dated.id,
        &obj(json!({"ended_on": "2026-12-10", "outcome": "live_birth"})),
        None,
        &src,
        &opts,
        "",
    )
    .await?;
    let row = log::get(&mut c, spec, sam, ended.id, true).await?.expect("ended");
    assert_eq!(row["estimated_due_on"], "2026-12-14", "kept from the dated version");
    assert_eq!(row["dating_source"], "ultrasound");

    // Read as it stood before the ultrasound: the month-precision version was current then.
    let then = log::list(&mut c, spec, sam, Some(before), true, VersionView::Current).await?;
    let open = then.iter().find(|r| r["id"] == json!(first.id)).expect("first version");
    assert_eq!(open["status"], "current");
    assert_eq!(open["start_precision"], "month");
    assert_eq!(open["ended_on"], Value::Null);
    assert_eq!(then.len(), 2);
    assert_eq!(log::history(&mut c, spec, sam, ended.id, true).await?.len(), 3);

    log::retract(&mut c, spec, sam, earlier.id, "entered on the wrong profile").await?;
    assert_eq!(
        log::list(&mut c, spec, sam, None, true, VersionView::Current)
            .await?
            .len(),
        1
    );
    assert_eq!(
        log::list(&mut c, spec, sam, None, true, VersionView::All).await?.len(),
        4
    );

    // The table itself refuses a pregnancy without the reproductive label.
    let unlabelled = sqlx::query(
        "insert into pregnancy_episode (profile_id, estimated_due_on, src_id, sensitivity) \
         select profile_id, estimated_due_on, src_id, '{}' from pregnancy_episode where id = $1",
    )
    .bind(ended.id)
    .execute(&mut *c)
    .await;
    assert!(unlabelled.is_err(), "a pregnancy row always carries the label");
    Ok(())
}

/// A file a dose was read from is sensitive once the course the dose links carries a label, even
/// when the dose itself has none: the one SQL rule (`oh_document_is_sensitive`) reads the health
/// log, so the shared family views and document access agree.
#[tokio::test]
async fn a_dose_keeps_its_file_closed_when_its_course_turns_sensitive() -> R {
    use ownhealth_core::documents::{NewDocument, create_document, document_is_sensitive};

    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let pid = f.profile("alex");
    let sha = "cd".repeat(32);
    let doc = create_document(
        &mut c,
        &NewDocument::upload(f.household_id, Some(pid), &sha, "application/fhir+json", 10),
    )
    .await?
    .id;
    let v1 = course(&mut c, &f, pid, "Synthetic course", &[]).await?;
    let from_file = SrcRef::New(SrcIn {
        profile_id: Some(pid),
        document_id: Some(doc),
        import_ref: Some("Bundle/synthetic-doses".into()),
        ..SrcIn::new("fhir_import")
    });
    let fields = obj(json!({"course_id":v1, "dose_state":"taken", "occurred_at":"2026-03-02T08:00:00Z"}));
    log::add(
        &mut c,
        kinds::DOSE_EVENT,
        pid,
        &fields,
        &[],
        &from_file,
        &WriteOptions::new("import", false),
    )
    .await?;
    assert!(!document_is_sensitive(&mut c, doc).await?, "nothing labelled yet");
    let med = RecordIn::from_json(
        "medication",
        json!({"profile_id":pid,"name":"Synthetic course","sensitivity":["mental_health"]}),
    )?;
    supersede_record(&mut c, v1, &med, &manual(&f, pid), "person", "private").await?;
    assert!(
        document_is_sensitive(&mut c, doc).await?,
        "the course's label closes the file"
    );
    Ok(())
}
