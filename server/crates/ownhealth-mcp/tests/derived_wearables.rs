//! Daily CSV series through the MCP tools: who may propose a correction, and what a row's
//! citation says.

mod common;

use common::*;
use ownhealth_core::access::{Principal, lock_own_permission};
use ownhealth_core::derived_wearables as dw;
use serde_json::{Value, json};
use uuid::Uuid;

const DAILY_CSV: &str = concat!(
    "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
    "2026-03-29,steps,sum,560,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.25,18,false\n",
);

/// File the synthetic CSV on `slug`'s profile as Alex, rows only, and answer its first row's citation.
async fn daily_series(w: &World, slug: &str) -> anyhow::Result<String> {
    let mut tx = w.db.pool.begin().await?;
    let principal = Principal::session(w.user("alex"), w.family.household_id);
    let perm = lock_own_permission(&mut tx, &principal, w.pid(slug)).await?;
    let preview = dw::parse(DAILY_CSV.as_bytes())?;
    let id = dw::save(&mut tx, &perm, "synthetic-steps.csv", DAILY_CSV.as_bytes(), &preview).await?;
    let src: String = sqlx::query_scalar("select src_id from wearable_derived_day where derivation_id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(src)
}

#[tokio::test]
async fn a_live_csv_citation_is_not_reported_deleted() -> R {
    let w = world().await?;
    let src = daily_series(&w, "alex").await?;
    let cl = w.connect(&w.tok().await?).await?;
    let citation = cl.call("get_source", json!({"src_id": src})).await?.ok();
    assert_eq!(citation["data"]["status"], "current", "{citation}");
    assert_eq!(citation["data"]["location"]["row"], 2, "{citation}");
    let limitations = citation["limitations"].to_string();
    assert!(!limitations.contains("deleted"), "{citation}");
    Ok(())
}

#[tokio::test]
async fn a_daily_correction_needs_the_proposers_write_role() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    ownhealth_core::access::set_grant(
        &mut c,
        w.user("alex"),
        w.pid("sam"),
        "viewer",
        Some(&scopes(&["read:wearables", "write:propose"])),
        None,
        None,
    )
    .await?;
    drop(c);
    let correction = json!({
        "profile": "sam", "request_id": Uuid::new_v4(), "op": "correct", "record_kind": dw::DAY_KIND,
        "target": {"id": Uuid::new_v4(), "version": Uuid::new_v4()},
        "fields": {"value": 41}, "reason": "Synthetic transcription correction"
    });
    // Alongside a profile where it may write, the tool is listed; the viewer profile still refuses.
    let both = w
        .connect(
            &w.token(Tok {
                profiles: vec!["alex", "sam"],
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let e = both.call("propose_change", correction.clone()).await?.err();
    assert_eq!(e["code"], "scope_missing", "{e}");
    assert_eq!(e["missing"], json!(["write access to the profile"]), "{e}");
    // A token for the viewer profile alone is not offered the tool.
    let viewer = w
        .connect(
            &w.token(Tok {
                profiles: vec!["sam"],
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let tools = viewer.list_tools().await?;
    assert!(
        !tools.iter().any(|t: &Value| t["name"] == "propose_change"),
        "propose_change offered to a viewer"
    );
    Ok(())
}
