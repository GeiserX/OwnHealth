//! Domain tests for versioned appointments and supplement plans (MCP v2 lane J).

use chrono::{DateTime, NaiveDate};
use ownhealth_core::care_plans::{
    self as cp, AppointmentIn, CarePlanKind, CarePlanOptions, MAX_PREP_LEN, SUPPLEMENT_PLAN_ALWAYS_REQUIRES_REVIEW,
    SupplementPlanIn,
};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{Common, MedicationIn, RecordIn, RecordOptions, VisitIn, add_record, list_records};
use ownhealth_core::testing::TestDb;
use sqlx::{Acquire, PgConnection};
use uuid::Uuid;

type R = anyhow::Result<()>;

async fn family(conn: &mut PgConnection) -> anyhow::Result<Family> {
    Ok(create_rivera_family(conn, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?)
}

fn manual_src(f: &Family, profile: Uuid) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile),
        label: Some("manual".into()),
        ..SrcIn::manual(Some(f.user("alex")))
    })
}

async fn fails(conn: &mut PgConnection, sql: &str, id: Uuid) -> String {
    let Ok(mut sp) = conn.begin().await else {
        return "no savepoint".into();
    };
    let r = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(id).execute(&mut *sp).await;
    let _ = sp.rollback().await;
    r.err().map(|e| e.to_string()).unwrap_or_default()
}

#[test]
fn supplement_plans_always_require_review_for_ai() {
    const { assert!(SUPPLEMENT_PLAN_ALWAYS_REQUIRES_REVIEW) };
    assert!(CarePlanKind::SupplementPlan.always_requires_review());
    assert!(CarePlanKind::Appointment.always_requires_review());
}

#[tokio::test]
async fn appointment_lifecycle_links_visit_and_enforces_immutability() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let sam = f.profile("sam");
    let src = manual_src(&f, alex);

    let starts = DateTime::parse_from_rfc3339("2027-02-12T10:30:00+01:00")?;
    let ends = DateTime::parse_from_rfc3339("2027-02-12T11:15:00+01:00")?;

    // Add a planned appointment with a 4,000-character prep note (exact boundary).
    let max_prep = "a".repeat(MAX_PREP_LEN);
    let v1 = cp::add_appointment(
        &mut c,
        &AppointmentIn {
            profile_id: alex,
            title: "Cardiology follow-up".into(),
            starts_at: starts,
            ends_at: Some(ends),
            appointment_status: "planned".into(),
            provider: Some("Dr. Rivera".into()),
            location: Some("North Clinic".into()),
            prep: Some(max_prep.clone()),
            visit_id: None,
            effective_at: None,
            sensitivity: Vec::new(),
        },
        &src,
        CarePlanOptions::new("person", false),
    )
    .await?;

    // Direct column mutation is blocked by oh_clinical_lifecycle_guard.
    let err = fails(&mut c, "update appointment set title = 'tampered' where id = $1", v1.id).await;
    assert!(err.contains("immutable"), "expected immutability error, got: {err}");

    // Add a visit on Alex's profile and one on Sam's profile.
    let alex_visit = add_record(
        &mut c,
        &RecordIn::Visit(VisitIn {
            common: Common::new(alex),
            class: Some("ambulatory".into()),
            provider_name: Some("Dr. Rivera".into()),
            period_start: Some(starts),
            period_end: Some(ends),
            reason_text: Some("Follow-up".into()),
            prep: None,
            visit_status: None,
            outcome: None,
        }),
        &src,
        RecordOptions::new("person"),
    )
    .await?;
    let sam_visit = add_record(
        &mut c,
        &RecordIn::Visit(VisitIn {
            common: Common::new(sam),
            class: Some("ambulatory".into()),
            provider_name: Some("Dr. Vega".into()),
            period_start: Some(starts),
            period_end: None,
            reason_text: Some("Checkup".into()),
            prep: None,
            visit_status: None,
            outcome: None,
        }),
        &manual_src(&f, sam),
        RecordOptions::new("person"),
    )
    .await?;

    // Cross-profile visit_id is rejected.
    let cross_err = cp::add_appointment(
        &mut c,
        &AppointmentIn {
            profile_id: alex,
            title: "Cross-profile link".into(),
            starts_at: starts,
            ends_at: None,
            appointment_status: "completed".into(),
            provider: None,
            location: None,
            prep: None,
            visit_id: Some(sam_visit.id),
            effective_at: None,
            sensitivity: Vec::new(),
        },
        &src,
        CarePlanOptions::new("person", false),
    )
    .await
    .expect_err("expected error");
    assert!(cross_err.to_string().contains("visit_id"), "{cross_err}");

    // Supersede v1 to mark completed and link Alex's visit.
    let v2 = cp::supersede_appointment(
        &mut c,
        v1.id,
        &AppointmentIn {
            profile_id: alex,
            title: "Cardiology follow-up".into(),
            starts_at: starts,
            ends_at: Some(ends),
            appointment_status: "completed".into(),
            provider: Some("Dr. Rivera".into()),
            location: Some("North Clinic".into()),
            prep: Some("Brought April report.".into()),
            visit_id: Some(alex_visit.id),
            effective_at: None,
            sensitivity: Vec::new(),
        },
        &src,
        "person",
        "completed visit",
        false,
    )
    .await?;

    let current = cp::list_appointments(&mut c, alex, None, false, VersionView::Current).await?;
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["id"], v2.id.to_string());
    assert_eq!(current[0]["appointment_status"], "completed");
    assert_eq!(current[0]["visit_id"], alex_visit.id.to_string());
    assert_eq!(current[0]["supersedes"], v1.id.to_string());

    let hist = cp::appointment_history(&mut c, v2.id).await?;
    assert_eq!(hist.len(), 2);
    assert_eq!(hist[0]["id"], v1.id.to_string());
    assert_eq!(hist[0]["status"], "superseded");
    assert_eq!(hist[1]["id"], v2.id.to_string());
    assert_eq!(hist[1]["status"], "current");

    // Retract v2 with a reason; current becomes empty, history retains both.
    cp::retract_appointment(&mut c, v2.id, "duplicate entry").await?;
    assert!(
        cp::list_appointments(&mut c, alex, None, false, VersionView::Current)
            .await?
            .is_empty()
    );
    let all = cp::list_appointments(&mut c, alex, None, false, VersionView::All).await?;
    assert_eq!(all.len(), 2);

    // Validation boundaries: prep > 4000 chars and ends_at < starts_at.
    let over_prep = AppointmentIn {
        profile_id: alex,
        title: "Too long prep".into(),
        starts_at: starts,
        ends_at: None,
        appointment_status: "planned".into(),
        provider: None,
        location: None,
        prep: Some("x".repeat(MAX_PREP_LEN + 1)),
        visit_id: None,
        effective_at: None,
        sensitivity: Vec::new(),
    };
    assert!(over_prep.validate().is_err());

    let reversed_times = AppointmentIn {
        profile_id: alex,
        title: "Reversed".into(),
        starts_at: ends,
        ends_at: Some(starts),
        appointment_status: "planned".into(),
        provider: None,
        location: None,
        prep: None,
        visit_id: None,
        effective_at: None,
        sensitivity: Vec::new(),
    };
    assert!(reversed_times.validate().is_err());
    Ok(())
}

#[tokio::test]
async fn supplement_plan_lifecycle_links_course_without_mutating_medications() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let src = manual_src(&f, alex);

    // Create a supplement course in medication_statement.
    let course = add_record(
        &mut c,
        &RecordIn::Medication(MedicationIn {
            common: Common::new(alex),
            kind: "supplement".into(),
            name: "Vitamin D3".into(),
            ingredient: Some("cholecalciferol".into()),
            strength: Some("2000 IU".into()),
            dose_text: Some("1 capsule".into()),
            code_system: None,
            code: None,
            started: Some(NaiveDate::from_ymd_opt(2027, 1, 10).expect("valid date")),
            stopped: None,
            med_status: "active".into(),
            reason_text: Some("Low winter level".into()),
            schedule_text: Some("daily".into()),
            prescriber: None,
            codes: None,
            schedule: None,
            decision: None,
            decision_reason: None,
            decision_on: None,
        }),
        &src,
        RecordOptions::new("person"),
    )
    .await?;

    let meds_before = list_records(&mut c, "medication", alex, None, true).await?;

    let v1 = cp::add_supplement_plan(
        &mut c,
        &SupplementPlanIn {
            profile_id: alex,
            name: "Vitamin D3".into(),
            decision: "planned".into(),
            dose_text: Some("2000 IU".into()),
            schedule_text: Some("daily with breakfast".into()),
            reason_text: Some("Winter maintenance".into()),
            starts_on: Some(NaiveDate::from_ymd_opt(2027, 1, 15).expect("valid date")),
            ends_on: Some(NaiveDate::from_ymd_opt(2027, 4, 15).expect("valid date")),
            course_id: None,
            effective_at: None,
            sensitivity: Vec::new(),
        },
        &src,
        CarePlanOptions::new("person", false),
    )
    .await?;

    // Immutability check.
    let err = fails(
        &mut c,
        "update supplement_plan set decision = 'stopped' where id = $1",
        v1.id,
    )
    .await;
    assert!(err.contains("immutable"), "expected immutability error, got: {err}");

    // Supersede v1 to taking + linked course_id.
    let v2 = cp::supersede_supplement_plan(
        &mut c,
        v1.id,
        &SupplementPlanIn {
            profile_id: alex,
            name: "Vitamin D3".into(),
            decision: "taking".into(),
            dose_text: Some("2000 IU".into()),
            schedule_text: Some("daily with breakfast".into()),
            reason_text: Some("Started course".into()),
            starts_on: Some(NaiveDate::from_ymd_opt(2027, 1, 15).expect("valid date")),
            ends_on: None,
            course_id: Some(course.id),
            effective_at: None,
            sensitivity: Vec::new(),
        },
        &src,
        "person",
        "started taking",
        false,
    )
    .await?;

    // Retract v2.
    cp::retract_supplement_plan(&mut c, v2.id, "changed mind").await?;

    // Clinical medication list must be completely unchanged.
    let meds_after = list_records(&mut c, "medication", alex, None, true).await?;
    assert_eq!(meds_before, meds_after);

    // Date order validation.
    let bad_dates = SupplementPlanIn {
        profile_id: alex,
        name: "Magnesium".into(),
        decision: "planned".into(),
        dose_text: None,
        schedule_text: None,
        reason_text: None,
        starts_on: Some(NaiveDate::from_ymd_opt(2027, 3, 10).expect("valid date")),
        ends_on: Some(NaiveDate::from_ymd_opt(2027, 3, 1).expect("valid date")),
        course_id: None,
        effective_at: None,
        sensitivity: Vec::new(),
    };
    assert!(bad_dates.validate().is_err());
    Ok(())
}

#[tokio::test]
async fn sensitivity_hides_rows_and_linked_ids() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let src = manual_src(&f, alex);
    let starts = DateTime::parse_from_rfc3339("2027-03-01T09:00:00+01:00")?;

    // Sensitive visit.
    let mut sensitive_common = Common::new(alex);
    sensitive_common.sensitivity = vec!["mental_health".into()];
    let sensitive_visit = add_record(
        &mut c,
        &RecordIn::Visit(VisitIn {
            common: sensitive_common,
            class: Some("ambulatory".into()),
            provider_name: Some("Dr. Morales".into()),
            period_start: Some(starts),
            period_end: None,
            reason_text: Some("Therapy".into()),
            prep: None,
            visit_status: None,
            outcome: None,
        }),
        &src,
        RecordOptions::new("person"),
    )
    .await?;

    // A caller without read:sensitive cannot link a sensitive visit.
    let err = cp::add_appointment(
        &mut c,
        &AppointmentIn {
            profile_id: alex,
            title: "Session".into(),
            starts_at: starts,
            ends_at: None,
            appointment_status: "completed".into(),
            provider: None,
            location: None,
            prep: None,
            visit_id: Some(sensitive_visit.id),
            effective_at: None,
            sensitivity: Vec::new(),
        },
        &src,
        CarePlanOptions::new("person", false),
    )
    .await
    .expect_err("expected error");
    assert!(err.to_string().contains("visit_id"), "{err}");

    // A caller with read:sensitive can create a sensitive appointment linked to it.
    let appt = cp::add_appointment(
        &mut c,
        &AppointmentIn {
            profile_id: alex,
            title: "Session".into(),
            starts_at: starts,
            ends_at: None,
            appointment_status: "completed".into(),
            provider: None,
            location: None,
            prep: None,
            visit_id: Some(sensitive_visit.id),
            effective_at: None,
            sensitivity: vec!["mental_health".into()],
        },
        &src,
        CarePlanOptions::new("person", true),
    )
    .await?;

    assert!(
        cp::get_appointment_for_profile(&mut c, appt.id, alex, false)
            .await?
            .is_none()
    );
    assert!(
        cp::get_appointment_for_profile(&mut c, appt.id, alex, true)
            .await?
            .is_some()
    );
    assert!(
        cp::visible_visit_ids(&mut c, alex, &[sensitive_visit.id], false)
            .await?
            .is_empty()
    );
    assert!(
        cp::visible_visit_ids(&mut c, alex, &[sensitive_visit.id], true)
            .await?
            .contains(&sensitive_visit.id)
    );
    Ok(())
}

#[tokio::test]
async fn live_care_link_reads_see_records_committed_after_transaction_start() -> R {
    let db = TestDb::new().await?;
    let mut writer = db.pool.acquire().await?;
    let f = family(&mut writer).await?;
    let pid = f.profile("alex");
    let src = manual_src(&f, pid);
    let mut reader = db.pool.begin().await?;
    let clock: DateTime<chrono::Utc> = sqlx::query_scalar("select transaction_timestamp()")
        .fetch_one(&mut *reader)
        .await?;

    let visit = add_record(
        &mut writer,
        &RecordIn::from_json(
            "visit",
            serde_json::json!({
                "profile_id": pid, "period_start": "2027-02-20T14:00:00Z",
            }),
        )?,
        &src,
        RecordOptions::new("person"),
    )
    .await?;
    let course = add_record(
        &mut writer,
        &RecordIn::from_json(
            "medication",
            serde_json::json!({
                "profile_id": pid, "name": "Synthetic supplement", "kind": "supplement", "med_status": "active",
            }),
        )?,
        &src,
        RecordOptions::new("person"),
    )
    .await?;
    let (at_visit, at_course): (DateTime<chrono::Utc>, DateTime<chrono::Utc>) = sqlx::query_as(
        "select e.recorded_at, m.recorded_at from encounter e, medication_statement m where e.id = $1 and m.id = $2",
    )
    .bind(visit.id)
    .bind(course.id)
    .fetch_one(&mut *reader)
    .await?;
    assert!(at_visit > clock && at_course > clock);

    assert!(
        cp::visible_visit_ids(&mut reader, pid, &[visit.id], false)
            .await?
            .contains(&visit.id)
    );
    assert!(
        cp::visible_course_ids(&mut reader, pid, &[course.id], false)
            .await?
            .contains(&course.id)
    );
    Ok(())
}
