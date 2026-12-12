//! MCP read and propose for health log records: doses taken or skipped (core-data-28).

mod common;

use anyhow::Context;
use common::*;
use ownhealth_core::access::Principal;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
use ownhealth_mcp::tools::{Fail, change};
use serde_json::{Value, json};
use uuid::Uuid;

async fn proposed(mcp: &Client, args: Value) -> anyhow::Result<Uuid> {
    let ans = mcp.call("propose_change", args).await?.ok();
    assert_eq!(ans["data"]["status"], "queued_for_review", "{ans}");
    Ok(ans["data"]["proposal_id"].as_str().context("proposal id")?.parse()?)
}

async fn accept(w: &World, id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut tx = w.db.pool.begin().await?;
    let ids = change::accept_queued(&mut tx, &w.rt, &reviewer, id, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tx.commit().await?;
    Ok(ids)
}

async fn course(w: &World, name: &str, labels: &[&str]) -> anyhow::Result<Uuid> {
    let mut conn = w.conn().await?;
    let record = RecordIn::from_json(
        "medication",
        json!({"profile_id": w.pid("alex"), "name": name, "med_status": "active", "sensitivity": labels}),
    )?;
    Ok(add_record(
        &mut conn,
        &record,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        RecordOptions::new("person"),
    )
    .await?
    .id)
}

async fn doses(mcp: &Client) -> anyhow::Result<Vec<Value>> {
    let listed = mcp
        .call("list_records", json!({"profile": "alex", "kind": "dose_event"}))
        .await?
        .ok();
    Ok(listed["data"]["records"].as_array().context("records")?.clone())
}

#[tokio::test]
async fn an_agent_proposes_a_dose_and_a_correction_names_only_what_changes() -> R {
    let w = world().await?;
    let token = w
        .token(Tok {
            identity_mode: "pseudonymous",
            ..Tok::default()
        })
        .await?;
    let mcp = w.connect(&token).await?;
    course(&w, "Synthetic ibuprofen", &[]).await?;

    let meds = mcp
        .call("list_records", json!({"profile": "alex", "kind": "medication"}))
        .await?
        .ok();
    let course_handle = meds["data"]["records"][0]["id"]
        .as_str()
        .context("course handle")?
        .to_string();

    // A dose without a time or a state is refused with the field named.
    let bad = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "dose_event", "op": "add",
                   "fields": {"course_id": course_handle, "dose_state": "maybe", "occurred_at": "2026-03-02T08:00:00Z"}}),
        )
        .await?
        .err();
    assert!(
        bad.to_string().contains("dose_state") && bad.to_string().contains("taken, skipped, unknown"),
        "{bad}"
    );

    let add = proposed(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "dose_event", "op": "add",
               "fields": {"course_id": course_handle, "dose_state": "taken", "scheduled_at": "2026-03-02T08:00:00+01:00",
                          "occurred_at": "2026-03-02T08:20:00+01:00", "dose": 0.5, "unit": "tablet"}}),
    )
    .await?;
    assert!(doses(&mcp).await?.is_empty(), "nothing shows before review");
    let ids = accept(&w, add).await?;
    assert_eq!(ids.len(), 1);

    let rows = doses(&mcp).await?;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert!(
        row["id"].as_str().unwrap_or_default().starts_with("record_dose_event_"),
        "{row}"
    );
    assert!(!row.to_string().contains(&ids[0].to_string()));
    assert_eq!(
        row["fields"]["course_id"],
        json!(course_handle),
        "the link is the course's handle"
    );
    assert_eq!(row["fields"]["dose_state"], "taken");
    assert_eq!(
        row["fields"]["medicine"]["text"], "Synthetic ibuprofen",
        "free text is wrapped: {row}"
    );
    let handle = row["id"].as_str().context("handle")?.to_string();
    let version = row["version"].as_str().context("version")?.to_string();

    let target = json!({"id": handle, "version": version});
    let fix = json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "dose_event", "op": "correct",
                     "target": target, "reason": "it was a whole tablet", "fields": {"dose": 1}});
    let first = proposed(&mcp, fix.clone()).await?;
    let mut again = fix;
    again["request_id"] = json!(Uuid::new_v4());
    let competing = proposed(&mcp, again).await?;
    accept(&w, first).await?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut tx = w.db.pool.begin().await?;
    let stale = change::accept_queued(&mut tx, &w.rt, &reviewer, competing, None)
        .await
        .expect_err("the second correction is stale");
    assert!(
        matches!(stale, Fail::Tool(ref e) if e.code == "stale_version"),
        "{stale:?}"
    );
    tx.rollback().await?;

    let rows = doses(&mcp).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["fields"]["dose"], json!(1));
    assert_eq!(
        rows[0]["fields"]["unit"]["text"], "tablet",
        "kept from the first version"
    );
    assert_eq!(rows[0]["fields"]["course_id"], json!(course_handle));

    let retract = proposed(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "dose_event", "op": "retract",
               "target": {"id": rows[0]["id"], "version": rows[0]["version"]}, "reason": "logged twice"}),
    )
    .await?;
    accept(&w, retract).await?;
    assert!(doses(&mcp).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_dose_of_a_private_course_is_hidden_from_a_token_without_read_sensitive() -> R {
    let w = world().await?;
    let private = course(&w, "Synthetic sertraline", &["mental_health"]).await?;
    let mut conn = w.conn().await?;
    let src = SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    ownhealth_core::health_log::add(
        &mut conn,
        ownhealth_core::health_log::kinds::DOSE_EVENT,
        w.pid("alex"),
        json!({"course_id": private, "dose_state": "taken", "occurred_at": "2026-03-02T08:00:00Z"})
            .as_object()
            .context("object")?,
        &[],
        &src,
        &ownhealth_core::health_log::WriteOptions::new("person", true),
    )
    .await?;

    let full = w.connect(&w.token(Tok::default()).await?).await?;
    let rows = doses(&full).await?;
    assert_eq!(rows.len(), 1, "a token with read:sensitive sees it");
    assert_eq!(
        rows[0]["fields"]["sensitivity"],
        json!(["mental_health"]),
        "{}",
        rows[0]
    );

    let narrow = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    assert!(doses(&narrow).await?.is_empty(), "the dose inherits its course's label");
    Ok(())
}

async fn procedure(w: &World, text: &str, labels: &[&str]) -> anyhow::Result<Uuid> {
    let mut conn = w.conn().await?;
    let record = RecordIn::from_json(
        "procedure",
        json!({"profile_id": w.pid("alex"), "text": text, "performed": "2025-02-01", "sensitivity": labels}),
    )?;
    Ok(add_record(
        &mut conn,
        &record,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        RecordOptions::new("person"),
    )
    .await?
    .id)
}

async fn devices(mcp: &Client) -> anyhow::Result<Vec<Value>> {
    let listed = mcp
        .call("list_records", json!({"profile": "alex", "kind": "device_use"}))
        .await?
        .ok();
    Ok(listed["data"]["records"].as_array().context("records")?.clone())
}

#[tokio::test]
async fn an_agent_proposes_a_device_linked_to_its_procedure_and_its_removal() -> R {
    let w = world().await?;
    let token = w
        .token(Tok {
            identity_mode: "pseudonymous",
            ..Tok::default()
        })
        .await?;
    let mcp = w.connect(&token).await?;
    procedure(&w, "Synthetic pump placement", &[]).await?;
    let listed = mcp
        .call("list_records", json!({"profile": "alex", "kind": "procedure"}))
        .await?
        .ok();
    let placement = listed["data"]["records"][0]["id"]
        .as_str()
        .context("procedure handle")?
        .to_string();

    let bad = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "device_use", "op": "add",
                   "fields": {"device_type": "Insulin pump", "placed_on": "2025-02-01", "removed_on": "2025-01-01"}}),
        )
        .await?
        .err();
    assert!(bad.to_string().contains("removed_on"), "{bad}");

    let add = proposed(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "device_use", "op": "add",
               "fields": {"device_type": "Insulin pump", "model": "SP-2", "identifier": "SN-1",
                          "placed_on": "2025-02-01", "placement_procedure_id": placement}}),
    )
    .await?;
    assert!(devices(&mcp).await?.is_empty(), "nothing shows before review");
    let ids = accept(&w, add).await?;
    let rows = devices(&mcp).await?;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert!(
        row["id"].as_str().unwrap_or_default().starts_with("record_device_use_"),
        "{row}"
    );
    assert!(!row.to_string().contains(&ids[0].to_string()));
    assert_eq!(row["fields"]["placement_procedure_id"], json!(placement));
    assert_eq!(
        row["fields"]["identifier"]["text"], "SN-1",
        "free text is wrapped: {row}"
    );
    assert_eq!(row["fields"]["placed_on"], "2025-02-01");

    let removal = proposed(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "device_use", "op": "correct",
               "target": {"id": row["id"], "version": row["version"]}, "reason": "replaced",
               "fields": {"removed_on": "2026-02-01"}}),
    )
    .await?;
    accept(&w, removal).await?;
    let rows = devices(&mcp).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["fields"]["removed_on"], "2026-02-01");
    assert_eq!(rows[0]["fields"]["identifier"]["text"], "SN-1", "kept");
    assert_eq!(rows[0]["fields"]["placement_procedure_id"], json!(placement));
    Ok(())
}

#[tokio::test]
async fn a_device_of_a_private_procedure_is_hidden_from_a_token_without_read_sensitive() -> R {
    let w = world().await?;
    let private = procedure(&w, "Synthetic IUD placement", &["reproductive"]).await?;
    let mut conn = w.conn().await?;
    ownhealth_core::health_log::add(
        &mut conn,
        ownhealth_core::health_log::kinds::DEVICE_USE,
        w.pid("alex"),
        json!({"device_type": "Intrauterine device", "placement_procedure_id": private})
            .as_object()
            .context("object")?,
        &[],
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        &ownhealth_core::health_log::WriteOptions::new("person", true),
    )
    .await?;
    let full = w.connect(&w.token(Tok::default()).await?).await?;
    let rows = devices(&full).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["fields"]["sensitivity"], json!(["reproductive"]));
    let narrow = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    assert!(
        devices(&narrow).await?.is_empty(),
        "the device inherits its procedure's label"
    );
    Ok(())
}
