//! Lane C: `api/wearables.py`. Daily rollups with the source-priority rule applied, one source per
//! day (HRV: one source per series): `/profiles/{p}/wearables/summary` and
//! `/profiles/{p}/wearables/{metric}`.
//!
//! Needs `read:wearables`; every read writes one audit row. These routes serve the Wearables page, so
//! they read every provider, the ones the provider policy withholds from agents included
//! (`data/connectors/providers.yaml`).

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{Days, NaiveDate, TimeDelta, Utc};
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, PrincipalKind};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::feeds;
use ownhealth_core::langs::LANGS;
use ownhealth_core::pyjson::{py_date, pydantic_datetime_utc};
use ownhealth_ingest_structured::partial_days::{PartialDay, partial_days};
use ownhealth_ingest_structured::py::round as py_round;
use ownhealth_ingest_structured::wearables::{self as w, Point, Reader};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::error::ApiError;
use crate::extract::Caller;

#[path = "wearables_derived.rs"]
mod derived;

pub fn router() -> Router<Runtime> {
    Router::new()
        .merge(derived::router())
        .route("/profiles/{p}/wearables/summary", get(summary))
        .route("/profiles/{p}/wearables/{metric}", get(metric_series))
}

pub const ORDER: [&str; 6] = ["sleep_asleep", "hrv_rmssd", "hrv_sdnn", "hr_resting", "steps", "vo2max"];
const ALL_DAYS: u64 = 365 * 30;

enum Failure {
    Api(ApiError),
    Validation(Value),
}

impl<E: Into<ApiError>> From<E> for Failure {
    fn from(e: E) -> Failure {
        Failure::Api(e.into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Failure::Api(e) => e.into_response(),
            Failure::Validation(v) => (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"detail": [v]}))).into_response(),
        }
    }
}

type Answer = Result<Json<Value>, Failure>;

fn invalid(kind: &str, key: &str, msg: &str, input: &str) -> Failure {
    invalid_ctx(kind, key, msg, input, None)
}

/// A FastAPI 422 entry; constraint errors carry pydantic's `ctx`.
fn invalid_ctx(kind: &str, key: &str, msg: &str, input: &str, ctx: Option<Value>) -> Failure {
    Failure::Validation(super::auth::error_entry(
        kind,
        vec![json!("query"), json!(key)],
        msg,
        json!(input),
        ctx,
    ))
}

fn bad_input(message: &str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", message)
}

fn param<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
    q.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn literal<'a>(q: &'a [(String, String)], key: &str, allowed: &[&'a str], msg: &str) -> Result<&'a str, Failure> {
    match param(q, key) {
        None => Ok(allowed[0]),
        Some(v) if allowed.contains(&v) => Ok(v),
        Some(v) => {
            let expected = msg.trim_start_matches("Input should be ");
            Err(invalid_ctx(
                "literal_error",
                key,
                msg,
                v,
                Some(json!({"expected": expected})),
            ))
        }
    }
}

/// `lang` (`validate::lang`): a registry language, the first one when absent.
fn lang_param(q: &[(String, String)]) -> Result<&'static str, Failure> {
    crate::validate::lang(param(q, "lang"))
        .map(|l| l.unwrap_or(LANGS[0]))
        .map_err(Failure::Validation)
}

fn date_param(q: &[(String, String)], key: &str) -> Result<Option<NaiveDate>, Failure> {
    match param(q, key) {
        None => Ok(None),
        Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d").map(Some).map_err(|_| {
            invalid(
                "date_from_datetime_parsing",
                key,
                "Input should be a valid date or datetime, invalid character in year",
                s,
            )
        }),
    }
}

/// `days: int = Query(90, ge=7, le=366)`.
fn days_param(q: &[(String, String)]) -> Result<u64, Failure> {
    let Some(s) = param(q, "days") else { return Ok(90) };
    let n: i64 = s.trim().parse().map_err(|_| {
        invalid(
            "int_parsing",
            "days",
            "Input should be a valid integer, unable to parse string as an integer",
            s,
        )
    })?;
    if n < 7 {
        return Err(invalid_ctx(
            "greater_than_equal",
            "days",
            "Input should be greater than or equal to 7",
            s,
            Some(json!({"ge": 7})),
        ));
    }
    if n > 366 {
        return Err(invalid_ctx(
            "less_than_equal",
            "days",
            "Input should be less than or equal to 366",
            s,
            Some(json!({"le": 366})),
        ));
    }
    Ok(n.unsigned_abs())
}

/// `P<n>D`, `P<n>M`, `P<n>Y` (n of 1 to 4 digits) or `all`, capped at `all` (30 years).
pub fn window_days(window: &str) -> Result<u64, ApiError> {
    if window == "all" {
        return Ok(ALL_DAYS);
    }
    let bad = || bad_input("window is P<n>D, P<n>M, P<n>Y or all.");
    let win = window.strip_suffix('\n').unwrap_or(window); // Python's `$` also matches before a final newline
    let body = win.strip_prefix('P').ok_or_else(bad)?;
    let cut = body.char_indices().last().map_or(0, |(i, _)| i); // a char boundary, never mid-UTF-8
    let (digits, unit) = body.split_at(cut);
    let per = match unit {
        "D" => 1,
        "M" => 30,
        "Y" => 365,
        _ => return Err(bad()),
    };
    if !(1..=4).contains(&digits.len()) || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = digits.parse().map_err(|_| bad())?;
    Ok((n * per).min(ALL_DAYS))
}

fn via(p: &Principal) -> &'static str {
    if p.kind == PrincipalKind::Token { "api" } else { "ui" }
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    tool: &str,
    metrics: Vec<String>,
) -> Result<(), ApiError> {
    let mut ev = AuditEvent::new(principal.actor_kind(), via(principal), "read");
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.tool = Some(tool.into());
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some("wearable_rollup".into());
    ev.resource_ids = Some(metrics);
    write_audit(conn, &ev).await?;
    Ok(())
}

/// `_r`: two decimals for VO2max, weight and distance, one for the rest.
fn r(v: Option<f64>, metric: &str) -> Value {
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

/// `partial_day` of each day of `points` that has one, keyed by the day: the shown source has data in
/// clearly fewer hours than the other source it names, and `gaps` are the hours it lacks (`partial_days`,
/// continuous feeds only). Every other day has no such key.
async fn partial_by_day(
    conn: &mut PgConnection,
    profile_id: uuid::Uuid,
    metric: &str,
    points: &[Point],
) -> Result<BTreeMap<NaiveDate, Value>, ApiError> {
    let found = partial_days(conn, profile_id, metric, points, Reader::WearablesPage).await?;
    Ok(found
        .into_iter()
        .filter_map(|PartialDay { t, shown, others }| {
            let other = others.into_iter().next()?;
            Some((
                t.date_naive(),
                json!({
                    "hours_with_data": shown.hours,
                    "other_source_id": other.source_id,
                    "other_device": other.name,
                    "other_hours_with_data": other.hours,
                    "gaps": other.gaps.iter().map(|g| json!({"from": g.from, "to": g.to})).collect::<Vec<_>>(),
                }),
            ))
        })
        .collect())
}

fn label(info: &w::Metric, lang: &str) -> String {
    ownhealth_core::langs::pick(&info.labels(), lang).to_string()
}

fn order_key(m: &str) -> (usize, String) {
    (ORDER.iter().position(|o| *o == m).unwrap_or(ORDER.len()), m.to_string())
}

fn sub_days(d: NaiveDate, n: u64) -> Option<NaiveDate> {
    let year_one = NaiveDate::from_ymd_opt(1, 1, 1).unwrap_or(NaiveDate::MIN);
    d.checked_sub_days(Days::new(n)).filter(|x| *x >= year_one)
}

/// The summary's mean always ends on the as-of day, independent of the chart window.
const MEAN_DAYS: u64 = 30;

/// Every metric of the profile: a daily series over `days`, the newest value and the 30-day mean.
///
/// - `avg_30d` is the mean of the days with a value among the 30 days ending on the as-of day, whatever
///   `days` is; `avg_30d_days` says how many days it averages.
/// - Each series day names the source it comes from (`source_id`, `device`); `sources` lists the sources
///   of the days on screen with their day counts, and `source` is the one device when every shown day
///   comes from one, else null. A source without a device name (a phone inbox) is named by its provider.
/// - A day of a continuous feed whose source has data in clearly fewer hours than another source of that
///   day says so in `partial_day`, with the hours of both and the hours it lacks. It changes no value.
/// - A metric with values only before the window is still listed, with an empty series and its
///   `latest`/`latest_date`, so the page can say when the last value was instead of "no data".
/// - `no_new_readings` is there only when a push feed of the profile went silent (`core::feeds`).
async fn summary(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
) -> Answer {
    let lang = lang_param(&q)?;
    let days = days_param(&q)?;
    let as_of = date_param(&q, "as_of")?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:wearables"), None).await?;
    let end = as_of.unwrap_or_else(|| Utc::now().date_naive());
    let start = sub_days(end, days - 1).ok_or_else(|| bad_input("The window reaches before year 1."))?;
    let mean_start = sub_days(end, MEAN_DAYS - 1).unwrap_or_else(|| NaiveDate::from_ymd_opt(1, 1, 1).unwrap_or(start));
    let (since, until) = (w::day_start(start), w::day_start(end));
    let mut present = w::metrics_present(&mut tx, perm.profile.id).await?;
    present.sort_by_key(|m| order_key(m));
    let names = source_names(&mut tx, perm.profile.id).await?;
    let mut out: Vec<Value> = Vec::new();
    for metric in &present {
        let info = w::metric(metric);
        // A per-day choice can serve both reads. HRV chooses one source for the entire range, so
        // widening its chart to compute the mean could hide the only device with data this week.
        let separate_mean = w::one_source(metric) && start != mean_start;
        let read_from = if separate_mean { start } else { start.min(mean_start) };
        let found = w::points_and_left_out(
            &mut tx,
            perm.profile.id,
            metric,
            w::day_start(read_from),
            until,
            "day",
            Reader::WearablesPage,
        )
        .await?;
        let note = w::left_out_note(&found, lang);
        let last30: Vec<f64> = if separate_mean {
            w::points_and_left_out(
                &mut tx,
                perm.profile.id,
                metric,
                w::day_start(mean_start),
                until,
                "day",
                Reader::WearablesPage,
            )
            .await?
            .points
            .into_iter()
            .filter_map(|p| p.value)
            .collect()
        } else {
            found
                .points
                .iter()
                .filter(|p| p.t.date_naive() >= mean_start)
                .filter_map(|p| p.value)
                .collect()
        };
        let shown: BTreeMap<NaiveDate, Point> = found
            .points
            .into_iter()
            .filter(|p| p.t >= since)
            .map(|p| (p.t.date_naive(), p))
            .collect();
        let newest = match shown.last_key_value() {
            Some((_, p)) => Some(p.clone()),
            None => latest_before(&mut tx, perm.profile.id, metric, start).await?,
        };
        let Some(newest) = newest else {
            continue;
        };
        let on_screen: Vec<Point> = shown.values().cloned().collect();
        let mut partial = partial_by_day(&mut tx, perm.profile.id, metric, &on_screen).await?;
        let mut series = Vec::with_capacity(usize::try_from(days).unwrap_or_default());
        for i in 0..days {
            let d = start.checked_add_days(Days::new(i)).unwrap_or(start);
            let pt = shown.get(&d);
            let mut day = json!({
                "date": py_date(&d),
                "value": pt.map_or(Value::Null, |p| r(p.value, metric)),
                "min": pt.map_or(Value::Null, |p| r(p.min, metric)),
                "max": pt.map_or(Value::Null, |p| r(p.max, metric)),
                "source_id": pt.map_or(Value::Null, |p| json!(p.source_id)),
                "device": pt.map_or(Value::Null, |p| json!(names.get(&p.source_id).cloned().or_else(|| p.device.clone()))),
            });
            if let Some(partial) = partial.remove(&d) {
                day["partial_day"] = partial;
            }
            series.push(day);
        }
        let coverage: f64 = shown.values().map(|p| p.coverage).sum();
        let mut by_source: BTreeMap<i16, i64> = BTreeMap::new();
        for p in shown.values() {
            *by_source.entry(p.source_id).or_default() += 1;
        }
        let name = |id: i16| names.get(&id).cloned();
        let sources: Vec<Value> = by_source
            .iter()
            .map(|(id, n)| json!({"source_id": id, "device": name(*id), "days": n}))
            .collect();
        let one = (by_source.len() == 1)
            .then(|| by_source.keys().next().copied())
            .flatten();
        let mut entry = json!({
            "metric": metric,
            "label": label(&info, lang),
            "unit": info.unit,
            "agg": info.agg,
            "latest": r(newest.value, metric),
            "latest_date": py_date(&newest.t.date_naive()),
            "avg_30d": if last30.is_empty() { Value::Null } else { r(Some(last30.iter().sum::<f64>() / last30.len() as f64), metric) },
            "avg_30d_days": last30.len(),
            "series": series,
            "coverage_pct": py_round(100.0 * coverage / days as f64, 1),
            "source": one.and_then(name),
            "sources": sources,
        });
        // only when an HRV vendor was left out, as on the one-metric series
        if let Some(note) = note {
            entry["limitations"] = json!([note]);
        }
        out.push(entry);
    }
    let shown: Vec<String> = out
        .iter()
        .filter_map(|m| m["metric"].as_str().map(String::from))
        .collect();
    audit(&mut tx, &caller.0, &perm, "wearables.summary", shown).await?;
    let devices = w::devices(&mut tx, perm.profile.id, since, until).await?;
    let silent = feeds::silent_feeds(&mut tx, perm.profile.id, end, Utc::now()).await?;
    tx.commit().await?;
    let mut body = json!({"metrics": out, "devices": devices});
    // only when a feed went silent: when its last new readings came in, never a reason or a value
    if !silent.is_empty() {
        body["no_new_readings"] = silent
            .iter()
            .map(|s| json!({"kind": s.kind, "name": s.name, "since": s.since}))
            .collect();
    }
    Ok(Json(body))
}

/// What the page calls each source of the profile: its device name, or for a source without one (a
/// phone inbox brings every device of the phone through one source) its provider.
async fn source_names(conn: &mut PgConnection, profile_id: uuid::Uuid) -> Result<BTreeMap<i16, String>, ApiError> {
    let rows: Vec<(i16, String, Option<String>)> =
        sqlx::query_as("select id, provider, device from wearable_source where profile_id = $1")
            .bind(profile_id)
            .fetch_all(conn)
            .await
            .map_err(ownhealth_core::Error::from)?;
    Ok(rows
        .into_iter()
        .map(|(id, provider, device)| (id, device.filter(|d| !d.trim().is_empty()).unwrap_or(provider)))
        .collect())
}

/// The newest day value of `metric` before `start`, with the page's source rule, or None.
async fn latest_before(
    conn: &mut PgConnection,
    profile_id: uuid::Uuid,
    metric: &str,
    start: NaiveDate,
) -> Result<Option<Point>, ApiError> {
    let day: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
        "select max(t) from wearable_rollup where profile_id = $1 and metric = $2 and bucket = 'day' and t < $3",
    )
    .bind(profile_id)
    .bind(metric)
    .bind(w::day_start(start))
    .fetch_one(&mut *conn)
    .await
    .map_err(ownhealth_core::Error::from)?;
    let Some(day) = day else { return Ok(None) };
    let found = w::points_and_left_out(conn, profile_id, metric, day, day, "day", Reader::WearablesPage).await?;
    Ok(found.points.into_iter().last())
}

/// One metric: every bucket with data from the best source for it (hour buckets up to 14 days). An
/// HRV series that left a vendor out says so in `limitations`.
async fn metric_series(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, metric)): Path<(String, String)>,
    Query(q): Query<Vec<(String, String)>>,
) -> Answer {
    let window = param(&q, "window").unwrap_or("P30D");
    let resolution = literal(&q, "resolution", &["day", "hour"], "Input should be 'day' or 'hour'")?;
    let as_of = date_param(&q, "as_of")?;
    let lang = lang_param(&q)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:wearables"), None).await?;
    let days = window_days(window)?;
    if resolution == "hour" && days > 14 {
        return Err(bad_input("Hourly series go up to P14D.").into());
    }
    let end = as_of.unwrap_or_else(|| Utc::now().date_naive());
    // as_of so early the window reaches before year 1
    let start = sub_days(end, days - 1).ok_or_else(|| bad_input("The window reaches before year 1."))?;
    let since = w::day_start(start);
    let until = w::day_start(end) + TimeDelta::days(1) - TimeDelta::seconds(1);
    let info = w::metric(&metric);
    let series = w::points_and_left_out(
        &mut tx,
        perm.profile.id,
        &metric,
        since,
        until,
        resolution,
        Reader::WearablesPage,
    )
    .await?;
    let points = &series.points;
    audit(&mut tx, &caller.0, &perm, "wearables.series", vec![metric.clone()]).await?;
    let mut partial = if resolution == "day" {
        partial_by_day(&mut tx, perm.profile.id, &metric, points).await?
    } else {
        BTreeMap::new()
    };
    let priority = w::priority(&mut tx, perm.profile.id, &metric).await?;
    tx.commit().await?;
    let pts: Vec<Value> = points
        .iter()
        .map(|pt| {
            let mut point = json!({
                "t": pydantic_datetime_utc(&pt.t),
                "value": r(pt.value, &metric),
                "min": r(pt.min, &metric),
                "max": r(pt.max, &metric),
                "mean": r(pt.mean, &metric),
                "median": r(pt.median, &metric),
                "p10": r(pt.p10, &metric),
                "p90": r(pt.p90, &metric),
                "n": pt.n,
                "coverage": py_round(pt.coverage, 3),
                "source_id": pt.source_id,
                "device": pt.device,
            });
            if let Some(partial) = partial.remove(&pt.t.date_naive()) {
                point["partial_day"] = partial;
            }
            point
        })
        .collect();
    let mut body = json!({
        "metric": metric,
        "label": label(&info, lang),
        "unit": info.unit,
        "agg": info.agg,
        "resolution": resolution,
        "window": window,
        "priority": priority,
        "points": pts,
    });
    // only when a vendor was left out, so every other answer keeps its recorded shape
    if let Some(note) = w::left_out_note(&series, lang) {
        body["limitations"] = json!([note]);
    }
    Ok(Json(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows() {
        assert_eq!(window_days("P7D").ok(), Some(7));
        assert_eq!(window_days("P2M").ok(), Some(60));
        assert_eq!(window_days("P9999Y").ok(), Some(ALL_DAYS)); // no longer than "all"
        assert_eq!(window_days("all").ok(), Some(ALL_DAYS));
        assert!(window_days("P10000D").is_err() && window_days("30D").is_err() && window_days("P1W").is_err());
        assert!(window_days("P5é").is_err() && window_days("Pé").is_err()); // refused, not a panic
    }
}
