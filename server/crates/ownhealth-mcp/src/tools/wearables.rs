//! get_wearables (docs/design/mcp-v2.md): approved device rollups for agents.
//!
//! Both views read through the same aggregation as the app's Wearables page
//! (`ownhealth-ingest-structured::wearables`): one source per day, one source per HRV series, and
//! only the providers the policy serves to agents. The buckets a withheld provider holds are
//! counted in `withheld.vendor_terms` and said in `limitations`, never shown or named.

use std::collections::{HashMap, HashSet};

use ownhealth_core::pyjson::py_date;
use ownhealth_core::text::untrusted;
use ownhealth_ingest_structured::py::round as py_round;
use ownhealth_ingest_structured::wearables as w;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{Answer, Call, Keyset, ToolResult, ToolSpec, visible_v2_rows};
use crate::v2_contract as v2;

pub static SPEC: ToolSpec = ToolSpec {
    name: "get_wearables",
    title: "Wearable rollups",
    description: "Daily rollups of a profile's wearable metrics over a date window: the latest value and \
coverage of every metric (coverage_pct, 0 to 100, over every day of the window), or one metric's daily series \
(coverage per day, a fraction 0 to 1). One source per day and one source per heart-rate \
variability series; days from vendors whose terms keep their data from AI agents are counted in \
withheld.vendor_terms, never shown.",
    input_schema,
    any_scope: &["read:wearables"],
    all_scopes: &[],
    profile_bound: true,
    read_only: true,
};

/// The rollups the store keeps: daily buckets only, so `day` is the one resolution today.
fn input_schema() -> Value {
    let mut properties = v2::collection_properties();
    properties.extend([
        ("profile".into(), v2::id_schema()),
        (
            "view".into(),
            json!({"enum": ["summary", "series"], "default": "summary"}),
        ),
        (
            "metric".into(),
            json!({"enum": w::METRICS.iter().map(|m| m.0).collect::<Vec<_>>(),
                   "description": "Required when view is series; omitted in summary: every metric."}),
        ),
        ("from".into(), json!({"type": "string", "format": "date"})),
        ("to".into(), json!({"type": "string", "format": "date"})),
        ("resolution".into(), json!({"enum": ["day"], "default": "day"})),
    ]);
    json!({
        "type": "object",
        "required": ["profile", "from", "to"],
        "if": {"properties": {"view": {"const": "series"}}, "required": ["view"]},
        "then": {"required": ["metric"]},
        "properties": properties,
        "additionalProperties": false,
    })
}

pub fn data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["view", "items"],
        "properties": {
            "view": {"enum": ["summary", "series"]},
            "metric": {"type": "string"},
            "items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["metric", "date", "value"],
                    "properties": {
                        "metric": {"type": "string"},
                        "date": {"type": "string"},
                        "value": {"type": ["number", "null"]},
                        "unit": {"type": "string"},
                        "coverage": {
                            "type": "number", "minimum": 0, "maximum": 1,
                            "description": "Series view: the share of the day's expected samples the rollup holds, 0 to 1.",
                        },
                        "coverage_pct": {
                            "type": "number", "minimum": 0, "maximum": 100,
                            "description": "Summary view: the mean of the daily coverage over every day of the window, \
    missing days counted as 0, in percent (0 to 100).",
                        },
                        "src": v2::src_schema(),
                        "based_on": {"type": "array", "items": v2::src_schema()},
                    },
                    "additionalProperties": false,
                },
            },
        },
        "additionalProperties": false,
    })
}

/// `_r` of the Wearables page: two decimals for VO2max, weight and distance, one for the rest.
fn rounded(v: Option<f64>, metric: &str) -> Value {
    match v {
        None => Value::Null,
        Some(v) => json!(py_round(
            v,
            if matches!(metric, "vo2max" | "weight" | "distance") {
                2
            } else {
                1
            }
        )),
    }
}

fn unit(metric: &str) -> Option<String> {
    let u = w::metric(metric).unit;
    (!u.is_empty()).then(|| u.to_string())
}

/// Add a day citation from source IDs ordered oldest to newest.
pub(super) fn add_day_sources(item: &mut Map<String, Value>, srcs: &[String]) {
    if let Some((newest, others)) = srcs.split_last() {
        item.insert("src".into(), json!(newest));
        if !others.is_empty() {
            item.insert("based_on".into(), json!(others));
        }
    }
}

/// Where an item's day came from. Apple Health days cite the newest contributing import in src
/// and any other contributing imports in based_on. Days with no import keep the newest export as
/// their citation. Other providers have no source row to cite.
struct Cite {
    apple: HashSet<i16>,
    src: Option<String>,
}

impl Cite {
    async fn read(call: &mut Call<'_>, pid: Uuid) -> ToolResult<Cite> {
        let apple: HashSet<i16> = sqlx::query_scalar::<_, i16>(
            "select id from wearable_source where profile_id = $1 and provider = 'apple_health'",
        )
        .bind(pid)
        .fetch_all(&mut *call.conn)
        .await?
        .into_iter()
        .collect();
        let src: Option<String> = sqlx::query_scalar(
            "select id from src where profile_id = $1 and kind = 'apple_health' order by created_at desc limit 1",
        )
        .bind(pid)
        .fetch_optional(&mut *call.conn)
        .await?;
        Ok(Cite { apple, src })
    }

    /// The imports each Apple Health point of `points` came from (`w::day_sources`).
    async fn days(
        &self,
        call: &mut Call<'_>,
        pid: Uuid,
        metric: &str,
        points: &[w::Point],
    ) -> ToolResult<HashMap<(i16, chrono::DateTime<chrono::Utc>), Vec<String>>> {
        Ok(w::day_sources(&mut *call.conn, pid, metric, points, &self.apple).await?)
    }

    fn add_to(
        &self,
        item: &mut Map<String, Value>,
        days: &HashMap<(i16, chrono::DateTime<chrono::Utc>), Vec<String>>,
        pt: &w::Point,
    ) {
        if self.apple.contains(&pt.source_id) {
            let srcs = days
                .get(&(pt.source_id, pt.t))
                .filter(|srcs| !srcs.is_empty())
                .map_or(self.src.as_slice(), Vec::as_slice);
            add_day_sources(item, srcs);
        }
    }
}

/// What one metric's window read found, with the provider policy applied.
struct Read {
    series: w::Series,
    limitations: Vec<Value>,
}

async fn read_metric(
    call: &mut Call<'_>,
    pid: Uuid,
    metric: &str,
    since: chrono::DateTime<chrono::Utc>,
    until: chrono::DateTime<chrono::Utc>,
) -> ToolResult<Read> {
    let series = w::points_and_left_out(&mut *call.conn, pid, metric, since, until, "day", w::Reader::Shared).await?;
    let mut limitations = Vec::new();
    // device names come from imports: wrapped, never in the sentence (as search_observations does)
    if let Some((shown, names)) = w::left_out_names(&series) {
        limitations.push(json!({
            "note": w::LEFT_OUT_SENTENCE,
            "shown": untrusted(Some(shown), "fhir_note")?,
            "left_out": names
                .iter()
                .map(|n| untrusted(Some(*n), "fhir_note"))
                .collect::<Result<Vec<_>, _>>()?,
        }));
    }
    Ok(Read { series, limitations })
}

fn sort_key(row: &Value) -> (&str, &str) {
    (
        row["date"].as_str().unwrap_or_default(),
        row["metric"].as_str().unwrap_or_default(),
    )
}

fn key(row: &Value) -> Value {
    json!([row["date"], row["metric"]])
}

pub async fn get_wearables(call: &mut Call<'_>) -> ToolResult<Answer> {
    let (from, to) = v2::date_window(&call.args)?;
    let view = call.arg_str("view").unwrap_or("summary").to_string();
    let metric = call.arg_str("metric").map(str::to_owned);
    let metrics: Vec<Value> = w::METRICS.iter().map(|m| json!(m.0)).collect();
    if metric.as_deref().is_some_and(|m| w::metric_info(m).is_none()) {
        return Err(v2::bad_input_at("metric", "is not a metric OwnHealth keeps", Some(&metrics)).into());
    }
    if view == "series" && metric.is_none() {
        return Err(v2::bad_input_at("metric", "is required when view is series", Some(&metrics)).into());
    }
    let after: Option<(String, String)> = call
        .inner_cursor
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| v2::bad_cursor())?;
    let pid = call.profile_id()?;
    let since = w::day_start(from);
    let until = w::day_start(to);
    let days = (to - from).num_days() + 1;
    let cite = Cite::read(call, pid).await?;

    let mut limitations: Vec<Value> = Vec::new();
    let mut withheld_days = 0usize;
    let mut items: Vec<Value> = Vec::new();
    match view.as_str() {
        "series" => {
            let m = metric.clone().unwrap_or_default();
            let read = read_metric(call, pid, &m, since, until).await?;
            withheld_days += read.series.withheld;
            limitations.extend(read.limitations);
            let produced = cite.days(call, pid, &m, &read.series.points).await?;
            for pt in read.series.points.iter().rev() {
                let mut item = Map::from_iter([
                    ("metric".into(), json!(m.clone())),
                    ("date".into(), json!(py_date(&pt.t.date_naive()))),
                    ("value".into(), rounded(pt.value, &m)),
                    ("coverage".into(), json!(py_round(pt.coverage, 3))),
                ]);
                if let Some(u) = unit(&m) {
                    item.insert("unit".into(), json!(u));
                }
                cite.add_to(&mut item, &produced, pt);
                items.push(Value::Object(item));
            }
        }
        _ => {
            let mut metrics = match &metric {
                Some(m) => vec![m.clone()],
                None => w::metrics_present(&mut *call.conn, pid).await?,
            };
            metrics.sort();
            for m in &metrics {
                let read = read_metric(call, pid, m, since, until).await?;
                withheld_days += read.series.withheld;
                limitations.extend(read.limitations);
                let Some(newest) = read.series.points.last() else {
                    continue;
                };
                let coverage: f64 = read.series.points.iter().map(|p| p.coverage).sum();
                let produced = cite.days(call, pid, m, std::slice::from_ref(newest)).await?;
                let mut item = Map::from_iter([
                    ("metric".into(), json!(m)),
                    ("date".into(), json!(py_date(&newest.t.date_naive()))),
                    ("value".into(), rounded(newest.value, m)),
                    // a percent, named so, as the app's summary names it: the series' `coverage` is a fraction
                    (
                        "coverage_pct".into(),
                        json!(py_round(100.0 * coverage / days as f64, 1)),
                    ),
                ]);
                if let Some(u) = unit(m) {
                    item.insert("unit".into(), json!(u));
                }
                cite.add_to(&mut item, &produced, newest);
                items.push(Value::Object(item));
            }
        }
    }
    if withheld_days > 0 {
        limitations.push(json!(w::VENDOR_TERMS_SENTENCE));
    }

    // visibility first, then filtering and paging (the v2 read policy)
    let (mut rows, mut withheld) = visible_v2_rows(call, items).await?;
    withheld.vendor_terms += withheld_days as i64;
    rows.retain(|row| {
        let (when, m) = sort_key(row);
        after
            .as_ref()
            .is_none_or(|(a_when, a_m)| when < a_when.as_str() || (when == a_when.as_str() && m > a_m.as_str()))
    });
    rows.sort_unstable_by(|a, b| {
        let (a_when, a_m) = sort_key(a);
        let (b_when, b_m) = sort_key(b);
        b_when.cmp(a_when).then_with(|| a_m.cmp(b_m))
    });
    let limit = v2::collection_limit(&call.args);
    let more = rows.len() > limit;
    rows.truncate(limit);
    let shown: Vec<String> = rows
        .iter()
        .filter_map(|row| row["metric"].as_str().map(String::from))
        .collect();

    let mut data = Map::from_iter([("view".into(), json!(view)), ("items".into(), json!(rows))]);
    if let Some(m) = metric {
        data.insert("metric".into(), json!(m));
    }
    let mut answer = Answer::new(data);
    answer.pageable = Some("items");
    answer.keyset = Some(Keyset { more, key });
    answer.limitations = limitations;
    answer.withheld = Some(Value::Object(withheld.as_map()));
    answer.audit_resources = Some(("wearable_rollup", shown));
    answer.prune = false;
    Ok(answer)
}
