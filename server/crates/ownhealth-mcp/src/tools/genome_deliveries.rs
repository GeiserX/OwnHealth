//! `list_genome_deliveries`, `get_genome_asset`, and the reviewed `genome_delivery` and `genome_asset`
//! change domains (`ownhealth_genome::delivery`).
//!
//! Both reads need read:genome. Each file follows `delivery::asset_withheld`, the rule the app and the
//! source gate use too: raw files need read:genome_raw, reports and interpretations the agents switch,
//! read:sensitive and no minor rule. Withheld files are counted, never described. No answer carries a
//! file's contents, its location, a storage path, a credential or a link to fetch it: an agent sees
//! roles, sizes, checksums, storage states, integrity results and citations.
//!
//! An agent proposes a new delivery, a correction or a retraction, and a new file or the retraction of
//! one. Files never change once recorded. A proposed file becomes managed when OwnHealth already holds
//! bytes with its checksum for the profile; otherwise it is recorded as reported but unavailable. Only
//! the owner (or a guardian of a minor) approves.

use std::collections::HashMap;

use chrono::SecondsFormat;
use ownhealth_core::access::Permission;
use ownhealth_core::review::{ChangeDraft, ChangeOp, McpChange};
use ownhealth_core::text::untrusted;
use ownhealth_genome::delivery::{
    self as gd, ASSAYS, AssetRow, BUILDS, Delivery, DeliveryFields, DeliveryRow, NewAsset, ROLES, RoleClass, Writer,
    asset_withheld, role_class,
};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::change::{AppliedChange, ChangeContext, ChangeDomain, PreparedChange, ReviewContext};
use super::{Answer, Call, Keyset, ToolResult, ToolSpec, visible_v2_rows};
use crate::envelope::ToolError;
use crate::gate::{self, Withheld, lane_gate, scope_label};
use crate::v2_contract as v2;

const ORIGIN: &str = "person_note";

pub static LIST_SPEC: ToolSpec = ToolSpec {
    name: "list_genome_deliveries",
    title: "Genome deliveries",
    description: "List the profile's genome deliveries: sample, assay, supplier, reference build and when it arrived, \
the files each holds (role, size, whether OwnHealth holds the bytes, keeps a checked pointer to them, or only knows \
they exist, and the last integrity check) and the genome datasets it led to. Raw files (reads, alignments, call sets, \
indexes) need read:genome_raw; reports and interpretations follow the profile's sensitive genome switch, \
read:sensitive and the minor rule. withheld counts the files left out. Never returns file contents or where a file \
is stored.",
    input_schema: list_schema,
    any_scope: &["read:genome"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

pub static ASSET_SPEC: ToolSpec = ToolSpec {
    name: "get_genome_asset",
    title: "Genome file",
    description: "One file of a genome delivery by its id from list_genome_deliveries: role, size, sha256, storage \
state, last integrity check, the pipeline and reference versions that made it, the file it derives from, its delivery \
and the delivery's genome datasets, with citations. The same access rules as list_genome_deliveries; a file this \
token may not see answers unknown. Never returns file contents or where a file is stored.",
    input_schema: asset_schema,
    any_scope: &["read:genome"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

fn list_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.insert("profile".into(), v2::id_schema());
    json!({"type": "object", "required": ["profile"], "properties": properties, "additionalProperties": false})
}

fn asset_schema() -> Value {
    json!({
        "type": "object",
        "required": ["profile", "asset_id"],
        "properties": {"profile": v2::id_schema(), "asset_id": v2::id_schema()},
        "additionalProperties": false,
    })
}

fn text_schema(max: usize) -> Value {
    json!({"type": "object", "required": ["trust", "origin", "text"], "properties": {
        "trust": {"const": "untrusted_text"}, "origin": {"type": "string"}, "text": {"type": "string", "maxLength": max},
    }})
}

fn asset_item_schema(detail: bool) -> Value {
    let mut properties = Map::from_iter([
        ("id".into(), v2::id_schema()),
        ("role".into(), json!({"enum": ROLES})),
        ("label".into(), text_schema(200)),
        ("parent_id".into(), v2::id_schema()),
        ("byte_size".into(), json!({"type": "integer", "minimum": 0})),
        ("storage".into(), json!({"enum": gd::STORAGE})),
        ("verification".into(), json!({"enum": gd::VERIFICATION})),
        ("checked_at".into(), json!({"type": "string"})),
        ("checking".into(), json!({"type": "boolean"})),
        ("src".into(), v2::src_schema()),
    ]);
    if detail {
        properties.extend([
            ("version".into(), v2::version_schema()),
            ("sha256".into(), json!({"type": "string", "pattern": "^[0-9a-f]{64}$"})),
            ("pipeline_version".into(), text_schema(120)),
            ("reference_version".into(), text_schema(120)),
            ("managed_by".into(), json!({"enum": ["document", "dataset"]})),
            ("delivery".into(), json!({"type": "object"})),
            (
                "datasets".into(),
                json!({"type": "array", "items": dataset_item_schema()}),
            ),
        ]);
    }
    json!({
        "type": "object",
        "required": ["id", "role", "storage", "verification", "src"],
        "properties": properties,
        "additionalProperties": false,
    })
}

fn dataset_item_schema() -> Value {
    json!({
        "type": "object",
        "required": ["id", "assay", "build", "src"],
        "properties": {"id": v2::id_schema(), "assay": {"type": "string"}, "build": {"type": "string"},
            "imported_at": {"type": "string"}, "src": v2::src_schema()},
        "additionalProperties": false,
    })
}

pub fn list_data_schema() -> Value {
    let delivery = json!({
        "type": "object",
        "required": ["id", "version", "assay", "supplier", "build", "recorded_at", "integrity", "assets", "datasets", "src"],
        "properties": {
            "id": v2::id_schema(),
            "version": v2::version_schema(),
            "sample_id": text_schema(120),
            "assay": {"enum": ASSAYS},
            "supplier": text_schema(200),
            "build": {"enum": BUILDS},
            "received_on": {"type": "string"},
            "revision": text_schema(80),
            "source_ref": text_schema(200),
            "recorded_at": {"type": "string"},
            "revisions": {"type": "integer", "minimum": 1},
            "integrity": {"type": "object", "properties": {
                "verified": {"type": "integer"}, "unchecked": {"type": "integer"},
                "problem": {"type": "integer"}, "unavailable": {"type": "integer"},
            }},
            "assets": {"type": "array", "items": asset_item_schema(false)},
            "datasets": {"type": "array", "items": dataset_item_schema()},
            "src": v2::src_schema(),
        },
        "additionalProperties": false,
    });
    json!({
        "type": "object",
        "required": ["items"],
        "properties": {"items": {"type": "array", "items": delivery}},
        "additionalProperties": false,
    })
}

pub fn asset_data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["asset"],
        "properties": {"asset": asset_item_schema(true)},
        "additionalProperties": false,
    })
}

fn stamp(at: chrono::DateTime<chrono::Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn text(value: Option<&str>) -> ToolResult<Option<Value>> {
    Ok(value.map(|v| untrusted(Some(v), ORIGIN)).transpose()?)
}

fn insert_some(row: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(v) = value.filter(|v| !v.is_null()) {
        row.insert(key.into(), v);
    }
}

struct Handles<'a> {
    secret: &'a str,
    principal: &'a ownhealth_core::access::Principal,
}

impl Handles<'_> {
    fn of(&self, kind: &str, id: Uuid) -> String {
        v2::record_handle(self.secret, self.principal, kind, id)
    }

    fn version(&self, kind: &str, id: Uuid) -> String {
        v2::record_version(self.secret, self.principal, kind, id)
    }
}

fn asset_view(h: &Handles<'_>, a: &AssetRow, detail: bool) -> ToolResult<Value> {
    let mut row = Map::from_iter([
        ("id".into(), json!(h.of("genome_asset", a.id))),
        ("role".into(), json!(a.role)),
        ("storage".into(), json!(a.storage)),
        ("verification".into(), json!(a.verification_state)),
        ("src".into(), json!(a.src_id)),
    ]);
    insert_some(&mut row, "label", text(a.label.as_deref())?);
    insert_some(
        &mut row,
        "parent_id",
        a.parent_asset_id.map(|p| json!(h.of("genome_asset", p))),
    );
    insert_some(&mut row, "byte_size", a.byte_size.map(|s| json!(s)));
    insert_some(&mut row, "checked_at", a.verified_at.map(|t| json!(stamp(t))));
    if a.checking {
        row.insert("checking".into(), json!(true));
    }
    if detail {
        row.insert("version".into(), json!(h.version("genome_asset", a.id)));
        insert_some(&mut row, "sha256", a.sha256.as_ref().map(|s| json!(s)));
        insert_some(&mut row, "pipeline_version", text(a.pipeline_version.as_deref())?);
        insert_some(&mut row, "reference_version", text(a.reference_version.as_deref())?);
        if a.storage == "managed" {
            row.insert(
                "managed_by".into(),
                json!(if a.document_id.is_some() { "document" } else { "dataset" }),
            );
        }
    }
    Ok(Value::Object(row))
}

fn dataset_views(h: &Handles<'_>, d: &Delivery) -> Vec<Value> {
    d.datasets
        .iter()
        .map(|x| {
            json!({"id": h.of("genome_dataset", x.id), "assay": x.assay, "build": x.build,
                "imported_at": stamp(x.imported_at), "src": x.src_id})
        })
        .collect()
}

fn delivery_view(h: &Handles<'_>, d: &Delivery, full_identity: bool) -> ToolResult<Value> {
    let r = &d.row;
    let mut row = Map::from_iter([
        ("id".into(), json!(h.of("genome_delivery", r.lineage_id))),
        ("version".into(), json!(h.version("genome_delivery", r.id))),
        ("assay".into(), json!(r.assay)),
        ("supplier".into(), untrusted(Some(&r.supplier), ORIGIN)?),
        ("build".into(), json!(r.build)),
        ("recorded_at".into(), json!(stamp(r.recorded_at))),
        ("revisions".into(), json!(d.revisions)),
        ("integrity".into(), json!(d.integrity())),
        ("src".into(), json!(r.src_id)),
    ]);
    // a sample id can carry a name: only for a token that sees names
    if full_identity {
        row.insert("sample_id".into(), untrusted(Some(&r.sample_id), ORIGIN)?);
    }
    insert_some(
        &mut row,
        "received_on",
        gd::received_text(r.received_on, r.received_precision.as_deref()).map(Value::from),
    );
    insert_some(&mut row, "revision", text(r.revision.as_deref())?);
    insert_some(&mut row, "source_ref", text(r.source_ref.as_deref())?);
    let assets = d
        .assets
        .iter()
        .map(|a| asset_view(h, a, false))
        .collect::<ToolResult<Vec<_>>>()?;
    row.insert("assets".into(), Value::Array(assets));
    row.insert("datasets".into(), Value::Array(dataset_views(h, d)));
    Ok(Value::Object(row))
}

/// The counts of `delivery::asset_withheld` in the envelope's shape.
fn withheld(counts: gd::WithheldCounts) -> Withheld {
    let mut w = Withheld {
        sensitive: counts.sensitive,
        minor_rule: counts.minor_rule,
        ..Withheld::default()
    };
    if counts.raw > 0 {
        w.by_scope.insert(scope_label("read:genome_raw"));
    }
    w
}

fn sort_key(row: &Value) -> (&str, &str) {
    (
        row["recorded_at"].as_str().unwrap_or_default(),
        row["id"].as_str().unwrap_or_default(),
    )
}

fn page_key(row: &Value) -> Value {
    json!([row["recorded_at"], row["id"]])
}

pub async fn list_genome_deliveries(call: &mut Call<'_>) -> ToolResult<Answer> {
    let after: Option<(String, String)> = call
        .inner_cursor
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| v2::bad_cursor())?;
    let perm = call.perm()?.clone();
    let gate = lane_gate(&perm, call.gate()?);
    let found = gd::catalogue(&mut *call.conn, perm.profile.id, &gate, call.as_of.at_utc()).await?;
    let secret = call.rt.settings.secret_key.clone();
    let h = Handles {
        secret: &secret,
        principal: call.principal,
    };
    let full = call.principal.identity_mode == "full";
    let mut rows = Vec::with_capacity(found.deliveries.len());
    let mut backing = HashMap::new();
    for d in &found.deliveries {
        let view = delivery_view(&h, d, full)?;
        if let Some(id) = view["id"].as_str() {
            backing.insert(id.to_owned(), d.row.lineage_id);
        }
        rows.push(view);
    }
    let (mut rows, extra) = visible_v2_rows(call, rows).await?;
    let mut held = withheld(found.withheld);
    held.merge(Some(&Value::Object(extra.as_map())));
    rows.retain(|row| {
        let (when, id) = sort_key(row);
        after.as_ref().is_none_or(|(after_when, after_id)| {
            when < after_when.as_str() || (when == after_when.as_str() && id > after_id.as_str())
        })
    });
    rows.sort_unstable_by(|a, b| {
        let (a_when, a_id) = sort_key(a);
        let (b_when, b_id) = sort_key(b);
        b_when.cmp(a_when).then_with(|| a_id.cmp(b_id))
    });
    let limit = v2::collection_limit(&call.args);
    let more = rows.len() > limit;
    rows.truncate(limit);
    let audit = rows
        .iter()
        .filter_map(|row| {
            let handle = row["id"].as_str()?;
            backing.get(handle).map(|id| (handle.to_owned(), *id))
        })
        .collect();
    let mut answer = Answer::new(Map::from_iter([("items".into(), json!(rows))]));
    answer.pageable = Some("items");
    answer.keyset = Some(Keyset { more, key: page_key });
    answer.audit_record_handles = audit;
    answer.withheld = Some(Value::Object(held.as_map()));
    answer.prune = false;
    Ok(answer)
}

fn unknown_asset() -> ToolError {
    ToolError::fix(
        "unknown",
        "This genome file is unavailable.",
        "Use a file id from list_genome_deliveries.",
    )
}

/// A handle of `kind` to the row id it stands for, among `ids`.
fn match_handle(h: &Handles<'_>, kind: &str, handle: &str, ids: impl IntoIterator<Item = Uuid>) -> Option<Uuid> {
    if h.principal.identity_mode == "full" {
        let id = Uuid::parse_str(handle).ok()?;
        return ids.into_iter().any(|x| x == id).then_some(id);
    }
    ids.into_iter().find(|id| h.of(kind, *id) == handle)
}

pub async fn get_genome_asset(call: &mut Call<'_>) -> ToolResult<Answer> {
    let perm = call.perm()?.clone();
    let gate = lane_gate(&perm, call.gate()?);
    let secret = call.rt.settings.secret_key.clone();
    let principal = call.principal;
    let handle = call.arg_str("asset_id").unwrap_or_default().to_owned();
    // one point in time for the file, its delivery revision and the delivery's datasets
    let cutoff = call.as_of.at_utc();
    let ids = gd::asset_ids(&mut *call.conn, perm.profile.id, cutoff).await?;
    let h = Handles {
        secret: &secret,
        principal,
    };
    let id = match_handle(&h, "genome_asset", &handle, ids).ok_or_else(unknown_asset)?;
    let Some((asset, delivery)) = gd::get_asset(&mut *call.conn, perm.profile.id, id, cutoff).await? else {
        return Err(unknown_asset().into());
    };
    if asset_withheld(&asset.role, &gate).is_some() {
        return Err(unknown_asset().into());
    }
    let found = gd::catalogue(&mut *call.conn, perm.profile.id, &gate, cutoff).await?;
    let d = found
        .deliveries
        .iter()
        .find(|d| d.row.lineage_id == delivery.lineage_id);
    let mut view = asset_view(&h, &asset, true)?;
    view["delivery"] = json!({
        "id": h.of("genome_delivery", delivery.lineage_id),
        "assay": delivery.assay,
        "build": delivery.build,
        "supplier": untrusted(Some(&delivery.supplier), ORIGIN)?,
        "src": delivery.src_id,
    });
    view["datasets"] = json!(d.map(|d| dataset_views(&h, d)).unwrap_or_default());
    let (rows, extra) = visible_v2_rows(call, vec![view]).await?;
    let Some(view) = rows.into_iter().next() else {
        return Err(unknown_asset().into());
    };
    let mut answer = Answer::new(Map::from_iter([("asset".into(), view)]));
    answer.audit_record_handles = vec![(handle, id)];
    answer.withheld = Some(Value::Object(extra.as_map()));
    answer.prune = false;
    Ok(answer)
}

// --------------------------------------------------------------- change domains ----

fn files_never_change() -> ToolError {
    ToolError::fix(
        "bad_input",
        "A genome file never changes once recorded.",
        "Retract the file with op retract, then propose the corrected file with op add.",
    )
}

fn field_error(field: &str, allowed: &str) -> ToolError {
    ToolError::fix(
        "bad_input",
        format!("fields.{field} is invalid."),
        format!("fields.{field} is {allowed}."),
    )
}

fn scope_needed(scope: &str) -> ToolError {
    ToolError::fix(
        v2::SCOPE_MISSING,
        format!("This change needs {scope} on this profile."),
        "Ask the profile's owner for a token with that scope, or propose a file this token can read.",
    )
}

fn unknown_target() -> ToolError {
    ToolError::fix(
        "unknown",
        "This genome delivery or file is unavailable.",
        "Use an id from list_genome_deliveries.",
    )
}

fn handles<'a>(ctx: &'a ChangeContext<'a>) -> Handles<'a> {
    Handles {
        secret: &ctx.runtime.settings.secret_key,
        principal: ctx.principal,
    }
}

fn may_write(perm: &Permission) -> bool {
    perm.has("read:genome") && perm.can("write")
}

async fn current_deliveries(conn: &mut PgConnection, profile_id: Uuid) -> ToolResult<Vec<DeliveryRow>> {
    Ok(
        sqlx::query_as("select * from genome_delivery where profile_id = $1 and status = 'current'")
            .bind(profile_id)
            .fetch_all(conn)
            .await?,
    )
}

/// The delivery a handle names, current, with its revision checked against `version` when given.
async fn delivery_target(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    handle: &str,
    version: Option<&str>,
) -> ToolResult<DeliveryRow> {
    let h = handles(ctx);
    let rows = current_deliveries(&mut *conn, ctx.permission.profile.id).await?;
    let lineage =
        match_handle(&h, "genome_delivery", handle, rows.iter().map(|r| r.lineage_id)).ok_or_else(unknown_target)?;
    let row = rows
        .into_iter()
        .find(|r| r.lineage_id == lineage)
        .ok_or_else(unknown_target)?;
    if version.is_some_and(|v| v != h.version("genome_delivery", row.id)) {
        return Err(v2::stale_version().into());
    }
    Ok(row)
}

async fn dataset_targets(conn: &mut PgConnection, ctx: &ChangeContext<'_>, value: &Value) -> ToolResult<Vec<Uuid>> {
    let Some(items) = value.as_array() else {
        return Err(field_error("dataset_ids", "a list of dataset ids from list_genome_comparisons").into());
    };
    let h = handles(ctx);
    let choices = gd::dataset_choices(&mut *conn, ctx.permission.profile.id).await?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .and_then(|handle| match_handle(&h, "genome_dataset", handle, choices.iter().map(|d| d.id)))
                .ok_or_else(|| field_error("dataset_ids", "a list of dataset ids from list_genome_comparisons").into())
        })
        .collect()
}

const DELIVERY_FIELDS: [&str; 8] = [
    "sample_id",
    "assay",
    "supplier",
    "build",
    "received_on",
    "revision",
    "source_ref",
    "dataset_ids",
];

fn delivery_fields_schema() -> Value {
    let optional = |max: usize| json!({"type": ["string", "null"], "minLength": 1, "maxLength": max});
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "sample_id": {"type": "string", "minLength": 1, "maxLength": 120},
            "assay": {"type": "string", "enum": ASSAYS},
            "supplier": {"type": "string", "minLength": 1, "maxLength": 200},
            "build": {"type": "string", "enum": BUILDS},
            "received_on": {"type": ["string", "null"], "pattern": "^[0-9]{4}(-[0-9]{2}(-[0-9]{2})?)?$"},
            "revision": optional(80),
            "source_ref": optional(200),
            "dataset_ids": {"type": "array", "items": v2::id_schema(), "maxItems": 20, "uniqueItems": true},
        }
    })
}

struct DeliveryChange {
    target: Option<DeliveryRow>,
    fields: Option<DeliveryFields>,
    dataset_ids: Option<Vec<Uuid>>,
    before: Map<String, Value>,
}

/// An optional text field of a proposal: null, or what `delivery::bounded` accepts (the one text
/// check the manifest and the database writes use), so nothing queued fails on approval.
fn opt_text(value: &Value, field: &str, max: usize) -> ToolResult<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => gd::bounded(field, s, max)
            .map(Some)
            .map_err(|_| text_error(field, max).into()),
        _ => Err(text_error(field, max).into()),
    }
}

fn text_error(field: &str, max: usize) -> ToolError {
    field_error(
        field,
        &format!("1 to {max} characters of plain text without control characters, or null"),
    )
}

/// The proposal field a `DeliveryFields::validate` error is about: each of its messages starts with
/// the field's name.
fn delivery_error_field(message: &str) -> &'static str {
    let first = message.split_whitespace().next().unwrap_or_default();
    match first {
        "received_precision" => "received_on",
        _ => DELIVERY_FIELDS.into_iter().find(|f| *f == first).unwrap_or("sample_id"),
    }
}

async fn prepare_delivery(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<DeliveryChange> {
    if !may_write(ctx.permission) {
        return Err(scope_needed("read:genome and write access").into());
    }
    let target = match &draft.target {
        Some(t) => Some(delivery_target(&mut *conn, ctx, &t.id, Some(&t.version)).await?),
        None => None,
    };
    let mut before = Map::new();
    if let Some(row) = &target {
        before.insert("assay".into(), json!(row.assay));
        before.insert("supplier".into(), json!(row.supplier));
        before.insert("build".into(), json!(row.build));
    }
    if draft.op == ChangeOp::Retract {
        return Ok(DeliveryChange {
            target,
            fields: None,
            dataset_ids: None,
            before,
        });
    }
    let patch = draft.fields.clone().unwrap_or_default();
    let mut fields = target.as_ref().map(DeliveryRow::fields);
    let mut dataset_ids = None;
    let base = DeliveryFields {
        sample_id: String::new(),
        assay: String::new(),
        supplier: String::new(),
        build: String::new(),
        received_on: None,
        received_precision: None,
        revision: None,
        source_ref: None,
    };
    let f = fields.get_or_insert(base);
    for (key, value) in &patch {
        if !DELIVERY_FIELDS.contains(&key.as_str()) {
            return Err(field_error(key, "not a genome delivery field").into());
        }
        if let Some(row) = &target {
            let old = match key.as_str() {
                "sample_id" => json!(row.sample_id),
                "received_on" => json!(gd::received_text(row.received_on, row.received_precision.as_deref())),
                "revision" => json!(row.revision),
                "source_ref" => json!(row.source_ref),
                _ => Value::Null,
            };
            if !old.is_null() {
                before.insert(key.clone(), old);
            }
        }
        match key.as_str() {
            "sample_id" | "supplier" | "assay" | "build" => {
                let Some(s) = value.as_str() else {
                    return Err(field_error(key, "a string").into());
                };
                if matches!(key.as_str(), "sample_id" | "supplier") {
                    let max = if key == "sample_id" { 120 } else { 200 };
                    gd::bounded(key, s, max).map_err(|_| {
                        field_error(
                            key,
                            &format!("1 to {max} characters of plain text without control characters"),
                        )
                    })?;
                }
                match key.as_str() {
                    "sample_id" => f.sample_id = s.to_string(),
                    "supplier" => f.supplier = s.to_string(),
                    "assay" => f.assay = s.to_string(),
                    _ => f.build = s.to_string(),
                }
            }
            "received_on" => match value {
                Value::Null => {
                    f.received_on = None;
                    f.received_precision = None;
                }
                Value::String(s) => {
                    let (d, p) =
                        gd::parse_received(s).map_err(|_| field_error("received_on", "YYYY-MM-DD, YYYY-MM or YYYY"))?;
                    f.received_on = Some(d);
                    f.received_precision = Some(p.to_string());
                }
                _ => return Err(field_error("received_on", "YYYY-MM-DD, YYYY-MM or YYYY").into()),
            },
            "revision" => f.revision = opt_text(value, "revision", 80)?,
            "source_ref" => f.source_ref = opt_text(value, "source_ref", 200)?,
            "dataset_ids" => dataset_ids = Some(dataset_targets(&mut *conn, ctx, value).await?),
            _ => return Err(field_error(key, "not a genome delivery field").into()),
        }
    }
    let fields = fields.map(DeliveryFields::validate).transpose().map_err(|e| {
        let message = match &e {
            ownhealth_core::Error::Invalid(m) => m.clone(),
            other => other.to_string(),
        };
        let field = delivery_error_field(&message);
        ToolError::fix(
            "bad_input",
            format!("fields.{field} is invalid."),
            format!("{message}; sample_id, assay, supplier and build are required."),
        )
    })?;
    Ok(DeliveryChange {
        target,
        fields,
        dataset_ids,
        before,
    })
}

fn proposal_writer(ctx: &ReviewContext<'_>) -> Writer {
    Writer {
        actor_kind: "token",
        actor_id: ctx.proposer.principal.user_id,
        import_ref: format!("proposal#{}", ctx.proposal_id),
        src_kind: "agent_proposal",
    }
}

async fn apply_delivery(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    if !may_write(ctx.reviewer_permission) {
        return Err(v2::scope_missing().into());
    }
    let profile_id = ctx.proposer.permission.profile.id;
    if let Some(t) = &change.draft.target {
        let row = delivery_target(&mut *conn, &ctx.proposer, &t.id, None).await?;
        gd::lock_current(&mut *conn, profile_id, row.lineage_id).await?;
    }
    let c = prepare_delivery(&mut *conn, &ctx.proposer, &change.draft).await?;
    let writer = proposal_writer(ctx);
    let reason = change.draft.reason.as_deref().unwrap_or_default();
    let (id, src) = match (c.target, c.fields) {
        (None, Some(fields)) => {
            gd::add_delivery(
                &mut *conn,
                profile_id,
                fields,
                c.dataset_ids.as_deref().unwrap_or_default(),
                &writer,
            )
            .await?
        }
        (Some(row), Some(fields)) => {
            gd::correct_delivery(
                &mut *conn,
                profile_id,
                row.id,
                fields,
                c.dataset_ids.as_deref(),
                reason,
                &writer,
            )
            .await?
        }
        (Some(row), None) => {
            gd::retract_delivery(&mut *conn, profile_id, row.id, reason).await?;
            (row.lineage_id, row.src_id)
        }
        (None, None) => return Err(v2::bad_input().into()),
    };
    Ok(AppliedChange {
        ids: vec![id],
        src_ids: vec![src],
    })
}

pub static DELIVERY_DOMAIN: ChangeDomain = ChangeDomain {
    kind: "genome_delivery",
    available: may_write,
    action: |_| "write",
    fields_schema: delivery_fields_schema,
    authorize: |conn, ctx, draft| {
        Box::pin(async move {
            prepare_delivery(conn, ctx, draft).await?;
            Ok(())
        })
    },
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let c = prepare_delivery(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                payload: McpChange {
                    draft,
                    category: "read:genome".into(),
                    sensitive: false,
                    manage: true,
                    checks: Vec::new(),
                    previous_fields: c.before,
                    next_fields: None,
                    required_documents: Vec::new(),
                },
                document: None,
                sources: Vec::new(),
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_delivery(conn, ctx, change).await }),
};

const ASSET_FIELDS: [&str; 8] = [
    "delivery_id",
    "role",
    "label",
    "byte_size",
    "sha256",
    "parent_id",
    "pipeline_version",
    "reference_version",
];

fn asset_fields_schema() -> Value {
    let optional = |max: usize| json!({"type": ["string", "null"], "minLength": 1, "maxLength": max});
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "delivery_id": v2::id_schema(),
            "role": {"type": "string", "enum": ROLES},
            "label": optional(200),
            "byte_size": {"type": ["integer", "null"], "minimum": 0},
            "sha256": {"type": ["string", "null"], "pattern": "^[0-9a-f]{64}$"},
            "parent_id": {"oneOf": [v2::id_schema(), {"type": "null"}]},
            "pipeline_version": optional(120),
            "reference_version": optional(120),
        }
    })
}

/// Whether `perm` on this surface may see a file of `role`; the scope or rule that stops it.
fn role_refusal(perm: &Permission, gate: &ownhealth_genome::Gate, role: &str) -> Option<ToolError> {
    match asset_withheld(role, gate)? {
        gd::AssetWithheld::Raw if !perm.has("read:genome") => Some(scope_needed("read:genome")),
        gd::AssetWithheld::Raw => Some(scope_needed("read:genome_raw")),
        gd::AssetWithheld::Sensitive => Some(scope_needed(
            "read:sensitive and the profile's sensitive genome switch for agents",
        )),
        gd::AssetWithheld::Minor => Some(ToolError::fix(
            "minor_rule",
            "Reports and interpretations of a minor's genome are not available to agents.",
            "Propose raw files only for this profile.",
        )),
    }
}

async fn agent_gate(conn: &mut PgConnection, perm: &Permission) -> ToolResult<ownhealth_genome::Gate> {
    let majority = ownhealth_core::access::majority(&mut *conn, perm.profile.household_id).await?;
    Ok(lane_gate(
        perm,
        gate::genome_gate(perm, ownhealth_core::access::today(), majority),
    ))
}

struct AssetChange {
    lineage: Option<Uuid>,
    target: Option<AssetRow>,
    asset: Option<NewAsset>,
    role: String,
    before: Map<String, Value>,
}

async fn prepare_asset(
    conn: &mut PgConnection,
    ctx: &ChangeContext<'_>,
    draft: &ChangeDraft,
) -> ToolResult<AssetChange> {
    if !may_write(ctx.permission) {
        return Err(scope_needed("read:genome and write access").into());
    }
    if draft.op == ChangeOp::Correct {
        return Err(files_never_change().into());
    }
    let profile_id = ctx.permission.profile.id;
    let gate = agent_gate(&mut *conn, ctx.permission).await?;
    let h = handles(ctx);
    if draft.op == ChangeOp::Retract {
        let t = draft.target.as_ref().ok_or_else(v2::bad_input)?;
        let ids = gd::asset_ids(&mut *conn, profile_id, None).await?;
        let id = match_handle(&h, "genome_asset", &t.id, ids).ok_or_else(unknown_target)?;
        let (asset, _) = gd::get_asset(&mut *conn, profile_id, id, None)
            .await?
            .ok_or_else(unknown_target)?;
        if asset_withheld(&asset.role, &gate).is_some() {
            return Err(unknown_target().into());
        }
        if t.version != h.version("genome_asset", asset.id) {
            return Err(v2::stale_version().into());
        }
        let before = Map::from_iter([
            ("role".into(), json!(asset.role)),
            ("label".into(), json!(asset.label)),
            ("byte_size".into(), json!(asset.byte_size)),
        ]);
        return Ok(AssetChange {
            lineage: Some(asset.delivery_id),
            role: asset.role.clone(),
            target: Some(asset),
            asset: None,
            before,
        });
    }
    let fields = draft.fields.clone().unwrap_or_default();
    if let Some(key) = fields.keys().find(|k| !ASSET_FIELDS.contains(&k.as_str())) {
        return Err(field_error(key, "not a genome file field").into());
    }
    let role = fields
        .get("role")
        .and_then(Value::as_str)
        .filter(|r| ROLES.contains(r))
        .ok_or_else(|| field_error("role", &format!("one of {ROLES:?}")))?
        .to_string();
    if let Some(refusal) = role_refusal(ctx.permission, &gate, &role) {
        return Err(refusal.into());
    }
    let delivery = fields
        .get("delivery_id")
        .and_then(Value::as_str)
        .ok_or_else(|| field_error("delivery_id", "a delivery id from list_genome_deliveries"))?;
    let lineage = delivery_target(&mut *conn, ctx, delivery, None).await?.lineage_id;
    let parent = match fields.get("parent_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(handle)) => {
            let ids = gd::asset_ids(&mut *conn, profile_id, None).await?;
            let id = match_handle(&h, "genome_asset", handle, ids)
                .ok_or_else(|| field_error("parent_id", "a file id of the same delivery"))?;
            let (p, _) = gd::get_asset(&mut *conn, profile_id, id, None)
                .await?
                .ok_or_else(|| field_error("parent_id", "a file id of the same delivery"))?;
            if p.delivery_id != lineage || asset_withheld(&p.role, &gate).is_some() {
                return Err(field_error("parent_id", "a file id of the same delivery").into());
            }
            Some(id)
        }
        Some(_) => return Err(field_error("parent_id", "a file id of the same delivery, or null").into()),
    };
    let byte_size = match fields.get("byte_size") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .filter(|n| *n >= 0)
                .ok_or_else(|| field_error("byte_size", "a byte count"))?,
        ),
    };
    let sha256 = match fields.get("sha256") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .filter(|s| gd::is_sha256_hex(s))
                .ok_or_else(|| field_error("sha256", "64 lower-case hex characters"))?
                .to_string(),
        ),
    };
    let asset = NewAsset {
        role: role.clone(),
        label: opt_text(fields.get("label").unwrap_or(&Value::Null), "label", 200)?,
        parent_asset_id: parent,
        byte_size,
        sha256,
        pipeline_version: opt_text(
            fields.get("pipeline_version").unwrap_or(&Value::Null),
            "pipeline_version",
            120,
        )?,
        reference_version: opt_text(
            fields.get("reference_version").unwrap_or(&Value::Null),
            "reference_version",
            120,
        )?,
        ..NewAsset::default()
    };
    Ok(AssetChange {
        lineage: Some(lineage),
        target: None,
        asset: Some(asset),
        role,
        before: Map::new(),
    })
}

async fn apply_asset(
    conn: &mut PgConnection,
    ctx: &ReviewContext<'_>,
    change: &McpChange,
) -> ToolResult<AppliedChange> {
    if !may_write(ctx.reviewer_permission) {
        return Err(v2::scope_missing().into());
    }
    let c = prepare_asset(&mut *conn, &ctx.proposer, &change.draft).await?;
    // the reviewer opens the file's role on the app's own gate
    let majority = ownhealth_core::access::majority(&mut *conn, ctx.reviewer_permission.profile.household_id).await?;
    let reviewer_gate =
        ownhealth_genome::gate_for(ctx.reviewer_permission, "ui", ownhealth_core::access::today(), majority)?;
    if asset_withheld(&c.role, &reviewer_gate).is_some() {
        return Err(v2::scope_missing().into());
    }
    let profile_id = ctx.proposer.permission.profile.id;
    let lineage = c.lineage.ok_or_else(v2::bad_input)?;
    gd::lock_current(&mut *conn, profile_id, lineage).await?;
    let writer = proposal_writer(ctx);
    match (c.target, c.asset) {
        (Some(target), None) => {
            let reason = change.draft.reason.as_deref().unwrap_or_default();
            gd::retract_asset(&mut *conn, profile_id, target.id, reason).await?;
            Ok(AppliedChange {
                ids: vec![target.id],
                src_ids: vec![target.src_id],
            })
        }
        (None, Some(mut asset)) => {
            // bytes OwnHealth already holds for the profile make the file managed, as in a manifest
            if let (Some(sha), Some(_)) = (asset.sha256.clone(), asset.byte_size)
                && let Some((document, dataset)) = gd::managed_holder(&mut *conn, profile_id, &sha).await?
            {
                asset.document_id = document;
                asset.dataset = dataset.map(|(id, file)| (id, file.to_string()));
            }
            let src = create_proposal_src(&mut *conn, &writer, profile_id).await?;
            let id = gd::add_asset(&mut *conn, profile_id, lineage, &asset, &src).await?;
            Ok(AppliedChange {
                ids: vec![id],
                src_ids: vec![src],
            })
        }
        _ => Err(v2::bad_input().into()),
    }
}

async fn create_proposal_src(conn: &mut PgConnection, writer: &Writer, profile_id: Uuid) -> ToolResult<String> {
    Ok(ownhealth_core::provenance::create_src(
        conn,
        &ownhealth_core::provenance::SrcIn {
            actor_kind: writer.actor_kind.into(),
            actor_id: writer.actor_id,
            profile_id: Some(profile_id),
            import_ref: Some(writer.import_ref.clone()),
            ..ownhealth_core::provenance::SrcIn::new(writer.src_kind)
        },
    )
    .await?)
}

pub static ASSET_DOMAIN: ChangeDomain = ChangeDomain {
    kind: "genome_asset",
    available: may_write,
    action: |_| "write",
    fields_schema: asset_fields_schema,
    authorize: |conn, ctx, draft| {
        Box::pin(async move {
            prepare_asset(conn, ctx, draft).await?;
            Ok(())
        })
    },
    prepare: |conn, ctx, draft| {
        Box::pin(async move {
            let c = prepare_asset(conn, ctx, &draft).await?;
            Ok(PreparedChange {
                payload: McpChange {
                    draft,
                    category: "read:genome".into(),
                    sensitive: role_class(&c.role) == RoleClass::Interpretive,
                    manage: true,
                    checks: Vec::new(),
                    previous_fields: c.before,
                    next_fields: None,
                    required_documents: Vec::new(),
                },
                document: None,
                sources: Vec::new(),
            })
        })
    },
    apply: |conn, ctx, change| Box::pin(async move { apply_asset(conn, ctx, change).await }),
};
