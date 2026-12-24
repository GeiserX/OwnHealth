//! Clinical record versions and structured observations on the v2 read and review surfaces.

mod changes;

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{NaiveDate, SecondsFormat};
use ownhealth_core::access::{Permission, Principal};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::notes::{SourceUse, open_attachments};
use ownhealth_core::observations::{Observation, category_scope, list_observation_versions};
use ownhealth_core::records::{editable_fields, list_record_versions, visible_labels_at};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Answer, Call, Keyset, ToolResult, ToolSpec, source};
use crate::gate::{self, Why, Withheld};
use crate::v2_contract as v2;

pub(super) use changes::{ADD_REQUIRED, DOMAINS, label_documents_for_approval};

const CLINICAL_SCOPE: &str = "read:records";
const OBSERVATION_SCOPES: &[&str] = &["read:labs", "read:vitals", "read:wearables"];
const KINDS: &[&str] = &[
    "condition",
    "medication",
    "allergy",
    "immunization",
    "procedure",
    "visit",
    "observation",
    "appointment",
    "supplement_plan",
];

/// Every kind `list_records` reads: the clinical kinds, then the health log kinds.
fn all_kinds() -> Vec<&'static str> {
    KINDS.iter().copied().chain(super::health_log::kinds()).collect()
}

pub static SPEC: ToolSpec = ToolSpec {
    name: "list_records",
    title: "Clinical records",
    description: "List or read clinical records, observations, appointments, supplement plans and health log records (doses taken or skipped) with their revisions and source citations. \
Each record has the id and version that propose_change takes. For observations, query and loinc narrow the list.",
    input_schema,
    any_scope: &[CLINICAL_SCOPE, "read:labs", "read:vitals", "read:wearables"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

fn input_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.extend([
        ("profile".into(), v2::id_schema()),
        ("kind".into(), json!({"type": "string", "enum": all_kinds()})),
        ("id".into(), v2::id_schema()),
        ("from".into(), json!({"type": "string", "format": "date"})),
        ("to".into(), json!({"type": "string", "format": "date"})),
        (
            "lifecycle".into(),
            json!({"enum": ["current", "history", "all"], "default": "current"}),
        ),
        (
            "query".into(),
            json!({"type": "string", "minLength": 1, "maxLength": 200,
                   "description": "kind observation only: keep rows whose printed name or analyte group contains this text (any case)."}),
        ),
        (
            "loinc".into(),
            json!({"type": "string", "pattern": v2::LOINC_PATTERN,
                   "description": "kind observation only: keep rows with this LOINC code (13457-7 or LOINC:13457-7)."}),
        ),
    ]);
    json!({
        "type": "object",
        "required": ["profile", "kind"],
        "properties": properties,
        "additionalProperties": false,
    })
}

pub fn data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["kind", "records"],
        "properties": {
            "kind": {"enum": all_kinds()},
            "records": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["id", "version", "lifecycle", "recorded_at", "fields", "src"],
                    "properties": {
                        "id": v2::id_schema(),
                        "version": v2::version_schema(),
                        "lifecycle": {"enum": ["current", "superseded", "retracted"]},
                        "effective_at": {"type": "string"},
                        "recorded_at": {"type": "string"},
                        "fields": {"type": "object"},
                        "src": v2::src_schema(),
                        "corroborating_sources": {"type": "array", "items": v2::src_schema()},
                        "based_on": {"type": "array", "items": v2::src_schema()},
                    },
                    "additionalProperties": false,
                },
            },
        },
        "additionalProperties": false,
    })
}

fn unknown() -> crate::envelope::ToolError {
    crate::envelope::ToolError::fix(
        "unknown",
        "This record or source is unavailable.",
        "Use a record or source this token can read.",
    )
}

fn observation_access(perm: &Permission) -> bool {
    OBSERVATION_SCOPES.iter().any(|scope| perm.has(scope))
}

fn wire_category(category: &str) -> &'static str {
    match category_scope(category) {
        "read:vitals" => "vital",
        "read:wearables" => "wearable",
        _ => "lab",
    }
}

fn text_field(value: &Value, origin: &str) -> ToolResult<Value> {
    if let Some(text) = value.as_str() {
        return Ok(untrusted(Some(text), origin)?);
    }
    Ok(value.clone())
}

fn clinical_fields(kind: &str, row: &Map<String, Value>, origin: &str) -> ToolResult<Map<String, Value>> {
    let mut fields = Map::new();
    for key in editable_fields(kind)? {
        let Some(value) = row.get(key) else { continue };
        let shown = match key {
            "effective_at" => continue, // Common row metadata.
            "clinical_status"
                if !value.as_str().is_some_and(|status| {
                    let statuses = if kind == "condition" {
                        ownhealth_core::records::CONDITION_STATUSES
                    } else {
                        ownhealth_core::records::ALLERGY_STATUSES
                    };
                    statuses.contains(&status)
                }) =>
            {
                text_field(value, origin)?
            }
            "verification_status"
                if kind == "allergy"
                    && !value
                        .as_str()
                        .is_some_and(|status| ownhealth_core::fhir::ALLERGY_VERIFICATION.contains(&status)) =>
            {
                text_field(value, origin)?
            }
            "kind"
            | "clinical_status"
            | "verification_status"
            | "med_status"
            | "criticality"
            | "decision"
            | "visit_status"
            | "sensitivity"
            | "dose_number"
            | "period_start"
            | "period_end"
            | "onset"
            | "abatement"
            | "started"
            | "stopped"
            | "decision_on"
            | "occurred"
            | "performed" => value.clone(),
            "codes" if value.is_array() => {
                let codes = value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|code| {
                        code.as_object()
                            .into_iter()
                            .flatten()
                            .filter(|(name, _)| matches!(name.as_str(), "system" | "code" | "display"))
                            .map(|(name, value)| Ok((name.clone(), text_field(value, origin)?)))
                            .collect::<ToolResult<Map<_, _>>>()
                            .map(Value::Object)
                    })
                    .collect::<ToolResult<Vec<_>>>()?;
                json!(codes)
            }
            _ => text_field(value, origin)?,
        };
        if !shown.is_null() || key == "performed" {
            fields.insert(key.into(), shown);
        }
    }
    Ok(fields)
}

fn observation_timing(row: &Observation) -> Value {
    row.effective_at_with_offset().map_or_else(
        || json!({"date": row.local_date()}),
        |instant| json!({"effective_at": instant}),
    )
}

fn observation_fields(row: &Observation, origin: &str) -> ToolResult<Value> {
    let mut fields = json!({
        "name": untrusted(Some(&row.printed_name), origin)?,
        "value": untrusted(Some(&row.printed_value), origin)?,
        "category": wire_category(&row.category),
        "timing": observation_timing(row),
    });
    for (key, text) in [
        ("unit", row.printed_unit.as_deref()),
        ("loinc", row.loinc.as_deref()),
        ("value_code", row.value_code.as_deref()),
    ] {
        if let Some(text) = text {
            fields[key] = untrusted(Some(text), origin)?;
        }
    }
    if let Some(value) = row.value_canonical {
        fields["value_canonical"] = json!(value.to_string());
    }
    if let Some(unit) = &row.unit_canonical {
        fields["unit_canonical"] = json!(unit);
    }
    Ok(fields)
}

#[derive(sqlx::FromRow)]
struct RecordSource {
    id: String,
    kind: String,
    document_id: Option<Uuid>,
    import_ref: Option<String>,
}

async fn sources(conn: &mut PgConnection, ids: &[String]) -> ownhealth_core::Result<HashMap<String, RecordSource>> {
    let rows =
        sqlx::query_as::<_, RecordSource>("select id, kind, document_id, import_ref from src where id = any($1)")
            .bind(ids)
            .fetch_all(conn)
            .await?;
    Ok(rows.into_iter().map(|row| (row.id.clone(), row)).collect())
}

async fn document_provider_visible(conn: &mut PgConnection, document_id: Uuid) -> ownhealth_core::Result<bool> {
    let document: Option<(bool, Option<String>)> = sqlx::query_as(
        "select coalesce(doc_type = 'wearables' or flags ? 'cgm_csv', false),          coalesce(flags #>> '{cgm_csv,vendor}', flags->>'provider',          case when flags ? 'fit' then 'fit' when flags ? 'gadgetbridge' then 'gadgetbridge' end)          from document where id = $1",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((wearable, provider)) = document else {
        return Ok(false);
    };
    if !wearable {
        return Ok(true);
    }
    if provider
        .as_deref()
        .is_some_and(|provider| !ownhealth_core::providers::served(provider))
    {
        return Ok(false);
    }
    let providers: Vec<String> = sqlx::query_scalar(
        "select s.provider from wearable_sample w join wearable_source s on s.id = w.source_id
         where w.document_id = $1
         union select unnest(providers) from wearable_derivation where document_id = $1",
    )
    .bind(document_id)
    .fetch_all(conn)
    .await?;
    Ok((provider.is_some() || !providers.is_empty()) && providers.iter().all(|p| ownhealth_core::providers::served(p)))
}

pub(crate) async fn document_visible(
    conn: &mut PgConnection,
    perm: &Permission,
    document_id: Uuid,
) -> ownhealth_core::Result<bool> {
    Ok(
        ownhealth_core::documents::file_opens(&mut *conn, perm, document_id).await?
            && document_provider_visible(conn, document_id).await?,
    )
}

fn source_provider_visible(source: &RecordSource, device: bool, document_id: Option<Uuid>) -> bool {
    if source.kind == "apple_health" {
        return ownhealth_core::providers::served("apple_health");
    }
    if source.kind != "device" && !device {
        return true;
    }
    match source
        .import_ref
        .as_deref()
        .and_then(|reference| reference.split([':', '#', '/']).next())
    {
        Some(provider) if ownhealth_core::providers::policy().providers.contains_key(provider) => {
            ownhealth_core::providers::served(provider)
        }
        _ => document_id.is_some(),
    }
}

struct RecordView {
    id: Uuid,
    src: String,
    row: Value,
}

impl RecordView {
    fn new(id: Uuid, src: String, row: Value) -> Self {
        Self { id, src, row }
    }
}

fn sort_key(row: &Value) -> (&str, &str) {
    (
        row["recorded_at"].as_str().unwrap_or_default(),
        row["id"].as_str().unwrap_or_default(),
    )
}

fn key(row: &Value) -> Value {
    json!([row["recorded_at"], row["id"]])
}

fn handle(secret: &str, principal: &Principal, kind: &str, id: Uuid) -> String {
    v2::record_handle(secret, principal, kind, id)
}

fn field_date(value: Option<&Value>) -> Option<NaiveDate> {
    let text = value?.as_str()?;
    v2::date(text).or_else(|| v2::instant(text).map(|time| time.date_naive()))
}

/// The request's id, lifecycle, date and cursor filters for record versions.
struct Filter {
    wanted: Option<String>,
    lifecycle: String,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    after: Option<(String, String)>,
    /// Observations only: the lowercased text of `query`.
    query: Option<String>,
    /// Observations only: the LOINC code as stored (`13457-7`).
    loinc: Option<String>,
}

impl Filter {
    /// The `query` and `loinc` filters of an observation. The query never matches the lab part of
    /// an analyte group (`ldl_c@labnorte`), which a reader may not be allowed to see.
    fn matches_observation(&self, row: &Observation) -> bool {
        let group = row.alias_group.split('@').next().unwrap_or_default();
        self.loinc
            .as_deref()
            .is_none_or(|code| row.loinc.as_deref().and_then(v2::loinc).as_deref() == Some(code))
            && self
                .query
                .as_deref()
                .is_none_or(|q| row.printed_name.to_lowercase().contains(q) || group.to_lowercase().contains(q))
    }

    fn keeps(&self, id: &str, recorded: &str, current: bool, date: Option<NaiveDate>) -> bool {
        self.selects(id, current, date) && self.follows(id, recorded)
    }

    /// The id, lifecycle and date filters, which do not need the stored timestamp.
    fn selects(&self, id: &str, current: bool, date: Option<NaiveDate>) -> bool {
        self.wanted.as_deref().is_none_or(|wanted| wanted == id)
            && (self.lifecycle == "all" || (self.lifecycle == "current") == current)
            && self.from.is_none_or(|from| date.is_some_and(|date| date >= from))
            && self.to.is_none_or(|to| date.is_some_and(|date| date <= to))
    }

    /// The cursor filter: the row sorts after the previous page's last row.
    fn follows(&self, id: &str, recorded: &str) -> bool {
        self.after.as_ref().is_none_or(|(after_when, after_id)| {
            recorded < after_when.as_str() || (recorded == after_when.as_str() && id > after_id.as_str())
        })
    }
}

// Compute the gate over every version at the snapshot so request filters cannot narrow
// the withheld counts. Only selected rows and countable refusals need the document/provider check.
async fn record_source_refusals(
    call: &mut Call<'_>,
    perm: &Permission,
    ids: Vec<String>,
) -> ToolResult<HashMap<String, Why>> {
    let policy = call.gate()?;
    Ok(gate::hidden_v2_reasons(call.conn, perm, policy, &ids, None, None).await?)
}

async fn clinical_views(
    call: &mut Call<'_>,
    kind: &str,
    perm: &Permission,
    filter: &Filter,
    withheld: &mut Withheld,
) -> ToolResult<Vec<RecordView>> {
    let rows = list_record_versions(
        &mut *call.conn,
        kind,
        perm.profile.id,
        call.as_of.at_utc(),
        perm.may_read_sensitive(CLINICAL_SCOPE),
        VersionView::All,
    )
    .await?;
    let ids = rows
        .iter()
        .filter_map(|row| row["src_id"].as_str().map(str::to_owned))
        .collect();
    let hidden = record_source_refusals(call, perm, ids).await?;
    let secret = &call.rt.settings.secret_key;
    let effective_field = match kind {
        "condition" => "onset",
        "medication" => "started",
        "immunization" => "occurred",
        "procedure" => "performed",
        "visit" => "period_start",
        _ => "effective_at",
    };
    let mut candidates = Vec::new();
    for row in rows {
        let Some(src_id) = row["src_id"].as_str() else { continue };
        let refusal = hidden.get(src_id);
        if refusal == Some(&Why::Foreign) {
            continue;
        }
        let id = serde_json::from_value(row["id"].clone()).map_err(ownhealth_core::Error::from)?;
        let shown = handle(secret, call.principal, kind, id);
        let recorded = row["recorded_at"].as_str().and_then(v2::instant);
        let date = field_date(row.get(effective_field))
            .or_else(|| field_date(row.get("effective_at")))
            .or_else(|| recorded.filter(|_| kind != "procedure").map(|time| time.date_naive()));
        let recorded = recorded.map(|time| time.to_rfc3339_opts(SecondsFormat::Micros, true));
        // A malformed timestamp can fail the request only for a row the id, lifecycle and date
        // filters select and whose source passes visibility. Such a row has no cursor position,
        // so the cursor never skips it: every page that selects it fails rather than drop it.
        let current = row["status"] == "current";
        if refusal.is_some()
            || (filter.selects(&shown, current, date)
                && recorded.as_deref().is_none_or(|time| filter.follows(&shown, time)))
        {
            candidates.push((row, id, shown, recorded));
        }
    }
    let src_ids: Vec<_> = candidates
        .iter()
        .filter_map(|(row, ..)| row["src_id"].as_str().map(str::to_owned))
        .collect();
    let sources = sources(call.conn, &src_ids).await?;
    let mut views = Vec::with_capacity(candidates.len());
    let mut docs = HashMap::new();
    for (row, id, shown, recorded) in candidates {
        let Some(src) = row["src_id"].as_str().and_then(|id| sources.get(id)) else {
            continue;
        };
        if !visible_source_doc(call.conn, Some(perm), src.document_id, &mut docs).await?
            || !source_provider_visible(src, false, src.document_id)
        {
            continue;
        }
        if let Some(why) = hidden.get(&src.id) {
            withheld.record(why);
            continue;
        }
        let recorded =
            recorded.ok_or_else(|| ownhealth_core::Error::Invalid("Invalid stored record timestamp".into()))?;
        let mut view = json!({
            "id": shown,
            "version": v2::record_version(secret, call.principal, kind, id),
            "lifecycle": row["status"],
            "recorded_at": recorded,
            "fields": clinical_fields(kind, &row, source::origin_for_kind(Some(&src.kind)))?,
            "src": src.id,
        });
        if !row["effective_at"].is_null() {
            view["effective_at"] = row["effective_at"].clone();
        }
        if let Some(document) = src.document_id {
            view["fields"]["document_id"] = json!(handle(secret, call.principal, "document", document));
        }
        views.push(RecordView::new(id, src.id.clone(), view));
    }
    Ok(views)
}

async fn visible_source_doc(
    conn: &mut PgConnection,
    file_permission: Option<&Permission>,
    id: Option<Uuid>,
    cache: &mut HashMap<Uuid, bool>,
) -> ownhealth_core::Result<bool> {
    let Some(id) = id else { return Ok(true) };
    if let Some(visible) = cache.get(&id) {
        return Ok(*visible);
    }
    let visible = match file_permission {
        Some(perm) => document_visible(conn, perm, id).await?,
        None => document_provider_visible(conn, id).await?,
    };
    cache.insert(id, visible);
    Ok(visible)
}

async fn observation_views(
    call: &mut Call<'_>,
    perm: &Permission,
    filter: &Filter,
    withheld: &mut Withheld,
) -> ToolResult<Vec<RecordView>> {
    let rows = list_observation_versions(call.conn, perm, call.as_of.at_utc(), VersionView::All).await?;
    let hidden = record_source_refusals(call, perm, rows.iter().map(|row| row.src_id.clone()).collect()).await?;
    let secret = &call.rt.settings.secret_key;
    let rows: Vec<_> = rows
        .into_iter()
        .filter_map(|row| {
            let shown = handle(secret, call.principal, "observation", row.id);
            let recorded = row.recorded_at.to_rfc3339_opts(SecondsFormat::Micros, true);
            let check_source = match hidden.get(&row.src_id) {
                Some(Why::Foreign) => false,
                Some(_) => true,
                None => {
                    filter.keeps(&shown, &recorded, row.status == "current", Some(row.local_date()))
                        && filter.matches_observation(&row)
                }
            };
            check_source.then_some((row, shown, recorded))
        })
        .collect();
    let ids: Vec<_> = rows.iter().map(|(row, ..)| row.src_id.clone()).collect();
    let sources = sources(call.conn, &ids).await?;
    let mut views = Vec::with_capacity(rows.len());
    let visible = visible_source_ids(call.conn, perm, &ids, &sources, SourceDocumentGate::File).await?;
    for (row, shown, recorded) in rows {
        let Some(src) = sources.get(&row.src_id) else { continue };
        if !visible.contains(&row.src_id) {
            continue;
        }
        if let Some(why) = hidden.get(&row.src_id) {
            withheld.record(why);
            continue;
        }
        let mut view = json!({
            "id": shown,
            "version": v2::record_version(secret, call.principal, "observation", row.id),
            "lifecycle": row.status,
            "recorded_at": recorded,
            "fields": observation_fields(&row, source::origin_for_kind(Some(&src.kind)))?,
            "src": row.src_id,
        });
        if let Some(time) = row.effective_at_with_offset() {
            view["effective_at"] = json!(time);
        }
        if let Some(document) = row.document_id.or(src.document_id) {
            view["fields"]["document_id"] = json!(handle(secret, call.principal, "document", document));
        }
        views.push(RecordView::new(row.id, row.src_id, view));
    }
    Ok(views)
}

#[derive(sqlx::FromRow)]
struct LinkedNote {
    id: Uuid,
    kind: String,
    attach_to: String,
    body: String,
    author_kind: String,
    src_id: String,
}

async fn add_links(
    call: &mut Call<'_>,
    perm: &Permission,
    kind: &str,
    records: &mut [Value],
    backing: &HashMap<String, (Uuid, String)>,
) -> ToolResult<()> {
    let secret = &call.rt.settings.secret_key;
    if kind == "medication" {
        let ids: Vec<_> = records
            .iter()
            .filter_map(|row| backing.get(row["id"].as_str()?))
            .map(|row| row.0)
            .collect();
        let labels: HashMap<_, _> = visible_labels_at(call.conn, perm, &ids, call.as_of.at_utc())
            .await?
            .into_iter()
            .collect();
        for row in records.iter_mut() {
            let Some((id, _)) = row["id"].as_str().and_then(|id| backing.get(id)) else {
                continue;
            };
            let mut handles = Vec::new();
            for &doc in labels.get(id).into_iter().flatten() {
                if document_provider_visible(call.conn, doc).await? {
                    handles.push(handle(secret, call.principal, "document", doc));
                }
            }
            if !handles.is_empty() {
                row["fields"]["label_document_ids"] = json!(handles);
            }
        }
    }
    if !perm.has("read:summary") || records.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = records
        .iter()
        .filter_map(|row| backing.get(row["id"].as_str()?))
        .map(|row| &row.1)
        .collect();
    let mut notes = sqlx::query_as::<_, LinkedNote>(
        "select id, kind, attach_to, body, author_kind, src_id from note \
         where profile_id = $1 and attach_to = any($2) and src_id is not null and status = 'current' \
         and recorded_at <= $3 and ($4 or sensitivity = '{}') order by recorded_at desc, id",
    )
    .bind(perm.profile.id)
    .bind(&ids)
    .bind(call.as_of.at_utc())
    .bind(perm.may_read_sensitive("read:summary"))
    .fetch_all(&mut *call.conn)
    .await?;
    let note_sources: Vec<_> = notes.iter().map(|note| note.src_id.clone()).collect();
    let policy = call.gate()?;
    let visible = visible_note_source_ids(call.conn, perm, policy, &note_sources).await?;
    // an older version of a record shows its notes only while the newest one opens too
    let attached: Vec<&str> = notes
        .iter()
        .map(|note| note.attach_to.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let gate = super::notes::RecordSources(perm);
    let open = open_attachments(call.conn, perm, &gate, &attached, SourceUse::Read).await?;
    notes.retain(|note| visible.contains(&note.src_id) && open.contains(&note.attach_to));
    for row in records {
        let Some(src) = row["src"].as_str() else { continue };
        let linked: Vec<_> = notes.iter().filter(|note| note.attach_to == src).collect();
        // the note a note correction replaces (changes.rs `shown_note`): the newest journal note;
        // notes of other kinds are listed in note_ids only
        if kind == "observation"
            && let Some(note) = linked.iter().find(|note| note.kind == "journal")
        {
            let origin = match note.author_kind.as_str() {
                "agent" => "agent_note",
                "person" => "person_note",
                _ => "fhir_note",
            };
            row["fields"]["note"] = untrusted(Some(&note.body), origin)?;
            row["fields"]["note_id"] = json!(handle(secret, call.principal, "note", note.id));
        }
        let handles: Vec<_> = linked
            .into_iter()
            .map(|note| handle(secret, call.principal, "note", note.id))
            .collect();
        if !handles.is_empty() {
            row["fields"]["note_ids"] = json!(handles);
        }
    }
    Ok(())
}

pub(super) async fn add_corroborating<T>(
    call: &mut Call<'_>,
    perm: &Permission,
    records: &mut [Value],
    backing: &HashMap<String, (Uuid, T)>,
) -> ToolResult<()> {
    let id_for = |row: &Value| backing.get(row["id"].as_str()?).map(|(id, _)| *id);
    let ids: Vec<_> = records.iter().filter_map(id_for).collect();
    let sources = ownhealth_core::archive::visible_corroborations(call.conn, perm, &ids, call.as_of.at_utc()).await?;
    for row in records {
        if let Some(sources) = id_for(row).and_then(|id| sources.get(&id)) {
            row["corroborating_sources"] = json!(sources);
        }
    }
    Ok(())
}

pub async fn list_records(call: &mut Call<'_>) -> ToolResult<Answer> {
    for key in ["query", "loinc"] {
        if call.arg_str("kind") != Some("observation") && call.args.contains_key(key) {
            return Err(v2::bad_input_at(key, "is a filter of kind observation only", None).into());
        }
    }
    if let Some(spec) = call.arg_str("kind").and_then(ownhealth_core::health_log::kind) {
        if !call.perm()?.has(CLINICAL_SCOPE) {
            return Err(v2::scope_missing().into());
        }
        return super::health_log::list(call, spec).await;
    }
    match call.arg_str("kind") {
        Some("appointment" | "supplement_plan") if !call.perm()?.has(CLINICAL_SCOPE) => {
            return Err(v2::scope_missing_on(call.perm()?, &[CLINICAL_SCOPE]).into());
        }
        Some("appointment") => return super::care_plans::list_appointments(call).await,
        Some("supplement_plan") => return super::care_plans::list_supplement_plans(call).await,
        _ => {}
    }
    let date_arg = |name| {
        call.arg_str(name)
            .map(|value| v2::date(value).ok_or_else(|| super::Fail::from(v2::bad_input())))
            .transpose()
    };
    let (from, to) = (date_arg("from")?, date_arg("to")?);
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
    let kind = KINDS
        .iter()
        .copied()
        .find(|kind| Some(*kind) == call.arg_str("kind"))
        .ok_or_else(v2::bad_input)?;
    let loinc = match call.arg_str("loinc") {
        Some(code) => Some(v2::loinc(code).ok_or_else(|| v2::bad_input_at("loinc", "is not a LOINC code", None))?),
        None => None,
    };
    let filter = Filter {
        wanted: call.arg_str("id").map(str::to_owned),
        lifecycle: call.arg_str("lifecycle").unwrap_or("current").to_owned(),
        from,
        to,
        after,
        query: call.arg_str("query").map(|q| q.trim().to_lowercase()),
        loinc,
    };
    let mut withheld = Withheld::default();
    let views = if kind == "observation" {
        if !observation_access(&perm) {
            return Err(v2::scope_missing_for(OBSERVATION_SCOPES, OBSERVATION_SCOPES, true).into());
        }
        observation_views(call, &perm, &filter, &mut withheld).await?
    } else {
        if !perm.has(CLINICAL_SCOPE) {
            return Err(v2::scope_missing_on(&perm, &[CLINICAL_SCOPE]).into());
        }
        clinical_views(call, kind, &perm, &filter, &mut withheld).await?
    };

    let mut backing = HashMap::new();
    let mut records = Vec::with_capacity(views.len());
    for view in views {
        if let Some(handle) = view.row["id"].as_str() {
            backing.insert(handle.to_owned(), (view.id, view.src));
            records.push(view.row);
        }
    }
    if filter.wanted.is_some() && records.is_empty() {
        return Err(unknown().into());
    }
    records.sort_unstable_by(|a, b| {
        let (a_when, a_id) = sort_key(a);
        let (b_when, b_id) = sort_key(b);
        b_when.cmp(a_when).then_with(|| a_id.cmp(b_id))
    });
    let limit = v2::collection_limit(&call.args);
    let more = records.len() > limit;
    records.truncate(limit);
    add_links(call, &perm, kind, &mut records, &backing).await?;
    add_corroborating(call, &perm, &mut records, &backing).await?;
    let audit = records
        .iter()
        .filter_map(|row| {
            let handle = row["id"].as_str()?;
            backing.get(handle).map(|(id, _)| (handle.to_owned(), *id))
        })
        .collect();

    let mut answer = Answer::new(Map::from_iter([
        ("kind".into(), json!(kind)),
        ("records".into(), json!(records)),
    ]));
    answer.pageable = Some("records");
    answer.keyset = Some(Keyset { more, key });
    answer.audit_record_handles = audit;
    answer.withheld = Some(Value::Object(withheld.as_map()));
    answer.prune = false;
    Ok(answer)
}

#[derive(sqlx::FromRow)]
struct RetainedObservationSource {
    root: String,
    source_id: String,
    document_id: Option<Uuid>,
    source_kind: String,
    supersedes: Option<Uuid>,
    kind: String,
    source_document: Option<Uuid>,
    import_ref: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) enum SourceDocumentGate {
    File,
    Provider,
}

async fn visible_source_ids(
    conn: &mut PgConnection,
    perm: &Permission,
    ids: &[String],
    sources: &HashMap<String, RecordSource>,
    document_gate: SourceDocumentGate,
) -> ownhealth_core::Result<HashSet<String>> {
    let file_permission = matches!(document_gate, SourceDocumentGate::File).then_some(perm);
    // A device correction can have its own proposal source and no document. The original
    // device provider still decides visibility, even after more than one correction.
    let retained = sqlx::query_as::<_, RetainedObservationSource>(
        "with recursive retained as ( \
           select o.src_id as root, o.src_id as source_id, o.document_id, o.source_kind, o.supersedes, \
                  s.kind, s.document_id as source_document, s.import_ref \
             from observation o join src s on s.id = o.src_id where o.src_id = any($1) and o.profile_id = $2 \
           union all \
           select r.root, o.src_id, o.document_id, o.source_kind, o.supersedes, s.kind, s.document_id, s.import_ref \
             from retained r join observation o on o.id = r.supersedes join src s on s.id = o.src_id \
            where o.profile_id = $2 and r.source_kind = 'device' and r.kind in ('agent_proposal', 'manual') \
         ) select * from retained",
    )
    .bind(ids)
    .bind(perm.profile.id)
    .fetch_all(&mut *conn)
    .await?;
    let mut visible = HashSet::new();
    let mut checked_docs = HashMap::new();
    for src in sources.values() {
        if source_provider_visible(src, false, src.document_id)
            && visible_source_doc(conn, file_permission, src.document_id, &mut checked_docs).await?
        {
            visible.insert(src.id.clone());
        }
    }
    for row in retained {
        if !visible.contains(&row.root) {
            continue;
        }
        let source = RecordSource {
            id: row.source_id,
            kind: row.kind,
            document_id: row.source_document,
            import_ref: row.import_ref,
        };
        let delegates = row.source_kind == "device"
            && matches!(source.kind.as_str(), "agent_proposal" | "manual")
            && row.supersedes.is_some();
        if (!delegates
            && !source_provider_visible(
                &source,
                row.source_kind == "device",
                row.document_id.or(source.document_id),
            ))
            || !visible_source_doc(conn, file_permission, source.document_id, &mut checked_docs).await?
            || !visible_source_doc(conn, file_permission, row.document_id, &mut checked_docs).await?
        {
            visible.remove(&row.root);
        }
    }
    Ok(visible)
}

async fn visible_note_source_ids(
    conn: &mut PgConnection,
    perm: &Permission,
    policy: crate::gate::GenomeGate,
    ids: &[String],
) -> ownhealth_core::Result<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let hidden = crate::gate::hidden_v2_reasons(conn, perm, policy, ids, None, None).await?;
    let allowed: Vec<_> = ids.iter().filter(|id| !hidden.contains_key(*id)).cloned().collect();
    let sources = sources(conn, &allowed).await?;
    visible_source_ids(conn, perm, &allowed, &sources, SourceDocumentGate::File).await
}

/// Sources readable through both the provider and file permission checks.
pub(crate) async fn visible_record_source_ids(
    conn: &mut PgConnection,
    perm: &Permission,
    ids: &[String],
) -> ownhealth_core::Result<HashSet<String>> {
    let sources = sources(conn, ids).await?;
    visible_source_ids(conn, perm, ids, &sources, SourceDocumentGate::File).await
}

/// Apply provider withholding to a citation or evidence submitted by handle.
pub(super) async fn providers_allow_sources(
    conn: &mut PgConnection,
    perm: &Permission,
    ids: &[String],
    document_gate: SourceDocumentGate,
) -> ownhealth_core::Result<bool> {
    let sources = sources(conn, ids).await?;
    let visible = visible_source_ids(conn, perm, ids, &sources, document_gate).await?;
    Ok(sources.keys().all(|id| visible.contains(id)))
}
