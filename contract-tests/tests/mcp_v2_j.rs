//! Lane J's MCP v2 contract tests: appointments and supplement plans through both HTTP protocol
//! versions (`list_records`, `propose_change`, review acceptance, goldens, and disclosure gates).

use anyhow::Context;
use ownhealth_contract_tests::shape::assert_shape;
use ownhealth_contract_tests::{Client, Mcp, assert_envelope};
use serde_json::json;

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn v2_appointments_propose_review_list_correct_and_retract() -> anyhow::Result<()> {
    let c = Client::new()?;
    let slug = c.new_relative().await?;
    let (_, plain) = c
        .token(json!({
            "profiles": [&slug],
            "scopes": ["read:records", "write:propose"],
            "lang": "en",
            "identity_mode": "full"
        }))
        .await?;
    let legacy = Mcp::new(&plain)?;
    let modern = Mcp::new(&plain)?.modern();

    let add_args = json!({
        "profile": slug,
        "request_id": "5230c929-b5f2-4ebb-8c81-b62204d11561",
        "record_kind": "appointment",
        "op": "add",
        "fields": {
            "title": "Review with Dr. Rivera",
            "starts_at": "2027-02-12T10:30:00+01:00",
            "ends_at": "2027-02-12T11:00:00+01:00",
            "provider": "Rivera Clinic",
            "location": "Suite 201",
            "prep": "Bring the synthetic lab report."
        }
    });
    let (one, two) = tokio::try_join!(
        legacy.ok("propose_change", add_args.clone()),
        modern.ok("propose_change", add_args.clone())
    )?;
    assert_envelope(&one)?;
    assert_shape("mcp_v2_change_appointment_queued", &one)?;
    assert_eq!(one["data"], two["data"]);
    assert_eq!(one["data"]["status"], "queued_for_review");
    assert_eq!(one["data"]["record_kind"], "appointment");
    let proposal_id = one["data"]["proposal_id"].as_str().context("proposal_id")?;

    // Not visible before review acceptance
    let empty = modern
        .ok(
            "list_records",
            json!({"profile": slug, "kind": "appointment"}),
        )
        .await?;
    assert_eq!(empty["data"]["records"], json!([]));

    // Accept proposal (idempotent)
    let approve = format!("/api/review/{proposal_id}/accept");
    let accepted = c.post(&approve, &json!({})).await?.expect(200)?;
    let repeated = c.post(&approve, &json!({})).await?.expect(200)?;
    assert_eq!(accepted.json, repeated.json);

    // Add a second appointment via REST to exercise keyset pagination
    c.post(
        &format!("/api/profiles/{slug}/appointments"),
        &json!({
            "title": "Follow-up blood draw",
            "starts_at": "2027-02-20T08:00:00+01:00",
            "appointment_status": "planned"
        }),
    )
    .await?
    .expect(201)?;

    // Read through both protocol versions and verify shape golden + get_source
    let mut first_target = None;
    for mcp in [&legacy, &modern] {
        let reply = mcp
            .call(
                "list_records",
                json!({"profile": slug, "kind": "appointment"}),
            )
            .await?;
        assert!(!reply.is_error, "{}", reply.sc);
        assert_envelope(&reply.sc)?;
        assert_shape("mcp_v2_records_appointment", &reply.sc)?;
        let rows = reply.sc["data"]["records"].as_array().context("records")?;
        assert_eq!(rows.len(), 2);
        // Newest starts_at first
        assert_eq!(rows[0]["fields"]["title"]["text"], "Follow-up blood draw");
        assert_eq!(rows[1]["fields"]["title"]["text"], "Review with Dr. Rivera");
        assert_eq!(rows[1]["fields"]["status"], "planned");
        let src = rows[1]["src"].as_str().context("src")?;
        let resolved = mcp.ok("get_source", json!({"src_id": src})).await?;
        assert_eq!(resolved["data"]["fact"]["table"], "appointment");
        first_target = Some(json!({"id": rows[1]["id"], "version": rows[1]["version"]}));
    }

    // Keyset pagination & cross-token cursor rejection
    let page1 = modern
        .ok(
            "list_records",
            json!({"profile": slug, "kind": "appointment", "limit": 1}),
        )
        .await?;
    assert_eq!(page1["data"]["records"].as_array().map(Vec::len), Some(1));
    let cursor = page1["next_cursor"].as_str().context("next_cursor")?;
    let page2 = modern
        .ok(
            "list_records",
            json!({"profile": slug, "kind": "appointment", "limit": 1, "cursor": cursor}),
        )
        .await?;
    assert_eq!(page2["data"]["records"].as_array().map(Vec::len), Some(1));
    assert!(page2["next_cursor"].is_null());
    assert_ne!(
        page1["data"]["records"][0]["id"],
        page2["data"]["records"][0]["id"]
    );
    let other = c.mcp(&["read:records"], &[&slug]).await?.modern();
    assert_eq!(
        other
            .call(
                "list_records",
                json!({"profile": slug, "kind": "appointment", "limit": 1, "cursor": cursor})
            )
            .await?
            .code(),
        Some("bad_input")
    );

    // Date range filter
    let ranged = modern
        .ok(
            "list_records",
            json!({"profile": slug, "kind": "appointment", "from": "2027-02-12", "to": "2027-02-12"}),
        )
        .await?;
    assert_eq!(ranged["data"]["records"].as_array().map(Vec::len), Some(1));

    // Idempotency conflict on reused request_id with changed payload
    let mut changed = add_args;
    changed["fields"]["title"] = json!("Different synthetic title");
    assert_eq!(
        modern.call("propose_change", changed).await?.code(),
        Some("idempotency_conflict")
    );

    // Correct -> accept -> history check -> retract -> accept
    let target = first_target.context("target")?;
    let stale = modern
        .call(
            "propose_change",
            json!({
                "profile": slug,
                "request_id": "5230c929-b5f2-4ebb-8c81-b62204d11562",
                "record_kind": "appointment",
                "op": "correct",
                "target": {"id": target["id"], "version": "wrong-version"},
                "reason": "Stale test",
                "fields": {"status": "completed"}
            }),
        )
        .await?;
    assert_eq!(stale.code(), Some("stale_version"));

    let corr = modern
        .ok(
            "propose_change",
            json!({
                "profile": slug,
                "request_id": "5230c929-b5f2-4ebb-8c81-b62204d11563",
                "record_kind": "appointment",
                "op": "correct",
                "target": target,
                "reason": "Visit completed",
                "fields": {"status": "completed"}
            }),
        )
        .await?;
    let corr_id = corr["data"]["proposal_id"].as_str().context("corr id")?;
    c.post(&format!("/api/review/{corr_id}/accept"), &json!({}))
        .await?
        .expect(200)?;

    let history = modern
        .ok(
            "list_records",
            json!({"profile": slug, "kind": "appointment", "lifecycle": "history"}),
        )
        .await?;
    assert_eq!(history["data"]["records"].as_array().map(Vec::len), Some(1));
    assert_eq!(history["data"]["records"][0]["lifecycle"], "superseded");

    let cur = modern
        .ok(
            "list_records",
            json!({"profile": slug, "kind": "appointment", "from": "2027-02-12", "to": "2027-02-12"}),
        )
        .await?;
    let cur_row = &cur["data"]["records"][0];
    assert_eq!(cur_row["fields"]["status"], "completed");

    let retract = modern
        .ok(
            "propose_change",
            json!({
                "profile": slug,
                "request_id": "5230c929-b5f2-4ebb-8c81-b62204d11564",
                "record_kind": "appointment",
                "op": "retract",
                "target": {"id": cur_row["id"], "version": cur_row["version"]},
                "reason": "Cancelled duplicate"
            }),
        )
        .await?;
    let retract_id = retract["data"]["proposal_id"]
        .as_str()
        .context("retract id")?;
    c.post(&format!("/api/review/{retract_id}/accept"), &json!({}))
        .await?
        .expect(200)?;

    let after_retract = modern
        .ok(
            "list_records",
            json!({"profile": slug, "kind": "appointment", "from": "2027-02-12", "to": "2027-02-12"}),
        )
        .await?;
    assert_eq!(after_retract["data"]["records"], json!([]));
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn v2_supplement_plans_always_queue_and_never_mutate_medications() -> anyhow::Result<()> {
    let c = Client::new()?;
    let slug = c.new_relative().await?;
    let meds_before = c
        .get(&format!("/api/profiles/{slug}/records/medication"))
        .await?
        .expect(200)?
        .json;

    let (_, plain) = c
        .token(json!({
            "profiles": [&slug],
            "scopes": ["read:records", "write:propose"],
            "lang": "en",
            "identity_mode": "full"
        }))
        .await?;
    let legacy = Mcp::new(&plain)?;
    let modern = Mcp::new(&plain)?.modern();

    let add_args = json!({
        "profile": slug,
        "request_id": "5230c929-b5f2-4ebb-8c81-b62204d11571",
        "record_kind": "supplement_plan",
        "op": "add",
        "fields": {
            "name": "Synthetic Vitamin D3",
            "decision": "planned",
            "dose_text": "2000 IU",
            "schedule_text": "Morning with breakfast",
            "reason_text": "Winter maintenance",
            "starts_on": "2027-01-10"
        }
    });
    let queued = modern.ok("propose_change", add_args).await?;
    assert_envelope(&queued)?;
    assert_shape("mcp_v2_change_supplement_plan_queued", &queued)?;
    assert_eq!(queued["data"]["status"], "queued_for_review");
    assert_eq!(queued["data"]["record_kind"], "supplement_plan");
    let proposal_id = queued["data"]["proposal_id"]
        .as_str()
        .context("proposal_id")?;

    c.post(&format!("/api/review/{proposal_id}/accept"), &json!({}))
        .await?
        .expect(200)?;

    for mcp in [&legacy, &modern] {
        let reply = mcp
            .call(
                "list_records",
                json!({"profile": slug, "kind": "supplement_plan"}),
            )
            .await?;
        assert!(!reply.is_error, "{}", reply.sc);
        assert_envelope(&reply.sc)?;
        assert_shape("mcp_v2_records_supplement_plan", &reply.sc)?;
        let rows = reply.sc["data"]["records"].as_array().context("records")?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["fields"]["name"]["text"], "Synthetic Vitamin D3");
        assert_eq!(rows[0]["fields"]["decision"], "planned");
        let src = rows[0]["src"].as_str().context("src")?;
        let resolved = mcp.ok("get_source", json!({"src_id": src})).await?;
        assert_eq!(resolved["data"]["fact"]["table"], "supplement_plan");
    }

    // Medication list must remain untouched
    let meds_after = c
        .get(&format!("/api/profiles/{slug}/records/medication"))
        .await?
        .expect(200)?
        .json;
    assert_eq!(meds_before, meds_after);
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn v2_care_plans_enforce_scope_and_sensitivity_disclosure() -> anyhow::Result<()> {
    let c = Client::new()?;
    let slug = c.new_relative().await?;

    let sens_appt = c
        .post(
            &format!("/api/profiles/{slug}/appointments"),
            &json!({
                "title": "Sensitive consult",
                "starts_at": "2027-03-01T09:00:00Z",
                "sensitivity": ["mental_health"]
            }),
        )
        .await?
        .expect(201)?;
    let sens_plan = c
        .post(
            &format!("/api/profiles/{slug}/supplement-plans"),
            &json!({
                "name": "Sensitive supplement plan",
                "decision": "taking",
                "sensitivity": ["mental_health"]
            }),
        )
        .await?
        .expect(201)?;

    // Token without read:records gets scope_missing
    let narrow = c
        .mcp(&["read:summary", "write:propose"], &[&slug])
        .await?
        .modern();
    for kind in ["appointment", "supplement_plan"] {
        assert_eq!(
            narrow
                .call("list_records", json!({"profile": slug, "kind": kind}))
                .await?
                .code(),
            Some("scope_missing")
        );
    }

    // Token with read:records but WITHOUT read:sensitive
    let (_, no_sens_plain) = c
        .token(json!({
            "profiles": [&slug],
            "scopes": ["read:records", "write:propose"],
            "lang": "en",
            "identity_mode": "full"
        }))
        .await?;
    let no_sens = Mcp::new(&no_sens_plain)?.modern();
    let missing_id = "00000000-0000-4000-8000-000000000099";

    for (kind, hidden_id) in [
        (
            "appointment",
            sens_appt.json["id"].as_str().context("appt id")?,
        ),
        (
            "supplement_plan",
            sens_plan.json["id"].as_str().context("plan id")?,
        ),
    ] {
        let list = no_sens
            .ok("list_records", json!({"profile": slug, "kind": kind}))
            .await?;
        assert_eq!(list["data"]["records"], json!([]));
        assert_eq!(list["withheld"]["sensitive"], 0);

        let hidden_read = no_sens
            .call(
                "list_records",
                json!({"profile": slug, "kind": kind, "id": hidden_id}),
            )
            .await?;
        let missing_read = no_sens
            .call(
                "list_records",
                json!({"profile": slug, "kind": kind, "id": missing_id}),
            )
            .await?;
        assert_eq!(hidden_read.code(), Some("unknown"));
        assert_eq!(missing_read.code(), Some("unknown"));
        assert_eq!(hidden_read.raw, missing_read.raw, "{kind} read");

        for op in ["correct", "retract"] {
            let write = |id| {
                let case = usize::from(kind == "appointment") * 4
                    + usize::from(op == "retract") * 2
                    + usize::from(id == missing_id);
                let mut args = json!({
                    "profile": slug,
                    "request_id": format!("5230c929-b5f2-4ebb-8c81-b62204d11{case:03}"),
                    "record_kind": kind,
                    "op": op,
                    "target": {"id": id, "version": "bogus"},
                    "reason": "Probe"
                });
                if op == "correct" {
                    args["fields"] = if kind == "appointment" {
                        json!({"prep": "Synthetic correction"})
                    } else {
                        json!({"dose_text": "Synthetic correction"})
                    };
                }
                args
            };
            let hidden_write = no_sens.call("propose_change", write(hidden_id)).await?;
            let missing_write = no_sens.call("propose_change", write(missing_id)).await?;
            assert_eq!(hidden_write.code(), Some("unknown"));
            assert_eq!(missing_write.code(), Some("unknown"));
            assert_eq!(hidden_write.raw, missing_write.raw, "{kind} {op}");
        }
    }

    // Token WITH read:sensitive sees both rows
    let (_, with_sens_plain) = c
        .token(json!({
            "profiles": [&slug],
            "scopes": ["read:records", "read:sensitive", "write:propose"],
            "lang": "en",
            "identity_mode": "full"
        }))
        .await?;
    let with_sens = Mcp::new(&with_sens_plain)?.modern();
    for kind in ["appointment", "supplement_plan"] {
        let list = with_sens
            .ok("list_records", json!({"profile": slug, "kind": kind}))
            .await?;
        assert_eq!(list["data"]["records"].as_array().map(Vec::len), Some(1));
    }
    Ok(())
}
