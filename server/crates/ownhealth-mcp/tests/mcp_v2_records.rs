mod common;

use common::*;
use ownhealth_core::access::Principal;
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};
use ownhealth_mcp::tools::change;
use serde_json::{Value, json};
use uuid::Uuid;

#[tokio::test]
async fn wearable_provider_policy_precedes_paging_targeting_and_source_submission() -> R {
    let w = world().await?;
    let plain = w
        .token(Tok {
            scopes: scopes(&["read:wearables", "write:propose"]),
            ..Tok::default()
        })
        .await?;
    let mcp = w.connect(&plain).await?;
    let mut conn = w.conn().await?;
    let mut rows = Vec::new();
    for (provider, marker) in [("polar", "Synthetic permitted"), ("oura", "Synthetic withheld")] {
        let row = ObservationIn::from_json(json!({
            "profile_id": w.pid("alex"), "category": "activity", "source_kind": "device",
            "printed_name": marker, "printed_value": "8", "alias_group": "synthetic_steps",
            "derivation_version": "test", "effective_at": "2024-02-03T12:00:00Z"
        }))?;
        let source = SrcIn {
            import_ref: Some(format!("{provider}:synthetic")),
            ..SrcIn::new("device")
        };
        rows.push(commit_observation(&mut conn, &row, &SrcRef::New(source), CommitOptions::new("import")).await?);
    }

    let list = json!({
        "profile": "alex", "kind": "observation", "from": "2024-02-03", "to": "2024-02-03", "limit": 1
    });
    let result = mcp.call("list_records", list.clone()).await?.ok();
    let shown = &result["data"]["records"][0];
    assert_eq!(shown["id"], json!(rows[0].id));
    assert!(result["next_cursor"].is_null());
    assert!(!result.to_string().contains("Synthetic withheld"));

    let hidden = mcp
        .call(
            "list_records",
            json!({
                "profile": "alex", "kind": "observation", "id": rows[1].id
            }),
        )
        .await?;
    assert_eq!(hidden.err()["code"], "unknown");
    let citation = mcp.call("get_source", json!({"src_id": rows[1].src_id})).await?;
    assert_eq!(citation.err()["code"], "unknown");
    let mut patch = json!({
        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
        "target": {"id": rows[1].id, "version": "different-revision"}, "reason": "Synthetic correction",
        "fields": {"value": "12"},
    });
    assert_eq!(
        mcp.call("propose_change", patch.clone()).await?.err()["code"],
        "unknown"
    );

    patch["target"] = json!({"id": shown["id"], "version": shown["version"]});
    patch["based_on"] = json!([rows[1].src_id]);
    assert_eq!(
        mcp.call("propose_change", patch.clone()).await?.err()["code"],
        "unknown"
    );
    let patch = json!({
        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
        "target": {"id": shown["id"], "version": shown["version"]}, "reason": "Synthetic correction",
        "fields": {"value": "12"}
    });
    let queued = mcp.call("propose_change", patch).await?.ok();
    let item_id: Uuid = serde_json::from_value(queued["data"]["proposal_id"].clone())?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut tx = w.db.pool.begin().await?;
    let result = change::accept_queued(&mut tx, &w.rt, &reviewer, item_id, None)
        .await
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    tx.commit().await?;
    let corrected = mcp.call("list_records", list).await?.ok();
    assert_eq!(corrected["data"]["records"][0]["id"], json!(result[0]));
    assert_eq!(corrected["data"]["records"][0]["fields"]["value"]["text"], "12");
    assert_eq!(
        sqlx::query_scalar::<_, String>("select src_id from observation_link where observation_id = $1")
            .bind(result[0])
            .fetch_one(&mut *conn)
            .await?,
        rows[0].src_id
    );
    Ok(())
}

async fn observation(
    w: &World,
    fields: serde_json::Value,
    source: SrcIn,
) -> anyhow::Result<ownhealth_core::observations::Committed> {
    let mut row = json!({
        "profile_id": w.pid("alex"), "category": "vital-signs", "source_kind": "self_reported",
        "printed_name": "Synthetic measurement", "printed_value": "7", "alias_group": "synthetic",
        "derivation_version": "test", "effective_at": "2024-03-02T12:00:00Z"
    });
    row.as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("observation object"))?
        .extend(serde_json::from_value::<serde_json::Map<String, serde_json::Value>>(
            fields,
        )?);
    let row = ObservationIn::from_json(row)?;
    let mut conn = w.conn().await?;
    Ok(commit_observation(&mut conn, &row, &SrcRef::New(source), CommitOptions::new("person")).await?)
}

/// A correction as an agent sends it: target and, for a note change, the note it read, from list_records.
async fn propose_correction(mcp: &Client, id: Uuid, mut fields: serde_json::Value) -> anyhow::Result<ToolRes> {
    let listed = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "observation", "id": id}),
        )
        .await?
        .ok();
    let row = &listed["data"]["records"][0];
    if fields.get("note").is_some() && fields.get("note_id").is_none() && !row["fields"]["note_id"].is_null() {
        fields["note_id"] = row["fields"]["note_id"].clone();
    }
    mcp.call(
        "propose_change",
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
            "target": {"id": row["id"], "version": row["version"]}, "reason": "Synthetic correction",
            "fields": fields,
        }),
    )
    .await
}

async fn accept_correction(w: &World, queued: serde_json::Value) -> anyhow::Result<Uuid> {
    let id = serde_json::from_value(queued["data"]["proposal_id"].clone())?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut tx = w.db.pool.begin().await?;
    let results = change::accept_queued(&mut tx, &w.rt, &reviewer, id, None)
        .await
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    tx.commit().await?;
    results
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("corrected record"))
}

async fn store_payload(w: &World, proposal: Uuid, payload: &Value) -> R {
    sqlx::query("update review_item set payload = $2 where id = $1")
        .bind(proposal)
        .bind(payload)
        .execute(&w.db.pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn observation_audit_categories_follow_the_final_page() -> R {
    let w = world().await?;
    let plain = w.tok().await?;
    let mcp = w.connect(&plain).await?;
    let lab = observation(
        &w,
        json!({
            "category": "laboratory", "effective_at": "2024-03-01T12:00:00Z"
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    for n in 0..25 {
        observation(
            &w,
            json!({
                "printed_name": format!("Synthetic measurement {n} {}", "m".repeat(500)),
                "printed_value": "7".repeat(300),
                "alias_group": format!("synthetic_{n}"),
            }),
            SrcIn::manual(Some(w.user("alex"))),
        )
        .await?;
    }
    let mut conn = w.conn().await?;
    let token = w.token_id(&plain).await?;
    let query = "select args_summary, resource_ids from audit_event where token_id = $1 and tool = 'list_records' order by id desc limit 1";
    let page = mcp
        .call(
            "list_records",
            json!({
                "profile": "alex", "kind": "observation", "from": "2024-03-01", "to": "2024-03-02", "limit": 100
            }),
        )
        .await?
        .ok();
    assert_eq!(page["budget"]["truncated"], true);
    let rows = page["data"]["records"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("records"))?;
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|row| row["fields"]["category"] == "vital"));
    let (summary, ids): (String, Vec<String>) = sqlx::query_as(query).bind(token).fetch_one(&mut *conn).await?;
    assert_eq!(ids.len(), rows.len());
    assert!(summary.ends_with(" categories=vital"), "{summary}");

    let page = mcp
        .call(
            "list_records",
            json!({
                "profile": "alex", "kind": "observation", "from": "2024-03-01", "to": "2024-03-01"
            }),
        )
        .await?
        .ok();
    assert_eq!(page["data"]["records"][0]["id"], json!(lab.id));
    let (summary, ids): (String, Vec<String>) = sqlx::query_as(query).bind(token).fetch_one(&mut *conn).await?;
    assert_eq!(ids, vec![lab.id.to_string()]);
    assert!(summary.ends_with(" categories=lab"), "{summary}");
    Ok(())
}

async fn clinical_record(w: &World, kind: &str, fields: serde_json::Value) -> anyhow::Result<Uuid> {
    let source = SrcIn::manual(Some(w.user("alex")));
    Ok(clinical_record_with_source(w, kind, fields, source).await?.0)
}

async fn clinical_record_with_source(
    w: &World,
    kind: &str,
    fields: Value,
    source: SrcIn,
) -> anyhow::Result<(Uuid, String)> {
    use ownhealth_core::records::{RecordOptions, add_record, prepare_record_patch};
    let fields = serde_json::from_value(fields)?;
    let record = prepare_record_patch(kind, w.pid("alex"), None, &fields)?;
    let mut conn = w.conn().await?;
    let saved = add_record(&mut conn, &record, &SrcRef::New(source), RecordOptions::new("person")).await?;
    Ok((saved.id, saved.src_id))
}

/// `list_records` says which drug a medicine is by the rule of the drug check (#525), on the records the
/// token can read and on no other.
#[tokio::test]
async fn a_listed_medicine_names_its_drug_and_a_code_that_disagrees() -> R {
    let w = world().await?;
    let coded = |name: &str, code: &str| json!({"name": name, "code_system": "rxnorm", "code": code});
    let conflict = json!({"drug": "simvastatin", "conflict": {"code_drug": "simvastatin", "text_drug": "warfarin"}});
    let plain = json!({"drug": "simvastatin", "conflict": null});
    let mcp = w.connect(&w.tok_scopes(scopes(&["read:records"])).await?).await?;
    let mut supplement = coded("Aldocumar", "36567");
    supplement["kind"] = json!("supplement");
    for (fields, want) in [
        (coded("Aldocumar", "36567"), Some(&conflict)),
        (supplement, Some(&conflict)),
        (coded("Zorvexil", "36567"), Some(&plain)),
        (json!({"name": "Zocor"}), Some(&plain)),
        (json!({"name": "Zorvexil"}), None),
    ] {
        let id = clinical_record(&w, "medication", fields.clone()).await?;
        let page = mcp
            .call(
                "list_records",
                json!({"profile": "alex", "kind": "medication", "id": id}),
            )
            .await?
            .ok();
        let row = &page["data"]["records"][0];
        assert_eq!(row["fields"].get("drug_identity"), want, "{fields}: {row}");
    }
    // a sensitive record stays hidden from this token, and so do both of its drugs
    let mut hidden = coded("Plavix", "11289");
    hidden["sensitivity"] = json!(["mental_health"]);
    let hidden = clinical_record(&w, "medication", hidden).await?;
    let list = json!({"profile": "alex", "kind": "medication"});
    let page = mcp.call("list_records", list.clone()).await?.ok();
    assert!(!page.to_string().contains("clopidogrel"), "{page}");
    let mut one = list.clone();
    one["id"] = json!(hidden);
    assert_eq!(mcp.call("list_records", one).await?.err()["code"], "unknown");
    // nor does another kind of record get the field
    let condition = clinical_record(&w, "condition", json!({"text": "Simvastatin"})).await?;
    let page = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "condition", "id": condition}),
        )
        .await?
        .ok();
    assert!(
        page["data"]["records"][0]["fields"].get("drug_identity").is_none(),
        "{page}"
    );
    Ok(())
}

/// A rename drops the old codes and ingredient. The card says so, and after approval the medicine is the
/// drug of its new name (#525).
#[tokio::test]
async fn a_proposed_rename_shows_the_identity_it_removes() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let stored = json!({"name": "Zocor", "ingredient": "simvastatin", "code_system": "rxnorm", "code": "36567"});
    let all = json!({"code": null, "code_system": null, "ingredient": null});
    for (extra, cleared, conflict) in [
        (json!({}), all, Value::Null),
        // the agent repeats the code: it stays, and the medicine shows that code and name differ
        (
            json!({"code_system": "rxnorm", "code": "36567"}),
            json!({"ingredient": null}),
            json!({"code_drug": "simvastatin", "text_drug": "warfarin"}),
        ),
    ] {
        let id = clinical_record(&w, "medication", stored.clone()).await?;
        let list = |id: Uuid| json!({"profile": "alex", "kind": "medication", "id": id});
        let row = mcp.call("list_records", list(id)).await?.ok()["data"]["records"][0].clone();
        let mut fields = extra;
        fields["name"] = json!("Warfarin");
        let queued = mcp
            .call(
                "propose_change",
                json!({
                    "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "medication", "op": "correct",
                    "target": {"id": row["id"], "version": row["version"]}, "reason": "Synthetic rename",
                    "fields": fields,
                }),
            )
            .await?
            .ok();
        let proposal: Uuid = serde_json::from_value(queued["data"]["proposal_id"].clone())?;
        let payload: Value = sqlx::query_scalar("select payload from review_item where id = $1")
            .bind(proposal)
            .fetch_one(&w.db.pool)
            .await?;
        assert_eq!(payload["next_fields"], cleared, "{payload}");
        assert_eq!(payload["previous_fields"]["ingredient"], "simvastatin", "{payload}");
        // a proposal queued before the card showed it is refused, and nothing changes
        let mut old = payload.clone();
        if let Some(fields) = old.as_object_mut() {
            fields.shift_remove("next_fields");
        }
        store_payload(&w, proposal, &old).await?;
        let refused = accept_correction(&w, queued.clone()).await.err().map(|e| e.to_string());
        assert!(
            refused
                .as_deref()
                .is_some_and(|e| e.contains("that the new name removes")),
            "{refused:?}"
        );
        let same = mcp.call("list_records", list(id)).await?.ok()["data"]["records"][0].clone();
        assert_eq!(same["fields"]["name"]["text"], "Zocor", "{same}");
        store_payload(&w, proposal, &payload).await?;
        let saved = accept_correction(&w, queued).await?;
        let now = mcp.call("list_records", list(saved)).await?.ok()["data"]["records"][0].clone();
        assert!(now["fields"].get("ingredient").is_none(), "{now}");
        let identity = &now["fields"]["drug_identity"];
        assert_eq!(identity["conflict"], conflict, "{now}");
        let drug = if conflict.is_null() { "warfarin" } else { "simvastatin" };
        assert_eq!(identity["drug"], drug, "{now}");
    }
    Ok(())
}

#[tokio::test]
async fn undated_procedure_is_visible_only_without_a_date_filter() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let id = clinical_record(&w, "procedure", json!({"text": "Synthetic undated procedure"})).await?;
    let list = json!({"profile": "alex", "kind": "procedure", "id": id});
    let page = mcp.call("list_records", list.clone()).await?.ok();
    let row = &page["data"]["records"][0];
    assert_eq!(row["id"], json!(id));
    let recorded = row["recorded_at"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("recorded_at"))?;
    let date = chrono::DateTime::parse_from_rfc3339(recorded)?.date_naive();
    let mut bounded = list;
    bounded["from"] = json!(date);
    bounded["to"] = json!(date);
    assert_eq!(mcp.call("list_records", bounded).await?.err()["code"], "unknown");
    Ok(())
}

#[tokio::test]
async fn medication_label_added_after_the_cursor_is_absent_from_its_page() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let first = clinical_record(&w, "medication", json!({"name": "Synthetic older medication"})).await?;
    let second = clinical_record(&w, "medication", json!({"name": "Synthetic newer medication"})).await?;
    let list = json!({"profile": "alex", "kind": "medication", "limit": 1});
    let page = mcp.call("list_records", list.clone()).await?.ok();
    assert_eq!(page["data"]["records"][0]["id"], json!(second));
    assert!(page["next_cursor"].is_string());
    let mut conn = w.conn().await?;
    ownhealth_core::records::add_label(&mut conn, first, w.doc_id).await?;
    let mut continued = list;
    continued["cursor"] = page["next_cursor"].clone();
    let page = mcp.call("list_records", continued).await?.ok();
    assert_eq!(page["data"]["records"][0]["id"], json!(first));
    assert!(page["data"]["records"][0]["fields"].get("label_document_ids").is_none());
    let fresh = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "medication", "id": first}),
        )
        .await?
        .ok();
    assert_eq!(
        fresh["data"]["records"][0]["fields"]["label_document_ids"],
        json!([w.doc_id])
    );
    Ok(())
}

#[tokio::test]
async fn accepted_browser_corrections_keep_the_documentless_provider() -> R {
    use ownhealth_core::observations::{EffectiveTiming, correct_observation, get_observation};
    let w = world().await?;
    let plain = w.tok_scopes(scopes(&["read:wearables", "write:propose"])).await?;
    let mcp = w.connect(&plain).await?;
    let seed = ObservationIn::from_json(json!({
        "profile_id": w.pid("alex"), "category": "activity", "source_kind": "device",
        "printed_name": "Synthetic device measurement", "printed_value": "8", "alias_group": "synthetic_device",
        "derivation_version": "test", "effective_at": "2024-02-03T12:00:00Z",
    }))?;
    let mut conn = w.conn().await?;
    let original = commit_observation(
        &mut conn,
        &seed,
        &SrcRef::New(SrcIn {
            import_ref: Some("polar:synthetic".into()),
            ..SrcIn::new("device")
        }),
        CommitOptions::new("import"),
    )
    .await?;
    let previous = get_observation(&mut conn, original.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("seed"))?;
    let timing = EffectiveTiming::unspecified(seed.effective_at);
    let replacement = correct_observation(
        &mut conn,
        &previous,
        seed,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        "Synthetic browser correction",
        w.user("alex"),
        &timing,
    )
    .await?;
    let page = mcp
        .call(
            "list_records",
            json!({
                "profile": "alex", "kind": "observation", "from": "2024-02-03", "to": "2024-02-03"
            }),
        )
        .await?
        .ok();
    assert_eq!(page["data"]["records"][0]["id"], json!(replacement.id));
    let queued = propose_correction(&mcp, replacement.id, json!({"value": "9"}))
        .await?
        .ok();
    let saved = accept_correction(&w, queued).await?;
    let page = mcp
        .call(
            "list_records",
            json!({
                "profile": "alex", "kind": "observation", "from": "2024-02-03", "to": "2024-02-03"
            }),
        )
        .await?
        .ok();
    assert_eq!(page["data"]["records"][0]["id"], json!(saved));
    Ok(())
}

#[tokio::test]
async fn medication_label_proposals_store_document_review_context() -> R {
    use ownhealth_core::{access::effective_permission, review::get_item};
    use ownhealth_mcp::review_shown::opens_document;
    let w = world().await?;
    sqlx::query("update document set doc_type = 'lab_report' where id = $1")
        .bind(w.doc_id)
        .execute(&w.db.pool)
        .await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let queued = mcp
        .call(
            "propose_change",
            json!({
                "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "medication", "op": "add",
                "fields": {"name": "Synthetic medicine", "label_document_id": w.doc_id}
            }),
        )
        .await?
        .ok();
    let mut conn = w.conn().await?;
    let id = serde_json::from_value(queued["data"]["proposal_id"].clone())?;
    let item = get_item(&mut conn, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("review item"))?;
    assert_eq!(item.context_documents, Some(vec![w.doc_id]));
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mut permission = effective_permission(&mut conn, &owner, w.pid("alex")).await?;
    assert!(opens_document(&mut conn, &item, &permission).await?);
    permission.scopes.remove("read:labs");
    permission.own_scopes.remove("read:labs");
    assert!(!opens_document(&mut conn, &item, &permission).await?);
    Ok(())
}

#[tokio::test]
async fn observation_corrections_keep_the_stored_number_across_locales() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let lab = observation(
        &w,
        json!({
            "printed_name": "Glucosa", "printed_value": "1,200", "printed_unit": "mg/dL",
            "value_num": "1.2", "value_canonical": "1.2", "unit_canonical": "mg/dL",
            "printed_ref_range": "0,500 - 3,500", "ref_low": "0.5", "ref_high": "3.5",
            "category": "laboratory", "source_kind": "clinical"
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, lab.id, json!({"note": "Synthetic note"}))
        .await?
        .ok();
    let saved = accept_correction(&w, queued).await?;
    let mut conn = w.conn().await?;
    let saved = get_observation(&mut conn, saved)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected lab"))?;
    assert_eq!(saved.printed_value, "1,200");
    assert_eq!(
        saved.value_num.map(|n| n.normalize().to_string()).as_deref(),
        Some("1.2")
    );
    assert_eq!(
        saved.value_canonical.map(|n| n.normalize().to_string()).as_deref(),
        Some("1.2")
    );

    let queued = propose_correction(&mcp, saved.id, json!({"unit": "mmol/L"}))
        .await?
        .ok();
    let edited = accept_correction(&w, queued).await?;
    let edited = get_observation(&mut conn, edited)
        .await?
        .ok_or_else(|| anyhow::anyhow!("edited unit"))?;
    assert_eq!(edited.printed_unit.as_deref(), Some("mmol/L"));
    assert_eq!(edited.value_num, saved.value_num);
    // the mg/dL bounds never judge a value in mmol/L, and `0,500 - 3,500` reads the same in either
    // unit, so the corrected row is unassessed
    assert_eq!((edited.ref_low, edited.ref_high), (None, None));
    assert_eq!(edited.interpretation, None);
    Ok(())
}

#[tokio::test]
async fn imported_observation_cannot_be_converted_to_a_survey() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let vital = observation(
        &w,
        json!({"source_kind": "clinical"}),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let response = propose_correction(
        &mcp,
        vital.id,
        json!({
            "category": "vital", "loinc": "72166-2", "value": "never", "value_code": "266919005"
        }),
    )
    .await?;
    assert_eq!(response.err()["code"], "bad_input");
    Ok(())
}

#[tokio::test]
async fn observation_value_correction_recomputes_ordinal_code() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let ordinal = observation(
        &w,
        json!({
            "category": "laboratory", "source_kind": "clinical", "printed_value": "negative",
            "value_text": "negative", "value_code": "negative"
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let proposed = propose_correction(&mcp, ordinal.id, json!({"value": "positive"}))
        .await?
        .ok();
    let saved = accept_correction(&w, proposed).await?;
    let mut conn = w.conn().await?;
    let corrected = get_observation(&mut conn, saved)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected ordinal"))?;
    assert_eq!(corrected.printed_value, "positive");
    assert_eq!(corrected.value_text.as_deref(), Some("positive"));
    assert_eq!(corrected.value_code.as_deref(), Some("positive"));
    let coded = mcp
        .call(
            "propose_change",
            json!({
                "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "add",
                "fields": {
                    "name": "Smoking status", "value": "never", "category": "vital", "loinc": "72166-2",
                    "value_code": "266919005", "timing": {"date": "2024-03-03"}
                }
            }),
        )
        .await?
        .ok();
    let coded = accept_correction(&w, coded).await?;
    for fields in [
        json!({"value": "former"}),
        json!({"value": "former", "value_code": "266919005"}),
        json!({"value": "positive", "value_code": "positive"}),
    ] {
        assert_eq!(
            propose_correction(&mcp, coded, fields).await?.err()["code"],
            "bad_input"
        );
    }
    let queued = propose_correction(&mcp, coded, json!({"value": "former", "value_code": "8517006"}))
        .await?
        .ok();
    let saved = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut conn, saved)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected coded result"))?;
    assert_eq!(saved.category, "survey");
    assert_eq!(saved.value_code.as_deref(), Some("8517006"));
    Ok(())
}

#[tokio::test]
async fn copied_journal_note_keeps_provenance_on_a_distinct_source() -> R {
    let w = world().await?;
    let mcp = w
        .connect(&w.tok_scopes(scopes(&["read:vitals", "write:propose"])).await?)
        .await?;
    let original = observation(&w, json!({}), SrcIn::manual(Some(w.user("alex")))).await?;
    let mut conn = w.conn().await?;
    sqlx::query(
        "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, effective_at, src_id, sensitivity) \
         values ($1, 'journal', 'person', $2, 'es', $3, 'Synthetic journal', now(), $3, array['mental_health'])",
    )
    .bind(w.pid("alex")).bind(w.user("alex")).bind(&original.src_id).execute(&mut *conn).await?;
    let queued = propose_correction(&mcp, original.id, json!({"value": "8"})).await?.ok();
    let saved = accept_correction(&w, queued).await?;
    let copied: (String, String, Option<Uuid>, Vec<String>) = sqlx::query_as(
        "select n.src_id, s.kind, s.actor_id, n.sensitivity from note n join src s on s.id = n.src_id \
         join observation o on o.src_id = n.attach_to where o.id = $1",
    )
    .bind(saved)
    .fetch_one(&mut *conn)
    .await?;
    assert_ne!(copied.0, original.src_id);
    assert_eq!(copied.1, "manual");
    assert_eq!(copied.2, Some(w.user("alex")));
    assert_eq!(copied.3, vec!["mental_health"]);
    let history = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "observation", "id": original.id, "lifecycle": "history"}),
        )
        .await?
        .ok();
    assert_eq!(history["data"]["records"][0]["src"], json!(original.src_id));
    Ok(())
}

#[tokio::test]
async fn a_code_only_ordinal_correction_repairs_the_stored_code() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let original = observation(
        &w,
        json!({
            "category": "laboratory", "source_kind": "clinical", "printed_value": "positive",
            "value_text": "positive", "value_code": "negative", "printed_ref_range": "negative",
            "interpretation": "N",
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, original.id, json!({"value_code": "positive"}))
        .await?
        .ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected ordinal"))?;
    assert_eq!(saved.printed_value, "positive");
    assert_eq!(saved.value_code.as_deref(), Some("positive"));
    assert_eq!(saved.interpretation.as_deref(), Some("A"));
    Ok(())
}

#[tokio::test]
async fn a_cross_locale_correction_keeps_reference_bound_inclusivity() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    for (printed_range, interpret) in [("< 1,200", "H"), ("<= 1,200", "N")] {
        let original = observation(
            &w,
            json!({
                "category": "laboratory", "source_kind": "clinical",
                "printed_name": "Glucosa", "printed_value": "1,200", "printed_unit": "mg/dL",
                "value_num": "1.2", "loinc": "2345-7", "interpretation": interpret,
                "ref_high": "1.2", "printed_ref_range": printed_range,
            }),
            SrcIn::manual(Some(w.user("alex"))),
        )
        .await?;
        let queued = propose_correction(&mcp, original.id, json!({"name": "Glucose"}))
            .await?
            .ok();
        let id = accept_correction(&w, queued).await?;
        let saved = get_observation(&mut *w.conn().await?, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("corrected measurement"))?;
        assert_eq!(
            saved.ref_high.map(|v| v.normalize().to_string()).as_deref(),
            Some("1.2")
        );
        assert_eq!(saved.interpretation.as_deref(), Some(interpret), "{printed_range}");
    }
    Ok(())
}

async fn synthetic_document(w: &World, kind: &str, flags: Value) -> anyhow::Result<Uuid> {
    synthetic_document_marked(w, kind, flags, "").await
}

async fn synthetic_document_marked(w: &World, kind: &str, flags: Value, marker: &str) -> anyhow::Result<Uuid> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let bytes = format!("Synthetic {kind} document{marker}");
    let sha = w.rt.blobs.put_bytes(BlobOwner::Reference, bytes.as_bytes())?;
    let document = NewDocument::upload(
        w.family.household_id,
        Some(w.pid("alex")),
        &sha,
        "text/plain",
        bytes.len() as i64,
    );
    let id = create_document(&mut *w.conn().await?, &document).await?.id;
    sqlx::query("update document set doc_type = $1, flags = $2 where id = $3")
        .bind(kind)
        .bind(flags)
        .bind(id)
        .execute(&w.db.pool)
        .await?;
    Ok(id)
}

async fn attach_journal(w: &World, attach_to: &str, body: &str, source: Option<SrcRef>, sensitive: bool) -> R {
    let mut conn = w.conn().await?;
    let src = if let Some(source) = source {
        Some(ensure_src(&mut conn, &source, Some(w.pid("alex"))).await?)
    } else {
        None
    };
    let sensitivity = if sensitive { vec!["mental_health"] } else { vec![] };
    sqlx::query(
        "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, effective_at, src_id, sensitivity) \
         values ($1, 'journal', 'person', $2, 'en', $3, $4, now(), $5, $6)",
    )
    .bind(w.pid("alex"))
    .bind(w.user("alex"))
    .bind(attach_to)
    .bind(body)
    .bind(src)
    .bind(sensitivity)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

fn listed_fields(result: &ToolRes) -> Value {
    let response = result.ok();
    assert_eq!(response["data"]["records"].as_array().map(Vec::len), Some(1));
    response["data"]["records"][0]["fields"].clone()
}

#[tokio::test]
async fn clearing_medication_labels_ignores_hidden_links() -> R {
    use ownhealth_core::records::{add_label, labels_of};

    let w = world().await?;
    let mut conn = w.conn().await?;
    let hidden_label = synthetic_document(&w, "lab_report", json!({})).await?;
    let visible_label = synthetic_document(&w, "other", json!({})).await?;
    let plain = clinical_record(&w, "medication", json!({"name": "Synthetic plain medicine"})).await?;
    let hidden = clinical_record(&w, "medication", json!({"name": "Synthetic linked medicine"})).await?;
    add_label(&mut conn, hidden, hidden_label).await?;
    let mut outcomes = Vec::new();
    for id in [plain, hidden] {
        let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
        w.set_limit(&token, "proposals_per_day", 1).await?;
        let mcp = w.connect(&token).await?;
        let listed = mcp
            .call(
                "list_records",
                json!({"profile": "alex", "kind": "medication", "id": id}),
            )
            .await?;
        assert!(listed_fields(&listed).get("label_document_ids").is_none());
        let row = &listed.ok()["data"]["records"][0];
        let mut patch = json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "medication", "op": "correct",
            "target": {"id": id, "version": "different-revision"}, "reason": "Synthetic correction",
            "fields": {"label_document_id": null},
        });
        let stale = mcp.call("propose_change", patch.clone()).await?.err();
        assert_eq!(stale["code"], "stale_version", "{stale}");
        patch["target"]["version"] = row["version"].clone();
        let queued = mcp.call("propose_change", patch.clone()).await?.ok();
        assert_eq!(queued["data"]["status"], "queued_for_review");
        let replayed = mcp.call("propose_change", patch.clone()).await?.ok();
        assert_eq!(queued["data"], replayed["data"]);
        patch["request_id"] = json!(Uuid::new_v4());
        let capped = mcp.call("propose_change", patch).await?.err();
        assert_eq!(capped["code"], "propose_cap");

        let token_id = w.token_id(&token).await?;
        let proposals: i64 = sqlx::query_scalar("select sum(proposals) from mcp_usage where token_id = $1")
            .bind(token_id)
            .fetch_one(&mut *conn)
            .await?;
        assert_eq!(proposals, 1);
        let audit: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_array(action, args_summary, result_kind, resource_ids, src_ids, withheld) \
             from audit_event where token_id = $1 and action = 'mcp_change_submit' order by id",
        )
        .bind(token_id)
        .fetch_all(&mut *conn)
        .await?;
        assert_eq!(
            audit,
            vec![json!([
                "mcp_change_submit",
                "record_kind=medication op=correct",
                "ok",
                [queued["data"]["proposal_id"]],
                [row["src"]],
                null,
            ])]
        );
        let tool_audit: Vec<Value> = sqlx::query_scalar(
            "select jsonb_build_array(action, result_kind, resource_type, cardinality(resource_ids), \
             cardinality(src_ids), rows_out, withheld) \
             from audit_event where token_id = $1 and tool = 'propose_change' order by id",
        )
        .bind(token_id)
        .fetch_all(&mut *conn)
        .await?;
        assert_eq!(tool_audit.len(), 4);

        if id == hidden {
            // A link the proposer can see may be added after the proposal was queued.
            add_label(&mut conn, hidden, visible_label).await?;
        }
        let saved = accept_correction(&w, queued.clone()).await?;
        let links = labels_of(&mut conn, &[saved]).await?;
        if id == hidden {
            assert_eq!(links, vec![(saved, vec![hidden_label])]);
        } else {
            assert!(links.is_empty());
        }
        let mut data = queued["data"].clone();
        data.as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("proposal data"))?
            .retain(|key, _| !matches!(key.as_str(), "proposal_id" | "review_url"));
        outcomes.push((data, stale, capped, proposals, tool_audit));
    }
    assert_eq!(outcomes[0], outcomes[1]);
    Ok(())
}

#[tokio::test]
async fn record_note_links_require_file_and_provider_access() -> R {
    let w = world().await?;
    let private = synthetic_document(&w, "lab_report", json!({})).await?;
    let withheld = synthetic_document(&w, "wearables", json!({"provider": "oura"})).await?;
    let token = w
        .tok_scopes(scopes(&[
            "read:summary",
            "read:records",
            "read:vitals",
            "read:wearables",
        ]))
        .await?;
    let mcp = w.connect(&token).await?;
    for kind in ["condition", "observation"] {
        let mut records = Vec::new();
        for label in ["unlinked", "private_file", "withheld_provider"] {
            let marker = format!("Synthetic {kind} {label}");
            let source = SrcIn::manual(Some(w.user("alex")));
            let (id, src) = if kind == "condition" {
                clinical_record_with_source(&w, kind, json!({"text": marker}), source).await?
            } else {
                let row = observation(&w, json!({"printed_name": marker, "alias_group": label}), source).await?;
                (row.id, row.src_id)
            };
            if label != "unlinked" {
                let document_id = Some(if label == "private_file" { private } else { withheld });
                let source = SrcIn {
                    document_id,
                    ..SrcIn::manual(Some(w.user("alex")))
                };
                attach_journal(&w, &src, "Synthetic hidden note", Some(source.into()), false).await?;
            }
            records.push((id, src));
        }

        let mut projection = Vec::new();
        for (id, _) in &records {
            let result = mcp
                .call("list_records", json!({"profile": "alex", "kind": kind, "id": id}))
                .await?;
            let fields = listed_fields(&result);
            projection.push((fields.get("note_ids").cloned(), fields.get("note").cloned()));
        }
        assert_eq!(projection, vec![(None, None); 3], "{kind}");

        let (id, src) = &records[0];
        let visible = SrcIn::manual(Some(w.user("alex")));
        attach_journal(&w, src, "Synthetic visible note", Some(visible.into()), false).await?;
        let result = mcp
            .call("list_records", json!({"profile": "alex", "kind": kind, "id": id}))
            .await?;
        let fields = listed_fields(&result);
        assert_eq!(fields["note_ids"].as_array().map(Vec::len), Some(1));
        if kind == "observation" {
            assert_eq!(fields["note"]["text"], "Synthetic visible note");
        }
    }
    Ok(())
}

#[tokio::test]
async fn clinical_source_citations_honor_the_document_provider() -> R {
    let w = world().await?;
    let withheld = synthetic_document(&w, "wearables", json!({"provider": "oura"})).await?;
    let mcp = w
        .connect(&w.tok_scopes(scopes(&["read:records", "read:wearables"])).await?)
        .await?;
    let mut withheld_replies = Vec::new();
    for kind in ["manual", "agent_proposal"] {
        let mut source = SrcIn::new(kind);
        let (_, plain) = clinical_record_with_source(
            &w,
            "condition",
            json!({"text": format!("Synthetic plain {kind}")}),
            source.clone(),
        )
        .await?;
        source.document_id = Some(withheld);
        let (_, linked) = clinical_record_with_source(
            &w,
            "condition",
            json!({"text": format!("Synthetic linked {kind}")}),
            source,
        )
        .await?;
        let plain = mcp.call("get_source", json!({"src_id": plain})).await?.ok();
        assert_eq!(plain["data"]["kind"], kind);
        withheld_replies.push(mcp.call("get_source", json!({"src_id": linked})).await?);
    }
    assert!(
        withheld_replies
            .iter()
            .all(|reply| reply.is_error && reply.sc["code"] == "unknown"),
        "{withheld_replies:?}"
    );
    Ok(())
}

#[tokio::test]
async fn editing_an_observation_note_keeps_hidden_journal_notes() -> R {
    let w = world().await?;
    for (mode, can_read_summary, replacement) in [
        ("clear", false, Value::Null),
        ("replace", true, json!("Synthetic replacement note")),
    ] {
        let mut scopes = scopes(&["read:vitals", "write:propose"]);
        if can_read_summary {
            scopes.insert("read:summary".into());
        }
        let mcp = w.connect(&w.tok_scopes(scopes).await?).await?;
        let mut notes_after = Vec::new();
        for has_hidden in [false, true] {
            let source = SrcIn::manual(Some(w.user("alex")));
            let row = observation(
                &w,
                json!({"alias_group": format!("synthetic_{mode}_{has_hidden}")}),
                source.clone(),
            )
            .await?;
            if can_read_summary {
                attach_journal(
                    &w,
                    &row.src_id,
                    "Synthetic visible note",
                    Some(source.clone().into()),
                    false,
                )
                .await?;
            }
            if has_hidden {
                attach_journal(
                    &w,
                    &row.src_id,
                    "Synthetic hidden note",
                    Some(source.into()),
                    can_read_summary,
                )
                .await?;
                if can_read_summary {
                    attach_journal(&w, &row.src_id, "Synthetic journal without source", None, false).await?;
                    // This source also cites a lab observation outside the proposer's scopes.
                    attach_journal(
                        &w,
                        &row.src_id,
                        "Synthetic lab journal",
                        Some(w.s("ldl_2022-09-15").into()),
                        false,
                    )
                    .await?;
                }
            }
            let queued = propose_correction(&mcp, row.id, json!({"note": replacement}))
                .await?
                .ok();
            assert_eq!(queued["data"]["status"], "queued_for_review");
            let saved = accept_correction(&w, queued).await?;
            let notes: Vec<String> = sqlx::query_scalar(
                "select n.body from note n join observation o on o.src_id = n.attach_to where o.id = $1 order by n.body",
            )
            .bind(saved)
            .fetch_all(&w.db.pool)
            .await?;
            if can_read_summary {
                let result = mcp
                    .call(
                        "list_records",
                        json!({"profile": "alex", "kind": "observation", "id": saved}),
                    )
                    .await?;
                let fields = listed_fields(&result);
                assert_eq!(fields["note_ids"].as_array().map(Vec::len), Some(1));
                assert_eq!(fields["note"]["text"], replacement);
            }
            notes_after.push(notes);
        }
        let plain: Vec<_> = replacement.as_str().into_iter().collect();
        let mut hidden = vec!["Synthetic hidden note"];
        if can_read_summary {
            hidden.extend(["Synthetic journal without source", "Synthetic lab journal"]);
        }
        hidden.extend(plain.iter().copied());
        assert_eq!(notes_after[0], plain, "{mode}");
        assert_eq!(notes_after[1], hidden, "{mode}");
    }
    Ok(())
}

#[tokio::test]
async fn explicit_null_cannot_clear_an_ordinal_observation_code() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    let number = observation(&w, json!({"value_num": 7}), source.clone()).await?;
    let ordinal = observation(
        &w,
        json!({"alias_group": "synthetic_ordinal", "printed_value": "negative", "value_text": "negative", "value_code": "negative"}),
        source,
    )
    .await?;
    let result = propose_correction(&mcp, number.id, json!({"value_code": null}))
        .await?
        .ok();
    assert_eq!(result["data"]["status"], "queued_for_review");
    let result = propose_correction(&mcp, ordinal.id, json!({"name": "Synthetic ordinal measurement"}))
        .await?
        .ok();
    assert_eq!(result["data"]["status"], "queued_for_review");
    for patch in [
        json!({"value_code": null}),
        json!({"value": "positive", "value_code": null}),
    ] {
        assert_eq!(
            propose_correction(&mcp, ordinal.id, patch).await?.err()["code"],
            "bad_input"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_numeric_correction_must_read_as_a_number() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let number = observation(&w, json!({"value_num": 7}), SrcIn::manual(Some(w.user("alex")))).await?;
    for value in ["1e2", "1E2"] {
        assert_eq!(
            propose_correction(&mcp, number.id, json!({"value": value}))
                .await?
                .err()["code"],
            "bad_input",
            "{value}"
        );
    }
    let queued = propose_correction(&mcp, number.id, json!({"value": "8"})).await?.ok();
    assert_eq!(queued["data"]["status"], "queued_for_review");
    Ok(())
}

#[tokio::test]
async fn copied_journal_notes_keep_their_recorded_time() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    let row = observation(&w, json!({"value_num": 7}), source.clone()).await?;
    attach_journal(
        &w,
        &row.src_id,
        "Synthetic first note",
        Some(source.clone().into()),
        false,
    )
    .await?;
    attach_journal(&w, &row.src_id, "Synthetic second note", Some(source.into()), false).await?;
    let queued = propose_correction(&mcp, row.id, json!({"value": "8"})).await?.ok();
    let saved = accept_correction(&w, queued).await?;
    let sql = "select n.body, n.recorded_at from note n join observation o on o.src_id = n.attach_to \
               where o.id = $1 order by n.body";
    let before: Vec<(String, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as(sql).bind(row.id).fetch_all(&w.db.pool).await?;
    let after: Vec<(String, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as(sql).bind(saved).fetch_all(&w.db.pool).await?;
    assert_eq!(before.len(), 2);
    assert_eq!(after, before, "copied notes took the correction's time");
    Ok(())
}

/// The note an agent's correction rewrites is the version before the new one, and the note it clears is
/// retracted for the proposal's reason (#526): neither stays current on the replaced value.
#[tokio::test]
async fn a_note_an_agent_replaces_does_not_stay_current_on_the_old_value() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    for (mode, replacement) in [("rewrite", json!("Synthetic rewritten note")), ("clear", Value::Null)] {
        let row = observation(
            &w,
            json!({"alias_group": format!("synthetic_note_{mode}")}),
            source.clone(),
        )
        .await?;
        attach_journal(
            &w,
            &row.src_id,
            "Synthetic read note",
            Some(source.clone().into()),
            false,
        )
        .await?;
        let queued = propose_correction(&mcp, row.id, json!({"note": replacement}))
            .await?
            .ok();
        let saved = accept_correction(&w, queued).await?;
        let (old, status, reason): (Uuid, String, Option<String>) =
            sqlx::query_as("select id, status, status_reason from note where attach_to = $1")
                .bind(&row.src_id)
                .fetch_one(&w.db.pool)
                .await?;
        let now: Vec<(String, Option<Uuid>)> = sqlx::query_as(
            "select n.body, n.supersedes from note n join observation o on o.src_id = n.attach_to \
             where o.id = $1 and n.status = 'current'",
        )
        .bind(saved)
        .fetch_all(&w.db.pool)
        .await?;
        assert_eq!(reason.as_deref(), Some("Synthetic correction"), "{mode}");
        if mode == "rewrite" {
            assert_eq!(status, "superseded");
            assert_eq!(now, [("Synthetic rewritten note".to_owned(), Some(old))]);
        } else {
            assert_eq!(status, "retracted");
            assert!(now.is_empty(), "{now:?}");
        }
    }
    Ok(())
}

/// A moved note keeps its recorded time, so both versions were recorded before the correction. A list
/// for a day before it shows one of them, as it did on that day (#526).
#[tokio::test]
async fn a_list_for_a_day_before_the_correction_shows_a_moved_note_once() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    let row = observation(&w, json!({"value_num": 7}), source).await?;
    sqlx::query(
        "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, recorded_at, src_id) \
         values ($1, 'journal', 'person', $2, 'en', $3, 'Synthetic older note', now() - interval '4 days', $3)",
    )
    .bind(w.pid("alex"))
    .bind(w.user("alex"))
    .bind(&row.src_id)
    .execute(&w.db.pool)
    .await?;
    let queued = propose_correction(&mcp, row.id, json!({"value": "8"})).await?.ok();
    accept_correction(&w, queued).await?;
    let day = (chrono::Utc::now() - chrono::Duration::days(2))
        .date_naive()
        .to_string();
    for as_of in [None, Some(day)] {
        let mut args = json!({"profile": "alex", "kind": "journal", "limit": 50});
        if let Some(day) = &as_of {
            args["as_of"] = json!(day);
        }
        let listed = mcp.call("list_notes", args).await?.ok();
        let moved: Vec<Uuid> = sqlx::query_scalar("select id from note where body = 'Synthetic older note'")
            .fetch_all(&w.db.pool)
            .await?;
        assert_eq!(moved.len(), 2);
        let seen = moved
            .iter()
            .filter(|id| listed.to_string().contains(&id.to_string()))
            .count();
        assert_eq!(seen, 1, "{as_of:?}: {listed}");
    }
    Ok(())
}

#[tokio::test]
async fn a_note_correction_replaces_only_the_note_the_agent_saw() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    let row = observation(&w, json!({"alias_group": "synthetic_two_notes"}), source.clone()).await?;
    attach_journal(
        &w,
        &row.src_id,
        "Synthetic first note",
        Some(source.clone().into()),
        false,
    )
    .await?;
    attach_journal(
        &w,
        &row.src_id,
        "Synthetic second note",
        Some(source.clone().into()),
        false,
    )
    .await?;
    let queued = propose_correction(&mcp, row.id, json!({"note": "Synthetic fixed note"}))
        .await?
        .ok();
    assert_eq!(queued["data"]["status"], "queued_for_review");
    let proposal: Uuid = serde_json::from_value(queued["data"]["proposal_id"].clone())?;
    let payload: Value = sqlx::query_scalar("select payload from review_item where id = $1")
        .bind(proposal)
        .fetch_one(&w.db.pool)
        .await?;
    // the reviewer sees the text the replacement overwrites
    assert_eq!(payload["previous_fields"]["note"], "Synthetic second note");
    attach_journal(
        &w,
        &row.src_id,
        "Synthetic late note",
        Some(source.clone().into()),
        false,
    )
    .await?;
    let saved = accept_correction(&w, queued).await?;
    let notes: Vec<String> = sqlx::query_scalar(
        "select n.body from note n join observation o on o.src_id = n.attach_to \
         where o.id = $1 and n.status = 'current' order by n.body",
    )
    .bind(saved)
    .fetch_all(&w.db.pool)
    .await?;
    assert_eq!(
        notes,
        ["Synthetic first note", "Synthetic fixed note", "Synthetic late note"]
    );

    // the note was edited while the proposal waited: approval refuses instead of overwriting it
    let row = observation(&w, json!({"alias_group": "synthetic_edited_note"}), source.clone()).await?;
    attach_journal(
        &w,
        &row.src_id,
        "Synthetic original note",
        Some(source.clone().into()),
        false,
    )
    .await?;
    let queued = propose_correction(&mcp, row.id, json!({"note": null})).await?.ok();
    assert_eq!(queued["data"]["status"], "queued_for_review");
    sqlx::query("update note set status = 'superseded' where attach_to = $1")
        .bind(&row.src_id)
        .execute(&w.db.pool)
        .await?;
    attach_journal(&w, &row.src_id, "Synthetic edited note", Some(source.into()), false).await?;
    assert!(accept_correction(&w, queued).await.is_err());
    Ok(())
}

#[tokio::test]
async fn a_correction_refuses_a_number_the_report_parser_reads_otherwise() -> R {
    let w = world().await?;
    // the correction reads the value in the token's language
    let token = w.tok().await?;
    sqlx::query("update api_token set lang = 'es' where id = $1")
        .bind(w.token_id(&token).await?)
        .execute(&mut *w.conn().await?)
        .await?;
    let mcp = w.connect(&token).await?;
    let count = observation(
        &w,
        json!({
            "category": "laboratory", "printed_name": "Leucocitos", "printed_value": "7",
            "printed_unit": "10*3/uL", "value_num": "7"
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    // typed by hand "1.234" is 1.234; a Spanish report reads it as 1234
    let refused = propose_correction(&mcp, count.id, json!({"value": "1.234"})).await?;
    assert_eq!(refused.err()["code"], "bad_input");
    let queued = propose_correction(&mcp, count.id, json!({"value": "8,5"})).await?.ok();
    assert_eq!(queued["data"]["status"], "queued_for_review");
    Ok(())
}

#[tokio::test]
async fn a_name_correction_keeps_a_titre_interpretation() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    for range in ["<1/80", "(<1/80)"] {
        let titre = observation(
            &w,
            json!({
                "category": "laboratory", "printed_name": "Synthetic titre", "printed_value": "1/160",
                "printed_ref_range": range, "interpretation": "A"
            }),
            SrcIn::manual(Some(w.user("alex"))),
        )
        .await?;
        let queued = propose_correction(&mcp, titre.id, json!({"name": "Synthetic titre renamed"}))
            .await?
            .ok();
        let id = accept_correction(&w, queued).await?;
        let saved = get_observation(&mut *w.conn().await?, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("corrected titre"))?;
        assert_eq!(saved.printed_ref_range.as_deref(), Some(range));
        assert_eq!(saved.interpretation.as_deref(), Some("A"), "{range}");
    }
    Ok(())
}

#[tokio::test]
async fn a_titre_correction_keeps_the_age_group_it_was_judged_by() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    // stored as if judged by the children's range; the profile is an adult
    let titre = observation(
        &w,
        json!({
            "category": "laboratory", "printed_name": "Synthetic titre", "printed_value": "1/60",
            "printed_ref_range": "Children: <1/40; Adults: <1/80", "interpretation": "A",
            "ref_applies": {"age_max": 17}
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, titre.id, json!({"name": "Synthetic titre renamed"}))
        .await?
        .ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected titre"))?;
    assert_eq!(saved.interpretation.as_deref(), Some("N"));
    assert_eq!(saved.ref_applies, Some(json!({"age_min": 18})));
    Ok(())
}

#[tokio::test]
async fn a_date_only_correction_judges_the_result_at_the_new_age() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    sqlx::query("update profile set birth_date = date '2006-03-03' where id = $1")
        .bind(w.pid("alex"))
        .execute(&w.db.pool)
        .await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    let titre = observation(
        &w,
        json!({
            "category": "laboratory", "printed_name": "Synthetic titre", "printed_value": "1/60",
            "value_text": "1/60", "printed_ref_range": "Children: <1/40; Adults: <1/80",
            "interpretation": "A", "ref_applies": {"age_max": 17}
        }),
        source.clone(),
    )
    .await?;
    let count = observation(
        &w,
        json!({
            "category": "laboratory", "printed_name": "Synthetic count", "printed_value": "60",
            "value_num": "60", "printed_ref_range": "Children: <40; Adults: <80",
            "interpretation": "H", "ref_high": "50"
        }),
        source,
    )
    .await?;
    let timing = json!({"timing": {"date": "2024-03-03"}});
    let queued = propose_correction(&mcp, titre.id, timing.clone()).await?.ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected titre"))?;
    assert_eq!(saved.interpretation.as_deref(), Some("N"));
    assert_eq!(saved.ref_applies, Some(json!({"age_min": 18})));
    assert_eq!(saved.value_text.as_deref(), Some("1/60"));
    assert!(saved.value_num.is_none());

    let queued = propose_correction(&mcp, count.id, timing).await?.ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected count"))?;
    assert_eq!(saved.ref_high, Some(50.into()));
    assert_eq!(saved.interpretation.as_deref(), Some("H"));
    Ok(())
}

#[tokio::test]
async fn a_correction_reads_a_stored_range_in_its_document_language() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    // settle the seeded rows first, so the count below is about this correction only
    let mut tx = w.db.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?;
    tx.commit().await?;
    let document = synthetic_document(&w, "lab_report", json!({})).await?;
    sqlx::query("update document set language = 'es' where id = $1")
        .bind(document)
        .execute(&w.db.pool)
        .await?;
    // in Spanish "<1,234" is 1.234, so the stored bound 1234 is "<=1234", inclusive
    let count = observation(
        &w,
        json!({
            "category": "laboratory", "source_kind": "clinical", "document_id": document,
            "printed_name": "Synthetic count", "printed_value": "1000", "value_num": "1000",
            "printed_unit": "cells/uL", "printed_ref_range": "<1,234; <=1234", "ref_high": "1234",
            "interpretation": "N"
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, count.id, json!({"value": "1234"})).await?.ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected count"))?;
    assert_eq!(saved.interpretation.as_deref(), Some("N"));
    let mut tx = w.db.pool.begin().await?;
    assert_eq!(
        ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn a_correction_never_invents_a_numeric_bound() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    // imported with no numeric bound: "<=5,500" is 5.5 in the language it came in, 5500 in English
    let marker = observation(
        &w,
        json!({
            "category": "laboratory", "source_kind": "clinical",
            "printed_name": "Synthetic marker", "printed_value": "6", "value_num": "6",
            "printed_ref_range": "<=5,500", "interpretation": "H"
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, marker.id, json!({"value": "6.1"})).await?.ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected marker"))?;
    assert_eq!((saved.ref_low, saved.ref_high), (None, None));
    assert_eq!(saved.printed_ref_range.as_deref(), Some("<=5,500"));
    Ok(())
}

#[tokio::test]
async fn a_unit_correction_reads_the_stored_range_with_the_new_unit() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    // settle the seeded rows first, so the count below is about this correction only
    let mut tx = w.db.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?;
    tx.commit().await?;
    let document = synthetic_document(&w, "lab_report", json!({})).await?;
    sqlx::query("update document set language = 'es' where id = $1")
        .bind(document)
        .execute(&w.db.pool)
        .await?;
    let count = observation(
        &w,
        json!({
            "category": "laboratory", "source_kind": "clinical", "document_id": document,
            "printed_name": "Synthetic count", "printed_value": "1234", "value_num": "1234",
            "printed_unit": "mg/dL", "printed_ref_range": "<1.234; <=1234", "ref_high": "1234",
            "interpretation": "N"
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, count.id, json!({"unit": "/uL"})).await?.ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected count"))?;
    // under a count unit "<1.234" is "<1234", and the two bands `<1234` and `<=1234` disagree at
    // 1234, so no band applies: the stored cutoff is not kept from that reading and the result is
    // unassessed (CodeRabbit round 5, a cutoff from an ambiguous re-read)
    assert_eq!(saved.interpretation.as_deref(), None);
    assert_eq!(saved.ref_high, None);
    let mut tx = w.db.pool.begin().await?;
    assert_eq!(
        ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?,
        0,
        "{:?}",
        saved.interpretation
    );
    Ok(())
}

#[tokio::test]
async fn a_correction_keeps_the_judgement_of_a_range_without_stored_bounds() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    // settle the seeded rows first, so the counts below are about these corrections only
    let mut tx = w.db.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?;
    tx.commit().await?;
    let document = synthetic_document(&w, "lab_report", json!({})).await?;
    sqlx::query("update document set language = 'en' where id = $1")
        .bind(document)
        .execute(&w.db.pool)
        .await?;
    // an imported row that stored no numeric bounds, judged by the adults' range; the profile is an adult
    let marker = observation(
        &w,
        json!({
            "category": "laboratory", "source_kind": "clinical", "document_id": document,
            "printed_name": "Synthetic marker", "printed_value": "6", "value_num": "6",
            "printed_ref_range": "Adults: <=5", "interpretation": "H", "ref_applies": {"age_min": 18}
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let mut current = marker.id;
    for fields in [json!({"name": "Synthetic marker renamed"}), json!({"value": "6.1"})] {
        let queued = propose_correction(&mcp, current, fields.clone()).await?.ok();
        current = accept_correction(&w, queued).await?;
        let saved = get_observation(&mut *w.conn().await?, current)
            .await?
            .ok_or_else(|| anyhow::anyhow!("corrected marker"))?;
        assert_eq!(saved.interpretation.as_deref(), Some("H"), "{fields}");
        assert_eq!(saved.ref_applies, Some(json!({"age_min": 18})), "{fields}");
        assert_eq!((saved.ref_low, saved.ref_high), (None, None), "{fields}");
        let mut tx = w.db.pool.begin().await?;
        assert_eq!(
            ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?,
            0,
            "{fields}"
        );
    }
    Ok(())
}

/// An unmapped name is grouped with its report's lab, so a correction that stays on the report
/// keeps the lab in its group, as the import and rederive do, and stays in the same trend series.
#[tokio::test]
async fn a_correction_keeps_the_report_lab_in_an_unmapped_group() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let mut tx = w.db.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?;
    tx.commit().await?;
    let document = synthetic_document(&w, "lab_report", json!({})).await?;
    sqlx::query("update document set provider_name = 'LabNorte' where id = $1")
        .bind(document)
        .execute(&w.db.pool)
        .await?;
    let row = observation(
        &w,
        json!({
            "category": "laboratory", "source_kind": "clinical", "document_id": document,
            "printed_name": "Synthetic rare factor", "printed_value": "5", "value_num": "5",
            "printed_unit": "U/L", "alias_group": "synthetic_rare_factor@labnorte"
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, row.id, json!({"value": "6"})).await?.ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected row"))?;
    assert_eq!(saved.alias_group, "synthetic_rare_factor@labnorte");
    let mut tx = w.db.pool.begin().await?;
    assert_eq!(
        ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn get_source_hides_provider_withheld_successor() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let withheld = synthetic_document(&w, "wearables", json!({"provider": "oura"})).await?;
    let mut conn = w.conn().await?;
    let v1_src = ownhealth_core::provenance::create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(w.user("alex")))
        },
    )
    .await?;
    let v2_src = ownhealth_core::provenance::create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            document_id: Some(withheld),
            ..SrcIn::manual(Some(w.user("alex")))
        },
    )
    .await?;
    let v1_id: Uuid = sqlx::query_scalar(
        "insert into condition (profile_id, clinical_status, text, src_id, status, status_reason, fhir) \
         values ($1, 'active', 'Synthetic baseline condition', $2, 'superseded', 'Synthetic Oura correction reason', '{}'::jsonb) \
         returning id",
    )
    .bind(alex)
    .bind(&v1_src)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "insert into condition (profile_id, clinical_status, text, src_id, supersedes, fhir) \
         values ($1, 'active', 'Synthetic updated condition', $2, $3, '{}'::jsonb)",
    )
    .bind(alex)
    .bind(&v2_src)
    .bind(v1_id)
    .execute(&mut *conn)
    .await?;
    drop(conn);

    let mcp = w
        .connect(&w.tok_scopes(scopes(&["read:records", "read:wearables"])).await?)
        .await?;
    let missing = mcp
        .call("get_source", json!({"src_id": "src_neverexisted"}))
        .await?
        .err();
    let v2_err = mcp.call("get_source", json!({"src_id": v2_src})).await?.err();
    assert_eq!(v2_err, missing);

    let v1 = mcp.call("get_source", json!({"src_id": v1_src})).await?.ok();
    assert_eq!(v1["data"]["status"], "superseded", "{v1}");
    assert!(
        v1["data"].get("superseded_by").is_none(),
        "withheld successor handle leaked: {v1}"
    );
    assert!(
        v1["data"].get("reason").is_none(),
        "withheld successor reason leaked: {v1}"
    );
    Ok(())
}

#[tokio::test]
async fn get_source_uses_private_scope_for_new_notes_and_keeps_legacy_notes() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;

    let v1_src = ownhealth_core::provenance::create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(w.user("alex")))
        },
    )
    .await?;
    let v2_src = ownhealth_core::provenance::create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(w.user("alex")))
        },
    )
    .await?;
    let legacy_src = ownhealth_core::provenance::create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(w.user("alex")))
        },
    )
    .await?;
    let v1_id: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, body, author_kind, author_id, src_id, status, status_reason) \
         values ($1, 'note', 'Synthetic note v1', 'person', $2, $3, 'superseded', 'Synthetic private note correction') \
         returning id",
    )
    .bind(alex)
    .bind(w.user("alex"))
    .bind(&v1_src)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "insert into note (profile_id, kind, body, author_kind, author_id, src_id, supersedes) \
         values ($1, 'note', 'Synthetic note v2', 'person', $2, $3, $4)",
    )
    .bind(alex)
    .bind(w.user("alex"))
    .bind(&v2_src)
    .bind(v1_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "insert into note (profile_id, kind, body, author_kind, author_id, src_id) \
         values ($1, 'priorities', 'Synthetic legacy priority', 'person', $2, $3)",
    )
    .bind(alex)
    .bind(w.user("alex"))
    .bind(&legacy_src)
    .execute(&mut *conn)
    .await?;
    drop(conn);

    let mcp = w.connect(&w.tok_scopes(scopes(&["read:summary"])).await?).await?;
    let missing = mcp
        .call("get_source", json!({"src_id": "src_neverexisted"}))
        .await?
        .err();
    let hidden = mcp.call("get_source", json!({"src_id": v1_src})).await?.err();
    assert_eq!(hidden, missing, "read:summary leaked private note source");

    let legacy = mcp.call("get_source", json!({"src_id": legacy_src})).await?.ok();
    assert_eq!(legacy["data"]["src_id"], legacy_src, "{legacy}");
    Ok(())
}

#[tokio::test]
async fn get_source_keeps_superseded_reason_without_successor_row() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;

    let ds_src = ownhealth_core::provenance::create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            import_ref: Some("synthetic-genome-mcp-v1.json".into()),
            ..SrcIn::new("genome_facts")
        },
    )
    .await?;
    let finding_src = ownhealth_core::provenance::create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            import_ref: Some("synthetic-genome-mcp-v1.json".into()),
            ..SrcIn::new("genome_facts")
        },
    )
    .await?;
    let ds_id: Uuid = sqlx::query_scalar(
        "insert into genome_dataset (profile_id, sample_id, assay, facts_schema, facts_sha256, facts_blob, build, owngenome_version, db_versions, src_id, status, status_reason) \
         values ($1, 'SYNTH-SAMPLE-MCP', 'wgs', '1.0', decode('0002', 'hex'), decode('0002', 'hex'), 'GRCh38', '0.1.0', '{}'::jsonb, $2, 'superseded', 'a newer facts file for this sample') returning id",
    )
    .bind(alex)
    .bind(&ds_src)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "insert into genome_finding (profile_id, dataset_id, fact_id, category, gene, evidence, confidence, sensitive, adult_onset, status, status_reason, src_id, fact) \
         values ($1, $2, 'f_0123456789abcdef', 'pgx', 'CYP2C19', 'E1', 'high', false, false, 'superseded', 're-run', $3, '{}'::jsonb)",
    )
    .bind(alex)
    .bind(ds_id)
    .bind(&finding_src)
    .execute(&mut *conn)
    .await?;
    drop(conn);

    let mcp = w.connect(&w.tok_scopes(scopes(&["read:genome"])).await?).await?;
    let res = mcp.call("get_source", json!({"src_id": finding_src})).await?.ok();
    assert_eq!(res["data"]["status"], "superseded", "{res}");
    assert_eq!(res["data"].get("superseded_by"), Some(&Value::Null), "{res}");
    assert_eq!(res["data"]["reason"]["text"], "re-run", "{res}");
    Ok(())
}

#[tokio::test]
async fn get_source_redacts_superseded_reason_when_successor_src_is_null() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let user = w.user("alex");
    let mut conn = w.conn().await?;

    let v1_src = ownhealth_core::provenance::create_src(
        &mut conn,
        &SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(user))
        },
    )
    .await?;
    let v1_id: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, body, author_kind, author_id, src_id, status, status_reason) \
         values ($1, 'priorities', 'Synthetic legacy priority v1', 'person', $2, $3, 'superseded', 'Secret successor reason') returning id",
    )
    .bind(alex)
    .bind(user)
    .bind(&v1_src)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "insert into note (profile_id, kind, body, author_kind, author_id, src_id, status, supersedes) \
         values ($1, 'priorities', 'Synthetic legacy priority v2', 'person', $2, null, 'current', $3)",
    )
    .bind(alex)
    .bind(user)
    .bind(v1_id)
    .execute(&mut *conn)
    .await?;
    drop(conn);

    let mcp = w.connect(&w.tok_scopes(scopes(&["read:summary"])).await?).await?;
    let res = mcp.call("get_source", json!({"src_id": v1_src})).await?.ok();
    assert_eq!(res["data"]["status"], "superseded", "{res}");
    assert!(
        res["data"].get("superseded_by").is_none(),
        "null-src successor must omit superseded_by: {res}"
    );
    assert!(
        res["data"].get("reason").is_none(),
        "null-src successor must omit reason: {res}"
    );
    Ok(())
}

#[tokio::test]
async fn get_source_on_superseded_genome_dataset_returns_source() -> R {
    use ownhealth_genome::synthetic;

    let w = world().await?;
    let alex = w.pid("alex");
    let first_facts = synthetic::alex_facts();
    let mut second_facts = synthetic::alex_facts();
    second_facts["provenance"]["db_versions"]["cpic"] = json!("2026-02");
    {
        let mut conn = w.conn().await?;
        synthetic::seed_genome(
            &mut conn,
            &w.rt.blobs,
            w.family.household_id,
            alex,
            &first_facts,
            &[],
            "genome-facts-v1.json",
            None,
        )
        .await?;
        synthetic::seed_genome(
            &mut conn,
            &w.rt.blobs,
            w.family.household_id,
            alex,
            &second_facts,
            &[],
            "genome-facts-v2.json",
            None,
        )
        .await?;
    }
    let superseded_src: String = sqlx::query_scalar(
        "select src_id from genome_dataset where profile_id = $1 and status = 'superseded' order by imported_at asc limit 1",
    )
    .bind(alex)
    .fetch_one(&w.db.pool)
    .await?;

    let mcp = w.connect(&w.tok_scopes(scopes(&["read:genome"])).await?).await?;
    let res = mcp.call("get_source", json!({"src_id": superseded_src})).await?.ok();
    assert_eq!(res["data"]["status"], "superseded", "{res}");
    assert_eq!(res["data"]["fact"]["table"], "genome_dataset", "{res}");
    assert_eq!(res["data"].get("superseded_by"), Some(&Value::Null), "{res}");
    Ok(())
}

#[tokio::test]
async fn a_date_only_correction_updates_an_outdated_unmapped_alias_group() -> R {
    use ownhealth_core::observations::get_observation;

    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let mut tx = w.db.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?;
    tx.commit().await?;
    let document = synthetic_document(&w, "lab_report", json!({})).await?;
    sqlx::query("update document set provider_name = 'LabNorte' where id = $1")
        .bind(document)
        .execute(&w.db.pool)
        .await?;

    for (name, bare_group, range) in [
        (
            "Synthetic rare factor",
            "synthetic_rare_factor",
            Some("Children: <40; Adults: <80"),
        ),
        ("Synthetic rare factor no range", "synthetic_rare_factor_no_range", None),
    ] {
        let mut fields = json!({
            "category": "laboratory",
            "source_kind": "clinical",
            "document_id": document,
            "printed_name": name,
            "printed_value": "5",
            "value_num": "5",
            "printed_unit": "U/L",
            "unit_ucum": "U/L",
            "derivation_version": ownhealth_normalize::derivation_version(),
            "alias_group": bare_group,
        });
        if let Some(r) = range {
            fields["printed_ref_range"] = json!(r);
        }
        let row = observation(&w, fields, SrcIn::manual(Some(w.user("alex")))).await?;
        let queued = propose_correction(&mcp, row.id, json!({"timing": {"date": "2026-05-02"}}))
            .await?
            .ok();
        let id = accept_correction(&w, queued).await?;
        let saved = get_observation(&mut *w.conn().await?, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("corrected row"))?;
        assert_eq!(
            saved.alias_group,
            format!("{bare_group}@labnorte"),
            "date-only correction for {name} must update alias_group to include lab"
        );
    }
    let mut tx = w.db.pool.begin().await?;
    assert_eq!(
        ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn a_date_only_correction_refreshes_full_derived_identity_after_mapping_change() -> R {
    use ownhealth_core::observations::get_observation;
    use ownhealth_normalize::{AliasIn, add_alias};

    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let mut tx = w.db.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?;
    tx.commit().await?;

    let document = synthetic_document(&w, "lab_report", json!({})).await?;
    sqlx::query("update document set provider_name = 'LabNorte' where id = $1")
        .bind(document)
        .execute(&w.db.pool)
        .await?;

    let row = observation(
        &w,
        json!({
            "category": "laboratory",
            "source_kind": "clinical",
            "document_id": document,
            "printed_name": "Coles LDL hoja",
            "printed_value": "110",
            "value_num": "110",
            "printed_unit": "mg/dL",
            "unit_ucum": null,
            "value_canonical": null,
            "unit_canonical": null,
            "loinc": null,
            "derivation_version": "0",
            "alias_group": "coles_ldl_hoja@labnorte",
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;

    {
        let mut conn = w.conn().await?;
        add_alias(
            &mut conn,
            &AliasIn {
                household_id: w.family.household_id,
                profile_id: None,
                alias: "Coles LDL hoja",
                alias_group: "ldl_c",
                lang: None,
                added_by: Some(w.user("alex")),
                unit: None,
                specimen: None,
                loinc: Some("13457-7"),
            },
        )
        .await?;
    }

    let queued = propose_correction(&mcp, row.id, json!({"timing": {"date": "2026-05-02"}}))
        .await?
        .ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected row"))?;

    assert_eq!(saved.alias_group, "ldl_c");
    assert_eq!(saved.loinc.as_deref(), Some("13457-7"));
    assert_eq!(saved.unit_ucum.as_deref(), Some("mg/dL"));
    assert!(
        saved.value_canonical.is_some(),
        "expected value_canonical to be populated after mapping change"
    );
    assert!(
        saved.unit_canonical.is_some(),
        "expected unit_canonical to be populated after mapping change"
    );
    assert_eq!(saved.derivation_version, ownhealth_normalize::derivation_version());

    let mut tx = w.db.pool.begin().await?;
    assert_eq!(
        ownhealth_normalize::rederive(&mut tx, Some(w.pid("alex")), None).await?,
        0
    );
    Ok(())
}

/// The code and method a fresh import of a Spanish `LDL` row with `unit` gets.
async fn fresh_ldl(w: &World, unit: &str) -> anyhow::Result<(Option<String>, Option<String>)> {
    use ownhealth_normalize::{ResolveQuery, resolve_analyte};
    let mut conn = w.conn().await?;
    let q = ResolveQuery {
        lang: "es",
        unit: Some(unit),
        household_id: Some(w.family.household_id),
        ..Default::default()
    };
    let r = resolve_analyte(Some(&mut *conn), "LDL", &q).await?;
    Ok((r.loinc, r.method))
}

/// A method the old unit's note implied (`mg/dL (calc)`) is not the source's. A correction that
/// removes the note derives the row as a fresh import of the corrected fields would.
#[tokio::test]
async fn a_correction_that_removes_a_unit_note_drops_the_method_it_implied() -> R {
    use ownhealth_core::observations::get_observation;

    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let row = observation(
        &w,
        json!({
            "category": "laboratory",
            "source_kind": "clinical",
            "printed_name": "LDL",
            "printed_value": "100",
            "value_num": "100",
            "printed_unit": "mg/dL (calc)",
            "unit_ucum": "mg/dL",
            "loinc": "13457-7",
            "method": "calculated",
            "alias_group": "ldl_c",
            "derivation_version": "0",
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    // the note alone makes the old row calculated; the plain unit names no method
    assert_eq!(
        fresh_ldl(&w, "mg/dL (calc)").await?,
        (Some("13457-7".into()), Some("calculated".into()))
    );
    let plain = fresh_ldl(&w, "mg/dL").await?;
    assert_eq!(plain.1, None);

    let queued = propose_correction(&mcp, row.id, json!({"unit": "mg/dL", "loinc": null}))
        .await?
        .ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected row"))?;
    assert_eq!(saved.printed_unit.as_deref(), Some("mg/dL"));
    assert_eq!((saved.loinc, saved.method), plain);
    Ok(())
}

/// An `LDL` row stored at 100 `mg/dL (calc)` as 13457-7, calculated, from `source`, taken on `day`.
async fn noted_ldl(w: &World, source: SrcIn, day: &str) -> anyhow::Result<Uuid> {
    let row = observation(
        w,
        json!({
            "category": "laboratory",
            "source_kind": "clinical",
            "printed_name": "LDL",
            "printed_value": "100",
            "value_num": "100",
            "printed_unit": "mg/dL (calc)",
            "unit_ucum": "mg/dL",
            "loinc": "13457-7",
            "method": "calculated",
            "alias_group": "ldl_c",
            "derivation_version": "0",
            "effective_at": format!("{day}T12:00:00Z"),
        }),
        source,
    )
    .await?;
    Ok(row.id)
}

/// The code the note chose goes with the note too: a correction that sends only the plain unit gets
/// the code and method a fresh import of `LDL mg/dL` gets, not the inherited 13457-7. A received code
/// (a FHIR file) stays, with the method it names.
#[tokio::test]
async fn a_unit_only_correction_that_removes_a_note_reads_the_code_again() -> R {
    use ownhealth_core::observations::get_observation;

    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let plain = fresh_ldl(&w, "mg/dL").await?;
    assert_eq!(plain, (Some("2089-1".into()), None));

    let read = noted_ldl(&w, SrcIn::manual(Some(w.user("alex"))), "2024-03-02").await?;
    let queued = propose_correction(&mcp, read, json!({"unit": "mg/dL"})).await?.ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected row"))?;
    assert_eq!(saved.printed_unit.as_deref(), Some("mg/dL"));
    assert_eq!((saved.loinc, saved.method), plain);

    let source = SrcIn {
        import_ref: Some("synthetic-fhir:noted-ldl".into()),
        ..SrcIn::new("fhir_import")
    };
    let received = noted_ldl(&w, source, "2024-03-09").await?;
    let queued = propose_correction(&mcp, received, json!({"unit": "mg/dL"})).await?.ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected received row"))?;
    assert_eq!(
        (saved.loinc.as_deref(), saved.method.as_deref()),
        (Some("13457-7"), Some("calculated"))
    );
    Ok(())
}

async fn glucose_with_display_unit(w: &World) -> anyhow::Result<Uuid> {
    let row = observation(
        w,
        json!({
            "category": "laboratory",
            "source_kind": "clinical",
            "printed_name": "Glucose",
            "printed_value": "95",
            "value_num": "95",
            "printed_unit": "milligrams per deciliter",
            "unit_ucum": "mg/dL",
            "value_canonical": "5.27",
            "unit_canonical": "mmol/L",
            "loinc": "2345-7",
            "alias_group": "glucose",
            "derivation_version": "0",
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;

    Ok(row.id)
}

#[tokio::test]
async fn a_timing_only_correction_preserves_stored_ucum_when_display_unit_differs() -> R {
    use ownhealth_core::observations::get_observation;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;

    let id = glucose_with_display_unit(&w).await?;
    let queued = propose_correction(&mcp, id, json!({"timing": {"date": "2026-05-02"}}))
        .await?
        .ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected row"))?;

    assert_eq!(saved.unit_ucum.as_deref(), Some("mg/dL"));
    assert_eq!(saved.value_canonical, Some(Decimal::from_str("5.27")?));
    assert_eq!(saved.unit_canonical.as_deref(), Some("mmol/L"));
    assert_eq!(saved.loinc.as_deref(), Some("2345-7"));
    assert_eq!(saved.derivation_version, ownhealth_normalize::derivation_version());
    Ok(())
}

#[tokio::test]
async fn a_timing_only_correction_preserves_stored_ucum_when_display_unit_is_absent() -> R {
    use ownhealth_core::observations::get_observation;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;

    let row = observation(
        &w,
        json!({
            "category": "laboratory",
            "source_kind": "clinical",
            "printed_name": "Glucose",
            "printed_value": "95",
            "value_num": "95",
            "printed_unit": null,
            "unit_ucum": "mg/dL",
            "value_canonical": "5.27",
            "unit_canonical": "mmol/L",
            "loinc": "2345-7",
            "alias_group": "glucose",
            "derivation_version": "0",
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;

    let queued = propose_correction(&mcp, row.id, json!({"timing": {"date": "2026-05-02"}}))
        .await?
        .ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected row"))?;

    assert_eq!(saved.unit_ucum.as_deref(), Some("mg/dL"));
    assert_eq!(saved.value_canonical, Some(Decimal::from_str("5.27")?));
    assert_eq!(saved.unit_canonical.as_deref(), Some("mmol/L"));
    assert_eq!(saved.loinc.as_deref(), Some("2345-7"));
    assert_eq!(saved.derivation_version, ownhealth_normalize::derivation_version());
    Ok(())
}

#[tokio::test]
async fn a_rename_correction_with_same_value_and_unit_refreshes_canonical_units() -> R {
    use ownhealth_core::observations::get_observation;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;

    // Case 1: rename to an unmapped analyte (no LOINC, non-UCUM display unit) clears old canonical/UCUM units.
    let row = observation(
        &w,
        json!({
            "category": "laboratory",
            "source_kind": "clinical",
            "printed_name": "Glucose",
            "printed_value": "95",
            "value_num": "95",
            "printed_unit": "milligrams per deciliter",
            "unit_ucum": "mg/dL",
            "value_canonical": "5.27",
            "unit_canonical": "mmol/L",
            "loinc": null,
            "alias_group": "glucose",
            "derivation_version": "0",
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;

    let queued = propose_correction(&mcp, row.id, json!({"name": "Custom Unmapped Biomarker"}))
        .await?
        .ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("renamed unmapped row"))?;

    assert_eq!(saved.printed_name, "Custom Unmapped Biomarker");
    assert_ne!(saved.alias_group, "glucose");
    assert_eq!(saved.unit_ucum, None);
    assert_eq!(saved.value_canonical, None);
    assert_eq!(saved.unit_canonical, None);

    // Case 2: rename to another known analyte with the same value and unit recomputes canonical value for the new analyte.
    let row2 = observation(
        &w,
        json!({
            "category": "laboratory",
            "source_kind": "clinical",
            "printed_name": "Glucose",
            "printed_value": "95",
            "value_num": "95",
            "printed_unit": "mg/dL",
            "unit_ucum": "mg/dL",
            "value_canonical": "5.27",
            "unit_canonical": "mmol/L",
            "loinc": null,
            "alias_group": "glucose",
            "derivation_version": "0",
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;

    let queued2 = propose_correction(&mcp, row2.id, json!({"name": "Cholesterol"}))
        .await?
        .ok();
    let id2 = accept_correction(&w, queued2).await?;
    let saved2 = get_observation(&mut *w.conn().await?, id2)
        .await?
        .ok_or_else(|| anyhow::anyhow!("renamed known row"))?;

    assert_eq!(saved2.printed_name, "Cholesterol");
    assert_ne!(saved2.alias_group, "glucose");
    assert_eq!(saved2.unit_ucum.as_deref(), Some("mg/dL"));
    assert_eq!(saved2.unit_canonical.as_deref(), Some("mg/dL"));
    assert_eq!(saved2.value_canonical, Some(Decimal::from_str("95")?));
    Ok(())
}

async fn add_observation(mcp: &Client, fields: Value) -> anyhow::Result<ToolRes> {
    mcp.call(
        "propose_change",
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "add",
            "fields": fields,
        }),
    )
    .await
}

/// A qualitative result or a titre is added the way it is corrected: read as hand entry reads it,
/// never checked as a number, with its printed text and comparator kept.
#[tokio::test]
async fn a_qualitative_result_or_a_titre_can_be_added() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    for (value, code, cmp) in [
        ("positive", Some("positive"), None),
        ("negative", Some("negative"), None),
        ("<1/80", None, Some("<")),
        ("1:160", None, None),
    ] {
        let queued = add_observation(
            &mcp,
            json!({"name": "Synthetic antibody", "value": value, "category": "lab", "timing": {"date": "2024-03-03"}}),
        )
        .await?
        .ok();
        let id = accept_correction(&w, queued).await?;
        let saved = get_observation(&mut conn, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("added {value}"))?;
        assert_eq!(saved.printed_value, value);
        assert_eq!(saved.value_num, None, "{value}");
        assert_eq!(saved.value_code.as_deref(), code, "{value}");
        assert_eq!(saved.value_cmp.as_deref(), cmp, "{value}");
    }
    // an ordinal code must agree with the value it codes
    let mismatched = add_observation(
        &mcp,
        json!({"name": "Synthetic antibody", "value": "positive", "value_code": "negative", "category": "lab",
               "timing": {"date": "2024-03-03"}}),
    )
    .await?
    .err();
    assert_eq!(mismatched["code"], "bad_input");
    let agreeing = add_observation(
        &mcp,
        json!({"name": "Synthetic antibody", "value": "positive", "value_code": "positive", "category": "lab",
               "timing": {"date": "2024-03-03"}}),
    )
    .await?;
    assert!(!agreeing.is_error, "{}", agreeing.sc);
    // a number stays checked as one
    let words = add_observation(
        &mcp,
        json!({"name": "Synthetic count", "value": "twelve thousand", "category": "lab", "timing": {"date": "2024-03-03"}}),
    )
    .await?
    .err();
    assert_eq!(words["code"], "bad_input");
    Ok(())
}

/// The lab's printed range and flag can be added, corrected without touching the number, and
/// cleared; the interpretation is judged again from the new range and the old revision stays.
#[tokio::test]
async fn a_printed_range_and_flag_can_be_added_corrected_and_cleared() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    let queued = add_observation(
        &mcp,
        json!({"name": "Synthetic count", "value": "92", "unit": "mg/dL", "range": "< 100", "flag": "N",
               "category": "lab", "timing": {"date": "2024-03-03"}}),
    )
    .await?
    .ok();
    let first = accept_correction(&w, queued).await?;
    let added = get_observation(&mut conn, first)
        .await?
        .ok_or_else(|| anyhow::anyhow!("added"))?;
    assert_eq!(added.printed_ref_range.as_deref(), Some("< 100"));
    assert_eq!(added.printed_flag.as_deref(), Some("N"));
    assert_eq!(added.ref_high, Some(100.into()));
    assert_eq!(added.interpretation.as_deref(), Some("N"));

    // only the range changes: the number stays, the interpretation follows the new range
    let queued = propose_correction(&mcp, first, json!({"range": "< 90", "flag": null}))
        .await?
        .ok();
    let second = accept_correction(&w, queued).await?;
    let corrected = get_observation(&mut conn, second)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected"))?;
    assert_ne!(second, first);
    assert_eq!(corrected.printed_value, "92");
    assert_eq!(corrected.value_num, Some(92.into()));
    assert_eq!(corrected.printed_ref_range.as_deref(), Some("< 90"));
    assert_eq!(corrected.printed_flag, None);
    assert_eq!(corrected.ref_high, Some(90.into()));
    assert_eq!(corrected.interpretation.as_deref(), Some("H"));
    let original = get_observation(&mut conn, first)
        .await?
        .ok_or_else(|| anyhow::anyhow!("original revision"))?;
    assert_eq!(original.printed_ref_range.as_deref(), Some("< 100"));

    // null clears the range
    let queued = propose_correction(&mcp, second, json!({"range": null})).await?.ok();
    let third = accept_correction(&w, queued).await?;
    let cleared = get_observation(&mut conn, third)
        .await?
        .ok_or_else(|| anyhow::anyhow!("cleared"))?;
    assert_eq!(cleared.printed_ref_range, None);
    assert_eq!((cleared.ref_low, cleared.ref_high), (None, None));
    assert_eq!(cleared.value_num, Some(92.into()));
    Ok(())
}

/// A printed flag belongs to the value printed beside it (#370): a correction of the value or the
/// unit that leaves `flag` out drops it, as hand entry and structured corrections do, so 5.1 mmol/L
/// never shows the "N" printed beside 95 mg/dL. A flag sent with the correction wins, and an edit
/// that keeps the value and unit keeps the flag.
#[tokio::test]
async fn a_value_or_unit_correction_drops_the_flag_printed_beside_the_old_value() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let queued = add_observation(
        &mcp,
        json!({"name": "Synthetic count", "value": "95", "unit": "mg/dL", "range": "70 - 100", "flag": "N",
               "category": "lab", "timing": {"date": "2024-03-03"}}),
    )
    .await?
    .ok();
    let first = accept_correction(&w, queued).await?;
    let flag = async |id| -> anyhow::Result<Option<String>> {
        let saved = get_observation(&mut *w.conn().await?, id).await?;
        Ok(saved.ok_or_else(|| anyhow::anyhow!("observation {id}"))?.printed_flag)
    };
    assert_eq!(flag(first).await?.as_deref(), Some("N"));

    // only the printed range changes, the value and unit stay: the flag stays
    let queued = propose_correction(&mcp, first, json!({"range": "70 - 110"}))
        .await?
        .ok();
    let kept = accept_correction(&w, queued).await?;
    assert_eq!(flag(kept).await?.as_deref(), Some("N"));

    // a new value and unit with no flag: the old flag goes
    let queued = propose_correction(&mcp, kept, json!({"value": "5.1", "unit": "mmol/L"}))
        .await?
        .ok();
    let second = accept_correction(&w, queued).await?;
    let corrected = get_observation(&mut *w.conn().await?, second)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected"))?;
    assert_eq!(corrected.printed_flag, None);
    assert_ne!(
        corrected.interpretation.as_deref(),
        Some("N"),
        "{:?}",
        corrected.interpretation
    );

    // a new value with a flag sent: the sent flag is stored
    let queued = propose_correction(&mcp, second, json!({"value": "6.2", "flag": "H"}))
        .await?
        .ok();
    let third = accept_correction(&w, queued).await?;
    assert_eq!(flag(third).await?.as_deref(), Some("H"));
    Ok(())
}

#[tokio::test]
async fn printed_range_and_flag_reject_blank_edits() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let id = glucose_with_display_unit(&w).await?;
    for field in ["range", "flag"] {
        let response = propose_correction(&mcp, id, json!({(field): " \t "})).await?;
        assert!(response.is_error, "{field} accepted a blank string");
        assert_eq!(response.err()["code"], "bad_input");
    }
    Ok(())
}

#[tokio::test]
async fn printed_range_and_flag_edits_keep_stored_ucum_and_canonical_value() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let mut id = glucose_with_display_unit(&w).await?;
    for patch in [json!({"range": "< 90"}), json!({"flag": "H"})] {
        let queued = propose_correction(&mcp, id, patch.clone()).await?.ok();
        id = accept_correction(&w, queued).await?;
        let saved = get_observation(&mut *w.conn().await?, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("corrected glucose"))?;
        assert_eq!(saved.unit_ucum.as_deref(), Some("mg/dL"));
        assert_eq!(saved.value_canonical, Some("5.27".parse()?));
        assert_eq!(saved.unit_canonical.as_deref(), Some("mmol/L"));
        assert_eq!(saved.printed_ref_range.as_deref(), Some("< 90"));
        assert_eq!(saved.printed_flag.as_deref(), patch["flag"].as_str());
        assert_eq!(saved.interpretation.as_deref(), Some("H"));
    }
    Ok(())
}

#[tokio::test]
async fn printed_range_replacement_uses_the_report_language() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let document = synthetic_document(&w, "lab_report", json!({})).await?;
    for (report, lang, bound, interpretation) in [
        (Some("es"), "en", "1.2", "H"),
        (Some("en"), "es", "1200", "N"),
        (None, "es", "1.2", "H"),
    ] {
        let token = w.token(Tok { lang, ..Tok::default() }).await?;
        let mcp = w.connect(&token).await?;
        sqlx::query("update document set language = $1 where id = $2")
            .bind(report)
            .bind(document)
            .execute(&w.db.pool)
            .await?;
        let doc = report.map(|_| document);
        let row = observation(
            &w,
            json!({
                "category": "laboratory", "source_kind": "clinical", "document_id": doc,
                "printed_name": "Synthetic marker", "printed_value": "1.3", "value_num": "1.3",
                "printed_ref_range": "< 2", "ref_high": "2", "interpretation": "N"
            }),
            SrcIn::manual(Some(w.user("alex"))),
        )
        .await?;
        let queued = propose_correction(&mcp, row.id, json!({"range": "< 1,200"}))
            .await?
            .ok();
        let id = accept_correction(&w, queued).await?;
        let saved = get_observation(&mut *w.conn().await?, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("corrected range"))?;
        assert_eq!(saved.ref_high, Some(bound.parse()?));
        assert_eq!(saved.interpretation.as_deref(), Some(interpretation));
    }
    Ok(())
}

fn text_of(value: &Value) -> Option<&str> {
    value.as_str().or_else(|| value["text"].as_str())
}

#[tokio::test]
async fn a_catalogue_document_links_as_a_label_and_opens_from_the_record() -> R {
    let w = world().await?;
    let prefix = w.doc_id.simple().to_string()[..8].to_string();
    for mode in ["full", "pseudonymous"] {
        let mcp = w
            .connect(
                &w.token(Tok {
                    identity_mode: mode,
                    ..Tok::default()
                })
                .await?,
            )
            .await?;
        let docs = mcp.call("list_documents", json!({"profile": "alex"})).await?.ok();
        let doc = docs["data"]["documents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["doc_id"].as_str())
            .find(|d| d.ends_with(&prefix))
            .ok_or_else(|| anyhow::anyhow!("{mode}: catalogue entry in {docs}"))?
            .to_string();
        let name = format!("Synthetic labelled medicine {mode}");
        let queued = mcp
            .call(
                "propose_change",
                json!({
                    "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "medication", "op": "add",
                    "fields": {"name": name, "label_document_id": doc}
                }),
            )
            .await?
            .ok();
        assert_eq!(queued["data"]["status"], "queued_for_review", "{mode}");
        accept_correction(&w, queued).await?;
        let listed = mcp
            .call("list_records", json!({"profile": "alex", "kind": "medication"}))
            .await?
            .ok();
        let record = listed["data"]["records"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| text_of(&r["fields"]["name"]) == Some(name.as_str()))
            .ok_or_else(|| anyhow::anyhow!("{mode}: new medication in {listed}"))?;
        let label = record["fields"]["label_document_ids"][0]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("{mode}: label in {record}"))?
            .to_string();
        // the record's own reference opens the page, as the catalogue's does
        for reference in [label.as_str(), doc.as_str()] {
            let page = mcp
                .call_tool("get_document_page", json!({"doc_id": reference, "page": 1}))
                .await?;
            assert!(!page.is_error, "{mode} {reference}: {}", page.text);
        }
    }
    Ok(())
}

/// A lab candidate with a printed range and the bounds read from it, held for review.
async fn held_candidate_with_a_range(w: &World, conn: &mut sqlx::PgConnection) -> anyhow::Result<Uuid> {
    use ownhealth_core::acceptance::Check;
    use ownhealth_core::review::{self, RouteFact};

    let candidate = ObservationIn::from_json(json!({
        "profile_id": w.pid("alex"),
        "category": "laboratory",
        "source_kind": "clinical",
        "printed_name": "Synthetic glucose",
        "printed_value": "92",
        "printed_unit": "mg/dL",
        "value_num": "92",
        "alias_group": "synthetic",
        "derivation_version": "test",
        "printed_ref_range": "70 - 90",
        "ref_low": "70",
        "ref_high": "90",
        "ref_applies": {"sex": "M"},
        "interpretation": "H",
        "effective_at": "2024-03-03T00:00:00Z"
    }))?;
    let src = SrcIn::manual(Some(w.user("alex")));
    let held = review::route_fact(
        conn,
        RouteFact::new(
            &candidate,
            ownhealth_core::observations::EffectivePrecision::Unspecified,
            &src,
            &[Check::fail("range", "range_parse")],
            0.99,
            "rules_text",
            "matched",
        ),
    )
    .await?;
    held.review_item_id.ok_or_else(|| anyhow::anyhow!("held item"))
}

#[tokio::test]
async fn review_refuses_bounds_with_a_cleared_printed_range() -> R {
    let w = world().await?;
    let mut conn = w.conn().await?;
    let item_id = held_candidate_with_a_range(&w, &mut conn).await?;
    let refused = ownhealth_core::review::accept(
        &mut conn,
        item_id,
        w.user("alex"),
        Some(&json!({"printed_ref_range": null, "ref_high": "100"})),
    )
    .await;
    let refusal = refused.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(
        refusal.contains("cleared printed range"),
        "a cleared printed range with a numeric bound must be refused: {refusal:?}"
    );
    Ok(())
}

#[tokio::test]
async fn clearing_a_printed_range_in_review_clears_its_bounds() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mut conn = w.conn().await?;
    let item_id = held_candidate_with_a_range(&w, &mut conn).await?;
    let created = ownhealth_core::review::accept(
        &mut conn,
        item_id,
        w.user("alex"),
        Some(&json!({"printed_ref_range": null})),
    )
    .await?;
    let accepted = get_observation(&mut conn, created[0])
        .await?
        .ok_or_else(|| anyhow::anyhow!("accepted candidate"))?;
    assert_eq!(accepted.printed_ref_range, None);
    assert_eq!((accepted.ref_low, accepted.ref_high), (None, None));
    assert_eq!(accepted.ref_applies, None);
    // the high flag came from the range: without the range it is unsupported
    assert_eq!(accepted.interpretation, None);
    Ok(())
}

#[tokio::test]
async fn a_null_range_correction_clears_stale_bounds() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    // a row holding numeric bounds without the printed range they came from
    let stale = observation(
        &w,
        json!({
            "category": "laboratory",
            "source_kind": "clinical",
            "printed_name": "Synthetic glucose",
            "printed_value": "92",
            "printed_unit": "mg/dL",
            "value_num": "92",
            "printed_ref_range": null,
            "ref_low": "70",
            "ref_high": "90",
            "ref_applies": {"sex": "M"},
            "interpretation": "H"
        }),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, stale.id, json!({"range": null})).await?.ok();
    let corrected_id = accept_correction(&w, queued).await?;
    let corrected = get_observation(&mut conn, corrected_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected stale bounds"))?;
    assert_eq!(corrected.printed_ref_range, None);
    assert_eq!((corrected.ref_low, corrected.ref_high), (None, None));
    assert_eq!(corrected.ref_applies, None);
    assert_eq!(corrected.interpretation, None);
    Ok(())
}

#[tokio::test]
async fn a_date_only_correction_repicks_an_age_banded_numeric_range() -> R {
    use ownhealth_core::observations::get_observation;
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    sqlx::query("update profile set birth_date = date '2006-03-03' where id = $1")
        .bind(w.pid("alex"))
        .execute(&w.db.pool)
        .await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    let banded = observation(
        &w,
        json!({
            "category": "laboratory", "printed_name": "Synthetic banded", "printed_value": "60",
            "value_num": "60", "printed_ref_range": "Children: <40; Adults: <80",
            "interpretation": "H", "ref_high": "40", "ref_applies": {"age_max": 17}
        }),
        source,
    )
    .await?;
    let queued = propose_correction(&mcp, banded.id, json!({"timing": {"date": "2024-03-03"}}))
        .await?
        .ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected banded"))?;
    assert_eq!(saved.ref_high, Some(80.into()));
    assert_eq!(saved.ref_applies, Some(json!({"age_min": 18})));
    assert_eq!(saved.interpretation.as_deref(), Some("N"));
    Ok(())
}

#[tokio::test]
async fn correcting_a_date_only_observation_without_timing_keeps_local_date() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, ObservationIn, commit_observation, get_observation,
    };
    use ownhealth_core::provenance::SrcRef;

    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-07T00:30:00+01:00")?;
    let mut conn = w.conn().await?;
    let orig = commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: w.pid("alex"),
            category: "laboratory".into(),
            source_kind: "self_reported".into(),
            printed_name: "Synthetic date marker".into(),
            printed_value: "60".into(),
            printed_unit: None,
            printed_ref_range: None,
            printed_flag: None,
            value_num: Some(60.into()),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_date_marker".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: None,
            derivation_version: "v".into(),
            effective_at: at,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;
    drop(conn);

    // Correct value only (no timing field): must keep Date precision and 2026-12-07 (not UTC 2026-12-06).
    let queued = propose_correction(&mcp, orig.id, json!({"value": "61"})).await?.ok();
    let id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected date row"))?;
    assert_eq!(saved.precision(), EffectivePrecision::Date);
    assert_eq!(saved.effective_date, chrono::NaiveDate::from_ymd_opt(2026, 12, 7));
    assert_eq!(saved.effective_at, at.with_timezone(&chrono::Utc));
    Ok(())
}

/// A lab row of profile alex with a printed range, stored with the given timing.
async fn banded_row(
    w: &World,
    name: &str,
    range: &str,
    value: i64,
    (ref_high, applies): (Option<i64>, Option<Value>),
    at: &str,
    date: Option<&str>,
) -> anyhow::Result<Uuid> {
    use ownhealth_core::observations::{CommitOptions, EffectivePrecision, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let mut conn = w.conn().await?;
    Ok(commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: w.pid("alex"),
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: name.into(),
            printed_value: value.to_string(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: Some(range.into()),
            printed_flag: None,
            value_num: Some(value.into()),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: ref_high.map(Into::into),
            ref_applies: applies,
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_banded".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(value.into()),
            unit_canonical: Some("mg/dL".into()),
            interpretation: Some("N".into()),
            derivation_version: "v".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339(at)?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        CommitOptions {
            effective_precision: if date.is_some() {
                EffectivePrecision::Date
            } else {
                EffectivePrecision::Exact
            },
            effective_date: date.map(str::parse).transpose()?,
            ..CommitOptions::new("person")
        },
    )
    .await?
    .id)
}

async fn proposal_checks(w: &World, queued: &Value) -> anyhow::Result<Vec<Value>> {
    let id: Uuid = queued["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("proposal_id: {queued}"))?
        .parse()?;
    let payload: Value = sqlx::query_scalar("select payload from review_item where id = $1")
        .bind(id)
        .fetch_one(&mut *w.conn().await?)
        .await?;
    Ok(payload["checks"].as_array().cloned().unwrap_or_default())
}

#[tokio::test]
async fn a_value_correction_picks_the_band_of_the_stored_local_date() -> R {
    use ownhealth_core::observations::get_observation;

    let w = world().await?;
    let pid = w.pid("alex");
    let mcp = w.connect(&w.tok().await?).await?;
    sqlx::query("update profile set birth_date = '2008-12-07' where id = $1")
        .bind(pid)
        .execute(&mut *w.conn().await?)
        .await?;
    // a date-only result of the 18th birthday whose stored instant is still 6 December in UTC
    let id = banded_row(
        &w,
        "Synthetic birthday band",
        "Children: <40; Adults: <80",
        60,
        (Some(80), Some(json!({"age_min": 18}))),
        "2026-12-07T00:30:00+01:00",
        Some("2026-12-07"),
    )
    .await?;
    let queued = propose_correction(&mcp, id, json!({"value": "61"})).await?.ok();
    let saved_id = accept_correction(&w, queued).await?;
    let saved = get_observation(&mut *w.conn().await?, saved_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("saved"))?;
    assert_eq!(saved.local_date().to_string(), "2026-12-07");
    assert_eq!(saved.ref_high, Some(80.into()), "the adult band of the stored date");
    assert_eq!(saved.ref_applies, Some(json!({"age_min": 18})));
    assert_eq!(saved.interpretation.as_deref(), Some("N"));
    Ok(())
}

#[tokio::test]
async fn a_same_day_timing_correction_still_reports_an_unreadable_range() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mcp = w.connect(&w.tok().await?).await?;
    sqlx::query("update profile set sex_at_birth = null where id = $1")
        .bind(pid)
        .execute(&mut *w.conn().await?)
        .await?;
    let id = banded_row(
        &w,
        "Synthetic sexed same day",
        "Men: 10 - 20; Women: 15 - 25",
        18,
        (Some(20), Some(json!({"sex": "male"}))),
        "2025-06-15T12:00:00Z",
        Some("2025-06-15"),
    )
    .await?;
    // the date-only result gets an exact time on the same day: no band applies to an unknown sex
    let queued = propose_correction(
        &mcp,
        id,
        json!({"timing": {"effective_at": "2025-06-15T09:00:00+00:00"}}),
    )
    .await?
    .ok();
    let checks = proposal_checks(&w, &queued).await?;
    assert!(
        checks
            .iter()
            .any(|c| c["code"] == "range_parse" && c["severity"] == "warning"),
        "same-day timing correction must surface range_parse: {checks:?}"
    );
    Ok(())
}

#[tokio::test]
async fn propose_correction_surfaces_failed_range_parse_check() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, ObservationIn, commit_observation, get_observation,
    };
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let w = world().await?;
    let pid = w.pid("alex");
    let mcp = w.connect(&w.tok().await?).await?;

    let mut conn = w.conn().await?;
    sqlx::query("update profile set sex_at_birth = null where id = $1")
        .bind(pid)
        .execute(&mut *conn)
        .await?;
    let at = chrono::DateTime::parse_from_rfc3339("2025-06-15T12:00:00Z")?;
    let orig = commit_observation(
        &mut conn,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic sexed marker".into(),
            printed_value: "18".into(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: Some("Men: 10 - 20; Women: 15 - 25".into()),
            printed_flag: None,
            value_num: Some(18.into()),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: Some(10.into()),
            ref_high: Some(20.into()),
            ref_applies: Some(json!({"sex": "male"})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_sexed_marker".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(18.into()),
            unit_canonical: Some("mg/dL".into()),
            interpretation: Some("N".into()),
            derivation_version: "v".into(),
            effective_at: at,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;
    drop(conn);

    // Path 1: date-only correction (existing value unchanged).
    let queued_date = propose_correction(&mcp, orig.id, json!({"timing": {"date": "2025-06-16"}}))
        .await?
        .ok();
    let date_proposal_id: Uuid = queued_date["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("date proposal_id"))?
        .parse()?;
    let date_payload: Value = sqlx::query_scalar("select payload from review_item where id = $1")
        .bind(date_proposal_id)
        .fetch_one(&mut *w.conn().await?)
        .await?;
    let date_checks = date_payload["checks"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("checks array: {date_payload}"))?;
    assert!(
        date_checks
            .iter()
            .any(|c| c["code"] == "range_parse" && c["severity"] == "warning"),
        "date-only correction must surface range_parse warning: {date_payload}"
    );

    // Path 2: value + date correction.
    let queued_val = propose_correction(&mcp, orig.id, json!({"value": "19", "timing": {"date": "2025-06-17"}}))
        .await?
        .ok();
    let val_proposal_id: Uuid = queued_val["data"]["proposal_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("val proposal_id"))?
        .parse()?;
    let val_payload: Value = sqlx::query_scalar("select payload from review_item where id = $1")
        .bind(val_proposal_id)
        .fetch_one(&mut *w.conn().await?)
        .await?;
    let val_checks = val_payload["checks"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("checks array: {val_payload}"))?;
    assert!(
        val_checks
            .iter()
            .any(|c| c["code"] == "range_parse" && c["severity"] == "warning"),
        "value correction must surface range_parse warning: {val_payload}"
    );

    // Approving keeps stored bounds unchanged.
    let saved_id = accept_correction(&w, queued_val).await?;
    let saved = get_observation(&mut *w.conn().await?, saved_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("saved"))?;
    assert_eq!(saved.ref_low, Some(10.into()));
    assert_eq!(saved.ref_high, Some(20.into()));
    assert_eq!(saved.ref_applies, Some(json!({"sex": "male"})));
    Ok(())
}

#[tokio::test]
async fn timing_correction_resolves_an_imported_loinc_stored_with_padding() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    // the printed name resolves to nothing; only the imported code says what was measured
    let row = observation(
        &w,
        json!({"category": "laboratory", "source_kind": "clinical", "printed_name": "Synthetic panel item Q7",
               "printed_value": "95", "value_num": "95", "printed_unit": "mg/dL", "unit_ucum": "mg/dL",
               "loinc": "2345-7 ", "alias_group": "glucose", "derivation_version": "0"}),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, row.id, json!({"timing": {"date": "2024-03-03"}}))
        .await?
        .ok();
    let checks = queued["data"]["checks"].to_string();
    assert!(!checks.contains("loinc_unknown"), "{checks}");
    let id = accept_correction(&w, queued).await?;
    let saved = ownhealth_core::observations::get_observation(&mut *w.conn().await?, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected row"))?;
    assert_eq!(saved.alias_group, "glucose");
    assert_eq!(saved.unit_ucum.as_deref(), Some("mg/dL"));
    Ok(())
}

#[tokio::test]
async fn timing_correction_preserves_an_imported_loinc_and_category() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let vital = observation(
        &w,
        json!({"source_kind": "clinical", "printed_name": "Smoking status", "printed_value": "never",
               "value_text": "never", "value_code": "266919005", "loinc": "LOINC:72166-2"}),
        SrcIn::manual(Some(w.user("alex"))),
    )
    .await?;
    let queued = propose_correction(&mcp, vital.id, json!({"timing": {"date": "2024-03-03"}}))
        .await?
        .ok();
    let saved = accept_correction(&w, queued).await?;
    let mut conn = w.conn().await?;
    let row = ownhealth_core::observations::get_observation(&mut conn, saved)
        .await?
        .ok_or_else(|| anyhow::anyhow!("corrected observation"))?;
    assert_eq!(row.loinc.as_deref(), Some("LOINC:72166-2"));
    assert_eq!(row.category, "vital-signs");
    assert_eq!(row.value_code.as_deref(), Some("266919005"));
    Ok(())
}

/// A document collected on 2024-03-02 whose id starts with `like`'s 8 hex digits, so both answer to
/// one catalogue handle.
async fn document_sharing_handle(w: &World, like: Uuid, kind: &str, marker: &str) -> anyhow::Result<Uuid> {
    let made = synthetic_document_marked(w, kind, json!({}), marker).await?;
    let id = Uuid::parse_str(&format!(
        "{}{}",
        &like.simple().to_string()[..8],
        &Uuid::new_v4().simple().to_string()[8..]
    ))?;
    // the arrival row points at the old id, so it moves with the document
    let mut tx = w.db.pool.begin().await?;
    sqlx::query("delete from document_source where document_id = $1")
        .bind(made)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update document set id = $1, collected_at = '2024-03-02T12:00:00Z' where id = $2")
        .bind(id)
        .bind(made)
        .execute(&mut *tx)
        .await?;
    sqlx::query("insert into document_source (document_id, channel) values ($1, 'upload')")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(id)
}

async fn propose_label(mcp: &Client, medicine: Uuid, label: &str) -> anyhow::Result<ToolRes> {
    let listed = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "medication", "id": medicine}),
        )
        .await?
        .ok();
    let row = &listed["data"]["records"][0];
    mcp.call(
        "propose_change",
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "medication", "op": "correct",
            "target": {"id": row["id"], "version": row["version"]}, "reason": "Synthetic label",
            "fields": {"label_document_id": label},
        }),
    )
    .await
}

#[tokio::test]
async fn a_label_handle_counts_only_documents_the_token_can_open_and_keeps_its_document() -> R {
    use ownhealth_core::records::labels_of;

    let w = world().await?;
    // a document no MCP answer opens (its vendor's terms keep it from agents), and an open document
    // under the same handle
    let hidden = synthetic_document(&w, "wearables", json!({"provider": "oura"})).await?;
    sqlx::query("update document set collected_at = '2024-03-02T12:00:00Z' where id = $1")
        .bind(hidden)
        .execute(&w.db.pool)
        .await?;
    let shared = document_sharing_handle(&w, hidden, "other", " first").await?;
    let label = format!("doc_2024-03-02_{}", &hidden.simple().to_string()[..8]);
    let mcp = w
        .connect(&w.tok_scopes(scopes(&["read:records", "write:propose"])).await?)
        .await?;

    let medicine = clinical_record(&w, "medication", json!({"name": "Synthetic labelled medicine"})).await?;
    let queued = propose_label(&mcp, medicine, &label).await?.ok();
    assert_eq!(queued["data"]["status"], "queued_for_review", "{queued}");
    let saved = accept_correction(&w, queued).await?;
    assert_eq!(
        labels_of(&mut *w.conn().await?, &[saved]).await?,
        vec![(saved, vec![shared])]
    );

    // by approval time the handle names another open document: approval refuses instead of
    // attaching a document the proposal never named
    let other = clinical_record(&w, "medication", json!({"name": "Synthetic second medicine"})).await?;
    let queued = propose_label(&mcp, other, &label).await?.ok();
    assert_eq!(queued["data"]["status"], "queued_for_review", "{queued}");
    sqlx::query("update document set doc_type = 'wearables', flags = '{\"provider\": \"oura\"}' where id = $1")
        .bind(shared)
        .execute(&w.db.pool)
        .await?;
    let later = document_sharing_handle(&w, hidden, "other", " later").await?;
    assert!(accept_correction(&w, queued).await.is_err());
    let linked: i64 = sqlx::query_scalar("select count(*) from medication_label where document_id = $1")
        .bind(later)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(linked, 0);
    Ok(())
}

async fn attach_note_of_kind(w: &World, attach_to: &str, body: &str, kind: &str) -> R {
    let mut conn = w.conn().await?;
    let src = ensure_src(
        &mut conn,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        Some(w.pid("alex")),
    )
    .await?;
    sqlx::query(
        "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, effective_at, src_id) \
         values ($1, $2, 'person', $3, 'en', $4, $5, now(), $6)",
    )
    .bind(w.pid("alex"))
    .bind(kind)
    .bind(w.user("alex"))
    .bind(attach_to)
    .bind(body)
    .bind(src)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The note `fields.note` shows is the one a note correction replaces: the newest journal note. A
/// newer note of another kind is listed in note_ids only, so approving the correction never stops on it.
#[tokio::test]
async fn the_shown_note_is_the_journal_note_a_correction_replaces() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    let row = observation(&w, json!({"alias_group": "synthetic_note_kinds"}), source).await?;
    attach_note_of_kind(&w, &row.src_id, "Synthetic general note", "note").await?;
    let listed = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "observation", "id": row.id}),
        )
        .await?;
    let fields = listed_fields(&listed);
    assert_eq!(fields["note_ids"].as_array().map(Vec::len), Some(1), "{fields}");
    assert!(fields.get("note").is_none(), "{fields}");

    let queued = propose_correction(&mcp, row.id, json!({"note": "Synthetic journal note"}))
        .await?
        .ok();
    assert_eq!(queued["data"]["status"], "queued_for_review", "{queued}");
    let saved = accept_correction(&w, queued).await?;
    let listed = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "observation", "id": saved}),
        )
        .await?;
    assert_eq!(listed_fields(&listed)["note"]["text"], "Synthetic journal note");
    Ok(())
}

/// A note change names the note the agent read. The observation's version stays the same when a
/// person edits its note, so a change based on the older note is refused at submission.
#[tokio::test]
async fn a_note_change_based_on_an_edited_note_is_stale() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    let row = observation(&w, json!({"alias_group": "synthetic_note_read"}), source.clone()).await?;
    attach_journal(&w, &row.src_id, "Synthetic note A", Some(source.clone().into()), false).await?;
    let list = json!({"profile": "alex", "kind": "observation", "id": row.id});
    let read = listed_fields(&mcp.call("list_records", list.clone()).await?);
    assert_eq!(read["note"]["text"], "Synthetic note A");
    let read_note = read["note_id"].clone();
    assert!(read_note.is_string(), "{read}");
    let listed = mcp.call("list_records", list.clone()).await?.ok();
    let target = json!({"id": row.id, "version": listed["data"]["records"][0]["version"]});
    let change = |fields: Value| {
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
            "target": target, "reason": "Synthetic correction", "fields": fields,
        })
    };

    // a person edits the note to B before the agent submits
    sqlx::query("update note set status = 'superseded' where attach_to = $1")
        .bind(&row.src_id)
        .execute(&w.db.pool)
        .await?;
    attach_journal(&w, &row.src_id, "Synthetic note B", Some(source.into()), false).await?;
    let stale = mcp
        .call(
            "propose_change",
            change(json!({"note": "Synthetic fix", "note_id": read_note})),
        )
        .await?
        .err();
    assert_eq!(stale["code"], "stale_version", "{stale}");
    let missing = mcp
        .call("propose_change", change(json!({"note": "Synthetic fix"})))
        .await?
        .err();
    assert_eq!(missing["code"], "bad_input", "{missing}");
    assert_eq!(missing["field"], "fields.note_id", "{missing}");
    let alone = mcp
        .call("propose_change", change(json!({"value": "8", "note_id": read_note})))
        .await?
        .err();
    assert_eq!(alone["field"], "fields.note_id", "{alone}");

    let current = listed_fields(&mcp.call("list_records", list).await?)["note_id"].clone();
    let queued = mcp
        .call(
            "propose_change",
            change(json!({"note": "Synthetic fix", "note_id": current})),
        )
        .await?
        .ok();
    assert_eq!(queued["data"]["status"], "queued_for_review", "{queued}");
    let proposal: Uuid = serde_json::from_value(queued["data"]["proposal_id"].clone())?;
    let payload: Value = sqlx::query_scalar("select payload from review_item where id = $1")
        .bind(proposal)
        .fetch_one(&w.db.pool)
        .await?;
    // the stored patch keeps the note only
    assert!(payload["draft"]["fields"].get("note_id").is_none(), "{payload}");
    assert_eq!(payload["previous_fields"]["note"], "Synthetic note B");
    Ok(())
}

/// A note change queued before OwnHealth recorded which note it replaces cannot say which note the
/// proposer saw: approval refuses it with a stale-proposal answer and changes no note.
#[tokio::test]
async fn an_older_note_change_without_its_note_is_refused_at_approval() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let source = SrcIn::manual(Some(w.user("alex")));
    for (mode, replacement) in [("clear", Value::Null), ("replace", json!("Synthetic new note"))] {
        let row = observation(
            &w,
            json!({"alias_group": format!("synthetic_legacy_{mode}")}),
            source.clone(),
        )
        .await?;
        attach_journal(
            &w,
            &row.src_id,
            "Synthetic kept note",
            Some(source.clone().into()),
            false,
        )
        .await?;
        let queued = propose_correction(&mcp, row.id, json!({"note": replacement}))
            .await?
            .ok();
        let proposal: Uuid = serde_json::from_value(queued["data"]["proposal_id"].clone())?;
        sqlx::query("update review_item set payload = payload - 'replaces_note' where id = $1")
            .bind(proposal)
            .execute(&w.db.pool)
            .await?;
        let refused = accept_correction(&w, queued).await.err().map(|e| e.to_string());
        assert!(
            refused
                .as_deref()
                .is_some_and(|e| e.contains("stale_version") && e.contains("which note")),
            "{mode}: {refused:?}"
        );
        let notes: Vec<String> =
            sqlx::query_scalar("select body from note where status = 'current' and attach_to = $1 order by body")
                .bind(&row.src_id)
                .fetch_all(&w.db.pool)
                .await?;
        assert_eq!(notes, ["Synthetic kept note"], "{mode}");
        let open: String = sqlx::query_scalar("select status from review_item where id = $1")
            .bind(proposal)
            .fetch_one(&w.db.pool)
            .await?;
        assert_eq!(open, "open", "{mode}");
    }
    Ok(())
}

/// Wait until another backend of this test's database waits on a lock.
async fn until_a_backend_waits_on_a_lock(pool: &sqlx::PgPool) -> R {
    for _ in 0..600 {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity where datname = current_database() \
             and pid <> pg_backend_pid() and wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await?;
        if waiting > 0 {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::bail!("no backend waited on a lock")
}

/// An approval of a medication whose label names a document waits while a move or a retraction of
/// that document holds its locks, and then refuses: the label it was proposed with no longer names a
/// document of the profile, so no label is applied (#325).
#[tokio::test]
async fn a_label_approval_waits_for_a_move_or_retraction_of_its_document_and_applies_no_stale_label() -> R {
    use ownhealth_ingest_structured::retract::{WithdrawOp, retract_locked_document_facts};
    for change in ["move", "retract"] {
        let w = world().await?;
        let mcp = w.connect(&w.tok().await?).await?;
        let name = format!("Synthetic labelled medicine {change}");
        let queued = mcp
            .call(
                "propose_change",
                json!({
                    "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "medication", "op": "add",
                    "fields": {"name": name, "label_document_id": w.doc_id}
                }),
            )
            .await?
            .ok();
        assert_eq!(queued["data"]["status"], "queued_for_review", "{change}: {queued}");
        let proposal: Uuid = serde_json::from_value(queued["data"]["proposal_id"].clone())?;

        // the change of the document holds its locks: the source profile, the destination and the row
        let mut mover = w.db.pool.begin().await?;
        let to = (change == "move").then(|| w.pid("sam"));
        let locked = ownhealth_core::review_locks::lock_document_for_change(&mut mover, w.doc_id, to).await?;

        let (rt, pool) = (w.rt.clone(), w.db.pool.clone());
        let reviewer = Principal::session(w.user("alex"), w.family.household_id);
        let approval = tokio::spawn(async move {
            let mut tx = pool.begin().await?;
            let ids = change::accept_queued(&mut tx, &rt, &reviewer, proposal, None)
                .await
                .map_err(|err| anyhow::anyhow!("{err:?}"))?;
            tx.commit().await?;
            anyhow::Ok(ids)
        });
        until_a_backend_waits_on_a_lock(&w.db.pool).await?;
        assert!(
            !approval.is_finished(),
            "{change}: the approval did not wait for the document's change"
        );

        let (op, reason) = match change {
            "move" => (WithdrawOp::Move, "document moved to another profile"),
            _ => (WithdrawOp::Retract, "entered in error"),
        };
        retract_locked_document_facts(&mut mover, w.doc_id, reason, &locked, true, op).await?;
        let sql = match change {
            "move" => "update document set profile_id = $2 where id = $1",
            _ => {
                "update document set status = 'retracted', status_reason = 'entered in error' where id = $1 and $2::uuid is null"
            }
        };
        sqlx::query(sql).bind(w.doc_id).bind(to).execute(&mut *mover).await?;
        mover.commit().await?;

        let outcome = approval.await?;
        assert!(outcome.is_err(), "{change}: a stale label applied: {outcome:?}");
        let labels: i64 = sqlx::query_scalar("select count(*) from medication_label where document_id = $1")
            .bind(w.doc_id)
            .fetch_one(&w.db.pool)
            .await?;
        assert_eq!(labels, 0, "{change}");
        let added: i64 = sqlx::query_scalar("select count(*) from medication_statement where name = $1")
            .bind(&name)
            .fetch_one(&w.db.pool)
            .await?;
        assert_eq!(
            added, 0,
            "{change}: the medication was added with a label it can no longer name"
        );
    }
    Ok(())
}

/// Issue 432: an agent that may not read reproductive facts (no `read:sensitive`) gets the same
/// checks for a correction dated inside a recorded pregnancy as for one dated outside it: it is
/// judged as if no pregnancy were recorded, so `range_parse` never tells it the pregnancy.
#[tokio::test]
async fn a_correction_proposal_never_tells_an_agent_without_sensitive_read_of_a_pregnancy() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(pid)
        .execute(&mut *conn)
        .await?;
    let mut stored = Vec::new();
    for at in ["2025-06-15T12:00:00Z", "2025-06-16T12:00:00Z"] {
        let row = ObservationIn::from_json(json!({
            "profile_id": pid, "category": "laboratory", "source_kind": "clinical",
            "printed_name": "Synthetic banded marker", "printed_value": "18", "printed_unit": "mg/dL",
            "printed_ref_range": "Women: 15 - 25; Pregnancy: 12 - 20",
            "alias_group": "synthetic_banded_marker", "derivation_version": "test", "effective_at": at
        }))?;
        let committed = commit_observation(
            &mut conn,
            &row,
            &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
            CommitOptions::new("person"),
        )
        .await?;
        stored.push(committed.id);
    }
    log::add(
        &mut conn,
        kinds::PREGNANCY_EPISODE,
        pid,
        json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"})
            .as_object()
            .unwrap_or_else(|| panic!("object")),
        &[],
        &SrcRef::New(SrcIn::manual(None)),
        &WriteOptions::new("person", true),
    )
    .await?;
    drop(conn);
    let mcp = w
        .connect(&w.tok_scopes(scopes(&["read:labs", "write:propose"])).await?)
        .await?;
    let codes = |queued: &Value| -> Vec<String> {
        queued["data"]["checks"]
            .as_array()
            .map(|c| {
                c.iter()
                    .map(|c| c["code"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    // the control: a date no pregnancy covers
    let outside = propose_correction(&mcp, stored[0], json!({"timing": {"date": "2025-06-20"}}))
        .await?
        .ok();
    let inside = propose_correction(&mcp, stored[1], json!({"timing": {"date": "2026-04-10"}}))
        .await?
        .ok();
    assert!(!codes(&inside).contains(&"range_parse".to_string()), "{inside}");
    assert_eq!(codes(&inside), codes(&outside), "{inside} {outside}");
    Ok(())
}

/// `text`, a JSON answer, with what must differ between two databases for the same data replaced,
/// and nothing else: each UUID (row ids) becomes `<uuid>`; each value of a `src` field (the source
/// id) becomes `<src>` and each value of a `version` field (an HMAC of the row id under the token's
/// id, so random per database) becomes `<version>`, wherever they appear, the text line included;
/// each RFC 3339 instant (`generated_at`, `recorded_at`) becomes `<instant>`. Field names, counts,
/// order and every other value are compared as sent.
fn ids_normalized(text: &str) -> anyhow::Result<String> {
    let parsed: Value = serde_json::from_str(text)?;
    let mut text = text.to_owned();
    for (key, prefix, mark) in [("src", "src_", "<src>"), ("version", "version_", "<version>")] {
        let mut values = std::collections::BTreeSet::new();
        field_values(&parsed, key, prefix, &mut values);
        for value in values {
            text = text.replace(&value, mark);
        }
    }
    let uuid = regex::Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")?;
    let instant = regex::Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})")?;
    let text = uuid.replace_all(&text, "<uuid>");
    Ok(instant.replace_all(&text, "<instant>").into_owned())
}

/// Every string value of a `key` field anywhere in `v` that starts with `prefix`.
fn field_values(v: &Value, key: &str, prefix: &str, out: &mut std::collections::BTreeSet<String>) {
    match v {
        Value::Object(m) => {
            for (k, child) in m {
                match child {
                    Value::String(s) if k == key && s.starts_with(prefix) => {
                        out.insert(s.clone());
                    }
                    _ => field_values(child, key, prefix, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|child| field_values(child, key, prefix, out)),
        _ => {}
    }
}

/// Issue 548: the same call sent again is answered with the checks its caller may be shown now. An agent
/// that lost `read:sensitive` since its first call no longer reads the warning a recorded pregnancy
/// gave, and everything else in the answer stays. Once the proposal is gone, the answer has no checks.
#[tokio::test]
async fn a_repeated_correction_is_answered_with_the_checks_the_agent_may_read_now() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(pid)
        .execute(&mut *conn)
        .await?;
    let row = ObservationIn::from_json(json!({
        "profile_id": pid, "category": "laboratory", "source_kind": "clinical",
        "printed_name": "Synthetic banded marker", "printed_value": "18", "printed_unit": "mg/dL",
        "printed_ref_range": "Women: 15 - 25; Pregnancy: 12 - 20",
        "alias_group": "synthetic_banded_marker", "derivation_version": "test",
        "effective_at": "2026-04-10T12:00:00Z"
    }))?;
    let src = SrcRef::New(SrcIn::manual(Some(w.user("alex"))));
    let stored = commit_observation(&mut conn, &row, &src, CommitOptions::new("person"))
        .await?
        .id;
    log::add(
        &mut conn,
        kinds::PREGNANCY_EPISODE,
        pid,
        json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"})
            .as_object()
            .unwrap_or_else(|| panic!("object")),
        &[],
        &SrcRef::New(SrcIn::manual(None)),
        &WriteOptions::new("person", true),
    )
    .await?;
    let mcp = w
        .connect(
            &w.tok_scopes(scopes(&["read:labs", "read:sensitive", "write:propose"]))
                .await?,
        )
        .await?;
    let listed = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "observation", "id": stored}),
        )
        .await?
        .ok();
    let call = json!({
        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
        "target": {"id": stored, "version": listed["data"]["records"][0]["version"]},
        "reason": "Synthetic correction", "fields": {"value": "22"},
    });
    let first = mcp.call("propose_change", call.clone()).await?.ok()["data"].clone();
    assert_eq!(
        first["checks"],
        json!([{"code": "range_parse", "severity": "warning"}]),
        "{first}"
    );
    // the control: while the agent may read it, the repeated call is answered as the first one
    let again = mcp.call("propose_change", call.clone()).await?.ok()["data"].clone();
    assert_eq!(again, first);

    sqlx::query(
        "update profile_grant set categories = array_remove(categories, 'read:sensitive') \
         where user_id = $1 and profile_id = $2",
    )
    .bind(w.user("alex"))
    .bind(pid)
    .execute(&mut *conn)
    .await?;
    let mut withheld = first.clone();
    withheld["checks"] = json!([]);
    let lost = mcp.call("propose_change", call.clone()).await?.ok()["data"].clone();
    assert_eq!(lost, withheld, "the repeated answer tells of the pregnancy");

    let proposal: Uuid = serde_json::from_value(first["proposal_id"].clone())?;
    sqlx::query("delete from review_item where id = $1")
        .bind(proposal)
        .execute(&mut *conn)
        .await?;
    let gone = mcp.call("propose_change", call).await?.ok()["data"].clone();
    assert_eq!(gone, withheld);
    Ok(())
}

/// What one pregnancy scenario of [`an_approved_correction_stores_the_same_row_whatever_the_pregnancy`]
/// gave: the agent's answer, its observation search after approval (as sent, with only ids and
/// instants normalized), the stored proposal, the row its approval stored, and the flag a token
/// with `read:sensitive` reads.
struct ProposedInPregnancy {
    answer: Value,
    search: String,
    searched_flag: Option<Value>,
    stored_checks: Value,
    row: (Option<String>, Option<bool>, Vec<String>),
    sensitive_flag: Option<Value>,
    sensitive_trend: Value,
}

/// The same data for Alex in both scenarios, inserted in the same order; `pregnant` adds only a
/// pregnancy covering the result's date.
async fn propose_in_pregnancy(pregnant: bool) -> anyhow::Result<ProposedInPregnancy> {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    let w = world().await?;
    let pid = w.pid("alex");
    let mut conn = w.conn().await?;
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(pid)
        .execute(&mut *conn)
        .await?;
    let row = ObservationIn::from_json(json!({
        "profile_id": pid, "category": "laboratory", "source_kind": "clinical",
        "printed_name": "Synthetic banded marker", "printed_value": "18", "printed_unit": "mg/dL",
        "printed_ref_range": "Women: 15 - 25; Pregnancy: 12 - 20",
        "alias_group": "synthetic_banded_marker", "derivation_version": "test",
        "effective_at": "2026-04-10T12:00:00Z"
    }))?;
    let stored = commit_observation(
        &mut conn,
        &row,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        CommitOptions::new("person"),
    )
    .await?;
    if pregnant {
        log::add(
            &mut conn,
            kinds::PREGNANCY_EPISODE,
            pid,
            json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"})
                .as_object()
                .unwrap_or_else(|| panic!("object")),
            &[],
            &SrcRef::New(SrcIn::manual(None)),
            &WriteOptions::new("person", true),
        )
        .await?;
    }
    drop(conn);
    // an agent without read:sensitive
    let mcp = w
        .connect(&w.tok_scopes(scopes(&["read:labs", "write:propose"])).await?)
        .await?;
    // 22 is inside the band for women and outside the band for pregnancy
    let queued = propose_correction(&mcp, stored.id, json!({"value": "22"})).await?.ok();
    let proposal: Uuid = serde_json::from_value(queued["data"]["proposal_id"].clone())?;
    let stored_checks: Value = sqlx::query_scalar("select payload->'checks' from review_item where id = $1")
        .bind(proposal)
        .fetch_one(&w.db.pool)
        .await?;
    let mut answer = queued["data"].clone();
    if let Some(answer) = answer.as_object_mut() {
        answer.shift_remove("proposal_id");
        answer.shift_remove("review_url");
    }
    // a person approves it; no re-derivation job runs before the row is read
    let corrected = accept_correction(&w, queued).await?;
    let row: (Option<String>, Option<bool>, Vec<String>) = sqlx::query_as(
        "select interpretation, (ref_basis->>'assumed_not_pregnant')::boolean, sensitivity \
         from observation where id = $1",
    )
    .bind(corrected)
    .fetch_one(&w.db.pool)
    .await?;
    // the agent reads the result back
    let search_args = json!({"profile": "alex", "query": "Synthetic banded marker", "detail": "full"});
    let search = mcp.call("search_observations", search_args.clone()).await?;
    assert!(!search.is_error, "{}", search.sc);
    // a token with read:sensitive reads the row with the pregnancy applied, in the search and in the trend
    let group: String = sqlx::query_scalar("select alias_group from observation where id = $1")
        .bind(corrected)
        .fetch_one(&w.db.pool)
        .await?;
    let sensitive = w
        .connect(&w.tok_scopes(scopes(&["read:labs", "read:sensitive"])).await?)
        .await?;
    let full = sensitive.call("search_observations", search_args).await?.ok();
    let trend = sensitive
        .call("get_trend", json!({"profile": "alex", "code": group}))
        .await?
        .ok();
    Ok(ProposedInPregnancy {
        answer,
        searched_flag: first_flag(&search.sc["data"]),
        sensitive_flag: first_flag(&full["data"]),
        sensitive_trend: trend["data"]["points"].clone(),
        search: ids_normalized(&dumps(&search.raw))?,
        stored_checks,
        row,
    })
}

/// The `flag` of the first result in a search answer's data (null when it has none), or none when
/// the answer holds no result.
fn first_flag(data: &Value) -> Option<Value> {
    fn go(v: &Value) -> Option<Value> {
        match v {
            Value::Object(m) if m.contains_key("value") && m.contains_key("date") => {
                Some(m.get("flag").cloned().unwrap_or(Value::Null))
            }
            Value::Object(m) => m.values().find_map(go),
            Value::Array(a) => a.iter().find_map(go),
            _ => None,
        }
    }
    go(data)
}

/// Issues 432 and 517: an agent without `read:sensitive` is shown a judgement made without a recorded
/// pregnancy, and the row its approval stores is judged that way too. The proposal keeps the
/// same checks in both, and the review card picks them when it is read (issue 522). The two scenarios differ only by that
/// pregnancy. The agent's answer is the same, and so is its observation search of the row, byte for
/// byte once ids and instants are normalized: it reads the row unassessed in both. A token with
/// `read:sensitive` reads the row unassessed where the pregnancy covers it.
#[tokio::test]
async fn an_approved_correction_stores_the_same_row_whatever_the_pregnancy() -> R {
    let pregnant = propose_in_pregnancy(true).await?;
    let control = propose_in_pregnancy(false).await?;
    // what the agent is shown does not depend on the pregnancy
    assert_eq!(pregnant.answer, control.answer, "the answer tells the pregnancy apart");
    // the control is judged on the band for women and says what it assumed
    assert_eq!(control.row.0.as_deref(), Some("N"), "{:?}", control.row);
    assert_eq!(control.row.1, Some(true), "{:?}", control.row);
    // and the pregnancy changes nothing that is stored
    assert_eq!(pregnant.row, control.row, "the stored row depends on the pregnancy");
    // neither row gains a label: no row is hidden because a pregnancy judged it
    assert!(
        pregnant.row.2.is_empty() && control.row.2.is_empty(),
        "{:?} {:?}",
        pregnant.row,
        control.row
    );
    // the proposal stores the check for a covered date, whether or not a pregnancy is recorded
    assert!(
        pregnant
            .stored_checks
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c["code"] == "range_parse")),
        "{}",
        pregnant.stored_checks
    );
    assert_eq!(pregnant.stored_checks, control.stored_checks);
    // the agent's read of the row is the same, byte for byte
    assert_eq!(
        pregnant.search, control.search,
        "the observation search tells the pregnancy apart"
    );
    // and shows the row unassessed: found, with no flag
    assert_eq!(control.searched_flag, Some(Value::Null), "{}", control.search);
    // a token with read:sensitive reads the pregnancy's row unassessed, and the other as stored
    assert_eq!(control.sensitive_flag, Some(json!("N")));
    assert_eq!(pregnant.sensitive_flag, Some(Value::Null));
    // and the trend says what the flag assumed, as the search does
    let assumed = |points: &Value| points[0]["assumptions"].clone();
    assert_eq!(
        assumed(&control.sensitive_trend),
        json!(["not_pregnant"]),
        "{}",
        control.sensitive_trend
    );
    assert_eq!(
        assumed(&pregnant.sensitive_trend),
        Value::Null,
        "{}",
        pregnant.sensitive_trend
    );
    Ok(())
}

/// The note an agent's correction rewrites is the next version of the note it read: it keeps the title, the
/// visit, the citations and the excerpts, so the visit shows it once with the new text. A cleared note is
/// gone from the visit too (#526).
#[tokio::test]
async fn a_visit_shows_the_note_as_an_agent_correction_left_it() -> R {
    use ownhealth_core::access::effective_permission;
    use ownhealth_core::notes::{NoteListFilter, list_notes};

    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    let alex = w.pid("alex");
    for (mode, replacement) in [("rewrite", json!("Synthetic rewritten note")), ("clear", Value::Null)] {
        let row = observation(
            &w,
            json!({"alias_group": format!("synthetic_visit_{mode}")}),
            SrcIn::manual(Some(w.user("alex"))),
        )
        .await?;
        let mut conn = w.conn().await?;
        let visit: Uuid =
            sqlx::query_scalar("insert into encounter (profile_id, src_id, fhir) values ($1, $2, '{}') returning id")
                .bind(alex)
                .bind(&row.src_id)
                .fetch_one(&mut *conn)
                .await?;
        let read: Uuid = sqlx::query_scalar(
            "insert into note (profile_id, kind, title, author_kind, author_id, lang, attach_to, body, visit_id, src_id) \
             values ($1, 'journal', 'Synthetic title', 'person', $2, 'en', $3, 'Synthetic read note', $4, $3) \
             returning id",
        )
        .bind(alex)
        .bind(w.user("alex"))
        .bind(&row.src_id)
        .bind(visit)
        .fetch_one(&mut *conn)
        .await?;
        sqlx::query("insert into note_source (note_id, position, src_id) values ($1, 0, $2)")
            .bind(read)
            .bind(&row.src_id)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "insert into note_quote (note_id, position, src_id, document_id, page_no, quoted_text) \
             values ($1, 0, $2, $3, 1, 'Synthetic excerpt')",
        )
        .bind(read)
        .bind(&row.src_id)
        .bind(w.doc_id)
        .execute(&mut *conn)
        .await?;

        let queued = propose_correction(&mcp, row.id, json!({"note": replacement}))
            .await?
            .ok();
        let saved = accept_correction(&w, queued).await?;
        let new_src: String = sqlx::query_scalar("select src_id from observation where id = $1")
            .bind(saved)
            .fetch_one(&mut *conn)
            .await?;
        let owner = Principal::session(w.user("alex"), w.family.household_id);
        let perm = effective_permission(&mut conn, &owner, alex).await?;
        let filter = NoteListFilter {
            visit_id: Some(visit),
            ..NoteListFilter::default()
        };
        let shown = list_notes(&mut conn, &perm, &filter).await?;
        let on_visit: Vec<_> = shown
            .iter()
            .map(|note| (note.body.as_str(), note.title.as_deref(), note.attach_to.as_deref()))
            .collect();
        let on_value: i64 =
            sqlx::query_scalar("select count(*) from note where status = 'current' and attach_to in ($1, $2)")
                .bind(&row.src_id)
                .bind(&new_src)
                .fetch_one(&mut *conn)
                .await?;
        if mode == "clear" {
            assert!(on_visit.is_empty(), "{on_visit:?}");
            assert_eq!(on_value, 0);
            continue;
        }
        assert_eq!(
            on_visit,
            [(
                "Synthetic rewritten note",
                Some("Synthetic title"),
                Some(new_src.as_str())
            )]
        );
        assert_eq!(on_value, 1);
        let evidence: (i64, i64) = sqlx::query_as(
            "select (select count(*) from note_source where note_id = $1 and src_id = $2), \
             (select count(*) from note_quote where note_id = $1 and quoted_text = 'Synthetic excerpt')",
        )
        .bind(shown[0].id)
        .bind(&row.src_id)
        .fetch_one(&mut *conn)
        .await?;
        assert_eq!(evidence, (1, 1), "the citation and the excerpt stay");
    }
    Ok(())
}

/// A list that began before a correction goes on as it was: its next page shows the note the value had
/// then, once, whether the correction moved the note, rewrote it or cleared it (#526).
#[tokio::test]
async fn a_list_begun_before_a_correction_shows_the_note_the_value_had() -> R {
    let w = world().await?;
    let mcp = w.connect(&w.tok().await?).await?;
    for (mode, fields) in [
        ("move", json!({"value": "8"})),
        ("rewrite", json!({"note": "Synthetic newer note"})),
        ("clear", json!({"note": null})),
    ] {
        let group = format!("synthetic_page_{mode}");
        let source = || SrcIn::manual(Some(w.user("alex")));
        let row = observation(&w, json!({"alias_group": group, "value_num": 7}), source()).await?;
        let newer = json!({"alias_group": format!("{group}_newer"), "value_num": 7});
        let newer = observation(&w, newer, source()).await?;
        sqlx::query(
            "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, src_id) \
             values ($1, 'journal', 'person', $2, 'en', $3, 'Synthetic older note', $3)",
        )
        .bind(w.pid("alex"))
        .bind(w.user("alex"))
        .bind(&row.src_id)
        .execute(&w.db.pool)
        .await?;
        let mut list = json!({"profile": "alex", "kind": "observation", "query": group, "limit": 1});
        let page = mcp.call("list_records", list.clone()).await?.ok();
        assert_eq!(page["data"]["records"][0]["id"], json!(newer.id), "{mode}: {page}");
        let queued = propose_correction(&mcp, row.id, fields).await?.ok();
        accept_correction(&w, queued).await?;
        list["cursor"] = page["next_cursor"].clone();
        let page = mcp.call("list_records", list).await?;
        assert_eq!(page.ok()["data"]["records"][0]["id"], json!(row.id), "{mode}");
        let then = listed_fields(&page);
        assert_eq!(then["note"]["text"], "Synthetic older note", "{mode}: {then}");
        assert_eq!(then["note_ids"].as_array().map(Vec::len), Some(1), "{mode}: {then}");
    }
    Ok(())
}
