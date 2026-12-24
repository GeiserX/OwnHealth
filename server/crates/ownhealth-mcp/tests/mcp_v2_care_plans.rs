mod common;

use anyhow::Context;
use chrono::{DateTime, NaiveDate};
use common::*;
use ownhealth_core::access::{Principal, scope_set};
use ownhealth_core::care_plans::{
    AppointmentIn, CarePlanOptions, SupplementPlanIn, add_appointment, add_supplement_plan, get_appointment,
    get_supplement_plan, supersede_appointment, supersede_supplement_plan,
};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, supersede_record};
use ownhealth_mcp::tools::{Fail, change};
use serde_json::{Value, json};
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

    // An add without its core fields -> bad_input
    let incomplete_appt = mcp
        .call_tool(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": Uuid::new_v4(),
                "record_kind": "appointment",
                "op": "add",
                "fields": {"status": "planned"}
            }),
        )
        .await?;
    assert_eq!(incomplete_appt.err()["code"], "bad_input");

    Ok(())
}

const CARE_LINKS: [(&str, &str, &str, &str); 2] = [
    ("appointment", "visit", "visit_id", "encounter"),
    ("supplement_plan", "medication", "course_id", "medication_statement"),
];

fn care_fields(kind: &str) -> serde_json::Value {
    match kind {
        "appointment" => json!({"title": "Synthetic appointment", "starts_at": "2027-01-10T09:00:00Z"}),
        _ => json!({"name": "Synthetic plan", "decision": "planned", "starts_on": "2027-01-10"}),
    }
}

async fn seed_link(w: &World, profile: &str, kind: &str, sensitive: bool) -> anyhow::Result<Uuid> {
    let src = SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    Ok(seed_link_from(w, profile, kind, sensitive, &src).await?.id)
}

async fn seed_link_from(
    w: &World,
    profile: &str,
    kind: &str,
    sensitive: bool,
    src: &SrcRef,
) -> anyhow::Result<ownhealth_core::observations::Committed> {
    let mut conn = w.conn().await?;
    let mut fields = match kind {
        "visit" => json!({"class": "AMB", "period_start": "2026-10-01T09:00:00Z"}),
        _ => json!({"name": "Synthetic course", "med_status": "active"}),
    };
    fields["profile_id"] = json!(w.pid(profile));
    if sensitive {
        fields["sensitivity"] = json!(["mental_health"]);
    }
    Ok(add_record(
        &mut conn,
        &RecordIn::from_json(kind, fields)?,
        src,
        RecordOptions::new("person"),
    )
    .await?)
}

async fn accept_candidate(w: &World, reviewer: &Principal, proposal: Uuid) -> anyhow::Result<Uuid> {
    let mut tx = w.db.pool.begin().await?;
    let ids = change::accept_queued(&mut tx, &w.rt, reviewer, proposal, None)
        .await
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    tx.commit().await?;
    assert_eq!(ids.len(), 1);
    Ok(ids[0])
}

async fn care_target(mcp: &Client, kind: &str, id: Uuid) -> anyhow::Result<serde_json::Value> {
    let listed = mcp
        .call("list_records", json!({"profile": "alex", "kind": kind, "id": id}))
        .await?
        .ok();
    let row = &listed["data"]["records"][0];
    Ok(json!({"id": row["id"], "version": row["version"]}))
}

fn unrelated_patch(kind: &str) -> Value {
    if kind == "appointment" {
        json!({"prep": "New prep"})
    } else {
        json!({"dose_text": "New dose"})
    }
}

// Every token here is alex's own, so `me` names alex's profile in every identity mode (minimal
// mode takes no slug).
fn care_add(kind: &str, fields: serde_json::Value) -> serde_json::Value {
    json!({
        "profile": "me", "request_id": Uuid::new_v4(),
        "record_kind": kind, "op": "add", "fields": fields
    })
}

fn care_correct(kind: &str, target: &serde_json::Value, fields: serde_json::Value) -> serde_json::Value {
    json!({
        "profile": "me", "request_id": Uuid::new_v4(),
        "record_kind": kind, "op": "correct", "target": target,
        "reason": "Synthetic correction", "fields": fields
    })
}

#[tokio::test]
async fn sensitive_care_links_hide_proposals_and_prevent_review_acceptance() -> R {
    use ownhealth_core::access::{effective_permission, set_grant};
    use ownhealth_core::review::get_item;

    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let reviewer = Principal::session(w.user("sam"), w.family.household_id);
    let mut conn = w.conn().await?;
    set_grant(
        &mut conn,
        w.user("sam"),
        w.pid("alex"),
        "caregiver",
        Some(&scope_set(["read:records"])),
        Some(w.user("alex")),
        None,
    )
    .await?;
    let perm = effective_permission(&mut conn, &reviewer, w.pid("alex")).await?;
    assert!(perm.can("review") && perm.can("write") && perm.has("read:records"));
    assert!(!perm.may_read_sensitive("read:records"));
    let mcp = w.connect(&w.tok().await?).await?;
    let mut disclosed = Vec::new();

    for (kind, linked_kind, link, _) in CARE_LINKS {
        let protected = seed_link(&w, "alex", linked_kind, true).await?;
        let ordinary = seed_link(&w, "alex", linked_kind, false).await?;
        let unlinked =
            accept_candidate(&w, &owner, proposed_id(&mcp, care_add(kind, care_fields(kind))).await?).await?;
        let unlinked = care_target(&mcp, kind, unlinked).await?;
        let mut linked_fields = care_fields(kind);
        linked_fields[link] = json!(protected);
        let protected_add = proposed_id(&mcp, care_add(kind, linked_fields.clone())).await?;
        let seed = proposed_id(&mcp, care_add(kind, linked_fields)).await?;
        let linked = accept_candidate(&w, &owner, seed).await?;
        let linked = care_target(&mcp, kind, linked).await?;

        let limited = w
            .connect(&w.tok_scopes(scope_set(["read:records", "write:propose"])).await?)
            .await?;
        let limited_target = care_target(&limited, kind, linked["id"].as_str().context("id")?.parse()?).await?;
        let unrelated = proposed_id(&limited, care_correct(kind, &limited_target, unrelated_patch(kind))).await?;
        let proposals = [
            ("unrelated correction", unrelated),
            ("add", protected_add),
            (
                "correct to sensitive",
                proposed_id(&mcp, care_correct(kind, &unlinked, json!({link: protected}))).await?,
            ),
            (
                "clear",
                proposed_id(&mcp, care_correct(kind, &linked, json!({link: null}))).await?,
            ),
            (
                "replace",
                proposed_id(&mcp, care_correct(kind, &linked, json!({link: ordinary}))).await?,
            ),
            (
                "retract",
                proposed_id(
                    &mcp,
                    json!({
                        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind,
                        "op": "retract", "target": linked, "reason": "Synthetic retraction"
                    }),
                )
                .await?,
            ),
        ];
        for (op, proposal) in proposals {
            let mut tx = w.db.pool.begin().await?;
            let item = get_item(&mut tx, proposal)
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing queued change"))?;
            if ownhealth_mcp::review_shown::visible(&item, &perm) {
                disclosed.push(format!("{kind} {op} visible"));
            }
            if !matches!(
                change::accept_queued(&mut tx, &w.rt, &reviewer, proposal, None).await,
                Err(Fail::Tool(err)) if err.code == "scope_missing"
            ) {
                disclosed.push(format!("{kind} {op} accepted or returned the wrong error"));
            }
            tx.rollback().await?;
        }
        let revised = accept_candidate(&w, &owner, unrelated).await?;
        let revised = mcp
            .call("list_records", json!({"profile": "alex", "kind": kind, "id": revised}))
            .await?
            .ok();
        assert_eq!(revised["data"]["records"][0]["fields"][link], json!(protected));
    }
    assert!(disclosed.is_empty(), "{disclosed:?}");
    Ok(())
}

fn normalize_change_reply(reply: &ToolRes) -> String {
    let mut rendered = dumps(&reply.raw);
    for (field, replacement) in [
        (&reply.sc["data"]["proposal_id"], "<proposal>"),
        (&reply.sc["generated_at"], "<generated_at>"),
        (&reply.sc["as_of"], "<as_of>"),
    ] {
        if let Some(value) = field.as_str() {
            rendered = rendered.replace(value, replacement);
        }
    }
    rendered
}

fn care_retract(kind: &str, target: &Value) -> Value {
    json!({
        "profile": "me", "request_id": Uuid::new_v4(),
        "record_kind": kind, "op": "retract", "target": target, "reason": "Synthetic retraction",
    })
}

async fn record_call(
    conn: &mut sqlx::PgConnection,
    token: Uuid,
    client: &Client,
    tool: &str,
    args: Value,
) -> anyhow::Result<(ToolRes, Value, Vec<Value>)> {
    let day = ownhealth_mcp::limits::today(conn).await?;
    let before = ownhealth_mcp::limits::usage(conn, token, day).await?;
    let audit_cursor: i64 = sqlx::query_scalar("select coalesce(max(id), 0) from audit_event where token_id = $1")
        .bind(token)
        .fetch_one(&mut *conn)
        .await?;
    let reply = client.call_tool(tool, args).await?;
    let after = ownhealth_mcp::limits::usage(conn, token, day).await?;
    // Normalize only request fingerprints and the returned record or proposal ID.
    let mut audit: Vec<Value> = sqlx::query_scalar(
        "select to_jsonb(a) - array['id', 'ts', 'args_summary'] from audit_event a
         where token_id = $1 and id > $2 order by id",
    )
    .bind(token)
    .bind(audit_cursor)
    .fetch_all(conn)
    .await?;
    let returned_id = reply.sc["data"]["proposal_id"]
        .as_str()
        .or_else(|| reply.sc["data"]["records"][0]["id"].as_str());
    if let Some(returned_id) = returned_id {
        for event in &mut audit {
            if let Some(ids) = event["resource_ids"].as_array_mut() {
                for id in ids {
                    if id.as_str() == Some(returned_id) {
                        *id = json!("<returned>");
                    }
                }
            }
        }
    }
    let usage = json!({
        "calls": after.calls - before.calls, "facts": after.facts - before.facts,
        "bytes": after.bytes - before.bytes, "lookups": after.lookups - before.lookups,
        "proposals": after.proposals - before.proposals,
    });
    Ok((reply, usage, audit))
}

async fn supersede_fixture(
    conn: &mut sqlx::PgConnection,
    kind: &str,
    pid: Uuid,
    id: Uuid,
    mut fields: Value,
    src: &SrcRef,
) -> R {
    fields["profile_id"] = json!(pid);
    if kind == "appointment" {
        supersede_appointment(
            conn,
            id,
            &serde_json::from_value(fields)?,
            src,
            "person",
            "Synthetic",
            true,
        )
        .await?;
    } else {
        supersede_supplement_plan(
            conn,
            id,
            &serde_json::from_value(fields)?,
            src,
            "person",
            "Synthetic",
            true,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn correcting_hidden_care_links_is_indistinguishable_from_a_missing_link() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    // Force every proposal UUID to begin with a valid YYYYMMDD date so minimal-mode redaction
    // exercises date-like UUID prefixes deterministically on every run.
    sqlx::query(
        "alter table review_item alter column id set default ('20180312-' || substr(gen_random_uuid()::text, 10))::uuid",
    )
    .execute(&mut *conn)
    .await?;
    let src = SrcRef::Id(ownhealth_core::provenance::create_src(&mut conn, &manual(pid)).await?);
    let mut mismatches = Vec::new();

    for (kind, linked_kind, link, _) in CARE_LINKS {
        let labelled = seed_link(&w, "alex", linked_kind, true).await?;
        let source_hidden = seed_link_from(&w, "alex", linked_kind, false, &SrcRef::New(manual(pid))).await?;
        protect_source(&mut conn, pid, &SrcRef::Id(source_hidden.src_id)).await?;
        let ordinary = seed_link(&w, "alex", linked_kind, false).await?;

        for hidden in [labelled, source_hidden.id] {
            let mut linked_fields = care_fields(kind);
            linked_fields[link] = json!(hidden);
            for mode in ["full", "pseudonymous", "minimal"] {
                let mut tx = w.db.pool.begin().await?;
                let unlinked = seed_care_row(&mut tx, pid, kind, care_fields(kind), &src).await?.id;
                let linked = seed_care_row(&mut tx, pid, kind, linked_fields.clone(), &src).await?.id;
                tx.commit().await?;
                let plaintext = w
                    .token(Tok {
                        identity_mode: mode,
                        scopes: scope_set(["read:records", "write:propose"]),
                        ..Tok::default()
                    })
                    .await?;
                w.set_limit(&plaintext, "rate_per_min", 6000).await?;
                let token_id = w.token_id(&plaintext).await?;
                let principal = ownhealth_core::access::live_mcp_principal(&mut conn, token_id)
                    .await?
                    .context("active token")?;
                let handle = |kind, id| {
                    ownhealth_mcp::v2_contract::record_handle(&w.rt.settings.secret_key, &principal, kind, id)
                };
                let mcp = w.connect(&plaintext).await?;
                let mut targets = Vec::new();
                let mut listed_fields = Vec::new();
                for id in [unlinked, linked] {
                    let listed = mcp
                        .call(
                            "list_records",
                            json!({"profile": "me", "kind": kind, "id": handle(kind, id)}),
                        )
                        .await?
                        .ok();
                    let row = &listed["data"]["records"][0];
                    assert!(row["fields"].get(link).is_none());
                    listed_fields.push(row["fields"].clone());
                    targets.push(json!({"id": row["id"], "version": row["version"]}));
                }
                assert_eq!(listed_fields[0], listed_fields[1]);

                for version in ["current", "bogus", "superseded"] {
                    if version == "superseded" {
                        let mut tx = w.db.pool.begin().await?;
                        supersede_fixture(&mut tx, kind, pid, unlinked, care_fields(kind), &src).await?;
                        supersede_fixture(&mut tx, kind, pid, linked, linked_fields.clone(), &src).await?;
                        tx.commit().await?;
                    }
                    for (op, patch) in [
                        ("clear", json!({link: null})),
                        ("replace", json!({link: handle(linked_kind, ordinary)})),
                        ("unrelated correction", unrelated_patch(kind)),
                        ("retract", Value::Null),
                    ] {
                        let mut results = Vec::new();
                        for target in &targets {
                            let mut target = target.clone();
                            if version == "bogus" {
                                target["version"] = json!("bogus-version");
                            }
                            let args = if op == "retract" {
                                care_retract(kind, &target)
                            } else {
                                care_correct(kind, &target, patch.clone())
                            };
                            let (reply, usage, audit) =
                                record_call(&mut conn, token_id, &mcp, "propose_change", args).await?;
                            if version == "current" && !reply.is_error {
                                let proposal_id = reply.sc["data"]["proposal_id"].as_str().context("proposal_id")?;
                                assert!(
                                    proposal_id.starts_with("20180312-"),
                                    "expected date-prefixed proposal_id: {proposal_id}"
                                );
                                let review_url = reply.sc["data"]["review_url"].as_str().context("review_url")?;
                                assert!(
                                    review_url.ends_with(&format!("/import-review?item={proposal_id}")),
                                    "{kind} {mode} {op}: review_url corrupted: {review_url}"
                                );
                            }
                            let outcome = if reply.is_error {
                                &reply.sc["code"]
                            } else {
                                &reply.sc["data"]["status"]
                            };
                            results.push((outcome.clone(), normalize_change_reply(&reply), usage, audit));
                        }
                        let current = version == "current";
                        let expected = if current { "queued_for_review" } else { "stale_version" };
                        if results[0] != results[1]
                            || results[0].0 != expected
                            || results[0].2["proposals"] != json!(i64::from(current))
                            || results[0].3.len() != if current { 2 } else { 1 }
                        {
                            mismatches.push(format!(
                                "{kind} {mode} {op} {version}: expected {expected}, unlinked {}, hidden link {}",
                                results[0].0, results[1].0,
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    Ok(())
}

#[tokio::test]
async fn document_hidden_care_links_match_absent_links() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let limited_token = w.tok_scopes(scope_set(["read:records", "write:propose"])).await?;
    w.set_limit(&limited_token, "rate_per_min", 6000).await?;
    let token = w.token_id(&limited_token).await?;
    let limited = w.connect(&limited_token).await?;
    let owner = w.connect(&w.tok().await?).await?;
    let row_src = SrcRef::Id(ownhealth_core::provenance::create_src(&mut conn, &manual(pid)).await?);
    let mut failures = Vec::new();

    for (doc_type, flags) in [("lab_report", json!({})), ("other", json!({"sensitive": true}))] {
        sqlx::query("update document set doc_type = $1, flags = $2 where id = $3")
            .bind(doc_type)
            .bind(flags)
            .bind(w.doc_id)
            .execute(&mut *conn)
            .await?;
        let link_src = SrcRef::New(region(pid, w.doc_id, [0.1, 0.2, 0.3, 0.4]));
        for (kind, linked_kind, link, _) in CARE_LINKS {
            let hidden_link = seed_link_from(&w, "alex", linked_kind, false, &link_src).await?.id;
            let mut linked_fields = care_fields(kind);
            linked_fields[link] = json!(hidden_link);
            let mut tx = w.db.pool.begin().await?;
            let unlinked = seed_care_row(&mut tx, pid, kind, care_fields(kind), &row_src).await?;
            let linked = seed_care_row(&mut tx, pid, kind, linked_fields.clone(), &row_src).await?;
            tx.commit().await?;

            let read = |id| json!({"profile": "alex", "kind": kind, "id": id});
            let control = owner.call("list_records", read(linked.id)).await?.ok();
            assert_eq!(control["data"]["records"][0]["fields"][link], json!(hidden_link));
            let mut reads = Vec::new();
            let mut targets = Vec::new();
            for id in [unlinked.id, linked.id] {
                let (reply, quota, audit) = record_call(&mut conn, token, &limited, "list_records", read(id)).await?;
                let result = reply.ok();
                let row = &result["data"]["records"][0];
                let version = row["version"].as_str().context("listed version")?;
                targets.push(json!({"id": id, "version": version}));
                let body = normalize_change_reply(&reply)
                    .replace(&id.to_string(), "<record>")
                    .replace(version, "<version>");
                reads.push((body, quota, audit));
            }
            if reads[0] != reads[1] {
                failures.push(format!(
                    "{doc_type} {kind}: linked and unlinked read, quota or audit differ"
                ));
            }

            let mut missing = care_fields(kind);
            missing[link] = json!(Uuid::new_v4());
            let (absent, quota, audit) =
                record_call(&mut conn, token, &limited, "propose_change", care_add(kind, missing)).await?;
            assert_eq!(absent.err()["code"], "unknown");
            assert_eq!(quota["proposals"], 0);
            let (hidden, hidden_quota, hidden_audit) = record_call(
                &mut conn,
                token,
                &limited,
                "propose_change",
                care_add(kind, linked_fields),
            )
            .await?;
            if (hidden.raw, hidden_quota, hidden_audit) != (absent.raw, quota, audit) {
                failures.push(format!(
                    "{doc_type} {kind}: document-hidden and missing link adds differ"
                ));
            }

            for op in ["correct", "retract"] {
                let mut submissions = Vec::new();
                for target in &targets {
                    let args = if op == "correct" {
                        care_correct(kind, target, json!({link: null}))
                    } else {
                        care_retract(kind, target)
                    };
                    let (reply, quota, audit) = record_call(&mut conn, token, &limited, "propose_change", args).await?;
                    assert_eq!(reply.ok()["data"]["status"], "queued_for_review");
                    assert_eq!(quota["proposals"], 1);
                    submissions.push((normalize_change_reply(&reply), quota, audit));
                }
                if submissions[0] != submissions[1] {
                    failures.push(format!(
                        "{doc_type} {kind} {op}: linked and unlinked reply, quota or audit differ"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[tokio::test]
async fn document_hidden_change_targets_match_missing_targets() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let limited_token = w.tok_scopes(scope_set(["read:records", "write:propose"])).await?;
    let token = w.token_id(&limited_token).await?;
    let limited = w.connect(&limited_token).await?;
    let owner = w.connect(&w.tok().await?).await?;
    sqlx::query("update document set doc_type = 'lab_report' where id = $1")
        .bind(w.doc_id)
        .execute(&mut *conn)
        .await?;
    let src = SrcRef::New(region(pid, w.doc_id, [0.1, 0.2, 0.3, 0.4]));
    let mut failures = Vec::new();
    for kind in ["appointment", "supplement_plan", "procedure"] {
        let (row, patch) = if kind == "procedure" {
            let row = add_record(
                &mut conn,
                &RecordIn::from_json(kind, json!({"profile_id": pid, "text": "Synthetic procedure"}))?,
                &src,
                RecordOptions::new("person"),
            )
            .await?;
            (row, json!({"text": "Synthetic correction"}))
        } else {
            (
                seed_care_row(&mut conn, pid, kind, care_fields(kind), &src).await?,
                unrelated_patch(kind),
            )
        };
        let target = care_target(&owner, kind, row.id).await?;
        assert_eq!(target["id"], json!(row.id));
        let missing = Uuid::new_v4();
        let missing_target = json!({"id": missing, "version": target["version"]});
        for op in ["read", "correct", "retract"] {
            let mut results = Vec::new();
            for candidate in [&missing_target, &target] {
                let (tool, args) = match op {
                    "read" => (
                        "list_records",
                        json!({"profile": "alex", "kind": kind, "id": candidate["id"]}),
                    ),
                    "correct" => ("propose_change", care_correct(kind, candidate, patch.clone())),
                    _ => ("propose_change", care_retract(kind, candidate)),
                };
                let (reply, quota, audit) = record_call(&mut conn, token, &limited, tool, args).await?;
                results.push((reply.sc["code"].clone(), reply.raw, quota, audit));
            }
            assert_eq!(results[0].0, "unknown");
            assert_eq!(results[0].2["proposals"], 0);
            if results[0] != results[1] {
                failures.push(format!(
                    "{kind} {op}: missing returned {}, document-hidden returned {}",
                    results[0].0, results[1].0
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[tokio::test]
async fn care_plan_citations_require_the_document_permission() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let limited_token = w.tok_scopes(scope_set(["read:records"])).await?;
    let owner_token = w.tok().await?;
    w.set_limit(&limited_token, "rate_per_min", 6000).await?;
    w.set_limit(&owner_token, "rate_per_min", 6000).await?;
    let limited = w.connect(&limited_token).await?;
    let owner = w.connect(&owner_token).await?;
    let missing = limited
        .call_tool("get_source", json!({"src_id": ownhealth_core::ids::new_src_id()}))
        .await?;
    assert_eq!(missing.err()["code"], "unknown");

    for (doc_type, flags) in [("lab_report", json!({})), ("other", json!({"sensitive": true}))] {
        sqlx::query("update document set doc_type = $1, flags = $2 where id = $3")
            .bind(doc_type)
            .bind(flags)
            .bind(w.doc_id)
            .execute(&mut *conn)
            .await?;
        for (kind, _, _, _) in CARE_LINKS {
            let src = SrcRef::New(region(pid, w.doc_id, [0.1, 0.2, 0.3, 0.4]));
            let row = seed_care_row(&mut conn, pid, kind, care_fields(kind), &src).await?;
            let args = json!({"src_id": row.src_id});
            let readable = owner.call_tool("get_source", args.clone()).await?.ok();
            assert_eq!(readable["data"]["fact"]["table"], kind);
            assert!(readable["data"]["printed"]["name"]["text"].is_string());
            let hidden = limited.call_tool("get_source", args).await?;
            assert_eq!(hidden.raw, missing.raw, "{kind} from {doc_type}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn accepted_care_plan_corrections_keep_the_original_source_gate() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut conn = w.conn().await?;
    let limited_token = w.tok_scopes(scope_set(["read:records", "write:propose"])).await?;
    let owner_token = w.tok().await?;
    w.set_limit(&limited_token, "rate_per_min", 6000).await?;
    w.set_limit(&owner_token, "rate_per_min", 6000).await?;
    let limited = w.connect(&limited_token).await?;
    let owner = w.connect(&owner_token).await?;
    sqlx::query("update document set doc_type = 'lab_report' where id = $1")
        .bind(w.doc_id)
        .execute(&mut *conn)
        .await?;
    for (kind, _, _, _) in CARE_LINKS {
        for (src, protected) in [
            (SrcRef::New(manual(pid)), false),
            (SrcRef::New(region(pid, w.doc_id, [0.1, 0.2, 0.3, 0.4])), true),
        ] {
            let original = seed_care_row(&mut conn, pid, kind, care_fields(kind), &src).await?;
            let mut previous = original.id;
            for patch in [unrelated_patch(kind), unrelated_patch(kind)] {
                let target = care_target(&owner, kind, previous).await?;
                let proposal = proposed_id(&owner, care_correct(kind, &target, patch)).await?;
                let corrected = accept_candidate(&w, &reviewer, proposal).await?;
                let args = json!({"profile": "alex", "kind": kind, "id": corrected});
                let owner_read = owner.call_tool("list_records", args.clone()).await?.ok();
                let row = &owner_read["data"]["records"][0];
                let name = if kind == "appointment" { "title" } else { "name" };
                assert_eq!(row["fields"][name]["text"], care_fields(kind)[name]);

                let limited_read = limited.call_tool("list_records", args).await?;
                let citation = json!({"src_id": row["src"]});
                let own_citation = owner.call_tool("get_source", citation.clone()).await?.ok();
                assert_eq!(own_citation["data"]["kind"], "agent_proposal");
                let limited_citation = limited.call_tool("get_source", citation).await?;
                if protected {
                    assert_eq!(limited_read.err()["code"], "unknown");
                    assert_eq!(limited_citation.err()["code"], "unknown");
                } else {
                    assert_eq!(limited_read.ok()["data"]["records"][0]["id"], row["id"]);
                    assert_eq!(
                        limited_citation.ok()["data"]["printed"]["name"]["text"],
                        care_fields(kind)[name]
                    );
                }
                previous = corrected;
            }
        }
    }
    Ok(())
}

async fn propose_care_clearing_lab_link(w: &World, mcp: &Client) -> anyhow::Result<Vec<(Uuid, &'static str, Uuid)>> {
    use ownhealth_core::observations::{CommitOptions, commit_observation};

    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let mut proposals = Vec::new();
    for (kind, linked_kind, link, _) in CARE_LINKS {
        let linked = seed_link_from(w, "alex", linked_kind, false, &SrcRef::New(manual(pid))).await?;
        let lab = obs(
            "Synthetic lab value",
            "97",
            Some("mg/dL"),
            "ldl_c",
            Some("13457-7"),
            "2026-10-01",
        );
        commit_observation(
            &mut conn,
            &lab.model(pid)?,
            &SrcRef::Id(linked.src_id),
            CommitOptions::new("person"),
        )
        .await?;
        let mut fields = care_fields(kind);
        fields[link] = json!(linked.id);
        let row = seed_care_row(&mut conn, pid, kind, fields, &SrcRef::New(manual(pid))).await?;
        let target = care_target(mcp, kind, row.id).await?;
        let proposal = proposed_id(mcp, care_correct(kind, &target, json!({link: null}))).await?;
        proposals.push((proposal, link, linked.id));
    }
    Ok(proposals)
}

#[tokio::test]
async fn review_queue_requires_live_access_to_care_plan_sources() -> R {
    use ownhealth_core::access::{effective_permission, set_grant};
    use ownhealth_core::review::{MCP_CHANGE_KIND, get_item};
    use ownhealth_mcp::review_shown::{count_shown_by_kind, opens_document, visible};

    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let reviewer = Principal::session(w.user("sam"), w.family.household_id);
    let proposer = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    set_grant(
        &mut conn,
        w.user("sam"),
        w.pid("alex"),
        "caregiver",
        Some(&scope_set(["read:records", "read:sensitive"])),
        Some(w.user("alex")),
        None,
    )
    .await?;
    let limited = effective_permission(&mut conn, &reviewer, w.pid("alex")).await?;
    assert!(limited.may_read_sensitive("read:records"));
    assert!(!limited.has("read:labs"));
    set_grant(
        &mut conn,
        w.user("sam"),
        w.pid("alex"),
        "caregiver",
        Some(&scope_set(["read:records", "read:labs"])),
        Some(w.user("alex")),
        None,
    )
    .await?;
    let lab_reader = effective_permission(&mut conn, &reviewer, w.pid("alex")).await?;
    assert!(lab_reader.has("read:labs"));
    assert!(!lab_reader.may_read_sensitive("read:records"));
    let full = effective_permission(&mut conn, &owner, w.pid("alex")).await?;
    let proposals = propose_care_clearing_lab_link(&w, &proposer).await?;
    let limited_counts = count_shown_by_kind(&mut conn, w.family.household_id, &[&limited]).await?;
    let lab_counts = count_shown_by_kind(&mut conn, w.family.household_id, &[&lab_reader]).await?;
    assert_eq!(limited_counts.get(MCP_CHANGE_KIND), None);
    assert_eq!(lab_counts.get(MCP_CHANGE_KIND), Some(&2));
    for (proposal, link, linked_id) in proposals {
        let mut tx = w.db.pool.begin().await?;
        let item = get_item(&mut tx, proposal)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing queued change"))?;
        assert_eq!(item.payload["previous_fields"][link], json!(linked_id));
        assert!(visible(&item, &full) && opens_document(&mut tx, &item, &full).await?);
        assert!(!(visible(&item, &limited) && opens_document(&mut tx, &item, &limited).await?));
        assert!(visible(&item, &lab_reader) && opens_document(&mut tx, &item, &lab_reader).await?);
        assert_eq!(item.payload["sensitive"], false);
        tx.rollback().await?;
        accept_candidate(&w, &owner, proposal).await?;
    }
    let records_only = w
        .connect(&w.tok_scopes(scope_set(["read:records", "write:propose"])).await?)
        .await?;
    for (proposal, link, _) in propose_care_clearing_lab_link(&w, &records_only).await? {
        let mut tx = w.db.pool.begin().await?;
        let item = get_item(&mut tx, proposal)
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing queued change"))?;
        assert!(item.payload["previous_fields"].get(link).is_none());
        assert_eq!(item.payload["sensitive"], false);
        assert!(visible(&item, &lab_reader) && opens_document(&mut tx, &item, &lab_reader).await?);
        tx.rollback().await?;
        accept_candidate(&w, &owner, proposal).await?;
    }
    Ok(())
}

#[tokio::test]
async fn losing_lab_scope_blocks_review_of_care_plan_corrections() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let token = w.tok().await?;
    let token_id = w.token_id(&token).await?;
    let proposer = w.connect(&token).await?;
    let proposals = propose_care_clearing_lab_link(&w, &proposer).await?;
    let mut conn = w.conn().await?;
    sqlx::query("update api_token set scopes = array_remove(scopes, 'read:labs') where id = $1")
        .bind(token_id)
        .execute(&mut *conn)
        .await?;
    for (proposal, link, _) in proposals {
        let mut tx = w.db.pool.begin().await?;
        let result = change::accept_queued(&mut tx, &w.rt, &owner, proposal, None).await;
        assert!(
            matches!(&result, Err(Fail::Tool(err)) if err.code == "scope_missing"),
            "{link}: {result:?}"
        );
        tx.rollback().await?;
    }
    Ok(())
}

#[tokio::test]
async fn losing_sensitive_scope_blocks_review_of_unrelated_care_corrections() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let token = w.tok().await?;
    let token_id = w.token_id(&token).await?;
    let mcp = w.connect(&token).await?;
    let mut conn = w.conn().await?;
    let mut proposals = Vec::new();
    for (kind, linked_kind, link, _) in CARE_LINKS {
        let mut fields = care_fields(kind);
        fields[link] = json!(seed_link(&w, "alex", linked_kind, true).await?);
        let row = seed_care_row(
            &mut conn,
            w.pid("alex"),
            kind,
            fields,
            &SrcRef::New(manual(w.pid("alex"))),
        )
        .await?;
        let target = care_target(&mcp, kind, row.id).await?;
        proposals.push((
            kind,
            proposed_id(&mcp, care_correct(kind, &target, unrelated_patch(kind))).await?,
        ));
    }

    sqlx::query("update api_token set scopes = array_remove(scopes, 'read:sensitive') where id = $1")
        .bind(token_id)
        .execute(&mut *conn)
        .await?;
    let mut accepted = Vec::new();
    for (kind, proposal) in proposals {
        let mut tx = w.db.pool.begin().await?;
        if !matches!(
            change::accept_queued(&mut tx, &w.rt, &owner, proposal, None).await,
            Err(Fail::Tool(err)) if err.code == "scope_missing"
        ) {
            accepted.push(kind);
        }
        tx.rollback().await?;
    }
    assert!(
        accepted.is_empty(),
        "sensitive review proceeded after scope loss: {accepted:?}"
    );
    Ok(())
}

#[tokio::test]
async fn links_retracted_or_recorded_after_as_of_are_omitted() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mcp = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    let mut exposed = Vec::new();

    for (kind, linked_kind, link, table) in CARE_LINKS {
        let retracted = seed_link(&w, "alex", linked_kind, false).await?;
        let mut fields = care_fields(kind);
        fields[link] = json!(retracted);
        let id = accept_candidate(&w, &owner, proposed_id(&mcp, care_add(kind, fields)).await?).await?;
        ownhealth_core::records::retract_record(&mut conn, linked_kind, retracted, "Synthetic retraction").await?;
        let rows = mcp
            .call("list_records", json!({"profile": "alex", "kind": kind, "id": id}))
            .await?
            .ok();
        let row = &rows["data"]["records"][0];
        assert_eq!(row["id"], json!(id));
        if row["fields"].get(link).is_some() {
            exposed.push(format!("{kind}: retracted {link}"));
        }

        let linked = seed_link(&w, "alex", linked_kind, false).await?;
        let mut fields = care_fields(kind);
        fields[link] = json!(linked);
        let later = accept_candidate(&w, &owner, proposed_id(&mcp, care_add(kind, fields)).await?).await?;
        let mut leader = care_fields(kind);
        if kind == "appointment" {
            leader["starts_at"] = json!("2027-02-10T09:00:00Z");
        }
        let first = accept_candidate(&w, &owner, proposed_id(&mcp, care_add(kind, leader)).await?).await?;
        let page_args = json!({"profile": "alex", "kind": kind, "from": "2027-01-01", "limit": 1});
        // Include the newer appointment first, then both January rows from the same snapshot.
        let page = mcp.call("list_records", page_args.clone()).await?.ok();
        assert_eq!(page["data"]["records"][0]["id"], json!(first));
        let mut cursor = page["next_cursor"].clone();
        assert!(cursor.is_string());

        // The next page uses its original as_of. Move the linked fixture strictly past that cutoff
        // while keeping it at or before the next page's current database time.
        let page1_done: DateTime<chrono::Utc> = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?;
        w.exec(&format!(
            "alter table {table} disable trigger user;
             update {table}
                set recorded_at = greatest(recorded_at, '{}'::timestamptz) + interval '1 microsecond'
              where id = '{linked}';
             alter table {table} enable trigger user;",
            page1_done.to_rfc3339(),
        ))
        .await?;
        let moved_at: DateTime<chrono::Utc> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select recorded_at from {table} where id = $1"
        )))
        .bind(linked)
        .fetch_one(&mut *conn)
        .await?;
        while sqlx::query_scalar::<_, DateTime<chrono::Utc>>("select now()")
            .fetch_one(&mut *conn)
            .await?
            < moved_at
        {
            tokio::task::yield_now().await;
        }
        let mut found = false;
        while cursor.is_string() {
            let mut args = page_args.clone();
            args["cursor"] = cursor;
            let page = mcp.call("list_records", args).await?.ok();
            let row = &page["data"]["records"][0];
            if row["id"] == json!(later) {
                found = true;
                if row["fields"].get(link).is_some() {
                    exposed.push(format!("{kind}: {link} recorded after cursor snapshot"));
                }
            }
            cursor = page["next_cursor"].clone();
        }
        assert!(found, "{kind} missing from next pages");
    }
    assert!(exposed.is_empty(), "{exposed:?}");
    Ok(())
}

#[tokio::test]
async fn links_retracted_after_the_cursor_snapshot_stay_on_later_pages() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mcp = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    let mut dropped = Vec::new();

    for (kind, linked_kind, link, _) in CARE_LINKS {
        let linked = seed_link(&w, "alex", linked_kind, false).await?;
        let mut fields = care_fields(kind);
        fields[link] = json!(linked);
        let later = accept_candidate(&w, &owner, proposed_id(&mcp, care_add(kind, fields)).await?).await?;
        let mut leader = care_fields(kind);
        if kind == "appointment" {
            leader["starts_at"] = json!("2027-02-10T09:00:00Z");
        }
        let first = accept_candidate(&w, &owner, proposed_id(&mcp, care_add(kind, leader)).await?).await?;
        let page_args = json!({"profile": "alex", "kind": kind, "from": "2027-01-01", "limit": 1});
        let page = mcp.call("list_records", page_args.clone()).await?.ok();
        assert_eq!(page["data"]["records"][0]["id"], json!(first));
        let mut cursor = page["next_cursor"].clone();
        assert!(cursor.is_string());

        // The link was current at the first page's snapshot, so the next pages still show it.
        ownhealth_core::records::retract_record(&mut conn, linked_kind, linked, "Synthetic retraction").await?;
        let mut found = false;
        while cursor.is_string() {
            let mut args = page_args.clone();
            args["cursor"] = cursor;
            let page = mcp.call("list_records", args).await?.ok();
            let row = &page["data"]["records"][0];
            if row["id"] == json!(later) {
                found = true;
                if row["fields"][link] != json!(linked) {
                    dropped.push(format!("{kind}: {link} retracted after cursor snapshot"));
                }
            }
            cursor = page["next_cursor"].clone();
        }
        assert!(found, "{kind} missing from next pages");
    }
    assert!(dropped.is_empty(), "{dropped:?}");
    Ok(())
}

#[tokio::test]
async fn live_mcp_care_changes_can_link_records_committed_after_transaction_start() -> R {
    use ownhealth_core::access::{effective_permission, live_mcp_principal};
    use ownhealth_core::review::ChangeDraft;
    use ownhealth_mcp::tools::care_plans::{APPOINTMENT, SUPPLEMENT_PLAN};
    use ownhealth_mcp::v2_contract::{record_handle, record_version};

    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let mut principals = Vec::new();
    for mode in ["full", "pseudonymous", "minimal"] {
        let token = w
            .token(Tok {
                identity_mode: mode,
                ..Tok::default()
            })
            .await?;
        let token_id = w.token_id(&token).await?;
        let principal = live_mcp_principal(&mut conn, token_id).await?.context("active token")?;
        principals.push((mode, principal));
    }
    let secret = &w.rt.settings.secret_key;
    let mut refused = Vec::new();

    for (kind, linked_kind, link, table) in CARE_LINKS {
        let domain = if kind == "appointment" {
            &APPOINTMENT
        } else {
            &SUPPLEMENT_PLAN
        };
        let target = seed_care_row(&mut conn, pid, kind, care_fields(kind), &SrcRef::New(manual(pid))).await?;
        let mut tx = w.db.pool.begin().await?;
        let started: DateTime<chrono::Utc> = sqlx::query_scalar("select transaction_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        // The fixture commits on a separate connection. The primary target predates this transaction.
        let recent = seed_link_from(&w, "alex", linked_kind, false, &SrcRef::New(manual(pid))).await?;
        w.exec(&format!(
            "alter table {table} disable trigger user;
             update {table} set recorded_at = '{}'::timestamptz + interval '1 hour' where id = '{}';
             alter table {table} enable trigger user;",
            started.to_rfc3339(),
            recent.id,
        ))
        .await?;
        let row = ownhealth_core::records::get_record(&mut tx, linked_kind, recent.id)
            .await?
            .context("committed linked record")?;
        let recorded_at = row["recorded_at"]
            .as_str()
            .and_then(ownhealth_mcp::v2_contract::instant)
            .context("link recorded time")?;
        assert!(recorded_at > started);

        for (mode, principal) in &principals {
            let permission = effective_permission(&mut tx, principal, pid).await?;
            let context = change::ChangeContext {
                principal,
                permission: &permission,
                runtime: &w.rt,
            };
            let handle = record_handle(secret, principal, linked_kind, recent.id);
            let mut fields = care_fields(kind);
            fields[link] = json!(handle);
            for draft in [
                json!({"record_kind": kind, "op": "add", "fields": fields}),
                json!({
                    "record_kind": kind, "op": "correct", "fields": {link: handle},
                    "reason": "Synthetic correction",
                    "target": {
                        "id": record_handle(secret, principal, kind, target.id),
                        "version": record_version(secret, principal, kind, target.id),
                    },
                }),
            ] {
                let op = draft["op"].clone();
                let draft: ChangeDraft = serde_json::from_value(draft)?;
                if let Err(error) = (domain.authorize)(&mut tx, &context, &draft).await {
                    refused.push(format!("{kind} {mode} {op} authorization: {error:?}"));
                    continue;
                }
                match (domain.prepare)(&mut tx, &context, draft).await {
                    Ok(change) => assert!(change.sources.contains(&recent.src_id), "{kind} {mode} {op}"),
                    Err(error) => refused.push(format!("{kind} {mode} {op} preparation: {error:?}")),
                }
            }
        }
        tx.rollback().await?;
    }
    assert!(refused.is_empty(), "{refused:#?}");
    Ok(())
}

#[tokio::test]
async fn unrelated_corrections_preserve_retracted_care_links() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mcp = w.connect(&w.tok().await?).await?;
    let limited = w
        .connect(&w.tok_scopes(scope_set(["read:records", "write:propose"])).await?)
        .await?;
    let mut conn = w.conn().await?;
    let mut rejected = Vec::new();

    for (kind, linked_kind, link, _) in CARE_LINKS {
        let linked = seed_link(&w, "alex", linked_kind, false).await?;
        let mut fields = care_fields(kind);
        fields[link] = json!(linked);
        let id = accept_candidate(&w, &owner, proposed_id(&mcp, care_add(kind, fields)).await?).await?;
        ownhealth_core::records::retract_record(&mut conn, linked_kind, linked, "Synthetic retraction").await?;
        let target = care_target(&limited, kind, id).await?;
        let missing = Uuid::new_v4();
        let add = |link_id| {
            let mut fields = care_fields(kind);
            fields[link] = json!(link_id);
            care_add(kind, fields)
        };
        for (retracted, absent) in [
            (add(linked), add(missing)),
            (
                care_correct(kind, &target, json!({link: linked})),
                care_correct(kind, &target, json!({link: missing})),
            ),
        ] {
            let absent = limited.call_tool("propose_change", absent).await?.err();
            assert_eq!(absent["code"], "unknown");
            assert_eq!(limited.call_tool("propose_change", retracted).await?.err(), absent);
        }
        let proposal = proposed_id(&limited, care_correct(kind, &target, unrelated_patch(kind))).await?;
        match accept_candidate(&w, &owner, proposal).await {
            Ok(id) => {
                let row = if kind == "appointment" {
                    get_appointment(&mut conn, id).await?
                } else {
                    get_supplement_plan(&mut conn, id).await?
                }
                .context("corrected row")?;
                assert_eq!(row[link], json!(linked));
            }
            Err(err) => rejected.push(format!("{kind}: {err}")),
        }
    }
    assert!(rejected.is_empty(), "{rejected:?}");
    Ok(())
}

async fn seed_care_row(
    conn: &mut sqlx::PgConnection,
    profile: Uuid,
    kind: &str,
    mut fields: serde_json::Value,
    src: &SrcRef,
) -> anyhow::Result<ownhealth_core::observations::Committed> {
    fields["profile_id"] = json!(profile);
    let opts = CarePlanOptions::new("person", true);
    Ok(if kind == "appointment" {
        add_appointment(conn, &serde_json::from_value(fields)?, src, opts).await?
    } else {
        add_supplement_plan(conn, &serde_json::from_value(fields)?, src, opts).await?
    })
}

async fn protect_source(conn: &mut sqlx::PgConnection, profile: Uuid, source: &SrcRef) -> R {
    add_record(
        conn,
        &RecordIn::from_json(
            "condition",
            json!({
                "profile_id": profile, "text": "Synthetic condition", "sensitivity": ["mental_health"]
            }),
        )?,
        source,
        RecordOptions::new("person"),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn source_hidden_links_are_omitted_refused_and_require_sensitive_review() -> R {
    use ownhealth_core::access::{effective_permission, set_grant};
    use ownhealth_core::review::get_item;

    let w = world().await?;
    let pid = w.pid("alex");
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let reviewer = Principal::session(w.user("sam"), w.family.household_id);
    let owner_mcp = w.connect(&w.tok().await?).await?;
    let limited = w
        .connect(&w.tok_scopes(scope_set(["read:records", "write:propose"])).await?)
        .await?;
    let mut conn = w.conn().await?;
    set_grant(
        &mut conn,
        w.user("sam"),
        pid,
        "caregiver",
        Some(&scope_set(["read:records"])),
        Some(w.user("alex")),
        None,
    )
    .await?;
    let reviewer_perm = effective_permission(&mut conn, &reviewer, pid).await?;
    let mut failures = Vec::new();

    for (kind, linked_kind, link, _) in CARE_LINKS {
        let linked_fields = if linked_kind == "visit" {
            json!({"profile_id": pid, "class": "AMB", "period_start": "2026-10-01T09:00:00Z"})
        } else {
            json!({"profile_id": pid, "name": "Synthetic course", "med_status": "active"})
        };
        let linked = add_record(
            &mut conn,
            &RecordIn::from_json(linked_kind, linked_fields)?,
            &SrcRef::New(manual(pid)),
            RecordOptions::new("person"),
        )
        .await?;
        let mut fields = care_fields(kind);
        fields[link] = json!(linked.id);
        let row = seed_care_row(&mut conn, pid, kind, fields.clone(), &SrcRef::New(manual(pid))).await?;
        let args = json!({"profile": "alex", "kind": kind, "id": row.id});
        let before = limited.call("list_records", args.clone()).await?.ok();
        assert_eq!(before["data"]["records"][0]["fields"][link], json!(linked.id));

        let target = care_target(&limited, kind, row.id).await?;
        let before_protection = [
            ("add", proposed_id(&limited, care_add(kind, fields.clone())).await?),
            (
                "correct",
                proposed_id(&limited, care_correct(kind, &target, json!({link: linked.id}))).await?,
            ),
        ];
        protect_source(&mut conn, pid, &SrcRef::Id(linked.src_id)).await?;
        let limited_row = limited.call("list_records", args.clone()).await?.ok();
        if limited_row["data"]["records"][0]["fields"].get(link).is_some() {
            failures.push(format!("{kind}: source-hidden handle returned"));
        }
        let privileged = owner_mcp.call("list_records", args).await?.ok();
        assert_eq!(privileged["data"]["records"][0]["fields"][link], json!(linked.id));

        let missing_id = Uuid::new_v4();
        let mut missing = care_fields(kind);
        missing[link] = json!(missing_id);
        for (operation, protected, absent) in [
            ("add", care_add(kind, fields.clone()), care_add(kind, missing)),
            (
                "correct",
                care_correct(kind, &target, json!({link: linked.id})),
                care_correct(kind, &target, json!({link: missing_id})),
            ),
        ] {
            let reply = limited.call_tool("propose_change", protected).await?;
            let missing = limited.call_tool("propose_change", absent).await?;
            assert_eq!(missing.err()["code"], "unknown");
            if !reply.is_error || reply.raw != missing.raw {
                failures.push(format!("{kind} {operation}: source-hidden handle could be proposed"));
            }
        }

        let privileged_add = proposed_id(&owner_mcp, care_add(kind, fields)).await?;
        let inherited = proposed_id(&limited, care_correct(kind, &target, unrelated_patch(kind))).await?;
        for (operation, proposal) in [("add", privileged_add), ("inherited correction", inherited)] {
            let mut tx = w.db.pool.begin().await?;
            let item = get_item(&mut tx, proposal)
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing queued change"))?;
            if ownhealth_mcp::review_shown::visible(&item, &reviewer_perm) {
                failures.push(format!("{kind} {operation}: proposal visible to limited reviewer"));
            }
            if !matches!(
                change::accept_queued(&mut tx, &w.rt, &reviewer, proposal, None).await,
                Err(Fail::Tool(err)) if err.code == "scope_missing"
            ) {
                failures.push(format!("{kind} {operation}: limited review proceeded"));
            }
            tx.rollback().await?;
        }
        for (operation, proposal) in before_protection {
            let mut tx = w.db.pool.begin().await?;
            if !matches!(
                change::accept_queued(&mut tx, &w.rt, &owner, proposal, None).await,
                Err(Fail::Tool(err)) if err.code == "unknown"
            ) {
                failures.push(format!(
                    "{kind} {operation}: apply did not recheck the proposed link source"
                ));
            }
            tx.rollback().await?;
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[tokio::test]
async fn source_hidden_care_targets_match_missing_targets() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let limited = w
        .connect(&w.tok_scopes(scope_set(["read:records", "write:propose"])).await?)
        .await?;
    let mut conn = w.conn().await?;
    let mut failures = Vec::new();

    for (kind, _, _, _) in CARE_LINKS {
        let row = seed_care_row(&mut conn, pid, kind, care_fields(kind), &SrcRef::New(manual(pid))).await?;
        let visible = care_target(&limited, kind, row.id).await?;
        let reply = limited
            .call_tool(
                "propose_change",
                care_correct(
                    kind,
                    &json!({"id": visible["id"], "version": "bogus"}),
                    unrelated_patch(kind),
                ),
            )
            .await?;
        assert_eq!(reply.err()["code"], "stale_version");
        protect_source(&mut conn, pid, &SrcRef::Id(row.src_id)).await?;
        let missing = Uuid::new_v4();

        let listed = limited
            .call_tool("list_records", json!({"profile": "alex", "kind": kind, "id": row.id}))
            .await?;
        assert_eq!(listed.err()["code"], "unknown");
        for op in ["correct", "retract"] {
            let mut replies = Vec::new();
            for id in [row.id, missing] {
                let mut args = care_correct(kind, &json!({"id": id, "version": "bogus"}), unrelated_patch(kind));
                if op == "retract" {
                    args["op"] = json!("retract");
                    args.as_object_mut()
                        .context("proposal arguments")?
                        .shift_remove("fields");
                }
                replies.push(limited.call_tool("propose_change", args).await?.err());
            }
            assert_eq!(replies[1]["code"], "unknown");
            if replies[0] != replies[1] {
                failures.push(format!(
                    "{kind} {op}: source-hidden returned {}, missing returned {}",
                    replies[0]["code"], replies[1]["code"]
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[tokio::test]
async fn source_hidden_care_rows_do_not_affect_filters_pages_or_audit() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let token = w.tok_scopes(scope_set(["read:records", "write:propose"])).await?;
    let token_id = w.token_id(&token).await?;
    let mcp = w.connect(&token).await?;
    let privileged = w.connect(&w.tok().await?).await?;
    let src = SrcRef::New(manual(pid));
    let mut conn = w.conn().await?;
    let hidden_src = add_record_json(
        &mut conn,
        "visit",
        json!({
            "profile_id": pid, "class": "AMB", "period_start": "2026-10-01T09:00:00Z",
            "sensitivity": ["mental_health"]
        }),
        pid,
    )
    .await?;

    for (kind, _, _, _) in CARE_LINKS {
        // Both visible rows tie on starts_at (appointment) or transaction-recorded_at (plan).
        let mut tx = w.db.pool.begin().await?;
        let mut tied_ids = [
            seed_care_row(&mut tx, pid, kind, care_fields(kind), &src).await?.id,
            seed_care_row(&mut tx, pid, kind, care_fields(kind), &src).await?.id,
        ];
        tx.commit().await?;
        tied_ids.sort_unstable();
        let page_args = json!({"profile": "alex", "kind": kind, "from": "2027-01-01", "to": "2027-02-28", "lifecycle": "current", "limit": 1});
        let baseline = mcp.call("list_records", page_args.clone()).await?.ok();
        assert_eq!(baseline["data"]["records"][0]["id"], json!(tied_ids[0]));
        assert!(baseline["next_cursor"].is_string());

        // This unlabelled care row is hidden only because its source also backs a sensitive fact.
        let mut hidden_fields = care_fields(kind);
        if kind == "appointment" {
            hidden_fields["starts_at"] = json!("2027-02-10T09:00:00Z");
        } else {
            hidden_fields["starts_on"] = json!("2027-02-10");
        }
        let hidden = seed_care_row(&mut conn, pid, kind, hidden_fields, &SrcRef::Id(hidden_src.clone())).await?;
        let control = privileged.call("list_records", page_args.clone()).await?.ok();
        assert_eq!(control["data"]["records"][0]["id"], json!(hidden.id));
        assert_eq!(control["data"]["records"][0]["fields"]["sensitivity"], json!([]));

        let page1 = mcp.call("list_records", page_args.clone()).await?.ok();
        assert_eq!(page1["data"], baseline["data"]);
        assert!(page1["next_cursor"].is_string());
        let mut excluded_by_to = page_args.clone();
        excluded_by_to["to"] = json!("2027-01-31");
        let january = mcp.call("list_records", excluded_by_to).await?.ok();
        assert_eq!(january["data"], baseline["data"]);
        let mut feb_args = page_args.clone();
        feb_args["from"] = json!("2027-02-01");
        let feb = mcp.call("list_records", feb_args).await?.ok();
        assert_eq!(feb["data"]["records"], json!([]));
        assert!(feb["next_cursor"].is_null());

        let mut next = page_args;
        next["cursor"] = page1["next_cursor"].clone();
        w.exec(&format!("delete from {kind} where id = '{}'", tied_ids[0]))
            .await?;
        let page2 = mcp.call("list_records", next).await?.ok();
        assert_eq!(page2["data"]["records"].as_array().map(Vec::len), Some(1));
        assert_eq!(page2["data"]["records"][0]["id"], json!(tied_ids[1]));
        assert!(page2["next_cursor"].is_null());

        let missing = Uuid::new_v4();
        for lifecycle in ["current", "history"] {
            let hidden_res = mcp
                .call_tool(
                    "list_records",
                    json!({
                        "profile": "alex", "kind": kind, "id": hidden.id, "lifecycle": lifecycle
                    }),
                )
                .await?;
            let missing_res = mcp
                .call_tool(
                    "list_records",
                    json!({
                        "profile": "alex", "kind": kind, "id": missing, "lifecycle": lifecycle
                    }),
                )
                .await?;
            assert_eq!(hidden_res.err(), missing_res.err());
            if lifecycle == "current" {
                ownhealth_core::lifecycle::retract(&mut conn, kind, hidden.id, "Synthetic retraction").await?;
            }
        }
        let audit: Vec<Vec<String>> = sqlx::query_scalar(
            "select resource_ids from audit_event where tool = 'list_records' and token_id = $1
             and resource_type = $2 and resource_ids is not null order by id",
        )
        .bind(token_id)
        .bind(kind)
        .fetch_all(&mut *conn)
        .await?;
        assert_eq!(
            audit,
            vec![
                vec![tied_ids[0].to_string()],
                vec![tied_ids[0].to_string()],
                vec![tied_ids[0].to_string()],
                Vec::new(),
                vec![tied_ids[1].to_string()],
            ]
        );

        for result in [&page1, &page2, &january, &feb] {
            assert_eq!(result["withheld"], baseline["withheld"], "{kind} hidden-source count");
        }
    }
    Ok(())
}

#[tokio::test]
async fn care_plan_cross_profile_probes_match_missing_records_links_and_sources() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let foreign_pid = w.pid("sam");
    let mut conn = w.conn().await?;
    for (kind, linked_kind, link, _) in CARE_LINKS {
        let foreign = seed_care_row(
            &mut conn,
            foreign_pid,
            kind,
            care_fields(kind),
            &SrcRef::New(manual(foreign_pid)),
        )
        .await?;
        let foreign_link = seed_link(&w, "sam", linked_kind, false).await?;
        let missing = Uuid::new_v4();
        // A complete add, so the schema passes and the probe reaches the link lookup.
        let with_link = |id: Uuid| {
            let mut fields = care_fields(kind);
            fields[link] = json!(id);
            care_add(kind, fields)
        };
        for (tool, foreign_args, missing_args) in [
            (
                "list_records",
                json!({"profile": "alex", "kind": kind, "id": foreign.id}),
                json!({"profile": "alex", "kind": kind, "id": missing}),
            ),
            (
                "propose_change",
                care_correct(kind, &json!({"id": foreign.id, "version": "bogus"}), care_fields(kind)),
                care_correct(kind, &json!({"id": missing, "version": "bogus"}), care_fields(kind)),
            ),
            ("propose_change", with_link(foreign_link), with_link(missing)),
            (
                "get_source",
                json!({"src_id": foreign.src_id}),
                json!({"src_id": ownhealth_core::ids::new_src_id()}),
            ),
        ] {
            let foreign_err = mcp.call_tool(tool, foreign_args).await?.err();
            let missing_err = mcp.call_tool(tool, missing_args).await?.err();
            assert_eq!(foreign_err["code"], "unknown", "{kind} {tool}");
            assert_eq!(foreign_err, missing_err, "{kind} {tool}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn care_plan_links_round_trip_as_token_bound_handles_in_private_identity_modes() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mut conn = w.conn().await?;
    for (kind, linked_kind, link, _) in CARE_LINKS {
        let linked = seed_link(&w, "alex", linked_kind, false).await?;
        let mut fields = care_fields(kind);
        fields[link] = json!(linked);
        seed_care_row(
            &mut conn,
            w.pid("alex"),
            kind,
            fields,
            &SrcRef::New(manual(w.pid("alex"))),
        )
        .await?;
        let mut earlier_handle = None;
        for mode in ["pseudonymous", "minimal"] {
            let mcp = w
                .connect(
                    &w.token(Tok {
                        identity_mode: mode,
                        ..Tok::default()
                    })
                    .await?,
                )
                .await?;
            let listed = mcp
                .call("list_records", json!({"profile": "me", "kind": kind}))
                .await?
                .ok();
            let row = &listed["data"]["records"][0];
            let handle = row["fields"][link].as_str().context("linked handle")?;
            assert!(handle.starts_with(&format!("record_{linked_kind}_")));
            assert!(!dumps(&listed).contains(&linked.to_string()));
            if let Some(earlier) = earlier_handle {
                let mut fields = care_fields(kind);
                fields[link] = json!(earlier);
                let err = mcp.call_tool("propose_change", care_add(kind, fields)).await?.err();
                assert_eq!(err["code"], "unknown");
            }
            let mut fields = care_fields(kind);
            fields[link] = json!(handle);
            let proposal = proposed_id(&mcp, care_add(kind, fields)).await?;
            let id = accept_candidate(&w, &owner, proposal).await?;
            let row = if kind == "appointment" {
                get_appointment(&mut conn, id).await?
            } else {
                get_supplement_plan(&mut conn, id).await?
            }
            .context("created care row")?;
            assert_eq!(row[link], json!(linked));
            earlier_handle = Some(handle.to_owned());
        }
    }
    Ok(())
}

#[tokio::test]
async fn supplement_plan_correction_retraction_and_history_use_distinct_versions() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mcp = w.connect(&w.tok().await?).await?;
    let kind = "supplement_plan";
    let added = proposed_id(&mcp, care_add(kind, care_fields(kind))).await?;
    let id = accept_candidate(&w, &owner, added).await?;
    let target = care_target(&mcp, kind, id).await?;
    let correction = proposed_id(&mcp, care_correct(kind, &target, json!({"decision": "taking"}))).await?;
    let competing = proposed_id(&mcp, care_correct(kind, &target, json!({"decision": "paused"}))).await?;
    let revised = accept_candidate(&w, &owner, correction).await?;
    let mut tx = w.db.pool.begin().await?;
    assert!(matches!(
        change::accept_queued(&mut tx, &w.rt, &owner, competing, None).await,
        Err(Fail::Tool(err)) if err.code == "stale_version"
    ));
    tx.rollback().await?;
    let revised_target = care_target(&mcp, kind, revised).await?;
    assert_ne!(target["version"], revised_target["version"]);
    let retract = proposed_id(
        &mcp,
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind, "op": "retract",
            "target": revised_target, "reason": "Synthetic retraction"
        }),
    )
    .await?;
    assert_eq!(accept_candidate(&w, &owner, retract).await?, revised);
    let current = mcp
        .call("list_records", json!({"profile": "alex", "kind": kind}))
        .await?
        .ok();
    assert_eq!(current["data"]["records"], json!([]));
    let history = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": kind, "lifecycle": "history"}),
        )
        .await?
        .ok();
    let rows = history["data"]["records"].as_array().context("plan history")?;
    assert_eq!(rows.len(), 2);
    for (row, (id, lifecycle, decision)) in rows
        .iter()
        .zip([(revised, "retracted", "taking"), (id, "superseded", "planned")])
    {
        assert_eq!(row["id"], json!(id));
        assert_eq!(row["lifecycle"], lifecycle);
        assert_eq!(row["fields"]["decision"], decision);
    }
    Ok(())
}

/// Copies a committed row of `table` as a new current row stamped a second ahead of the database's
/// clock: what a write stamped just before the clock stepped back leaves once it commits.
async fn copy_stamped_ahead(
    conn: &mut sqlx::PgConnection,
    table: &str,
    id: Uuid,
    patch: Value,
) -> anyhow::Result<Uuid> {
    let copy = Uuid::new_v4();
    let inserted = sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into {table} select * from jsonb_populate_record(null::{table}, \
           (select to_jsonb(t) || $2::jsonb \
                   || jsonb_build_object('id', $3::uuid, 'recorded_at', now() + interval '1 second') \
              from {table} t where t.id = $1))"
    )))
    .bind(id)
    .bind(patch)
    .bind(copy)
    .execute(&mut *conn)
    .await?;
    assert_eq!(inserted.rows_affected(), 1);
    let ahead: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select recorded_at > now() from {table} where id = $1"
    )))
    .bind(copy)
    .fetch_one(&mut *conn)
    .await?;
    assert!(ahead, "{table}: the copy must be stamped ahead of the clock");
    Ok(copy)
}

#[tokio::test]
async fn rows_stamped_ahead_of_the_database_clock_stay_in_the_current_view() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mcp = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    for (kind, _, _, _) in CARE_LINKS {
        let seed = seed_care_row(&mut conn, pid, kind, care_fields(kind), &SrcRef::New(manual(pid))).await?;
        let ahead = copy_stamped_ahead(&mut conn, kind, seed.id, json!({})).await?;
        let read = mcp
            .call("list_records", json!({"profile": "alex", "kind": kind, "id": ahead}))
            .await?;
        assert_eq!(read.ok()["data"]["records"][0]["id"], json!(ahead), "{kind}");
    }
    // a clinical kind reads through the same pinned cutoff
    let condition = add_record(
        &mut conn,
        &RecordIn::from_json("condition", json!({"profile_id": pid, "text": "Synthetic condition"}))?,
        &SrcRef::New(manual(pid)),
        RecordOptions::new("person"),
    )
    .await?;
    let ahead = copy_stamped_ahead(&mut conn, "condition", condition.id, json!({})).await?;
    let read = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "condition", "id": ahead}),
        )
        .await?;
    assert_eq!(read.ok()["data"]["records"][0]["id"], json!(ahead));
    Ok(())
}

#[tokio::test]
async fn pages_keep_rows_stamped_ahead_of_the_database_clock() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mcp = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    let seed = seed_care_row(
        &mut conn,
        pid,
        "appointment",
        care_fields("appointment"),
        &SrcRef::New(manual(pid)),
    )
    .await?;
    let mut expected = Vec::new();
    for starts_at in ["2027-03-10T09:00:00Z", "2027-04-10T09:00:00Z"] {
        let copy = copy_stamped_ahead(&mut conn, "appointment", seed.id, json!({"starts_at": starts_at})).await?;
        expected.push(json!(copy));
    }
    let page_args = json!({"profile": "alex", "kind": "appointment", "from": "2027-03-01", "limit": 1});
    let page = mcp.call("list_records", page_args.clone()).await?.ok();
    let mut seen: Vec<Value> = page["data"]["records"].as_array().context("records")?.clone();
    let mut cursor = page["next_cursor"].clone();
    assert!(cursor.is_string(), "two rows at limit 1 take two pages");
    while cursor.is_string() {
        let mut args = page_args.clone();
        args["cursor"] = cursor;
        let page = mcp.call("list_records", args).await?.ok();
        seen.extend(page["data"]["records"].as_array().context("records")?.iter().cloned());
        cursor = page["next_cursor"].clone();
    }
    let mut seen: Vec<Value> = seen.iter().map(|row| row["id"].clone()).collect();
    seen.sort_by_key(Value::to_string);
    expected.sort_by_key(Value::to_string);
    assert_eq!(seen, expected);
    Ok(())
}

#[tokio::test]
async fn the_first_page_day_uses_the_pinned_stamp_floor() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    w.exec(
        "insert into stamp_floor (backend, newest) values (pg_backend_pid(), '2099-02-03T04:05:06Z') \
         on conflict (backend) do update set newest = greatest(stamp_floor.newest, excluded.newest)",
    )
    .await?;
    let page = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "condition", "limit": 1}),
        )
        .await?
        .ok();
    assert_eq!(page["as_of"], "2099-02-03");
    Ok(())
}

/// Every table with a record stamp, and each stamp, the trigger that feeds the current view's
/// floor does not cover for inserts and for updates (migration 1840).
async fn stamps_missing_from_the_floor(conn: &mut sqlx::PgConnection) -> anyhow::Result<(i64, Vec<String>)> {
    Ok(sqlx::query_as::<_, (i64, Vec<String>)>(
        "with stamp as ( \
           select c.table_name::text as tab, c.column_name::text as col, e.event \
             from information_schema.columns c \
             join information_schema.tables t \
               on t.table_schema = c.table_schema and t.table_name = c.table_name \
            cross join (values ('INSERT'), ('UPDATE')) e(event) \
            where c.table_schema = current_schema() and t.table_type = 'BASE TABLE' \
              and c.column_name in ('recorded_at', 'superseded_at', 'linked_at')) \
         select count(*), coalesce(array_agg(s.tab || '.' || s.col || ' ' || s.event order by s.tab, s.col, s.event) \
                  filter (where not exists ( \
                    select 1 from information_schema.triggers g \
                     where g.event_object_schema = current_schema() and g.event_object_table = s.tab \
                       and g.event_manipulation = s.event and g.action_orientation = 'STATEMENT' \
                       and g.action_timing = 'AFTER' \
                       and g.action_statement like '%oh_note_stamp_floor(%' || quote_literal(s.col) || '%')), \
                  '{}') \
           from stamp s",
    )
    .fetch_one(conn)
    .await?)
}

#[tokio::test]
async fn every_record_stamp_feeds_the_current_view_floor() -> R {
    let w = world().await?;
    let mut conn = w.conn().await?;
    let (checked, missing) = stamps_missing_from_the_floor(&mut conn).await?;
    assert!(checked > 20, "the scan found only {checked} stamps");
    assert!(missing.is_empty(), "{missing:?}");

    // the scan reports a stamp whose trigger is gone
    sqlx::query("drop trigger appointment_stamp_floor_update on appointment")
        .execute(&mut *conn)
        .await?;
    let (_, missing) = stamps_missing_from_the_floor(&mut conn).await?;
    assert_eq!(
        missing,
        ["appointment.recorded_at UPDATE", "appointment.superseded_at UPDATE"]
    );
    Ok(())
}

/// A person corrects a record while an agent's change to the same record is accepted.
/// The change is stored, and the correction then hears that the record is no longer the current one. The
/// two never wait for each other, which ends one of them with a database error.
#[tokio::test]
async fn accepting_a_change_and_correcting_the_same_record_do_not_wait_for_each_other() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let src = SrcRef::New(manual(pid));
    let mut faults = Vec::new();
    for kind in ["appointment", "supplement_plan", "visit", "medication"] {
        let clinical = matches!(kind, "visit" | "medication");
        let table = CARE_LINKS
            .iter()
            .find(|(_, linked, ..)| *linked == kind)
            .map_or(kind, |(.., table)| *table);
        let id = if clinical {
            seed_link(&w, "alex", kind, false).await?
        } else {
            seed_care_row(&mut *w.conn().await?, pid, kind, care_fields(kind), &src)
                .await?
                .id
        };
        let patch = match kind {
            "visit" => json!({"reason_text": "Synthetic reason"}),
            "medication" => json!({"dose_text": "Synthetic dose"}),
            _ => unrelated_patch(kind),
        };
        let proposal = proposed_id(&mcp, care_correct(kind, &care_target(&mcp, kind, id).await?, patch)).await?;

        // both requests meet at the record, the accepted change first
        let mut busy = w.db.pool.begin().await?;
        let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *busy)
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "select 1 from {table} where id = $1 for update"
        )))
        .bind(id)
        .execute(&mut *busy)
        .await?;
        let mut tx = w.db.pool.begin().await?;
        let accepting: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await?;
        let mut accepted = Box::pin(async {
            let ids = change::accept_queued(&mut tx, &w.rt, &owner, proposal, None)
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            tx.commit().await?;
            anyhow::Ok(ids)
        });
        until_it_waits(&w, holder, accepted.as_mut(), kind).await?;
        let mut corrected = Box::pin(async {
            let mut tx = w.db.pool.begin().await?;
            if clinical {
                let mut fields = match kind {
                    "visit" => json!({"class": "AMB", "period_start": "2026-10-01T10:00:00Z"}),
                    _ => json!({"name": "Synthetic course by hand", "med_status": "active"}),
                };
                fields["profile_id"] = json!(pid);
                let record = RecordIn::from_json(kind, fields)?;
                supersede_record(&mut tx, id, &record, &src, "person", "Synthetic").await?;
            } else {
                supersede_fixture(&mut tx, kind, pid, id, care_fields(kind), &src).await?;
            }
            tx.commit().await?;
            anyhow::Ok(())
        });
        until_it_waits(&w, accepting, corrected.as_mut(), kind).await?;
        busy.rollback().await?;
        let (accepted, corrected) = tokio::join!(accepted, corrected);
        let told = corrected.as_ref().is_err_and(
            |e| matches!(e.downcast_ref(), Some(ownhealth_core::Error::Lifecycle(why)) if why.contains("superseded")),
        );
        if accepted.is_err() || !told {
            faults.push(format!("{kind}: accepted {accepted:?}, corrected {corrected:?}"));
        }
    }
    assert!(faults.is_empty(), "{faults:#?}");
    Ok(())
}
