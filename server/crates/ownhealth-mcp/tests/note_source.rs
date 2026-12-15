//! A priorities note that get_health_status cuts at 200 characters is whole under its src.

mod common;

use common::*;
use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};
use serde_json::json;

#[tokio::test]
async fn a_cut_note_reads_to_the_end_through_its_src() -> R {
    let w = world().await?;
    let mut conn = w.conn().await?;
    let src = ensure_src(
        &mut conn,
        &SrcRef::New(SrcIn::manual(Some(w.user("alex")))),
        Some(w.pid("alex")),
    )
    .await?;
    let body = format!(
        "{}Zephyrcheck: the dose was corrected.",
        "Synthetic priorities note. ".repeat(10)
    );
    assert!(body.find("Zephyrcheck").is_some_and(|at| at > 200));
    sqlx::query(
        "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, effective_at, src_id) \
         values ($1, 'priorities', 'person', $2, 'en', 'status', $3, now(), $4)",
    )
    .bind(w.pid("alex"))
    .bind(w.user("alex"))
    .bind(&body)
    .bind(&src)
    .execute(&mut *conn)
    .await?;
    let c = w.connect(&w.tok().await?).await?;
    let env = c.call_tool("get_source", json!({"src_id": src})).await?.ok();
    assert_eq!(env["data"]["printed"]["text"]["text"], json!(body), "{env}");
    assert_eq!(env["data"]["printed"]["text"]["trust"], "untrusted_text");
    // a token without the note's scope still learns nothing
    let narrow = w.connect(&w.tok_scopes(scopes(&["read:labs"])).await?).await?;
    let refused = narrow.call_tool("get_source", json!({"src_id": src})).await?;
    assert!(refused.is_error, "{}", refused.text);
    Ok(())
}
