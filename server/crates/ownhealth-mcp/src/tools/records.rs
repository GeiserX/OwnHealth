//! The v2 procedure view and its proposal targets.

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{Answer, Call, Keyset, ToolResult, ToolSpec, source, visible_record_rows};
use crate::v2_contract as v2;

pub static SPEC: ToolSpec = ToolSpec {
    name: "list_records",
    title: "Clinical records",
    description: "List or read procedures, appointments, and supplement plans with their current revision and source citation.",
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
            "kind".into(),
            json!({"type": "string", "enum": ["procedure", "appointment", "supplement_plan"]}),
        ),
        ("id".into(), v2::id_schema()),
        ("from".into(), json!({"type": "string", "format": "date"})),
        ("to".into(), json!({"type": "string", "format": "date"})),
        (
            "lifecycle".into(),
            json!({"enum": ["current", "history", "all"], "default": "current"}),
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
            "kind": {"enum": ["procedure", "appointment", "supplement_plan"]},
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
                    },
                    "additionalProperties": false,
                },
            },
        },
        "additionalProperties": false,
    })
}

#[derive(sqlx::FromRow)]
struct ProcedureRow {
    id: Uuid,
    text: String,
    code_system: Option<String>,
    code: Option<String>,
    performed: Option<NaiveDate>,
    effective_at: Option<DateTime<Utc>>,
    recorded_at: DateTime<Utc>,
    lifecycle: String,
    sensitivity: Vec<String>,
    src_id: String,
    src_kind: String,
}

impl ProcedureRow {
    fn view(&self, handle: &str, version: String) -> ToolResult<Value> {
        let origin = source::origin_for_kind(Some(&self.src_kind));
        let mut fields = Map::from_iter([
            ("text".into(), untrusted(Some(&self.text), origin)?),
            ("performed".into(), json!(self.performed)),
            ("sensitivity".into(), json!(self.sensitivity)),
        ]);
        for (key, value) in [("code_system", &self.code_system), ("code", &self.code)] {
            if let Some(value) = value {
                fields.insert(key.into(), untrusted(Some(value), origin)?);
            }
        }
        let mut view = json!({
            "id": handle,
            "version": version,
            "lifecycle": self.lifecycle,
            "recorded_at": self.recorded_at.to_rfc3339_opts(SecondsFormat::Micros, true),
            "fields": fields,
            "src": self.src_id,
        });
        if let Some(time) = self.effective_at {
            view["effective_at"] = json!(time);
        }
        Ok(view)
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

pub async fn list_records(call: &mut Call<'_>) -> ToolResult<Answer> {
    match call.arg_str("kind") {
        Some("procedure") => list_procedures(call).await,
        Some("appointment") => super::care_plans::list_appointments(call).await,
        Some("supplement_plan") => super::care_plans::list_supplement_plans(call).await,
        _ => Err(v2::bad_input().into()),
    }
}

async fn list_procedures(call: &mut Call<'_>) -> ToolResult<Answer> {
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
    let perm = call.perm()?;
    let profile = perm.profile.id;
    let include_sensitive = perm.may_read_sensitive("read:records");
    let rows = sqlx::query_as::<_, ProcedureRow>(
        "select p.id, p.text, p.code_system, p.code, p.performed, p.effective_at, p.recorded_at, \
         case when p.superseded_at > $2 then 'current' else p.status end as lifecycle, \
         p.sensitivity, p.src_id, s.kind as src_kind \
         from procedure p join src s on s.id = p.src_id \
         where p.profile_id = $1 and p.recorded_at <= $2 and p.status <> 'provisional' \
         and ($3 or cardinality(p.sensitivity) = 0)",
    )
    .bind(profile)
    .bind(call.as_of.at_utc())
    .bind(include_sensitive)
    .fetch_all(&mut *call.conn)
    .await?;

    let secret = &call.rt.settings.secret_key;
    let mut records = Vec::with_capacity(rows.len());
    let mut backing = std::collections::HashMap::new();
    for row in rows {
        let handle = v2::record_handle(secret, call.principal, "procedure", row.id);
        let version = v2::record_version(secret, call.principal, "procedure", row.id);
        records.push(row.view(&handle, version)?);
        let date = row.performed.or_else(|| row.effective_at.map(|time| time.date_naive()));
        backing.insert(handle, (row.id, date));
    }
    let (mut records, withheld) = visible_record_rows(call, records).await?;
    let wanted = call.arg_str("id");
    let lifecycle = call.arg_str("lifecycle").unwrap_or("current");
    records.retain(|row| {
        let (when, id) = sort_key(row);
        let date = backing.get(id).and_then(|(_, date)| *date);
        wanted.is_none_or(|wanted| wanted == id)
            && (lifecycle == "all" || (lifecycle == "current") == (row["lifecycle"] == "current"))
            && from.is_none_or(|from| date.is_some_and(|date| date >= from))
            && to.is_none_or(|to| date.is_some_and(|date| date <= to))
            && after.as_ref().is_none_or(|(after_when, after_id)| {
                when < after_when.as_str() || (when == after_when.as_str() && id > after_id.as_str())
            })
    });
    if wanted.is_some() && records.is_empty() {
        return Err(crate::envelope::ToolError::fix(
            "unknown",
            "This record is unavailable.",
            "Use a record ID from list_records.",
        )
        .into());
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
        ("kind".into(), json!("procedure")),
        ("records".into(), json!(records)),
    ]));
    answer.pageable = Some("records");
    answer.keyset = Some(Keyset { more, key });
    answer.audit_record_handles = audit;
    answer.withheld = Some(Value::Object(withheld.as_map()));
    answer.prune = false;
    Ok(answer)
}
