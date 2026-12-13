//! Health Auto Export receiver (lane D): the iOS app's REST automation posts JSON v2
//! (`{"data": {"metrics": [{name, units, data: [{date, qty, source, ...}]}], "workouts": [...]}}`) on a
//! schedule, typically every 15 minutes with overlapping date ranges. Each push is stored as a blob
//! first (connectors.md 6.3 rule 1, `source_item` `push:<sha256>`), mapped to wearable metrics, and
//! written idempotently: the `wearable_sample` key is (profile, metric, inbox, time), and a bucket the
//! app re-sends with a larger value (the hour that was still open at the last push) is refreshed in
//! place, so overlapping pushes add 0 duplicate samples.
//!
//! Dates are `yyyy-MM-dd HH:mm:ss Z`; the offset is kept. Metrics we do not chart yet (workouts,
//! nutrition, symptoms, ...) are skipped and logged by name only. Points of a metric we do chart that
//! cannot be read (a unit we do not know, a point without a value or date) or are dated more than a day
//! ahead are reported as run problems, so the run reads `partial` in the Runs panel.
//!
//! Push bodies are kept for `PUSH_KEEP_DAYS` days, then removed: every push re-sends the last day or
//! more, so the bodies differ every time and content addressing never shares them, and at 96 pushes a
//! day with minute data they would grow by gigabytes a year. The samples they brought stay.
//!
//! Each inbox writes through one `wearable_source` (external id = the inbox id), whatever the sample's
//! `source` string says. The app merges sources into `"iPhone|Watch"` for summarized buckets, and the
//! same bucket can arrive as `"iPhone"` at one push (the phone wrote the hour first) and as
//! `"iPhone|Watch"` at the next (the watch synced later); a key that held the device would store that
//! bucket twice. `source` is still parsed (`Point::device`) but does not key the sample.
//!
//! Day-granularity metrics (resting heart rate) are keyed on the local calendar date at 00:00 UTC, not
//! on the instant: the app writes a day bucket as local midnight in the phone's current time zone, so
//! the same day re-sent after the phone changed offset (travel) would otherwise be a second sample.
//! Their offset is stored as 0: the key already is the local date, and the daily rollup adds the offset
//! to find the local day, so keeping it would move every day west of UTC to the day before.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::error::{Error, Result};
use ownhealth_core::sources::{RunOutcome, RunProblem, Source};
use ownhealth_ingest_structured::apple_health::parse::parse_time;
use serde_json::Value;
use sqlx::PgConnection;

use crate::store::{self, Conflict, Sample};

/// The largest push body we accept.
pub const MAX_BODY_BYTES: usize = 50 * 1024 * 1024;
pub const PROVIDER: &str = "health_auto_export";
/// How long a push body is kept after it arrived.
pub const PUSH_KEEP_DAYS: i64 = 30;
/// Old push bodies removed per push at most, so the first push after an upgrade stays short.
const PRUNE_BATCH: i64 = 500;

/// HAE metric name -> (our metric, the field holding the value, [(unit as sent, factor)]). An empty
/// unit list takes any unit.
type Spec = (&'static str, &'static str, &'static [(&'static str, f64)]);

const SIMPLE: [(&str, Spec); 9] = [
    ("step_count", ("steps", "qty", &[])),
    ("heart_rate", ("hr", "Avg", &[])),
    ("resting_heart_rate", ("hr_resting", "qty", &[])),
    ("heart_rate_variability", ("hrv_sdnn", "qty", &[("ms", 1.0)])),
    ("vo2_max", ("vo2max", "qty", &[])),
    ("respiratory_rate", ("resp_rate", "qty", &[])),
    (
        "weight_body_mass",
        (
            "weight",
            "qty",
            &[("kg", 1.0), ("lb", 0.45359237), ("lbs", 0.45359237), ("g", 0.001)],
        ),
    ),
    (
        "active_energy",
        (
            "active_energy",
            "qty",
            &[("kcal", 1.0), ("Cal", 1.0), ("kJ", 1.0 / 4.184)],
        ),
    ),
    (
        "walking_running_distance",
        ("distance", "qty", &[("km", 1.0), ("mi", 1.609344), ("m", 0.001)]),
    ),
];

/// Metrics the app sends one bucket per local day for.
const DAY_METRICS: [&str; 1] = ["hr_resting"];

/// The key time of a day bucket: its local calendar date (`t` at offset `tz` minutes) at 00:00 UTC.
fn day_key(t: DateTime<Utc>, tz: i16) -> DateTime<Utc> {
    let local = (t + Duration::minutes(i64::from(tz))).date_naive();
    local.and_time(chrono::NaiveTime::MIN).and_utc()
}

/// One mapped point of a push.
#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub device: Option<String>,
    pub metric: &'static str,
    pub t: DateTime<Utc>,
    pub t_end: Option<DateTime<Utc>>,
    pub v: f64,
    pub tz: i16,
}

/// What a push held: mapped points, and what was skipped by reason (`metric:<name>`, `unit:<name>`,
/// `bad_point:<name>`, `bad_time`). `lossy` names our metrics that lost a point of this push: their
/// stored samples are never retired on this push's word (`import_push`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Parsed {
    pub points: Vec<Point>,
    pub skipped: BTreeMap<String, i64>,
    pub lossy: BTreeSet<&'static str>,
    /// Points of charted metrics that did not arrive (`lossy`'s points): the push saw them.
    pub lost: i64,
}

impl Parsed {
    fn add(&mut self, mut point: Point, latest: DateTime<Utc>) {
        if point.t > latest || point.t_end.is_some_and(|end| end > latest) {
            bump(&mut self.skipped, "bad_time".into());
            self.lossy.insert(point.metric);
            self.lost += 1;
            return;
        }
        if DAY_METRICS.contains(&point.metric) {
            point.t = day_key(point.t, point.tz);
            point.t_end = None;
            point.tz = 0;
        }
        self.points.push(point);
    }
}

/// The device named by one HAE `source` string: the Watch when any part names a watch, else the iPhone,
/// else the first part. Informational only: it does not key the sample (see the module docs).
pub fn device_of(source: Option<&str>) -> Option<String> {
    let parts: Vec<&str> = source?.split('|').map(str::trim).filter(|p| !p.is_empty()).collect();
    let has = |needle: &str| parts.iter().find(|p| p.to_lowercase().contains(needle)).copied();
    has("watch")
        .or_else(|| has("iphone"))
        .or_else(|| parts.first().copied())
        .map(String::from)
}

fn num(item: &Value, key: &str) -> Option<f64> {
    item.get(key).and_then(Value::as_f64).filter(|v| v.is_finite())
}

fn time(item: &Value, key: &str) -> Option<(DateTime<Utc>, i16)> {
    item.get(key).and_then(Value::as_str).and_then(parse_time)
}

fn bump(skipped: &mut BTreeMap<String, i64>, key: String) {
    *skipped.entry(key).or_default() += 1;
}

/// Our metrics an HAE metric maps to.
fn metrics_of(name: &str) -> Vec<&'static str> {
    match name {
        "sleep_analysis" => vec!["sleep_asleep", "sleep_in_bed"],
        "blood_pressure" => vec!["bp_systolic", "bp_diastolic"],
        "blood_oxygen_saturation" => vec!["spo2"],
        _ => SIMPLE.iter().filter(|s| s.0 == name).map(|s| s.1.0).collect(),
    }
}

/// A point of HAE metric `name` was lost: count it under `key` and mark its metrics lossy.
fn lose(out: &mut Parsed, name: &str, key: String) {
    bump(&mut out.skipped, key);
    out.lossy.extend(metrics_of(name));
    out.lost += 1;
}

/// Hours per unit of a sleep metric's `units`; None for a unit we do not know.
fn sleep_hours_per(units: &str) -> Option<f64> {
    match units.trim().to_ascii_lowercase().as_str() {
        "" | "hr" | "h" | "hrs" | "hour" | "hours" => Some(1.0),
        "min" | "mins" | "minute" | "minutes" => Some(1.0 / 60.0),
        _ => None,
    }
}

/// Sleep, summarized (one row per night: totals with start and end) or per segment. `per_hour`: hours
/// per unit of the row's totals. False when the row does not read: a night without its length, a
/// length of a day or more, a stage we do not know, a segment without a time or a length. Awake and
/// a night of no sleep at all read, and bring nothing.
fn sleep(item: &Value, device: Option<String>, out: &mut Parsed, latest: DateTime<Utc>, per_hour: f64) -> bool {
    let mut push = |metric, (t, tz): (DateTime<Utc>, i16), end: Option<DateTime<Utc>>, hours: f64| {
        if !(hours > 0.0 && hours < 24.0) {
            return false;
        }
        out.add(
            Point {
                device: device.clone(),
                metric,
                t,
                t_end: end,
                v: hours * 60.0,
                tz,
            },
            latest,
        );
        true
    };
    if let Some(start) = time(item, "sleepStart") {
        let end = time(item, "sleepEnd").map(|e| e.0);
        let Some(total) = num(item, "totalSleep").or_else(|| num(item, "asleep")) else {
            return false;
        };
        let mut read = total == 0.0 || push("sleep_asleep", start, end, total * per_hour);
        let bed = num(item, "inBed").filter(|bed| *bed != 0.0);
        let bed_start = time(item, "inBedStart");
        if let (Some(bed), Some(start)) = (bed, bed_start) {
            read &= push(
                "sleep_in_bed",
                start,
                time(item, "inBedEnd").map(|e| e.0),
                bed * per_hour,
            );
        }
        if bed.is_some() && bed_start.is_none() {
            // A time in bed without its start: the night's asleep point still reads, but the push no
            // longer holds every in-bed point of its range, so its in-bed readings retire nothing.
            bump(&mut out.skipped, "bad_point:sleep_analysis".into());
            out.lossy.insert("sleep_in_bed");
            out.lost += 1;
        }
        return read;
    }
    let stage = item.get("value").and_then(Value::as_str).unwrap_or_default();
    let metric = match stage {
        "In Bed" => "sleep_in_bed",
        "Asleep" | "Core" | "Deep" | "REM" | "Unspecified" => "sleep_asleep",
        "Awake" => return true,
        _ => return false,
    };
    let Some(start) = time(item, "startDate")
        .or_else(|| time(item, "start"))
        .or_else(|| time(item, "date"))
    else {
        return false;
    };
    let end = time(item, "endDate").or_else(|| time(item, "end")).map(|e| e.0);
    let hours = match end {
        Some(e) if e > start.0 => (e - start.0).num_seconds() as f64 / 3600.0,
        _ => num(item, "qty").unwrap_or(0.0) * per_hour,
    };
    push(metric, start, end, hours)
}

/// Map one push body. The caller runs it off the async runtime.
pub fn parse(body: &[u8]) -> Result<Parsed> {
    parse_at(body, Utc::now())
}

/// [`parse`] as the clock reads `now`: points dated more than a day past it do not arrive.
pub fn parse_at(body: &[u8], now: DateTime<Utc>) -> Result<Parsed> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| Error::Invalid("not Health Auto Export JSON: the body does not parse".into()))?;
    let Some(data) = v.get("data").filter(|d| d.is_object()) else {
        return Err(Error::Invalid("not Health Auto Export JSON: no \"data\" object".into()));
    };
    let latest = now + Duration::days(1);
    let mut out = Parsed::default();
    for (key, value) in data.as_object().into_iter().flatten() {
        if key != "metrics" {
            let n = value.as_array().map_or(0, Vec::len) as i64;
            if n > 0 {
                *out.skipped.entry(format!("{key}:all")).or_default() += n;
            }
        }
    }
    let metrics = match data.get("metrics") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(m)) => m.as_slice(),
        Some(_) => {
            return Err(Error::Invalid(
                "not Health Auto Export JSON: \"data.metrics\" must be a list".into(),
            ));
        }
    };
    for m in metrics {
        let name = m.get("name").and_then(Value::as_str).unwrap_or_default();
        let units = m.get("units").and_then(Value::as_str).unwrap_or_default();
        let items = m.get("data").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        let charted = matches!(name, "sleep_analysis" | "blood_pressure" | "blood_oxygen_saturation")
            || SIMPLE.iter().any(|s| s.0 == name);
        if !charted {
            // not charted yet: skipped and logged by name, whatever its points hold
            if !items.is_empty() {
                *out.skipped.entry(format!("metric:{name}")).or_default() += items.len() as i64;
            }
            continue;
        }
        if m.get("data").is_some_and(|d| !d.is_array() && !d.is_null()) {
            // a charted metric whose points are not a list: nothing of it reads
            lose(&mut out, name, format!("bad_point:{name}"));
            continue;
        }
        let sleep_per_hour = sleep_hours_per(units);
        for item in items {
            let device = device_of(item.get("source").and_then(Value::as_str));
            if name == "sleep_analysis" {
                match sleep_per_hour {
                    None => lose(&mut out, name, format!("unit:{name}")),
                    Some(per_hour) if !sleep(item, device, &mut out, latest, per_hour) => {
                        lose(&mut out, name, format!("bad_point:{name}"));
                    }
                    Some(_) => {}
                }
                continue;
            }
            let Some((t, tz)) = time(item, "date") else {
                lose(&mut out, name, format!("bad_point:{name}"));
                continue;
            };
            let t_end = time(item, "end").map(|e| e.0).filter(|e| *e > t);
            let mut point = |metric: &'static str, v: f64| {
                out.add(
                    Point {
                        device: device.clone(),
                        metric,
                        t,
                        t_end,
                        v,
                        tz,
                    },
                    latest,
                );
            };
            if name == "blood_pressure" {
                match (num(item, "systolic"), num(item, "diastolic")) {
                    (Some(s), Some(d)) => {
                        point("bp_systolic", s);
                        point("bp_diastolic", d);
                    }
                    _ => lose(&mut out, name, format!("bad_point:{name}")),
                }
                continue;
            }
            if name == "blood_oxygen_saturation" {
                match num(item, "qty") {
                    // Apple stores a fraction; the app sends percent, older versions the fraction
                    Some(q) => point("spo2", if q <= 1.0 { q * 100.0 } else { q }),
                    None => lose(&mut out, name, format!("bad_point:{name}")),
                }
                continue;
            }
            let Some((_, (metric, field, unit_table))) = SIMPLE.iter().find(|s| s.0 == name) else {
                continue;
            };
            let factor = if unit_table.is_empty() {
                Some(1.0)
            } else {
                unit_table.iter().find(|u| u.0 == units).map(|u| u.1)
            };
            let Some(factor) = factor else {
                lose(&mut out, name, format!("unit:{name}"));
                continue;
            };
            match num(item, field).or_else(|| num(item, "qty")) {
                Some(q) => point(metric, q * factor),
                None => lose(&mut out, name, format!("bad_point:{name}")),
            }
        }
    }
    Ok(out)
}

/// One push from the source's device: store, map, insert. Returns what the run did (the route records
/// it with `core::sources::{begin_run, finish_run}`).
pub async fn import_push(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    source: &Source,
    body: &[u8],
) -> Result<RunOutcome> {
    import_push_at(conn, blobs, source, body, Utc::now()).await
}

/// [`import_push`] as the clock reads `now`, which the guard against points dated ahead uses.
pub async fn import_push_at(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    source: &Source,
    body: &[u8],
    now: DateTime<Utc>,
) -> Result<RunOutcome> {
    if source.kind != "health_auto_export" {
        return Err(Error::Invalid("this source is not a Health Auto Export inbox".into()));
    }
    let profile_id = source
        .profile_id
        .ok_or_else(|| Error::Invalid("this Health Auto Export inbox has no profile: pick one first".into()))?;
    if body.len() > MAX_BODY_BYTES {
        return Err(Error::Invalid("the push is larger than 50 MB".into()));
    }
    let owner = ownhealth_core::blobs::BlobOwner::Profile(profile_id);
    let (sha, _) = ownhealth_core::arrive::store_bytes(blobs, owner, body.to_vec()).await?;
    let item = format!("push:{sha}");
    // The same body again for the same profile is a delivery already committed (the phone retries a
    // push whose answer it lost). Writing it again would put back the values of an older push over the
    // newer ones that arrived in between, so it writes only the points the earlier deliveries refused
    // as dated ahead and the clock now takes. `seen_at` is the clock of the last delivery that wrote.
    let replay: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select seen_at from source_item where source_id = $1 and external_id = $2 and profile_id = $3",
    )
    .bind(source.id)
    .bind(&item)
    .bind(profile_id)
    .fetch_optional(&mut *conn)
    .await?;
    ownhealth_core::dedup::record_item(&mut *conn, source.id, &item, Some(&sha), None, None, Some(profile_id)).await?;
    if replay.is_none() {
        seen_at(&mut *conn, source.id, &item, now).await?;
    }
    prune_pushes(&mut *conn, blobs, owner, source.id, &item).await?;
    let raw = body.to_vec();
    let parsed = tokio::task::spawn_blocking(move || parse_at(&raw, now))
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("push parse task failed: {e}")))??;
    // Report losses in charted metrics as run problems. Log metrics and sections we do not chart.
    let mut problems = Vec::new();
    let mut not_charted = Vec::new();
    let mut skipped = BTreeMap::new();
    for (key, count) in &parsed.skipped {
        if let Some(metric) = key.strip_prefix("metric:") {
            skipped.insert(metric.to_string(), *count);
        }
        if key == "bad_time" {
            // its own code, so the screens can point at the phone's clock
            problems.push(RunProblem {
                code: "points_ahead".into(),
                message: format!("{count} points dated more than a day ahead"),
            });
        } else if key.starts_with("unit:") || key.starts_with("bad_point:") {
            problems.push(RunProblem {
                code: "points_skipped".into(),
                message: format!("{key} x{count}"),
            });
        } else {
            not_charted.push(key.as_str());
        }
    }
    if !not_charted.is_empty() {
        tracing::debug!(source = %source.id, skipped = ?not_charted, "health auto export: metrics not imported");
    }
    let wsid = store::device_source(
        &mut *conn,
        profile_id,
        PROVIDER,
        None,
        Some(&source.id.to_string()),
        Some(source.id),
    )
    .await?;
    let samples: Vec<Sample> = parsed
        .points
        .into_iter()
        .map(|p| Sample {
            metric: p.metric,
            t: p.t,
            t_end: p.t_end,
            v: p.v,
            tz: Some(p.tz),
            source: wsid,
        })
        .collect();
    let n = |x: i64| i32::try_from(x).unwrap_or(i32::MAX);
    // Points the push held that did not arrive are seen too: a push that lost every point it held is a
    // failed sync (`finish_run`), never a success with nothing in it.
    let lost = parsed.lost;
    if let Some(before) = replay {
        let raw = body.to_vec();
        let earlier = tokio::task::spawn_blocking(move || parse_at(&raw, before))
            .await
            .map_err(|e| Error::Other(anyhow::anyhow!("push parse task failed: {e}")))??;
        let held: BTreeSet<(&str, DateTime<Utc>)> = earlier.points.iter().map(|p| (p.metric, p.t)).collect();
        let late: Vec<Sample> = samples
            .iter()
            .filter(|s| !held.contains(&(s.metric, s.t)))
            .cloned()
            .collect();
        let mut new = 0;
        if !late.is_empty() {
            // a newer push may hold the same bucket by now: it keeps its value, and nothing retires
            new = store::write(&mut *conn, profile_id, None, late, Conflict::Keep)
                .await?
                .new;
            if now > before {
                seen_at(&mut *conn, source.id, &item, now).await?;
            }
        }
        let seen = store::distinct(&samples);
        return Ok(RunOutcome {
            seen: n(seen + lost),
            new: n(new),
            duplicate: n(seen - new),
            problems,
            skipped,
            ..RunOutcome::default()
        });
    }
    // A push holds every bucket of a metric over the range it covers: buckets of that range it no
    // longer holds were replaced (a revised night, an hour sent as two half hours and then as one).
    let mut touched = store::Touched::default();
    for window in store::windows(&samples, &parsed.lossy) {
        store::retire_superseded(&mut *conn, profile_id, wsid, &window, &mut touched).await?;
    }
    let w = store::insert(&mut *conn, profile_id, None, samples, Conflict::Refresh, &mut touched).await?;
    store::rebuild(&mut *conn, profile_id, touched).await?;
    Ok(RunOutcome {
        seen: n(w.seen + lost),
        new: n(w.new),
        duplicate: n(w.duplicate()),
        problems,
        skipped,
        ..RunOutcome::default()
    })
}

/// Record that the push `item` was delivered with the clock at `now`: a later delivery of the same body
/// refused only what was dated more than a day past it.
async fn seen_at(conn: &mut PgConnection, source_id: uuid::Uuid, item: &str, now: DateTime<Utc>) -> Result<()> {
    sqlx::query("update source_item set seen_at = $3 where source_id = $1 and external_id = $2")
        .bind(source_id)
        .bind(item)
        .bind(now)
        .execute(conn)
        .await?;
    Ok(())
}

/// Remove this source's push bodies older than `PUSH_KEEP_DAYS`. The profile's own copy of a body goes
/// once no row of that profile still names the same bytes (another of its inboxes, a document of it);
/// the shared plain copy goes once no row at all does (another person's inbox, a held mail). While a
/// backup copies the files the prune waits for a later push: the backup's snapshot may still name the
/// old bodies (`blobs::removal_lock`, held until the caller's transaction ends).
async fn prune_pushes(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    owner: ownhealth_core::blobs::BlobOwner,
    source_id: uuid::Uuid,
    current: &str,
) -> Result<()> {
    if !ownhealth_core::blobs::removal_lock(&mut *conn, false).await? {
        return Ok(());
    }
    let gone: Vec<Option<String>> = sqlx::query_scalar(
        "delete from source_item where (source_id, external_id) in (select source_id, external_id \
         from source_item where source_id = $1 and external_id like 'push:%' and external_id <> $2 \
         and seen_at < now() - make_interval(days => $3) limit $4) returning encode(blob_sha256, 'hex')",
    )
    .bind(source_id)
    .bind(current)
    .bind(i32::try_from(PUSH_KEEP_DAYS).unwrap_or(i32::MAX))
    .bind(PRUNE_BATCH)
    .fetch_all(&mut *conn)
    .await?;
    let profile = match owner {
        ownhealth_core::blobs::BlobOwner::Profile(p) => Some(p),
        _ => None,
    };
    for sha in gone.into_iter().flatten() {
        let (mine, held): (bool, bool) = sqlx::query_as(
            "select exists (select 1 from source_item where blob_sha256 = decode($1, 'hex') and profile_id = $2) \
             or exists (select 1 from document where blob_sha256 = decode($1, 'hex') and profile_id = $2), \
             exists (select 1 from source_item where blob_sha256 = decode($1, 'hex')) \
             or exists (select 1 from document where blob_sha256 = decode($1, 'hex')) \
             or exists (select 1 from quarantine_item where raw_blob = decode($1, 'hex'))",
        )
        .bind(&sha)
        .bind(profile)
        .fetch_one(&mut *conn)
        .await?;
        if !held {
            blobs.delete(owner, &sha)?;
        } else if !mine {
            blobs.drop_sealed(owner, &sha)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn device_prefers_the_watch_then_the_iphone() {
        assert_eq!(
            device_of(Some("iPhone de Alex|Apple Watch de Alex")).as_deref(),
            Some("Apple Watch de Alex")
        );
        assert_eq!(
            device_of(Some("Apple Watch de Alex")).as_deref(),
            Some("Apple Watch de Alex")
        );
        assert_eq!(device_of(Some("LabNorte Scale|iPhone")).as_deref(), Some("iPhone"));
        assert_eq!(device_of(Some("LabNorte Scale")).as_deref(), Some("LabNorte Scale"));
        assert_eq!(device_of(Some(" | ")), None);
        assert_eq!(device_of(None), None);
    }

    #[test]
    fn metrics_units_and_special_shapes() -> Result<()> {
        let body = json!({"data": {"metrics": [
            {"name": "step_count", "units": "count", "data": [{"date": "2026-11-02 10:00:00 +0100", "qty": 321, "source": "Watch"}]},
            {"name": "heart_rate", "units": "count/min", "data": [{"date": "2026-11-02 10:00:00 +0100", "Min": 60, "Avg": 71.5, "Max": 90}]},
            {"name": "weight_body_mass", "units": "lb", "data": [{"date": "2026-11-02 07:00:00 +0100", "qty": 150}]},
            {"name": "weight_body_mass", "units": "stone", "data": [{"date": "2026-11-02 07:00:00 +0100", "qty": 11}]},
            {"name": "active_energy", "units": "kJ", "data": [{"date": "2026-11-02 10:00:00 +0100", "qty": 418.4}]},
            {"name": "blood_pressure", "units": "mmHg", "data": [{"date": "2026-11-02 08:00:00 +0100", "systolic": 118, "diastolic": 76}]},
            {"name": "blood_oxygen_saturation", "units": "%", "data": [{"date": "2026-11-02 03:00:00 +0100", "qty": 0.97}, {"date": "2026-11-02 04:00:00 +0100", "qty": 96}]},
            {"name": "sleep_analysis", "units": "hr", "data": [{"date": "2026-11-02 00:00:00 +0100", "totalSleep": 7.5, "asleep": 0.5,
                "sleepStart": "2026-11-01 23:00:00 +0100", "sleepEnd": "2026-11-02 06:30:00 +0100", "inBed": 8.0,
                "inBedStart": "2026-11-01 22:45:00 +0100", "inBedEnd": "2026-11-02 06:45:00 +0100", "source": "Watch"}]},
            {"name": "sleep_analysis", "units": "hr", "data": [
                {"startDate": "2026-11-02 23:00:00 +0100", "endDate": "2026-11-02 23:30:00 +0100", "qty": 0.5, "value": "Core"},
                {"startDate": "2026-11-02 23:30:00 +0100", "endDate": "2026-11-02 23:40:00 +0100", "qty": 0.17, "value": "Awake"}]},
            {"name": "dietary_energy", "units": "kcal", "data": [{"date": "2026-11-02 08:00:00 +0100", "qty": 240, "foodType": "x"}]},
            {"name": "step_count", "units": "count", "data": [{"date": "yesterday", "qty": 1}]}
        ], "workouts": [{"name": "Run"}]}});
        let p = parse(&serde_json::to_vec(&body)?)?;
        let get = |m: &str| {
            p.points
                .iter()
                .filter(|x| x.metric == m)
                .map(|x| x.v)
                .collect::<Vec<_>>()
        };
        assert_eq!(get("steps"), vec![321.0]);
        assert_eq!(get("hr"), vec![71.5]);
        assert!((get("weight")[0] - 68.0388555).abs() < 1e-6);
        assert!((get("active_energy")[0] - 100.0).abs() < 1e-9);
        assert_eq!((get("bp_systolic"), get("bp_diastolic")), (vec![118.0], vec![76.0]));
        assert_eq!(get("spo2"), vec![97.0, 96.0]);
        assert_eq!(get("sleep_asleep"), vec![450.0, 30.0]);
        assert_eq!(get("sleep_in_bed"), vec![480.0]);
        let steps = p
            .points
            .iter()
            .find(|x| x.metric == "steps")
            .map(|x| (x.t.to_rfc3339(), x.tz, x.device.clone()));
        assert_eq!(
            steps,
            Some(("2026-11-02T09:00:00+00:00".into(), 60, Some("Watch".into())))
        );
        assert_eq!(p.skipped.get("unit:weight_body_mass"), Some(&1));
        assert_eq!(p.skipped.get("metric:dietary_energy"), Some(&1));
        assert_eq!(p.skipped.get("bad_point:step_count"), Some(&1));
        assert_eq!(p.skipped.get("workouts:all"), Some(&1));
        Ok(())
    }

    #[test]
    fn anything_else_is_refused() {
        assert!(matches!(parse(b"not json"), Err(Error::Invalid(_))));
        assert!(matches!(parse(br#"{"metrics": []}"#), Err(Error::Invalid(_))));
        assert!(parse(br#"{"data": {}}"#).is_ok_and(|p| p.points.is_empty()));
    }
}
