//! Reviewed MCP changes. Domain providers validate and apply on the caller's transaction.

use std::collections::BTreeSet;

use futures::future::BoxFuture;
use ownhealth_core::access::{Permission, Principal};
use ownhealth_core::review::{ChangeCheck, ChangeDraft, ChangeOp, McpChange, ReviewItem};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Call, ToolResult};

#[path = "wearables_change.rs"]
mod wearables;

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
    pub(super) locked_documents: &'a BTreeSet<Uuid>,
    /// The documents the proposal named when it was made (a medication label's document).
    pub(super) submitted_documents: &'a [Uuid],
}

pub type AuthorizeChange =
    for<'a> fn(&'a mut PgConnection, &'a ChangeContext<'a>, &'a ChangeDraft) -> BoxFuture<'a, ToolResult<()>>;
pub type PrepareChange =
    for<'a> fn(&'a mut PgConnection, &'a ChangeContext<'a>, ChangeDraft) -> BoxFuture<'a, ToolResult<PreparedChange>>;

pub struct PreparedChange {
    pub payload: McpChange,
    pub document: Option<Uuid>,
    pub sources: Vec<String>,
    /// The checks the proposer is shown when they are not the stored `payload.checks`: an
    /// observation judged with facts the proposer may not read (issue 432).
    pub shown_checks: Option<Vec<ChangeCheck>>,
}

/// Whether a pregnancy recorded now covers `date`, so that a range for pregnancy leaves a result of
/// that day unjudged. Never for a male profile, whose results every reader is shown as judged.
pub(super) async fn pregnancy_covers(
    conn: &mut PgConnection,
    permission: &Permission,
    date: chrono::NaiveDate,
) -> ownhealth_core::Result<bool> {
    Ok(
        ownhealth_normalize::known_sex(permission.profile.sex_at_birth.as_deref()) != Some("male")
            && ownhealth_normalize::pregnant_on(conn, permission.profile.id, date).await?,
    )
}

/// The date a proposed correction of a result is stored on: the one it asks for, else the corrected
/// result's own. None when the proposal keeps neither (it moves the result to a category of another
/// scope, so it does not quote the previous fields).
pub(super) fn change_date(
    fields: Option<&Map<String, Value>>,
    previous: Option<&Map<String, Value>>,
) -> Option<chrono::NaiveDate> {
    use crate::v2_contract as v2;

    let timing = [fields, previous].into_iter().flatten().find_map(|f| f.get("timing"))?;
    match timing["effective_at"].as_str() {
        Some(at) => v2::instant(at).map(|at| at.date_naive()),
        None => timing["date"].as_str().and_then(v2::date),
    }
}

/// Settle the checks of a proposal's `payload` for this reviewer. A proposal whose result a range for
/// pregnancy could judge holds two lists: `checks`, for a date a pregnancy covers, and
/// `unassessed_checks`, for any other. The first is shown only to a reviewer with `read:sensitive`
/// while a pregnancy recorded now covers the date (issue 522); the field itself never shows
/// (issue 432). A proposal that does not say its date keeps the checks it was made with.
pub async fn settle_checks(
    conn: &mut PgConnection,
    permission: Option<&Permission>,
    payload: &mut Map<String, Value>,
) -> ownhealth_core::Result<()> {
    let Some(unassessed) = payload.shift_remove("unassessed_checks") else {
        return Ok(());
    };
    let category = payload.get("category").and_then(Value::as_str).unwrap_or_default();
    let applies = match permission.filter(|p| p.may_read_sensitive(category)) {
        Some(permission) => {
            let fields = payload.get("draft").and_then(|draft| draft["fields"].as_object());
            let previous = payload.get("previous_fields").and_then(Value::as_object);
            match change_date(fields, previous) {
                Some(date) => pregnancy_covers(conn, permission, date).await?,
                None => true,
            }
        }
        None => false,
    };
    if !applies {
        payload.insert("checks".into(), unassessed);
    }
    Ok(())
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
    let mut domains: BTreeMap<&'static str, &'static ChangeDomain> = super::records::DOMAINS
        .iter()
        .map(|domain| (domain.kind, *domain))
        .collect();
    domains.insert("appointment", &super::care_plans::APPOINTMENT);
    domains.insert("care_directive", &super::notes::CARE_DIRECTIVE);
    domains.insert("cycle_entry", &super::cycle::ENTRY_DOMAIN);
    domains.insert("cycle_interval", &super::cycle::INTERVAL_DOMAIN);
    domains.insert("family_edge", &super::family_records::EDGE_DOMAIN);
    domains.insert("family_member", &super::family_records::MEMBER_DOMAIN);
    domains.insert("note", &super::notes::NOTE);
    domains.insert("supplement_plan", &super::care_plans::SUPPLEMENT_PLAN);
    domains.insert(ownhealth_core::derived_wearables::DAY_KIND, &wearables::DAY);
    for domain in super::health_log::DOMAINS {
        domains.insert(domain.kind, *domain);
    }
    RwLock::new(domains)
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
    let health_log = super::health_log::add_required();
    let required = super::care_plans::ADD_REQUIRED
        .iter()
        .chain(&super::cycle::ADD_REQUIRED)
        .chain(super::records::ADD_REQUIRED.iter())
        .chain(&super::notes::ADD_REQUIRED)
        .map(|(kind, required)| (*kind, required.to_vec()))
        .chain(health_log);
    branches.extend(required.map(|(kind, required)| {
        let mut fields = json!({"required": required});
        if kind == super::cycle::ENTRY {
            fields["anyOf"] = super::cycle::entry_add_any_of();
        }
        json!({
            "if": {"properties": {"record_kind": {"const": kind}, "op": {"const": "add"}}},
            "then": {"properties": {"fields": fields}}
        })
    }));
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
    description: "Propose, for a person to review, a new record (op add), a correction (op correct) or a \
retraction (op retract) of a condition, medication, allergy, immunization, procedure, visit, observation, \
appointment, supplement plan or family history entry. A correction or retraction names the target's id \
and version from list_records (or, for an observation, from search_observations; for a family_member, \
from get_family_history view members; for a family_edge, from get_family_history view pedigree). fields follow the \
record_kind's schema; closed codes list their accepted values. Send a new request_id per change; a \
repeat with the same request_id returns the first answer. Nothing is saved until a person confirms it \
in the review queue; proposal_id is the review item's id and review_url opens it. Observations read off \
a document page and notes go through propose. A genome finding status cannot be proposed.",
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

pub(super) fn changed_grant(error: ownhealth_core::Error) -> super::Fail {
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
    use ownhealth_core::access::{live_mcp_principal, lock_own_permission, lock_profile_for_share};
    use ownhealth_core::audit::write_audit;
    use ownhealth_core::mcp_receipts::{Receipt, ReceiptKey, lock_token};
    use ownhealth_core::review::{MCP_CHANGE_KIND, ReviewItemIn, create_item};
    use sha2::{Digest, Sha256};

    use crate::v2_contract as v2;
    let request_id = v2::uuid_arg(&call.args, "request_id")?;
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
    // one LOINC form in the receipt, the review card and the record: `8480-6`
    if draft.record_kind == "observation"
        && let Some(fields) = draft.fields.as_mut()
        && let Some(given) = fields.get("loinc").and_then(Value::as_str)
    {
        let code = v2::loinc(given).ok_or_else(|| v2::bad_input_at("fields.loinc", "is not a LOINC code", None))?;
        fields.insert("loinc".into(), Value::String(code));
    }
    draft.based_on.sort_unstable();
    let domain = domain(&draft.record_kind).ok_or_else(v2::bad_input)?;
    let token_id = call.principal.token_id.ok_or_else(v2::scope_missing)?;
    let lock = lock_token(&mut *call.conn, token_id).await?;
    // the profile before the token and the account, as a closure of the login takes them
    lock_profile_for_share(&mut *call.conn, profile_id).await?;
    let principal = live_mcp_principal(&mut *call.conn, token_id)
        .await?
        .ok_or_else(v2::scope_missing)?;
    let permission = lock_own_permission(&mut *call.conn, &principal, profile_id)
        .await
        .map_err(changed_grant)?;
    if !permission.has("write:propose") {
        return Err(v2::scope_missing_on(&permission, &["write:propose"]).into());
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
        Receipt::Replay(mut data) => {
            if draft.record_kind == ownhealth_core::family::TABLE {
                authorize_family_receipt(&mut *call.conn, &context, &data).await?;
            }
            if draft.record_kind == "observation" {
                data["checks"] = receipt_checks(&mut *call.conn, &context, &data).await?;
            }
            return answer(data, false);
        }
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
    let PreparedChange {
        payload: change,
        document,
        mut sources,
        shown_checks,
    } = (domain.prepare)(&mut *call.conn, &context, draft).await?;
    let based_on = change.draft.based_on.clone();
    let mut payload = serde_json::to_value(&change).map_err(ownhealth_core::Error::from)?;
    if hidden_link_recheck(&change) && !permission.may_read_sensitive(&change.category) {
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
            context_documents: document.map(|id| vec![id]),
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
        "checks": shown_checks.as_ref().unwrap_or(&change.checks),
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

async fn authorize_family_receipt(conn: &mut PgConnection, ctx: &ChangeContext<'_>, receipt: &Value) -> ToolResult<()> {
    let proposal = receipt["proposal_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(unknown)?;
    let item = ownhealth_core::review::get_item(&mut *conn, proposal)
        .await?
        .filter(|item| {
            item.proposed_by_token == ctx.principal.token_id
                && ownhealth_core::review::shows_mcp_change(item, ctx.permission)
        })
        .ok_or_else(unknown)?;
    let change: McpChange = serde_json::from_value(item.payload.clone()).map_err(ownhealth_core::Error::from)?;
    if !review_documents_open(conn, ctx.permission, &item, &change, true).await? {
        return Err(unknown().into());
    }
    Ok(())
}

/// The checks a repeated proposal of a result is answered with: those its review card would show this
/// caller now, not those of the first answer, which may tell of a pregnancy the caller may no longer
/// read (issue 548). None for a proposal that is gone, since nothing tells which of them it may read.
async fn receipt_checks(conn: &mut PgConnection, ctx: &ChangeContext<'_>, receipt: &Value) -> ToolResult<Value> {
    let item = match receipt["proposal_id"].as_str().and_then(|id| Uuid::parse_str(id).ok()) {
        Some(id) => ownhealth_core::review::get_item(&mut *conn, id).await?,
        None => None,
    };
    let Some(Value::Object(mut payload)) = item
        .filter(|item| item.proposed_by_token == ctx.principal.token_id)
        .map(|item| item.payload)
    else {
        return Ok(json!([]));
    };
    settle_checks(conn, Some(ctx.permission), &mut payload).await?;
    Ok(payload.shift_remove("checks").unwrap_or_else(|| json!([])))
}

fn answer(data: Value, queued: bool) -> ToolResult<super::Answer> {
    let Value::Object(map) = data else {
        return Err(ownhealth_core::Error::Invalid("Invalid stored change receipt".into()).into());
    };
    let id = map.get("proposal_id").and_then(Value::as_str).map(str::to_owned);
    let mut answer = super::Answer::new(map);
    // the same words propose answers with: a change waits for a person in the review queue
    answer.limitations = vec![json!(super::propose::LIMITATION)];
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
    let citations: Vec<_> = ids
        .iter()
        .filter(|id| !super::source::is_profile_source(id))
        .cloned()
        .collect();
    if !crate::gate::hidden_v2_record_sources(&mut *conn, perm, gate, &citations)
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
    // A pending add has no parent row yet. Its pinned course can acquire a
    // sensitive successor while it waits for review.
    if !perm.may_read_sensitive("read:records")
        && let Some(spec) = payload
            .pointer("/draft/record_kind")
            .and_then(Value::as_str)
            .and_then(ownhealth_core::health_log::kind)
    {
        for (_, target) in spec.links() {
            let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select id from {} where profile_id = $1 and src_id = any($2)",
                target.table
            )))
            .bind(perm.profile.id)
            .bind(&access.sources)
            .fetch_all(&mut *conn)
            .await?;
            if ownhealth_core::health_log::visible_links(conn, target, perm.profile.id, &ids, false)
                .await?
                .len()
                != ids.len()
            {
                return Ok(false);
            }
        }
    }
    let mut sources = access.sources;
    if let Some((table, col)) = match payload.pointer("/draft/record_kind").and_then(Value::as_str) {
        Some(super::cycle::ENTRY) => Some((super::cycle::ENTRY, "entry_id")),
        Some(super::cycle::INTERVAL) => Some((super::cycle::INTERVAL, "interval_id")),
        _ => None,
    } {
        let live: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select l.src_id from cycle_source_link l \
             join {table} t on t.id = l.{col} \
             where t.profile_id = $1 and l.profile_id = $1 and t.src_id = any($2) and {}",
            ownhealth_core::cycle_history::live_link_sql("l")
        )))
        .bind(perm.profile.id)
        .bind(&sources)
        .fetch_all(&mut *conn)
        .await?;
        sources.extend(live);
        sources.sort_unstable();
        sources.dedup();
    }
    Ok(crate::gate::hidden_record_sources(conn, perm, &sources)
        .await?
        .is_empty())
}

/// Filter accepted cycle `result_ids` through the shared cycle read rule in
/// `ownhealth_core::cycle_history::CycleRecordSources`: resolve each entry or interval id to its
/// primary `src_id` and live `cycle_source_link` rows, and omit any id whose sources the caller
/// may not read.
pub async fn visible_cycle_result_ids(
    conn: &mut PgConnection,
    perm: &Permission,
    record_kind: &str,
    ids: &[Uuid],
) -> ownhealth_core::Result<Vec<Uuid>> {
    let is_entry = match record_kind {
        super::cycle::ENTRY => true,
        super::cycle::INTERVAL => false,
        _ => return Ok(ids.to_vec()),
    };
    if ids.is_empty() || !ownhealth_core::cycle_reach::reads(perm) {
        return Ok(Vec::new());
    }
    let (entry_ids, interval_ids): (&[Uuid], &[Uuid]) = if is_entry { (ids, &[]) } else { (&[], ids) };
    let loaded =
        ownhealth_core::cycle_history::CycleRecordSources::load(&mut *conn, perm.profile.id, entry_ids, interval_ids)
            .await?;
    let hidden = crate::gate::hidden_record_sources(conn, perm, &loaded.all_sources).await?;
    Ok(ids
        .iter()
        .copied()
        .filter(|&id| {
            if is_entry {
                loaded.is_entry_visible(id, &hidden)
            } else {
                loaded.is_interval_visible(id, &hidden)
            }
        })
        .collect())
}

pub(super) fn record_source(row: &Map<String, Value>) -> Option<String> {
    row.get("src_id").and_then(Value::as_str).map(str::to_owned)
}

pub(super) async fn record_is_available(conn: &mut PgConnection, row: &Map<String, Value>) -> ToolResult<bool> {
    let recorded_at = row
        .get("recorded_at")
        .and_then(Value::as_str)
        .and_then(crate::v2_contract::instant);
    let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *conn).await?;
    Ok(row["status"] != "provisional" && recorded_at.is_some_and(|at| at <= now))
}

pub(super) async fn target_is_visible(
    conn: &mut PgConnection,
    perm: &Permission,
    row: &Map<String, Value>,
) -> ToolResult<bool> {
    let Some(src) = record_source(row) else {
        return Ok(false);
    };
    Ok(record_is_available(conn, row).await?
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

/// A change made sensitive by a link or citation its proposer cannot see: a care plan's linked
/// record, a health-log entry's linked record, or a note's kept citations and appointment. Its
/// proposer keeps the right to have it applied.
fn hidden_link_recheck(change: &McpChange) -> bool {
    (matches!(
        change.draft.record_kind.as_str(),
        "appointment" | "supplement_plan" | "note"
    ) || ownhealth_core::health_log::kind(&change.draft.record_kind).is_some())
        && change.sensitive
        && !change.manage
}

async fn required_document_opens(
    conn: &mut PgConnection,
    perm: &Permission,
    document: Uuid,
) -> ownhealth_core::Result<bool> {
    Ok(ownhealth_core::documents::file_opens(&mut *conn, perm, document).await?
        || ownhealth_core::family::ancestors::evidence_opens(conn, perm, document).await?)
}

pub(crate) async fn review_documents_open(
    conn: &mut PgConnection,
    permission: &Permission,
    item: &ReviewItem,
    change: &McpChange,
    allow_detach_receipt: bool,
) -> ownhealth_core::Result<bool> {
    let receipt_member = match (
        allow_detach_receipt,
        item.status.as_str(),
        change.draft.record_kind.as_str(),
        change.draft.op,
        item.result_ids.as_deref(),
    ) {
        (true, "accepted", ownhealth_core::family::TABLE, ChangeOp::Correct, Some([member])) => Some(*member),
        _ => None,
    };
    // Family proposals store authorized attachments first and authorized detachments last.
    let detach_count = change
        .draft
        .fields
        .as_ref()
        .and_then(|fields| fields.get("detach_document_ids"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let detach = change
        .required_documents
        .len()
        .checked_sub(detach_count)
        .map(|start| &change.required_documents[start..]);
    for &doc in &change.required_documents {
        if change.draft.record_kind == ownhealth_core::derived_wearables::DAY_KIND {
            let active: bool = sqlx::query_scalar(
                "select exists(select 1 from document where id = $1 and profile_id = $2 and status = 'active')",
            )
            .bind(doc)
            .bind(permission.profile.id)
            .fetch_one(&mut *conn)
            .await?;
            if !active {
                return Ok(false);
            }
        }
        if required_document_opens(&mut *conn, permission, doc).await? {
            continue;
        }
        if let Some(member) = receipt_member
            && detach.is_some_and(|ids| ids.contains(&doc))
            && ownhealth_core::family::ancestors::detached_evidence_for_receipt(&mut *conn, permission, member, doc)
                .await?
        {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

pub async fn accept_queued(
    conn: &mut PgConnection,
    runtime: &ownhealth_core::Runtime,
    reviewer: &Principal,
    item_id: Uuid,
    edits: Option<&Value>,
) -> ToolResult<Vec<Uuid>> {
    use ownhealth_core::access::{lock_own_permission, review_mcp_principal};
    use ownhealth_core::review::{mark_mcp_change_accepted, shows_mcp_change};
    use ownhealth_core::review_locks::{
        lock_mcp_change_after_dependencies, lock_mcp_change_documents, lock_mcp_change_profile,
    };

    use crate::v2_contract as v2;
    if edits.is_some_and(|edits| edits.as_object().is_none_or(|map| !map.is_empty())) {
        return Err(v2::bad_input().into());
    }
    // A change may write shared family history, whose head every shared writer locks first, before
    // the profile and proposal locks below.
    let hint: Option<Option<Uuid>> =
        sqlx::query_scalar("select profile_id from review_item where id = $1 and kind = $2")
            .bind(item_id)
            .bind(ownhealth_core::review::MCP_CHANGE_KIND)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(Some(profile_id)) = hint {
        ownhealth_core::family::shared::lock_history_of_profile(&mut *conn, profile_id).await?;
    }
    let item = lock_mcp_change_profile(conn, item_id)
        .await?
        .ok_or_else(|| ownhealth_core::Error::NotFound("No such proposal.".into()))?;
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
    if !review_documents_open(&mut *conn, &permission, &item, &change, true).await? {
        return Err(unknown().into());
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
        lock_mcp_change_after_dependencies(conn, &item).await?;
        ownhealth_core::audit::write_audit(conn, &event("mcp_change_accept_replay")).await?;
        let ids = item.result_ids.unwrap_or_default();
        return Ok(visible_cycle_result_ids(conn, &permission, &change.draft.record_kind, &ids).await?);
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
    let recheck_hidden_link = hidden_link_recheck(&change)
        && item.payload["allow_hidden_link_review"].as_bool() == Some(true)
        && proposer_permission.has(&change.category);
    if !proposer_permission.has("write:propose")
        || (!recheck_hidden_link && !shows_mcp_change(&item, &proposer_permission))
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
    // A cycle writer takes the profile's period lock in the lock order: after the profile, before the
    // documents and the proposal row (`cycle_history::lock_profile_periods`).
    if matches!(domain.kind, super::cycle::INTERVAL | super::cycle::ENTRY) {
        ownhealth_core::cycle_history::lock_profile_periods(&mut *conn, profile_id).await?;
    }
    let locked_documents = super::records::label_documents_for_approval(conn, &proposer_context, &change.draft).await?;
    lock_mcp_change_documents(conn, profile_id, &locked_documents).await?;
    let item = lock_mcp_change_after_dependencies(conn, &item).await?;
    // Re-verify cited `based_on` sources under the held locks so a concurrent import or document
    // change cannot make a cited source hidden between the pre-lock check and apply.
    authorize_sources(&mut *conn, &proposer_context, &change.draft.based_on).await?;
    authorize_sources(&mut *conn, &reviewer_context, &change.draft.based_on).await?;
    let review_context = ReviewContext {
        proposer: proposer_context,
        reviewer,
        reviewer_permission: &permission,
        proposal_id: item_id,
        locked_documents: &locked_documents,
        submitted_documents: item.context_documents.as_deref().unwrap_or_default(),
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
