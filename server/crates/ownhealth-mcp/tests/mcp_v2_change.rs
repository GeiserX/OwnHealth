mod common;

use anyhow::Context;
use common::*;
use ownhealth_core::access::Principal;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, get_record};
use ownhealth_mcp::tools::{Fail, change};
use ownhealth_mcp::v2_contract::record_version;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn approved_procedure_changes_preserve_history_and_refuse_a_moved_version() -> R {
    let w = world().await?;
    let plaintext = w.tok().await?;
    let mut conn = w.conn().await?;
    let token = ownhealth_auth::tokens::verify_token(&mut conn, &plaintext)
        .await?
        .context("synthetic token")?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let record = RecordIn::from_json(
        "procedure",
        json!({"profile_id": w.pid("alex"), "text": "Original test procedure", "code": "TEST"}),
    )?;
    let src = SrcRef::New(SrcIn::manual(reviewer.user_id));
    let original = add_record(&mut conn, &record, &src, RecordOptions::new("person")).await?;
    let mcp = w.connect(&plaintext).await?;
    let target = |id| {
        json!({
            "id": id,
            "version": record_version(&w.rt.settings.secret_key, &token, "procedure", id)
        })
    };
    let mut correction = json!({
        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "procedure",
        "op": "correct", "target": target(original.id), "reason": "Synthetic correction",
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

    let retract = proposed_id(
        &mcp,
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "procedure",
            "op": "retract", "target": target(result[0]), "reason": "Synthetic retraction"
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

async fn proposed_id(mcp: &Client, args: serde_json::Value) -> anyhow::Result<Uuid> {
    let ans = mcp.call("propose_change", args).await?.ok();
    let id = ans["data"]["proposal_id"].as_str().context("proposal id")?;
    Ok(id.parse()?)
}
