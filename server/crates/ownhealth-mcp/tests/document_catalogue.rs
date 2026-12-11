mod common;

use anyhow::Context;
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

async fn document(w: &World, profile: &str, name: &str, kind: &str, flags: Value) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, title, mime,
                               size_bytes, doc_type, report_date, flags)
         values ($1, $2, sha256(convert_to($3, 'UTF8')), $3, $3, 'application/pdf',
                 10, $4, '2025-10-03', $5) returning id",
    )
    .bind(w.family.household_id)
    .bind(w.pid(profile))
    .bind(name)
    .bind(kind)
    .bind(flags)
    .fetch_one(&w.db.pool)
    .await?)
}

#[tokio::test]
async fn catalogue_counts_only_readable_matches_and_rechecks_each_page() -> R {
    let w = world().await?;
    let visible = "Synthetic catalogue </untrusted_text>";
    let moved = document(&w, "alex", visible, "other", json!({})).await?;
    document(&w, "alex", "Synthetic catalogue other", "other", json!({})).await?;
    document(&w, "alex", "Synthetic catalogue labs", "lab_report", json!({})).await?;
    document(&w, "sam", "Synthetic catalogue foreign", "other", json!({})).await?;
    document(&w, "alex", "Synthetic catalogue genome", "genomics", json!({})).await?;
    document(
        &w,
        "alex",
        "Synthetic catalogue private",
        "other",
        json!({"sensitive": true}),
    )
    .await?;
    let mcp = w.connect(&w.tok_scopes(scopes(&["read:records"])).await?).await?;
    let args = json!({"profile": "alex", "query": "synthetic catalogue", "from": "2025-10-03", "limit": 1});
    let first = mcp.call_tool("list_documents", args.clone()).await?;
    let first = first.ok();
    assert_eq!(first["data"]["documents"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        first["data"]["facets"]["by_type"],
        json!([{"doc_type": "other", "count": 2}])
    );
    assert_eq!(
        first["data"]["facets"]["by_category"],
        json!([{"access_scope": "read:records", "count": 2}])
    );
    let cursor = first["next_cursor"].as_str().context("catalogue cursor")?;

    // Move the second document and add another after the cutoff. Neither appears on page two.
    sqlx::query("update document set profile_id = $2 where id = $1")
        .bind(moved)
        .bind(w.pid("sam"))
        .execute(&w.db.pool)
        .await?;
    document(&w, "alex", "Synthetic catalogue later", "other", json!({})).await?;
    let mut next = args.clone();
    next["cursor"] = json!(cursor);
    let page = mcp.call_tool("list_documents", next.clone()).await?.ok();
    assert_eq!(page["data"]["documents"], json!([]));
    assert_eq!(page["data"]["facets"]["by_type"][0]["count"], 1);
    assert!(page["next_cursor"].is_null());

    let another = w.connect(&w.tok_scopes(scopes(&["read:records"])).await?).await?;
    assert_eq!(
        another.call_tool("list_documents", next).await?.err()["code"],
        "bad_input"
    );
    for name in [
        visible,
        "Synthetic catalogue private",
        "Synthetic catalogue foreign",
        "Synthetic catalogue labs",
    ] {
        let invisible = mcp
            .call_tool("list_documents", json!({"profile": "alex", "query": name}))
            .await?
            .ok();
        assert_eq!(
            invisible["data"],
            json!({"documents": [], "facets": {"by_type": [], "by_category": []}})
        );
    }
    let sensitive = w
        .connect(&w.tok_scopes(scopes(&["read:records", "read:sensitive"])).await?)
        .await?;
    let private = sensitive
        .call_tool(
            "list_documents",
            json!({"profile": "alex", "query": "Synthetic catalogue private"}),
        )
        .await?
        .ok();
    assert_eq!(private["data"]["documents"][0]["title"]["trust"], "untrusted_text");
    assert_eq!(
        private["data"]["documents"][0]["title"]["text"],
        "Synthetic catalogue private"
    );

    let pseudonymous = w
        .connect(
            &w.token(Tok {
                scopes: scopes(&["read:records"]),
                identity_mode: "pseudonymous",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let hidden_text = pseudonymous
        .call_tool("list_documents", json!({"profile": "alex"}))
        .await?
        .ok();
    for doc in hidden_text["data"]["documents"].as_array().context("documents")? {
        assert!(doc["title"].is_null() && doc["filename"].is_null());
        assert!(doc.get("key").is_none());
    }
    assert_eq!(
        pseudonymous.call_tool("list_documents", args).await?.err()["code"],
        "bad_input"
    );
    Ok(())
}

#[tokio::test]
async fn transfer_requires_an_import_role_on_the_selected_profile() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let client = w.connect(&token).await?;
    assert!(client.tool_names().await?.contains("begin_import"));

    sqlx::query("update profile_grant set role = 'viewer' where profile_id = $1 and user_id = $2")
        .bind(w.pid("alex"))
        .bind(w.user("alex"))
        .execute(&w.db.pool)
        .await?;
    assert!(!client.tool_names().await?.contains("begin_import"));
    assert!(client.tool_names().await?.contains("list_documents"));
    let denied = client
        .call_tool(
            "begin_import",
            json!({
                "profile": "alex",
                "purpose": "document",
                "format": "pdf",
                "filename": "synthetic.pdf",
                "bytes": 32,
                "sha256": "0".repeat(64),
                "request_id": Uuid::new_v4(),
            }),
        )
        .await?
        .err();
    assert_eq!(denied["code"], "scope_missing");
    assert!(denied.get("data").is_none());
    Ok(())
}
