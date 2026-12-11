//! Shared relatives for agents (data-gap design 7): the `evidence` and `revisions` views of
//! `get_family_history`, and reviewed `family_claim` changes, which say how a fact of a shared
//! relative stands (`reported`, `documented` with one of its files, or `disputed`).
//!
//! Both views take `id`, a shared relative from the members view, and read it on the caller's own
//! grant, as the household page does, as it stands now: they take no `as_of`. A claim on a file the
//! caller cannot open does not show. A `family_claim` proposal needs the proposer to be one of the
//! people who may edit the relative, when it is made and again when it is approved. A claim that
//! names a sensitive file is a sensitive proposal, and its reviewer must be able to open the file.

use std::cmp::Reverse;
use std::collections::HashMap;

use ownhealth_core::access::{self, Permission};
use ownhealth_core::family::claims::{self, ClaimIn};
use ownhealth_core::family::gate as relatives;
use ownhealth_core::family::resolve::{Provenance, Unit};
use ownhealth_core::family::{self, Member, ancestors, shared};
use ownhealth_core::review::{ChangeDraft, ChangeOp, McpChange};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::change::{AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext};
use super::family_records::{evidence_handle, page};
use super::{Answer, Call, ToolResult};
use crate::envelope::ToolError;
use crate::gate::Withheld;
use crate::v2_contract as v2;

/// The views of `get_family_history` this module answers; each needs `id`.
pub const VIEWS: &[&str] = &["evidence", "revisions"];

/// Change sets one `revisions` read loads at most; the page cuts them to `limit`.
const MAX_REVISIONS: i64 = 1000;

fn unknown_relative() -> ToolError {
    ToolError::fix(
        "unknown",
        "This shared relative is unavailable.",
        "Use the id of a shared relative from get_family_history view members.",
    )
}

fn unknown_claim() -> ToolError {
    ToolError::fix(
        "unknown",
        "This claim is unavailable.",
        "Use a claim id from get_family_history view evidence.",
    )
}

/// A field-named argument error: which field is wrong and what it accepts.
fn bad_field(field: &str, problem: &str, accepts: &str) -> ToolError {
    ToolError::fix(v2::BAD_INPUT, format!("Invalid {field}: {problem}"), accepts.to_owned())
}

/// The relative `handle` of `perm`'s profile, if it is a shared relative `perm` may see at `cutoff`.
async fn shared_relative(
    conn: &mut PgConnection,
    principal: &access::Principal,
    secret: &str,
    perm: &Permission,
    handle: &str,
    cutoff: family::Cutoff,
) -> ToolResult<(Member, Uuid)> {
    let id = if principal.identity_mode == "full" {
        Uuid::parse_str(handle).ok()
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar("select id from family_member where profile_id = $1")
            .bind(perm.profile.id)
            .fetch_all(&mut *conn)
            .await?;
        ids.into_iter()
            .find(|id| v2::record_handle(secret, principal, "family_member", *id) == handle)
    };
    let Some(id) = id else {
        return Err(unknown_relative().into());
    };
    let member = relatives::relative(&mut *conn, perm, id, cutoff)
        .await?
        .filter(|m| m.status == "current")
        .ok_or_else(unknown_relative)?;
    let ancestor = member.ancestor_id.ok_or_else(unknown_relative)?;
    Ok((member, ancestor))
}

fn claim_item(call: &Call<'_>, claim: &claims::Claim, me: Option<Uuid>) -> ToolResult<Value> {
    let secret = &call.rt.settings.secret_key;
    let mut item = json!({
        "id": v2::record_handle(secret, call.principal, "family_claim", claim.id),
        "version": v2::record_version(secret, call.principal, "family_claim", claim.id),
        "assertion": claim.assertion,
        "document": claim.document_id.map(|d| evidence_handle(secret, call.principal, d)),
        "by_you": me.is_some() && claim.added_by == me,
        "added_at": claim.added_at,
    });
    if call.mode == "full" {
        if let Some(name) = &claim.filename {
            item["filename"] = untrusted(Some(name), "person_note")?;
        }
        if let Some(note) = &claim.note {
            item["note"] = untrusted(Some(note), "person_note")?;
        }
    }
    Ok(item)
}

/// `evidence`: each fact of the relative with where its value comes from, whether files disagree on
/// it, and the claims on it. `revisions`: its change sets, newest first.
pub(super) async fn view(call: &mut Call<'_>, view: &str) -> ToolResult<Answer> {
    let perm = call.perm()?.own_only();
    if !perm.has("read:records") {
        return Err(v2::scope_missing().into());
    }
    let Some(handle) = call.arg_str("id").map(str::to_owned) else {
        return Err(bad_field(
            "id",
            "this view needs a relative",
            "Pass the id of a shared relative from view members.",
        )
        .into());
    };
    // A read at a past time needs the history version of that time, which only a captured history
    // (a current read, or its cursor) carries: say so rather than answer with today's facts.
    if call.args.get("as_of").is_some_and(|v| !v.is_null()) {
        return Err(bad_field(
            "as_of",
            "the evidence and revisions views read the relative as it stands now",
            "Leave as_of out; the revisions view lists every earlier change with its time.",
        )
        .into());
    }
    let secret = call.rt.settings.secret_key.clone();
    let cutoff = call
        .family_history
        .map_or_else(|| call.as_of.at_utc().into(), family::Cutoff::History);
    let (member, ancestor) = shared_relative(&mut *call.conn, call.principal, &secret, &perm, &handle, cutoff).await?;
    let version = call.family_history.map(|h| h.version);
    let me = call.principal.user_id;
    let mut backing = HashMap::new();
    if view == "revisions" {
        let entries = claims::history(&mut *call.conn, ancestor, None, version, MAX_REVISIONS).await?;
        let mut items = Vec::with_capacity(entries.len());
        for e in entries {
            let id = v2::record_handle(&secret, call.principal, "family_change_set", e.change_set);
            let mut item = json!({
                "id": id,
                "at": e.at,
                "by_you": me.is_some() && e.actor == me,
                "reviewed": e.reviewed,
                "changes": e.ops.iter().map(|o| json!({"field": o.field, "op": o.op})).collect::<Vec<_>>(),
            });
            if call.mode == "full"
                && let Some(reason) = &e.reason
            {
                item["reason"] = untrusted(Some(reason), "person_note")?;
            }
            backing.insert(id, member.id);
            items.push(((Reverse(e.seq), e.change_set), item));
        }
        return page(call, view, items, Withheld::default(), &backing);
    }

    let sensitive = perm.may_read_sensitive("read:records");
    let at = call.family_history.map_or(shared::At::Current, shared::History::at);
    let resolved = claims::facts_of(&mut *call.conn, &member, at)
        .await?
        .ok_or_else(unknown_relative)?;
    let mut claims_of = claims::list(&mut *call.conn, &[ancestor], sensitive, version)
        .await?
        .remove(&ancestor)
        .unwrap_or_default();
    let mut units: Vec<Unit> = [
        Unit::DisplayName,
        Unit::SexAtBirth,
        Unit::Born,
        Unit::BornPlace,
        Unit::Death,
        Unit::DeathPlace,
        Unit::Notes,
    ]
    .into_iter()
    .chain(resolved.condition_order.iter().cloned())
    .collect();
    for c in &resolved.conflicts {
        if !units.contains(&c.unit) && c.unit != Unit::Sensitivity {
            units.push(c.unit.clone());
        }
    }
    let mut fields: Vec<(String, Vec<claims::Claim>, Value)> = Vec::new();
    for unit in &units {
        let key = unit.to_string();
        let shown = resolved.facts.contains_key(unit);
        let conflict = resolved.conflict(unit);
        let withheld = resolved.withheld.iter().any(|w| &w.unit == unit);
        let mine: Vec<claims::Claim> = claims_of.iter().filter(|c| c.unit == key).cloned().collect();
        claims_of.retain(|c| c.unit != key);
        if !shown && conflict.is_none() && !withheld && mine.is_empty() {
            continue;
        }
        let (from, files) = match resolved.provenance.get(unit) {
            Some(Provenance::Authored { .. }) => ("person", 0),
            Some(Provenance::Sources(ids)) => ("files", ids.len()),
            None => ("none", 0),
        };
        let facts = json!({
            "from": from,
            "files": files,
            "disagreeing_values": conflict.map_or(0, |c| c.values.len()),
            "withheld": withheld,
        });
        fields.push((key, mine, facts));
    }
    // a claim on a field the relative no longer shows: one item per field, however many claims
    for (unit, list) in claims::group_by_unit(claims_of) {
        let facts = json!({"from": "none", "files": 0, "disagreeing_values": 0, "withheld": false});
        fields.push((unit, list, facts));
    }
    let mut items = Vec::with_capacity(fields.len());
    for (index, (field, field_claims, mut item)) in fields.into_iter().enumerate() {
        let mut list = Vec::with_capacity(field_claims.len());
        for c in &field_claims {
            list.push(claim_item(call, c, me)?);
        }
        item["id"] = json!(format!("{handle}#{field}"));
        item["field"] = json!(field);
        item["standing"] = json!(standing(
            &field_claims,
            item["disagreeing_values"].as_u64().unwrap_or(0)
        ));
        item["claims"] = json!(list);
        backing.insert(format!("{handle}#{field}"), member.id);
        items.push((index, item));
    }
    page(call, view, items, Withheld::default(), &backing)
}

/// How a field stands, worst first: `disputed`, `conflict` (files disagree), `documented`,
/// `reported`, or `null` when nobody said.
fn standing(claims: &[claims::Claim], disagreeing: u64) -> Option<&'static str> {
    let has = |a: &str| claims.iter().any(|c| c.assertion == a);
    if has("disputed") {
        Some("disputed")
    } else if disagreeing > 1 {
        Some("conflict")
    } else if has("documented") {
        Some("documented")
    } else if has("reported") {
        Some("reported")
    } else {
        None
    }
}

// ---- reviewed claims ----

pub static CLAIM_DOMAIN: ChangeDomain = ChangeDomain {
    kind: "family_claim",
    available: |perm| perm.has("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: claim_fields_schema,
    authorize: |conn, ctx, draft| {
        Box::pin(async move {
            prepare_claim(conn, ctx, draft).await?;
            Ok(())
        })
    },
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let claim = prepare_claim(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                payload: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: claim.sensitive,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: claim.before,
                    next_fields: claim.next,
                    // the reviewer must be able to open the file the claim names
                    required_documents: claim.document.into_iter().collect(),
                },
                document: None,
                sources: Vec::new(),
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_claim(conn, ctx, change).await }),
};

fn claim_fields_schema() -> Value {
    json!({
        "type": "object",
        "required": ["relative", "field", "assertion"],
        "properties": {
            "relative": {
                "type": "string", "minLength": 1, "maxLength": 128,
                "description": "The id of a household ancestor record (an ancestor_record relative) from get_family_history view members.",
            },
            "field": {
                "type": "string", "minLength": 1, "maxLength": 200,
                "description": "A field the relative shows, as get_family_history view evidence names it: display_name, sex_at_birth, born, born_place, death, death_place, notes, or condition:<slot>.",
            },
            "assertion": {
                "enum": claims::ASSERTIONS,
                "description": "reported: someone said so; documented: one of the relative's files shows it (needs document); disputed: someone or something says otherwise.",
            },
            "document": {
                "type": "string", "minLength": 1, "maxLength": 128,
                "description": "For documented: a file id from the relative's documents (get_family_history view members).",
            },
            "note": {"type": "string", "minLength": 1, "maxLength": claims::MAX_NOTE},
        },
        "additionalProperties": false,
    })
}

struct ClaimChange {
    ancestor: Uuid,
    /// For an add: the claim to write. For a retract: the open claim to withdraw.
    add: Option<ClaimIn>,
    withdraw: Option<Uuid>,
    /// The file the claim names, if any.
    document: Option<Uuid>,
    /// The relative is sensitive, or the file is.
    sensitive: bool,
    before: Map<String, Value>,
    next: Option<Map<String, Value>>,
}

/// The proposer's own grant, with `write`; the same rule the household page uses.
fn own_write(ctx: &ChangeContext<'_>) -> ToolResult<Permission> {
    let perm = ctx.permission.own_only();
    if !perm.has("read:records") || !perm.can("write") {
        return Err(v2::scope_missing().into());
    }
    Ok(perm)
}

async fn may_edit(conn: &mut PgConnection, ctx: &ChangeContext<'_>, ancestor: Uuid) -> ToolResult<()> {
    let user = ctx.principal.user_id.ok_or_else(unknown_relative)?;
    if !ancestors::can_edit(&mut *conn, ancestor, user).await? {
        return Err(ToolError::fix(
            "unknown",
            "This shared relative is unavailable for changes.",
            "Only the people who may edit a shared relative can propose claims on it; its creator decides who.",
        )
        .into());
    }
    Ok(())
}

async fn prepare_claim(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<ClaimChange> {
    let perm = own_write(ctx)?;
    let secret = &ctx.runtime.settings.secret_key;
    let sensitive = perm.may_read_sensitive("read:records");
    match draft.op {
        ChangeOp::Add => {
            let fields = draft.fields.as_ref().ok_or_else(v2::bad_input)?;
            let text = |key: &str| fields.get(key).and_then(Value::as_str);
            let relative = text("relative").ok_or_else(|| {
                bad_field(
                    "relative",
                    "missing",
                    "Pass the id of a shared relative from view members.",
                )
            })?;
            let (member, ancestor) =
                shared_relative(&mut *conn, ctx.principal, secret, &perm, relative, family::Cutoff::Now).await?;
            may_edit(&mut *conn, ctx, ancestor).await?;
            let document = match text("document") {
                None => None,
                Some(raw) => {
                    let docs = ancestors::documents(&mut *conn, ancestor, sensitive, None).await?;
                    let found = docs
                        .iter()
                        .find(|d| evidence_handle(secret, ctx.principal, d.id) == raw)
                        .map(|d| d.id);
                    Some(found.ok_or_else(|| {
                        bad_field(
                            "document",
                            "not one of this relative's files",
                            "Use a document id listed on the relative in get_family_history view members.",
                        )
                    })?)
                }
            };
            let field = text("field").unwrap_or_default();
            let assertion = text("assertion").unwrap_or_default();
            let claim = ClaimIn::parse(field, assertion, document, text("note")).map_err(|e| {
                let msg = e.to_string();
                let (name, problem) = msg.split_once(": ").unwrap_or(("field", msg.as_str()));
                let accepts = match name {
                    "assertion" => "Use one of reported, documented, disputed.",
                    "document" => "A documented claim needs document; the others may omit it.",
                    "note" => "Keep note under 500 characters.",
                    _ => "Use a field get_family_history view evidence lists for this relative.",
                };
                bad_field(name, problem, accepts)
            })?;
            let now = claims::facts_of(&mut *conn, &member, shared::At::Current)
                .await?
                .ok_or_else(unknown_relative)?;
            if !claims::claimable(&now.facts).any(|u| *u == claim.unit) && now.conflict(&claim.unit).is_none() {
                return Err(bad_field(
                    "field",
                    "this relative shows no such fact",
                    "Use a field get_family_history view evidence lists for this relative.",
                )
                .into());
            }
            let mut next = Map::new();
            next.insert("field".into(), json!(field));
            next.insert("assertion".into(), json!(assertion));
            if let Some(note) = text("note") {
                next.insert("note".into(), json!(note));
            }
            let file_sensitive = match document {
                Some(doc) => claims::document_sensitive(&mut *conn, ancestor, doc).await?,
                None => false,
            };
            Ok(ClaimChange {
                ancestor,
                add: Some(claim),
                withdraw: None,
                document,
                sensitive: member.is_sensitive() || file_sensitive,
                before: Map::new(),
                next: Some(next),
            })
        }
        ChangeOp::Retract => {
            let target = draft.target.as_ref().ok_or_else(v2::bad_input)?;
            // the open claims of the shared relatives this profile shows
            let links: Vec<(Uuid, Uuid)> = sqlx::query_as(
                "select id, ancestor_id from family_member
                 where profile_id = $1 and status = 'current' and ancestor_id is not null",
            )
            .bind(perm.profile.id)
            .fetch_all(&mut *conn)
            .await?;
            let ids: Vec<Uuid> = links.iter().map(|(_, a)| *a).collect();
            let open = claims::list(&mut *conn, &ids, sensitive, None).await?;
            let found = open.iter().find_map(|(ancestor, list)| {
                list.iter()
                    .find(|c| v2::record_handle(secret, ctx.principal, "family_claim", c.id) == target.id)
                    .map(|c| (*ancestor, c.clone()))
            });
            let (ancestor, claim) = found.ok_or_else(unknown_claim)?;
            if v2::record_version(secret, ctx.principal, "family_claim", claim.id) != target.version {
                return Err(v2::stale_version().into());
            }
            let member = links.iter().find(|(_, a)| *a == ancestor).map(|(m, _)| *m);
            let member = match member {
                Some(m) => relatives::relative(&mut *conn, &perm, m, family::Cutoff::Now).await?,
                None => None,
            }
            .ok_or_else(unknown_claim)?;
            may_edit(&mut *conn, ctx, ancestor).await?;
            let before = Map::from_iter([
                ("field".into(), json!(claim.unit)),
                ("assertion".into(), json!(claim.assertion)),
            ]);
            let file_sensitive = match claim.document_id {
                Some(doc) => claims::document_sensitive(&mut *conn, ancestor, doc).await?,
                None => false,
            };
            Ok(ClaimChange {
                ancestor,
                add: None,
                withdraw: Some(claim.id),
                document: claim.document_id,
                sensitive: member.is_sensitive() || file_sensitive,
                before,
                next: None,
            })
        }
        ChangeOp::Correct => Err(bad_field(
            "op",
            "a claim cannot be corrected",
            "Retract the claim and add a new one.",
        )
        .into()),
    }
}

async fn apply_claim(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    let profile_id = ctx.proposer.permission.profile.id;
    // the history head before the profile, as every shared write takes them
    shared::lock_history_of_profile(&mut *conn, profile_id).await?;
    access::lock_profile_for_update(&mut *conn, profile_id).await?;
    let candidate = prepare_claim(&mut *conn, &ctx.proposer, &change.draft).await?;
    ancestors::lock(&mut *conn, &[candidate.ancestor]).await?;
    // a reviewer who cannot read the relative's sensitive facts cannot approve a claim on it
    if candidate.sensitive && !ctx.reviewer_permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing().into());
    }
    if !ctx.reviewer_permission.own_only().has("read:records") {
        return Err(v2::scope_missing().into());
    }
    let actor = ctx.proposer.principal.user_id;
    let sensitive = ctx.proposer.permission.may_read_sensitive("read:records");
    let not_found = |e: ownhealth_core::Error| match e {
        ownhealth_core::Error::NotFound(_) => super::Fail::from(unknown_claim()),
        other => super::Fail::from(other),
    };
    let id = match (&candidate.add, candidate.withdraw) {
        (Some(claim), _) => claims::add(
            &mut *conn,
            candidate.ancestor,
            claim,
            actor,
            Some(ctx.proposal_id),
            sensitive,
        )
        .await
        .map_err(not_found)?,
        (None, Some(claim)) => {
            claims::withdraw(&mut *conn, candidate.ancestor, claim, actor, sensitive)
                .await
                .map_err(not_found)?;
            claim
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: Vec::new(),
    })
}
