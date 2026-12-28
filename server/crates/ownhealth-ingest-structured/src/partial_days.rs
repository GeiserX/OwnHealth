//! Days whose shown source has data in clearly fewer hours than another source of the same day.
//!
//! The source of a day is chosen by the person's order, then the default order ([`crate::wearables`]),
//! never by coverage. So a watch worn only in the morning can give the day's pulse over a band worn all of
//! it. This module changes nothing about that choice: it only finds those days and the hours the shown
//! source lacks, so that an answer can say it.
//!
//! It speaks only of continuous feeds: a metric a device reads by itself around the clock
//! ([`CONTINUOUS`]), from sources that did so on that day. Any other feed writes a sample when something
//! happens (a step, a spot check), so an hour without one says nothing and no day of it is marked. Even
//! for a continuous feed an hour without data does not prove that a device was not worn.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use ownhealth_core::Result;
use ownhealth_core::providers::Reader;
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use uuid::Uuid;

use crate::wearables::{self, Point, StagingAccess};

/// The metrics a device reads by itself around the clock.
const CONTINUOUS: [&str; 2] = ["hr", "glucose_cgm"];
/// A source is continuous on a day when half of its samples follow the one before within this many
/// seconds. Devices that read by themselves do so at least every 30 minutes; the rest is room for jitter.
const SPACING: f64 = 40.0 * 60.0;
/// How many more hours with data another source needs. Provisional: a judgement (a device left to charge
/// misses one or two), not yet checked against real days.
const MORE_HOURS: usize = 3;

/// The MCP limitation of an answer that holds a `partial_day`. It names no device.
pub const PARTIAL_DAY_SENTENCE: &str = "partial_day: the source shown for that day has data in fewer hours of it than \
     other_source. gaps are the hours, in local time, in which only other_source has data. The two are never \
     combined. An hour without data does not show that a device was not worn.";

/// Hours in a row in which only the other source has data, as local wall-clock times of the day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    /// `HH:MM`.
    pub from: String,
    /// `HH:MM`; `24:00` is the end of the day.
    pub to: String,
}

/// A source's hours with data on one day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceHours {
    pub source_id: i16,
    /// The device name, else the provider.
    pub name: String,
    /// The clock hours of the local day with a sample, 24 at most.
    pub hours: usize,
    /// Where this source has data and the shown one has none; empty for the shown source itself.
    pub gaps: Vec<Gap>,
}

/// A day whose shown source has data in fewer hours than `others`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialDay {
    pub t: DateTime<Utc>,
    pub shown: SourceHours,
    /// The sources with at least [`MORE_HOURS`] more hours, most hours first; never empty.
    pub others: Vec<SourceHours>,
}

impl PartialDay {
    /// The day of each other source as a point without values, for `wearables::day_sources`.
    pub fn other_points(&self) -> impl Iterator<Item = Point> {
        self.others.iter().map(|s| Point {
            t: self.t,
            value: None,
            min: None,
            max: None,
            mean: None,
            median: None,
            p10: None,
            p90: None,
            n: 0,
            coverage: s.hours as f64 / 24.0,
            source_id: s.source_id,
            device: Some(s.name.clone()),
        })
    }
}

/// One source's day: the hours of the local clock (0 to 23) in which a sample starts. An hour the clock
/// shows twice, when it is set back, counts once.
#[derive(Debug)]
struct Feed {
    hours: BTreeSet<i32>,
    continuous: bool,
}

impl Feed {
    /// The runs of hours of `self` that `shown` lacks.
    fn beyond(&self, shown: &Feed) -> Vec<Gap> {
        let mut runs: Vec<(i32, i32)> = Vec::new();
        for hour in self.hours.difference(&shown.hours) {
            match runs.last_mut() {
                Some(run) if run.1 == *hour => run.1 = hour + 1,
                _ => runs.push((*hour, hour + 1)),
            }
        }
        runs.into_iter()
            .map(|(from, to)| Gap {
                from: format!("{from:02}:00"),
                to: format!("{to:02}:00"),
            })
            .collect()
    }
}

/// The day of `metric` of each (day, source) pair that has samples. A role that may not read the samples
/// the partition job holds aside gets none: a gap could then be only what it cannot read.
async fn feeds(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metric: &str,
    days: &[DateTime<Utc>],
    sources: &[i16],
) -> Result<BTreeMap<(DateTime<Utc>, i16), Feed>> {
    // the lock keeps staging where it is between the catalog check and the read, as in `day_sources`
    let mut tx = conn.begin().await?;
    sqlx::query("lock table only wearable_sample in access share mode")
        .execute(&mut *tx)
        .await?;
    let table = match wearables::staging_access(&mut tx, false).await? {
        StagingAccess::Absent => "wearable_sample".to_string(),
        StagingAccess::Usable => wearables::with_staged(),
        StagingAccess::Denied => return Ok(BTreeMap::new()),
    };
    // a local day starts at most 14 hours before the UTC one and ends at most 12 hours after it
    let sql = format!(
        "select x.t, x.source_id, array_agg(distinct x.hour), \
         percentile_cont(0.5) within group (order by extract(epoch from x.at - x.before)::float8) \
         from (select d.t, d.source_id, s.at, lag(s.at) over (partition by d.t, d.source_id order by s.at) as before, \
             extract(hour from s.at at time zone 'UTC' + make_interval(mins => coalesce(s.off, 0)))::int4 as hour \
           from unnest($3::timestamptz[], $4::int2[]) d(t, source_id) \
           join lateral (select w.t as at, w.tz_offset_min as off from {table} w \
             where w.profile_id = $1 and w.metric = $2 and w.source_id = d.source_id \
             and w.t >= d.t - interval '14 hours' and w.t < d.t + interval '36 hours') s on {day} = d.t) x \
         group by 1, 2",
        day = wearables::LOCAL_DAY,
    );
    type Row = (DateTime<Utc>, i16, Vec<i32>, Option<f64>);
    let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(metric)
        .bind(days)
        .bind(sources)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|(day, source, hours, spacing)| {
            let feed = Feed {
                hours: hours.into_iter().collect(),
                // one sample has no spacing
                continuous: spacing.is_some_and(|s| s <= SPACING),
            };
            ((day, source), feed)
        })
        .collect())
}

/// The partial days among `points`, the day points an answer shows for `metric`, oldest first. Only
/// sources `reader` may see are compared. A caller that may not see some days of a source checks
/// `others` itself before it names one.
pub async fn partial_days(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metric: &str,
    points: &[Point],
    reader: Reader,
) -> Result<Vec<PartialDay>> {
    if points.is_empty() || !CONTINUOUS.contains(&metric) {
        return Ok(Vec::new());
    }
    let shown: BTreeMap<DateTime<Utc>, i16> = points.iter().map(|p| (p.t, p.source_id)).collect();
    let days: Vec<DateTime<Utc>> = shown.keys().copied().collect();
    let shown_ids: Vec<i16> = shown.values().copied().collect();
    // The stored coverage is the share of the day's hours with a sample. It picks the days worth a look at
    // the samples, which most days are not. It counts UTC hours: where the local clock is half an hour off,
    // the same run of samples can touch one hour more or less. That can happen to both sources, in opposite
    // ways, so two hours less pass here. A source with several breaks in its day can differ by more.
    type Row = (DateTime<Utc>, i16, String, String);
    let rows: Vec<Row> = sqlx::query_as(
        "select r.t, r.source_id, ws.provider, \
         case when btrim(coalesce(ws.device, '')) = '' then ws.provider else ws.device end \
         from unnest($3::timestamptz[], $4::int2[]) d(t, shown) \
         join wearable_rollup mine on mine.profile_id = $1 and mine.metric = $2 and mine.bucket = 'day' \
           and mine.t = d.t and mine.source_id = d.shown \
         join wearable_rollup r on r.profile_id = $1 and r.metric = $2 and r.bucket = 'day' and r.t = d.t \
           and (r.source_id = d.shown or round(r.coverage * 24) >= round(mine.coverage * 24) + $5) \
         join wearable_source ws on ws.id = r.source_id",
    )
    .bind(profile_id)
    .bind(metric)
    .bind(&days)
    .bind(&shown_ids)
    .bind((MORE_HOURS - 2) as f64)
    .fetch_all(&mut *conn)
    .await?;
    let mut names: BTreeMap<i16, String> = BTreeMap::new();
    let mut found: BTreeMap<DateTime<Utc>, Vec<i16>> = BTreeMap::new();
    for (t, source_id, provider, name) in rows {
        if reader.sees(&provider) {
            names.insert(source_id, name);
            found.entry(t).or_default().push(source_id);
        }
    }
    found.retain(|_, sources| sources.len() > 1);
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let (days, sources): (Vec<DateTime<Utc>>, Vec<i16>) = found
        .iter()
        .flat_map(|(t, sources)| sources.iter().map(|id| (*t, *id)))
        .unzip();
    let feeds = feeds(conn, profile_id, metric, &days, &sources).await?;
    let feed = |t, source_id| feeds.get(&(t, source_id)).filter(|f| f.continuous);
    let hours = |source_id: i16, feed: &Feed, gaps| SourceHours {
        source_id,
        name: names.get(&source_id).cloned().unwrap_or_default(),
        hours: feed.hours.len(),
        gaps,
    };
    Ok(found
        .into_iter()
        .filter_map(|(t, sources)| {
            let shown_id = *shown.get(&t)?;
            let mine = feed(t, shown_id)?;
            let mut others: Vec<SourceHours> = sources
                .into_iter()
                .filter(|id| *id != shown_id)
                .filter_map(|id| {
                    let other = feed(t, id)?;
                    (other.hours.len() >= mine.hours.len() + MORE_HOURS).then(|| hours(id, other, other.beyond(mine)))
                })
                .collect();
            others.sort_by_key(|s| (Reverse(s.hours), s.source_id));
            (!others.is_empty()).then(|| PartialDay {
                t,
                shown: hours(shown_id, mine, Vec::new()),
                others,
            })
        })
        .collect())
}
