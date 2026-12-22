use futures::future::BoxFuture;
use ownhealth_core::access::Permission;
use ownhealth_core::derived_wearables::{self as dw, Derivation, StoredDay};
use ownhealth_core::providers::Reader;
use ownhealth_core::review::{ChangeDraft, ChangeOp, McpChange};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext, ToolResult};
use crate::{envelope::ToolError, v2_contract as v2};

pub static DAY: ChangeDomain = ChangeDomain {
    kind: dw::DAY_KIND,
    available: |perm| perm.has("read:wearables") && perm.can("write"),
    action: |_| "write",
    fields_schema: || {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["value"],
            "properties": {"value": {"type": ["number", "null"], "minimum": 0}}
        })
    },
    authorize,
    prepare,
    apply,
};

fn patch(draft: &ChangeDraft) -> ToolResult<Option<f64>> {
    if draft.op != ChangeOp::Correct {
        return Err(ToolError::fix(
            "bad_input",
            "A daily wearable value supports op correct.",
            "Use begin_import to add a CSV.",
        )
        .into());
    }
    let value = draft
        .fields
        .as_ref()
        .and_then(|m| m.get("value"))
        .ok_or_else(v2::bad_input)?;
    match value {
        Value::Null => Ok(None),
        _ => value
            .as_f64()
            .filter(|v| dw::valid_value(Some(*v)))
            .map(Some)
            .ok_or_else(|| v2::bad_input().into()),
    }
}

async fn available(
    conn: &mut PgConnection,
    perm: &Permission,
    draft: &ChangeDraft,
    reader: Reader,
) -> ToolResult<(StoredDay, Derivation)> {
    if !perm.has("read:wearables") {
        return Err(v2::scope_missing().into());
    }
    let target = draft.target.as_ref().ok_or_else(v2::bad_input)?;
    let id: Uuid = target.id.parse().map_err(|_| v2::bad_input())?;
    let day = dw::target(conn, perm.profile.id, id)
        .await?
        .ok_or_else(dw::unavailable)?;
    let d = dw::derivations(conn, perm, Some(day.derivation_id))
        .await?
        .pop()
        .ok_or_else(dw::unavailable)?;
    if !dw::terms_allow(reader, &d.providers) {
        return Err(dw::unavailable().into());
    }
    if target.version != day.id.to_string() {
        return Err(v2::stale_version().into());
    }
    Ok((day, d))
}

/// A correction is a write: its proposer needs the write role as well as the scope, as every other
/// write domain asks. The reviewer's own write role is checked when the review decides.
fn proposer_may_write(perm: &Permission) -> ToolResult<()> {
    if perm.has("read:wearables") && perm.can("write") {
        Ok(())
    } else {
        Err(v2::scope_missing_on(perm, &["read:wearables", v2::WRITE_GRANT]).into())
    }
}

fn authorize<'a>(
    conn: &'a mut PgConnection,
    ctx: &'a ChangeContext<'a>,
    draft: &'a ChangeDraft,
) -> BoxFuture<'a, ToolResult<()>> {
    Box::pin(async move {
        proposer_may_write(ctx.permission)?;
        patch(draft)?;
        available(conn, ctx.permission, draft, Reader::Shared).await?;
        Ok(())
    })
}

fn prepare<'a>(
    conn: &'a mut PgConnection,
    ctx: &'a ChangeContext<'a>,
    draft: ChangeDraft,
) -> BoxFuture<'a, ToolResult<PreparedChange>> {
    Box::pin(async move {
        proposer_may_write(ctx.permission)?;
        let (day, d) = available(conn, ctx.permission, &draft, Reader::Shared).await?;
        if day.status != "current" {
            return Err(v2::stale_version().into());
        }
        let sensitive = d.sensitive || ownhealth_core::documents::document_is_sensitive(conn, d.document_id).await?;
        Ok(PreparedChange {
            shown_checks: None,
            payload: McpChange {
                draft,
                category: "read:wearables".into(),
                sensitive,
                manage: false,
                checks: Vec::new(),
                previous_fields: Map::from_iter([
                    ("value".into(), json!(day.day.value)),
                    ("date".into(), json!(day.day.date)),
                    ("metric".into(), json!(day.metric)),
                    ("statistic".into(), json!(day.statistic)),
                    ("unit".into(), json!(day.unit)),
                    ("row".into(), json!(day.day.row)),
                    // Two series can share every field above: the source and method tell them apart.
                    ("source".into(), json!(d.source)),
                    ("method_key".into(), json!(d.method.method_key)),
                    ("method_version".into(), json!(d.method.method_version)),
                ]),
                next_fields: None,
                required_documents: vec![d.document_id],
                replaces_note: None,
                unassessed_checks: None,
            },
            document: Some(d.document_id),
            sources: vec![day.src],
        })
    })
}

fn apply<'a>(
    conn: &'a mut PgConnection,
    ctx: &'a ReviewContext<'a>,
    change: &'a McpChange,
) -> BoxFuture<'a, ToolResult<AppliedChange>> {
    Box::pin(async move {
        let draft = &change.draft;
        let (day, derivation) = available(conn, ctx.reviewer_permission, draft, Reader::WearablesPage).await?;
        // The review locked the change's documents before its item (`lock_mcp_change_documents`), so
        // the series' file must be one of them; it is read again under that lock.
        if !change.required_documents.contains(&derivation.document_id) {
            return Err(dw::unavailable().into());
        }
        let active: Option<Uuid> =
            sqlx::query_scalar("select id from document where id = $1 and profile_id = $2 and status = 'active'")
                .bind(derivation.document_id)
                .bind(ctx.reviewer_permission.profile.id)
                .fetch_optional(&mut *conn)
                .await?;
        if active.is_none() {
            return Err(dw::unavailable().into());
        }
        let value = patch(draft)?;
        let reason = draft.reason.as_deref().ok_or_else(v2::bad_input)?;
        let id = dw::correct(conn, &day, value, reason)
            .await
            .map_err(|error| match error {
                ownhealth_core::Error::Review(_) => super::super::Fail::from(v2::stale_version()),
                other => other.into(),
            })?;
        Ok(AppliedChange {
            ids: vec![id],
            src_ids: vec![day.src],
        })
    })
}
