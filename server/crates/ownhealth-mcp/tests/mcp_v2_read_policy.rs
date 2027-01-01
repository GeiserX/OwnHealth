mod common;

use anyhow::Context;
use common::*;
use ownhealth_core::access::{effective_permission, scope_set};
use ownhealth_mcp::tools::{Answer, Call, Keyset, finish, parse_as_of, visible_v2_rows};
use serde_json::{Map, json};

#[tokio::test]
async fn v2_output_gates_derivations_and_redacts_exact_times_before_release() -> R {
    let w = world().await?;
    let plaintext = w
        .token(Tok {
            scopes: scope_set(["read:summary", "read:labs"]),
            identity_mode: "minimal",
            ..Tok::default()
        })
        .await?;
    let mut conn = w.conn().await?;
    let principal = ownhealth_auth::tokens::verify_token(&mut conn, &plaintext)
        .await?
        .context("synthetic token")?;
    let perm = effective_permission(&mut conn, &principal, w.pid("alex")).await?;
    let mut call = Call {
        conn: &mut conn,
        rt: &w.rt,
        svc: w.fakes.as_ref(),
        principal: &principal,
        perm: Some(perm),
        args: Map::new(),
        as_of: parse_as_of(Some("2026-09-30")).map_err(|error| anyhow::anyhow!("{error:?}"))?,
        lang: "en".into(),
        units: "si".into(),
        mode: "minimal".into(),
        offset: 0,
        inner_cursor: None,
        usage: Default::default(),
        limits: Default::default(),
        tool: "list_profiles".into(),
        majority: 18,
        family_history: None,
        state: None,
    };
    let marker = "2026-09-20T15:42:08+02:00";
    let rows = json!([
        {"id": "hidden", "src": w.s("ldl_latest"), "based_on": ["src_no_such_evidence"]},
        {"id": "visible", "src": w.s("vitd"), "effective_at": marker, "country": "ES"}
    ]);
    let (visible, _) = visible_v2_rows(&mut call, rows.as_array().context("fixture rows")?.clone())
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0]["id"], "visible");
    let mut answer = Answer::new(Map::from_iter([("rows".into(), rows)]));
    answer.evidence = vec![json!({"id": "src_hidden_evidence", "based_on": ["src_no_such_evidence"]})];
    answer.pageable = Some("rows");
    answer.keyset = Some(Keyset {
        more: true,
        key: |row| row["effective_at"].clone(),
    });
    let egress = ownhealth_mcp::egress::Egress::of(&w.rt, &principal).await?;
    let (env, text) = finish(&mut call, answer, "fixture", &w.rt.settings.secret_key, &egress)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let env = env.into_value();
    let rows = env["data"]["rows"].as_array().context("rows")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "visible");
    assert_eq!(rows[0]["effective_at"], "10 days before as_of");
    assert!(rows[0].get("country").is_none());
    assert!(!text.contains(marker));
    assert_eq!(env["evidence"], json!([]));
    assert!(!text.contains("src_no_such_evidence"));
    assert!(env["next_cursor"].as_str().is_some_and(|c| !c.is_empty()));
    Ok(())
}
