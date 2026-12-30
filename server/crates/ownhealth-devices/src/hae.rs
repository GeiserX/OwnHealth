//! Health Auto Export receiver (lane D): the iOS app's REST automation posts JSON v2
//! (`{"data": {"metrics": [{name, units, data: [{date, qty, source, ...}]}], "workouts": [...]}}`) on a
//! schedule, typically every 15 minutes with overlapping date ranges. Each push is stored as a blob
//! first (connectors.md 6.3 rule 1, `source_item` `push:<sha256>`), mapped to wearable metrics, and
//! written idempotently: the `wearable_sample` key is (profile, metric, inbox, time), and a bucket the
//! app re-sends with a larger value (the hour that was still open at the last push) is refreshed in
//! place, so overlapping pushes add 0 duplicate samples. A push that is not Health Auto Export JSON is
//! refused, and its file is removed.
//!
//! Dates are `yyyy-MM-dd HH:mm:ss Z`; the offset is kept. Metrics we do not chart yet (workouts,
//! nutrition, symptoms, ...) are skipped and logged by name only. Points of a metric we do chart that
//! cannot be read (a unit we do not know for that metric, a point without a value or date, a value no
//! body or device could produce) or are dated more than a day ahead are reported as run problems, so
//! the run reads `partial` in the Runs panel.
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
use ownhealth_core::lock_set::{BlobMode, Gathered, Held, LockPlan, LockSet, RowMode, lock_planned};
use ownhealth_core::sources::{RunOutcome, RunProblem, Source};
use ownhealth_ingest_structured::apple_health::parse::parse_time;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use crate::store::{self, Conflict, Sample};

/// The largest push body we accept.
pub const MAX_BODY_BYTES: usize = 50 * 1024 * 1024;
pub const PROVIDER: &str = "health_auto_export";
/// How long a push body is kept after it arrived.
pub const PUSH_KEEP_DAYS: i64 = 30;
/// Old push bodies removed per push at most, so the first push after an upgrade stays short.
const PRUNE_BATCH: i64 = 500;

/// HAE metric name -> (our metric, the field holding the value, [(unit as sent, factor)]). Units are
/// compared without case or spaces ([`unit_key`]); an empty unit is the app's default unit for the
/// metric (older versions leave it out). A unit not in the list skips the point as `unit:<name>`.
type Spec = (&'static str, &'static str, &'static [(&'static str, f64)]);

const PER_MIN: &[(&str, f64)] = &[
    ("", 1.0),
    ("count/min", 1.0),
    ("bpm", 1.0),
    ("/min", 1.0),
    ("beats/min", 1.0),
];

const SIMPLE: [(&str, Spec); 9] = [
    (
        "step_count",
        ("steps", "qty", &[("", 1.0), ("count", 1.0), ("steps", 1.0)]),
    ),
    ("heart_rate", ("hr", "Avg", PER_MIN)),
    ("resting_heart_rate", ("hr_resting", "qty", PER_MIN)),
    ("heart_rate_variability", ("hrv_sdnn", "qty", &[("ms", 1.0)])),
    (
        "vo2_max",
        (
            "vo2max",
            "qty",
            &[
                ("", 1.0),
                ("ml/(kg·min)", 1.0),
                ("ml/kg/min", 1.0),
                ("ml/kg·min", 1.0),
                ("ml/min·kg", 1.0),
            ],
        ),
    ),
    (
        "respiratory_rate",
        (
            "resp_rate",
            "qty",
            &[("", 1.0), ("count/min", 1.0), ("breaths/min", 1.0), ("/min", 1.0)],
        ),
    ),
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
            &[("kcal", 1.0), ("cal", 1.0), ("kj", 1.0 / 4.184)],
        ),
    ),
    (
        "walking_running_distance",
        ("distance", "qty", &[("km", 1.0), ("mi", 1.609344), ("m", 0.001)]),
    ),
];

/// Blood pressure units: mmHg as the app sends it, kPa converted.
const PRESSURE: &[(&str, f64)] = &[("", 1.0), ("mmhg", 1.0), ("mm[hg]", 1.0), ("kpa", 7.500_615_75)];
/// Oxygen saturation: percent. A value of 1 or less under `%` or without a unit is the fraction older
/// app versions send (0.97 for 97 %): no living reading is 1 % or less.
const SATURATION: &[(&str, f64)] = &[("", 1.0), ("%", 1.0), ("percent", 1.0)];

/// A unit as sent, compared without case or spaces: `count/min`, `Count/Min` and `count / min` are one.
fn unit_key(units: &str) -> String {
    units
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

/// The factor that turns `units` into the registry unit, if `table` takes it.
fn factor(table: &[(&str, f64)], units: &str) -> Option<f64> {
    let key = unit_key(units);
    table.iter().find(|u| unit_key(u.0) == key).map(|u| u.1)
}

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
    /// The time the guard against points dated ahead reads: the point's end, or its start without
    /// one, as sent. A delivery with the clock at `c` takes the point when `due <= c + 1 day`.
    pub due: DateTime<Utc>,
}

/// What a push held: mapped points, and what was skipped by reason (`metric:<name>`, `unit:<name>`,
/// `bad_point:<name>`, `invalid:<name>` for a value nothing could measure, `bad_time`). `lossy` names
/// our metrics that lost a point of this push: their stored samples are never retired on this push's
/// word (`import_push`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Parsed {
    pub points: Vec<Point>,
    pub skipped: BTreeMap<String, i64>,
    pub lossy: BTreeSet<&'static str>,
    /// Points of charted metrics that did not arrive (`lossy`'s points): the push saw them.
    pub lost: i64,
}

impl Parsed {
    /// Add a point of HAE metric `name`: a point dated ahead is `bad_time`, a value nothing could
    /// measure (`wearables::plausible`) is `invalid:<name>`; both are run problems. Either way the
    /// point is lost: its metric is lossy, so a value that was refused never retires the reading it
    /// would have revised.
    fn add(&mut self, name: &str, mut point: Point, latest: DateTime<Utc>) {
        point.due = point.t_end.map_or(point.t, |end| end.max(point.t));
        if point.due > latest {
            bump(&mut self.skipped, "bad_time".into());
            self.lossy.insert(point.metric);
            self.lost += 1;
            return;
        }
        if !ownhealth_ingest_structured::wearables::plausible(point.metric, point.v) {
            bump(&mut self.skipped, format!("invalid:{name}"));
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

/// A time a point may leave out (its end): None when it is not sent, Err when it is sent and does not
/// read. A point whose end does not read is lost, never kept as a point without its end: a reading
/// placed at the wrong length would retire stored readings it does not replace.
fn optional_time(item: &Value, keys: &[&str]) -> std::result::Result<Option<(DateTime<Utc>, i16)>, ()> {
    match keys.iter().find_map(|key| item.get(*key).filter(|v| !v.is_null())) {
        None => Ok(None),
        Some(v) => v.as_str().and_then(parse_time).map(Some).ok_or(()),
    }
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

/// A point of HAE metric `name` that held only our `metric` was lost: count it under `key` and mark
/// that metric lossy; a point that names none marks every metric of `name` ([`lose`]).
fn lose_in(out: &mut Parsed, name: &str, metric: Option<&'static str>, key: String) {
    match metric {
        Some(metric) => {
            bump(&mut out.skipped, key);
            out.lossy.insert(metric);
            out.lost += 1;
        }
        None => lose(out, name, key),
    }
}

/// One of our metrics lost the point a sleep row held for it; the row's other points still read.
fn lose_sleep(out: &mut Parsed, metric: &'static str) {
    lose_in(out, "sleep_analysis", Some(metric), "bad_point:sleep_analysis".into());
}

/// How a sleep row read: every point it holds arrived or was lost on its own (`Read`), or the row is
/// lost to a value that does not read (`Bad`) or to a unit we do not know that it needed to convert
/// (`Unit`). A lost row names the metric it held when it says one (a stage), and only that metric
/// loses a point; a row that names none (a night's summary) loses a point of both.
enum SleepRow {
    Read,
    Bad(Option<&'static str>),
    Unit(Option<&'static str>),
}

/// Hours per unit of a sleep metric's `units`; None for a unit we do not know.
fn sleep_hours_per(units: &str) -> Option<f64> {
    match units.trim().to_ascii_lowercase().as_str() {
        "" | "hr" | "h" | "hrs" | "hour" | "hours" => Some(1.0),
        "min" | "mins" | "minute" | "minutes" => Some(1.0 / 60.0),
        _ => None,
    }
}

/// A point's end as sent, against its start: None when it is not sent, Err when it is sent and does
/// not read or comes before the start. Either way an end that is sent and wrong loses the point,
/// never keeps it as a point without its end: a reading placed at the wrong length would retire stored
/// readings it does not replace.
fn end_after(
    item: &Value,
    keys: &[&str],
    start: DateTime<Utc>,
) -> std::result::Result<Option<(DateTime<Utc>, i16)>, ()> {
    match optional_time(item, keys)? {
        Some(end) if end.0 < start => Err(()),
        end => Ok(end),
    }
}

/// Sleep, summarized (one row per night: totals with start and end) or per segment. `per_hour`: hours
/// per unit of the row's totals, None for a unit we do not know; a row needs it only when it converts
/// a quantity that is not zero (a stage with its start and end reads from them). A row does not read
/// without its length, with a length of a day or more, with a stage we do not know, or as a segment
/// without a time or a length. Awake and a night of no sleep at all read, and bring nothing. A point of
/// the row whose end or time in bed is sent and does not read (or ends before it starts) is lost
/// alone: its metric is lossy, the row's other point stays. A night without its time asleep still
/// brings its time in bed; it is lost only when neither reads.
///
/// A night counts on the local day it ends (the rollup dates sleep on waking, by the sample's offset),
/// so the point keeps the offset of its end when the end has one: a night from 20:00 +00:00 to
/// 00:30 +02:00 after a flight east is the next day's night. The start instant stays as sent.
fn sleep(
    item: &Value,
    device: Option<String>,
    out: &mut Parsed,
    latest: DateTime<Utc>,
    per_hour: Option<f64>,
) -> SleepRow {
    let put =
        |out: &mut Parsed, metric, (t, tz): (DateTime<Utc>, i16), end: Option<(DateTime<Utc>, i16)>, hours: f64| {
            if !(hours > 0.0 && hours < 24.0) {
                return false;
            }
            out.add(
                "sleep_analysis",
                Point {
                    device: device.clone(),
                    metric,
                    t,
                    t_end: end.map(|e| e.0),
                    v: hours * 60.0,
                    tz: end.map_or(tz, |e| e.1),
                    due: t,
                },
                latest,
            );
            true
        };
    if let Some(start) = time(item, "sleepStart") {
        let total = num(item, "totalSleep").or_else(|| num(item, "asleep"));
        let bed = num(item, "inBed");
        // a quantity of zero needs no unit to read: only one that converts does
        let per_hour = match per_hour {
            Some(per_hour) => per_hour,
            None if total.is_some_and(|q| q != 0.0) || bed.is_some_and(|q| q != 0.0) => {
                return SleepRow::Unit(None);
            }
            None => 1.0,
        };
        let mut read = true;
        if let Some(total) = total {
            match end_after(item, &["sleepEnd"], start.0) {
                Ok(end) => read &= total == 0.0 || put(out, "sleep_asleep", start, end, total * per_hour),
                Err(()) => lose_sleep(out, "sleep_asleep"),
            }
        }
        // A time in bed that is sent and does not read, or a positive one without a start or with an
        // end that does not read: the night's asleep point still reads, but the push no longer holds
        // every in-bed point of its range, so its in-bed readings retire nothing.
        let bed_sent = item.get("inBed").is_some_and(|v| !v.is_null());
        let mut in_bed = false;
        match bed {
            None if bed_sent => lose_sleep(out, "sleep_in_bed"),
            Some(bed) if bed != 0.0 => match time(item, "inBedStart") {
                Some(bed_start) => match end_after(item, &["inBedEnd"], bed_start.0) {
                    Ok(end) => {
                        in_bed = put(out, "sleep_in_bed", bed_start, end, bed * per_hour);
                        read &= in_bed;
                    }
                    Err(()) => lose_sleep(out, "sleep_in_bed"),
                },
                None => lose_sleep(out, "sleep_in_bed"),
            },
            _ => {}
        }
        if total.is_none() {
            // no time asleep: the night still brings its time in bed, and loses its asleep point alone
            if !in_bed {
                return SleepRow::Bad(None);
            }
            lose_sleep(out, "sleep_asleep");
        }
        return if read { SleepRow::Read } else { SleepRow::Bad(None) };
    }
    let stage = item.get("value").and_then(Value::as_str).unwrap_or_default();
    let metric = match stage {
        "In Bed" => "sleep_in_bed",
        "Asleep" | "Core" | "Deep" | "REM" | "Unspecified" => "sleep_asleep",
        "Awake" => return SleepRow::Read,
        _ => return SleepRow::Bad(None),
    };
    // from here on the row is a stage of one metric: what it loses, only that metric loses
    let Some(start) = time(item, "startDate")
        .or_else(|| time(item, "start"))
        .or_else(|| time(item, "date"))
    else {
        return SleepRow::Bad(Some(metric));
    };
    let Ok(end) = end_after(item, &["endDate", "end"], start.0) else {
        return SleepRow::Bad(Some(metric));
    };
    let hours = match (end, per_hour) {
        (Some(e), _) if e.0 > start.0 => (e.0 - start.0).num_seconds() as f64 / 3600.0,
        (_, Some(per_hour)) => num(item, "qty").unwrap_or(0.0) * per_hour,
        (_, None) => return SleepRow::Unit(Some(metric)),
    };
    if put(out, metric, start, end, hours) {
        SleepRow::Read
    } else {
        SleepRow::Bad(Some(metric))
    }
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
        // one unit for every item of the metric: read once, not once per item (the unit string is the
        // sender's, so its length is not bounded by the points it serves)
        let table = match name {
            "blood_pressure" => PRESSURE,
            "blood_oxygen_saturation" => SATURATION,
            _ => SIMPLE.iter().find(|s| s.0 == name).map_or(&[][..], |s| (s.1).2),
        };
        let unit = factor(table, units);
        for item in items {
            let device = device_of(item.get("source").and_then(Value::as_str));
            if name == "sleep_analysis" {
                match sleep(item, device, &mut out, latest, sleep_per_hour) {
                    SleepRow::Read => {}
                    SleepRow::Bad(metric) => lose_in(&mut out, name, metric, format!("bad_point:{name}")),
                    SleepRow::Unit(metric) => lose_in(&mut out, name, metric, format!("unit:{name}")),
                }
                continue;
            }
            let Some((t, tz)) = time(item, "date") else {
                lose(&mut out, name, format!("bad_point:{name}"));
                continue;
            };
            let Ok(t_end) = end_after(item, &["end"], t) else {
                lose(&mut out, name, format!("bad_point:{name}"));
                continue;
            };
            // an end at the start says no length: the point is an instant
            let t_end = t_end.map(|e| e.0).filter(|e| *e > t);
            let mut point = |metric: &'static str, v: f64| {
                out.add(
                    name,
                    Point {
                        device: device.clone(),
                        metric,
                        t,
                        t_end,
                        v,
                        tz,
                        due: t,
                    },
                    latest,
                );
            };
            let Some(f) = unit else {
                lose(&mut out, name, format!("unit:{name}"));
                continue;
            };
            if name == "blood_pressure" {
                match (num(item, "systolic"), num(item, "diastolic")) {
                    (Some(s), Some(d)) => {
                        point("bp_systolic", s * f);
                        point("bp_diastolic", d * f);
                    }
                    _ => lose(&mut out, name, format!("bad_point:{name}")),
                }
                continue;
            }
            if name == "blood_oxygen_saturation" {
                match num(item, "qty") {
                    // the fraction older app versions send; a percent otherwise
                    Some(q) if q > 0.0 && q <= 1.0 => point("spo2", q * 100.0),
                    Some(q) => point("spo2", q),
                    None => lose(&mut out, name, format!("bad_point:{name}")),
                }
                continue;
            }
            let Some((_, (metric, field, _))) = SIMPLE.iter().find(|s| s.0 == name) else {
                continue;
            };
            match num(item, field).or_else(|| num(item, "qty")) {
                Some(q) => point(metric, q * f),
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
    // In a transaction of its own under the route's bare connection, a savepoint under a caller's.
    use sqlx::Connection as _;
    let mut tx = conn.begin().await?;
    let mut unread = None;
    match import_push_in(&mut tx, blobs, source, body, now, &mut unread).await {
        Ok(done) => {
            tx.commit().await?;
            Ok(done)
        }
        Err(e) => {
            tx.rollback().await?;
            if let Some((profile, sha)) = unread {
                remove_unread(&mut *conn, source, profile, &sha).await;
            }
            Err(e)
        }
    }
}

/// Queue the removal of a push body that does not parse. The rollback took every row that named it, and
/// the same body is refused each time it is sent, so nothing would name the file again. The job reads who
/// holds the bytes, so a file that a row names stays. Call it after the rollback, when the push holds no
/// lock: it can wait for the job row of an earlier removal of the same file, and keeps nobody waiting then.
/// The phone gets the refusal of its body whatever happens here, so a failure is only logged.
async fn remove_unread(conn: &mut PgConnection, source: &Source, profile: uuid::Uuid, sha: &str) {
    use sqlx::Connection as _;
    let queued = async {
        let mut tx = conn.begin().await?;
        ownhealth_core::blobs::queue_removal(&mut tx, source.household_id, profile, sha).await?;
        tx.commit().await?;
        Ok::<_, Error>(())
    }
    .await;
    if let Err(e) = queued {
        tracing::warn!(
            source = %source.id,
            error = %e,
            "health auto export: the removal of an unreadable push was not queued"
        );
    }
}

/// [`import_push_at`] in its transaction. `unread` names the profile and the stored body when the body does
/// not parse, and stays empty for every other error: after one of those the phone can send it again.
async fn import_push_in(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    source: &Source,
    body: &[u8],
    now: DateTime<Utc>,
    unread: &mut Option<(uuid::Uuid, String)>,
) -> Result<RunOutcome> {
    if source.kind != "health_auto_export" {
        return Err(Error::Invalid("this source is not a Health Auto Export inbox".into()));
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(Error::Invalid("the push is larger than 50 MB".into()));
    }
    let data = body.to_vec();
    let (sha, data) = tokio::task::spawn_blocking(move || (hex::encode(Sha256::digest(&data)), data))
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
    let item = format!("push:{sha}");
    // The profile the inbox names under the push's locks. A personal inbox keeps its person, so the
    // recheck below refuses a push whose inbox changed after the request read it.
    let mut plan = PushLocks {
        source: source.id,
        sha: &sha,
    };
    let (profile_id, _) = lock_planned(&mut *conn, &mut plan)
        .await?
        .ok_or_else(|| Error::NotFound("this Health Auto Export inbox is gone".into()))?;
    // the inbox is still this push's: switched on, the same person and token (the plan holds its row)
    ownhealth_core::sources::check_personal_feed(&mut *conn, source).await?;
    let owner = ownhealth_core::blobs::BlobOwner::Profile(profile_id);
    ownhealth_core::arrive::store_bytes(&mut *conn, blobs, owner, data).await?;
    // A body the inbox sent before it moved names its old profile until now: once the item names this
    // one, the old profile's copy goes, unless another of its rows still holds the bytes.
    let before: Option<(Option<uuid::Uuid>, DateTime<Utc>)> =
        sqlx::query_as("select profile_id, seen_at from source_item where source_id = $1 and external_id = $2")
            .bind(source.id)
            .bind(&item)
            .fetch_optional(&mut *conn)
            .await?;
    // The same body again for the same profile is a delivery already committed (the phone retries a
    // push whose answer it lost). Writing it again would put back the values of an older push over the
    // newer ones that arrived in between, so it writes only the points the earlier deliveries refused
    // as dated ahead and the clock now takes. `seen_at` is the clock of the last delivery that wrote.
    let replay = before.and_then(|(owner, seen)| (owner == Some(profile_id)).then_some(seen));
    ownhealth_core::dedup::record_item(&mut *conn, source.id, &item, Some(&sha), None, None, Some(profile_id)).await?;
    // queued with the expired bodies' removals, in one order (`prune_pushes`)
    let moved = match before {
        Some((Some(old), _)) if old != profile_id => Some((old, sha.clone())),
        _ => None,
    };
    if replay.is_none() {
        seen_at(&mut *conn, source.id, &item, now).await?;
        // a fresh delivery decides every point again: what retries of an earlier one wrote is history
        forget_late(&mut *conn, source.id, std::slice::from_ref(&sha)).await?;
    }
    prune_pushes(&mut *conn, source, profile_id, &item, moved).await?;
    let raw = body.to_vec();
    let parsed = tokio::task::spawn_blocking(move || parse_at(&raw, now))
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("push parse task failed: {e}")))?;
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(e) => {
            *unread = Some((profile_id, sha));
            return Err(e);
        }
    };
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
        } else if key.starts_with("unit:") || key.starts_with("bad_point:") || key.starts_with("invalid:") {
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
    let dues: Vec<DateTime<Utc>> = parsed.points.iter().map(|p| p.due).collect();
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
        // The points the earlier deliveries refused as dated ahead (`due` past their clock and a day)
        // and the clock now takes. Each is decided: written, or left out because a later delivery
        // revised its range (`store::covered`). `seen_at` then moves only as far as every point left
        // out stays refused at it, so a later delivery of the body decides those again. A point a
        // retry wrote is recorded ([`written_late`]) and never decided again: a newer push may have
        // retired it since, and it must stay retired. Offered again, it is a duplicate.
        let cutoff = before + Duration::days(1);
        let written = written_late(&mut *conn, source.id, &sha).await?;
        let late: Vec<(Sample, DateTime<Utc>)> = samples
            .iter()
            .zip(&dues)
            .filter(|(s, due)| **due > cutoff && !written.contains(&(s.metric.to_string(), s.t)))
            .map(|(s, due)| (s.clone(), *due))
            .collect();
        let mut new = 0;
        let mut revised = 0;
        if !late.is_empty() {
            let candidates: Vec<Sample> = late.iter().map(|(s, _)| s.clone()).collect();
            let covered = store::covered(&mut *conn, profile_id, &candidates).await?;
            let mut write = Vec::new();
            let mut next = now;
            for (i, (sample, due)) in late.into_iter().enumerate() {
                if covered.contains(&i) {
                    next = next.min(due - Duration::days(1) - Duration::microseconds(1));
                } else {
                    write.push(sample);
                }
            }
            revised = store::distinct(&candidates) - store::distinct(&write);
            record_late(&mut *conn, source.id, &sha, &write).await?;
            if !write.is_empty() {
                // a newer push may hold the same bucket by now: it keeps its value, and nothing retires
                let w = store::write(&mut *conn, profile_id, None, write, Conflict::Keep).await?;
                w.count_rejected(&mut skipped);
                new = w.new;
            }
            if next > before {
                seen_at(&mut *conn, source.id, &item, next).await?;
            }
        }
        let seen = store::distinct(&samples);
        return Ok(RunOutcome {
            seen: n(seen + lost),
            new: n(new),
            // a point left out as revised was neither stored now nor before
            duplicate: n(seen - new - revised),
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
    w.count_rejected(&mut skipped);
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

/// The points of push `sha` (metric, start) that a retry of it wrote, kept in its inbox's cursor
/// (`late.<sha>`) for as long as the push body is: a later retry offers them again, and they are
/// duplicates then, never decided again.
async fn written_late(
    conn: &mut PgConnection,
    source_id: uuid::Uuid,
    sha: &str,
) -> Result<BTreeSet<(String, DateTime<Utc>)>> {
    let keys: Option<Value> = sqlx::query_scalar("select cursor -> 'late' -> $2 from source where id = $1")
        .bind(source_id)
        .bind(sha)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    let keys: Vec<(String, DateTime<Utc>)> = keys.map(serde_json::from_value).transpose()?.unwrap_or_default();
    Ok(keys.into_iter().collect())
}

/// Add the points a retry of push `sha` wrote to [`written_late`]. Runs under the inbox lock the
/// push holds (`PushLocks`), so two pushes never record at once.
async fn record_late(conn: &mut PgConnection, source_id: uuid::Uuid, sha: &str, wrote: &[Sample]) -> Result<()> {
    if wrote.is_empty() {
        return Ok(());
    }
    let mut keys = written_late(&mut *conn, source_id, sha).await?;
    keys.extend(wrote.iter().map(|s| (s.metric.to_string(), s.t)));
    let keys: Vec<(String, DateTime<Utc>)> = keys.into_iter().collect();
    sqlx::query(
        "update source set cursor = coalesce(cursor, '{}'::jsonb) || jsonb_build_object('late', \
         coalesce(cursor -> 'late', '{}'::jsonb) || jsonb_build_object(cast($2 as text), $3::jsonb)) where id = $1",
    )
    .bind(source_id)
    .bind(sha)
    .bind(serde_json::to_value(keys)?)
    .execute(conn)
    .await?;
    Ok(())
}

/// Drop the [`written_late`] records of pushes `shas`: delivered fresh, or pruned.
async fn forget_late(conn: &mut PgConnection, source_id: uuid::Uuid, shas: &[String]) -> Result<()> {
    if shas.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "update source set cursor = jsonb_set(cursor, '{late}', (cursor -> 'late') - cast($2 as text[])) \
         where id = $1 and jsonb_typeof(cursor -> 'late') = 'object' and (cursor -> 'late') ?| cast($2 as text[])",
    )
    .bind(source_id)
    .bind(shas)
    .execute(conn)
    .await?;
    Ok(())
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

const NO_PROFILE: &str = "this Health Auto Export inbox has no profile: pick one first";

/// A push's locks, in the lock order, before it touches any row, and the profile its inbox names under
/// them. The profile `FOR SHARE`, as every upload holds it (`blobs::claim_writes`), and its deletion
/// waits for it. The body's write claim, shared and held until the push commits: the body lands under
/// it, and a removal of the same bytes that an earlier prune queued waits for this push's row and then
/// keeps the file. The inbox `FOR NO KEY UPDATE`: a reassignment or a deletion waits for the push, so
/// the profile read under it stays the inbox's until the push commits, and so does the next push of
/// the inbox. Pushes of one inbox then retire and insert one after the other, as the phone sent them:
/// two at once could each find the other's range still empty and both keep a revised interval.
/// Because the profile comes first, the prune never holds an expired row that a profile deletion waits
/// for while the push waits for the profile. An inbox that moved to another profile while the push
/// waited is read again, and the next attempt locks that profile instead; an inbox that is gone
/// answers None.
struct PushLocks<'s> {
    source: uuid::Uuid,
    sha: &'s str,
}

impl LockPlan for PushLocks<'_> {
    type Out = uuid::Uuid;

    fn gather<'a>(&'a mut self, conn: &'a mut PgConnection, held: Option<&'a Held>) -> Gathered<'a, uuid::Uuid> {
        Box::pin(async move {
            let owner: Option<Option<uuid::Uuid>> = sqlx::query_scalar("select profile_id from source where id = $1")
                .bind(self.source)
                .fetch_optional(&mut *conn)
                .await?;
            let Some(owner) = owner else {
                return Ok(None);
            };
            let profile = owner.ok_or_else(|| Error::Invalid(NO_PROFILE.into()))?;
            if held.is_some_and(|held| !held.has_profile(profile)) {
                return Ok(None);
            }
            let mut set = LockSet::new();
            set.profile(profile, RowMode::Share)
                .blob(profile, self.sha, BlobMode::Shared)
                .source(self.source, RowMode::NoKeyUpdate);
            Ok(Some((set, profile)))
        })
    }

    fn exhausted(&self) -> Error {
        Error::Lifecycle("this Health Auto Export inbox changed profiles repeatedly during a push".into())
    }
}

/// Remove this source's push bodies older than `PUSH_KEEP_DAYS`, under the push's locks
/// ([`PushLocks`]). The rows go now; each file goes in a removal job (`blobs::queue_removal`) that runs
/// once the push commits, in a transaction of its own: a rollback restores the rows, and must find
/// their files, and this push holds a write claim of its own body, which may be the same bytes as an
/// old one. A backup that copies the files meanwhile only delays the job. The job removes the copy of
/// the profile the row was filed to (a row from before its inbox moved names the old profile; one with
/// no profile, the inbox's now) once no row of that profile names the same bytes (another of its
/// inboxes, a document of it), and the shared plain copy once no row at all does (another person's
/// inbox, a held mail).
///
/// `moved` is the removal of the old profile's copy of this push's own body, when its inbox moved: all
/// of them are queued in one order (`blobs::queue_removals`), so two pushes that queue the same removals
/// never wait on each other.
///
/// A removal whose unlink kept failing ends `dead`, and its job row is then the only record of a file
/// no row names. Each push puts the profile's dead removals back in the queue, at most once a day each
/// (`blobs::requeue_dead_upload_removals`), so the files go once the disk works again.
async fn prune_pushes(
    conn: &mut PgConnection,
    source: &Source,
    profile: uuid::Uuid,
    current: &str,
    moved: Option<(uuid::Uuid, String)>,
) -> Result<()> {
    let gone: Vec<(Option<uuid::Uuid>, Option<String>)> = sqlx::query_as(
        "delete from source_item where (source_id, external_id) in (select source_id, external_id \
         from source_item where source_id = $1 and external_id like 'push:%' and external_id <> $2 \
         and seen_at < now() - make_interval(days => $3) limit $4) \
         returning profile_id, encode(blob_sha256, 'hex')",
    )
    .bind(source.id)
    .bind(current)
    .bind(i32::try_from(PUSH_KEEP_DAYS).unwrap_or(i32::MAX))
    .bind(PRUNE_BATCH)
    .fetch_all(&mut *conn)
    .await?;
    let mut pruned = Vec::new();
    let mut removals: Vec<(uuid::Uuid, String)> = moved.into_iter().collect();
    for (filed, sha) in gone {
        let Some(sha) = sha else { continue };
        removals.push((filed.unwrap_or(profile), sha.clone()));
        pruned.push(sha);
    }
    ownhealth_core::blobs::queue_removals(&mut *conn, source.household_id, removals).await?;
    forget_late(&mut *conn, source.id, &pruned).await?;
    ownhealth_core::blobs::requeue_dead_upload_removals(&mut *conn, Some(profile)).await?;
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
    fn one_unit_serves_every_item_of_its_metric_and_each_item_is_still_judged() -> Result<()> {
        // the unit is read once per metric (not once per item): a padded, mixed-case unit converts every
        // item, a bad date is still a bad point, and an unknown unit skips each dated item by name
        let padded = format!("{}Count / MIN", " ".repeat(64));
        let body = json!({"data": {"metrics": [
            {"name": "resting_heart_rate", "units": padded, "data": [
                {"date": "2026-11-02 07:00:00 +0100", "qty": 52},
                {"date": "not a date", "qty": 53},
                {"date": "2026-11-03 07:00:00 +0100", "qty": 54}]},
            {"name": "weight_body_mass", "units": "stone", "data": [
                {"date": "2026-11-02 07:00:00 +0100", "qty": 11},
                {"date": "not a date", "qty": 12},
                {"date": "2026-11-03 07:00:00 +0100", "qty": 13}]}
        ]}});
        let p = parse(&serde_json::to_vec(&body)?)?;
        let values: Vec<(&str, f64)> = p.points.iter().map(|x| (x.metric, x.v)).collect();
        assert_eq!(values, [("hr_resting", 52.0), ("hr_resting", 54.0)]);
        assert_eq!(p.skipped.get("bad_point:resting_heart_rate"), Some(&1));
        assert_eq!(p.skipped.get("bad_point:weight_body_mass"), Some(&1));
        assert_eq!(p.skipped.get("unit:weight_body_mass"), Some(&2));
        Ok(())
    }

    #[test]
    fn anything_else_is_refused() {
        assert!(matches!(parse(b"not json"), Err(Error::Invalid(_))));
        assert!(matches!(parse(br#"{"metrics": []}"#), Err(Error::Invalid(_))));
        assert!(parse(br#"{"data": {}}"#).is_ok_and(|p| p.points.is_empty()));
    }
}
