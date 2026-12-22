//! Discover the originals a token can read, then filter and page that visible catalogue.

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::access::{live_mcp_principal, lock_own_permission, lock_profile_for_share};
use ownhealth_core::documents::{CYCLE_DOC_TYPE, DOC_TYPES, scope_sql, sensitive_document_sql};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{Answer, Call, Keyset, ToolResult, ToolSpec, observations::doc_handle};
use crate::{envelope::ToolError, v2_contract as v2};

// Genome originals require a stepped-up browser session.
const SCOPES: &[&str] = &["read:records", "read:labs", "read:wearables"];

fn schema() -> Value {
    let mut properties = v2::collection_properties();
    // A cycle file is never listed to a token (it needs both read scopes from one grant, which no
    // tool scope list names), so the filter does not offer it either.
    let mut types: Vec<&str> = DOC_TYPES.iter().copied().filter(|t| *t != CYCLE_DOC_TYPE).collect();
    types.push("unclassified");
    properties.extend([
        ("profile".into(), v2::id_schema()),
        ("doc_type".into(), json!({"enum": types})),
        (
            "query".into(),
            json!({
                "type": "string", "minLength": 1, "maxLength": 200,
                "description": "Find text in the title or filename using full identity mode."
            }),
        ),
        (
            "from".into(),
            json!({"type": "string", "format": "date", "description": "First report or collection day, inclusive."}),
        ),
        (
            "to".into(),
            json!({"type": "string", "format": "date", "description": "Last report or collection day, inclusive."}),
        ),
    ]);
    json!({"type": "object", "properties": properties, "required": ["profile"], "additionalProperties": false})
}

pub static SPEC: ToolSpec = ToolSpec {
    name: "list_documents",
    title: "Find original documents",
    description: "List active originals on one profile, newest added first. Filter by document type, report or \
                  collection day, or title and filename in full identity mode. Facet counts include only matching \
                  documents you can read. Use next_cursor for more results or doc_id with get_document_page \
                  when you have page access.",
    input_schema: schema,
    any_scope: SCOPES,
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

#[derive(serde::Deserialize)]
struct Row {
    id: Uuid,
    doc_type: String,
    access_scope: String,
    collected_at: Option<DateTime<Utc>>,
    evidence_date: Option<NaiveDate>,
    created_at: DateTime<Utc>,
    mime: String,
    title: Option<String>,
    filename: Option<String>,
}

fn key(row: &Value) -> Value {
    row["key"].clone()
}

fn hide_page_key(mut data: Map<String, Value>) -> Map<String, Value> {
    if let Some(Value::Array(rows)) = data.get_mut("documents") {
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            row.shift_remove("key");
        }
    }
    data
}

fn bad_dates() -> ToolError {
    ToolError::fix(
        "bad_input",
        "from and to must be dates in YYYY-MM-DD order.",
        "Use the earlier date in from.",
    )
}

pub async fn list(call: &mut Call<'_>) -> ToolResult<Answer> {
    let profile = call.profile_id()?;
    let token_id = call.principal.token_id.ok_or_else(v2::scope_missing)?;
    // the profile before the token and the account, as a closure of the login takes them
    lock_profile_for_share(call.conn, profile).await?;
    let principal = live_mcp_principal(call.conn, token_id)
        .await?
        .ok_or_else(v2::scope_missing)?;
    let perm = lock_own_permission(call.conn, &principal, profile)
        .await
        .map_err(|error| match error {
            ownhealth_core::Error::AccessDenied { .. } | ownhealth_core::Error::NotFound(_) => {
                v2::profile_not_granted().into()
            }
            other => super::Fail::from(other),
        })?;
    if !SPEC.visible(&perm.own_scopes) {
        return Err(v2::scope_missing().into());
    }
    let scopes: Vec<_> = SCOPES.iter().copied().filter(|scope| perm.has(scope)).collect();
    let sensitive: Vec<_> = scopes
        .iter()
        .copied()
        .filter(|scope| perm.may_read_sensitive(scope))
        .collect();
    let query = call.arg_str("query").map(str::trim).map(str::to_owned);
    let full = call.mode == "full";
    if query
        .as_ref()
        .is_some_and(|q| !full || q.is_empty() || q.contains('\0'))
    {
        return Err(ToolError::fix(
            "bad_input",
            "query needs non-empty text and full identity mode.",
            "Omit query to browse by type or date.",
        )
        .into());
    }
    let day = |key| {
        call.arg_str(key)
            .map(|s| v2::date(s).ok_or_else(|| super::Fail::from(bad_dates())))
            .transpose()
    };
    let (from, to) = (day("from")?, day("to")?);
    if from.zip(to).is_some_and(|(start, end)| start > end) {
        return Err(bad_dates().into());
    }
    let doc_type = call.arg_str("doc_type").map(str::to_owned);
    let after = call
        .inner_cursor
        .clone()
        .map(serde_json::from_value::<(DateTime<Utc>, Uuid)>)
        .transpose()
        .map_err(|_| v2::bad_cursor())?;
    let (after_created, after_id) = after.unzip();
    let limit = v2::collection_limit(&call.args);
    let scope = scope_sql();
    let private = sensitive_document_sql("d.id");
    // Materialize the visible, filtered catalogue once so page and facets share a snapshot.
    // The server selects titles and filenames only in full identity mode.
    let sql = format!(
        "with visible as materialized (
            select d.id, coalesce(d.doc_type, 'unclassified') as doc_type, category.access_scope,
                   d.collected_at, dates.evidence_date, d.created_at, d.mime,
                   case when $4 then left(d.title, 500) end as title,
                   case when $4 then left(d.filename, 255) end as filename
            from document d
            cross join lateral (select {scope} as access_scope) category
            cross join lateral (select coalesce(d.report_date, (d.collected_at at time zone 'UTC')::date,
                                                              (d.reported_at at time zone 'UTC')::date)
                                       as evidence_date) dates
            where d.profile_id = $1 and d.status = 'active' and d.created_at <= $5
              and category.access_scope = any($2) and (category.access_scope = any($3) or not {private})
              and ($6::text is null or coalesce(d.doc_type, 'unclassified') = $6)
              and ($7::text is null or strpos(lower(d.title), lower($7)) > 0 or strpos(lower(d.filename), lower($7)) > 0)
              and ($8::date is null or dates.evidence_date >= $8)
              and ($9::date is null or dates.evidence_date <= $9)
              and not exists (select 1 from wearable_derivation wd where wd.document_id = d.id
                   and (wd.profile_id <> d.profile_id or not (wd.providers <@ $13::text[])))
         ), page as (
            select * from visible where $10::timestamptz is null or (created_at, id) < ($10, $11::uuid)
            order by created_at desc, id desc limit $12
         )
         select coalesce((select jsonb_agg(to_jsonb(page) order by created_at desc, id desc) from page), '[]'),
                (select jsonb_build_object(
                    'by_type', coalesce((select jsonb_agg(to_jsonb(t) order by doc_type)
                         from (select doc_type, count(*) from visible group by doc_type) t), '[]'),
                    'by_category', coalesce((select jsonb_agg(to_jsonb(c) order by access_scope)
                         from (select access_scope, count(*) from visible group by access_scope) c), '[]')
                ))"
    );
    let (rows, facets): (sqlx::types::Json<Vec<Row>>, Value) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(profile)
        .bind(&scopes)
        .bind(&sensitive)
        .bind(full)
        .bind(call.as_of.at_utc())
        .bind(doc_type)
        .bind(query)
        .bind(from)
        .bind(to)
        .bind(after_created)
        .bind(after_id)
        .bind(limit as i64 + 1)
        .bind(ownhealth_core::providers::served_providers())
        .fetch_one(&mut *call.conn)
        .await?;
    let more = rows.0.len() > limit;
    let mut documents = Vec::new();
    let mut handles = Vec::new();
    for row in rows.0.into_iter().take(limit) {
        let handle = doc_handle(row.id, row.collected_at.filter(|_| full));
        documents.push(json!({
            "doc_id": handle, "doc_type": row.doc_type, "category": row.access_scope, "mime": row.mime,
            "evidence_date": row.evidence_date,
            "title": untrusted(row.title.as_deref(), "document_metadata")?,
            "filename": untrusted(row.filename.as_deref(), "document_metadata")?,
            "key": [row.created_at, row.id]
        }));
        handles.push((handle, row.id));
    }
    let mut answer = Answer::new(Map::from_iter([
        ("documents".into(), json!(documents)),
        ("facets".into(), facets),
    ]));
    answer.prune = false;
    answer.pageable = Some("documents");
    answer.keyset = Some(Keyset { more, key });
    answer.finalize = Some(hide_page_key);
    answer.audit_record_handles = handles;
    Ok(answer)
}
