//! Notes, profile narratives, visit preparation and care directives over MCP: reads that follow the
//! caller's grant, bounded body sections, and exact revisions through review.

mod common;

use anyhow::Context;
use common::*;
use ownhealth_core::access::{Principal, effective_permission};
use ownhealth_core::notes::{NoteIn, add_note, note_sources};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
use ownhealth_mcp::tools::change;
use serde_json::{Value, json};
use uuid::Uuid;

async fn condition(w: &World, text: &str, sensitive: bool) -> anyhow::Result<String> {
    let mut conn = w.conn().await?;
    let mut fields = json!({"profile_id": w.pid("alex"), "text": text});
    if sensitive {
        fields["sensitivity"] = json!(["mental_health"]);
    }
    let row = add_record(
        &mut conn,
        &RecordIn::from_json("condition", fields)?,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        RecordOptions::new("person"),
    )
    .await?;
    Ok(row.src_id)
}

async fn person_note(w: &World, fields: Value) -> anyhow::Result<Uuid> {
    let mut tx = w.db.pool.begin().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let perm = effective_permission(&mut tx, &owner, w.pid("alex")).await?;
    let mut input = json!({"profile_id": w.pid("alex")});
    input
        .as_object_mut()
        .context("object")?
        .extend(fields.as_object().context("fields")?.clone());
    let input: NoteIn = serde_json::from_value(input)?;
    let note = add_note(
        &mut tx,
        &w.rt.blobs,
        &perm,
        &input,
        &SrcRef::New(SrcIn {
            profile_id: Some(w.pid("alex")),
            ..SrcIn::manual(Some(w.user("alex")))
        }),
        None,
        true,
    )
    .await?;
    tx.commit().await?;
    Ok(note.note.id)
}

async fn accept(w: &World, proposal: &Value) -> anyhow::Result<Vec<Uuid>> {
    let id: Uuid = proposal["data"]["proposal_id"]
        .as_str()
        .context("proposal id")?
        .parse()?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut tx = w.db.pool.begin().await?;
    let ids = change::accept_queued(&mut tx, &w.rt, &reviewer, id, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tx.commit().await?;
    Ok(ids)
}

fn kinds(listed: &Value) -> Vec<String> {
    listed["data"]["notes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["kind"].as_str().map(str::to_owned))
        .collect()
}

fn citations(note: &Value) -> Vec<String> {
    note["citations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["src"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn an_agent_reads_the_current_state_and_proposes_an_exact_revision() -> R {
    let w = world().await?;
    let open = condition(&w, "Synthetic open condition", false).await?;
    let hidden = condition(&w, "Synthetic private condition", true).await?;
    let first = person_note(
        &w,
        json!({"kind": "current_state", "title": "Now", "body": "Synthetic line one\nSynthetic line two",
               "sources": [open, hidden]}),
    )
    .await?;
    let owner = w.connect(&w.token(Tok::default()).await?).await?;
    let listed = owner
        .call("list_notes", json!({"profile": "alex", "kind": "current_state"}))
        .await?
        .ok();
    let row = &listed["data"]["notes"][0];
    assert_eq!(row["kind"], "current_state");
    assert_eq!(row["id"], json!(first.to_string()));
    assert!(row.get("body").is_none(), "a list carries no bodies: {row}");
    assert_eq!(citations(row), [open.clone(), hidden.clone()]);
    let read = owner
        .call("get_note", json!({"profile": "alex", "id": row["id"]}))
        .await?
        .ok();
    assert_eq!(read["data"]["note"]["body"]["trust"], "untrusted_text");
    assert_eq!(
        read["data"]["note"]["body"]["text"],
        "Synthetic line one\nSynthetic line two"
    );

    // An agent without read:sensitive proposes a revision that drops every citation it sees.
    let agent = w
        .connect(
            &w.token(Tok {
                scopes: without(&["read:sensitive"]),
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let seen = agent
        .call("list_notes", json!({"profile": "alex", "kind": "current_state"}))
        .await?
        .ok();
    let seen = &seen["data"]["notes"][0];
    assert_eq!(
        citations(seen),
        std::slice::from_ref(&open),
        "the sensitive record's citation is not shown"
    );
    let target = json!({"id": seen["id"], "version": seen["version"]});
    let revision = json!({
        "profile": "alex",
        "request_id": Uuid::new_v4(),
        "record_kind": "note",
        "op": "correct",
        "target": target,
        "reason": "Updated by the agent",
        "fields": {"body": "Synthetic line one\nSynthetic line three", "sources": []}
    });
    let queued = agent.call("propose_change", revision.clone()).await?.ok();
    assert_eq!(queued["data"]["status"], "queued_for_review");
    // Nothing changes before review.
    let still = owner
        .call("get_note", json!({"profile": "alex", "id": row["id"]}))
        .await?
        .ok();
    assert_eq!(still["data"]["note"]["lifecycle"], "current");
    let ids = accept(&w, &queued).await?;
    let mut conn = w.conn().await?;
    // The citation the agent could not see stays; the one it removed is gone.
    assert_eq!(
        note_sources(&mut conn, &ids).await?.remove(&ids[0]),
        Some(vec![hidden.clone()])
    );
    let revised = owner
        .call("get_note", json!({"profile": "alex", "id": ids[0].to_string()}))
        .await?
        .ok();
    let note = &revised["data"]["note"];
    assert_eq!(note["body"]["text"], "Synthetic line one\nSynthetic line three");
    assert_eq!(note["author_kind"], "agent");
    assert_eq!(note["title"]["text"], "Now", "fields left out keep their values");
    let versions = revised["data"]["versions"].as_array().context("versions")?;
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0]["id"], json!(first.to_string()));
    assert_eq!(versions[0]["lifecycle"], "superseded");
    let earlier = owner
        .call("get_note", json!({"profile": "alex", "id": versions[0]["id"]}))
        .await?
        .ok();
    assert_eq!(
        earlier["data"]["note"]["body"]["text"],
        "Synthetic line one\nSynthetic line two"
    );

    // The old version is stale now, for a new proposal and for a second singleton.
    let mut stale = revision;
    stale["request_id"] = json!(Uuid::new_v4());
    assert_eq!(
        agent.call("propose_change", stale).await?.err()["code"],
        "stale_version"
    );
    let second = agent
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "add",
                   "fields": {"kind": "current_state", "body": "Synthetic"}}),
        )
        .await?
        .err();
    assert_eq!(second["code"], "stale_version");
    Ok(())
}

#[tokio::test]
async fn note_reads_follow_the_grant_and_sensitive_notes_stay_hidden() -> R {
    let w = world().await?;
    let private = person_note(
        &w,
        json!({"kind": "doctor_brief", "body": "Synthetic private brief", "sensitivity": ["mental_health"]}),
    )
    .await?;
    person_note(&w, json!({"kind": "visit_prep", "body": "Synthetic questions"})).await?;
    // The test world already holds an older summary note (kind priorities, read:summary).

    let full = w.connect(&w.token(Tok::default()).await?).await?;
    let mut all = kinds(&full.call("list_notes", json!({"profile": "alex"})).await?.ok());
    all.sort();
    assert_eq!(all, ["doctor_brief", "priorities", "visit_prep"]);

    let no_sensitive = w
        .connect(
            &w.token(Tok {
                scopes: without(&["read:sensitive"]),
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let mut seen = kinds(&no_sensitive.call("list_notes", json!({"profile": "alex"})).await?.ok());
    seen.sort();
    assert_eq!(seen, ["priorities", "visit_prep"]);
    let probe = no_sensitive
        .call("get_note", json!({"profile": "alex", "id": private.to_string()}))
        .await?;
    let missing = no_sensitive
        .call("get_note", json!({"profile": "alex", "id": Uuid::new_v4().to_string()}))
        .await?;
    assert_eq!(probe.err()["code"], "unknown");
    assert_eq!(
        probe.err(),
        missing.err(),
        "a hidden note and a missing one answer alike"
    );

    // read:summary alone opens only the older summary notes, and no directives.
    let summary = w
        .connect(
            &w.token(Tok {
                scopes: scopes(&["read:summary"]),
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    assert_eq!(
        kinds(&summary.call("list_notes", json!({"profile": "alex"})).await?.ok()),
        ["priorities"]
    );
    let refused = summary
        .call("list_care_directives", json!({"profile": "alex"}))
        .await?
        .err();
    assert_eq!(refused["code"], "scope_missing");
    // No write:propose, no note proposals.
    let refused = summary
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "add",
                   "fields": {"kind": "note", "body": "Synthetic"}}),
        )
        .await?
        .err();
    assert_eq!(refused["code"], "scope_missing");
    Ok(())
}

#[tokio::test]
async fn a_long_brief_streams_in_sections_and_prep_follows_its_appointment() -> R {
    let w = world().await?;
    let body: String = (0..400)
        .map(|i| format!("Synthetic line {i:03} of the brief\n"))
        .collect();
    let mut conn = w.conn().await?;
    let appointment = ownhealth_core::care_plans::add_appointment(
        &mut conn,
        &serde_json::from_value(json!({"profile_id": w.pid("alex"), "title": "Synthetic review",
                                       "starts_at": "2030-02-12T10:30:00+01:00"}))?,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        ownhealth_core::care_plans::CarePlanOptions::new("person", true),
    )
    .await?;
    person_note(
        &w,
        json!({"kind": "doctor_brief", "body": body, "appointment_id": appointment.id}),
    )
    .await?;
    person_note(&w, json!({"kind": "visit_prep", "body": "Synthetic, not linked"})).await?;
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let linked = mcp
        .call(
            "list_notes",
            json!({"profile": "alex", "appointment_id": appointment.id.to_string()}),
        )
        .await?
        .ok();
    assert_eq!(kinds(&linked), ["doctor_brief"]);
    let note = &linked["data"]["notes"][0];
    assert_eq!(note["appointment_id"], json!(appointment.id.to_string()));
    assert_eq!(note["body_chars"], json!(body.chars().count()));

    let mut read = String::new();
    let mut offset = 0;
    let mut calls = 0;
    loop {
        let part = mcp
            .call(
                "get_note",
                json!({"profile": "alex", "id": note["id"], "offset": offset, "max_chars": 4000}),
            )
            .await?
            .ok();
        let text = part["data"]["note"]["body"]["text"].as_str().context("section")?;
        assert!(text.chars().count() <= 4000);
        read.push_str(text);
        calls += 1;
        match part["data"]["note"]["body_section"]["next_offset"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(read, body);
    assert!(calls >= 4, "{calls}");
    let past = mcp
        .call(
            "get_note",
            json!({"profile": "alex", "id": note["id"], "offset": body.chars().count() + 1}),
        )
        .await?
        .err();
    assert_eq!(past["code"], "bad_input");
    Ok(())
}

#[tokio::test]
async fn care_directives_are_proposed_reviewed_and_keep_their_history() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let empty = mcp.call("list_care_directives", json!({"profile": "alex"})).await?.ok();
    assert_eq!(empty["data"]["directives"], json!([]));
    let added = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "care_directive", "op": "add",
                   "fields": {"title": "Synthetic preference", "body": "Synthetic text", "effective_on": "2030-01-01"}}),
        )
        .await?
        .ok();
    accept(&w, &added).await?;
    let listed = mcp.call("list_care_directives", json!({"profile": "alex"})).await?.ok();
    let row = &listed["data"]["directives"][0];
    assert_eq!(row["fields"]["status"], "active");
    assert_eq!(row["fields"]["title"]["text"], "Synthetic preference");

    // A field outside the domain is named as invalid input.
    let bad = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "care_directive", "op": "add",
                   "fields": {"title": "Synthetic", "body": "Synthetic", "status": "paused"}}),
        )
        .await?
        .err();
    assert_eq!(bad["code"], "bad_input");

    let retired = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "care_directive", "op": "correct",
                   "target": {"id": row["id"], "version": row["version"]}, "reason": "No longer wanted",
                   "fields": {"status": "retired"}}),
        )
        .await?
        .ok();
    accept(&w, &retired).await?;
    let current = mcp
        .call("list_care_directives", json!({"profile": "alex", "status": "retired"}))
        .await?
        .ok();
    assert_eq!(
        current["data"]["directives"][0]["fields"]["body"]["text"],
        "Synthetic text"
    );
    let history = mcp
        .call(
            "list_care_directives",
            json!({"profile": "alex", "lifecycle": "history"}),
        )
        .await?
        .ok();
    let old = &history["data"]["directives"][0];
    assert_eq!(old["lifecycle"], "superseded");
    assert_eq!(old["fields"]["status"], "active");
    assert_eq!(old["status_reason"]["text"], "No longer wanted");
    Ok(())
}
