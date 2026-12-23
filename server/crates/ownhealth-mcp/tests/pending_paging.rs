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

/// One open row read from page `page` of `doc`, held for review with `observation`; `supersedes` names
/// the stored result it would replace.
async fn held_row(w: &World, doc: Uuid, page: i32, observation: Value, supersedes: Option<Uuid>) -> R {
    let mut payload = json!({"observation": observation, "src": {"page_no": page}});
    if let Some(old) = supersedes {
        payload["supersedes"] = json!(old);
    }
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, document_id, payload) \
         values ($1, $2, 'candidate_row', $3, $4)",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(doc)
    .bind(payload)
    .execute(&w.db.pool)
    .await?;
    Ok(())
}

/// `n` documents of three pages with nothing waiting.
async fn read_documents(w: &World, n: i64) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, pages) \
         select $1, $2, sha256(convert_to(gen_random_uuid()::text, 'UTF8')), 'application/pdf', 10, 3 \
         from generate_series(1, $3) returning id",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(n)
    .fetch_all(&w.db.pool)
    .await?)
}

/// (pages_pending, waiting) of `doc` in an answer, or None when it is not listed.
fn waiting_on(page: &Value, doc: Uuid) -> Option<(Value, Value)> {
    let prefix = doc.simple().to_string()[..8].to_string();
    page["data"]["documents"]
        .as_array()?
        .iter()
        .find(|d| d["doc_id"].as_str().is_some_and(|h| h.ends_with(&prefix)))
        .map(|d| (d["pages_pending"].clone(), d["waiting"].clone()))
}

fn shown_result() -> Value {
    json!({"category": "laboratory", "printed_name": "Glucosa"})
}

fn hidden_result() -> Value {
    json!({"category": "laboratory", "printed_name": "Marcador", "sensitivity": ["sexual_health"]})
}

/// A row the review list hides from the caller changes nothing it is told: not which documents wait,
/// not their pages, not why they wait (issue 556).
#[tokio::test]
async fn a_hidden_held_row_leaves_the_answer_as_if_nothing_waited() -> R {
    let w = world().await?;
    let quiet = read_documents(&w, 1).await?[0];
    let mixed = read_documents(&w, 1).await?[0];
    let unread = scans(&w, 1, 3, json!({"pages": [1]})).await?[0];
    held_row(&w, mixed, 1, shown_result(), None).await?;
    // a stored sensitive result, which one held row below would replace without a label of its own
    let mut conn = w.conn().await?;
    let src = add_obs(
        &mut conn,
        w.pid("alex"),
        obs("Marcador", "1.2", Some("mg/dL"), "marcador", None, "2026-05-04").sensitive("sexual_health"),
        None,
    )
    .await?;
    drop(conn);
    let stored: Uuid = sqlx::query_scalar("select id from observation where src_id = $1")
        .bind(&src)
        .fetch_one(&w.db.pool)
        .await?;

    let narrow = w.tok_scopes(without(&["read:sensitive", "read:vitals"])).await?;
    let full = w.tok().await?;
    roomy_token(&w).await?;
    let narrow = w.connect(&narrow).await?;
    let full = w.connect(&full).await?;
    let args = |state: &str| json!({"profile": "alex", "state": state});
    let mut before = Vec::new();
    for state in ["unparsed", "needs_review", "any"] {
        before.push(narrow.call("list_pending_documents", args(state)).await?.ok());
    }

    for doc in [quiet, mixed, unread] {
        held_row(&w, doc, 2, hidden_result(), None).await?;
        held_row(&w, doc, 3, shown_result(), Some(stored)).await?;
        held_row(
            &w,
            doc,
            3,
            json!({"category": "vital-signs", "printed_name": "Peso"}),
            None,
        )
        .await?;
    }

    for (state, was) in ["unparsed", "needs_review", "any"].into_iter().zip(&before) {
        let now = narrow.call("list_pending_documents", args(state)).await?.ok();
        assert_eq!(now["data"], was["data"], "{state}: a hidden row changed the answer");
        assert_eq!(now["next_cursor"], was["next_cursor"], "{state}");
        assert_eq!(now["withheld"], was["withheld"], "{state}");
    }
    assert_eq!(waiting_on(&before[2], quiet), None);
    assert_eq!(
        waiting_on(&before[2], mixed),
        Some((json!([1]), json!(["needs_review"]))),
        "a row this caller is shown still lists its document"
    );
    assert_eq!(waiting_on(&before[2], unread), Some((json!([1]), json!(["unparsed"]))));

    // who may read every row is told of every page
    let all = full.call("list_pending_documents", args("any")).await?.ok();
    assert_eq!(waiting_on(&all, quiet), Some((json!([2, 3]), json!(["needs_review"]))));
    assert_eq!(
        waiting_on(&all, mixed),
        Some((json!([1, 2, 3]), json!(["needs_review"])))
    );
    assert_eq!(
        waiting_on(&all, unread),
        Some((json!([1, 2, 3]), json!(["unparsed", "needs_review"])))
    );
    Ok(())
}

/// Hidden rows take no place on a page: with more documents of hidden rows than one page holds before
/// it, the one document that waits for this caller is on the first page, and no cursor follows.
#[tokio::test]
async fn hidden_held_rows_take_no_place_on_a_page() -> R {
    let w = world().await?;
    let hidden = read_documents(&w, 230).await?;
    let shown = read_documents(&w, 1).await?[0];
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, document_id, payload) \
         select $1, $2, 'candidate_row', d, $4 from unnest($3::uuid[]) as d",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(&hidden)
    .bind(json!({"page_no": 1, "observation": hidden_result()}))
    .execute(&w.db.pool)
    .await?;
    held_row(&w, shown, 2, shown_result(), None).await?;
    let narrow = w.tok_scopes(without(&["read:sensitive"])).await?;
    let full = w.tok().await?;
    roomy_token(&w).await?;
    let c = w.connect(&narrow).await?;
    let args = json!({"profile": "alex", "state": "needs_review"});
    let page = c.call("list_pending_documents", args.clone()).await?.ok();
    assert_eq!(page["data"]["documents"].as_array().map(Vec::len), Some(1), "{page}");
    assert_eq!(waiting_on(&page, shown), Some((json!([2]), json!(["needs_review"]))));
    assert_eq!(page["next_cursor"], Value::Null, "{page}");
    // the reader of every row pages through them all
    let c = w.connect(&full).await?;
    let page = c.call("list_pending_documents", args).await?.ok();
    assert!(page["next_cursor"].is_string(), "{page}");
    Ok(())
}

/// A held row that names no page still lists its document, with no page to read.
#[tokio::test]
async fn a_held_row_with_no_page_lists_its_document() -> R {
    let w = world().await?;
    let doc = read_documents(&w, 1).await?[0];
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, document_id, payload) \
         values ($1, $2, 'candidate_row', $3, $4)",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(doc)
    .bind(json!({"observation": shown_result()}))
    .execute(&w.db.pool)
    .await?;
    let c = w.connect(&roomy_token(&w).await?).await?;
    let page = c.call("list_pending_documents", json!({"profile": "alex"})).await?.ok();
    assert_eq!(
        waiting_on(&page, doc),
        Some((json!([]), json!(["needs_review"]))),
        "{page}"
    );
    Ok(())
}
