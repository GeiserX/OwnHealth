mod common;

use std::time::Duration;

use anyhow::Context;
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use common::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
    let documents = hidden_text["data"]["documents"].as_array().context("documents")?;
    assert!(!documents.is_empty());
    for doc in documents {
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
async fn catalogue_excludes_genome_originals_and_facets_with_genome_scopes() -> R {
    let w = world().await?;
    let token = w
        .tok_scopes(scopes(&[
            "read:records",
            "read:labs",
            "read:wearables",
            "read:genome",
            "read:genome_raw",
            "read:sensitive",
        ]))
        .await?;
    let mcp = w.connect(&token).await?;
    document(&w, "alex", "Synthetic broad catalogue genome", "genomics", json!({})).await?;
    document(&w, "alex", "Synthetic broad catalogue record", "other", json!({})).await?;
    let data = mcp
        .call_tool(
            "list_documents",
            json!({"profile": "alex", "query": "synthetic broad catalogue"}),
        )
        .await?
        .ok();
    let doc_types: Vec<_> = data["data"]["documents"]
        .as_array()
        .context("documents")?
        .iter()
        .map(|doc| doc["doc_type"].clone())
        .collect();
    assert_eq!(doc_types, [json!("other")]);
    assert_eq!(
        data["data"]["facets"]["by_type"],
        json!([{"doc_type": "other", "count": 1}])
    );
    assert_eq!(
        data["data"]["facets"]["by_category"],
        json!([{"access_scope": "read:records", "count": 1}])
    );
    Ok(())
}

#[tokio::test]
async fn minimal_catalogue_cursor_hides_the_row_key() -> R {
    let w = world().await?;
    let token = w
        .token(Tok {
            scopes: scopes(&["read:records"]),
            identity_mode: "minimal",
            ..Tok::default()
        })
        .await?;
    let mcp = w.connect(&token).await?;
    // minimal mode names a profile by its handle only
    let alex = w.handle(&token, "alex").await?;
    let mut ids = Vec::new();
    for name in ["Synthetic cursor one", "Synthetic cursor two"] {
        ids.push(document(&w, "alex", name, "other", json!({})).await?);
    }
    sqlx::query("update document set created_at = '2001-02-03 04:05:06Z' where id = any($1)")
        .bind(&ids)
        .execute(&w.db.pool)
        .await?;
    let args = json!({"profile": alex, "doc_type": "other", "limit": 1});
    let first = mcp.call_tool("list_documents", args.clone()).await?.ok();
    let cursor = first["next_cursor"].as_str().context("minimal catalogue cursor")?;
    let decoded = URL_SAFE_NO_PAD.decode(cursor)?;
    let decoded = String::from_utf8_lossy(&decoded);
    assert!(!decoded.contains("2001-02-03T04:05:06"));
    for id in ids {
        assert!(!decoded.contains(&id.to_string()));
    }
    let mut next = args;
    next["cursor"] = json!(cursor);
    let second = mcp.call_tool("list_documents", next).await?.ok();
    assert_eq!(second["data"]["documents"].as_array().map(Vec::len), Some(1));
    assert_ne!(
        first["data"]["documents"][0]["doc_id"],
        second["data"]["documents"][0]["doc_id"]
    );
    Ok(())
}

#[tokio::test]
async fn transfer_requires_an_import_role_on_the_selected_profile() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let client = w.connect(&token).await?;
    let tools = client.list_tools().await?;
    let description = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .and_then(|tool| tool["description"].as_str())
            .with_context(|| format!("description for {name}"))
    };
    for name in [
        "list_documents",
        "begin_import",
        "append_import_chunk",
        "submit_import",
        "get_import_status",
        "cancel_import",
    ] {
        assert!(!description(name)?.contains("  "), "{name}");
    }
    let begin = description("begin_import")?;
    for term in [
        "purpose to document",
        "purpose to wearable_derived_import",
        "format to wearable_daily_csv",
        "24 hours",
        "four open transfers",
        "glucose monitor export",
        "Import & review",
    ] {
        assert!(begin.contains(term), "{begin}");
    }
    assert!(description("get_import_status")?.contains("unknown after 24 hours"));
    assert!(!description("propose")?.contains("The only way to write"));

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

#[tokio::test]
async fn submit_verification_does_not_block_status_for_the_same_token() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let mcp = w.connect(&token).await?;
    let observer = w.connect(&token).await?;
    let bytes = b"%PDF-1.7 synthetic staged upload";
    let staged = mcp
        .call_tool(
            "begin_import",
            json!({
                "profile": "alex", "purpose": "document", "format": "pdf", "filename": "synthetic.pdf",
                "bytes": bytes.len(), "sha256": hex::encode(Sha256::digest(bytes)), "request_id": Uuid::new_v4(),
            }),
        )
        .await?
        .ok();
    let id = &staged["data"]["transfer_id"];
    let chunk = json!({
        "profile": "alex", "transfer_id": id, "request_id": Uuid::new_v4(),
        "offset": 0, "bytes_base64": STANDARD.encode(bytes),
    });
    mcp.call_tool("append_import_chunk", chunk).await?.ok();

    // Pause verification at its chunk read without blocking reads of the transfer itself.
    let mut blocker = w.db.pool.begin().await?;
    sqlx::query("lock table import_transfer_chunk in access exclusive mode")
        .execute(&mut *blocker)
        .await?;
    let submit = json!({"profile": "alex", "transfer_id": id, "request_id": Uuid::new_v4()});
    let status = json!({"profile": "alex", "transfer_id": id});
    let (submitted, observed) = tokio::join!(mcp.call_tool("submit_import", submit), async {
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let verifying: bool = sqlx::query_scalar(
                    "select exists (
                       select 1 from pg_locks
                       where relation = 'import_transfer_chunk'::regclass and database = (
                         select oid from pg_database where datname = current_database()
                       ) and mode = 'AccessShareLock' and not granted
                     )",
                )
                .fetch_one(&w.db.pool)
                .await?;
                if verifying {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            observer.call_tool("get_import_status", status).await
        })
        .await;
        blocker.commit().await?;
        observed.context("status remained blocked while submit was reading chunks")?
    });
    assert_eq!(observed?.ok()["data"]["status"], "staging");
    assert_eq!(submitted?.ok()["data"]["status"], "queued_for_review");
    Ok(())
}

async fn stage_pdf(mcp: &Client) -> anyhow::Result<(Uuid, Value, Value)> {
    let bytes = b"%PDF-1.7 synthetic staged report";
    let staged = mcp
        .call_tool(
            "begin_import",
            json!({
                "profile": "alex", "purpose": "document", "format": "pdf", "filename": "synthetic.pdf",
                "bytes": bytes.len(), "sha256": hex::encode(Sha256::digest(bytes)), "request_id": Uuid::new_v4(),
            }),
        )
        .await?
        .ok();
    let id = serde_json::from_value(staged["data"]["transfer_id"].clone())?;
    let chunk = json!({
        "profile": "alex", "transfer_id": id, "request_id": Uuid::new_v4(),
        "offset": 0, "bytes_base64": STANDARD.encode(bytes),
    });
    let progress = mcp.call_tool("append_import_chunk", chunk.clone()).await?.ok();
    Ok((id, chunk, progress["data"].clone()))
}

#[tokio::test]
async fn submit_refuses_a_token_that_expires_during_verification() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let token_id = w.token_id(&token).await?;
    let mcp = w.connect(&token).await?;
    let (id, _, _) = stage_pdf(&mcp).await?;
    let mut blocker = w.db.pool.begin().await?;
    sqlx::query("lock table import_transfer_chunk in access exclusive mode")
        .execute(&mut *blocker)
        .await?;
    let request_id = Uuid::new_v4();
    let submit = json!({"profile": "alex", "transfer_id": id, "request_id": request_id});
    let (submitted, expired) = tokio::join!(mcp.call_tool("submit_import", submit), async {
        let expired = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let verifying: bool = sqlx::query_scalar(
                    "select exists (
                       select 1 from pg_locks
                       where relation = 'import_transfer_chunk'::regclass and database = (
                         select oid from pg_database where datname = current_database()
                       ) and mode = 'AccessShareLock' and not granted
                     )",
                )
                .fetch_one(&w.db.pool)
                .await?;
                if verifying {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            sqlx::query("update api_token set expires_at = clock_timestamp() where id = $1")
                .bind(token_id)
                .execute(&w.db.pool)
                .await
        })
        .await;
        blocker.commit().await?;
        expired.context("submit never reached verification or held the token lock")??;
        Ok::<_, anyhow::Error>(())
    });
    expired?;
    assert_eq!(submitted?.err()["code"], "scope_missing");
    let (queued, receipt): (bool, bool) = sqlx::query_as(
        "select proposal_id is not null, exists (
            select 1 from mcp_receipt where token_id = $2 and request_id = $3
         ) from import_transfer where id = $1",
    )
    .bind(id)
    .bind(token_id)
    .bind(request_id)
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!((queued, receipt), (false, false));
    Ok(())
}

#[tokio::test]
async fn append_replay_normalizes_transfer_uuid() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let mcp = w.connect(&token).await?;
    let (id, mut chunk, receipt) = stage_pdf(&mcp).await?;
    chunk["transfer_id"] = json!(id.to_string().to_uppercase());
    assert_eq!(
        mcp.call_tool("append_import_chunk", chunk.clone()).await?.ok()["data"],
        receipt
    );

    let (other, _, _) = stage_pdf(&mcp).await?;
    chunk["transfer_id"] = json!(other);
    assert_eq!(
        mcp.call_tool("append_import_chunk", chunk.clone()).await?.err()["code"],
        "idempotency_conflict"
    );
    chunk["transfer_id"] = json!(id);
    chunk["bytes_base64"] = json!(STANDARD.encode(b"different synthetic bytes"));
    assert_eq!(
        mcp.call_tool("append_import_chunk", chunk).await?.err()["code"],
        "idempotency_conflict"
    );
    Ok(())
}

#[tokio::test]
async fn append_replays_after_expiry_and_cleanup() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let mcp = w.connect(&token).await?;
    let (id, chunk, receipt) = stage_pdf(&mcp).await?;
    sqlx::query("update import_transfer set expires_at = clock_timestamp() where id = $1")
        .bind(id)
        .execute(&w.db.pool)
        .await?;
    let mut conn = w.conn().await?;
    ownhealth_core::documents::import_transfer::clear_expired(&mut conn, None).await?;
    let count: i64 = sqlx::query_scalar("select count(*) from import_transfer_chunk where transfer_id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(count, 0);
    assert_eq!(
        mcp.call_tool("append_import_chunk", chunk.clone()).await?.ok()["data"],
        receipt
    );

    let foreign = w
        .connect(&w.tok_scopes(scopes(&["read:records", "write:propose"])).await?)
        .await?;
    assert_eq!(
        foreign.call_tool("append_import_chunk", chunk.clone()).await?.err()["code"],
        "unknown"
    );
    let mut fresh = chunk.clone();
    fresh["request_id"] = json!(Uuid::new_v4());
    assert_eq!(
        mcp.call_tool("append_import_chunk", fresh).await?.err()["code"],
        "unknown"
    );
    sqlx::query("update profile_grant set role = 'viewer' where profile_id = $1 and user_id = $2")
        .bind(w.pid("alex"))
        .bind(w.user("alex"))
        .execute(&mut *conn)
        .await?;
    assert_eq!(
        mcp.call_tool("append_import_chunk", chunk).await?.err()["code"],
        "scope_missing"
    );
    Ok(())
}

#[tokio::test]
async fn import_status_writes_one_audit_row_per_read() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let mcp = w.connect(&token).await?;
    let (id, _, _) = stage_pdf(&mcp).await?;
    let status = json!({"profile": "alex", "transfer_id": id});
    assert_eq!(
        mcp.call_tool("get_import_status", status.clone()).await?.ok()["data"]["status"],
        "staging"
    );
    let submitted = mcp
        .call_tool(
            "submit_import",
            json!({
                "profile": "alex", "transfer_id": id, "request_id": Uuid::new_v4(),
            }),
        )
        .await?
        .ok();
    let proposal = submitted["data"]["proposal_id"].as_str().context("proposal id")?;
    assert_eq!(
        mcp.call_tool("get_import_status", status).await?.ok()["data"]["status"],
        "queued_for_review"
    );
    let audits: Vec<(String, Vec<String>)> = sqlx::query_as(
        "select coalesce(resource_type, ''), coalesce(resource_ids, '{}') from audit_event
         where token_id = $1 and action in ('import_status', 'tools/call:get_import_status') order by id",
    )
    .bind(w.token_id(&token).await?)
    .fetch_all(&w.db.pool)
    .await?;
    assert_eq!(
        audits,
        [
            ("import_transfer".into(), vec![id.to_string()]),
            ("import_transfer".into(), vec![id.to_string(), proposal.to_string()]),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn transfer_egress_checks_usage_after_taking_the_token_lock() -> R {
    use ownhealth_mcp::limits;
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let mcp = w.connect(&token).await?;
    let (id, _, _) = stage_pdf(&mcp).await?;
    let token_id = w.token_id(&token).await?;
    let mut blocker = w.db.pool.begin().await?;
    ownhealth_core::mcp_receipts::lock_token(&mut blocker, token_id).await?;
    let day = limits::today(&mut blocker).await?;
    let cap = limits::limits_of(&mut blocker, Some(token_id))
        .await?
        .egress_bytes_per_day;
    let bytes_left = cap - limits::usage(&mut blocker, token_id, day).await?.bytes;
    let (response, budget) = tokio::join!(
        mcp.call_tool("get_import_status", json!({"profile": "alex", "transfer_id": id})),
        async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "select exists (select 1 from pg_locks waiting, pg_locks held
                         where waiting.locktype = 'advisory' and held.locktype = 'advisory'
                           and waiting.database = held.database and waiting.classid = held.classid
                           and waiting.objid = held.objid and waiting.objsubid = held.objsubid
                           and held.pid = pg_backend_pid() and not waiting.granted)",
                    )
                    .fetch_one(&mut *blocker)
                    .await?;
                    if waiting {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                limits::add_usage(
                    &mut blocker,
                    token_id,
                    day,
                    limits::Usage {
                        bytes: bytes_left,
                        ..limits::Usage::default()
                    },
                )
                .await?;
                Ok::<_, ownhealth_core::Error>(())
            })
            .await??;
            blocker.commit().await?;
            Ok::<_, anyhow::Error>(())
        }
    );
    budget?;
    assert_eq!(response?.err()["code"], "egress_budget_exhausted");
    Ok(())
}

#[tokio::test]
async fn overlapping_submit_retries_leave_a_connection_available() -> R {
    let mut w = world().await?;
    w.rt.pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&w.db.url)
        .await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let mcp = w.connect(&token).await?;
    let observer = w.connect(&token).await?;
    let token_id = w.token_id(&token).await?;
    let (id, _, _) = stage_pdf(&mcp).await?;
    let mut blocker = w.db.pool.begin().await?;
    sqlx::query("lock table import_transfer_chunk in access exclusive mode")
        .execute(&mut *blocker)
        .await?;
    let submit = json!({"profile": "alex", "transfer_id": id, "request_id": Uuid::new_v4()});
    let (submitted, observed) = tokio::join!(mcp.call_tool("submit_import", submit.clone()), async {
        let race = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let verifying: bool = sqlx::query_scalar(
                    "select exists (
                       select 1 from pg_locks
                       where relation = 'import_transfer_chunk'::regclass and database = (
                         select oid from pg_database where datname = current_database()
                       ) and mode = 'AccessShareLock' and not granted
                     )",
                )
                .fetch_one(&w.db.pool)
                .await?;
                if verifying {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let last: chrono::DateTime<chrono::Utc> =
                sqlx::query_scalar("select updated_at from mcp_rate where token_id = $1")
                    .bind(token_id)
                    .fetch_one(&w.db.pool)
                    .await?;
            Ok::<_, sqlx::Error>(last)
        })
        .await;
        let last = race.context("submit never reached the blocked chunk read")??;
        let (replayed, status) = tokio::join!(mcp.call_tool("submit_import", submit), async {
            let status = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let entered: bool = sqlx::query_scalar("select updated_at > $2 from mcp_rate where token_id = $1")
                        .bind(token_id)
                        .bind(last)
                        .fetch_one(&w.db.pool)
                        .await?;
                    if entered {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                observer
                    .call_tool("get_import_status", json!({"profile": "alex", "transfer_id": id}))
                    .await
            })
            .await;
            blocker.commit().await?;
            let data = status.context("overlapping submit used the last connection")??.ok();
            assert_eq!(data["data"]["status"], "staging");
            Ok::<_, anyhow::Error>(())
        });
        status?;
        Ok::<_, anyhow::Error>(replayed?.ok()["data"].clone())
    });
    assert_eq!(observed?, submitted?.ok()["data"]);
    Ok(())
}

#[tokio::test]
async fn existing_record_reads_show_corroboration_only_while_source_is_visible() -> R {
    use ownhealth_core::archive::{RecordKind, link};
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let w = world().await?;
    let profile_id = w.pid("alex");
    let doc = document(&w, "alex", "Synthetic archive source", "other", json!({})).await?;
    let observation = ObservationIn::from_json(json!({
        "profile_id": profile_id, "category": "laboratory", "source_kind": "self_reported",
        "printed_name": "Glucose", "printed_value": "92", "alias_group": "glucose",
        "derivation_version": "test", "effective_at": "2026-09-14T00:00:00Z",
    }))?;
    let mut tx = w.db.pool.begin().await?;
    let fact = commit_observation(
        &mut tx,
        &observation,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        CommitOptions::new("person"),
    )
    .await?;
    link(
        &mut tx,
        RecordKind::Observation,
        fact.id,
        SrcIn {
            profile_id: Some(profile_id),
            document_id: Some(doc),
            page_no: Some(2),
            import_ref: Some("archive:synthetic#L2".into()),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    let src: String = sqlx::query_scalar("select src_id from observation_link where observation_id = $1")
        .bind(fact.id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    let args = json!({"profile":"alex","kind":"observation","id":fact.id});
    let limited = w.connect(&w.tok_scopes(scopes(&["read:labs"])).await?).await?;
    let listed = limited.call("list_records", args.clone()).await?.ok();
    assert_eq!(listed["data"]["records"][0]["src"], fact.src_id);
    assert!(listed["data"]["records"][0].get("corroborating_sources").is_none());
    assert_eq!(
        limited.call("get_source", json!({"src_id":src})).await?.err()["code"],
        "unknown"
    );

    let full = w
        .connect(&w.tok_scopes(scopes(&["read:labs", "read:records"])).await?)
        .await?;
    let listed = full.call("list_records", args.clone()).await?.ok();
    assert_eq!(listed["data"]["records"][0]["corroborating_sources"], json!([src]));
    let evidence = full.call("get_source", json!({"src_id":src})).await?.ok();
    assert_eq!(evidence["data"]["status"], "current");
    assert_eq!(evidence["data"]["location"]["page"], 2, "{evidence}");

    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&w.db.pool)
        .await?;
    let listed = full.call("list_records", args).await?.ok();
    assert!(listed["data"]["records"][0].get("corroborating_sources").is_none());
    assert_eq!(
        full.call("get_source", json!({"src_id":src})).await?.err()["code"],
        "unknown"
    );
    Ok(())
}

#[tokio::test]
async fn corrected_pdf_source_remains_visible_with_just_lab_scope() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, EffectiveTiming, ObservationIn, commit_observation, correct_observation,
        get_observation,
    };
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    let w = world().await?;
    let profile_id = w.pid("alex");
    let user = w.user("alex");
    let doc = document(
        &w,
        "alex",
        "Synthetic corrected PDF",
        "lab_report",
        json!({"sensitive": true}),
    )
    .await?;
    let mut observation = ObservationIn::from_json(json!({
        "profile_id": profile_id, "document_id": doc, "category": "laboratory", "source_kind": "clinical",
        "printed_name": "Glucose", "printed_value": "92", "alias_group": "glucose",
        "derivation_version": "test", "effective_at": "2026-09-14T00:00:00Z",
    }))?;
    let mut tx = w.db.pool.begin().await?;
    let old = commit_observation(
        &mut tx,
        &observation,
        &SrcRef::New(SrcIn {
            profile_id: Some(profile_id),
            document_id: Some(doc),
            page_no: Some(1),
            bbox: Some([0., 0., 1., 1.]),
            ..SrcIn::new("document_region")
        }),
        CommitOptions::new("person"),
    )
    .await?;
    let previous = get_observation(&mut tx, old.id).await?.context("previous reading")?;
    observation.printed_value = "94".into();
    let timing = EffectiveTiming::new(observation.effective_at, EffectivePrecision::Date);
    correct_observation(
        &mut tx,
        &previous,
        observation,
        &SrcRef::New(SrcIn::manual(Some(user))),
        "synthetic correction",
        user,
        &timing,
    )
    .await?;
    tx.commit().await?;

    let reader = w.connect(&w.tok_scopes(scopes(&["read:labs"])).await?).await?;
    let evidence = reader.call_tool("get_source", json!({"src_id":old.src_id})).await?.ok();
    assert_eq!(evidence["data"]["status"], "superseded", "{evidence}");
    Ok(())
}

#[tokio::test]
async fn sensitive_archive_corroboration_requires_sensitive_scope() -> R {
    use ownhealth_core::archive::{RecordKind, link};
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let w = world().await?;
    let profile_id = w.pid("alex");
    let doc = document(&w, "alex", "Synthetic sensitive archive", "lab_report", json!({})).await?;
    let observation = ObservationIn::from_json(json!({
        "profile_id": profile_id, "category": "laboratory", "source_kind": "self_reported",
        "printed_name": "Glucose", "printed_value": "92", "alias_group": "glucose",
        "derivation_version": "test", "effective_at": "2026-09-14T00:00:00Z", "sensitivity": ["mental_health"],
    }))?;
    let mut tx = w.db.pool.begin().await?;
    let fact = commit_observation(
        &mut tx,
        &observation,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        CommitOptions::new("person"),
    )
    .await?;
    link(
        &mut tx,
        RecordKind::Observation,
        fact.id,
        SrcIn {
            profile_id: Some(profile_id),
            document_id: Some(doc),
            page_no: Some(1),
            import_ref: Some("archive:synthetic#L2".into()),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    let src: String = sqlx::query_scalar("select src_id from observation_link where observation_id = $1")
        .bind(fact.id)
        .fetch_one(&mut *tx)
        .await?;
    // Exercise the fact's sensitivity even when the origin document itself can be opened.
    sqlx::query("update document set flags = '{}' where id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let args = json!({"src_id":src});
    let restricted = w.connect(&w.tok_scopes(scopes(&["read:labs"])).await?).await?;
    assert_eq!(
        restricted.call_tool("get_source", args.clone()).await?.err()["code"],
        "unknown"
    );
    let allowed = w
        .connect(&w.tok_scopes(scopes(&["read:labs", "read:sensitive"])).await?)
        .await?;
    assert_eq!(
        allowed.call_tool("get_source", args).await?.ok()["data"]["status"],
        "current"
    );
    Ok(())
}

#[tokio::test]
async fn archive_transfer_rechecks_sensitive_grant_before_begin_and_append_replays() -> R {
    let w = world().await?;
    let token = w
        .tok_scopes(scopes(&["read:records", "read:sensitive", "write:propose"]))
        .await?;
    let client = w.connect(&token).await?;
    let bytes = b"{\"schema\":\"ownhealth.clinical-archive/v1\"}\n{}\n";
    let begin = json!({
        "profile": "alex", "purpose": "document", "format": "clinical_archive_jsonl",
        "filename": "synthetic.jsonl", "bytes": bytes.len(),
        "sha256": hex::encode(Sha256::digest(bytes)), "request_id": Uuid::new_v4(),
    });
    let staged = client.call_tool("begin_import", begin.clone()).await?.ok();
    let id = &staged["data"]["transfer_id"];
    let chunk = json!({
        "profile": "alex", "transfer_id": id, "offset": 0,
        "bytes_base64": STANDARD.encode(&bytes[..1]), "request_id": Uuid::new_v4(),
    });
    client.call_tool("append_import_chunk", chunk.clone()).await?.ok();
    sqlx::query("update profile_grant set categories = array_remove(categories, 'read:sensitive') where profile_id = $1 and user_id = $2")
        .bind(w.pid("alex")).bind(w.user("alex")).execute(&w.db.pool).await?;
    let denied = client.call_tool("begin_import", begin).await?.err();
    assert_eq!(denied["code"], "scope_missing", "{denied}");
    let denied = client.call_tool("append_import_chunk", chunk).await?.err();
    assert_eq!(denied["code"], "scope_missing", "{denied}");
    let denied = client
        .call_tool(
            "append_import_chunk",
            json!({
                "profile":"alex", "transfer_id":id, "offset":1, "bytes_base64":STANDARD.encode(&bytes[1..]),
                "request_id":Uuid::new_v4(),
            }),
        )
        .await?
        .err();
    assert_eq!(denied["code"], "scope_missing", "{denied}");
    Ok(())
}

#[tokio::test]
async fn begin_import_schema_limits_each_document_format() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let client = w.connect(&token).await?;
    let tools = client.list_tools().await?;
    let schema = &tools
        .iter()
        .find(|tool| tool["name"] == "begin_import")
        .context("begin_import")?["inputSchema"];
    assert_eq!(
        schema.pointer("/else/if/properties/format/const"),
        Some(&json!(ownhealth_core::archive::FORMAT))
    );
    assert_eq!(
        schema.pointer("/else/then/properties/bytes/maximum"),
        Some(&json!(ownhealth_core::archive::MAX_BYTES))
    );
    assert_eq!(
        schema.pointer("/then/properties/bytes/maximum"),
        Some(&json!(ownhealth_core::documents::import_transfer::FHIR_BYTES_MAX))
    );
    Ok(())
}

/// A tool call that waits for its profile holds neither its token nor the account: closing the login takes
/// the profile first and then both, so a call that held them while it waited would deadlock with it.
#[tokio::test]
async fn a_call_waits_for_its_profile_before_it_holds_the_token() -> R {
    let w = world().await?;
    let token = w.token(Tok::default()).await?;
    let mcp = w.connect(&token).await?;
    let (id, _, _) = stage_pdf(&mcp).await?;
    let token_id = w.token_id(&token).await?;
    let calls = [
        ("list_documents", json!({"profile": "alex"})),
        ("get_import_status", json!({"profile": "alex", "transfer_id": id})),
        (
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "family_member", "op": "add",
                   "fields": {"relationship": "MTH",
                              "conditions": [{"condition_kind": "cancer_breast", "onset_age": 52}]}}),
        ),
    ];
    for (name, args) in calls {
        let mut closing = w.db.pool.begin().await?;
        ownhealth_core::access::lock_profile_for_update(&mut closing, w.pid("alex")).await?;
        let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *closing)
            .await?;
        let (response, free) = tokio::join!(mcp.call_tool(name, args), async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "select exists (select from pg_stat_activity where datname = current_database() \
                         and $1 = any(pg_blocking_pids(pid)))",
                    )
                    // outside the transaction, which would keep its first view of the backends
                    .bind(holder)
                    .fetch_one(&w.db.pool)
                    .await?;
                    if waiting {
                        return Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
            // what the closure takes next, in a transaction of its own that ends at once
            let free = sqlx::query(
                "select 1 from api_token t join app_user u on u.id = t.user_id where t.id = $1 \
                 for no key update nowait",
            )
            .bind(token_id)
            .execute(&w.db.pool)
            .await;
            closing.commit().await?;
            Ok::<_, anyhow::Error>(free)
        });
        let free = free?;
        assert!(
            free.is_ok(),
            "{name} holds its token or account while it waits: {free:?}"
        );
        let response = response?;
        assert!(!response.is_error, "{name}: {}", response.raw);
    }
    Ok(())
}

/// Poll `call` until it waits for a lock the backend `holder` has.
async fn until_it_waits<F>(w: &World, holder: i32, mut call: std::pin::Pin<&mut F>, case: &str) -> R
where
    F: Future<Output = anyhow::Result<ToolRes>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        tokio::select! {
            early = call.as_mut() => anyhow::bail!("{case} was answered before it waited: {}", early?.raw),
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        let waiting: bool = sqlx::query_scalar(
            "select exists (select from pg_stat_activity where datname = current_database() \
             and $1 = any(pg_blocking_pids(pid)))",
        )
        // outside the transaction, which would keep its first view of the backends
        .bind(holder)
        .fetch_one(&w.db.pool)
        .await?;
        if waiting {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{case} never waited for its profile"
        );
    }
}

/// A proposal that waits for its profile while the login closes is refused, and so is the retry of an
/// earlier one: the token that sent that one outlives the login with its receipt, and must do nothing more.
#[tokio::test]
async fn a_proposal_that_waited_for_a_closing_login_is_refused() -> R {
    for case in ["a new proposal", "a retry"] {
        let w = world().await?;
        let mcp = w.connect(&w.token(Tok::default()).await?).await?;
        let first = json!({"profile": "alex", "kind": "note", "payload": {"text": "Nota de prueba uno."},
                           "request_id": Uuid::new_v4()});
        let sent = mcp.call_tool("propose", first.clone()).await?;
        assert!(!sent.is_error, "{}", sent.raw);
        let args = if case == "a retry" {
            first
        } else {
            json!({"profile": "alex", "kind": "note", "payload": {"text": "Nota de prueba dos."}})
        };
        // someone else manages every profile Alex does, so the login may close
        sqlx::query(
            "insert into profile_grant (user_id, profile_id, role, categories) \
             select $1, profile_id, 'guardian', categories from profile_grant where user_id = $2 \
             on conflict (user_id, profile_id) do update set role = 'guardian', break_glass = false, expires_at = null",
        )
        .bind(w.user("sam"))
        .bind(w.user("alex"))
        .execute(&w.db.pool)
        .await?;
        let mut closing = w.db.pool.begin().await?;
        ownhealth_core::access::lock_profile_for_update(&mut closing, w.pid("alex")).await?;
        let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *closing)
            .await?;
        let call = mcp.call_tool("propose", args);
        tokio::pin!(call);
        until_it_waits(&w, holder, call.as_mut(), case).await?;
        let closed = async {
            ownhealth_auth::household::delete_account(&mut closing, w.user("alex"))
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            closing.commit().await?;
            Ok::<_, anyhow::Error>(())
        };
        let (closed, response) = tokio::join!(closed, call);
        closed?;
        let response = response?;
        assert_eq!(response.err()["code"], "scope_missing", "{case}: {}", response.raw);
        let saved: i64 = sqlx::query_scalar("select count(*) from review_item where kind = 'agent_proposal'")
            .fetch_one(&w.db.pool)
            .await?;
        assert_eq!(saved, 1, "{case}: only the proposal sent before the closure");
    }
    Ok(())
}

/// A proposal that waits for its profile while the profile is deleted is refused as a lost permission, also
/// when its token went with the profile.
#[tokio::test]
async fn a_proposal_that_waited_for_a_deleted_profile_is_refused() -> R {
    for (case, profiles) in [
        ("a token for two profiles", vec!["alex", "lucia"]),
        ("a token for that profile only", vec!["alex"]),
    ] {
        let w = world().await?;
        let token = w
            .token(Tok {
                profiles,
                ..Tok::default()
            })
            .await?;
        let mcp = w.connect(&token).await?;
        let mut deleting = w.db.pool.begin().await?;
        // the family history head first, as the deletion takes it
        ownhealth_core::family::shared::lock_history_of_profile(&mut deleting, w.pid("alex")).await?;
        ownhealth_core::access::lock_profile_for_update(&mut deleting, w.pid("alex")).await?;
        let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *deleting)
            .await?;
        let call = mcp.call_tool(
            "propose",
            json!({"profile": "alex", "kind": "note", "payload": {"text": "Nota de prueba."}}),
        );
        tokio::pin!(call);
        until_it_waits(&w, holder, call.as_mut(), case).await?;
        let deleted = async {
            ownhealth_auth::household::delete_profile(&mut deleting, w.pid("alex"))
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            deleting.commit().await?;
            Ok::<_, anyhow::Error>(())
        };
        let (deleted, response) = tokio::join!(deleted, call);
        deleted?;
        let response = response?;
        assert_eq!(response.err()["code"], "scope_missing", "{case}: {}", response.raw);
    }
    Ok(())
}

/// A refusal lists the profiles its token reaches. When the token is deleted before the refusal is counted,
/// the agent gets one that names none of them.
#[tokio::test]
async fn a_refusal_names_no_profile_once_its_token_is_deleted() -> R {
    let w = world().await?;
    let token = w.token(Tok::default()).await?;
    let token_id = w.token_id(&token).await?;
    let mcp = w.connect(&token).await?;
    let args = json!({"profile": "carmen"});
    let before = mcp.call_tool("get_health_status", args.clone()).await?;
    assert_eq!(before.err()["code"], "profile_not_granted", "{}", before.raw);
    assert!(before.raw.to_string().contains("alex"), "{}", before.raw);
    let mut deleting = w.db.pool.begin().await?;
    sqlx::query("select 1 from mcp_usage where token_id = $1 for update")
        .bind(token_id)
        .execute(&mut *deleting)
        .await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *deleting)
        .await?;
    let call = mcp.call_tool("get_health_status", args);
    tokio::pin!(call);
    until_it_waits(&w, holder, call.as_mut(), "a refusal").await?;
    let deleted = async {
        sqlx::query("delete from api_token where id = $1")
            .bind(token_id)
            .execute(&mut *deleting)
            .await?;
        deleting.commit().await
    };
    let (deleted, after) = tokio::join!(deleted, call);
    deleted?;
    let after = after?;
    assert_eq!(after.err()["code"], "scope_missing", "{}", after.raw);
    assert!(!after.raw.to_string().contains("alex"), "{}", after.raw);
    let audited: i64 =
        sqlx::query_scalar("select count(*) from audit_event where token_id = $1 and result_kind = 'denied'")
            .bind(token_id)
            .fetch_one(&w.db.pool)
            .await?;
    assert_eq!(audited, 2, "both refusals are audited");
    Ok(())
}
