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
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        RecordOptions::new("person"),
    )
    .await?
    .id)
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

fn care_add(kind: &str, fields: serde_json::Value) -> serde_json::Value {
    json!({
        "profile": "alex", "request_id": Uuid::new_v4(),
        "record_kind": kind, "op": "add", "fields": fields
    })
}

fn care_correct(kind: &str, target: &serde_json::Value, fields: serde_json::Value) -> serde_json::Value {
    json!({
        "profile": "alex", "request_id": Uuid::new_v4(),
        "record_kind": kind, "op": "correct", "target": target,
        "reason": "Synthetic correction", "fields": fields
    })
}

#[tokio::test]
async fn sensitive_care_links_hide_proposals_and_prevent_review_acceptance() -> R {
    use ownhealth_core::access::{effective_permission, set_grant};
    use ownhealth_core::review::lock_mcp_change;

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
            let item = lock_mcp_change(&mut tx, proposal).await?;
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

async fn submit_audit(conn: &mut sqlx::PgConnection, token_id: Uuid) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select to_jsonb(a) - array['id', 'ts', 'resource_ids']
         from audit_event a where token_id = $1 and action = 'mcp_change_submit' order by id",
    )
    .bind(token_id)
    .fetch_all(conn)
    .await?)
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

#[tokio::test]
async fn correcting_hidden_care_links_is_indistinguishable_from_a_missing_link() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    let src = SrcRef::New(manual(pid));
    let mut mismatches = Vec::new();
    let day = ownhealth_mcp::limits::today(&mut conn).await?;

    for (kind, linked_kind, link, _) in CARE_LINKS {
        let hidden = seed_link(&w, "alex", linked_kind, true).await?;
        let ordinary = seed_link(&w, "alex", linked_kind, false).await?;
        let mut linked_fields = care_fields(kind);
        linked_fields[link] = json!(hidden);
        let unlinked = seed_care_row(&mut conn, pid, kind, care_fields(kind), &src).await?.id;
        let linked = seed_care_row(&mut conn, pid, kind, linked_fields, &src).await?.id;

        for mode in ["full", "pseudonymous", "minimal"] {
            let plaintext = w
                .token(Tok {
                    identity_mode: mode,
                    scopes: scope_set(["read:records", "write:propose"]),
                    ..Tok::default()
                })
                .await?;
            let token_id = w.token_id(&plaintext).await?;
            let principal = ownhealth_core::access::live_mcp_principal(&mut conn, token_id)
                .await?
                .context("active token")?;
            let handle =
                |kind, id| ownhealth_mcp::v2_contract::record_handle(&w.rt.settings.secret_key, &principal, kind, id);
            let mcp = w.connect(&plaintext).await?;
            let mut targets = Vec::new();
            let mut fields = Vec::new();
            for id in [unlinked, linked] {
                let listed = mcp
                    .call(
                        "list_records",
                        json!({"profile": "alex", "kind": kind, "id": handle(kind, id)}),
                    )
                    .await?
                    .ok();
                let row = &listed["data"]["records"][0];
                assert!(row["fields"].get(link).is_none());
                fields.push(row["fields"].clone());
                targets.push(json!({"id": row["id"], "version": row["version"]}));
            }
            assert_eq!(fields[0], fields[1]);
            for (op, patch) in [
                ("clear", json!({link: null})),
                ("replace", json!({link: handle(linked_kind, ordinary)})),
                ("unrelated correction", unrelated_patch(kind)),
                ("retract", Value::Null),
            ] {
                for stale in [false, true] {
                    let mut results = Vec::new();
                    for target in &targets {
                        let mut target = target.clone();
                        if stale {
                            target["version"] = json!("bogus-version");
                        }
                        let mut args = care_correct(kind, &target, patch.clone());
                        if op == "retract" {
                            args["op"] = json!("retract");
                            args.as_object_mut()
                                .context("proposal arguments")?
                                .shift_remove("fields");
                        }
                        let before = ownhealth_mcp::limits::usage(&mut conn, token_id, day).await?;
                        let before_audit = submit_audit(&mut conn, token_id).await?.len();
                        let reply = mcp.call_tool("propose_change", args).await?;
                        let after = ownhealth_mcp::limits::usage(&mut conn, token_id, day).await?;
                        let audit = submit_audit(&mut conn, token_id).await?.split_off(before_audit);
                        if let Some(id) = reply.sc["data"]["proposal_id"].as_str() {
                            let submitted: bool = sqlx::query_scalar(
                                "select exists (select 1 from audit_event where token_id = $1
                                 and action = 'mcp_change_submit' and resource_ids = array[$2]::text[])",
                            )
                            .bind(token_id)
                            .bind(id)
                            .fetch_one(&mut *conn)
                            .await?;
                            assert!(submitted);
                        }
                        let outcome = if reply.is_error {
                            &reply.sc["code"]
                        } else {
                            &reply.sc["data"]["status"]
                        };
                        results.push((
                            outcome.clone(),
                            normalize_change_reply(&reply),
                            after.proposals - before.proposals,
                            audit,
                        ));
                    }
                    let expected = if stale { "stale_version" } else { "queued_for_review" };
                    let submits = i64::from(!stale);
                    if results[0] != results[1]
                        || results[0].0 != expected
                        || results[0].2 != submits
                        || results[0].3.len() as i64 != submits
                    {
                        let describe = |(outcome, _, count, audit): &(Value, String, i64, Vec<Value>)| {
                            format!("{outcome}, quota +{count}, {} submit audits", audit.len())
                        };
                        mismatches.push(format!(
                            "{kind} {mode} {op} stale={stale}: unlinked [{}], hidden link [{}]",
                            describe(&results[0]),
                            describe(&results[1]),
                        ));
                    }
                }
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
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

        // The next page uses its original as_of. Only the linked fixture moves past that cutoff.
        w.exec(&format!(
            "alter table {table} disable trigger user;
             update {table} set recorded_at = clock_timestamp() where id = '{linked}';
             alter table {table} enable trigger user;"
        ))
        .await?;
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
    use ownhealth_core::review::lock_mcp_change;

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

        let before_protection = proposed_id(&limited, care_add(kind, fields.clone())).await?;
        protect_source(&mut conn, pid, &SrcRef::Id(linked.src_id)).await?;
        let limited_row = limited.call("list_records", args.clone()).await?.ok();
        if limited_row["data"]["records"][0]["fields"].get(link).is_some() {
            failures.push(format!("{kind}: source-hidden handle returned"));
        }
        let privileged = owner_mcp.call("list_records", args).await?.ok();
        assert_eq!(privileged["data"]["records"][0]["fields"][link], json!(linked.id));

        let reply = limited
            .call_tool("propose_change", care_add(kind, fields.clone()))
            .await?;
        let mut missing = care_fields(kind);
        missing[link] = json!(Uuid::new_v4());
        let missing = limited
            .call_tool("propose_change", care_add(kind, missing))
            .await?
            .err();
        assert_eq!(missing["code"], "unknown");
        if !reply.is_error || reply.sc != missing {
            failures.push(format!("{kind}: source-hidden handle could be proposed"));
        }

        let privileged_add = proposed_id(&owner_mcp, care_add(kind, fields)).await?;
        let target = care_target(&limited, kind, row.id).await?;
        let inherited = proposed_id(&limited, care_correct(kind, &target, unrelated_patch(kind))).await?;
        for (operation, proposal) in [("add", privileged_add), ("inherited correction", inherited)] {
            let mut tx = w.db.pool.begin().await?;
            let item = lock_mcp_change(&mut tx, proposal).await?;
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
        let mut tx = w.db.pool.begin().await?;
        if !matches!(
            change::accept_queued(&mut tx, &w.rt, &owner, before_protection, None).await,
            Err(Fail::Tool(err)) if err.code == "unknown"
        ) {
            failures.push(format!("{kind}: apply did not recheck the proposed link source"));
        }
        tx.rollback().await?;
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
            (
                "propose_change",
                care_add(kind, json!({link: foreign_link})),
                care_add(kind, json!({link: missing})),
            ),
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
                .call("list_records", json!({"profile": "alex", "kind": kind}))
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
