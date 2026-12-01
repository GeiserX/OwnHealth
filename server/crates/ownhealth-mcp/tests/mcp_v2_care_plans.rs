mod common;

use anyhow::Context;
use chrono::{DateTime, NaiveDate};
use common::*;
use ownhealth_core::access::{Principal, scope_set};
use ownhealth_core::care_plans::{
    AppointmentIn, CarePlanOptions, SupplementPlanIn, add_appointment, add_supplement_plan, get_appointment,
    get_supplement_plan,
};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
use ownhealth_mcp::tools::{Fail, change};
use serde_json::json;
use uuid::Uuid;

fn dt(raw: &str) -> DateTime<chrono::FixedOffset> {
    DateTime::parse_from_rfc3339(raw).expect("valid synthetic RFC 3339 timestamp")
}

async fn proposed_id(mcp: &Client, args: serde_json::Value) -> anyhow::Result<Uuid> {
    let ans = mcp.call("propose_change", args).await?.ok();
    assert_eq!(ans["data"]["status"], "queued_for_review");
    let id = ans["data"]["proposal_id"].as_str().context("proposal id")?;
    Ok(id.parse()?)
}

#[tokio::test]
async fn appointment_and_supplement_plan_lifecycle_preserves_history_and_checks_versions() -> R {
    let w = world().await?;
    let plaintext = w
        .token(Tok {
            identity_mode: "pseudonymous",
            ..Tok::default()
        })
        .await?;
    let mut conn = w.conn().await?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let pid = w.pid("alex");
    let mcp = w.connect(&plaintext).await?;

    // 1. Add appointment via propose_change -> review -> accept
    let appt_add = proposed_id(
        &mcp,
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "appointment",
            "op": "add",
            "fields": {
                "title": "Follow-up with Dr. Rivera",
                "starts_at": "2027-02-12T10:30:00+01:00",
                "ends_at": "2027-02-12T11:00:00+01:00",
                "provider": "Dr. Rivera Clinic",
                "location": "Room 4B",
                "prep": "Bring synthetic report."
            }
        }),
    )
    .await?;
    // Not visible before acceptance
    let before_accept = mcp
        .call("list_records", json!({"profile": "alex", "kind": "appointment"}))
        .await?
        .ok();
    assert_eq!(before_accept["data"]["records"], json!([]));

    let mut tx = w.db.pool.begin().await?;
    let ids = change::accept_queued(&mut tx, &w.rt, &reviewer, appt_add, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tx.commit().await?;
    assert_eq!(ids.len(), 1);
    let original_appt_id = ids[0];

    let listed = mcp
        .call("list_records", json!({"profile": "alex", "kind": "appointment"}))
        .await?
        .ok();
    let rows = listed["data"]["records"].as_array().context("appointments")?;
    assert_eq!(rows.len(), 1);
    let handle = rows[0]["id"].as_str().context("handle")?.to_string();
    let version = rows[0]["version"].as_str().context("version")?.to_string();
    assert!(handle.starts_with("record_appointment_"));
    assert_eq!(rows[0]["fields"]["status"], "planned");
    // Pseudonymous mode scrubs provider to "lab"
    assert_eq!(rows[0]["fields"]["provider"], "lab");

    // 2. Correct appointment + competing stale correction
    let mut corr_args = json!({
        "profile": "alex",
        "request_id": Uuid::new_v4(),
        "record_kind": "appointment",
        "op": "correct",
        "target": {"id": handle, "version": version},
        "reason": "Rescheduled and completed",
        "fields": {"status": "completed", "prep": null}
    });
    let first_corr = proposed_id(&mcp, corr_args.clone()).await?;
    corr_args["request_id"] = json!(Uuid::new_v4());
    let competing_corr = proposed_id(&mcp, corr_args).await?;

    let mut tx = w.db.pool.begin().await?;
    let corr_ids = change::accept_queued(&mut tx, &w.rt, &reviewer, first_corr, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tx.commit().await?;
    let corrected = get_appointment(&mut conn, corr_ids[0]).await?.context("corrected")?;
    assert_eq!(corrected["status"], "current");
    assert_eq!(corrected["appointment_status"], "completed");
    assert!(corrected["prep"].is_null());
    assert_eq!(corrected["supersedes"], json!(original_appt_id));

    let mut tx = w.db.pool.begin().await?;
    let stale_err = change::accept_queued(&mut tx, &w.rt, &reviewer, competing_corr, None)
        .await
        .expect_err("competing correction must fail with stale_version");
    assert!(matches!(stale_err, Fail::Tool(e) if e.code == "stale_version"));
    tx.rollback().await?;

    // 3. History view shows superseded row; current view shows only corrected row
    let history = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "appointment", "lifecycle": "history"}),
        )
        .await?
        .ok();
    assert_eq!(history["data"]["records"].as_array().map(Vec::len), Some(1));
    assert_eq!(history["data"]["records"][0]["lifecycle"], "superseded");

    // 4. Retract corrected appointment
    let cur = mcp
        .call("list_records", json!({"profile": "alex", "kind": "appointment"}))
        .await?
        .ok();
    let cur_target = json!({
        "id": cur["data"]["records"][0]["id"],
        "version": cur["data"]["records"][0]["version"]
    });
    let retract_id = proposed_id(
        &mcp,
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "appointment",
            "op": "retract",
            "target": cur_target,
            "reason": "Entered in error"
        }),
    )
    .await?;
    let mut tx = w.db.pool.begin().await?;
    change::accept_queued(&mut tx, &w.rt, &reviewer, retract_id, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tx.commit().await?;
    let retracted = get_appointment(&mut conn, corr_ids[0]).await?.context("retracted")?;
    assert_eq!(retracted["status"], "retracted");

    // 5. Supplement plan add -> accept does NOT alter medication_statement
    let med_count_before: i64 = sqlx::query_scalar("select count(*) from medication_statement where profile_id = $1")
        .bind(pid)
        .fetch_one(&mut *conn)
        .await?;
    let plan_add = proposed_id(
        &mcp,
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "supplement_plan",
            "op": "add",
            "fields": {
                "name": "Synthetic Magnesium Glycinate",
                "decision": "planned",
                "dose_text": "200 mg",
                "schedule_text": "Evening",
                "starts_on": "2026-11-10"
            }
        }),
    )
    .await?;
    let mut tx = w.db.pool.begin().await?;
    let plan_ids = change::accept_queued(&mut tx, &w.rt, &reviewer, plan_add, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tx.commit().await?;
    let plan = get_supplement_plan(&mut conn, plan_ids[0]).await?.context("plan")?;
    assert_eq!(plan["name"], "Synthetic Magnesium Glycinate");
    assert_eq!(plan["decision"], "planned");

    let med_count_after: i64 = sqlx::query_scalar("select count(*) from medication_statement where profile_id = $1")
        .bind(pid)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(med_count_before, med_count_after);
    Ok(())
}

#[tokio::test]
async fn sensitivity_and_linked_record_disclosure_gates_hide_protected_rows() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut conn = w.conn().await?;

    // Seed a sensitive encounter and a sensitive medication_statement
    let sens_visit = add_record(
        &mut conn,
        &RecordIn::from_json(
            "visit",
            json!({
                "profile_id": pid,
                "class": "AMB",
                "period_start": "2026-10-01T09:00:00Z",
                "reason_text": "Sensitive visit",
                "sensitivity": ["mental_health"]
            }),
        )?,
        &SrcRef::New(SrcIn::manual(reviewer.user_id)),
        RecordOptions::new("person"),
    )
    .await?;
    let sens_med = add_record(
        &mut conn,
        &RecordIn::from_json(
            "medication",
            json!({
                "profile_id": pid,
                "name": "Sensitive supplement course",
                "med_status": "active",
                "sensitivity": ["mental_health"]
            }),
        )?,
        &SrcRef::New(SrcIn::manual(reviewer.user_id)),
        RecordOptions::new("person"),
    )
    .await?;

    // Seed: (a) a sensitive appointment, (b) a non-sensitive appointment linked to the sensitive visit
    let sens_appt = add_appointment(
        &mut conn,
        &AppointmentIn {
            profile_id: pid,
            title: "Sensitive therapy session".into(),
            starts_at: dt("2026-10-15T10:00:00Z"),
            ends_at: None,
            appointment_status: "planned".into(),
            provider: None,
            location: None,
            prep: None,
            visit_id: None,
            effective_at: None,
            sensitivity: vec!["mental_health".into()],
        },
        &SrcRef::New(SrcIn::manual(reviewer.user_id)),
        CarePlanOptions::new("person", true),
    )
    .await?;
    let linked_appt = add_appointment(
        &mut conn,
        &AppointmentIn {
            profile_id: pid,
            title: "Routine checkup".into(),
            starts_at: dt("2026-10-16T10:00:00Z"),
            ends_at: None,
            appointment_status: "completed".into(),
            provider: None,
            location: None,
            prep: Some("Initial prep".into()),
            visit_id: Some(sens_visit.id),
            effective_at: None,
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn::manual(reviewer.user_id)),
        CarePlanOptions::new("person", true),
    )
    .await?;

    // Seed: (c) a sensitive supplement plan, (d) a non-sensitive plan linked to the sensitive course
    let sens_plan = add_supplement_plan(
        &mut conn,
        &SupplementPlanIn {
            profile_id: pid,
            name: "Sensitive plan".into(),
            decision: "taking".into(),
            dose_text: None,
            schedule_text: None,
            reason_text: None,
            starts_on: Some(NaiveDate::from_ymd_opt(2026, 10, 1).expect("date")),
            ends_on: None,
            course_id: None,
            effective_at: None,
            sensitivity: vec!["mental_health".into()],
        },
        &SrcRef::New(SrcIn::manual(reviewer.user_id)),
        CarePlanOptions::new("person", true),
    )
    .await?;
    let linked_plan = add_supplement_plan(
        &mut conn,
        &SupplementPlanIn {
            profile_id: pid,
            name: "Ordinary Omega-3 plan".into(),
            decision: "taking".into(),
            dose_text: None,
            schedule_text: None,
            reason_text: None,
            starts_on: Some(NaiveDate::from_ymd_opt(2026, 10, 2).expect("date")),
            ends_on: None,
            course_id: Some(sens_med.id),
            effective_at: None,
            sensitivity: vec![],
        },
        &SrcRef::New(SrcIn::manual(reviewer.user_id)),
        CarePlanOptions::new("person", true),
    )
    .await?;

    // Token WITHOUT read:sensitive (full mode so UUIDs can be probed directly)
    let no_sens_plain = w
        .token(Tok {
            scopes: scope_set(["read:records", "write:propose"]),
            identity_mode: "full",
            ..Tok::default()
        })
        .await?;
    let no_sens = w.connect(&no_sens_plain).await?;

    // Token WITH read:sensitive
    let with_sens_plain = w
        .token(Tok {
            scopes: scope_set(["read:records", "read:sensitive", "write:propose"]),
            identity_mode: "full",
            ..Tok::default()
        })
        .await?;
    let with_sens = w.connect(&with_sens_plain).await?;

    // 1. Collection read: caller without read:sensitive sees ONLY the non-sensitive rows,
    //    withheld.sensitive == 0 (no existence leak), and visit_id / course_id omitted!
    let appts_no_sens = no_sens
        .call("list_records", json!({"profile": "alex", "kind": "appointment"}))
        .await?
        .ok();
    assert_eq!(appts_no_sens["withheld"]["sensitive"], 0);
    let appt_rows = appts_no_sens["data"]["records"].as_array().context("appts")?;
    assert_eq!(appt_rows.len(), 1);
    assert_eq!(appt_rows[0]["id"], json!(linked_appt.id));
    assert!(appt_rows[0]["fields"].get("visit_id").is_none());

    let plans_no_sens = no_sens
        .call("list_records", json!({"profile": "alex", "kind": "supplement_plan"}))
        .await?
        .ok();
    assert_eq!(plans_no_sens["withheld"]["sensitive"], 0);
    let plan_rows = plans_no_sens["data"]["records"].as_array().context("plans")?;
    assert_eq!(plan_rows.len(), 1);
    assert_eq!(plan_rows[0]["id"], json!(linked_plan.id));
    assert!(plan_rows[0]["fields"].get("course_id").is_none());

    // Caller WITH read:sensitive sees both rows AND the linked visit_id / course_id
    let appts_sens = with_sens
        .call("list_records", json!({"profile": "alex", "kind": "appointment"}))
        .await?
        .ok();
    assert_eq!(appts_sens["data"]["records"].as_array().map(Vec::len), Some(2));
    let linked_view = appts_sens["data"]["records"]
        .as_array()
        .context("appts")?
        .iter()
        .find(|r| r["id"] == json!(linked_appt.id))
        .context("linked appt")?;
    assert_eq!(linked_view["fields"]["visit_id"], json!(sens_visit.id));

    let plans_sens = with_sens
        .call("list_records", json!({"profile": "alex", "kind": "supplement_plan"}))
        .await?
        .ok();
    assert_eq!(plans_sens["data"]["records"].as_array().map(Vec::len), Some(2));
    let linked_plan_view = plans_sens["data"]["records"]
        .as_array()
        .context("plans")?
        .iter()
        .find(|r| r["id"] == json!(linked_plan.id))
        .context("linked plan")?;
    assert_eq!(linked_plan_view["fields"]["course_id"], json!(sens_med.id));

    // 2. Single-ID probe and get_source on sensitive rows give "unknown" (same as nonexistent)
    let missing_uuid = Uuid::new_v4();
    for (kind, hidden_id) in [("appointment", sens_appt.id), ("supplement_plan", sens_plan.id)] {
        let probe_hidden = no_sens
            .call_tool(
                "list_records",
                json!({"profile": "alex", "kind": kind, "id": hidden_id}),
            )
            .await?;
        let probe_missing = no_sens
            .call_tool(
                "list_records",
                json!({"profile": "alex", "kind": kind, "id": missing_uuid}),
            )
            .await?;
        assert_eq!(probe_hidden.err()["code"], "unknown");
        assert_eq!(probe_hidden.err(), probe_missing.err());
    }
    for (table, hidden_src) in [
        ("appointment", &sens_appt.src_id),
        ("supplement_plan", &sens_plan.src_id),
    ] {
        let ok_src = with_sens.call("get_source", json!({"src_id": hidden_src})).await?.ok();
        assert_eq!(ok_src["data"]["fact"]["table"], table);
        let src_err = no_sens.call_tool("get_source", json!({"src_id": hidden_src})).await?;
        assert_eq!(src_err.err()["code"], "unknown");
    }

    // 3. Targeting a sensitive row with propose_change (even with bogus version) gives "unknown",
    //    identical to a nonexistent target — never "stale_version"!
    for (kind, hidden_id) in [("appointment", sens_appt.id), ("supplement_plan", sens_plan.id)] {
        let err_hidden = no_sens
            .call_tool(
                "propose_change",
                json!({
                    "profile": "alex",
                    "request_id": Uuid::new_v4(),
                    "record_kind": kind,
                    "op": "retract",
                    "target": {"id": hidden_id, "version": "bogus-version"},
                    "reason": "Probe"
                }),
            )
            .await?;
        let err_missing = no_sens
            .call_tool(
                "propose_change",
                json!({
                    "profile": "alex",
                    "request_id": Uuid::new_v4(),
                    "record_kind": kind,
                    "op": "retract",
                    "target": {"id": missing_uuid, "version": "bogus-version"},
                    "reason": "Probe"
                }),
            )
            .await?;
        assert_eq!(err_hidden.err()["code"], "unknown");
        assert_eq!(err_hidden.err(), err_missing.err());
    }

    // 4. Proposing a link to a sensitive encounter or medication without read:sensitive gives "unknown"
    let link_visit_hidden = no_sens
        .call_tool(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": Uuid::new_v4(),
                "record_kind": "appointment",
                "op": "add",
                "fields": {
                    "title": "Probe link",
                    "starts_at": "2027-01-01T10:00:00Z",
                    "visit_id": sens_visit.id
                }
            }),
        )
        .await?;
    let link_visit_missing = no_sens
        .call_tool(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": Uuid::new_v4(),
                "record_kind": "appointment",
                "op": "add",
                "fields": {
                    "title": "Probe link",
                    "starts_at": "2027-01-01T10:00:00Z",
                    "visit_id": missing_uuid
                }
            }),
        )
        .await?;
    assert_eq!(link_visit_hidden.err()["code"], "unknown");
    assert_eq!(link_visit_hidden.err(), link_visit_missing.err());

    let link_course_hidden = no_sens
        .call_tool(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": Uuid::new_v4(),
                "record_kind": "supplement_plan",
                "op": "add",
                "fields": {
                    "name": "Probe link",
                    "decision": "planned",
                    "course_id": sens_med.id
                }
            }),
        )
        .await?;
    assert_eq!(link_course_hidden.err()["code"], "unknown");

    // 5. Correcting prep on the non-sensitive appointment without touching visit_id succeeds and
    //    preserves the sensitive visit_id without leaking it
    let linked_version = appt_rows[0]["version"].as_str().context("version")?;
    let corr_id = proposed_id(
        &no_sens,
        json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "appointment",
            "op": "correct",
            "target": {"id": linked_appt.id, "version": linked_version},
            "reason": "Update prep text",
            "fields": {"prep": "Updated prep"}
        }),
    )
    .await?;
    let mut tx = w.db.pool.begin().await?;
    let new_ids = change::accept_queued(&mut tx, &w.rt, &reviewer, corr_id, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tx.commit().await?;
    let updated = get_appointment(&mut conn, new_ids[0]).await?.context("updated")?;
    assert_eq!(updated["prep"], "Updated prep");
    assert_eq!(updated["visit_id"], json!(sens_visit.id));

    Ok(())
}

#[tokio::test]
async fn care_plan_validation_rejects_bad_ranges_and_missing_scopes() -> R {
    let w = world().await?;
    let no_records_plain = w
        .token(Tok {
            scopes: scope_set(["read:summary", "write:propose"]),
            ..Tok::default()
        })
        .await?;
    let no_records = w.connect(&no_records_plain).await?;
    let denied = no_records
        .call_tool(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": Uuid::new_v4(),
                "record_kind": "supplement_plan",
                "op": "add",
                "fields": {"name": "Vitamin D3", "decision": "planned"}
            }),
        )
        .await?;
    assert_eq!(denied.err()["code"], "scope_missing");

    let mcp = w.connect(&w.tok().await?).await?;
    // ends_at < starts_at -> bad_input
    let bad_appt = mcp
        .call_tool(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": Uuid::new_v4(),
                "record_kind": "appointment",
                "op": "add",
                "fields": {
                    "title": "Bad window",
                    "starts_at": "2027-02-12T11:00:00Z",
                    "ends_at": "2027-02-12T10:00:00Z"
                }
            }),
        )
        .await?;
    assert_eq!(bad_appt.err()["code"], "bad_input");

    // ends_on < starts_on -> bad_input
    let bad_plan = mcp
        .call_tool(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": Uuid::new_v4(),
                "record_kind": "supplement_plan",
                "op": "add",
                "fields": {
                    "name": "Bad window",
                    "decision": "planned",
                    "starts_on": "2027-03-10",
                    "ends_on": "2027-03-01"
                }
            }),
        )
        .await?;
    assert_eq!(bad_plan.err()["code"], "bad_input");

    Ok(())
}
