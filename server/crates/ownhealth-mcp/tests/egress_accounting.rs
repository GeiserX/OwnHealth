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
    // With an empty bucket, neither endpoint should try to read that broken view.
    w.set_limit(&tok, "rate_per_min", 1).await?;
    sqlx::query("insert into mcp_rate (token_id, tokens, updated_at) values ($1, 0, now()) on conflict (token_id) do update set tokens = 0, updated_at = now()")
        .bind(w.token_id(&tok).await?).execute(&w.db.pool).await?;
    let tool = cl
        .call_tool("list_records", json!({"profile": handle, "kind": "condition"}))
        .await;
    let read = cl.read_resource("ownhealth://profiles").await;
    assert!(
        matches!(&tool, Ok(r) if r.err()["code"] == "rate_limited"),
        "{tool:?}, {read:?}"
    );
    assert!(
        matches!(&read, Err(e) if e.message.contains("rate_limited")),
        "{read:?}"
    );
    assert_eq!(charged(&w, &tok).await?, (2, 0));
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
    let uris = cl.list_resources().await?;
    assert!(uris.contains(&status(&alex)));
    assert!(!uris.iter().any(|uri| uri.contains(&lucia)), "{uris:?}");
    let profiles = cl.read_text("ownhealth://profiles").await?;
    assert!(profiles.contains(&alex) && !profiles.contains(&lucia), "{profiles}");
    // the tools refuse the handle, and so does the resource
    let e = cl.call("get_health_status", json!({"profile": lucia})).await?.err();
    assert_eq!(e["code"], "profile_not_granted", "{e}");
    assert!(cl.read_resource(&status(&lucia)).await.is_err());
    assert!(
        cl.read_resource(&status(&alex)).await.is_ok(),
        "another grant still reads"
    );
    sqlx::query("update profile_grant set break_glass = true, expires_at = now() + interval '14 days' where user_id = $1 and profile_id = $2")
        .bind(w.user("alex")).bind(w.pid("alex")).execute(&w.db.pool).await?;
    assert!(
        !cl.list_resources()
            .await?
            .iter()
            .any(|uri| uri.starts_with("ownhealth://profile"))
    );
    assert!(cl.read_resource("ownhealth://profiles").await.is_err());
    Ok(())
}

#[tokio::test]
async fn tool_accounting_uses_only_the_releases_sent() -> R {
    let w = world().await?;
    sqlx::query("update genome_dataset set db_versions = $1 where profile_id = $2")
        .bind(json!({"clinvar": "2026-10-28", "operator": "Alex Rivera"}))
        .bind(w.pid("alex"))
        .execute(&w.db.pool)
        .await?;
    for mode in ["minimal", "pseudonymous", "full"] {
        let tok = w
            .token(Tok {
                identity_mode: mode,
                ..Tok::default()
            })
            .await?;
        let cl = w.connect_real(&tok).await?;
        let r = cl.call("get_genome_findings", json!({"profile": "me"})).await?;
        let env = r.ok();
        assert_eq!(env["db_versions"]["clinvar"], "2026-10-28");
        // a name that is no database comes only in full mode, as text from the file
        assert!(env["db_versions"].get("operator").is_none(), "{mode}");
        assert_eq!(env["db_versions"].get("other").is_some(), mode == "full");
        let sent = (ownhealth_mcp::envelope::dumps(&env).len() + r.text.len()) as i64;
        assert_eq!(charged(&w, &tok).await?, (1, sent), "{mode}");
        let audited: i32 = sqlx::query_scalar(
            "select bytes_out from audit_event where token_id = $1 and tool = 'get_genome_findings'",
        )
        .bind(w.token_id(&tok).await?)
        .fetch_one(&w.db.pool)
        .await?;
        assert_eq!(i64::from(audited), sent);
    }
    Ok(())
}

#[tokio::test]
async fn minimal_freshness_covers_historical_years() -> R {
    let w = world().await?;
    let mut conn = w.conn().await?;
    add_obs(
        &mut conn,
        w.pid("lucia"),
        obs("Synthetic lab", "10", None, "synthetic", None, "1899-12-31"),
        None,
    )
    .await?;
    drop(conn);
    let cl = w.connect(&minimal(&w, vec!["lucia"]).await?).await?;
    let data: serde_json::Value = serde_json::from_str(&cl.read_text("ownhealth://profiles").await?)?;
    let labs = &data["profiles"][0]["data_freshness"]["labs"];
    assert!(
        labs.as_str().is_some_and(|s| s.ends_with(" days before as_of")),
        "{labs}"
    );
    Ok(())
}

#[test]
fn comparison_releases_must_have_a_release_shape_in_minimal_mode() {
    let data = json!({"facts_release": "Rivera 2026-10-28", "release_from": "Alex", "release_to": "2026-10-28"});
    let day = ownhealth_core::access::today();
    let shown = ownhealth_mcp::redact::apply(data.clone(), "minimal", day, &[]);
    assert_eq!(
        shown,
        json!({"facts_release": "redacted", "release_from": "redacted", "release_to": "2026-10-28"})
    );
    assert_eq!(ownhealth_mcp::redact::apply(data.clone(), "full", day, &[]), data);
}
