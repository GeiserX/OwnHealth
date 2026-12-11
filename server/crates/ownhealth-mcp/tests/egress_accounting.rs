//! The identity boundary and what a call is charged: the budget, the usage and the audit row count
//! the text the client gets, the boundary loads before anything commits, and a profile handle opens a
//! profile only through an ordinary grant. Synthetic data only.

mod common;

use common::*;
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::demo::create_rivera_family;
use serde_json::json;
use uuid::Uuid;

/// A minimal-mode token with no rate or fact limit in the way.
async fn minimal(w: &World, profiles: Vec<&'static str>) -> anyhow::Result<String> {
    let tok = w
        .token(Tok {
            identity_mode: "minimal",
            profiles,
            ..Tok::default()
        })
        .await?;
    for (limit, v) in [("rate_per_min", 1_000_000), ("egress_facts_per_day", 1_000_000)] {
        w.set_limit(&tok, limit, v).await?;
    }
    Ok(tok)
}

async fn charged(w: &World, tok: &str) -> anyhow::Result<(i64, i64)> {
    Ok(sqlx::query_as(
        "select coalesce(sum(calls), 0)::bigint, coalesce(sum(bytes), 0)::bigint from mcp_usage where token_id = $1",
    )
    .bind(w.token_id(tok).await?)
    .fetch_one(&w.db.pool)
    .await?)
}

#[tokio::test]
async fn a_resource_read_is_charged_the_bytes_the_client_gets() -> R {
    let w = world().await?;
    let tok = minimal(&w, vec!["alex"]).await?;
    let cl = w.connect(&tok).await?;
    let handle = w.handle(&tok, "alex").await?;
    let mut sent = 0;
    for uri in [
        "ownhealth://profiles".to_string(),
        format!("ownhealth://profile/{handle}/status"),
        format!("ownhealth://profile/{handle}/status.md"),
    ] {
        sent += cl.read_text(&uri).await?.len() as i64;
    }
    let (_, bytes) = charged(&w, &tok).await?;
    assert_eq!(bytes, sent, "the daily budget counts the text sent");
    let audited: i64 = sqlx::query_scalar(
        "select coalesce(sum(bytes_out), 0)::bigint from audit_event where token_id = $1 and action = 'resources/read'",
    )
    .bind(w.token_id(&tok).await?)
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!(audited, sent, "the audit rows count the text sent");
    Ok(())
}

#[tokio::test]
async fn a_boundary_that_cannot_load_commits_no_write_and_charges_no_read() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    // a caller from another household with alex's own grant on alex's profile: the call reads that
    // profile's household, the boundary also reads the caller's own one
    let other = create_rivera_family(&mut c, &format!("Otra {}", &Uuid::new_v4().simple().to_string()[..6])).await?;
    let caller = other.user("alex");
    sqlx::query(
        "insert into profile_grant (user_id, profile_id, role, categories) \
         select $1, profile_id, role, categories from profile_grant where user_id = $2 and profile_id = $3",
    )
    .bind(caller)
    .bind(w.user("alex"))
    .bind(w.pid("alex"))
    .execute(&mut *c)
    .await?;
    let tok = create_token(
        &mut c,
        &TokenIn {
            user_id: caller,
            label: "Claude Code · test",
            profile_ids: vec![w.pid("alex")],
            scopes: all().into_iter().collect(),
            default_profile: None,
            days: 90,
            identity_mode: "minimal",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .plaintext;
    drop(c);
    for (limit, v) in [("rate_per_min", 1_000_000), ("egress_facts_per_day", 1_000_000)] {
        w.set_limit(&tok, limit, v).await?;
    }
    let cl = w.connect(&tok).await?;
    let handle = w.handle(&tok, "alex").await?;
    // reading a name of the caller's own household now fails, so only the boundary's load fails
    // (a constant 1/0 would fail at plan time, whatever the row)
    w.exec(&format!(
        "do $$ declare cols text; begin \
           select string_agg(case when column_name = 'display_name' \
             then 'case when household_id = ''{h}'' then (1 / (length(display_name) * 0))::text \
                   else display_name end as display_name' \
             else quote_ident(column_name) end, ', ' order by ordinal_position) into cols \
           from information_schema.columns where table_schema = current_schema() and table_name = 'app_user'; \
           alter table app_user rename to app_user_rows; \
           execute format('create view app_user as select %s from app_user_rows', cols); \
         end $$;",
        h = other.household_id
    ))
    .await?;
    let write = cl
        .call_tool(
            "propose_change",
            json!({"profile": handle, "request_id": Uuid::new_v4(), "record_kind": "condition", "op": "add",
                   "fields": {"text": "Synthetic sprain"}}),
        )
        .await;
    assert!(!matches!(&write, Ok(r) if !r.is_error), "{write:?}");
    let queued: i64 = sqlx::query_scalar("select count(*) from review_item where profile_id = $1")
        .bind(w.pid("alex"))
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(queued, 0, "a write whose answer cannot be sealed is not committed");
    let read = cl.read_resource(&format!("ownhealth://profile/{handle}/status")).await;
    assert!(read.is_err(), "{read:?}");
    assert_eq!(charged(&w, &tok).await?, (0, 0), "nothing is charged");
    Ok(())
}

#[tokio::test]
async fn a_profile_handle_opens_no_profile_through_an_emergency_grant_alone() -> R {
    let w = world().await?;
    let tok = minimal(&w, vec!["alex", "lucia"]).await?;
    let cl = w.connect(&tok).await?;
    let (alex, lucia) = (w.handle(&tok, "alex").await?, w.handle(&tok, "lucia").await?);
    let status = |h: &str| format!("ownhealth://profile/{h}/status");
    assert!(
        cl.read_resource(&status(&lucia)).await.is_ok(),
        "an ordinary grant reads"
    );
    sqlx::query(
        "update profile_grant set break_glass = true, expires_at = now() + interval '14 days' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(w.user("alex"))
    .bind(w.pid("lucia"))
    .execute(&w.db.pool)
    .await?;
    // the tools refuse the handle, and so does the resource
    let e = cl.call("get_health_status", json!({"profile": lucia})).await?.err();
    assert_eq!(e["code"], "profile_not_granted", "{e}");
    assert!(cl.read_resource(&status(&lucia)).await.is_err());
    assert!(
        cl.read_resource(&status(&alex)).await.is_ok(),
        "another grant still reads"
    );
    Ok(())
}
