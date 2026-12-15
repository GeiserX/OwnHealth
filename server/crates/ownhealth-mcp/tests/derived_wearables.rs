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

/// File the synthetic CSV under `source` on Alex's profile, in `tx`, with the series id `id`.
async fn series_with_id(tx: &mut sqlx::PgConnection, w: &World, source: &str, id: &str) -> anyhow::Result<Uuid> {
    let principal = Principal::session(w.user("alex"), w.family.household_id);
    let perm = lock_own_permission(&mut *tx, &principal, w.pid("alex")).await?;
    let csv = DAILY_CSV.replace("Sample phone", source);
    let preview = dw::parse(csv.as_bytes())?;
    let file = format!("{source}.csv");
    let saved = dw::save(&mut *tx, &perm, &file, csv.as_bytes(), &preview).await?;
    assert_eq!(saved.to_string(), id, "the series took the id the test chose");
    Ok(saved)
}

async fn next_series_id(w: &World, id: &str) -> R {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "alter table wearable_derivation alter column id set default '{id}'::uuid"
    )))
    .execute(&w.db.pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_series_committed_after_a_catalogue_page_stays_out_of_its_continuation() -> R {
    const A: &str = "00000000-0000-4000-8000-000000000001";
    const B: &str = "80000000-0000-4000-8000-000000000000";
    const C: &str = "ffffffff-ffff-4fff-bfff-ffffffffffff";
    const D: &str = "40000000-0000-4000-8000-000000000000";
    let w = world().await?;
    for (source, id) in [("Phone A", A), ("Phone C", C)] {
        next_series_id(&w, id).await?;
        let mut tx = w.db.pool.begin().await?;
        series_with_id(&mut tx, &w, source, id).await?;
        tx.commit().await?;
    }
    let cl = w.connect(&w.tok().await?).await?;
    let catalogue = json!({"profile": "alex", "view": "derived", "from": "2026-03-29", "to": "2026-03-29", "limit": 1});
    let ids = |page: &Value| -> Vec<String> {
        page["data"]["series"]
            .as_array()
            .map(|s| {
                s.iter()
                    .map(|e| e["id"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    // B's import starts before the first page and commits after it.
    next_series_id(&w, B).await?;
    let mut import = w.db.pool.begin().await?;
    sqlx::query("select 1").execute(&mut *import).await?;
    let first = cl.call("get_wearables", catalogue.clone()).await?.ok();
    assert_eq!(ids(&first), vec![A.to_string()], "{first}");
    series_with_id(&mut import, &w, "Phone B", B).await?;
    import.commit().await?;
    let mut next = catalogue.clone();
    next["cursor"] = first["next_cursor"].clone();
    assert!(next["cursor"].is_string(), "{first}");
    let second = cl.call("get_wearables", next).await?.ok();
    assert_eq!(
        ids(&second),
        vec![C.to_string()],
        "a continuation admitted a series its first page did not see"
    );

    // A page read while an import is stamping a series waits for it, so it lists the committed series.
    next_series_id(&w, D).await?;
    let mut stamping = w.db.pool.begin().await?;
    series_with_id(&mut stamping, &w, "Phone D", D).await?;
    let all = json!({"profile": "alex", "view": "derived", "from": "2026-03-29", "to": "2026-03-29", "limit": 10});
    // the same request that waited is the one checked: it must list D once the import commits
    let mut waiting = std::pin::pin!(cl.call("get_wearables", all));
    let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut waiting).await;
    assert!(early.is_err(), "a catalogue page went past an import in progress");
    stamping.commit().await?;
    let listed = waiting.await?.ok();
    assert_eq!(ids(&listed), [A, D, B, C], "{listed}");
    sqlx::raw_sql("alter table wearable_derivation alter column id set default gen_random_uuid()")
        .execute(&w.db.pool)
        .await?;
    Ok(())
}
