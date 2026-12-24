//! Notes, profile narratives, visit preparation and care directives over MCP: reads that follow the
//! caller's grant, bounded body sections, and exact revisions through review.

mod common;

use anyhow::Context;
use common::*;
use ownhealth_core::access::{Principal, effective_permission};
use ownhealth_core::notes::{NoteIn, add_note};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
use ownhealth_core::testing::OpensEverySource;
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
    note_on(w, "alex", fields).await
}

/// A note Alex writes on `profile`.
async fn note_on(w: &World, profile: &str, fields: Value) -> anyhow::Result<Uuid> {
    let mut tx = w.db.pool.begin().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let perm = effective_permission(&mut tx, &owner, w.pid(profile)).await?;
    let mut input = json!({"profile_id": w.pid(profile)});
    input
        .as_object_mut()
        .context("object")?
        .extend(fields.as_object().context("fields")?.clone());
    let input: NoteIn = serde_json::from_value(input)?;
    let note = add_note(
        &mut tx,
        &w.rt.blobs,
        &perm,
        &OpensEverySource,
        &input,
        &SrcRef::New(SrcIn {
            profile_id: Some(w.pid(profile)),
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

/// A version's citations as stored, hidden ones included.
async fn stored_sources(conn: &mut sqlx::PgConnection, note: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("select src_id from note_source where note_id = $1 order by position")
            .bind(note)
            .fetch_all(conn)
            .await?,
    )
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
    assert_eq!(stored_sources(&mut conn, ids[0]).await?, std::slice::from_ref(&hidden));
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

fn note_ids(listed: &Value) -> Vec<String> {
    listed["data"]["notes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["id"].as_str().map(str::to_owned))
        .collect()
}

fn agent_without_sensitive() -> Tok {
    Tok {
        scopes: without(&["read:sensitive"]),
        ..Tok::default()
    }
}

#[tokio::test]
async fn an_agent_retracts_a_note_and_a_directive_through_review() -> R {
    let w = world().await?;
    let note = person_note(&w, json!({"kind": "visit_prep", "body": "Synthetic questions"})).await?;
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let added = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "care_directive", "op": "add",
                   "fields": {"title": "Synthetic preference", "body": "Synthetic text"}}),
        )
        .await?
        .ok();
    accept(&w, &added).await?;
    let read = mcp
        .call("get_note", json!({"profile": "alex", "id": note.to_string()}))
        .await?
        .ok();
    let directives = mcp.call("list_care_directives", json!({"profile": "alex"})).await?.ok();
    let directive = &directives["data"]["directives"][0];
    for (kind, target) in [
        (
            "note",
            json!({"id": read["data"]["note"]["id"], "version": read["data"]["note"]["version"]}),
        ),
        (
            "care_directive",
            json!({"id": directive["id"], "version": directive["version"]}),
        ),
    ] {
        // A retraction carries a reason and no fields.
        let with_fields = mcp
            .call(
                "propose_change",
                json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind, "op": "retract",
                       "target": target, "reason": "Synthetic", "fields": {"body": "Synthetic"}}),
            )
            .await?
            .err();
        assert_eq!(with_fields["code"], "bad_input", "{kind}");
        let queued = mcp
            .call(
                "propose_change",
                json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind, "op": "retract",
                       "target": target, "reason": "Entered by mistake"}),
            )
            .await?
            .ok();
        assert_eq!(queued["data"]["status"], "queued_for_review", "{kind}");
        accept(&w, &queued).await?;
    }
    let current = mcp
        .call("list_notes", json!({"profile": "alex", "kind": "visit_prep"}))
        .await?
        .ok();
    assert_eq!(
        note_ids(&current),
        Vec::<String>::new(),
        "a retracted note is not current"
    );
    let all = mcp
        .call(
            "list_notes",
            json!({"profile": "alex", "kind": "visit_prep", "lifecycle": "all"}),
        )
        .await?
        .ok();
    assert_eq!(all["data"]["notes"][0]["id"], json!(note.to_string()));
    assert_eq!(all["data"]["notes"][0]["lifecycle"], "retracted");
    let directives = mcp.call("list_care_directives", json!({"profile": "alex"})).await?.ok();
    assert_eq!(directives["data"]["directives"], json!([]));
    let history = mcp
        .call(
            "list_care_directives",
            json!({"profile": "alex", "lifecycle": "history"}),
        )
        .await?
        .ok();
    assert_eq!(history["data"]["directives"][0]["lifecycle"], "retracted");
    assert_eq!(
        history["data"]["directives"][0]["status_reason"]["text"],
        "Entered by mistake"
    );
    Ok(())
}

#[tokio::test]
async fn note_lists_page_by_cursor_and_read_as_of_a_date() -> R {
    let w = world().await?;
    // Seed the original with its historical timestamp. Clinical rows are immutable after insertion.
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    let src = create_src(&mut conn, &manual(alex)).await?;
    let first: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, author_kind, body, src_id, effective_at, recorded_at) \
         values ($1, 'visit_note', 'person', 'Synthetic visit 1', $2, '2026-03-01T10:00:00Z', \
                 '2026-03-01T10:00:00Z') returning id",
    )
    .bind(alex)
    .bind(src)
    .fetch_one(&mut *conn)
    .await?;
    drop(conn);
    let mut written = vec![first.to_string()];
    for day in 2..=5 {
        written.push(
            person_note(
                &w,
                json!({"kind": "visit_note", "body": format!("Synthetic visit {day}"),
                       "effective_at": format!("2026-03-{day:02}T10:00:00Z")}),
            )
            .await?
            .to_string(),
        );
    }
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    // Two at a time, newest first, each note once.
    let mut paged = Vec::new();
    let mut args = json!({"profile": "alex", "kind": "visit_note", "limit": 2});
    let mut pages = 0;
    loop {
        let page = mcp.call("list_notes", args.clone()).await?.ok();
        let ids = note_ids(&page);
        assert!(ids.len() <= 2, "{page}");
        paged.extend(ids);
        pages += 1;
        match page["next_cursor"].as_str() {
            Some(cursor) => args["cursor"] = json!(cursor),
            None => break,
        }
    }
    let newest_first: Vec<String> = written.iter().rev().cloned().collect();
    assert_eq!(paged, newest_first);
    assert_eq!(pages, 3);
    let bad = mcp
        .call("list_notes", json!({"profile": "alex", "cursor": "not-a-cursor"}))
        .await?
        .err();
    assert_eq!(bad["code"], "bad_input");
    assert_eq!(bad["message"], "This cursor is invalid for the current call.");

    // In April the March note was still current. Its later correction is not visible yet.
    let read = mcp
        .call("get_note", json!({"profile": "alex", "id": written[0]}))
        .await?
        .ok();
    let queued = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "correct",
                   "target": {"id": read["data"]["note"]["id"], "version": read["data"]["note"]["version"]},
                   "reason": "Synthetic", "fields": {"body": "Synthetic visit 1, corrected"}}),
        )
        .await?
        .ok();
    let corrected = accept(&w, &queued).await?[0];
    let april = mcp
        .call(
            "list_notes",
            json!({"profile": "alex", "kind": "visit_note", "as_of": "2026-04-01"}),
        )
        .await?
        .ok();
    let shown = note_ids(&april);
    assert!(shown.contains(&written[0]), "{april}");
    assert!(!shown.contains(&corrected.to_string()), "{april}");
    let row = april["data"]["notes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|n| n["id"] == json!(written[0]))
        .context("first note")?;
    assert_eq!(row["lifecycle"], "current");
    let now = mcp
        .call("list_notes", json!({"profile": "alex", "kind": "visit_note"}))
        .await?
        .ok();
    assert!(note_ids(&now).contains(&corrected.to_string()));
    assert!(!note_ids(&now).contains(&written[0]));
    // Before anything was written, there is nothing.
    let before = mcp
        .call(
            "list_notes",
            json!({"profile": "alex", "kind": "visit_note", "as_of": "2025-01-01"}),
        )
        .await?
        .ok();
    assert_eq!(before["data"]["notes"], json!([]));
    Ok(())
}

#[tokio::test]
async fn care_directives_page_by_cursor_and_read_as_of_a_date() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let mut written = Vec::new();
    for n in 1..=2 {
        let added = mcp
            .call(
                "propose_change",
                json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "care_directive", "op": "add",
                       "fields": {"title": format!("Synthetic preference {n}"), "body": "Synthetic text"}}),
            )
            .await?
            .ok();
        written.push(accept(&w, &added).await?[0].to_string());
    }
    let mut args = json!({"profile": "alex", "limit": 1});
    for id in written.iter().rev() {
        let page = mcp.call("list_care_directives", args.clone()).await?.ok();
        let rows = page["data"]["directives"].as_array().context("directives")?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], json!(id));
        args["cursor"] = page["next_cursor"].clone();
    }
    assert!(args["cursor"].is_null());
    let before = mcp
        .call(
            "list_care_directives",
            json!({"profile": "alex", "as_of": "2025-01-01"}),
        )
        .await?
        .ok();
    assert_eq!(before["data"]["directives"], json!([]));
    Ok(())
}

#[tokio::test]
async fn opaque_handles_read_and_change_notes_without_a_record_id() -> R {
    let w = world().await?;
    let note = person_note(&w, json!({"kind": "doctor_brief", "body": "Synthetic brief"})).await?;
    let mcp = w
        .connect(
            &w.token(Tok {
                identity_mode: "pseudonymous",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let listed = mcp
        .call("list_notes", json!({"profile": "alex", "kind": "doctor_brief"}))
        .await?
        .ok();
    let row = &listed["data"]["notes"][0];
    let handle = row["id"].as_str().context("handle")?;
    assert_ne!(handle, note.to_string(), "an opaque token never sees a record id");
    assert!(!listed.to_string().contains(&note.to_string()), "{listed}");
    let read = mcp
        .call("get_note", json!({"profile": "alex", "id": handle}))
        .await?
        .ok();
    assert_eq!(read["data"]["note"]["body"]["text"], "Synthetic brief");
    // The record id itself opens nothing, the same as a missing one.
    let by_id = mcp
        .call("get_note", json!({"profile": "alex", "id": note.to_string()}))
        .await?
        .err();
    let missing = mcp
        .call("get_note", json!({"profile": "alex", "id": Uuid::new_v4().to_string()}))
        .await?
        .err();
    assert_eq!(by_id, missing);
    let queued = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "correct",
                   "target": {"id": handle, "version": row["version"]}, "reason": "Synthetic",
                   "fields": {"body": "Synthetic brief, revised"}}),
        )
        .await?
        .ok();
    assert!(!queued.to_string().contains(&note.to_string()), "{queued}");
    let revised = accept(&w, &queued).await?[0];
    let mut conn = w.conn().await?;
    let (body, supersedes): (String, Option<Uuid>) = sqlx::query_as("select body, supersedes from note where id = $1")
        .bind(revised)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!((body.as_str(), supersedes), ("Synthetic brief, revised", Some(note)));
    Ok(())
}

#[tokio::test]
async fn a_guardian_token_reads_and_changes_a_minors_notes() -> R {
    let w = world().await?;
    let open = note_on(
        &w,
        "lucia",
        json!({"kind": "visit_prep", "body": "Synthetic school check"}),
    )
    .await?;
    let private = note_on(
        &w,
        "lucia",
        json!({"kind": "doctor_brief", "body": "Synthetic private brief", "sensitivity": ["mental_health"]}),
    )
    .await?;
    let guardian = w
        .connect(
            &w.token(Tok {
                profiles: vec!["lucia"],
                scopes: without(&["read:sensitive"]),
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let listed = guardian.call("list_notes", json!({"profile": "lucia"})).await?.ok();
    assert_eq!(note_ids(&listed), [open.to_string()]);
    let hidden = guardian
        .call("get_note", json!({"profile": "lucia", "id": private.to_string()}))
        .await?
        .err();
    let missing = guardian
        .call(
            "get_note",
            json!({"profile": "lucia", "id": Uuid::new_v4().to_string()}),
        )
        .await?
        .err();
    assert_eq!(hidden, missing);
    // The token is bound to Lucia: Alex's notes are not reachable through it.
    let elsewhere = guardian.call("list_notes", json!({"profile": "alex"})).await?.err();
    assert_eq!(elsewhere["code"], "profile_not_granted");
    let queued = guardian
        .call(
            "propose_change",
            json!({"profile": "lucia", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "add",
                   "fields": {"kind": "visit_prep", "body": "Synthetic vaccine questions"}}),
        )
        .await?
        .ok();
    let added = accept(&w, &queued).await?[0];
    let listed = guardian.call("list_notes", json!({"profile": "lucia"})).await?.ok();
    assert!(note_ids(&listed).contains(&added.to_string()), "{listed}");
    Ok(())
}

#[tokio::test]
async fn a_proposal_on_a_legacy_note_names_the_kinds_it_can_change() -> R {
    let w = world().await?;
    let note: Uuid = sqlx::query_scalar("select id from note where kind = 'priorities' and src_id = $1")
        .bind(w.s("note"))
        .fetch_one(&w.db.pool)
        .await?;
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let read = mcp
        .call("get_note", json!({"profile": "alex", "id": note.to_string()}))
        .await?
        .ok();
    let refused = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "correct",
                   "target": {"id": read["data"]["note"]["id"], "version": read["data"]["note"]["version"]},
                   "reason": "Synthetic", "fields": {"body": "Synthetic, edited"}}),
        )
        .await?
        .err();
    assert_eq!(refused["code"], "bad_input", "{refused}");
    let message = refused["message"].as_str().context("message")?;
    assert!(
        message.contains("priorities") && message.contains("visit_prep"),
        "{message}"
    );
    Ok(())
}

/// A sensitive visit on Alex's profile.
async fn sensitive_visit(w: &World) -> anyhow::Result<Uuid> {
    let mut conn = w.conn().await?;
    let src_id = format!("src_vis_{}", ownhealth_core::ids::token_hex(4));
    sqlx::query(
        "insert into src (id, kind, profile_id, actor_kind, label) values ($1, 'manual', $2, 'user', 'visit src')",
    )
    .bind(&src_id)
    .bind(w.pid("alex"))
    .execute(&mut *conn)
    .await?;
    Ok(sqlx::query_scalar(
        "insert into encounter (profile_id, reason_text, src_id, sensitivity, fhir) \
         values ($1, 'Synthetic private visit', $2, array['mental_health'], '{}'::jsonb) returning id",
    )
    .bind(w.pid("alex"))
    .bind(&src_id)
    .fetch_one(&mut *conn)
    .await?)
}

async fn relative(w: &World, relationship: &str, sensitivity: &[&str]) -> anyhow::Result<Uuid> {
    use ownhealth_core::family::{MemberIn, add};
    let mut member = MemberIn::new(w.pid("alex"), relationship);
    member.sensitivity = sensitivity.iter().map(|s| (*s).to_string()).collect();
    let mut conn = w.conn().await?;
    Ok(add(
        &mut conn,
        &member,
        &SrcRef::New(SrcIn {
            profile_id: Some(w.pid("alex")),
            ..SrcIn::manual(Some(w.user("alex")))
        }),
        "person",
        None,
        None,
    )
    .await?
    .id)
}

#[tokio::test]
async fn an_agent_edit_keeps_the_links_it_cannot_see_and_follows_corrected_ones() -> R {
    use ownhealth_core::family::{LinkChange, MemberIn, supersede};
    let w = world().await?;
    let visit = sensitive_visit(&w).await?;
    let hidden_relative = relative(&w, "SIS", &["mental_health"]).await?;
    let open_relative = relative(&w, "FTH", &[]).await?;
    let note = person_note(
        &w,
        json!({"kind": "visit_note", "body": "Synthetic visit", "visit_id": visit,
               "relative_ids": [hidden_relative, open_relative]}),
    )
    .await?;
    let agent = w.connect(&w.token(agent_without_sensitive()).await?).await?;
    let seen = agent
        .call("get_note", json!({"profile": "alex", "id": note.to_string()}))
        .await?
        .ok();
    let seen_note = &seen["data"]["note"];
    assert!(!seen.to_string().contains(&visit.to_string()), "{seen}");
    assert!(!seen.to_string().contains(&hidden_relative.to_string()), "{seen}");
    // The open relative is corrected after the agent read the note.
    let mut conn = w.conn().await?;
    let corrected = supersede(
        &mut conn,
        open_relative,
        &MemberIn::new(w.pid("alex"), "FTH"),
        &SrcRef::New(SrcIn {
            profile_id: Some(w.pid("alex")),
            ..SrcIn::manual(Some(w.user("alex")))
        }),
        "person",
        "Synthetic correction",
        LinkChange::Keep,
    )
    .await?
    .id;
    drop(conn);
    let queued = agent
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "correct",
                   "target": {"id": seen_note["id"], "version": seen_note["version"]}, "reason": "Synthetic",
                   "fields": {"body": "Synthetic visit, edited"}}),
        )
        .await?
        .ok();
    assert!(!queued.to_string().contains(&visit.to_string()), "{queued}");
    let revised = accept(&w, &queued).await?[0];
    let mut conn = w.conn().await?;
    let (visit_id, relative_ids): (Option<Uuid>, Vec<Uuid>) =
        sqlx::query_as("select visit_id, relative_ids from note where id = $1")
            .bind(revised)
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(visit_id, Some(visit), "the visit the agent cannot see stays linked");
    assert_eq!(
        relative_ids,
        [corrected, hidden_relative],
        "the corrected relative is followed and the hidden one kept"
    );
    Ok(())
}

// ------------------------------------------------------------- CodeRabbit round 1 ----

async fn appointment(w: &World, title: &str, sensitivity: &[&str]) -> anyhow::Result<Uuid> {
    let mut conn = w.conn().await?;
    Ok(ownhealth_core::care_plans::add_appointment(
        &mut conn,
        &serde_json::from_value(json!({"profile_id": w.pid("alex"), "title": title,
                                       "starts_at": "2030-05-04T10:00:00+02:00", "sensitivity": sensitivity}))?,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        ownhealth_core::care_plans::CarePlanOptions::new("person", true),
    )
    .await?
    .id)
}

/// A new version of `note` written by Alex directly, with `src` as its source.
async fn correct_as_owner(w: &World, note: Uuid, body: &str, src: SrcRef) -> anyhow::Result<Uuid> {
    use ownhealth_core::notes::{NoteCorrection, correct_note};
    let mut tx = w.db.pool.begin().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let perm = effective_permission(&mut tx, &owner, w.pid("alex")).await?;
    let input: NoteIn = serde_json::from_value(json!({"profile_id": w.pid("alex"), "kind": "note", "body": body}))?;
    let detail = correct_note(
        &mut tx,
        &w.rt.blobs,
        &perm,
        &OpensEverySource,
        note,
        NoteCorrection {
            input: &input,
            sensitivity_override: None,
            reason: "Synthetic edit",
            keep_quotes: true,
            sources: None,
        },
        &src,
        true,
    )
    .await?;
    tx.commit().await?;
    Ok(detail.note.id)
}

#[tokio::test]
async fn note_sections_take_whole_numbers_written_as_decimals_and_refuse_fractions() -> R {
    let w = world().await?;
    let body: String = (0..120).map(|i| format!("Synthetic line {i:03}\n")).collect();
    let note = person_note(&w, json!({"kind": "doctor_brief", "body": body})).await?;
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let read = |args: Value| {
        let mcp = &mcp;
        async move { mcp.call("get_note", args).await }
    };
    let ints = read(json!({"profile": "alex", "id": note.to_string(), "offset": 600, "max_chars": 500}))
        .await?
        .ok();
    let decimals = read(json!({"profile": "alex", "id": note.to_string(), "offset": 600.0, "max_chars": 500.0}))
        .await?
        .ok();
    assert_eq!(decimals["data"]["note"]["body"], ints["data"]["note"]["body"]);
    assert_eq!(
        decimals["data"]["note"]["body_section"],
        ints["data"]["note"]["body_section"]
    );
    assert_eq!(ints["data"]["note"]["body_section"]["offset"], 600);
    for bad in [
        json!({"offset": 600.5}),
        json!({"max_chars": 900.25}),
        json!({"offset": "600"}),
    ] {
        let mut args = json!({"profile": "alex", "id": note.to_string()});
        args.as_object_mut()
            .context("args")?
            .extend(bad.as_object().context("bad")?.clone());
        let refused = read(args).await?.err();
        assert_eq!(refused["code"], "bad_input", "{bad}: {refused}");
    }
    Ok(())
}

#[tokio::test]
async fn a_pseudonymous_read_scrubs_a_name_that_crosses_a_section_boundary() -> R {
    let w = world().await?;
    // 497 letters, a space, then the surname: a 500-character section ends inside it.
    let body = format!("{} Rivera called about the results.", "y".repeat(497));
    let note = person_note(&w, json!({"kind": "doctor_brief", "body": body})).await?;
    let mcp = w
        .connect(
            &w.token(Tok {
                identity_mode: "pseudonymous",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let listed = mcp
        .call("list_notes", json!({"profile": "alex", "kind": "doctor_brief"}))
        .await?
        .ok();
    let id = listed["data"]["notes"][0]["id"].clone();
    assert!(!id.is_null(), "{listed} ({note})");
    let mut read = String::new();
    let mut offset = 0;
    loop {
        let part = mcp
            .call(
                "get_note",
                json!({"profile": "alex", "id": id, "offset": offset, "max_chars": 500}),
            )
            .await?
            .ok();
        read.push_str(part["data"]["note"]["body"]["text"].as_str().context("section")?);
        let section = &part["data"]["note"]["body_section"];
        assert_eq!(section["total_chars"], part["data"]["note"]["body_chars"], "{section}");
        match section["next_offset"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert!(!read.contains("Rivera") && !read.contains(" Ri"), "{read}");
    assert_eq!(read, format!("{} [name] called about the results.", "y".repeat(497)));
    Ok(())
}

#[tokio::test]
async fn earlier_versions_stop_at_the_first_one_whose_source_is_hidden() -> R {
    let w = world().await?;
    let first = person_note(&w, json!({"kind": "note", "body": "Synthetic first version"})).await?;
    // The middle version's source is a sensitive record, which the record gate hides from this agent.
    let hidden_src = condition(&w, "Synthetic private condition", true).await?;
    let middle = correct_as_owner(&w, first, "Synthetic middle version", SrcRef::Id(hidden_src)).await?;
    let last = correct_as_owner(
        &w,
        middle,
        "Synthetic last version",
        SrcRef::New(SrcIn {
            profile_id: Some(w.pid("alex")),
            ..SrcIn::manual(Some(w.user("alex")))
        }),
    )
    .await?;
    let owner = w.connect(&w.token(Tok::default()).await?).await?;
    let all = owner
        .call("get_note", json!({"profile": "alex", "id": last.to_string()}))
        .await?
        .ok();
    assert_eq!(all["data"]["versions"].as_array().map(Vec::len), Some(2), "{all}");
    let mcp = w.connect(&w.token(agent_without_sensitive()).await?).await?;
    let read = mcp
        .call("get_note", json!({"profile": "alex", "id": last.to_string()}))
        .await?
        .ok();
    assert_eq!(read["data"]["versions"], json!([]), "{read}");
    assert!(!read.to_string().contains(&first.to_string()), "{read}");
    Ok(())
}

#[tokio::test]
async fn a_repeated_request_replays_its_answer_after_the_change_was_applied() -> R {
    let w = world().await?;
    let note = person_note(&w, json!({"kind": "visit_prep", "body": "Synthetic questions"})).await?;
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let added = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "care_directive", "op": "add",
                   "fields": {"title": "Synthetic preference", "body": "Synthetic text"}}),
        )
        .await?
        .ok();
    accept(&w, &added).await?;
    let read = mcp
        .call("get_note", json!({"profile": "alex", "id": note.to_string()}))
        .await?
        .ok();
    let directives = mcp.call("list_care_directives", json!({"profile": "alex"})).await?.ok();
    let directive = &directives["data"]["directives"][0];
    for (kind, target, fields) in [
        (
            "note",
            json!({"id": read["data"]["note"]["id"], "version": read["data"]["note"]["version"]}),
            json!({"body": "Synthetic questions, revised"}),
        ),
        (
            "care_directive",
            json!({"id": directive["id"], "version": directive["version"]}),
            json!({"body": "Synthetic text, revised"}),
        ),
    ] {
        let args = json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind, "op": "correct",
                          "target": target, "reason": "Synthetic", "fields": fields});
        let first = mcp.call("propose_change", args.clone()).await?.ok();
        accept(&w, &first).await?;
        // The same request again: its target is no longer current, and the answer is the stored one.
        let again = mcp.call("propose_change", args.clone()).await?.ok();
        assert_eq!(again["data"], first["data"], "{kind}");
        // A new request on the old version is stale.
        let mut fresh = args;
        fresh["request_id"] = json!(Uuid::new_v4());
        let stale = mcp.call("propose_change", fresh).await?.err();
        assert_eq!(stale["code"], "stale_version", "{kind}: {stale}");
    }
    Ok(())
}

#[tokio::test]
async fn a_new_appointment_link_must_be_current_when_proposed() -> R {
    let w = world().await?;
    let old = appointment(&w, "Synthetic review", &[]).await?;
    let mut conn = w.conn().await?;
    ownhealth_core::care_plans::supersede_appointment(
        &mut conn,
        old,
        &serde_json::from_value(json!({"profile_id": w.pid("alex"), "title": "Synthetic review",
                                       "starts_at": "2030-05-06T10:00:00+02:00"}))?,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        "person",
        "Moved",
        false,
    )
    .await?;
    drop(conn);
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let proposed = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "add",
                   "fields": {"kind": "visit_prep", "body": "Synthetic questions", "appointment_id": old.to_string()}}),
        )
        .await?
        .err();
    assert_eq!(proposed["code"], "unknown", "{proposed}");
    Ok(())
}

#[tokio::test]
async fn a_reviewer_must_see_the_appointment_a_correction_follows_to() -> R {
    use ownhealth_core::access::{scope_set, set_grant};
    let w = world().await?;
    let first = appointment(&w, "Synthetic review", &[]).await?;
    let note = person_note(
        &w,
        json!({"kind": "visit_prep", "body": "Synthetic questions", "appointment_id": first}),
    )
    .await?;
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let read = mcp
        .call("get_note", json!({"profile": "alex", "id": note.to_string()}))
        .await?
        .ok();
    // The appointment moves to a sensitive new version; the correction will follow the link there.
    let mut conn = w.conn().await?;
    let moved = ownhealth_core::care_plans::supersede_appointment(
        &mut conn,
        first,
        &serde_json::from_value(json!({"profile_id": w.pid("alex"), "title": "Synthetic review",
                                       "starts_at": "2030-05-05T10:00:00+02:00", "sensitivity": ["mental_health"]}))?,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        "person",
        "Moved",
        true,
    )
    .await?
    .id;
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
    drop(conn);
    let queued = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "correct",
                   "target": {"id": read["data"]["note"]["id"], "version": read["data"]["note"]["version"]},
                   "reason": "Synthetic", "fields": {"body": "Synthetic questions, revised"}}),
        )
        .await?
        .ok();
    let proposal: Uuid = queued["data"]["proposal_id"].as_str().context("proposal id")?.parse()?;
    let sam = Principal::session(w.user("sam"), w.family.household_id);
    let mut tx = w.db.pool.begin().await?;
    let refused = change::accept_queued(&mut tx, &w.rt, &sam, proposal, None).await;
    tx.rollback().await?;
    assert!(refused.is_err(), "a reviewer without sensitive access bound {moved}");
    // Alex sees the new version, so Alex may apply it.
    let applied = accept(&w, &queued).await?[0];
    let mut conn = w.conn().await?;
    let linked: Option<Uuid> = sqlx::query_scalar("select appointment_id from note where id = $1")
        .bind(applied)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(linked, Some(moved));
    Ok(())
}

#[tokio::test]
async fn note_and_directive_reads_audit_the_records_they_return() -> R {
    let w = world().await?;
    let note = person_note(&w, json!({"kind": "visit_prep", "body": "Synthetic questions"})).await?;
    let token = w.token(Tok::default()).await?;
    let mcp = w.connect(&token).await?;
    let added = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "care_directive", "op": "add",
                   "fields": {"title": "Synthetic preference", "body": "Synthetic text"}}),
        )
        .await?
        .ok();
    let directive = accept(&w, &added).await?[0];
    let listed = note_ids(&mcp.call("list_notes", json!({"profile": "alex"})).await?.ok());
    assert!(listed.contains(&note.to_string()), "{listed:?}");
    mcp.call("get_note", json!({"profile": "alex", "id": note.to_string()}))
        .await?
        .ok();
    mcp.call("list_care_directives", json!({"profile": "alex"})).await?.ok();
    let audits: Vec<(String, String, Vec<String>)> = sqlx::query_as(
        "select action, coalesce(resource_type, ''), coalesce(resource_ids, '{}') from audit_event
         where token_id = $1 and action in ('tools/call:list_notes', 'tools/call:get_note',
                                            'tools/call:list_care_directives') order by id",
    )
    .bind(w.token_id(&token).await?)
    .fetch_all(&w.db.pool)
    .await?;
    assert_eq!(
        audits,
        [
            ("tools/call:list_notes".into(), "note".into(), listed),
            ("tools/call:get_note".into(), "note".into(), vec![note.to_string()]),
            (
                "tools/call:list_care_directives".into(),
                "care_directive".into(),
                vec![directive.to_string()]
            ),
        ]
    );
    Ok(())
}

/// A note on a lab result is unknown to an agent without `read:labs` (#624): typed with the result, on the
/// corrected result, edited there, or added later. The same agent with `read:labs` reads each one.
#[tokio::test]
async fn an_agent_reads_a_note_on_a_value_only_with_access_to_the_value() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation, supersede_observation};

    let w = world().await?;
    let alex = w.pid("alex");
    let src = || SrcRef::New(manual(alex));
    let value = |value: &str| {
        obs(
            "Synthetic marker",
            value,
            Some("mg/dL"),
            "synthetic_noted",
            None,
            "2024-03-02",
        )
    };
    let mut conn = w.conn().await?;
    let first = commit_observation(
        &mut conn,
        &value("7").model(alex)?,
        &src(),
        CommitOptions::new("person"),
    )
    .await?;
    let mut on_values = Vec::new();
    let typed: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, author_kind, author_id, attach_to, body, src_id) \
         values ($1, 'note', 'person', $2, $3, 'Synthetic typed note', $3) returning id",
    )
    .bind(alex)
    .bind(w.user("alex"))
    .bind(&first.src_id)
    .fetch_one(&mut *conn)
    .await?;
    on_values.push(("typed", typed));
    let second = supersede_observation(
        &mut conn,
        first.id,
        &value("8").model(alex)?,
        &src(),
        "person",
        "typo",
        None,
    )
    .await?;
    drop(conn);
    for (step, attach_to) in [("on the old value", &first.src_id), ("added later", &second.src_id)] {
        let note = json!({"kind": "note", "body": format!("Synthetic note {step}"), "attach_to": attach_to});
        on_values.push((step, person_note(&w, note).await?));
    }
    let edited = correct_as_owner(&w, on_values[2].1, "Synthetic edited note", src()).await?;
    on_values.push(("edited", edited));
    let free = person_note(&w, json!({"kind": "note", "body": "Synthetic free note"})).await?;

    // a priority written on the value shows in the health status, and each note under its own source
    let mut conn = w.conn().await?;
    let own = ownhealth_core::provenance::ensure_src(&mut conn, &src(), Some(alex)).await?;
    let priority: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, author_kind, author_id, attach_to, body, effective_at, src_id) \
         values ($1, 'priorities', 'person', $2, $3, 'Synthetic priority words', now(), $4) returning id",
    )
    .bind(alex)
    .bind(w.user("alex"))
    .bind(&second.src_id)
    .bind(&own)
    .fetch_one(&mut *conn)
    .await?;
    drop(conn);
    on_values.push(("priority", priority));

    let mut wrong = Vec::new();
    for (may_read, granted) in [
        (false, scopes(&["read:records", "read:summary"])),
        (true, scopes(&["read:records", "read:summary", "read:labs"])),
    ] {
        let mcp = w
            .connect(
                &w.token(Tok {
                    scopes: granted,
                    ..Tok::default()
                })
                .await?,
            )
            .await?;
        let args = json!({"profile": "alex", "lifecycle": "all", "limit": 50});
        let listed = mcp.call("list_notes", args).await?.ok().to_string();
        for (step, id) in on_values.iter().copied().chain([("free", free)]) {
            let expected = may_read || step == "free";
            let read = mcp.call("get_note", json!({"profile": "alex", "id": id})).await?;
            if read.is_error == expected {
                wrong.push(format!("{step}: get_note, read:labs {may_read}"));
            }
            if listed.contains(&id.to_string()) != expected {
                wrong.push(format!("{step}: list_notes, read:labs {may_read}"));
            }
        }
        let source = mcp.call("get_source", json!({"src_id": own})).await?;
        if source.is_error == may_read {
            wrong.push(format!("get_source, read:labs {may_read}"));
        }
        let status = mcp.call("get_health_status", json!({"profile": "alex"})).await?.ok();
        if status.to_string().contains("Synthetic priority words") != may_read {
            wrong.push(format!("get_health_status, read:labs {may_read}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// An agent that sees an older current-state note written on a record can still propose an edit of it, and
/// the accepted version keeps the record (#624).
#[tokio::test]
async fn an_agent_edits_an_older_current_state_note_on_a_record() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};

    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    let value = obs(
        "Synthetic marker",
        "7",
        Some("mg/dL"),
        "synthetic_noted",
        None,
        "2024-03-02",
    );
    let src = SrcRef::New(manual(alex));
    let value = commit_observation(&mut conn, &value.model(alex)?, &src, CommitOptions::new("person")).await?;
    let state = person_note(&w, json!({"kind": "current_state", "body": "Synthetic state"})).await?;
    // as an older version stored it: clinical rows are immutable
    let mut tx = w.db.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update note set attach_to = $2 where id = $1")
        .bind(state)
        .bind(&value.src_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mcp = w.connect(&w.token(Tok::default()).await?).await?;
    let read = mcp
        .call("get_note", json!({"profile": "alex", "id": state}))
        .await?
        .ok();
    let note = &read["data"]["note"];
    let edit = json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "note", "op": "correct",
                      "target": {"id": note["id"], "version": note["version"]}, "reason": "Synthetic",
                      "fields": {"body": "Synthetic state, edited"}});
    let queued = mcp.call("propose_change", edit).await?.ok();
    let edited = accept(&w, &queued).await?[0];
    let (body, on): (String, Option<String>) = sqlx::query_as("select body, attach_to from note where id = $1")
        .bind(edited)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!((body.as_str(), on), ("Synthetic state, edited", Some(value.src_id)));
    Ok(())
}
