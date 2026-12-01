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
