//! MCP read views and reviewed `ChangeDomain` providers for the health log kinds (doses taken or
//! skipped, and the kinds that follow). One generic implementation over
//! `ownhealth_core::health_log::KindSpec`.
//!
//! Reads go through `list_records` with `kind: "<kind>"`: `read:records`, `read:sensitive` for
//! labelled rows (and for any read of a kind whose every record carries a label), source visibility through `visible_record_rows`, and a link only as a token-bound
//! handle when the linked record is visible. A link to a record MCP has no view of is never shown.
//!
//! Writes go through `propose_change` into review, always. A correction is a patch (omitted fields
//! keep their value, `null` clears), and the engine keeps a record's labels at least as strict as
//! the labels of every record it links.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use ownhealth_core::access::Permission;
use ownhealth_core::health_log::{self as log, Field, KindSpec, LinkTarget, Ty, WriteOptions, kinds};
use ownhealth_core::observations::SENSITIVITY;
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::review::{ChangeDraft, ChangeOp, McpChange};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use super::change::{self, AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext};
use super::{Answer, Call, Fail, Keyset, ToolResult, source, visible_record_rows};
use crate::envelope::ToolError;
use crate::gate;
use crate::v2_contract as v2;

type Spec = &'static KindSpec;

fn unknown_record() -> ToolError {
    ToolError::fix(
        "unknown",
        "This record is unavailable.",
        "Use a record ID from list_records.",
    )
}

fn unknown_change_target() -> ToolError {
    ToolError::fix(
        "unknown",
        "This record or source is unavailable.",
        "Use a record or source this token can read.",
    )
}

/// Schema validation runs before the domain. Name only registered fields and choices,
/// never the supplied values (they may be private text).
pub(super) fn schema_error(args: &Map<String, Value>, path: &str) -> Option<ToolError> {
    let spec = log::kind(args.get("record_kind")?.as_str()?)?;
    let fields = args.get("fields")?.as_object()?;
    let field = if path == "/fields" && args.get("op")?.as_str()? == "add" {
        spec.fields
            .iter()
            .find(|f| f.required && !fields.contains_key(f.name))?
    } else {
        spec.field(path.strip_prefix("/fields/")?.split('/').next()?)?
    };
    let message = match field.ty {
        Ty::Enum(choices) => format!("{}: choose one of {}.", field.name, choices.join(", ")),
        _ => format!("{}: missing or invalid value.", field.name),
    };
    Some(ToolError::fix(
        v2::BAD_INPUT,
        message,
        "Check the field in propose_change's input schema.",
    ))
}

/// A field error that names the field and, for a fixed list, the allowed values.
fn field_error(error: ownhealth_core::Error) -> Fail {
    match error {
        ownhealth_core::Error::Invalid(message) => ToolError::fix(
            v2::BAD_INPUT,
            message,
            "Check propose_change's input schema for this record_kind.",
        )
        .into(),
        other => other.into(),
    }
}

fn labelled(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|labels| !labels.is_empty())
}

fn link_of(row: &Map<String, Value>, field: &str) -> Option<Uuid> {
    row.get(field).and_then(Value::as_str).and_then(|id| id.parse().ok())
}

/// The kinds, as `list_records` and `propose_change` name them.
pub fn kinds() -> impl Iterator<Item = &'static str> {
    log::KINDS.iter().map(|k| k.kind)
}

// ---------------------------------------------------------------- links --

/// Linked rows and their sources. Live lookups can see rows committed in this transaction. A read
/// at a cutoff judges the link's lifecycle at it, as the parent query does.
async fn linked_sources(
    conn: &mut PgConnection,
    target: LinkTarget,
    profile: Uuid,
    ids: &[Uuid],
    include_unavailable: bool,
    cutoff: Option<DateTime<Utc>>,
) -> ToolResult<Vec<(Uuid, String)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "select id, src_id from {} where profile_id = $1 and id = any($2)
         and ($3 or ($4::timestamptz is null and status in ('current', 'superseded'))
              or (recorded_at <= $4 and status <> 'provisional'
                  and (status in ('current', 'superseded') or superseded_at > $4)))",
        target.table
    );
    Ok(sqlx::query_as(AssertSqlSafe(sql))
        .bind(profile)
        .bind(ids)
        .bind(include_unavailable)
        .bind(cutoff)
        .fetch_all(conn)
        .await?)
}

async fn visible_links(
    conn: &mut PgConnection,
    perm: &Permission,
    policy: gate::GenomeGate,
    target: LinkTarget,
    ids: &[Uuid],
    cutoff: Option<DateTime<Utc>>,
) -> ToolResult<std::collections::HashSet<Uuid>> {
    if target.mcp_kind.is_none() {
        return Ok(Default::default());
    }
    let include_sensitive = perm.may_read_sensitive("read:records");
    let allowed = log::visible_links(&mut *conn, target, perm.profile.id, ids, include_sensitive).await?;
    let ids: Vec<Uuid> = ids.iter().copied().filter(|id| allowed.contains(id)).collect();
    let rows = linked_sources(&mut *conn, target, perm.profile.id, &ids, false, cutoff).await?;
    let sources: Vec<_> = rows.iter().map(|(_, src)| src.clone()).collect();
    let hidden = gate::hidden_v2_record_sources(conn, perm, policy, &sources).await?;
    Ok(rows
        .into_iter()
        .filter(|(_, src)| !hidden.contains_key(src))
        .map(|(id, _)| id)
        .collect())
}

async fn link_is_visible(conn: &mut PgConnection, perm: &Permission, target: LinkTarget, id: Uuid) -> ToolResult<bool> {
    if target.mcp_kind.is_none() {
        return Ok(false);
    }
    let include_sensitive = perm.may_read_sensitive("read:records");
    if log::visible_links(&mut *conn, target, perm.profile.id, &[id], include_sensitive)
        .await?
        .is_empty()
    {
        return Ok(false);
    }
    let rows = linked_sources(&mut *conn, target, perm.profile.id, &[id], false, None).await?;
    let Some((_, src)) = rows.into_iter().next() else {
        return Ok(false);
    };
    Ok(gate::hidden_record_sources(conn, perm, &[src]).await?.is_empty())
}

async fn resolve_link_handle(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    target: LinkTarget,
    handle: &str,
) -> ToolResult<Uuid> {
    let Some(mcp_kind) = target.mcp_kind else {
        return Err(unknown_change_target().into());
    };
    let id = if ctx.principal.identity_mode == "full" {
        Uuid::parse_str(handle).ok()
    } else {
        let sql = format!(
            "select id from {} where profile_id = $1 and status in ('current', 'superseded')
             and ($2 or cardinality(sensitivity) = 0)",
            target.table
        );
        let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(ctx.permission.profile.id)
            .bind(ctx.permission.may_read_sensitive("read:records"))
            .fetch_all(&mut *conn)
            .await?;
        ids.into_iter()
            .find(|id| v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, mcp_kind, *id) == handle)
    }
    .ok_or_else(unknown_change_target)?;
    if !link_is_visible(conn, ctx.permission, target, id).await? {
        return Err(unknown_change_target().into());
    }
    Ok(id)
}

// ----------------------------------------------------------------- read --

fn date_arg(call: &Call<'_>, name: &str) -> ToolResult<Option<NaiveDate>> {
    call.arg_str(name)
        .map(|value| v2::date(value).ok_or_else(|| Fail::from(v2::bad_input())))
        .transpose()
}

fn wire_value(field: &Field, value: &Value, origin: &str) -> ToolResult<Value> {
    Ok(match (field.ty, value) {
        (Ty::Text(_) | Ty::Scalar(_), Value::String(text)) => untrusted(Some(text), origin)?,
        (Ty::TextList { .. }, Value::Array(items)) => Value::Array(
            items
                .iter()
                .map(|item| match item {
                    Value::String(text) => untrusted(Some(text), origin).map_err(Fail::from),
                    other => Ok(other.clone()),
                })
                .collect::<ToolResult<Vec<_>>>()?,
        ),
        (Ty::Items { fields, .. }, Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let mut shown = Map::new();
                for inner in fields {
                    if let Some(v) = item.get(inner.name).filter(|v| !v.is_null()) {
                        shown.insert(inner.name.into(), wire_value(inner, v, origin)?);
                    }
                }
                out.push(Value::Object(shown));
            }
            Value::Array(out)
        }
        _ => value.clone(),
    })
}

/// Newest first by when the record happened (its effective time, else when it was recorded).
fn sort_key(row: &Value) -> (&str, &str) {
    (
        row["effective_at"]
            .as_str()
            .or_else(|| row["recorded_at"].as_str())
            .unwrap_or_default(),
        row["id"].as_str().unwrap_or_default(),
    )
}

fn cursor_key(row: &Value) -> Value {
    let (when, id) = sort_key(row);
    json!([when, id])
}

#[derive(sqlx::FromRow)]
struct Row {
    data: sqlx::types::Json<Map<String, Value>>,
    lifecycle: String,
    when_at: DateTime<Utc>,
    src_kind: String,
}

pub async fn list(call: &mut Call<'_>, spec: Spec) -> ToolResult<Answer> {
    let (from, to) = (date_arg(call, "from")?, date_arg(call, "to")?);
    if from.zip(to).is_some_and(|(from, to)| from > to) {
        return Err(v2::bad_input().into());
    }
    let after: Option<(String, String)> = call
        .inner_cursor
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| v2::bad_cursor())?;
    let perm = call.perm()?.clone();
    let include_sensitive = perm.may_read_sensitive("read:records");
    // Every record of a kind like this carries a label: without read:sensitive the token is told
    // so, instead of getting an empty list that reads as "there are none".
    if !spec.forced_labels.is_empty() && !include_sensitive {
        return Err(v2::scope_missing().into());
    }
    let sql = format!(
        "select {row} as data, coalesce(t.effective_at, t.recorded_at) as when_at,
         case when t.superseded_at > $2 then 'current' else t.status end as lifecycle, s.kind as src_kind
         from {table} t join src s on s.id = t.src_id
         where t.profile_id = $1 and t.recorded_at <= $2 and t.status <> 'provisional'",
        row = spec.row_sql("t"),
        table = spec.table
    );
    let mut rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .bind(call.as_of.at_utc())
        .fetch_all(&mut *call.conn)
        .await?;

    let policy = call.gate()?;
    let secret = &call.rt.settings.secret_key;
    let sources: Vec<_> = rows.iter().filter_map(|r| change::record_source(&r.data)).collect();
    let mut evidence: HashMap<String, Vec<String>> = HashMap::new();
    for (root, src) in gate::inherited_sources(call.conn, &sources).await? {
        evidence.entry(root).or_default().push(src);
    }
    for link in spec.link_fields() {
        let ids: Vec<_> = rows.iter().flat_map(|r| link.ids(&r.data)).collect();
        let shown = visible_links(call.conn, &perm, policy, link.target, &ids, call.as_of.at_utc()).await?;
        for row in &mut rows {
            for item in link.containers_mut(&mut row.data) {
                let id = link_of(item, link.name);
                item.shift_remove(link.name);
                if let Some(id) = id.filter(|id| shown.contains(id))
                    && let Some(kind) = link.target.mcp_kind
                {
                    item.insert(
                        link.name.into(),
                        json!(v2::record_handle(secret, call.principal, kind, id)),
                    );
                }
            }
        }
    }

    let mut records = Vec::with_capacity(rows.len());
    let mut backing = HashMap::new();
    for row in rows {
        let data = &log::stored_fields(spec, row.data.0);
        let Some(id) = link_of(data, "id") else { continue };
        let origin = source::origin_for_kind(Some(&row.src_kind));
        let mut fields = Map::new();
        for field in spec.fields {
            let Some(value) = data.get(field.name).filter(|v| !v.is_null()) else {
                continue;
            };
            fields.insert(field.name.into(), wire_value(field, value, origin)?);
        }
        fields.insert(
            "sensitivity".into(),
            data.get("sensitivity").cloned().unwrap_or(json!([])),
        );
        let handle = v2::record_handle(secret, call.principal, spec.kind, id);
        let mut view = json!({
            "id": handle,
            "version": v2::record_version(secret, call.principal, spec.kind, id),
            "lifecycle": row.lifecycle,
            "recorded_at": data.get("recorded_at").cloned().unwrap_or(Value::Null),
            "fields": fields,
            "src": data.get("src_id").cloned().unwrap_or(Value::Null),
        });
        if let Some(Value::String(recorded)) = data.get("recorded_at")
            && let Ok(at) = ownhealth_core::pyjson::parse_datetime(recorded)
        {
            view["recorded_at"] = json!(at.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Micros, true));
        }
        if let Some(Value::String(effective)) = data.get("effective_at")
            && let Ok(at) = ownhealth_core::pyjson::parse_datetime(effective)
        {
            view["effective_at"] = json!(at.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Micros, true));
        }
        if let Some(src) = view["src"].as_str()
            && let Some(based_on) = evidence.get(src)
        {
            // A profile citation is bound to the proposing token. Reissue it for this
            // reader only after the source gate checks the inherited summary scope.
            view["based_on"] = json!(
                based_on
                    .iter()
                    .filter(|s| !source::is_profile_source(s))
                    .collect::<Vec<_>>()
            );
        }
        backing.insert(handle, (id, row.when_at.date_naive()));
        records.push(view);
    }

    let wanted = call.arg_str("id");
    let lifecycle = call.arg_str("lifecycle").unwrap_or("current");
    records.retain(|row| {
        let (when, id) = sort_key(row);
        let date = backing.get(id).map(|(_, date)| *date);
        wanted.is_none_or(|wanted| wanted == id)
            && (lifecycle == "all" || (lifecycle == "current") == (row["lifecycle"] == "current"))
            && from.is_none_or(|from| date.is_some_and(|date| date >= from))
            && to.is_none_or(|to| date.is_some_and(|date| date <= to))
            && after.as_ref().is_none_or(|(after_when, after_id)| {
                when < after_when.as_str() || (when == after_when.as_str() && id > after_id.as_str())
            })
    });
    let lookup = wanted.is_some();
    // The gate applies live labels and all source restrictions before pagination.
    // Only count a sensitive match if its file and provider are otherwise readable.
    let (mut records, withheld) = visible_record_rows(call, records).await?;
    for row in &mut records {
        if let Some(sources) = row["src"].as_str().and_then(|id| evidence.get(id))
            && sources.iter().any(|s| source::is_profile_source(s))
            && let Some(based_on) = row["based_on"].as_array_mut()
        {
            based_on.push(json!(v2::profile_source(
                &call.rt.settings.secret_key,
                call.principal,
                perm.profile.id
            )));
        }
    }
    if lookup && records.is_empty() {
        return Err(unknown_record().into());
    }
    records.sort_unstable_by(|a, b| {
        let (a_when, a_id) = sort_key(a);
        let (b_when, b_id) = sort_key(b);
        b_when.cmp(a_when).then_with(|| a_id.cmp(b_id))
    });
    let limit = v2::collection_limit(&call.args);
    let more = records.len() > limit;
    records.truncate(limit);
    let audit = records
        .iter()
        .filter_map(|row| {
            let handle = row["id"].as_str()?;
            backing.get(handle).map(|(id, _)| (handle.to_owned(), *id))
        })
        .collect();
    let mut answer = Answer::new(Map::from_iter([
        ("kind".into(), json!(spec.kind)),
        ("records".into(), json!(records)),
    ]));
    answer.pageable = Some("records");
    answer.keyset = Some(Keyset { more, key: cursor_key });
    answer.audit_record_handles = audit;
    answer.withheld = Some(Value::Object(withheld.as_map()));
    answer.prune = false;
    Ok(answer)
}

// ---------------------------------------------------------------- write --

fn field_schema(field: &Field) -> Option<Value> {
    let nullable = |mut schema: Value| {
        if !field.required {
            let ty = schema["type"].clone();
            schema["type"] = json!([ty, "null"]);
        }
        schema
    };
    Some(match field.ty {
        Ty::Text(max) => nullable(json!({"type": "string", "minLength": 1, "maxLength": max})),
        Ty::Enum(values) => {
            let mut schema = json!({"type": "string", "enum": values});
            if !field.required {
                schema = json!({"type": ["string", "null"], "enum": values.iter().map(|v| json!(v)).chain([Value::Null]).collect::<Vec<_>>()});
            }
            schema
        }
        Ty::Date => nullable(json!({"type": "string", "format": "date"})),
        Ty::DateTime => nullable(json!({"type": "string", "format": "date-time"})),
        Ty::Number { min } => {
            let mut schema = nullable(json!({"type": "number"}));
            if let Some(min) = min {
                schema["minimum"] = json!(min);
            }
            schema
        }
        Ty::Int { min, max } => nullable(json!({"type": "integer", "minimum": min, "maximum": max})),
        Ty::Bool => nullable(json!({"type": "boolean"})),
        Ty::TextList { items, len } => nullable(json!({
            "type": "array", "maxItems": items,
            "items": {"type": "string", "minLength": 1, "maxLength": len},
        })),
        Ty::Scalar(max) => json!({"type": ["string", "number", "boolean", "null"], "maxLength": max}),
        Ty::Link(target) => {
            target.mcp_kind?;
            nullable(json!({"type": "string", "minLength": 1, "maxLength": 128}))
        }
        Ty::Items { fields, max } => {
            let properties: Map<String, Value> = fields
                .iter()
                .filter_map(|f| field_schema(f).map(|s| (f.name.to_string(), s)))
                .collect();
            let required: Vec<_> = fields.iter().filter(|f| f.required).map(|f| f.name).collect();
            nullable(json!({
                "type": "array", "maxItems": max,
                "items": {"type": "object", "properties": properties, "required": required, "additionalProperties": false},
            }))
        }
    })
}

/// `propose_change.fields` for one kind.
pub fn fields_schema(spec: Spec) -> Value {
    let mut properties: Map<String, Value> = spec
        .fields
        .iter()
        .filter_map(|f| field_schema(f).map(|s| (f.name.to_string(), s)))
        .collect();
    properties.insert(
        "sensitivity".into(),
        json!({"type": "array", "uniqueItems": true, "items": {"enum": SENSITIVITY}}),
    );
    json!({"type": "object", "additionalProperties": false, "properties": properties})
}

/// Fields a new record of each kind must carry. Corrections stay partial.
pub fn add_required() -> Vec<(&'static str, Vec<&'static str>)> {
    log::KINDS.iter().map(|k| (k.kind, k.required())).collect()
}

async fn target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    spec: Spec,
    draft: &ChangeDraft,
) -> ToolResult<Option<(Uuid, Map<String, Value>)>> {
    let Some(target) = &draft.target else { return Ok(None) };
    let profile_id = ctx.permission.profile.id;
    let include_sensitive = ctx.permission.may_read_sensitive("read:records");
    let id = if ctx.principal.identity_mode == "full" {
        Uuid::parse_str(&target.id).ok()
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!(
            "select id from {} where profile_id = $1 and ($2 or cardinality(sensitivity) = 0)",
            spec.table
        )))
        .bind(profile_id)
        .bind(include_sensitive)
        .fetch_all(&mut *conn)
        .await?;
        ids.into_iter()
            .find(|id| v2::record_handle(&ctx.runtime.settings.secret_key, ctx.principal, spec.kind, *id) == target.id)
    }
    .ok_or_else(unknown_change_target)?;
    let row = log::get(conn, spec, profile_id, id, include_sensitive)
        .await?
        .ok_or_else(unknown_change_target)?;
    if !change::target_is_visible(conn, ctx.permission, &row).await? {
        return Err(unknown_change_target().into());
    }
    Ok(Some((id, row)))
}

async fn authorize(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    spec: Spec,
    draft: &ChangeDraft,
) -> ToolResult<()> {
    if !ctx.permission.has("read:records") || !ctx.permission.can("write") {
        return Err(v2::scope_missing().into());
    }
    let fields = draft.fields.as_ref();
    let wants_labels = labelled(fields.and_then(|f| f.get("sensitivity"))) || !spec.forced_labels.is_empty();
    if wants_labels && !ctx.permission.may_read_sensitive("read:records") {
        return Err(v2::scope_missing().into());
    }
    target(&mut *conn, ctx, spec, draft).await?;
    if let Some(fields) = fields {
        for link in spec.link_fields() {
            for item in link.containers(fields) {
                match item.get(link.name) {
                    None | Some(Value::Null) => {}
                    Some(Value::String(handle)) => {
                        resolve_link_handle(conn, ctx, link.target, handle).await?;
                    }
                    Some(_) => return Err(v2::bad_input().into()),
                }
            }
        }
    }
    Ok(())
}

struct Candidate {
    target: Option<Uuid>,
    /// The record's fields with links as ids (`None` for a retraction).
    fields: Option<Map<String, Value>>,
    labels: Option<Vec<String>>,
    existing_labels: Vec<String>,
    before: Map<String, Value>,
    sensitive: bool,
    sources: Vec<String>,
    /// A link the proposal sets (rather than keeps).
    sets_link: bool,
}

async fn prepare(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    spec: Spec,
    draft: &ChangeDraft,
) -> ToolResult<Candidate> {
    let old = target(&mut *conn, ctx, spec, draft).await?;
    let profile_id = ctx.permission.profile.id;
    let secret = &ctx.runtime.settings.secret_key;
    let mut before = Map::new();
    let mut links: Vec<(LinkTarget, Uuid)> = Vec::new();
    if let Some((id, row)) = &old
        && let Some(target) = &draft.target
    {
        if row["status"] != "current" || target.version != v2::record_version(secret, ctx.principal, spec.kind, *id) {
            return Err(v2::stale_version().into());
        }
        for field in spec.fields {
            let Some(value) = row.get(field.name).filter(|v| !v.is_null()) else {
                continue;
            };
            before.insert(field.name.into(), value.clone());
        }
        for link in spec.link_fields() {
            for item in link.containers_mut(&mut before) {
                let Some(linked) = link_of(item, link.name) else {
                    continue;
                };
                item.shift_remove(link.name);
                links.push((link.target, linked));
                if let Some(kind) = link.target.mcp_kind
                    && link_is_visible(conn, ctx.permission, link.target, linked).await?
                {
                    item.insert(
                        link.name.into(),
                        json!(v2::record_handle(secret, ctx.principal, kind, linked)),
                    );
                }
            }
        }
        before.insert(
            "sensitivity".into(),
            row.get("sensitivity").cloned().unwrap_or(json!([])),
        );
    }
    let was_sensitive = labelled(before.get("sensitivity"));

    let mut patch = Map::new();
    let mut labels = None;
    let mut sets_link = false;
    if let Some(fields) = &draft.fields {
        for (key, value) in fields {
            if key == "sensitivity" {
                let items = value.as_array().ok_or_else(v2::bad_input)?;
                let names: Option<Vec<String>> = items.iter().map(|v| v.as_str().map(ToOwned::to_owned)).collect();
                labels = Some(log::clean_labels(&names.ok_or_else(v2::bad_input)?).map_err(field_error)?);
                continue;
            }
            patch.insert(key.clone(), value.clone());
        }
        for link in spec.link_fields() {
            for item in link.containers_mut(&mut patch) {
                let Some(value) = item.get_mut(link.name).filter(|v| !v.is_null()) else {
                    continue;
                };
                let handle = value.as_str().ok_or_else(v2::bad_input)?;
                let resolved = resolve_link_handle(conn, ctx, link.target, handle).await?;
                links.push((link.target, resolved));
                sets_link = true;
                *value = json!(resolved);
            }
        }
        before.retain(|key, _| fields.contains_key(key) || key == spec.title_field);
    }

    let previous = old.as_ref().map(|(_, row)| row);
    let normalized = if draft.op == ChangeOp::Retract {
        None
    } else {
        let mut fields = log::normalize(spec, &patch, previous).map_err(field_error)?;
        log::resolve_links(
            conn,
            spec,
            profile_id,
            &mut fields,
            previous,
            ctx.permission.may_read_sensitive("read:records"),
        )
        .await
        .map_err(field_error)?;
        Some(fields)
    };

    let mut sources: Vec<String> = old
        .as_ref()
        .and_then(|(_, row)| change::record_source(row))
        .into_iter()
        .collect();
    for (link, id) in &links {
        sources.extend(
            linked_sources(&mut *conn, *link, profile_id, &[*id], true, None)
                .await?
                .into_iter()
                .map(|(_, src)| src),
        );
    }
    let is_sensitive = was_sensitive
        || labels.as_ref().is_some_and(|l| !l.is_empty())
        || !spec.forced_labels.is_empty()
        || change::sources_require_sensitive_review(conn, ctx.permission, &sources).await?;
    let existing_labels = old.as_ref().map(|(_, row)| log::row_labels(row)).unwrap_or_default();
    Ok(Candidate {
        target: old.map(|(id, _)| id),
        fields: normalized,
        labels,
        existing_labels,
        before,
        sensitive: is_sensitive,
        sources,
        sets_link,
    })
}

async fn prepared(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    spec: Spec,
    draft: ChangeDraft,
) -> ToolResult<PreparedChange> {
    let candidate = prepare(conn, ctx, spec, &draft).await?;
    let next_fields = (!spec.forced_labels.is_empty())
        .then(|| {
            candidate.fields.as_ref().map(|fields| {
                let mut next = fields.clone();
                let mut labels = candidate
                    .labels
                    .clone()
                    .unwrap_or_else(|| candidate.existing_labels.clone());
                labels.extend(spec.forced_labels.iter().map(|label| (*label).to_string()));
                labels.sort();
                labels.dedup();
                next.insert("sensitivity".into(), json!(labels));
                next
            })
        })
        .flatten();
    Ok(PreparedChange {
        shown_checks: None,
        document: None,
        payload: McpChange {
            draft,
            category: "read:records".into(),
            sensitive: candidate.sensitive,
            manage: false,
            checks: Vec::new(),
            previous_fields: candidate.before,
            next_fields,
            required_documents: Vec::new(),
            replaces_note: None,
            unassessed_checks: None,
        },
        sources: candidate.sources,
    })
}

async fn apply(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    spec: Spec,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    if let Some((id, _)) = target(&mut *conn, &ctx.proposer, spec, &change.draft).await? {
        sqlx::query(spec.lock_row).bind(id).execute(&mut *conn).await?;
    }
    let candidate = prepare(&mut *conn, &ctx.proposer, spec, &change.draft).await?;
    let reviewer_sensitive = ctx.reviewer_permission.may_read_sensitive("read:records");
    if (candidate.sensitive && !reviewer_sensitive)
        || !gate::hidden_record_sources(&mut *conn, ctx.reviewer_permission, &candidate.sources)
            .await?
            .is_empty()
    {
        return Err(v2::scope_missing().into());
    }
    let profile_id = ctx.proposer.permission.profile.id;
    // Proposer and reviewer both passed the link's source gate; a kept link needs no new check.
    let include_sensitive =
        !candidate.sets_link || (ctx.proposer.permission.may_read_sensitive("read:records") && reviewer_sensitive);
    let opts = WriteOptions::new("person", include_sensitive);
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let source = SrcIn {
        actor_kind: "token".into(),
        actor_id: ctx.proposer.principal.user_id,
        profile_id: Some(profile_id),
        import_ref: Some(format!("proposal#{}", ctx.proposal_id)),
        ..SrcIn::new("agent_proposal")
    };
    let (id, src) = match (candidate.target, candidate.fields) {
        (None, Some(fields)) => {
            let labels = candidate.labels.unwrap_or_default();
            let done = log::add(conn, spec, profile_id, &fields, &labels, &SrcRef::New(source), &opts).await?;
            (done.id, done.src_id)
        }
        (Some(id), Some(fields)) => {
            let done = log::correct(
                conn,
                spec,
                profile_id,
                id,
                &fields,
                candidate.labels.as_deref(),
                &SrcRef::New(source),
                &opts,
                reason,
            )
            .await?;
            (done.id, done.src_id)
        }
        (Some(id), None) => {
            log::retract(&mut *conn, spec, profile_id, id, reason).await?;
            (id, create_src(conn, &source).await?)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}

macro_rules! domain {
    ($name:ident, $spec:path) => {
        pub static $name: ChangeDomain = ChangeDomain {
            kind: $spec.kind,
            available: |perm| perm.has("read:records") && perm.can("write"),
            action: |_| "write",
            fields_schema: || fields_schema($spec),
            authorize: |conn, ctx, draft| Box::pin(async move { authorize(conn, ctx, $spec, draft).await }),
            prepare: |conn, ctx, draft| Box::pin(async move { prepared(conn, ctx, $spec, draft).await }),
            apply: |conn, ctx, change| Box::pin(async move { apply(conn, ctx, $spec, change).await }),
        };
    };
}

domain!(DOSE_EVENT, kinds::DOSE_EVENT);
domain!(PREGNANCY_EPISODE, kinds::PREGNANCY_EPISODE);

/// Every health log change domain, for `propose_change`.
pub static DOMAINS: &[&ChangeDomain] = &[&DOSE_EVENT, &PREGNANCY_EPISODE];
