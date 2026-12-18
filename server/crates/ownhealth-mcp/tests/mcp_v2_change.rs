mod common;

use anyhow::Context;
use common::*;
use ownhealth_core::access::Principal;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, get_record};
use ownhealth_mcp::tools::{Fail, change};
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn approved_procedure_changes_preserve_history_and_refuse_a_moved_version() -> R {
    let w = world().await?;
    let plaintext = w
        .token(Tok {
            identity_mode: "pseudonymous",
            ..Tok::default()
        })
        .await?;
    let mut conn = w.conn().await?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let record = RecordIn::from_json(
        "procedure",
        json!({"profile_id": w.pid("alex"), "text": "Original test procedure", "code": "TEST"}),
    )?;
    let src = SrcRef::New(SrcIn::manual(reviewer.user_id));
    let original = add_record(&mut conn, &record, &src, RecordOptions::new("person")).await?;
    let mcp = w.connect(&plaintext).await?;
    let target = procedure_target(&mcp).await?;
    assert_ne!(target["id"], json!(original.id));
    let detail = mcp
        .call(
            "list_records",
            json!({
                "profile": "alex", "kind": "procedure", "id": target["id"]
            }),
        )
        .await?
        .ok();
    assert_eq!(detail["data"]["records"][0]["version"], target["version"]);
    let mut correction = json!({
        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "procedure",
        "op": "correct", "target": target, "reason": "Synthetic correction",
        "fields": {"text": "Corrected test procedure", "code": null}
    });
    let first = proposed_id(&mcp, correction.clone()).await?;
    correction["request_id"] = json!(Uuid::new_v4());
    let competing = proposed_id(&mcp, correction).await?;
    let current = get_record(&mut conn, "procedure", original.id)
        .await?
        .context("current row")?;
    assert_eq!(current["status"], "current");
    assert_eq!(current["code"], "TEST");

    let mut tx = w.db.pool.begin().await?;
    let result = change::accept_queued(&mut tx, &w.rt, &reviewer, first, None)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    tx.commit().await?;
    assert_eq!(result.len(), 1);
    let corrected = get_record(&mut conn, "procedure", result[0])
        .await?
        .context("corrected row")?;
    assert_eq!(corrected["status"], "current");
    assert_eq!(corrected["supersedes"], json!(original.id));
    assert!(corrected["code"].is_null());
    let earlier = get_record(&mut conn, "procedure", original.id)
        .await?
        .context("earlier row")?;
    assert_eq!(earlier["status"], "superseded");
    assert_eq!(earlier["src_id"], original.src_id);

    let mut tx = w.db.pool.begin().await?;
    let error = change::accept_queued(&mut tx, &w.rt, &reviewer, competing, None)
        .await
        .expect_err("another correction already changed the target");
    assert!(matches!(error, Fail::Tool(error) if error.code == "stale_version"));
    tx.rollback().await?;

    let corrected_target = procedure_target(&mcp).await?;
    assert_ne!(target["version"], corrected_target["version"]);
    let retract = proposed_id(
        &mcp,
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "procedure",
            "op": "retract", "target": corrected_target, "reason": "Synthetic retraction"
        }),
    )
    .await?;
    let mut tx = w.db.pool.begin().await?;
    change::accept_queued(&mut tx, &w.rt, &reviewer, retract, None)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    tx.commit().await?;
    let history = get_record(&mut conn, "procedure", result[0])
        .await?
        .context("retracted row")?;
    assert_eq!(history["status"], "retracted");
    assert_eq!(history["src_id"], corrected["src_id"]);
    let retraction_src: String = sqlx::query_scalar("select id from src where import_ref = $1")
        .bind(format!("proposal#{retract}"))
        .fetch_one(&mut *conn)
        .await?;
    assert!(!retraction_src.is_empty());
    Ok(())
}

#[tokio::test]
async fn source_hidden_procedure_targets_match_missing_targets() -> R {
    let w = world().await?;
    let profile = w.pid("alex");
    let mut conn = w.conn().await?;
    let procedure = add_record(
        &mut conn,
        &RecordIn::from_json(
            "procedure",
            json!({"profile_id": profile, "text": "Synthetic procedure"}),
        )?,
        &SrcRef::New(manual(profile)),
        RecordOptions::new("person"),
    )
    .await?;
    let limited = w
        .connect(
            &w.tok_scopes(ownhealth_core::access::scope_set(["read:records", "write:propose"]))
                .await?,
        )
        .await?;
    let mut args = json!({
        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "procedure",
        "op": "correct", "target": {"id": procedure.id, "version": "bogus"},
        "reason": "Synthetic correction", "fields": {"text": "Synthetic update"}
    });
    assert_eq!(
        limited.call_tool("propose_change", args.clone()).await?.err()["code"],
        "stale_version"
    );
    add_record(
        &mut conn,
        &RecordIn::from_json(
            "condition",
            json!({
                "profile_id": profile, "text": "Synthetic condition", "sensitivity": ["mental_health"]
            }),
        )?,
        &SrcRef::Id(procedure.src_id),
        RecordOptions::new("person"),
    )
    .await?;
    let hidden = limited
        .call_tool(
            "list_records",
            json!({"profile": "alex", "kind": "procedure", "id": procedure.id}),
        )
        .await?;
    assert_eq!(hidden.err()["code"], "unknown");

    for op in ["correct", "retract"] {
        args["op"] = json!(op);
        if op == "retract" {
            args.as_object_mut()
                .context("proposal arguments")?
                .shift_remove("fields");
        }
        args["request_id"] = json!(Uuid::new_v4());
        args["target"]["id"] = json!(procedure.id);
        let hidden = limited.call_tool("propose_change", args.clone()).await?.err();
        args["request_id"] = json!(Uuid::new_v4());
        args["target"]["id"] = json!(Uuid::new_v4());
        let missing = limited.call_tool("propose_change", args.clone()).await?.err();
        assert_eq!(missing["code"], "unknown");
        assert_eq!(hidden, missing, "{op}");
    }
    Ok(())
}

async fn procedure_target(mcp: &Client) -> anyhow::Result<serde_json::Value> {
    let answer = mcp
        .call("list_records", json!({"profile": "alex", "kind": "procedure"}))
        .await?
        .ok();
    let rows = answer["data"]["records"].as_array().context("procedure records")?;
    assert_eq!(rows.len(), 1);
    Ok(json!({"id": rows[0]["id"], "version": rows[0]["version"]}))
}

async fn proposed_id(mcp: &Client, args: serde_json::Value) -> anyhow::Result<Uuid> {
    let ans = mcp.call("propose_change", args).await?.ok();
    let id = ans["data"]["proposal_id"].as_str().context("proposal id")?;
    Ok(id.parse()?)
}

#[test]
fn advertised_change_schema_matches_operation_validation() -> R {
    use ownhealth_core::review::ChangeDraft;

    let schema = (change::SPEC.input_schema)();
    let validator = jsonschema::validator_for(&schema)?;
    let target = json!({"id": "record_procedure_synthetic", "version": "version_procedure_synthetic"});
    let fields = [None, Some(json!({})), Some(json!({"text": "Synthetic change"}))];
    let reasons = [
        None,
        Some(""),
        Some(" \t\u{0085}\u{2003}"),
        Some("\u{feff}"),
        Some("Synthetic reason"),
    ];
    for op in ["add", "correct", "retract"] {
        for target in [None, Some(&target)] {
            for patch in &fields {
                for reason in reasons {
                    let mut input = json!({
                        "profile": "alex", "request_id": Uuid::new_v4(),
                        "record_kind": "procedure", "op": op
                    });
                    if let Some(target) = target {
                        input["target"] = target.clone();
                    }
                    if let Some(patch) = patch {
                        input["fields"] = patch.clone();
                    }
                    if let Some(reason) = reason {
                        input["reason"] = json!(reason);
                    }
                    let mut draft_input = input.clone();
                    if let Some(draft_input) = draft_input.as_object_mut() {
                        draft_input.shift_remove("profile");
                        draft_input.shift_remove("request_id");
                    }
                    let draft: ChangeDraft = serde_json::from_value(draft_input)?;
                    assert_eq!(validator.is_valid(&input), draft.validate_shape(), "{input}");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn care_plan_adds_require_their_core_fields_but_corrections_stay_partial() -> R {
    let validator = jsonschema::validator_for(&(change::SPEC.input_schema)())?;
    let target = json!({"id": "record_appointment_synthetic", "version": "version_appointment_synthetic"});
    for (kind, op, fields, valid) in [
        ("appointment", "add", json!({"status": "planned"}), false),
        ("appointment", "add", json!({"title": "Synthetic check-up"}), false),
        (
            "appointment",
            "add",
            json!({"starts_at": "2027-01-10T09:00:00Z"}),
            false,
        ),
        (
            "appointment",
            "add",
            json!({"title": "Synthetic check-up", "starts_at": "2027-01-10T09:00:00Z"}),
            true,
        ),
        ("appointment", "correct", json!({"status": "completed"}), true),
        ("supplement_plan", "add", json!({"dose_text": "200 mg"}), false),
        ("supplement_plan", "add", json!({"name": "Synthetic magnesium"}), false),
        ("supplement_plan", "add", json!({"decision": "planned"}), false),
        (
            "supplement_plan",
            "add",
            json!({"name": "Synthetic magnesium", "decision": "planned"}),
            true,
        ),
        ("supplement_plan", "correct", json!({"dose_text": "400 mg"}), true),
    ] {
        let mut input = json!({
            "profile": "alex", "request_id": Uuid::new_v4(),
            "record_kind": kind, "op": op, "fields": fields
        });
        if op == "correct" {
            input["target"] = target.clone();
            input["reason"] = json!("Synthetic reason");
        }
        if op == "add" {
            use ownhealth_core::care_plans::{AppointmentIn, SupplementPlanIn};

            let mut model = input["fields"].clone();
            model["profile_id"] = json!(Uuid::nil());
            let core_valid = if kind == "appointment" {
                serde_json::from_value::<AppointmentIn>(model).is_ok()
            } else {
                serde_json::from_value::<SupplementPlanIn>(model).is_ok()
            };
            assert_eq!(validator.is_valid(&input), core_valid, "{input}");
        }
        assert_eq!(validator.is_valid(&input), valid, "{input}");
    }
    Ok(())
}

#[test]
fn cycle_entry_add_requires_a_non_empty_field_while_corrections_stay_partial() -> R {
    let validator = jsonschema::validator_for(&(change::SPEC.input_schema)())?;
    let target = json!({"id": "record_cycle_entry_synthetic", "version": "version_cycle_entry_synthetic"});
    for (op, fields, valid) in [
        ("add", json!({"date": "2026-08-01"}), false),
        (
            "add",
            json!({"date": "2026-08-01", "flow": null, "pain": null, "symptoms": [], "note": "   "}),
            false,
        ),
        ("add", json!({"date": "2026-08-01", "flow": "light"}), true),
        ("add", json!({"date": "2026-08-01", "pain": 0}), true),
        ("add", json!({"date": "2026-08-01", "symptoms": ["cramps"]}), true),
        ("add", json!({"date": "2026-08-01", "note": "mild"}), true),
        ("correct", json!({"date": "2026-08-02"}), true),
        ("correct", json!({"flow": null}), true),
    ] {
        let mut input = json!({
            "profile": "alex",
            "request_id": Uuid::new_v4(),
            "record_kind": "cycle_entry",
            "op": op,
            "fields": fields,
        });
        if op == "correct" {
            input["target"] = target.clone();
            input["reason"] = json!("Synthetic reason");
        }
        assert_eq!(validator.is_valid(&input), valid, "{input}");
    }
    Ok(())
}

#[tokio::test]
async fn proposal_drafts_with_nul_return_bad_input_before_storage() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    for (reason, patch) in [
        ("Synthetic\0reason", json!({"text": "Synthetic procedure"})),
        ("Synthetic reason", json!({"text": "Synthetic\0procedure"})),
        (
            "Synthetic reason",
            json!({"text": "Synthetic procedure", "code": "SYN\0CODE"}),
        ),
    ] {
        let result = mcp
            .call_tool(
                "propose_change",
                json!({
                    "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "procedure",
                    "op": "add", "reason": reason, "fields": patch
                }),
            )
            .await?;
        assert_eq!(result.err()["code"], "bad_input");
    }
    let count: i64 = sqlx::query_scalar("select count(*) from review_item where kind = 'mcp_change'")
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

/// An agent's proposal whose end is before its start is refused before it reaches the review queue,
/// for every record kind with a range, and the error names the two fields so the agent can fix the
/// one that is wrong.
#[tokio::test]
async fn proposals_with_an_end_before_the_start_name_both_fields() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    for (kind, fields, end, start) in [
        (
            "condition",
            json!({"text": "Synthetic asthma", "onset": "2020-02-01", "abatement": "2019-01-01"}),
            "abatement",
            "onset",
        ),
        (
            "medication",
            json!({"name": "Synthetic levothyroxine", "started": "2020-03-01", "stopped": "2020-01-01"}),
            "stopped",
            "started",
        ),
        (
            "appointment",
            json!({"title": "Synthetic check-up", "starts_at": "2027-01-10T09:00:00Z", "ends_at": "2027-01-10T08:00:00Z"}),
            "ends_at",
            "starts_at",
        ),
        (
            "supplement_plan",
            json!({"name": "Synthetic magnesium", "decision": "planned", "starts_on": "2027-01-10", "ends_on": "2027-01-01"}),
            "ends_on",
            "starts_on",
        ),
    ] {
        let result = mcp
            .call_tool(
                "propose_change",
                json!({
                    "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind,
                    "op": "add", "reason": "Synthetic reason", "fields": fields
                }),
            )
            .await?;
        let e = result.err();
        assert_eq!(e["code"], "bad_input", "{kind}: {e}");
        assert_eq!(e["field"], end, "{kind}: {e}");
        assert_eq!(e["start_field"], start, "{kind}: {e}");
        assert!(e["fix"].as_str().unwrap_or_default().contains(start), "{kind}: {e}");
    }
    let count: i64 = sqlx::query_scalar("select count(*) from review_item where kind = 'mcp_change'")
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

/// A correction that changes one date can reverse the stored range: an end moved before the stored
/// start, or a start moved after the stored end. Both are refused the same way, naming both fields,
/// and nothing reaches the review queue.
#[tokio::test]
async fn a_correction_of_one_date_that_reverses_the_range_names_both_fields() -> R {
    let w = world().await?;
    let mut conn = w.conn().await?;
    let src = SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    for (kind, stored) in [
        (
            "condition",
            json!({"profile_id": w.pid("alex"), "text": "Synthetic range condition", "clinical_status": "resolved", "onset": "2020-02-01"}),
        ),
        (
            "medication",
            json!({"profile_id": w.pid("alex"), "name": "Synthetic range medicine", "med_status": "stopped",
                   "started": "2020-01-01", "stopped": "2020-03-01"}),
        ),
    ] {
        add_record(
            &mut conn,
            &RecordIn::from_json(kind, stored)?,
            &src,
            RecordOptions::new("person"),
        )
        .await?;
    }
    let mcp = w.connect(&w.tok().await?).await?;
    for (kind, name, fields, end, start) in [
        (
            "condition",
            "Synthetic range condition",
            json!({"abatement": "2019-01-01"}),
            "abatement",
            "onset",
        ),
        (
            "medication",
            "Synthetic range medicine",
            json!({"started": "2020-04-01"}),
            "stopped",
            "started",
        ),
    ] {
        let answer = mcp
            .call("list_records", json!({"profile": "alex", "kind": kind}))
            .await?
            .ok();
        let row = answer["data"]["records"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| dumps(r).contains(name)))
            .with_context(|| format!("{kind}: {answer}"))?;
        let result = mcp
            .call_tool(
                "propose_change",
                json!({
                    "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind, "op": "correct",
                    "target": {"id": row["id"], "version": row["version"]}, "reason": "Synthetic reason", "fields": fields
                }),
            )
            .await?;
        let e = result.err();
        assert_eq!(e["code"], "bad_input", "{kind}: {e}");
        assert_eq!(e["field"], end, "{kind}: {e}");
        assert_eq!(e["start_field"], start, "{kind}: {e}");
    }
    let count: i64 = sqlx::query_scalar("select count(*) from review_item where kind = 'mcp_change'")
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}
