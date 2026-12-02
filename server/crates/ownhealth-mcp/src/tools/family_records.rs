//! Family history read tool (`get_family_history`) and reviewed write providers
//! (`family_member`, `family_edge`) for MCP v2 (docs/design/mcp-v2.md, lane D).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use ownhealth_core::access::{self, Permission};
use ownhealth_core::family::{self, EdgeIn, FamilyCondition, FamilyEdge, LinkChange, Member, MemberIn};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::review::{ChangeDraft, ChangeOp, McpChange};
use ownhealth_core::text::untrusted;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::change::{AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext};
use super::{Answer, Call, Keyset, ToolResult, ToolSpec, source};
use crate::envelope::ToolError;
use crate::gate::{self, Withheld};
use crate::v2_contract as v2;

pub static SPEC: ToolSpec = ToolSpec {
    name: "get_family_history",
    title: "Family history",
    description: "Read a profile's family history: relatives, parent-link pedigree edges, or derived \
clinical family patterns. Sensitive branches and edges touching them are visible only with read:sensitive.",
    input_schema,
    any_scope: &["read:records"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

fn input_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.extend([
        ("profile".into(), v2::id_schema()),
        (
            "view".into(),
            json!({"enum": ["members", "pedigree", "patterns"], "default": "members"}),
        ),
        ("id".into(), v2::id_schema()),
        (
            "depth".into(),
            json!({"type": "integer", "minimum": 1, "maximum": 8, "default": 4}),
        ),
    ]);
    json!({
        "type": "object",
        "required": ["profile"],
        "properties": properties,
        "additionalProperties": false,
    })
}

pub fn data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["view", "items"],
        "properties": {
            "view": {"enum": ["members", "pedigree", "patterns"]},
            "items": {
                "type": "array",
                "items": {"type": "object"},
            },
        },
        "additionalProperties": false,
    })
}

pub fn register() {
    super::change::register_domain(&MEMBER_DOMAIN);
    super::change::register_domain(&EDGE_DOMAIN);
}

fn unknown_relative() -> ToolError {
    ToolError::fix(
        "unknown",
        "This relative is unavailable.",
        "Use a relative ID from get_family_history.",
    )
}

fn unknown_record() -> ToolError {
    ToolError::fix(
        "unknown",
        "This record or source is unavailable.",
        "Use a record or source this token can read.",
    )
}

#[derive(sqlx::FromRow)]
struct VisibleMemberRow {
    #[sqlx(flatten)]
    member: Member,
    src_kind: String,
}

async fn load_member_candidates(
    conn: &mut PgConnection,
    profile_id: Uuid,
    cutoff: DateTime<Utc>,
    include_sensitive: bool,
) -> ownhealth_core::Result<Vec<VisibleMemberRow>> {
    sqlx::query_as::<_, VisibleMemberRow>(
        "select m.id, m.profile_id, m.relationship, m.display_name, m.sex_at_birth, m.born_year, \
         m.deceased, m.death_age, m.conditions, m.sensitivity, m.src_id, m.status, m.status_reason, \
         m.supersedes, m.recorded_at, l.linked_profile_id, s.kind as src_kind \
         from family_member m \
         join src s on s.id = m.src_id \
         left join family_member_link l on l.family_member_id = m.id \
         where m.profile_id = $1 and m.recorded_at <= $2 \
           and (m.status = 'current' or (m.status in ('superseded', 'retracted') and m.superseded_at > $2)) \
           and ($3 or cardinality(m.sensitivity) = 0) \
         order by m.recorded_at, m.id",
    )
    .bind(profile_id)
    .bind(cutoff)
    .bind(include_sensitive)
    .fetch_all(conn)
    .await
    .map_err(Into::into)
}

async fn load_edge_candidates(
    conn: &mut PgConnection,
    profile_id: Uuid,
    cutoff: DateTime<Utc>,
    visible_member_ids: &BTreeSet<Uuid>,
) -> ownhealth_core::Result<Vec<FamilyEdge>> {
    let rows: Vec<FamilyEdge> = sqlx::query_as(
        "select id, profile_id, from_member_id, to_member_id, relationship, src_id, status, \
         status_reason, supersedes, accepted_by, recorded_at \
         from family_edge \
         where profile_id = $1 and recorded_at <= $2 \
           and (status = 'current' or (status in ('superseded', 'retracted') and superseded_at > $2)) \
         order by recorded_at, id",
    )
    .bind(profile_id)
    .bind(cutoff)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|e| {
            visible_member_ids.contains(&e.from_member_id)
                && e.to_member_id.is_none_or(|t| visible_member_ids.contains(&t))
        })
        .collect())
}

async fn readable_linked_handles(
    conn: &mut PgConnection,
    principal: &access::Principal,
    secret: &str,
    household_id: Uuid,
) -> ownhealth_core::Result<HashMap<Uuid, String>> {
    let profiles = access::accessible_profiles(conn, principal).await?;
    let mut map = HashMap::new();
    for perm in profiles {
        if perm.profile.household_id == household_id
            && perm.has_ordinary_grant
            && perm.own_scopes.contains("read:records")
        {
            let handle = v2::profile_handle(secret, principal, &perm);
            map.insert(perm.profile.id, handle);
        }
    }
    Ok(map)
}

fn member_view(
    row: &VisibleMemberRow,
    handle: &str,
    version: String,
    mode: &str,
    linked_handles: &HashMap<Uuid, String>,
) -> ToolResult<Value> {
    let m = &row.member;
    let origin = source::origin_for_kind(Some(&row.src_kind));
    let linked_handle = m.linked_profile_id.and_then(|id| linked_handles.get(&id));
    let masked = m.linked_profile_id.is_some() && linked_handle.is_none();

    let mut fields = Map::new();
    fields.insert("relationship".into(), json!(m.relationship));
    if let Some(sex) = &m.sex_at_birth {
        fields.insert("sex_at_birth".into(), json!(sex));
    }
    fields.insert("deceased".into(), json!(m.deceased));
    if !m.sensitivity.is_empty() {
        fields.insert("sensitivity".into(), json!(m.sensitivity));
    }
    if !masked {
        if mode == "full" {
            if let Some(name) = &m.display_name {
                fields.insert("display_name".into(), untrusted(Some(name), origin)?);
            }
            if let Some(born) = m.born_year {
                fields.insert("born_year".into(), json!(born));
            }
        }
        if let Some(age) = m.death_age {
            fields.insert("death_age".into(), json!(age));
        }
        if let Some(lh) = linked_handle {
            fields.insert("linked_profile".into(), json!(lh));
        }
        let mut conds = Vec::with_capacity(m.conditions.0.len());
        for c in &m.conditions.0 {
            let mut item = Map::from_iter([("condition_kind".into(), json!(c.kind))]);
            if let Some(detail) = &c.text {
                item.insert("detail".into(), untrusted(Some(detail), origin)?);
            }
            if let Some(age) = c.onset_age {
                item.insert("onset_age".into(), json!(age));
            }
            if c.onset_approx {
                item.insert("onset_approx".into(), json!(true));
            }
            conds.push(Value::Object(item));
        }
        fields.insert("conditions".into(), Value::Array(conds));
    }

    Ok(json!({
        "id": handle,
        "version": version,
        "fields": fields,
        "src": m.src_id,
    }))
}

fn pick_lang(obj: &Value, lang: &str) -> String {
    obj.get(lang)
        .and_then(Value::as_str)
        .or_else(|| obj.get("en").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

/// Drop gated provenance before any source can influence the shape of the pedigree or patterns.
async fn gate_family_rows<T>(
    call: &mut Call<'_>,
    mut rows: Vec<T>,
    source: impl Fn(&T) -> &str,
) -> ToolResult<(Vec<T>, Withheld)> {
    let perm = call.perm()?.clone();
    let policy = call.gate()?;
    let ids: Vec<String> = rows.iter().map(|row| source(row).to_owned()).collect();
    let hidden = gate::hidden_v2_reasons(&mut *call.conn, &perm, policy, &ids, None).await?;
    let mut withheld = Withheld::default();
    rows.retain(|row| {
        if let Some(why) = hidden.get(source(row)) {
            withheld.record(why);
            false
        } else {
            true
        }
    });
    Ok((rows, withheld))
}

fn page_key(row: &Value) -> Value {
    row["_sort_key"].clone()
}

fn strip_page_keys(mut data: Map<String, Value>) -> Map<String, Value> {
    if let Some(Value::Array(items)) = data.get_mut("items") {
        for item in items.iter_mut().filter_map(Value::as_object_mut) {
            item.shift_remove("_sort_key");
        }
    }
    data
}

fn page<K: Ord + Serialize + DeserializeOwned>(
    call: &Call<'_>,
    view: &str,
    mut items: Vec<(K, Value)>,
    withheld: Withheld,
    backing: &HashMap<String, Uuid>,
) -> ToolResult<Answer> {
    if let Some(cursor) = &call.inner_cursor {
        let after = K::deserialize(cursor).map_err(|_| v2::bad_cursor())?;
        items.retain(|(key, _)| *key > after);
    }
    items.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    let limit = v2::collection_limit(&call.args);
    let more = items.len() > limit;
    items.truncate(limit);
    let items: Vec<Value> = items
        .into_iter()
        .map(|(key, mut row)| {
            row["_sort_key"] = json!(key);
            row
        })
        .collect();
    let audit = items
        .iter()
        .filter_map(|row| {
            let handle = row["id"].as_str()?;
            backing.get(handle).map(|id| (handle.to_owned(), *id))
        })
        .collect();
    let mut answer = Answer::new(Map::from_iter([
        ("view".into(), json!(view)),
        ("items".into(), json!(items)),
    ]));
    answer.pageable = Some("items");
    answer.keyset = Some(Keyset { more, key: page_key });
    answer.finalize = Some(strip_page_keys);
    answer.audit_record_handles = audit;
    answer.withheld = Some(Value::Object(withheld.as_map()));
    answer.prune = false;
    Ok(answer)
}

pub async fn get_family_history(call: &mut Call<'_>) -> ToolResult<Answer> {
    let view = call.arg_str("view").unwrap_or("members").to_string();
    if call.args.contains_key("id") && view != "members" {
        return Err(v2::bad_input().into());
    }
    if call.args.contains_key("depth") && view != "pedigree" {
        return Err(v2::bad_input().into());
    }
    let depth = match call.args.get("depth") {
        Some(v) => {
            let d = v.as_i64().ok_or_else(v2::bad_input)?;
            if !(1..=8).contains(&d) {
                return Err(v2::bad_input().into());
            }
            d as i32
        }
        None => 4,
    };
    let perm = call.perm()?.clone();
    let profile_id = perm.profile.id;
    let include_sensitive = perm.may_read_sensitive("read:records");
    let cutoff = call.as_of.at_utc().unwrap_or_else(Utc::now);
    let secret = call.rt.settings.secret_key.clone();

    let candidates = load_member_candidates(&mut *call.conn, profile_id, cutoff, include_sensitive).await?;
    let (rows, member_withheld) = gate_family_rows(call, candidates, |row| &row.member.src_id).await?;
    let visible_ids: BTreeSet<Uuid> = rows.iter().map(|r| r.member.id).collect();
    let linked_handles =
        readable_linked_handles(&mut *call.conn, call.principal, &secret, perm.profile.household_id).await?;

    let (edges, edge_withheld, placements) = if view == "patterns" {
        (Vec::new(), Withheld::default(), BTreeMap::new())
    } else {
        let candidates = load_edge_candidates(&mut *call.conn, profile_id, cutoff, &visible_ids).await?;
        let (edges, withheld) = gate_family_rows(call, candidates, |edge| &edge.src_id).await?;
        let members: Vec<Member> = rows.iter().map(|r| r.member.clone()).collect();
        let placements = family::derive_placements(&members, &edges, family::catalog()?);
        (edges, withheld, placements)
    };
    let member_depth = |id: Uuid| -> i32 { placements.get(&id).map_or(0, |p| p.generation.abs()) };
    let mut backing = HashMap::new();

    match view.as_str() {
        "members" => {
            let wanted = call.arg_str("id");
            let mut items = Vec::with_capacity(rows.len());
            for row in &rows {
                let id = row.member.id;
                let handle = v2::record_handle(&secret, call.principal, "family_member", id);
                if wanted.is_some_and(|wanted| wanted != handle) {
                    continue;
                }
                let version = v2::record_version(&secret, call.principal, "family_member", id);
                let item = member_view(row, &handle, version, &call.mode, &linked_handles)?;
                backing.insert(handle.clone(), id);
                items.push(((member_depth(id), handle), item));
            }
            if wanted.is_some() && items.is_empty() {
                return Err(unknown_relative().into());
            }
            page(call, &view, items, member_withheld, &backing)
        }
        "pedigree" => {
            let subject_handle = v2::profile_handle(&secret, call.principal, &perm);
            let mut items = Vec::with_capacity(edges.len());
            for edge in &edges {
                let from_d = member_depth(edge.from_member_id).max(1);
                let to_d = edge.to_member_id.map_or(0, member_depth);
                if from_d > depth || to_d > depth {
                    continue;
                }
                let handle = v2::record_handle(&secret, call.principal, "family_edge", edge.id);
                let version = v2::record_version(&secret, call.principal, "family_edge", edge.id);
                let from_handle = v2::record_handle(&secret, call.principal, "family_member", edge.from_member_id);
                let to_handle = match edge.to_member_id {
                    Some(tid) => v2::record_handle(&secret, call.principal, "family_member", tid),
                    None => subject_handle.clone(),
                };
                let item = json!({
                    "id": handle,
                    "version": version,
                    "from_id": from_handle,
                    "to_id": to_handle,
                    "relationship": edge.relationship,
                    "src": edge.src_id,
                });
                backing.insert(handle.clone(), edge.id);
                items.push(((from_d, handle), item));
            }
            page(call, &view, items, edge_withheld, &backing)
        }
        "patterns" => {
            let relatives: Vec<ownhealth_rules::family::Relative> = rows
                .iter()
                .filter(|r| {
                    r.member
                        .linked_profile_id
                        .is_none_or(|lid| linked_handles.contains_key(&lid))
                })
                .map(|r| ownhealth_rules::family::Relative {
                    id: r.member.id,
                    relationship: r.member.relationship.clone(),
                    sex: r.member.sex_at_birth.clone(),
                    conditions: r.member.conditions.0.clone(),
                    src: r.member.src_id.clone(),
                })
                .collect();
            let doc = ownhealth_rules::family::document(&perm.profile.slug, cutoff.date_naive(), &relatives)?;
            let rendered = ownhealth_rules::family::render(&doc)?;
            let lang = call.principal.lang.as_str();

            let mut items = Vec::new();
            let mut not_assessed = Vec::new();
            for it in rendered["items"].as_array().into_iter().flatten() {
                let code = it["rule"].as_str().unwrap_or_default();
                if it["status"] == "not_assessed" {
                    not_assessed.push(json!(code));
                    continue;
                }
                if it["status"] != "present" {
                    continue;
                }
                let mut based_on: Vec<String> = it["src"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                based_on.sort_unstable();
                based_on.dedup();
                let Some(primary_src) = based_on.first().cloned() else {
                    continue;
                };
                let title = pick_lang(&it["title"], lang);
                let item = json!({
                    "code": code,
                    "text": title,
                    "based_on": based_on,
                    "src": primary_src,
                });
                items.push(((code.to_owned(), None), item));
            }
            let member_srcs: HashMap<Uuid, &str> = rows
                .iter()
                .map(|row| (row.member.id, row.member.src_id.as_str()))
                .collect();
            let visible_members: Vec<Uuid> = visible_ids.into_iter().collect();
            for (member_id, hint) in
                ownhealth_rules::family::hints_at(&mut *call.conn, call.principal, &perm, cutoff, &visible_members)
                    .await?
            {
                let Some(src) = member_srcs.get(&member_id) else {
                    continue;
                };
                let rule = hint["rule"].as_str().unwrap_or_default();
                let code = format!("hint:{rule}");
                let finding = hint["gene"].as_str().or_else(|| hint["analyte"].as_str());
                let item = json!({
                    "code": code,
                    "text": pick_lang(&hint["title"], lang),
                    "based_on": [src],
                    "src": src,
                });
                items.push(((code, Some((member_id, finding.map(str::to_owned)))), item));
            }

            let mut answer = page(call, &view, items, member_withheld, &backing)?;
            answer.not_assessed = not_assessed;
            Ok(answer)
        }
        _ => Err(v2::bad_input().into()),
    }
}

// ----------------------------------------------------------------- ChangeDomains ----

pub static MEMBER_DOMAIN: ChangeDomain = ChangeDomain {
    kind: "family_member",
    available: |perm| perm.has("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: member_fields_schema,
    authorize: |conn, ctx, draft| Box::pin(async move { authorize_member(conn, ctx, draft).await }),
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_member(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                payload: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: candidate.sensitive,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: candidate.before,
                },
                document: None,
                sources: Vec::new(),
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_member(conn, ctx, change).await }),
};

pub static EDGE_DOMAIN: ChangeDomain = ChangeDomain {
    kind: "family_edge",
    available: |perm| perm.has("read:records") && perm.may_read_sensitive("read:records") && perm.can("write"),
    action: |_| "write",
    fields_schema: edge_fields_schema,
    authorize: |conn, ctx, draft| Box::pin(async move { authorize_edge(conn, ctx, draft).await }),
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let candidate = prepare_edge(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                payload: McpChange {
                    draft,
                    category: "read:records".into(),
                    sensitive: true,
                    manage: false,
                    checks: Vec::new(),
                    previous_fields: candidate.before,
                },
                document: None,
                sources: Vec::new(),
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_edge(conn, ctx, change).await }),
};

const MEMBER_FIELDS: &[&str] = &[
    "relationship",
    "display_name",
    "sex_at_birth",
    "born_year",
    "deceased",
    "death_age",
    "linked_profile",
    "conditions",
    "sensitivity",
];

fn member_fields_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "relationship": {"type": "string", "minLength": 1, "maxLength": 64},
            "display_name": {"type": ["string", "null"], "minLength": 1, "maxLength": 200},
            "sex_at_birth": {"enum": ["female", "male", "unknown", null]},
            "born_year": {"type": ["integer", "null"], "minimum": 1850, "maximum": 2100},
            "deceased": {"type": "boolean"},
            "death_age": {"type": ["integer", "null"], "minimum": 0, "maximum": 130},
            "linked_profile": {"type": ["string", "null"], "minLength": 1, "maxLength": 128},
            "conditions": {
                "type": "array",
                "maxItems": 40,
                "items": {
                    "type": "object",
                    "required": ["condition_kind"],
                    "additionalProperties": false,
                    "properties": {
                        "condition_kind": {"type": "string", "minLength": 1, "maxLength": 64},
                        "detail": {"type": ["string", "null"], "minLength": 1, "maxLength": 200},
                        "onset_age": {"type": ["integer", "null"], "minimum": 0, "maximum": 130},
                        "onset_approx": {"type": "boolean"},
                    },
                },
            },
            "sensitivity": {
                "type": "array",
                "uniqueItems": true,
                "items": {"enum": ["mental_health", "reproductive", "sexual_health"]},
            },
        }
    })
}

fn edge_fields_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "from_id": v2::id_schema(),
            "to_id": v2::id_schema(),
            "relationship": {"enum": ["parent_of"]},
        }
    })
}

fn has_sensitivity_labels(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|labels| !labels.is_empty())
}

async fn resolve_member_handle(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    handle: &str,
) -> ToolResult<Option<Uuid>> {
    let profile_id = ctx.permission.profile.id;
    if ctx.principal.identity_mode == "full" {
        Ok(Uuid::parse_str(handle).ok())
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar("select id from family_member where profile_id = $1")
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
        Ok(ids.into_iter().find(|id| {
            v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, "family_member", *id) == handle
        }))
    }
}

async fn resolve_member_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<Option<Member>> {
    let Some(target) = &draft.target else {
        return Ok(None);
    };
    let profile_id = ctx.permission.profile.id;
    let id = resolve_member_handle(&mut *conn, ctx, &target.id)
        .await?
        .ok_or_else(unknown_record)?;
    let row = family::get(&mut *conn, id)
        .await?
        .filter(|m| m.profile_id == profile_id)
        .filter(|m| m.sensitivity.is_empty() || ctx.permission.may_read_sensitive("read:records"))
        .ok_or_else(unknown_record)?;
    Ok(Some(row))
}

async fn resolve_linked_profile(
    conn: &mut PgConnection,
    principal: &access::Principal,
    secret: &str,
    household_id: Uuid,
    self_profile_id: Uuid,
    raw: &str,
) -> ToolResult<Uuid> {
    let profiles = access::accessible_profiles(conn, principal).await?;
    for perm in profiles {
        if perm.profile.household_id != household_id
            || perm.profile.id == self_profile_id
            || !perm.has_ordinary_grant
            || !perm.own_scopes.contains("read:records")
        {
            continue;
        }
        let handle = v2::profile_handle(secret, principal, &perm);
        if handle == raw
            || (principal.identity_mode == "full" && (perm.profile.slug == raw || perm.profile.id.to_string() == raw))
        {
            return Ok(perm.profile.id);
        }
    }
    Err(unknown_record().into())
}

/// Retraction can remove edges; claiming a link can reveal an existing hidden relative.
fn member_change_needs_sensitive(draft: &ChangeDraft) -> bool {
    draft.op == ChangeOp::Retract
        || matches!(
            draft.fields.as_ref().and_then(|fields| fields.get("linked_profile")),
            Some(Value::String(_))
        )
}

async fn authorize_member(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<()> {
    if !ctx.permission.has("read:records") || !ctx.permission.can("write") {
        return Err(v2::scope_missing().into());
    }
    let new_labels = draft.fields.as_ref().and_then(|fields| fields.get("sensitivity"));
    if (member_change_needs_sensitive(draft) || has_sensitivity_labels(new_labels))
        && !ctx.permission.may_read_sensitive("read:records")
    {
        return Err(v2::scope_missing().into());
    }
    resolve_member_target(&mut *conn, ctx, draft).await?;
    if let Some(Value::String(raw_link)) = draft.fields.as_ref().and_then(|f| f.get("linked_profile")) {
        resolve_linked_profile(
            &mut *conn,
            ctx.principal,
            &ctx.runtime.settings.secret_key,
            ctx.permission.profile.household_id,
            ctx.permission.profile.id,
            raw_link,
        )
        .await?;
    }
    Ok(())
}

struct MemberChange {
    target: Option<Uuid>,
    member: Option<MemberIn>,
    link: LinkChange,
    linked_profile_id: Option<Uuid>,
    before: Map<String, Value>,
    sensitive: bool,
}

fn parse_conditions(value: &Value) -> ToolResult<Vec<FamilyCondition>> {
    let arr = value.as_array().ok_or_else(v2::bad_input)?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or_else(v2::bad_input)?;
        let kind = obj
            .get("condition_kind")
            .and_then(Value::as_str)
            .ok_or_else(v2::bad_input)?
            .to_string();
        let text = match obj.get("detail") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(v2::bad_input().into()),
        };
        let onset_age = match obj.get("onset_age") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(v2::bad_input)?,
            ),
        };
        let onset_approx = match obj.get("onset_approx") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(v2::bad_input().into()),
        };
        out.push(FamilyCondition {
            kind,
            text,
            code_system: None,
            code: None,
            onset_age,
            onset_approx,
        });
    }
    Ok(out)
}

async fn prepare_member(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<MemberChange> {
    let old = resolve_member_target(&mut *conn, ctx, draft).await?;
    let secret = &ctx.runtime.settings.secret_key;
    let profile_id = ctx.permission.profile.id;
    let household_id = ctx.permission.profile.household_id;

    let mut before = Map::new();
    let mut masked_old = false;
    if let Some(row) = &old
        && let Some(target) = &draft.target
    {
        if row.status != "current"
            || target.version != v2::record_version(secret, ctx.principal, "family_member", row.id)
        {
            return Err(v2::stale_version().into());
        }
        let linked_readable = match row.linked_profile_id {
            Some(lid) => {
                let handles = readable_linked_handles(&mut *conn, ctx.principal, secret, household_id).await?;
                handles.contains_key(&lid)
            }
            None => true,
        };
        masked_old = row.linked_profile_id.is_some() && !linked_readable;
        before.insert("relationship".into(), json!(row.relationship));
        if let Some(sex) = &row.sex_at_birth {
            before.insert("sex_at_birth".into(), json!(sex));
        }
        before.insert("deceased".into(), json!(row.deceased));
        if !row.sensitivity.is_empty() {
            before.insert("sensitivity".into(), json!(row.sensitivity));
        }
        if !masked_old {
            if let Some(name) = &row.display_name {
                before.insert("display_name".into(), json!(name));
            }
            if let Some(born) = row.born_year {
                before.insert("born_year".into(), json!(born));
            }
            if let Some(age) = row.death_age {
                before.insert("death_age".into(), json!(age));
            }
            before.insert("conditions".into(), json!(row.conditions.0));
        }
    }

    let was_sensitive = old.as_ref().is_some_and(|r| !r.sensitivity.is_empty());
    if draft.op == ChangeOp::Retract {
        return Ok(MemberChange {
            target: old.as_ref().map(|r| r.id),
            member: None,
            link: LinkChange::Keep,
            linked_profile_id: None,
            before,
            sensitive: true,
        });
    }

    let patch = draft.fields.as_ref().ok_or_else(v2::bad_input)?;
    for key in patch.keys() {
        if !MEMBER_FIELDS.contains(&key.as_str()) {
            return Err(v2::bad_input().into());
        }
    }
    if masked_old && !matches!(patch.get("linked_profile"), Some(Value::Null)) {
        return Err(v2::bad_input().into());
    }

    let relationship = match patch.get("relationship") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().map(|r| r.relationship.clone()).ok_or_else(v2::bad_input)?,
    };
    let display_name = match patch.get("display_name") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(v2::bad_input().into()),
        None => {
            if masked_old {
                None
            } else {
                old.as_ref().and_then(|r| r.display_name.clone())
            }
        }
    };
    let sex_at_birth = match patch.get("sex_at_birth") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().and_then(|r| r.sex_at_birth.clone()),
    };
    let born_year = match patch.get("born_year") {
        Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(v2::bad_input)?,
        ),
        None => {
            if masked_old {
                None
            } else {
                old.as_ref().and_then(|r| r.born_year)
            }
        }
    };
    let deceased = match patch.get("deceased") {
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().is_some_and(|r| r.deceased),
    };
    let death_age = match patch.get("death_age") {
        Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(v2::bad_input)?,
        ),
        None => {
            if masked_old {
                None
            } else {
                old.as_ref().and_then(|r| r.death_age)
            }
        }
    };
    let conditions = match patch.get("conditions") {
        Some(v) => parse_conditions(v)?,
        None => {
            if masked_old {
                Vec::new()
            } else {
                old.as_ref().map(|r| r.conditions.0.clone()).unwrap_or_default()
            }
        }
    };
    let sensitivity = match patch.get("sensitivity") {
        Some(Value::Array(arr)) => {
            let mut labels = Vec::with_capacity(arr.len());
            for v in arr {
                labels.push(v.as_str().ok_or_else(v2::bad_input)?.to_string());
            }
            labels
        }
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().map(|r| r.sensitivity.clone()).unwrap_or_default(),
    };
    let (link, linked_profile_id) = match patch.get("linked_profile") {
        None => (LinkChange::Keep, old.as_ref().and_then(|r| r.linked_profile_id)),
        Some(Value::Null) => (LinkChange::Remove, None),
        Some(Value::String(raw)) => {
            let lid = resolve_linked_profile(&mut *conn, ctx.principal, secret, household_id, profile_id, raw).await?;
            if family::link_is_taken(&mut *conn, profile_id, lid, old.as_ref().map(|row| row.id)).await? {
                return Err(v2::bad_input().into());
            }
            (LinkChange::To(lid), Some(lid))
        }
        Some(_) => return Err(v2::bad_input().into()),
    };

    let member = MemberIn {
        profile_id,
        relationship,
        display_name,
        sex_at_birth,
        born_year,
        deceased,
        death_age,
        conditions,
        sensitivity: sensitivity.clone(),
        fhir: None,
    }
    .normalized()
    .map_err(|_| v2::bad_input())?;

    let is_sensitive = member_change_needs_sensitive(draft) || was_sensitive || !sensitivity.is_empty();
    before.retain(|k, _| patch.contains_key(k) || matches!(k.as_str(), "relationship" | "display_name"));
    Ok(MemberChange {
        target: old.as_ref().map(|r| r.id),
        member: Some(member),
        link,
        linked_profile_id,
        before,
        sensitive: is_sensitive,
    })
}

async fn apply_member(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    if member_change_needs_sensitive(&change.draft) && !ctx.reviewer_permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing().into());
    }
    let profile_id = ctx.proposer.permission.profile.id;
    sqlx::query("select 1 from profile where id = $1 for no key update")
        .bind(profile_id)
        .execute(&mut *conn)
        .await?;
    if let Some(old) = resolve_member_target(&mut *conn, &ctx.proposer, &change.draft).await? {
        sqlx::query("select id from family_member where id = $1 for update")
            .bind(old.id)
            .execute(&mut *conn)
            .await?;
    }
    // The reviewer must be able to see a newly claimed link before the duplicate-link
    // check runs, or that check would tell masked links apart from free ones.
    if let Some(Value::String(raw)) = change.draft.fields.as_ref().and_then(|f| f.get("linked_profile")) {
        let secret = &ctx.proposer.runtime.settings.secret_key;
        let household_id = ctx.proposer.permission.profile.household_id;
        let lid = resolve_linked_profile(
            &mut *conn,
            ctx.proposer.principal,
            secret,
            household_id,
            profile_id,
            raw,
        )
        .await?;
        let reviewer_links = readable_linked_handles(&mut *conn, ctx.reviewer, secret, household_id).await?;
        if !reviewer_links.contains_key(&lid) {
            return Err(v2::scope_missing().into());
        }
    }
    let candidate = prepare_member(&mut *conn, &ctx.proposer, &change.draft).await?;
    if candidate.sensitive && !ctx.reviewer_permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing().into());
    }
    if let Some(lid) = candidate.linked_profile_id {
        let reviewer_links = readable_linked_handles(
            &mut *conn,
            ctx.reviewer,
            &ctx.proposer.runtime.settings.secret_key,
            ctx.proposer.permission.profile.household_id,
        )
        .await?;
        if !reviewer_links.contains_key(&lid) {
            return Err(v2::scope_missing().into());
        }
    }
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(profile_id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    };
    let (id, src) = match (candidate.target, candidate.member) {
        (None, Some(member)) => {
            let link = match candidate.link {
                LinkChange::To(lid) => Some(lid),
                _ => None,
            };
            let result = family::add(conn, &member, &SrcRef::New(source), "person", None, link)
                .await
                .map_err(|e| match e {
                    ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                    other => super::Fail::from(other),
                })?;
            (result.id, result.src_id)
        }
        (Some(old_id), Some(member)) => {
            let result = family::supersede(
                conn,
                old_id,
                &member,
                &SrcRef::New(source),
                "person",
                reason,
                candidate.link,
            )
            .await
            .map_err(|e| match e {
                ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                ownhealth_core::Error::Lifecycle(_) => v2::stale_version().into(),
                other => super::Fail::from(other),
            })?;
            (result.id, result.src_id)
        }
        (Some(old_id), None) => {
            family::retract(conn, old_id, reason).await.map_err(|e| match e {
                ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                ownhealth_core::Error::Lifecycle(_) => v2::stale_version().into(),
                other => super::Fail::from(other),
            })?;
            (old_id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}

// ----------------------------------------------------------------- family_edge ----

async fn resolve_edge_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<Option<FamilyEdge>> {
    let Some(target) = &draft.target else {
        return Ok(None);
    };
    let profile_id = ctx.permission.profile.id;
    let id = if ctx.principal.identity_mode == "full" {
        Uuid::parse_str(&target.id).ok()
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar("select id from family_edge where profile_id = $1")
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
        ids.into_iter().find(|id| {
            v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, "family_edge", *id) == target.id
        })
    }
    .ok_or_else(unknown_record)?;
    let edge = family::get_edge(&mut *conn, id)
        .await?
        .filter(|e| e.profile_id == profile_id)
        .ok_or_else(unknown_record)?;
    Ok(Some(edge))
}

async fn resolve_current_member(conn: &mut PgConnection, ctx: &ChangeContext<'_>, handle: &str) -> ToolResult<Uuid> {
    let id = resolve_member_handle(&mut *conn, ctx, handle)
        .await?
        .ok_or_else(unknown_record)?;
    let row = family::get(&mut *conn, id)
        .await?
        .filter(|m| m.profile_id == ctx.permission.profile.id && m.status == "current")
        .ok_or_else(unknown_record)?;
    Ok(row.id)
}

async fn resolve_edge_to(conn: &mut PgConnection, ctx: &ChangeContext<'_>, handle: &str) -> ToolResult<Option<Uuid>> {
    let subject_handle = v2::profile_handle(&ctx.runtime.settings.secret_key, ctx.principal, ctx.permission);
    if handle == "self"
        || handle == "me"
        || handle == subject_handle
        || (ctx.principal.identity_mode == "full"
            && (handle == ctx.permission.profile.slug || handle == ctx.permission.profile.id.to_string()))
    {
        return Ok(None);
    }
    Ok(Some(resolve_current_member(conn, ctx, handle).await?))
}

/// Gate `family_edge` mutations uniformly on `read:sensitive` BEFORE any target or endpoint lookup
/// so callers without `read:sensitive` cannot probe sensitive relatives or hidden cycles.
fn require_edge_graph_permission(perm: &Permission) -> ToolResult<()> {
    if perm.has("read:records") && perm.may_read_sensitive("read:records") && perm.can("write") {
        return Ok(());
    }
    Err(v2::scope_missing().into())
}

async fn authorize_edge(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<()> {
    require_edge_graph_permission(ctx.permission)?;
    resolve_edge_target(&mut *conn, ctx, draft).await?;
    if let Some(fields) = &draft.fields {
        if let Some(Value::String(from_h)) = fields.get("from_id") {
            resolve_current_member(&mut *conn, ctx, from_h).await?;
        }
        if let Some(Value::String(to_h)) = fields.get("to_id") {
            resolve_edge_to(&mut *conn, ctx, to_h).await?;
        }
    }
    Ok(())
}

struct EdgeChange {
    target: Option<Uuid>,
    edge: Option<EdgeIn>,
    before: Map<String, Value>,
}

fn creates_cycle(edges: &[FamilyEdge], exclude_id: Option<Uuid>, from_id: Uuid, to_id: Option<Uuid>) -> bool {
    let Some(target) = to_id else {
        return false;
    };
    if from_id == target {
        return true;
    }
    let mut parents: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for e in edges {
        if Some(e.id) == exclude_id || e.relationship != family::EDGE_PARENT_OF {
            continue;
        }
        if let Some(child) = e.to_member_id {
            parents.entry(child).or_default().push(e.from_member_id);
        }
    }
    let mut stack = vec![from_id];
    let mut seen = BTreeSet::new();
    while let Some(node) = stack.pop() {
        if !seen.insert(node) {
            continue;
        }
        if let Some(ps) = parents.get(&node) {
            for &p in ps {
                if p == target {
                    return true;
                }
                stack.push(p);
            }
        }
    }
    false
}

async fn prepare_edge(conn: &mut PgConnection, ctx: &ChangeContext<'_>, draft: &ChangeDraft) -> ToolResult<EdgeChange> {
    require_edge_graph_permission(ctx.permission)?;
    let old = resolve_edge_target(&mut *conn, ctx, draft).await?;
    let secret = &ctx.runtime.settings.secret_key;
    let profile_id = ctx.permission.profile.id;
    let subject_handle = v2::profile_handle(secret, ctx.principal, ctx.permission);

    let mut before = Map::new();
    if let Some(e) = &old
        && let Some(target) = &draft.target
    {
        if e.status != "current" || target.version != v2::record_version(secret, ctx.principal, "family_edge", e.id) {
            return Err(v2::stale_version().into());
        }
        before.insert(
            "from_id".into(),
            json!(v2::record_handle(
                secret,
                ctx.principal,
                "family_member",
                e.from_member_id
            )),
        );
        before.insert(
            "to_id".into(),
            json!(match e.to_member_id {
                Some(tid) => v2::record_handle(secret, ctx.principal, "family_member", tid),
                None => subject_handle,
            }),
        );
        before.insert("relationship".into(), json!(e.relationship));
    }

    if draft.op == ChangeOp::Retract {
        return Ok(EdgeChange {
            target: old.as_ref().map(|e| e.id),
            edge: None,
            before,
        });
    }

    let patch = draft.fields.as_ref().ok_or_else(v2::bad_input)?;
    for key in patch.keys() {
        if !matches!(key.as_str(), "from_id" | "to_id" | "relationship") {
            return Err(v2::bad_input().into());
        }
    }
    let from_member_id = match patch.get("from_id") {
        Some(Value::String(h)) => resolve_current_member(&mut *conn, ctx, h).await?,
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().map(|e| e.from_member_id).ok_or_else(v2::bad_input)?,
    };
    let to_member_id = match patch.get("to_id") {
        Some(Value::String(h)) => resolve_edge_to(&mut *conn, ctx, h).await?,
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().ok_or_else(v2::bad_input)?.to_member_id,
    };
    let relationship = match patch.get("relationship") {
        Some(Value::String(r)) if r == family::EDGE_PARENT_OF => r.clone(),
        Some(_) => return Err(v2::bad_input().into()),
        None => old.as_ref().map(|e| e.relationship.clone()).ok_or_else(v2::bad_input)?,
    };
    if Some(from_member_id) == to_member_id {
        return Err(v2::bad_input().into());
    }
    let existing = family::list_edges(&mut *conn, profile_id).await?;
    let exclude_id = old.as_ref().map(|e| e.id);
    if existing.iter().any(|e| {
        Some(e.id) != exclude_id
            && e.from_member_id == from_member_id
            && e.to_member_id == to_member_id
            && e.relationship == relationship
    }) {
        return Err(v2::bad_input().into());
    }
    if creates_cycle(&existing, exclude_id, from_member_id, to_member_id) {
        return Err(v2::bad_input().into());
    }

    Ok(EdgeChange {
        target: exclude_id,
        edge: Some(EdgeIn {
            profile_id,
            from_member_id,
            to_member_id,
            relationship,
        }),
        before,
    })
}

async fn apply_edge(conn: &mut PgConnection, ctx: &ReviewContext<'_>, change: &McpChange) -> ToolResult<AppliedChange> {
    if !ctx.reviewer_permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing().into());
    }
    let profile_id = ctx.proposer.permission.profile.id;
    sqlx::query("select 1 from profile where id = $1 for no key update")
        .bind(profile_id)
        .execute(&mut *conn)
        .await?;
    if let Some(old) = resolve_edge_target(&mut *conn, &ctx.proposer, &change.draft).await? {
        sqlx::query("select id from family_edge where id = $1 for update")
            .bind(old.id)
            .execute(&mut *conn)
            .await?;
    }
    let candidate = prepare_edge(&mut *conn, &ctx.proposer, &change.draft).await?;
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(profile_id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    };
    let (id, src) = match (candidate.target, candidate.edge) {
        (None, Some(edge)) => {
            let result = family::add_edge(conn, &edge, &SrcRef::New(source), "person", None)
                .await
                .map_err(|e| match e {
                    ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                    other => super::Fail::from(other),
                })?;
            (result.id, result.src_id)
        }
        (Some(old_id), Some(edge)) => {
            let result = family::supersede_edge(conn, old_id, &edge, &SrcRef::New(source), "person", reason)
                .await
                .map_err(|e| match e {
                    ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                    ownhealth_core::Error::Lifecycle(_) => v2::stale_version().into(),
                    other => super::Fail::from(other),
                })?;
            (result.id, result.src_id)
        }
        (Some(old_id), None) => {
            family::retract_edge(conn, old_id, reason).await.map_err(|e| match e {
                ownhealth_core::Error::Invalid(_) => v2::bad_input().into(),
                ownhealth_core::Error::Lifecycle(_) => v2::stale_version().into(),
                other => super::Fail::from(other),
            })?;
            (old_id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}
