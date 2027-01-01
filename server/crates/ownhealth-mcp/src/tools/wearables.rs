//! get_wearables (docs/design/mcp-v2.md): approved device rollups for agents.
//!
//! Both views read through the same aggregation as the app's Wearables page
//! (`ownhealth-ingest-structured::wearables`): one source per day, one source per HRV series, and
//! only the providers the policy serves to agents. The buckets a withheld provider holds are
//! counted in `withheld.vendor_terms` and said in `limitations`, never shown or named.

use std::collections::{BTreeMap, HashMap, HashSet};

use ownhealth_core::Error;
use ownhealth_core::access::Permission;
use ownhealth_core::derived_wearables as dw;
use ownhealth_core::pyjson::py_date;
use ownhealth_core::text::untrusted;
use ownhealth_ingest_structured::partial_days as pd;
use ownhealth_ingest_structured::py::round as py_round;
use ownhealth_ingest_structured::wearables as w;
use ownhealth_rules::DaysLeftOut;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Answer, Call, Keyset, ToolResult, ToolSpec, visible_v2_rows};
use crate::gate::{self, GenomeGate, Why, Withheld};
use crate::v2_contract as v2;

pub static SPEC: ToolSpec = ToolSpec {
    name: "get_wearables",
    title: "Wearable rollups",
    description: "Daily rollups of a profile's wearable metrics over a date window: the latest value and \
coverage of every metric (coverage_pct, 0 to 100, over every day of the window), or one metric's daily series \
(coverage per day, a fraction 0 to 1). One source per day and one source per heart-rate \
variability series; days from vendors whose terms keep their data from AI agents are counted in \
withheld.vendor_terms, never shown. Use view derived to find a CSV series, then choose derived_series, \
metric and statistic in view series to read its daily values, method and row citations.",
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
            json!({"enum": ["summary", "series", "derived"], "default": "summary"}),
        ),
        (
            "metric".into(),
            json!({"enum": w::METRICS.iter().map(|m| m.0).collect::<Vec<_>>(),
                   "description": "Required when view is series; omitted in summary: every metric."}),
        ),
        ("derived_series".into(), json!({"type": "string", "format": "uuid"})),
        ("statistic".into(), json!({"enum": ["mean", "median", "sum"]})),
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
            "view": {"enum": ["summary", "series", "derived"]},
            "metric": {"type": "string"},
            "method": {"type": "object"},
            "series": {"type": "array"},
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
                            "type": ["number", "null"], "minimum": 0, "maximum": 1,
                            "description": "Series view: 1 for a daily reading or total, else the share of the day's 24 hours \
    with a sample (a whole day of steps is below 1). A derived series gives the coverage its file states.",
                        },
                        "partial_day": {
                            "type": "object",
                            "description": "Only for a metric a device reads around the clock, when the source shown has data in \
    at least 3 hours fewer of that day than another source you may see. It never changes the value.",
                            "required": ["source", "hours_with_data", "other_source", "other_hours_with_data", "gaps"],
                            "properties": {
                                "source": {"type": ["object", "null"]},
                                "hours_with_data": {"type": "integer", "minimum": 0, "maximum": 24},
                                "other_source": {"type": ["object", "null"]},
                                "other_hours_with_data": {"type": "integer", "minimum": 0, "maximum": 24},
                                "gaps": {
                                    "type": "array",
                                    "description": "The hours, in local time, in which only other_source has data.",
                                    "items": {
                                        "type": "object",
                                        "required": ["from", "to"],
                                        "properties": {"from": {"type": "string"}, "to": {"type": "string"}},
                                        "additionalProperties": false,
                                    },
                                },
                            },
                            "additionalProperties": false,
                        },
                        "coverage_pct": {
                            "type": "number", "minimum": 0, "maximum": 100,
                            "description": "Summary view: the mean of the daily coverage over every day of the window, \
    missing days counted as 0, in percent (0 to 100).",
                        },
                        "id": v2::id_schema(),
                        "version": v2::version_schema(),
                        "row": {"type": "integer"},
                        "statistic": {"type": "string"},
                        "quality": {"type": "string"},
                        "sample_count": {"type": ["integer", "null"]},
                        "starts_at": {"type": "string"},
                        "ends_at": {"type": "string"},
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
pub(super) struct Cite {
    apple: HashSet<i16>,
    src: Option<String>,
    /// The profile's Apple Health imports the caller may not see, and why.
    hidden: HashMap<String, Why>,
}

impl Cite {
    pub(super) async fn read(call: &mut Call<'_>, pid: Uuid) -> ToolResult<Cite> {
        let perm = call.perm()?.clone();
        let policy = call.gate()?;
        let at = call.withdrawn_at();
        Ok(Cite::of(&mut *call.conn, pid, &perm, policy, at).await?)
    }

    async fn of(
        conn: &mut PgConnection,
        pid: Uuid,
        perm: &Permission,
        policy: GenomeGate,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Cite, Error> {
        let apple: HashSet<i16> = sqlx::query_scalar::<_, i16>(
            "select id from wearable_source where profile_id = $1 and provider = 'apple_health'",
        )
        .bind(pid)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
        // newest first; an import whose document is gone is cited only as the newest one
        let imports: Vec<(String, bool)> = sqlx::query_as(
            "select id, document_id is not null from src where profile_id = $1 and kind = 'apple_health' \
             order by created_at desc",
        )
        .bind(pid)
        .fetch_all(&mut *conn)
        .await?;
        let src = imports.first().map(|i| i.0.clone());
        let citable: Vec<String> = imports
            .into_iter()
            .enumerate()
            .filter_map(|(at, (id, has_document))| (at == 0 || has_document).then_some(id))
            .collect();
        let hidden = gate::hidden_v2_reasons(conn, perm, policy, &citable, None, at).await?;
        Ok(Cite { apple, src, hidden })
    }

    /// One metric's daily series, chosen only from days the caller may see. A day that rests on a hidden
    /// import is dropped before the source is chosen and before anything is computed: a mean, a count or
    /// the choice of a device would otherwise give away what it holds (issue 609). `withheld` counts each
    /// day left out once.
    pub(super) async fn series(
        &self,
        call: &mut Call<'_>,
        pid: Uuid,
        metric: &str,
        window: (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>),
        withheld: &mut Withheld,
    ) -> ToolResult<w::Series> {
        let mut found = w::candidates(
            &mut *call.conn,
            pid,
            metric,
            window.0,
            window.1,
            "day",
            w::Reader::Shared,
        )
        .await?;
        if !self.hidden.is_empty() {
            let points = found.points();
            let hidden = self.hidden_points(&mut *call.conn, pid, metric, &points).await?;
            let mut counted = HashSet::new();
            for pt in &points {
                // a foreign day takes no turn: the same date of another device is still counted
                if let Some(why) = hidden.get(&(pt.source_id, pt.t))
                    && *why != Why::Foreign
                    && counted.insert(pt.t)
                {
                    withheld.record(why);
                }
            }
            found.retain(|source, t| !hidden.contains_key(&(source, t)));
        }
        let series = found.choose(&mut *call.conn).await?;
        withheld.vendor_terms += i64::try_from(series.withheld).unwrap_or(i64::MAX);
        Ok(series)
    }

    /// Whether every day of `metric` in the window rests on a hidden import and no count in `withheld`
    /// may say so. An answer then reads as if the profile had no such day.
    pub(super) async fn only_hidden_days(
        &self,
        call: &mut Call<'_>,
        pid: Uuid,
        metric: &str,
        window: (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>),
    ) -> ToolResult<bool> {
        if self.hidden.is_empty() {
            return Ok(false);
        }
        let mut withheld = Withheld::default();
        let series = self.series(call, pid, metric, window, &mut withheld).await?;
        Ok(series.points.is_empty() && withheld == Withheld::default())
    }

    /// The points of `points` that rest on a hidden import, and why. Every answer an agent gets leaves its
    /// hidden wearable days out by this rule.
    async fn hidden_points(
        &self,
        conn: &mut PgConnection,
        pid: Uuid,
        metric: &str,
        points: &[w::Point],
    ) -> Result<HashMap<(i16, chrono::DateTime<chrono::Utc>), Why>, Error> {
        if self.hidden.is_empty() {
            return Ok(HashMap::new());
        }
        let days = w::day_sources(conn, pid, metric, points, &self.apple).await?;
        Ok(points
            .iter()
            .filter_map(|pt| {
                let why = gate::why_hidden(self.sources(&days, pt), &self.hidden)?;
                Some(((pt.source_id, pt.t), why.clone()))
            })
            .collect())
    }

    /// The imports each Apple Health point of `points` came from (`w::day_sources`).
    pub(super) async fn days(
        &self,
        call: &mut Call<'_>,
        pid: Uuid,
        metric: &str,
        points: &[w::Point],
    ) -> ToolResult<HashMap<(i16, chrono::DateTime<chrono::Utc>), Vec<String>>> {
        Ok(w::day_sources(&mut *call.conn, pid, metric, points, &self.apple).await?)
    }

    /// The imports a point cites, oldest first: none for a provider without a source row.
    pub(super) fn sources<'a>(
        &'a self,
        days: &'a HashMap<(i16, chrono::DateTime<chrono::Utc>), Vec<String>>,
        pt: &w::Point,
    ) -> &'a [String] {
        if !self.apple.contains(&pt.source_id) {
            return &[];
        }
        days.get(&(pt.source_id, pt.t))
            .filter(|srcs| !srcs.is_empty())
            .map_or(self.src.as_slice(), Vec::as_slice)
    }
}

/// The newest day, and the metric and the source of each day that began before its midnight in UTC.
type NewestDay = (
    Option<chrono::DateTime<chrono::Utc>>,
    Option<Vec<String>>,
    Option<Vec<i16>>,
);

/// The date of the newest wearable day the caller may see, up to `until`. Providers the provider policy
/// withholds never count, and neither does a day that rests on a hidden import (issue 612).
pub(crate) async fn newest_day(
    conn: &mut PgConnection,
    perm: &Permission,
    until: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Option<chrono::NaiveDate>, Error> {
    let pid = perm.profile.id;
    // the majority of the profile's own household: a call that lists profiles has none of its own
    let majority = ownhealth_core::access::majority(&mut *conn, perm.profile.household_id).await?;
    let policy = gate::genome_gate(perm, ownhealth_core::access::today(), majority);
    let cite = Cite::of(&mut *conn, pid, perm, policy, until).await?;
    let hidden: Vec<String> = cite.hidden.keys().cloned().collect();
    // the day buckets: an hour's bucket is in UTC and can be on another date than the person's day. A day is
    // stored as its date at midnight UTC. East of Greenwich it began up to 14 hours before that: such a day
    // counts when it had begun at `until` by the person's clock, which is the one of the sample nearest to `until`.
    // Such days are all one date, and the two lists name the metric and the source of each.
    // With a hidden import, `visible_clocks` gives the clocks of the Apple Health sources. Without one nothing about
    // the imports is read
    let clocks = match until {
        Some(until) if !hidden.is_empty() => {
            w::visible_clocks(&mut *conn, pid, until, &cite.apple, &hidden, cite.src.as_deref()).await?
        }
        _ => Vec::new(),
    };
    let clock_metrics: Vec<String> = clocks.iter().map(|c| c.0.clone()).collect();
    let clock_sources: Vec<i16> = clocks.iter().map(|c| c.1).collect();
    let clock_minutes: Vec<i16> = clocks.iter().map(|c| c.2).collect();
    let (newest, metrics, sources): NewestDay = sqlx::query_as(
        "select max(r.t), array_agg(r.metric) filter (where r.t > $3), array_agg(r.source_id) filter (where r.t > $3) \
         from wearable_rollup r join wearable_source s on s.id = r.source_id \
         where r.profile_id = $1 and r.bucket = 'day' and s.provider = any($2) \
         and ($3::timestamptz is null or r.t <= $3 or (r.t <= $3 + interval '14 hours' and r.t <= $3 \
           + make_interval(mins => coalesce(case when $4 and s.provider = 'apple_health' \
           then (select c.minutes from unnest($5::text[], $6::smallint[], $7::smallint[]) c(metric, source_id, minutes) \
             where c.metric = r.metric and c.source_id = r.source_id) \
           else (select w.tz_offset_min from wearable_sample w \
             where w.profile_id = r.profile_id and w.metric = r.metric and w.source_id = r.source_id \
             and w.t > $3 - interval '2 days' and w.t < r.t + interval '36 hours' \
             order by abs(extract(epoch from w.t - $3)), w.t limit 1) end, 0))))",
    )
    .bind(pid)
    .bind(ownhealth_core::providers::served_providers())
    .bind(until)
    .bind(!hidden.is_empty())
    .bind(&clock_metrics)
    .bind(&clock_sources)
    .bind(&clock_minutes)
    .fetch_one(&mut *conn)
    .await?;
    let Some(newest) = newest.map(|t| t.date_naive()) else {
        return Ok(None);
    };
    if cite.hidden.is_empty() {
        return Ok(Some(newest));
    }
    // each source by its own clock: a hidden one must not let in a day that another source had not begun
    let begun: HashSet<(String, i16)> = metrics
        .into_iter()
        .flatten()
        .zip(sources.into_iter().flatten())
        .collect();
    let first = w::day_start(chrono::NaiveDate::from_ymd_opt(1, 1, 1).unwrap_or(newest));
    let last = w::day_start(newest);
    let mut seen: Option<chrono::DateTime<chrono::Utc>> = None;
    for metric in w::metrics_present(&mut *conn, pid).await? {
        let mut points = w::candidates(&mut *conn, pid, &metric, first, last, "day", w::Reader::Shared)
            .await?
            .points();
        // only a later day than the one found so far needs its sources read
        points.retain(|pt| {
            seen.is_none_or(|t| pt.t > t)
                && (until.is_none_or(|u| pt.t <= u) || begun.contains(&(metric.clone(), pt.source_id)))
        });
        let hidden = cite.hidden_points(&mut *conn, pid, &metric, &points).await?;
        let visible = points
            .iter()
            .filter(|pt| !hidden.contains_key(&(pt.source_id, pt.t)))
            .map(|pt| pt.t)
            .max();
        seen = seen.max(visible);
    }
    Ok(seen.map(|t| t.date_naive()))
}

/// The wearable days the rules and the calculators must leave out for this caller on `as_of`: those that rest
/// on a hidden import (issue 616). Empty when no import is hidden.
pub(crate) async fn days_left_out(
    conn: &mut PgConnection,
    perm: &Permission,
    policy: GenomeGate,
    as_of: chrono::NaiveDate,
    at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<DaysLeftOut, Error> {
    let pid = perm.profile.id;
    let cite = Cite::of(&mut *conn, pid, perm, policy, at).await?;
    let mut out = DaysLeftOut::new();
    if cite.hidden.is_empty() {
        return Ok(out);
    }
    let (metrics, since, until) = ownhealth_rules::wearable_reads(as_of)?;
    for metric in metrics {
        let points = w::candidates(&mut *conn, pid, &metric, since, until, "day", w::Reader::Shared)
            .await?
            .points();
        let hidden = cite.hidden_points(&mut *conn, pid, &metric, &points).await?;
        out.extend(hidden.into_keys().map(|(source, t)| (metric.clone(), source, t)));
    }
    Ok(out)
}

/// What one metric's window read found, with the provider policy and the source gate applied.
struct Read {
    series: w::Series,
    limitations: Vec<Value>,
}

async fn read_metric(
    call: &mut Call<'_>,
    pid: Uuid,
    cite: &Cite,
    metric: &str,
    window: (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>),
    withheld: &mut Withheld,
) -> ToolResult<Read> {
    let series = cite.series(call, pid, metric, window, withheld).await?;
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

/// The days of the other sources of `partial` that the caller may see, by source and day. The day of an
/// Apple Health source rests on its imports, cited as an item's own day is (`Cite`); the others cite none.
async fn visible_others(
    call: &mut Call<'_>,
    pid: Uuid,
    cite: &Cite,
    metric: &str,
    partial: &[pd::PartialDay],
) -> ToolResult<HashSet<(i16, String)>> {
    let others: Vec<w::Point> = partial.iter().flat_map(pd::PartialDay::other_points).collect();
    let produced = cite.days(call, pid, metric, &others).await?;
    let days: Vec<Value> = others
        .iter()
        .map(|pt| {
            let mut day = Map::from_iter([
                ("source_id".into(), json!(pt.source_id)),
                ("date".into(), json!(py_date(&pt.t.date_naive()))),
            ]);
            add_day_sources(&mut day, cite.sources(&produced, pt));
            Value::Object(day)
        })
        .collect();
    // not counted as withheld: the day itself is in the answer
    let (visible, _) = visible_v2_rows(call, days).await?;
    Ok(visible
        .iter()
        .filter_map(|day| {
            let source = i16::try_from(day["source_id"].as_i64()?).ok()?;
            Some((source, day["date"].as_str()?.to_string()))
        })
        .collect())
}

/// Write `partial_day` on each of `rows` whose source has data in clearly fewer hours of the day than
/// another source the caller may see. `points` holds the point behind each row, by metric and date.
/// Returns whether any row has one.
async fn mark_partial_days(
    call: &mut Call<'_>,
    pid: Uuid,
    cite: &Cite,
    points: &HashMap<(String, String), w::Point>,
    rows: &mut [Value],
) -> ToolResult<bool> {
    let row_key = |row: &Value| {
        let (date, metric) = sort_key(row);
        (metric.to_string(), date.to_string())
    };
    let mut shown: BTreeMap<String, Vec<w::Point>> = BTreeMap::new();
    for row in rows.iter() {
        let k = row_key(row);
        if let Some(pt) = points.get(&k) {
            shown.entry(k.0).or_default().push(pt.clone());
        }
    }
    let mut found: HashMap<(String, String), Value> = HashMap::new();
    for (metric, points) in shown {
        let partial = pd::partial_days(&mut *call.conn, pid, &metric, &points, w::Reader::Shared).await?;
        if partial.is_empty() {
            continue;
        }
        let visible = visible_others(call, pid, cite, &metric, &partial).await?;
        for day in &partial {
            let date = py_date(&day.t.date_naive());
            let Some(other) = day
                .others
                .iter()
                .find(|s| visible.contains(&(s.source_id, date.clone())))
            else {
                continue;
            };
            // device names come from imports
            let marked = json!({
                "source": untrusted(Some(&day.shown.name), "fhir_note")?,
                "hours_with_data": day.shown.hours,
                "other_source": untrusted(Some(&other.name), "fhir_note")?,
                "other_hours_with_data": other.hours,
                "gaps": other.gaps.iter().map(|g| json!({"from": g.from, "to": g.to})).collect::<Vec<_>>(),
            });
            found.insert((metric.clone(), date), marked);
        }
    }
    let any = !found.is_empty();
    for row in rows.iter_mut() {
        if let Some(partial) = found.remove(&row_key(row)) {
            row["partial_day"] = partial;
        }
    }
    Ok(any)
}

fn key(row: &Value) -> Value {
    json!([row["date"], row["metric"]])
}

fn derived_metadata(d: &dw::Derivation) -> ToolResult<Value> {
    Ok(json!({
        "id": d.id,
        "source": untrusted(Some(&d.source), "document_metadata")?,
        "method_key": untrusted(Some(&d.method.method_key), "document_metadata")?,
        "method_version": untrusted(Some(&d.method.method_version), "document_metadata")?,
        "config_digest": d.method.config_digest,
        "timezone": d.method.timezone,
        "boundary": d.method.boundary,
        "method_status": if d.method.config_digest.is_none() { "reported" } else { "supplied_config_digest" }
    }))
}

fn derived_key(row: &Value) -> Value {
    row["id"].clone()
}

fn reads_derived(args: &Map<String, Value>) -> bool {
    args.get("view").and_then(Value::as_str) == Some("derived")
        || args.contains_key("derived_series")
        || args.contains_key("statistic")
}

/// Wait for an import or a correction still stamping a series this call reads. Each stamps under the exclusive
/// side of its lock and commits before letting go, so what the call's cutoff admits is visible to a snapshot
/// taken after this. The cutoff must be read in the transaction that waits: one read after the locks are free
/// could admit a series stamped in between that the snapshot does not hold, and a later page would list it.
pub(super) async fn wait_for_writers(
    conn: &mut PgConnection,
    perm: &Permission,
    args: &Map<String, Value>,
) -> ToolResult<()> {
    if !reads_derived(args) {
        return Ok(());
    }
    dw::lock_catalogue(&mut *conn, perm.profile.id, false).await?;
    let series = args.get("derived_series").and_then(Value::as_str);
    if let Some(id) = series.and_then(|s| s.parse::<Uuid>().ok())
        && !dw::derivations(&mut *conn, perm, Some(id)).await?.is_empty()
    {
        dw::wait_for_correction(conn, id).await?;
    }
    Ok(())
}

async fn derived_read(
    call: &mut Call<'_>,
    view: &str,
    metric: Option<&str>,
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
) -> ToolResult<Answer> {
    let perm = call.perm()?.clone();
    let selected = call
        .arg_str("derived_series")
        .map(str::parse::<Uuid>)
        .transpose()
        .map_err(|_| v2::bad_input())?;
    let statistic = call.arg_str("statistic").map(str::to_owned);
    let now = call.as_of.at_utc();
    let limit = v2::collection_limit(&call.args);
    let mut available = dw::derivations(call.conn, &perm, selected).await?;
    available.retain(|d| now.is_none_or(|end| d.created_at <= end));
    if view == "derived" && selected.is_none() && statistic.is_none() {
        let after: Option<Uuid> = call
            .inner_cursor
            .clone()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| v2::bad_cursor())?;
        available.retain(|d| dw::terms_allow(w::Reader::Shared, &d.providers) && after.is_none_or(|a| d.id > a));
        available.sort_by_key(|d| d.id);
        let more = available.len() > limit;
        let mut series = Vec::new();
        for d in available.iter().take(limit) {
            let mut metadata = derived_metadata(d)?;
            metadata["metrics"] = json!(
                dw::series_keys(call.conn, d.id)
                    .await?
                    .into_iter()
                    .filter(|entry| metric.is_none_or(|wanted| wanted == entry.metric))
                    .collect::<Vec<_>>()
            );
            series.push(metadata);
        }
        let mut answer = Answer::new(Map::from_iter([
            ("view".into(), json!("derived")),
            ("items".into(), json!([])),
            ("series".into(), json!(series)),
        ]));
        answer.pageable = Some("series");
        answer.keyset = Some(Keyset { more, key: derived_key });
        answer.prune = false;
        return Ok(answer);
    }
    let (Some(_), Some(metric), Some(statistic)) = (selected, metric, statistic) else {
        return Err(v2::bad_input().into());
    };
    if view != "series" || (to - from).num_days() >= 366 {
        return Err(crate::envelope::ToolError::fix(
            "bad_input",
            "A derived series requires view series and up to 366 local dates.",
            "Set derived_series, metric, statistic, from and to.",
        )
        .into());
    }
    let d = available.pop().ok_or_else(super::source::unknown)?;
    let mut rows = dw::read_series(call.conn, d.id, metric, &statistic, from, to, now).await?;
    let mut data = Map::from_iter([("view".into(), json!("series")), ("metric".into(), json!(metric))]);
    if !dw::terms_allow(w::Reader::Shared, &d.providers) {
        data.insert("items".into(), json!([]));
        let mut answer = Answer::new(data);
        answer.limitations = vec![json!(w::VENDOR_TERMS_SENTENCE)];
        answer.withheld = Some(json!({"vendor_terms": rows.len()}));
        return Ok(answer);
    }
    let after: Option<chrono::NaiveDate> = call
        .inner_cursor
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| v2::bad_cursor())?;
    rows.retain(|row| after.is_none_or(|a| row.day.date < a));
    let more = rows.len() > limit;
    let items: Vec<Value> = rows.into_iter().rev().take(limit).map(|r| json!({
        "id": r.id, "version": r.id, "metric": r.metric, "statistic": r.statistic, "date": r.day.date,
        "value": r.day.value, "unit": r.unit, "coverage": r.day.coverage, "sample_count": r.day.sample_count,
        "row": r.day.row, "src": r.src, "quality": r.quality, "starts_at": r.day.starts_at, "ends_at": r.day.ends_at
    })).collect();
    data.insert("items".into(), json!(items));
    data.insert("method".into(), derived_metadata(&d)?);
    let mut answer = Answer::new(data);
    answer.audit_resources = Some(("wearable_derivation", vec![d.id.to_string()]));
    answer.pageable = Some("items");
    answer.keyset = Some(Keyset {
        more,
        key: |row| row["date"].clone(),
    });
    answer.prune = false;
    Ok(answer)
}

pub async fn get_wearables(call: &mut Call<'_>) -> ToolResult<Answer> {
    let (from, to) = v2::date_window(&call.args)?;
    let view = call.arg_str("view").unwrap_or("summary").to_string();
    let metric = call.arg_str("metric").map(str::to_owned);
    let metrics: Vec<Value> = w::METRICS.iter().map(|m| json!(m.0)).collect();
    if metric.as_deref().is_some_and(|m| w::metric_info(m).is_none()) {
        return Err(v2::bad_input_at("metric", "is not a metric OwnHealth keeps", Some(&metrics)).into());
    }
    if reads_derived(&call.args) {
        return derived_read(call, &view, metric.as_deref(), from, to).await;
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
    let mut held = Withheld::default();
    let mut items: Vec<Value> = Vec::new();
    // the point behind each item, by metric and date
    let mut chosen: HashMap<(String, String), w::Point> = HashMap::new();
    match view.as_str() {
        "series" => {
            let m = metric.clone().unwrap_or_default();
            let read = read_metric(call, pid, &cite, &m, (since, until), &mut held).await?;
            limitations.extend(read.limitations);
            let produced = cite.days(call, pid, &m, &read.series.points).await?;
            for pt in read.series.points.iter().rev() {
                chosen.insert((m.clone(), py_date(&pt.t.date_naive())), pt.clone());
                let mut item = Map::from_iter([
                    ("metric".into(), json!(m.clone())),
                    ("date".into(), json!(py_date(&pt.t.date_naive()))),
                    ("value".into(), rounded(pt.value, &m)),
                    ("coverage".into(), json!(py_round(pt.coverage, 3))),
                ]);
                if let Some(u) = unit(&m) {
                    item.insert("unit".into(), json!(u));
                }
                add_day_sources(&mut item, cite.sources(&produced, pt));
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
                let read = read_metric(call, pid, &cite, m, (since, until), &mut held).await?;
                limitations.extend(read.limitations);
                let Some(newest) = read.series.points.last() else {
                    continue;
                };
                chosen.insert((m.clone(), py_date(&newest.t.date_naive())), newest.clone());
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
                add_day_sources(&mut item, cite.sources(&produced, newest));
                items.push(Value::Object(item));
            }
        }
    }
    if held.vendor_terms > 0 {
        limitations.push(json!(w::VENDOR_TERMS_SENTENCE));
    }

    // visibility first, then filtering and paging (the v2 read policy)
    let (mut rows, mut withheld) = visible_v2_rows(call, items).await?;
    withheld.merge(Some(&Value::Object(held.as_map())));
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
    if mark_partial_days(call, pid, &cite, &chosen, &mut rows).await? {
        limitations.push(json!(pd::PARTIAL_DAY_SENTENCE));
    }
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
    answer.limitations.extend(silent_feeds(call, pid, to).await?);
    answer.withheld = Some(Value::Object(withheld.as_map()));
    answer.audit_resources = Some(("wearable_rollup", shown));
    answer.prune = false;
    Ok(answer)
}

/// One limitation per push feed of the profile that went silent before the end of the window, read at the
/// call's cutoff (an explicit `as_of` day may end in the future, and silence never counts ahead).
async fn silent_feeds(call: &mut Call<'_>, pid: Uuid, to: chrono::NaiveDate) -> ToolResult<Vec<Value>> {
    let clock = chrono::Utc::now();
    let now = call.as_of.at_utc().map_or(clock, |at| at.min(clock));
    let silent = ownhealth_core::feeds::silent_feeds(&mut *call.conn, pid, to, now).await?;
    Ok(silent
        .iter()
        .filter(|s| ownhealth_core::providers::served(&s.kind))
        .map(|s| json!(ownhealth_core::feeds::limitation(s.name, s.since)))
        .collect())
}
