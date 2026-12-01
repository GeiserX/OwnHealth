mod common;

use common::*;
use ownhealth_core::access::Principal;
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_mcp::tools::change;
use serde_json::json;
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

async fn propose_correction(mcp: &Client, id: Uuid, fields: serde_json::Value) -> anyhow::Result<ToolRes> {
    let listed = mcp
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "observation", "id": id}),
        )
        .await?
        .ok();
    let row = &listed["data"]["records"][0];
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
        .ok_or_else(|| anyhow::anyhow!("corrected observation"))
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
    use ownhealth_core::records::{RecordOptions, add_record, prepare_record_patch};
    let fields = serde_json::from_value(fields)?;
    let record = prepare_record_patch(kind, w.pid("alex"), None, &fields)?;
    let mut conn = w.conn().await?;
    let saved = add_record(
        &mut conn,
        &record,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        RecordOptions::new("person"),
    )
    .await?;
    Ok(saved.id)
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
    use ownhealth_core::observations::{EffectivePrecision, correct_observation, get_observation};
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
    let replacement = correct_observation(
        &mut conn,
        &previous,
        seed,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        "Synthetic browser correction",
        w.user("alex"),
        EffectivePrecision::Unspecified,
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
    assert_eq!((edited.ref_low, edited.ref_high), (saved.ref_low, saved.ref_high));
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
