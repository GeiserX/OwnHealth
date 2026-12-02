//! Reviewed MCP changes. Domain providers validate and apply on the caller's transaction.

use futures::future::BoxFuture;
use ownhealth_core::access::{Permission, Principal};
use ownhealth_core::review::{ChangeDraft, McpChange};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Call, ToolResult};

pub struct ChangeContext<'a> {
    pub principal: &'a Principal,
    pub permission: &'a Permission,
    pub runtime: &'a ownhealth_core::Runtime,
}

pub struct ReviewContext<'a> {
    pub proposer: ChangeContext<'a>,
    pub reviewer: &'a Principal,
    pub reviewer_permission: &'a Permission,
    pub proposal_id: Uuid,
}

pub type AuthorizeChange =
    for<'a> fn(&'a mut PgConnection, &'a ChangeContext<'a>, &'a ChangeDraft) -> BoxFuture<'a, ToolResult<()>>;
pub type PrepareChange =
    for<'a> fn(&'a mut PgConnection, &'a ChangeContext<'a>, ChangeDraft) -> BoxFuture<'a, ToolResult<PreparedChange>>;

pub struct PreparedChange {
    pub change: McpChange,
    pub sources: Vec<String>,
}

/// Internal authorization metadata removed from the serialized review item.
pub const RECORD_SOURCE_ACCESS_FIELD: &str = "record_source_access";

#[derive(Serialize, Deserialize)]
struct RecordSourceAccess {
    sources: Vec<String>,
    readable_at_submission: Vec<String>,
}

impl RecordSourceAccess {
    fn from_payload(payload: &Value) -> ownhealth_core::Result<Option<Self>> {
        payload
            .get(RECORD_SOURCE_ACCESS_FIELD)
            .map(|value| serde_json::from_value(value.clone()).map_err(ownhealth_core::Error::from))
            .transpose()
    }
}

pub struct AppliedChange {
    pub ids: Vec<Uuid>,
    pub src_ids: Vec<String>,
}

pub type ApplyChange =
    for<'a> fn(&'a mut PgConnection, &'a ReviewContext<'a>, &'a McpChange) -> BoxFuture<'a, ToolResult<AppliedChange>>;

pub struct ChangeDomain {
    pub kind: &'static str,
    pub available: fn(&Permission) -> bool,
    pub action: fn(&ChangeDraft) -> &'static str,
    pub fields_schema: fn() -> Value,
    /// Recheck mutable scope and sensitivity here even on a receipt replay.
    pub authorize: AuthorizeChange,
    /// Validate a new submission and return its typed payload for the reviewer.
    pub prepare: PrepareChange,
    /// Lock and compare the target version before calling the domain writer.
    pub apply: ApplyChange,
}

use std::collections::BTreeMap;
use std::sync::{LazyLock, RwLock};

use serde_json::{Map, json};

static DOMAINS: LazyLock<RwLock<BTreeMap<&'static str, &'static ChangeDomain>>> = LazyLock::new(|| {
    RwLock::new(BTreeMap::from([
        ("appointment", &super::care_plans::APPOINTMENT),
        ("family_edge", &super::family_records::EDGE_DOMAIN),
        ("family_member", &super::family_records::MEMBER_DOMAIN),
        ("procedure", &PROCEDURE),
        ("supplement_plan", &super::care_plans::SUPPLEMENT_PLAN),
    ]))
});

pub fn register_domain(domain: &'static ChangeDomain) {
    if let Ok(mut domains) = DOMAINS.write() {
        domains.insert(domain.kind, domain);
    }
}

fn domain(kind: &str) -> Option<&'static ChangeDomain> {
    DOMAINS.read().ok()?.get(kind).copied()
}

pub fn available_on(perm: &Permission) -> bool {
    perm.has_ordinary_grant
        && perm.own_scopes.contains("write:propose")
        && DOMAINS
            .read()
            .is_ok_and(|domains| domains.values().any(|domain| (domain.available)(perm)))
}

fn input_schema() -> Value {
    let specs: Vec<_> = DOMAINS
        .read()
        .map_or_else(|_| Vec::new(), |domains| domains.values().copied().collect());
    let kinds: Vec<_> = specs.iter().map(|domain| domain.kind).collect();
    let mut branches: Vec<_> = specs
        .iter()
        .map(|domain| {
            json!({
                "if": {"properties": {"record_kind": {"const": domain.kind}}},
                "then": {"properties": {"fields": (domain.fields_schema)()}}
            })
        })
        .collect();
    branches.extend([
        json!({
            "if": {"properties": {"op": {"const": "add"}}},
            "then": {"required": ["fields"], "not": {"required": ["target"]}}
        }),
        json!({
            "if": {"properties": {"op": {"const": "correct"}}},
            "then": {"required": ["target", "fields", "reason"]}
        }),
        json!({
            "if": {"properties": {"op": {"const": "retract"}}},
            "then": {"required": ["target", "reason"], "not": {"required": ["fields"]}}
        }),
    ]);
    json!({
        "type": "object",
        "required": ["profile", "request_id", "record_kind", "op"],
        "properties": {
            "profile": super::super::v2_contract::id_schema(),
            "request_id": {"type": "string", "format": "uuid"},
            "record_kind": {"enum": kinds},
            "op": {"enum": ["add", "correct", "retract"]},
            "target": {
                "type": "object",
                "required": ["id", "version"],
                "properties": {
                    "id": super::super::v2_contract::id_schema(),
                    "version": super::super::v2_contract::version_schema(),
                },
                "additionalProperties": false,
            },
            "reason": {
                "type": "string",
                "minLength": 1,
                "maxLength": 500,
                // Match Rust's str::trim, including whitespace outside ASCII.
                "pattern": r"[^\u0009-\u000d\u0020\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]",
            },
            "fields": {"type": "object", "minProperties": 1},
            "based_on": {
                "type": "array",
                "items": super::super::v2_contract::src_schema(),
                "maxItems": 20,
                "uniqueItems": true,
            },
        },
        "allOf": branches,
        "additionalProperties": false,
    })
}

pub static SPEC: super::ToolSpec = super::ToolSpec {
    name: "propose_change",
    title: "Propose a record change",
    description: "Queue a new record, correction, or retraction for a person to review in OwnHealth.",
    input_schema,
    any_scope: &[
        "read:summary",
        "read:records",
        "read:labs",
        "read:vitals",
        "read:wearables",
        "read:genome",
    ],
    all_scopes: &["write:propose"],
    profile_bound: true,
    read_only: false,
};

fn changed_grant(error: ownhealth_core::Error) -> super::Fail {
    match error {
        ownhealth_core::Error::AccessDenied { .. } | ownhealth_core::Error::NotFound(_) => {
            crate::v2_contract::scope_missing().into()
        }
        other => other.into(),
    }
}

fn unknown() -> crate::envelope::ToolError {
    crate::envelope::ToolError::fix(
        "unknown",
        "This record or source is unavailable.",
        "Use a record or source this token can read.",
    )
}

fn contains_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(contains_nul),
        Value::Object(fields) => fields
            .iter()
            .any(|(key, value)| key.contains('\0') || contains_nul(value)),
        _ => false,
    }
}

pub async fn propose_change(call: &mut Call<'_>) -> ToolResult<super::Answer> {
    use ownhealth_core::access::{live_mcp_principal, lock_own_permission};
    use ownhealth_core::audit::write_audit;
    use ownhealth_core::mcp_receipts::{Receipt, ReceiptKey, lock_token};
    use ownhealth_core::review::{MCP_CHANGE_KIND, ReviewItemIn, create_item};
    use sha2::{Digest, Sha256};

    use crate::v2_contract as v2;
    let request_id = call
        .arg_str("request_id")
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(v2::bad_input)?;
    let profile_id = call.profile_id()?;
    let mut args = call.args.clone();
    args.shift_remove("request_id");
    args.shift_remove("profile");
    let args = Value::Object(args);
    if contains_nul(&args) {
        return Err(v2::bad_input().into());
    }
    let mut draft: ChangeDraft = serde_json::from_value(args).map_err(|_| v2::bad_input())?;
    if !draft.validate_shape() {
        return Err(v2::bad_input().into());
    }
    if let Some(reason) = &mut draft.reason {
        *reason = reason.trim().to_string();
    }
    draft.based_on.sort_unstable();
    let domain = domain(&draft.record_kind).ok_or_else(v2::bad_input)?;
    let token_id = call.principal.token_id.ok_or_else(v2::scope_missing)?;
    let lock = lock_token(&mut *call.conn, token_id).await?;
    let principal = live_mcp_principal(&mut *call.conn, token_id)
        .await?
        .ok_or_else(v2::scope_missing)?;
    let permission = lock_own_permission(&mut *call.conn, &principal, profile_id)
        .await
        .map_err(changed_grant)?;
    if !permission.has("write:propose") {
        return Err(v2::scope_missing().into());
    }
    let context = ChangeContext {
        principal: &principal,
        permission: &permission,
        runtime: call.rt,
    };
    (domain.authorize)(&mut *call.conn, &context, &draft).await?;
    authorize_sources(&mut *call.conn, &context, &draft.based_on).await?;

    let normalized = v2::canonical(serde_json::to_value(&draft).map_err(ownhealth_core::Error::from)?);
    let fingerprint: [u8; 32] =
        Sha256::digest(serde_json::to_vec(&normalized).map_err(ownhealth_core::Error::from)?).into();
    let key = ReceiptKey {
        tool: SPEC.name,
        profile_id,
        request_id,
        fingerprint: &fingerprint,
    };
    match lock.receipt(&mut *call.conn, &key).await? {
        Receipt::Replay(data) => return answer(data, false),
        Receipt::Conflict => return Err(v2::idempotency_conflict().into()),
        Receipt::New => {}
    }

    let day = crate::limits::today(&mut *call.conn).await?;
    let usage = crate::limits::usage(&mut *call.conn, token_id, day).await?;
    if usage.proposals >= call.limits.proposals_per_day {
        return Err(crate::envelope::ToolError::fix(
            "propose_cap",
            "This token has reached its daily proposal limit.",
            "Try again tomorrow.",
        )
        .into());
    }
    let PreparedChange { change, mut sources } = (domain.prepare)(&mut *call.conn, &context, draft).await?;
    let based_on = change.draft.based_on.clone();
    let mut payload = serde_json::to_value(&change).map_err(ownhealth_core::Error::from)?;
    if care_plan_link_recheck(&change) && !permission.may_read_sensitive(&change.category) {
        payload["allow_hidden_link_review"] = json!(true);
    }
    if !sources.is_empty() {
        sources.sort_unstable();
        sources.dedup();
        let hidden = crate::gate::hidden_record_sources(&mut *call.conn, &permission, &sources).await?;
        let readable_at_submission = sources.iter().filter(|id| !hidden.contains_key(*id)).cloned().collect();
        payload[RECORD_SOURCE_ACCESS_FIELD] = serde_json::to_value(RecordSourceAccess {
            sources,
            readable_at_submission,
        })
        .map_err(ownhealth_core::Error::from)?;
    }
    let proposal_id = create_item(
        &mut *call.conn,
        &ReviewItemIn {
            kind: MCP_CHANGE_KIND.into(),
            household_id: Some(permission.profile.household_id),
            profile_id: Some(profile_id),
            proposed_by_token: Some(token_id),
            context_src_ids: (!based_on.is_empty()).then_some(based_on.clone()),
            payload,
            ..ReviewItemIn::default()
        },
    )
    .await?;
    let base = call.rt.settings.base_url.trim_end_matches('/');
    let data = json!({
        "status": "queued_for_review",
        "record_kind": change.draft.record_kind,
        "op": change.draft.op,
        "checks": change.checks,
        "proposal_id": proposal_id,
        "review_url": format!("{base}/import-review?item={proposal_id}"),
    });
    lock.record(&mut *call.conn, &key, &data).await?;
    let mut audit = ownhealth_core::audit::AuditEvent::new("token", "mcp", "mcp_change_submit");
    audit.actor_id = principal.user_id;
    audit.token_id = Some(token_id);
    audit.profile_id = Some(profile_id);
    audit.resource_type = Some("proposal".into());
    audit.resource_ids = Some(vec![proposal_id.to_string()]);
    audit.src_ids = (!based_on.is_empty()).then_some(based_on);
    audit.args_summary = Some(format!(
        "record_kind={} op={}",
        domain.kind,
        data["op"].as_str().unwrap_or_default()
    ));
    write_audit(&mut *call.conn, &audit).await?;
    answer(data, true)
}

fn answer(data: Value, queued: bool) -> ToolResult<super::Answer> {
    let Value::Object(map) = data else {
        return Err(ownhealth_core::Error::Invalid("Invalid stored change receipt".into()).into());
    };
    let id = map.get("proposal_id").and_then(Value::as_str).map(str::to_owned);
    let mut answer = super::Answer::new(map);
    answer.prune = false;
    answer.counters.proposals = i64::from(queued);
    answer.audit_resources = id.map(|id| ("proposal", vec![id]));
    Ok(answer)
}

async fn authorize_sources(conn: &mut PgConnection, ctx: &ChangeContext<'_>, ids: &[String]) -> ToolResult<()> {
    if ids.iter().any(|id| {
        super::source::is_profile_source(id)
            && crate::v2_contract::profile_source(
                &ctx.runtime.settings.secret_key,
                ctx.principal,
                ctx.permission.profile.id,
            ) != *id
    }) || !review_sources_visible(conn, ctx.permission, ids).await?
    {
        return Err(unknown().into());
    }
    Ok(())
}

pub async fn review_sources_visible(
    conn: &mut PgConnection,
    perm: &Permission,
    ids: &[String],
) -> ownhealth_core::Result<bool> {
    if ids.is_empty() {
        return Ok(true);
    }
    let majority = ownhealth_core::access::majority(&mut *conn, perm.profile.household_id).await?;
    let gate = crate::gate::genome_gate(perm, ownhealth_core::access::today(), majority);
    if !crate::gate::hidden_reasons(&mut *conn, perm, gate, ids)
        .await?
        .is_empty()
    {
        return Ok(false);
    }
    for id in ids {
        if super::source::is_profile_source(id) {
            if !perm.has("read:summary") {
                return Ok(false);
            }
            continue;
        }
        let Some(source) = ownhealth_core::provenance::resolve_src(&mut *conn, id).await? else {
            return Ok(false);
        };
        if source.profile_id != Some(perm.profile.id) {
            return Ok(false);
        }
        let doc = source
            .document
            .as_ref()
            .and_then(|doc| doc.get("id"))
            .and_then(Value::as_str);
        if let Some(doc_id) = doc.and_then(|id| Uuid::parse_str(id).ok())
            && !ownhealth_core::documents::file_opens(&mut *conn, perm, doc_id).await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) async fn review_record_sources_visible(
    conn: &mut PgConnection,
    perm: &Permission,
    payload: &Value,
) -> ownhealth_core::Result<bool> {
    let Some(access) = RecordSourceAccess::from_payload(payload)? else {
        return Ok(true);
    };
    Ok(crate::gate::hidden_record_sources(conn, perm, &access.sources)
        .await?
        .is_empty())
}

static PROCEDURE: ChangeDomain = ChangeDomain {
    kind: "procedure",
    available: |perm| perm.has("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: procedure_schema,
    authorize: |conn, ctx, draft| Box::pin(async move { procedure_permission(conn, ctx, draft).await }),
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_procedure(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                change: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: candidate.sensitive,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: candidate.before,
                },
                sources: candidate.sources,
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_procedure(conn, ctx, change).await }),
};

const PROCEDURE_FIELDS: &[&str] = &[
    "text",
    "code_system",
    "code",
    "performed",
    "effective_at",
    "sensitivity",
];

fn procedure_schema() -> Value {
    let optional_text = json!({"type": ["string", "null"], "minLength": 1, "maxLength": 500});
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "text": {"type": "string", "minLength": 1, "maxLength": 500},
            "code_system": optional_text,
            "code": optional_text,
            "performed": {"type": ["string", "null"], "format": "date"},
            "effective_at": {"type": ["string", "null"], "format": "date-time"},
            "sensitivity": {
                "type": "array",
                "uniqueItems": true,
                "items": {"enum": ["mental_health", "reproductive", "sexual_health"]},
            },
        }
    })
}

pub(super) fn record_source(row: &Map<String, Value>) -> Option<String> {
    row.get("src_id").and_then(Value::as_str).map(str::to_owned)
}

pub(super) async fn target_is_visible(
    conn: &mut PgConnection,
    perm: &Permission,
    row: &Map<String, Value>,
) -> ToolResult<bool> {
    let Some(src) = record_source(row) else {
        return Ok(false);
    };
    let recorded_at = row
        .get("recorded_at")
        .and_then(Value::as_str)
        .and_then(crate::v2_contract::instant);
    let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *conn).await?;
    Ok(row["status"] != "provisional"
        && recorded_at.is_some_and(|at| at <= now)
        && crate::gate::hidden_record_sources(conn, perm, &[src]).await?.is_empty())
}

pub(super) async fn sources_require_sensitive_review(
    conn: &mut PgConnection,
    perm: &Permission,
    sources: &[String],
) -> ToolResult<bool> {
    // Classify against the same non-sensitive scopes for every proposer. Reviewers still
    // need live access to every source, including its category and document permissions.
    let mut baseline = perm.clone();
    baseline.scopes = ownhealth_core::access::scope_set(crate::gate::READ_SCOPES);
    Ok(!crate::gate::hidden_record_sources(conn, &baseline, sources)
        .await?
        .is_empty())
}

async fn procedure_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<Option<(Uuid, Map<String, Value>)>> {
    let Some(target) = &draft.target else { return Ok(None) };
    let profile_id = ctx.permission.profile.id;
    let id = if ctx.principal.identity_mode == "full" {
        Uuid::parse_str(&target.id).ok()
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar("select id from procedure where profile_id = $1")
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
        ids.into_iter().find(|id| {
            crate::v2_contract::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, "procedure", *id)
                == target.id
        })
    }
    .ok_or_else(unknown)?;
    let row = ownhealth_core::records::get_record(conn, "procedure", id)
        .await?
        .filter(|r| r["profile_id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) == Some(profile_id))
        .filter(|r| !sensitive(r.get("sensitivity")) || ctx.permission.may_read_sensitive("read:records"))
        .ok_or_else(unknown)?;
    if !target_is_visible(conn, ctx.permission, &row).await? {
        return Err(unknown().into());
    }
    Ok(Some((id, row)))
}

fn sensitive(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|labels| !labels.is_empty())
}

async fn procedure_permission(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<()> {
    if !ctx.permission.has("read:records") || !ctx.permission.can("write") {
        return Err(crate::v2_contract::scope_missing().into());
    }
    let new_labels = draft.fields.as_ref().and_then(|fields| fields.get("sensitivity"));
    if sensitive(new_labels) && !ctx.permission.may_read_sensitive("read:records") {
        return Err(crate::v2_contract::scope_missing().into());
    }
    procedure_target(conn, ctx, draft).await?;
    Ok(())
}

struct ProcedureChange {
    target: Option<Uuid>,
    record: Option<ownhealth_core::records::RecordIn>,
    before: Map<String, Value>,
    sensitive: bool,
    sources: Vec<String>,
}

async fn prepare_procedure(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<ProcedureChange> {
    use crate::v2_contract as v2;
    use ownhealth_core::records::RecordIn;
    let old = procedure_target(&mut *conn, ctx, draft).await?;
    let mut before = Map::new();
    if let Some((id, row)) = &old
        && let Some(target) = &draft.target
    {
        if row["status"] != "current"
            || target.version != v2::record_version(&ctx.runtime.settings.secret_key, ctx.principal, "procedure", *id)
        {
            return Err(v2::stale_version().into());
        }
        for name in PROCEDURE_FIELDS {
            if let Some(value) = row.get(*name) {
                before.insert((*name).into(), value.clone());
            }
        }
    }
    let was_sensitive = sensitive(before.get("sensitivity"));
    let mut model = before.clone();
    if let Some(patch) = &draft.fields {
        for (key, value) in patch {
            if !PROCEDURE_FIELDS.contains(&key.as_str()) {
                return Err(v2::bad_input().into());
            }
            if let Some(text) = value.as_str() {
                let valid = match key.as_str() {
                    "performed" => v2::date(text).is_some(),
                    "effective_at" => v2::instant(text).is_some(),
                    _ => !text.trim().is_empty() && text.chars().count() <= 500,
                };
                if !valid {
                    return Err(v2::bad_input().into());
                }
            }
            model.insert(key.clone(), value.clone());
        }
        before.retain(|key, _| patch.contains_key(key) || matches!(key.as_str(), "text" | "performed"));
    }
    let sources: Vec<_> = old
        .as_ref()
        .and_then(|(_, row)| record_source(row))
        .into_iter()
        .collect();
    let is_sensitive = was_sensitive
        || sensitive(model.get("sensitivity"))
        || sources_require_sensitive_review(conn, ctx.permission, &sources).await?;
    let record = if draft.op == ownhealth_core::review::ChangeOp::Retract {
        None
    } else {
        model.insert("profile_id".into(), json!(ctx.permission.profile.id));
        Some(RecordIn::from_json("procedure", Value::Object(model)).map_err(|_| v2::bad_input())?)
    };
    Ok(ProcedureChange {
        target: old.map(|(id, _)| id),
        record,
        before,
        sensitive: is_sensitive,
        sources,
    })
}

async fn apply_procedure(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
    use ownhealth_core::records::{RecordOptions, add_record, retract_record, supersede_record};

    if let Some((id, _)) = procedure_target(&mut *conn, &ctx.proposer, &change.draft).await? {
        // Recheck after taking the same row lock as the UI correction writer.
        sqlx::query("select id from procedure where id = $1 for update")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    let candidate = prepare_procedure(&mut *conn, &ctx.proposer, &change.draft).await?;
    if (candidate.sensitive && !ctx.reviewer_permission.may_read_sensitive("read:records"))
        || !crate::gate::hidden_record_sources(conn, ctx.reviewer_permission, &candidate.sources)
            .await?
            .is_empty()
    {
        return Err(crate::v2_contract::scope_missing().into());
    }
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(ctx.proposer.permission.profile.id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    };
    let (id, src) = match (candidate.target, candidate.record) {
        (None, Some(record)) => {
            let result = add_record(conn, &record, &SrcRef::New(source), RecordOptions::new("person")).await?;
            (result.id, result.src_id)
        }
        (Some(id), Some(record)) => {
            let result = supersede_record(conn, id, &record, &SrcRef::New(source), "person", reason).await?;
            (result.id, result.src_id)
        }
        (Some(id), None) => {
            retract_record(&mut *conn, "procedure", id, reason).await?;
            (id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(crate::v2_contract::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}

fn care_plan_link_recheck(change: &McpChange) -> bool {
    matches!(change.draft.record_kind.as_str(), "appointment" | "supplement_plan") && change.sensitive && !change.manage
}

pub async fn accept_queued(
    conn: &mut PgConnection,
    runtime: &ownhealth_core::Runtime,
    reviewer: &Principal,
    item_id: Uuid,
    edits: Option<&Value>,
) -> ToolResult<Vec<Uuid>> {
    use ownhealth_core::access::{lock_own_permission, review_mcp_principal};
    use ownhealth_core::review::{lock_mcp_change, mark_mcp_change_accepted, shows_mcp_change};

    use crate::v2_contract as v2;
    if edits.is_some_and(|edits| edits.as_object().is_none_or(|map| !map.is_empty())) {
        return Err(v2::bad_input().into());
    }
    let item = lock_mcp_change(&mut *conn, item_id).await?;
    let profile_id = item.profile_id.ok_or_else(unknown)?;
    let user_id = reviewer.user_id.ok_or_else(v2::scope_missing)?;
    let permission = lock_own_permission(&mut *conn, reviewer, profile_id)
        .await
        .map_err(changed_grant)?;
    let change: McpChange = serde_json::from_value(item.payload.clone()).map_err(ownhealth_core::Error::from)?;
    let domain = domain(&change.draft.record_kind).ok_or_else(v2::bad_input)?;
    if !permission.can("review")
        || !permission.can((domain.action)(&change.draft))
        || !shows_mcp_change(&item, &permission)
        || !review_record_sources_visible(&mut *conn, &permission, &item.payload).await?
    {
        return Err(v2::scope_missing().into());
    }
    let event = |action| {
        let mut e = ownhealth_core::audit::AuditEvent::new("user", "ui", action);
        e.actor_id = Some(user_id);
        e.token_id = item.proposed_by_token;
        e.profile_id = Some(profile_id);
        e.resource_type = Some("proposal".into());
        e.resource_ids = Some(vec![item_id.to_string()]);
        e.src_ids = item.context_src_ids.clone();
        e
    };
    if item.status == "accepted" {
        ownhealth_core::audit::write_audit(conn, &event("mcp_change_accept_replay")).await?;
        return Ok(item.result_ids.unwrap_or_default());
    }
    if item.status != "open" {
        return Err(ownhealth_core::Error::Review("This proposal is no longer open.".into()).into());
    }
    let token_id = item.proposed_by_token.ok_or_else(v2::scope_missing)?;
    let proposer = review_mcp_principal(&mut *conn, token_id)
        .await?
        .ok_or_else(v2::scope_missing)?;
    let proposer_permission = lock_own_permission(&mut *conn, &proposer, profile_id)
        .await
        .map_err(changed_grant)?;
    // The domain rechecks the target and any supplied link. A previously hidden link can
    // require sensitive review even when the proposer had no sensitive access to lose.
    let recheck_care_plan = care_plan_link_recheck(&change)
        && item.payload["allow_hidden_link_review"].as_bool() == Some(true)
        && proposer_permission.has(&change.category);
    if !proposer_permission.has("write:propose")
        || (!recheck_care_plan && !shows_mcp_change(&item, &proposer_permission))
    {
        return Err(v2::scope_missing().into());
    }
    let proposer_context = ChangeContext {
        principal: &proposer,
        permission: &proposer_permission,
        runtime,
    };
    let reviewer_context = ChangeContext {
        principal: &proposer,
        permission: &permission,
        runtime,
    };
    (domain.authorize)(&mut *conn, &proposer_context, &change.draft).await?;
    authorize_sources(&mut *conn, &proposer_context, &change.draft.based_on).await?;
    authorize_sources(&mut *conn, &reviewer_context, &change.draft.based_on).await?;
    // A proposer may edit a row with an inherited link they could never read. If they could
    // read a source when they submitted the change, they must still be able to read it now.
    if let Some(access) = RecordSourceAccess::from_payload(&item.payload)?
        && !crate::gate::hidden_record_sources(&mut *conn, &proposer_permission, &access.readable_at_submission)
            .await?
            .is_empty()
    {
        return Err(v2::scope_missing().into());
    }
    let review_context = ReviewContext {
        proposer: proposer_context,
        reviewer,
        reviewer_permission: &permission,
        proposal_id: item_id,
    };
    let result = (domain.apply)(&mut *conn, &review_context, &change).await?;
    mark_mcp_change_accepted(&mut *conn, &item, user_id, &result.ids).await?;
    ownhealth_core::audit::write_audit(&mut *conn, &event("mcp_change_accept")).await?;
    let mut applied = event("mcp_change_apply");
    applied.resource_type = Some("record".into());
    applied.resource_ids = Some(result.ids.iter().map(Uuid::to_string).collect());
    let sources = applied.src_ids.get_or_insert_with(Vec::new);
    sources.extend(result.src_ids);
    sources.sort_unstable();
    sources.dedup();
    ownhealth_core::audit::write_audit(conn, &applied).await?;
    Ok(result.ids)
}

pub fn data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["status", "record_kind", "op", "checks", "proposal_id", "review_url"],
        "properties": {
            "status": {"const": "queued_for_review"},
            "record_kind": {"type": "string"},
            "op": {"enum": ["add", "correct", "retract"]},
            "checks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["code", "severity"],
                    "properties": {"code": {"type": "string"}, "severity": {"type": "string"}},
                },
            },
            "proposal_id": crate::v2_contract::id_schema(),
            "review_url": {"type": "string"},
        },
        "additionalProperties": false,
    })
}
