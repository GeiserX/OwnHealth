//! MCP read and propose for health log records (core-data-28 and core-data-29).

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

#[tokio::test]
async fn symptom_episodes_use_condition_handles_and_review_each_change() -> R {
    let w = world().await?;
    let token = w
        .token(Tok {
            identity_mode: "pseudonymous",
            ..Tok::default()
        })
        .await?;
    let mcp = w.connect(&token).await?;
    let condition = RecordIn::from_json(
        "condition",
        json!({"profile_id": w.pid("alex"), "text": "Synthetic condition", "sensitivity": ["mental_health"]}),
    )?;
    let mut conn = w.conn().await?;
    let condition_id = add_record(
        &mut conn,
        &condition,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        RecordOptions::new("person"),
    )
    .await?
    .id;
    drop(conn);
    let conditions = mcp
        .call("list_records", json!({"profile":"alex", "kind":"condition"}))
        .await?
        .ok();
    let handle = conditions["data"]["records"]
        .as_array()
        .context("conditions")?
        .iter()
        .find(|row| row["fields"]["text"]["text"] == "Synthetic condition")
        .context("condition")?["id"]
        .clone();
    assert_ne!(handle, json!(condition_id));
    let query = json!({"profile":"alex","kind":"symptom_episode"});
    let invalid = mcp
        .call(
            "propose_change",
            json!({
                "profile":"alex", "request_id":Uuid::new_v4(), "record_kind":"symptom_episode", "op":"add",
                "fields":{"symptom":"Headache", "started_on":"2026-03-02", "intensity":11}
            }),
        )
        .await?
        .err();
    assert!(
        invalid.to_string().contains("intensity") && invalid.to_string().contains("0 to 10"),
        "{invalid}"
    );
    let add = proposed(
        &mcp,
        json!({
            "profile":"alex", "request_id":Uuid::new_v4(), "record_kind":"symptom_episode", "op":"add",
            "fields":{"symptom":"Headache", "started_on":"2026-03-02", "condition_id":handle, "triggers":["Light"]}
        }),
    )
    .await?;
    let pending = mcp.call("list_records", query.clone()).await?.ok();
    assert_eq!(pending["data"]["records"], json!([]));
    accept(&w, add).await?;
    let listed = mcp.call("list_records", query.clone()).await?.ok();
    let row = &listed["data"]["records"][0];
    assert_eq!(row["fields"]["condition_id"], handle);
    assert_eq!(row["fields"]["symptom"]["text"], "Headache");
    assert_eq!(row["fields"]["triggers"][0]["text"], "Light");
    assert_eq!(row["fields"]["sensitivity"], json!(["mental_health"]));
    assert!(!row.to_string().contains(&condition_id.to_string()));
    let mut fix = json!({"profile":"alex","request_id":Uuid::new_v4(),"record_kind":"symptom_episode",
        "op":"correct","target":{"id":row["id"],"version":row["version"]},
        "reason":"Episode ended", "fields":{"ended_on":"2026-03-03"}});
    let first = proposed(&mcp, fix.clone()).await?;
    fix["request_id"] = json!(Uuid::new_v4());
    let competing = proposed(&mcp, fix).await?;
    accept(&w, first).await?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut tx = w.db.pool.begin().await?;
    let stale = change::accept_queued(&mut tx, &w.rt, &reviewer, competing, None)
        .await
        .expect_err("stale correction");
    assert!(matches!(stale, Fail::Tool(ref e) if e.code == "stale_version"));
    tx.rollback().await?;
    let timeline = json!({"profile":"alex","kinds":["symptom_episode"]});
    let events = mcp.call("get_timeline", timeline.clone()).await?.ok();
    let current = mcp.call("list_records", query.clone()).await?.ok();
    assert_eq!(
        events["data"]["events"][0]["record_id"],
        current["data"]["records"][0]["id"]
    );
    assert_eq!(events["data"]["events"][0]["end_date"], "2026-03-03");
    let narrow = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    assert_eq!(
        narrow.call("list_records", query).await?.ok()["data"]["records"],
        json!([])
    );
    assert_eq!(
        narrow.call("get_timeline", timeline).await?.ok()["data"]["events"],
        json!([])
    );
    Ok(())
}

#[tokio::test]
async fn a_condition_labelled_later_hides_its_episodes_from_get_timeline() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::records::supersede_record;
    let w = world().await?;
    let src = SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    let mut conn = w.conn().await?;
    let plain = RecordIn::from_json(
        "condition",
        json!({"profile_id": w.pid("alex"), "text": "Synthetic condition"}),
    )?;
    let condition = add_record(&mut conn, &plain, &src, RecordOptions::new("person"))
        .await?
        .id;
    let fields = json!({"symptom": "Headache", "started_on": "2026-03-02", "condition_id": condition});
    let opts = WriteOptions::new("person", true);
    log::add(
        &mut conn,
        kinds::SYMPTOM_EPISODE,
        w.pid("alex"),
        fields.as_object().context("fields")?,
        &[],
        &src,
        &opts,
    )
    .await?;
    let narrow = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let timeline = json!({"profile":"alex","kinds":["symptom_episode"]});
    let events = narrow.call("get_timeline", timeline.clone()).await?.ok();
    assert_eq!(
        events["data"]["events"].as_array().context("events")?.len(),
        1,
        "{events}"
    );
    let labelled = RecordIn::from_json(
        "condition",
        json!({"profile_id": w.pid("alex"), "text": "Synthetic condition", "sensitivity": ["mental_health"]}),
    )?;
    supersede_record(&mut conn, condition, &labelled, &src, "person", "label").await?;
    drop(conn);
    let query = json!({"profile":"alex","kind":"symptom_episode"});
    assert_eq!(
        narrow.call("list_records", query).await?.ok()["data"]["records"],
        json!([])
    );
    assert_eq!(
        narrow.call("get_timeline", timeline).await?.ok()["data"]["events"],
        json!([])
    );
    Ok(())
}

async fn log_dose(w: &World, linked: Uuid) -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    let mut conn = w.conn().await?;
    let raw = json!({"course_id":linked,"dose_state":"taken","occurred_at":"2026-03-02T08:00:00Z"});
    log::add(
        &mut conn,
        kinds::DOSE_EVENT,
        w.pid("alex"),
        raw.as_object().context("dose")?,
        &[],
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        &WriteOptions::new("person", true),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_withheld_course_source_hides_the_whole_dose() -> R {
    let w = world().await?;
    let mut conn = w.conn().await?;
    let med = RecordIn::from_json(
        "medication",
        json!({"profile_id": w.pid("alex"), "name":"Synthetic withheld"}),
    )?;
    let src = SrcIn {
        import_ref: Some("oura:synthetic".into()),
        ..SrcIn::new("device")
    };
    let hidden = add_record(&mut conn, &med, &SrcRef::New(src), RecordOptions::new("import")).await?;
    let mcp = w.connect(&w.tok_scopes(scopes(&["read:records"])).await?).await?;
    let meds = mcp
        .call("list_records", json!({"profile":"alex", "kind":"medication"}))
        .await?
        .ok();
    // The shared world also seeds a visible medication, so check names rather than an empty list.
    let names: Vec<&Value> = meds["data"]["records"]
        .as_array()
        .context("records")?
        .iter()
        .map(|r| &r["fields"]["name"]["text"])
        .collect();
    assert!(
        names.contains(&&json!("Atorvastatin 20 mg")),
        "the fixture's own medication stays visible: {meds}"
    );
    assert!(!names.contains(&&json!("Synthetic withheld")), "{meds}");
    log_dose(&w, hidden.id).await?;
    assert!(
        doses(&mcp).await?.is_empty(),
        "copied medicine and event must both be withheld"
    );
    Ok(())
}

#[tokio::test]
async fn later_course_labels_protect_existing_doses_and_pending_proposals() -> R {
    let w = world().await?;
    let v1 = course(&w, "Synthetic course", &[]).await?;
    log_dose(&w, v1).await?;
    let narrow = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let rows = doses(&narrow).await?;
    assert_eq!(rows.len(), 1);
    let pending = proposed(
        &narrow,
        json!({"profile":"alex", "request_id":Uuid::new_v4(), "record_kind":"dose_event",
        "op":"correct", "target":{"id":rows[0]["id"],"version":rows[0]["version"]},
        "reason":"time", "fields":{"occurred_at":"2026-03-02T08:15:00Z"}}),
    )
    .await?;
    let mut conn = w.conn().await?;
    let src = SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    let mut current = v1;
    for labels in [vec![], vec!["mental_health"]] {
        let med = RecordIn::from_json(
            "medication",
            json!({"profile_id":w.pid("alex"),"name":"Synthetic course",
            "sensitivity":labels}),
        )?;
        current = ownhealth_core::records::supersede_record(&mut conn, current, &med, &src, "person", "updated")
            .await?
            .id;
    }
    assert!(
        doses(&narrow).await?.is_empty(),
        "live labels apply across multiple successors"
    );
    let full = w.connect(&w.token(Tok::default()).await?).await?;
    let rows = doses(&full).await?;
    assert_eq!(rows[0]["fields"]["sensitivity"], json!(["mental_health"]));
    assert!(accept(&w, pending).await.is_err(), "proposer lost access");
    Ok(())
}

#[tokio::test]
async fn proposals_validate_course_copies_before_review() -> R {
    let w = world().await?;
    let linked = course(&w, &"x".repeat(501), &[]).await?;
    let full = w.connect(&w.token(Tok::default()).await?).await?;
    let mut draft = json!({"profile":"alex","request_id":Uuid::new_v4(),"op":"add","record_kind":"dose_event",
        "fields":{"course_id":linked,"dose_state":"taken","occurred_at":"2026-03-02T08:00:00Z"}});
    let err = full.call("propose_change", draft.clone()).await?.err();
    assert!(
        err.to_string().contains("medicine") && err.to_string().contains("500"),
        "{err}"
    );
    draft["request_id"] = json!(Uuid::new_v4());
    draft["fields"]["medicine"] = json!("Synthetic short name");
    accept(&w, proposed(&full, draft).await?).await?;
    assert_eq!(
        doses(&full).await?[0]["fields"]["medicine"]["text"],
        "Synthetic short name"
    );
    Ok(())
}

#[tokio::test]
async fn proposal_evidence_protects_doses_citations_and_manual_corrections() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    let w = world().await?;
    let mut conn = w.conn().await?;
    let pid = w.pid("alex");
    let proof = add_obs(
        &mut conn,
        pid,
        obs("Synthetic value", "1", None, "synthetic", None, "2026-03-02").sensitive("mental_health"),
        None,
    )
    .await?;
    let full = w.connect(&w.token(Tok::default()).await?).await?;
    let narrow = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let draft = json!({"profile":"alex","request_id":Uuid::new_v4(),"op":"add","record_kind":"dose_event","based_on":[proof],
        "fields":{"medicine":"Synthetic dose","dose_state":"taken","occurred_at":"2026-03-02T08:00:00Z","note":"Synthetic private note"}});
    let ids = accept(&w, proposed(&full, draft).await?).await?;
    let rows = doses(&full).await?;
    assert_eq!(rows[0]["based_on"], json!([proof]));
    let source = json!({"src_id":rows[0]["src"]});
    let detail = full.call("get_source", source.clone()).await?.ok();
    assert_eq!(detail["data"]["printed"]["name"]["text"], "Synthetic dose", "{detail}");
    assert!(doses(&narrow).await?.is_empty());
    assert_eq!(narrow.call("get_source", source).await?.err()["code"], "unknown");
    let src = SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    let opts = WriteOptions::new("person", true);
    log::correct(
        &mut conn,
        kinds::DOSE_EVENT,
        pid,
        ids[0],
        json!({"route":"oral"}).as_object().context("patch")?,
        None,
        &src,
        &opts,
        "route",
    )
    .await?;
    assert!(doses(&narrow).await?.is_empty());
    let rows = doses(&full).await?;
    assert!(
        rows[0]["based_on"]
            .as_array()
            .context("sources")?
            .contains(&json!(proof))
    );
    Ok(())
}

#[tokio::test]
async fn sensitive_counts_exclude_an_unreadable_import_even_after_a_manual_edit() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    let w = world().await?;
    let mut conn = w.conn().await?;
    let pid = w.pid("alex");
    let bytes = b"Synthetic import";
    let sha = w.rt.blobs.put_bytes(BlobOwner::Reference, bytes)?;
    let doc = NewDocument::upload(w.family.household_id, Some(pid), &sha, "text/plain", bytes.len() as i64);
    let doc = create_document(&mut conn, &doc).await?.id;
    sqlx::query("update document set doc_type='other',flags='{\"sensitive\":true}' where id=$1")
        .bind(doc)
        .execute(&mut *conn)
        .await?;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(pid),
        document_id: Some(doc),
        import_ref: Some("bundle/MedicationAdministration/dose".into()),
        ..SrcIn::new("fhir_import")
    });
    let src = SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    let opts = WriteOptions::new("person", true);
    let spec = kinds::DOSE_EVENT;
    let raw = json!({"medicine":"Synthetic dose","dose_state":"taken","occurred_at":"2026-03-02T08:00:00Z"});
    let fields = raw.as_object().context("dose")?;
    let dose = log::add(&mut conn, spec, pid, fields, &[], &imported, &opts).await?;
    log::correct(
        &mut conn,
        spec,
        pid,
        dose.id,
        json!({"note":"edited"}).as_object().context("patch")?,
        None,
        &src,
        &opts,
        "note",
    )
    .await?;
    log::add(&mut conn, spec, pid, fields, &["mental_health".into()], &src, &opts).await?;
    let public = log::add(&mut conn, spec, pid, fields, &[], &src, &opts).await?;
    let narrow = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let ans = narrow
        .call("list_records", json!({"profile":"alex","kind":"dose_event"}))
        .await?
        .ok();
    assert_eq!(ans["data"]["records"].as_array().context("records")?.len(), 1, "{ans}");
    assert_eq!(ans["data"]["records"][0]["id"], json!(public.id));
    assert_eq!(ans["withheld"]["sensitive"], 1, "{ans}");
    Ok(())
}
