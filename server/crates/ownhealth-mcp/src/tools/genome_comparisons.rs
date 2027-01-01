//! `list_genome_comparisons`: per-dataset ClinVar comparison coverage and visible ClinVar change
//! events (docs/design/mcp-v2.md lane G). Requires `read:genome`; events apply the same sensitivity
//! and minor gates as `get_genome_findings` and never expose raw genotypes.

use std::collections::{HashMap, HashSet};

use chrono::SecondsFormat;
use ownhealth_genome::clinvar::{DatasetComparison, list_dataset_comparisons, one_line_each};
use ownhealth_genome::forms::is_release;
use serde_json::{Map, Value, json};
use sqlx::AssertSqlSafe;
use uuid::Uuid;

use super::genome::code;
use super::{Answer, Call, Keyset, ToolResult, ToolSpec, visible_v2_rows};
use crate::envelope::ToolError;
use crate::v2_contract as v2;

pub static SPEC: ToolSpec = ToolSpec {
    name: "list_genome_comparisons",
    title: "Genome comparisons",
    description: "List ClinVar comparison coverage by genome dataset or visible ClinVar change events for a profile.",
    input_schema,
    any_scope: &["read:genome"],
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
            json!({"type": "string", "enum": ["datasets", "events"], "default": "datasets"}),
        ),
        ("dataset_id".into(), v2::id_schema()),
        ("from_release".into(), json!({"type": "string", "format": "date"})),
    ]);
    json!({
        "type": "object",
        "required": ["profile"],
        "properties": properties,
        "additionalProperties": false,
    })
}

pub fn data_schema() -> Value {
    let dataset_item = json!({
        "type": "object",
        "required": ["id", "assay", "imported_at", "lifecycle", "state", "src"],
        "properties": {
            "id": v2::id_schema(),
            "assay": {"type": "string"},
            "imported_at": {"type": "string"},
            "lifecycle": {"enum": ["current", "superseded"]},
            "facts_release": {"type": ["string", "object"]},
            "last_compared_release": {"type": "string"},
            "state": {"enum": ["awaiting_comparison", "compared", "failed", "unsupported"]},
            "basis": {"enum": ["vcf", "facts_only"]},
            "starts_release": {"type": "string"},
            "starts_next": {"type": "boolean"},
            "src": v2::src_schema(),
        },
        "additionalProperties": false,
    });
    let event_item = json!({
        "type": "object",
        "required": ["id", "dataset_id", "release_to", "kind", "verification", "src"],
        "properties": {
            "id": v2::id_schema(),
            "dataset_id": v2::id_schema(),
            "release_from": {"type": ["string", "object"]},
            "release_to": {"type": "string"},
            "kind": {
                "enum": [
                    "upgraded_to_plp",
                    "downgraded_from_plp",
                    "stars_changed",
                    "became_conflicting",
                    "vus_resolved",
                    "significance_changed",
                    "new_assertion_on_carried_variant",
                ]
            },
            "variation_id": {"type": "integer"},
            "gene": {"type": "string"},
            "old": {"type": "object"},
            "new": {"type": "object"},
            "verification": {"enum": ["unconfirmed", "provisional", "confirmed", "refuted"]},
            "src": v2::src_schema(),
        },
        "additionalProperties": false,
    });
    json!({
        "type": "object",
        "required": ["view", "weekly", "items"],
        "properties": {
            "view": {"enum": ["datasets", "events"]},
            "weekly": {"type": "boolean"},
            "items": {
                "type": "array",
                "items": {"oneOf": [dataset_item, event_item]},
            },
        },
        "additionalProperties": false,
    })
}

#[derive(sqlx::FromRow)]
struct EventRow {
    id: Uuid,
    dataset_id: Uuid,
    variation_id: i64,
    kind: String,
    gene: Option<String>,
    sensitive: bool,
    adult_onset: bool,
    carrier: bool,
    old: sqlx::types::Json<Value>,
    new: sqlx::types::Json<Value>,
    release_from: Option<String>,
    release_to: String,
    alerted: bool,
    fact_id: Option<String>,
    assay: String,
    src_id: String,
    verification_status: Option<String>,
}

fn dataset_view(dataset: &DatasetComparison, handle: &str) -> Value {
    let mut row = Map::from_iter([
        ("id".into(), json!(handle)),
        ("assay".into(), json!(dataset.assay)),
        (
            "imported_at".into(),
            json!(dataset.imported_at.to_rfc3339_opts(SecondsFormat::Micros, true)),
        ),
        ("lifecycle".into(), json!(dataset.lifecycle)),
        ("state".into(), json!(dataset.state)),
        ("src".into(), json!(dataset.src)),
    ]);
    if let Some(release) = &dataset.facts_release {
        row.insert("facts_release".into(), json!(release));
        code(row.get_mut("facts_release"), is_release);
    }
    if let Some(release) = dataset.last_compared_release {
        row.insert("last_compared_release".into(), json!(release.to_string()));
    }
    if let Some(basis) = &dataset.basis {
        row.insert("basis".into(), json!(basis));
    }
    if let Some(release) = dataset.starts_release {
        row.insert("starts_release".into(), json!(release.to_string()));
    }
    if dataset.starts_next {
        row.insert("starts_next".into(), json!(true));
    }
    Value::Object(row)
}

fn non_empty_object(value: &Value) -> bool {
    value.as_object().is_some_and(|map| !map.is_empty())
}

fn event_verification(assay: &str, status: Option<&str>) -> &'static str {
    match status {
        Some("confirmed") => "confirmed",
        Some("refuted") => "refuted",
        _ if matches!(assay, "chip" | "chip_imputed") => "unconfirmed",
        _ => "provisional",
    }
}

fn event_view(event: &EventRow, handle: &str, dataset_handle: &str) -> Value {
    let mut row = Map::from_iter([
        ("id".into(), json!(handle)),
        ("dataset_id".into(), json!(dataset_handle)),
        ("release_to".into(), json!(event.release_to)),
        ("kind".into(), json!(event.kind)),
        ("variation_id".into(), json!(event.variation_id)),
        (
            "verification".into(),
            json!(event_verification(&event.assay, event.verification_status.as_deref())),
        ),
        ("src".into(), json!(event.src_id)),
    ]);
    if let Some(release_from) = event.release_from.as_deref().filter(|value| !value.is_empty()) {
        row.insert("release_from".into(), json!(release_from));
        code(row.get_mut("release_from"), is_release);
    }
    if let Some(gene) = event.gene.as_deref().filter(|value| !value.is_empty()) {
        row.insert("gene".into(), json!(gene));
    }
    if non_empty_object(&event.old.0) {
        row.insert("old".into(), event.old.0.clone());
    }
    if non_empty_object(&event.new.0) {
        row.insert("new".into(), event.new.0.clone());
    }
    Value::Object(row)
}

fn dataset_sort_key(row: &Value) -> (&str, &str) {
    (
        row["imported_at"].as_str().unwrap_or_default(),
        row["id"].as_str().unwrap_or_default(),
    )
}

fn dataset_key(row: &Value) -> Value {
    json!([row["imported_at"], row["id"]])
}

fn event_sort_key(row: &Value) -> (&str, &str) {
    (
        row["release_to"].as_str().unwrap_or_default(),
        row["id"].as_str().unwrap_or_default(),
    )
}

fn event_key(row: &Value) -> Value {
    json!([row["release_to"], row["id"]])
}

fn unknown_dataset() -> ToolError {
    ToolError::fix(
        "unknown",
        "This dataset is unavailable.",
        "Use a dataset ID from list_genome_comparisons.",
    )
}

pub async fn list_genome_comparisons(call: &mut Call<'_>) -> ToolResult<Answer> {
    let from_release = call
        .arg_str("from_release")
        .map(|value| v2::date(value).ok_or_else(|| super::Fail::from(v2::bad_input())))
        .transpose()?;
    let after: Option<(String, String)> = call
        .inner_cursor
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| v2::bad_cursor())?;
    let view = call.arg_str("view").unwrap_or("datasets").to_owned();
    let wanted_dataset = call.arg_str("dataset_id").map(str::to_owned);
    let perm = call.perm()?;
    let profile_id = perm.profile.id;
    let household_id = perm.profile.household_id;
    let cutoff = call.as_of.at_utc();
    let secret = call.rt.settings.secret_key.clone();

    let gate = call.gate()?;
    let raw_datasets = list_dataset_comparisons(&mut *call.conn, profile_id, gate.minor).await?;
    let mut dataset_rows = Vec::with_capacity(raw_datasets.len());
    let mut dataset_backing = HashMap::new();
    for dataset in raw_datasets {
        if cutoff.is_some_and(|at| dataset.imported_at > at) {
            continue;
        }
        let handle = v2::record_handle(&secret, call.principal, "genome_dataset", dataset.id);
        dataset_rows.push(dataset_view(&dataset, &handle));
        dataset_backing.insert(handle, dataset.id);
    }
    let (mut datasets, mut withheld) = visible_v2_rows(call, dataset_rows).await?;
    if let Some(wanted) = wanted_dataset.as_deref() {
        datasets.retain(|row| row["id"].as_str() == Some(wanted));
        if datasets.is_empty() {
            return Err(unknown_dataset().into());
        }
    }

    let weekly: bool = sqlx::query_scalar(
        "select exists (select 1 from source where household_id = $1 and kind = 'clinvar' and enabled)",
    )
    .bind(household_id)
    .fetch_one(&mut *call.conn)
    .await?;

    let limit = v2::collection_limit(&call.args);
    if view == "datasets" {
        datasets.retain(|row| {
            let (when, id) = dataset_sort_key(row);
            after.as_ref().is_none_or(|(after_when, after_id)| {
                when < after_when.as_str() || (when == after_when.as_str() && id > after_id.as_str())
            })
        });
        datasets.sort_unstable_by(|a, b| {
            let (a_when, a_id) = dataset_sort_key(a);
            let (b_when, b_id) = dataset_sort_key(b);
            b_when.cmp(a_when).then_with(|| a_id.cmp(b_id))
        });
        let more = datasets.len() > limit;
        datasets.truncate(limit);
        let audit = datasets
            .iter()
            .filter_map(|row| {
                let handle = row["id"].as_str()?;
                dataset_backing.get(handle).map(|id| (handle.to_owned(), *id))
            })
            .collect();
        let mut answer = Answer::new(Map::from_iter([
            ("view".into(), json!("datasets")),
            ("weekly".into(), json!(weekly)),
            ("items".into(), json!(datasets)),
        ]));
        answer.pageable = Some("items");
        answer.keyset = Some(Keyset { more, key: dataset_key });
        answer.audit_record_handles = audit;
        answer.withheld = Some(Value::Object(withheld.as_map()));
        answer.prune = false;
        return Ok(answer);
    }

    let visible_dataset_ids: Vec<Uuid> = datasets
        .iter()
        .filter_map(|row| {
            row["id"]
                .as_str()
                .and_then(|handle| dataset_backing.get(handle).copied())
        })
        .collect();
    let mut rows = if visible_dataset_ids.is_empty() {
        Vec::new()
    } else {
        let on_file = ownhealth_genome::withdrawal::on_file(&mut *call.conn).await?;
        let mut ask = ownhealth_genome::withdrawal::without_jit(&mut *call.conn).await?;
        let rows = sqlx::query_as::<_, EventRow>(AssertSqlSafe(format!(
            "select e.id, e.dataset_id, e.variation_id, e.kind, e.gene, e.sensitive, e.adult_onset, e.carrier, \
             e.old, e.new, e.release_from, e.release_to, e.alerted, e.fact_id, d.assay, d.src_id, f.verification_status \
             from genome_event e \
             join genome_dataset d on d.id = e.dataset_id and d.profile_id = e.profile_id \
             left join lateral ( \
                 select gf.verification_status \
                 from genome_finding gf \
                 where gf.dataset_id = e.dataset_id \
                   and gf.profile_id = e.profile_id \
                   and gf.fact_id = e.old ->> 'fact_id' \
                   and gf.status = 'current' \
                 order by gf.recorded_at desc, gf.id desc \
                 limit 1 \
             ) f on true \
             where e.profile_id = $1 and ($2::timestamptz is null or e.created_at <= $2) and e.dataset_id = any($3) \
             and not {} and not {}",
            ownhealth_genome::withdrawal::withdrawn_event_sql("e", "$2", on_file, gate.minor),
            ownhealth_genome::clinvar::other_reader_sql("e", gate.minor)
        )))
        .bind(profile_id)
        .bind(cutoff)
        .bind(&visible_dataset_ids)
        .fetch_all(&mut *ask)
        .await?;
        ownhealth_genome::withdrawal::jit_as_before(ask).await?;
        rows
    };
    rows.retain(|row| !(gate.minor && (row.sensitive || row.adult_onset || row.carrier)));
    one_line_each(&mut rows, |row| {
        let of = (row.dataset_id, row.variation_id, row.release_to.clone());
        (of, (!row.alerted, row.fact_id.clone(), row.id))
    });

    let from_release_str = from_release.map(|date| date.to_string());
    let mut event_rows = Vec::with_capacity(rows.len());
    let mut event_backing = HashMap::new();
    // The release bound applies after every gate and withheld count, so the counts
    // never depend on it and cannot reveal when a withheld event happened.
    let mut before_bound = HashSet::new();
    for row in rows {
        if row.sensitive && !gate.include_sensitive {
            withheld.sensitive += 1;
            continue;
        }
        let handle = v2::record_handle(&secret, call.principal, "genome_event", row.id);
        let dataset_handle = v2::record_handle(&secret, call.principal, "genome_dataset", row.dataset_id);
        if from_release_str
            .as_deref()
            .is_some_and(|bound| row.release_to.as_str() < bound)
        {
            before_bound.insert(handle.clone());
        }
        event_rows.push(event_view(&row, &handle, &dataset_handle));
        event_backing.insert(handle, row.id);
    }
    let (mut events, extra_withheld) = visible_v2_rows(call, event_rows).await?;
    withheld.merge(Some(&Value::Object(extra_withheld.as_map())));
    events.retain(|row| !row["id"].as_str().is_some_and(|id| before_bound.contains(id)));
    events.retain(|row| {
        let (when, id) = event_sort_key(row);
        after.as_ref().is_none_or(|(after_when, after_id)| {
            when < after_when.as_str() || (when == after_when.as_str() && id > after_id.as_str())
        })
    });
    events.sort_unstable_by(|a, b| {
        let (a_when, a_id) = event_sort_key(a);
        let (b_when, b_id) = event_sort_key(b);
        b_when.cmp(a_when).then_with(|| a_id.cmp(b_id))
    });
    let more = events.len() > limit;
    events.truncate(limit);
    let audit = events
        .iter()
        .filter_map(|row| {
            let handle = row["id"].as_str()?;
            event_backing.get(handle).map(|id| (handle.to_owned(), *id))
        })
        .collect();

    let mut answer = Answer::new(Map::from_iter([
        ("view".into(), json!("events")),
        ("weekly".into(), json!(weekly)),
        ("items".into(), json!(events)),
    ]));
    answer.pageable = Some("items");
    answer.keyset = Some(Keyset { more, key: event_key });
    answer.audit_record_handles = audit;
    answer.withheld = Some(Value::Object(withheld.as_map()));
    answer.prune = false;
    Ok(answer)
}
