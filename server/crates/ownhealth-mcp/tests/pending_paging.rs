//! `list_pending_documents` pages a mutable queue by key, and names the same pending pages as the
//! page gate. Synthetic scans for Alex only.

mod common;

use std::collections::BTreeSet;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

/// `n` scanned documents of `pages` pages, all created at one instant, each with an open
/// pending_document item whose payload is `payload`.
async fn scans(w: &World, n: i64, pages: i32, payload: Value) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "with docs as (
           insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, pages, ocr_state)
           select $1, $2, sha256(convert_to(gen_random_uuid()::text, 'UTF8')), 'application/pdf', 10, $4, 'off'
           from generate_series(1, $3) returning id),
         items as (
           insert into review_item (household_id, profile_id, kind, document_id, payload)
           select $1, $2, 'pending_document', id, $5 from docs returning document_id)
         select document_id from items order by document_id",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(n)
    .bind(pages)
    .bind(payload)
    .fetch_all(&w.db.pool)
    .await?)
}

async fn roomy_token(w: &World) -> anyhow::Result<String> {
    let token = w.tok().await?;
    sqlx::query(
        "update api_token set rate_per_min = 100000, egress_facts_per_day = 1000000, \
         egress_bytes_per_day = 1000000000",
    )
    .execute(&w.db.pool)
    .await?;
    Ok(token)
}

#[tokio::test]
async fn every_pending_document_is_listed_once_while_the_queue_changes() -> R {
    let w = world().await?;
    let docs = scans(&w, 501, 1, json!({"pages": [1]})).await?;
    let handle = |id: &Uuid| format!("doc_undated_{}", &id.simple().to_string()[..8]);
    let wanted: BTreeSet<String> = docs.iter().map(handle).collect();
    let c = w.connect(&roomy_token(&w).await?).await?;
    let mut seen: Vec<String> = Vec::new();
    let mut args = json!({"profile": "alex", "state": "unparsed"});
    let mut closed_one = false;
    for _ in 0..600 {
        let page = c.call("list_pending_documents", args.clone()).await?.ok();
        let shown: Vec<String> = page["data"]["documents"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["doc_id"].as_str().map(str::to_string))
            .collect();
        assert!(!shown.is_empty(), "an empty page with more to come");
        seen.extend(shown.iter().cloned());
        if !closed_one {
            // a person handles a document from the first page: later pages must not shift
            sqlx::query(
                "update review_item set status = 'dismissed' where kind = 'pending_document' \
                 and document_id = (select id from document where replace(id::text, '-', '') like $1)",
            )
            .bind(format!("{}%", &shown[0][12..]))
            .execute(&w.db.pool)
            .await?;
            closed_one = true;
        }
        match page["next_cursor"].as_str() {
            Some(cursor) => args["cursor"] = json!(cursor),
            None => break,
        }
    }
    let unique: BTreeSet<String> = seen.iter().cloned().collect();
    assert_eq!(unique.len(), seen.len(), "a document was listed twice");
    assert_eq!(unique, wanted, "documents missing from the listing");
    Ok(())
}

#[tokio::test]
async fn a_pending_cursor_hides_document_ids_and_dates_outside_full_mode() -> R {
    let w = world().await?;
    let docs = scans(&w, 210, 1, json!({"pages": [1]})).await?;
    let day: String =
        sqlx::query_scalar("select to_char(min(created_at) at time zone 'utc', 'YYYY-MM-DD') from document")
            .fetch_one(&w.db.pool)
            .await?;
    for mode in ["pseudonymous", "minimal"] {
        let token = w
            .token(Tok {
                identity_mode: mode,
                ..Tok::default()
            })
            .await?;
        roomy_token(&w).await?;
        let alex = w.handle(&token, "alex").await?;
        let c = w.connect(&token).await?;
        let args = json!({"profile": alex, "state": "unparsed"});
        let first = c.call("list_pending_documents", args.clone()).await?.ok();
        let cursor = first["next_cursor"].as_str().unwrap_or_default().to_string();
        assert!(!cursor.is_empty(), "{mode}: one page held every document");
        // whatever an agent can decode from the cursor, raw or as base64url
        let mut readable = vec![cursor.clone()];
        readable.extend(
            cursor
                .split('.')
                .filter_map(|part| URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok())
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
        );
        for text in &readable {
            assert!(!text.contains(&day), "{mode}: the cursor shows the date: {text}");
            for id in &docs {
                assert!(
                    !text.contains(&id.to_string()) && !text.contains(&id.simple().to_string()),
                    "{mode}: the cursor shows a document id: {text}"
                );
            }
        }
        let mut next = args.clone();
        next["cursor"] = json!(cursor);
        let second = c.call("list_pending_documents", next).await?.ok();
        let ids = |page: &Value| -> BTreeSet<String> {
            page["data"]["documents"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d["doc_id"].as_str().map(str::to_string))
                .collect()
        };
        assert!(!ids(&second).is_empty(), "{mode}: the cursor did not page on");
        assert!(ids(&first).is_disjoint(&ids(&second)), "{mode}: a page repeated");
    }
    Ok(())
}

#[tokio::test]
async fn pending_pages_match_the_page_gate() -> R {
    let w = world().await?;
    let omitted = scans(&w, 1, 3, json!({})).await?[0];
    let empty = scans(&w, 1, 3, json!({"pages": []})).await?[0];
    let disjoint = scans(&w, 1, 3, json!({"pages": [1]})).await?[0];
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, document_id, payload) \
         values ($1, $2, 'pending_document', $3, '{\"pages\": [3]}')",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(disjoint)
    .execute(&w.db.pool)
    .await?;
    let c = w.connect(&roomy_token(&w).await?).await?;
    let page = c
        .call(
            "list_pending_documents",
            json!({"profile": "alex", "state": "unparsed"}),
        )
        .await?
        .ok();
    let listed = |id: Uuid| {
        let prefix = id.simple().to_string()[..8].to_string();
        page["data"]["documents"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|d| d["doc_id"].as_str().is_some_and(|h| h.ends_with(&prefix)))
            .map(|d| d["pages_pending"].clone())
    };
    let mut conn = w.conn().await?;
    for (id, want) in [
        (omitted, json!([1, 2, 3])),
        (empty, json!([])),
        (disjoint, json!([1, 3])),
    ] {
        assert_eq!(listed(id), Some(want.clone()), "{id}");
        for page_no in 1..=3 {
            let gated = ownhealth_mcp::gate::page_pending(&mut conn, id, page_no).await?;
            let shown = want.as_array().is_some_and(|a| a.contains(&json!(page_no)));
            assert_eq!(gated, shown, "{id} page {page_no}");
        }
    }
    Ok(())
}
