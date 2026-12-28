//! CGM (lane D): readings and the HL7 CGM IG summary. Interstitial glucose readings are LOINC 99504-3;
//! the summary follows the HL7 CGM IG profiles: mean glucose (97507-8), GMI, and the times-in-ranges
//! panel (106793-3: very low < 54, low 54-69, in range 70-180, high 181-250, very high > 250 mg/dL).
//! A summary is valid only with >= 70% sensor wear over 14 days (the international time-in-range
//! consensus); otherwise it says why it is not valid instead of a number. Information, not diagnosis.
//!
//! Percentages are shares of the readings, as the consensus and Nightscout's distribution report count
//! them. Readings closer than half the reading interval to the last one kept count once (as Nightscout's
//! `uniqSgv`), so two uploaders writing the same reading, or two sources of one sensor, do not count
//! twice, while a 1-minute sensor whose timestamps drift a few seconds keeps every reading.
//!
//! Wear is the share of the window the readings cover. Each reading covers one reading interval, and the
//! interval is read per stream (one sensor source) and per day, so a 5-minute sensor followed by a
//! 15-minute one is full wear, not two thirds. Several streams (a phone uploader and Nightscout, two
//! sensors) are merged once: the profile's source priority picks the stream, and a lower stream's
//! reading counts only where no higher stream covers that time, so the same minutes never count twice
//! and two feeds one minute apart are not one 1-minute sensor. Equal times keep the higher stream's
//! reading, then the lower value, so the summary never depends on the order rows come back in.
//! Priority picks the readings the figures count, not the time worn: a lower reading a higher stream
//! holds still covers its time, and the covered time is the union of every stream's spans, so adding a
//! feed never lowers wear and overlapping feeds never pass 100%.
//!
//! A sensor export marks a reading outside the sensor's range as Low or High, with no number. No figure
//! counts one (percentages, mean, GMI, and wear, which reads its minutes as not worn): `readings` is
//! what the figures count, and [`OutsideRange`] says how many marks of the window they leave out.

use chrono::{DateTime, Duration, Utc};
use ownhealth_core::error::{Error, Result};
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

/// The `wearable_sample.metric` of a CGM reading (mg/dL).
pub const METRIC: &str = "glucose_cgm";
pub const LOINC_READING: &str = "99504-3";
pub const LOINC_MEAN_GLUCOSE: &str = "97507-8";
pub const LOINC_TIR_PANEL: &str = "106793-3";
pub const VALID_WEAR_FRACTION: f64 = 0.70;
pub const DEFAULT_DAYS: i64 = 14;
/// The reading interval when the data cannot tell (most sensors write every 5 minutes).
pub const DEFAULT_INTERVAL_MINUTES: f64 = 5.0;

/// The Low and High marks of a window, which no figure of its summary counts: a reading under or over the
/// sensor's range, written in the export as a word. Counted from the files that carry such marks
/// (LibreView, Dexcom Clarity), each sensor's mark at one time once, however many files hold it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OutsideRange {
    /// Marks under the range. Null when none was found and a file is not counted: not known, never 0.
    pub below: Option<i64>,
    /// Marks over the range, by the same rule.
    pub above: Option<i64>,
    /// Files that may hold marks of this window but were read before marks were kept. When there are
    /// any, a count above is the least there are. The same file uploaded again is counted.
    pub exports_not_counted: i64,
}

/// One summary over `[start, end)`. Percentages are 0..100 of the readings.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CgmSummary {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    /// The readings with a number: what the mean, GMI and every percentage count.
    pub readings: i64,
    /// None for a summary of bare readings ([`summarize`], [`summarize_streams`]), which cannot tell.
    pub outside_range: Option<OutsideRange>,
    pub wear_fraction: f64,
    pub valid: bool,
    /// Why not valid (`no_readings`, `short_window`, `insufficient_wear`), when not.
    pub invalid_reason: Option<String>,
    pub mean_mg_dl: Option<f64>,
    pub gmi_percent: Option<f64>,
    pub very_low_pct: Option<f64>,
    pub low_pct: Option<f64>,
    pub in_range_pct: Option<f64>,
    pub high_pct: Option<f64>,
    pub very_high_pct: Option<f64>,
    /// The streams (sensor sources) whose readings the summary counts, highest priority first. Empty
    /// for a summary of bare readings ([`summarize`]).
    pub sources: Vec<i16>,
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// Readings closer than this are repeats whatever the interval: half the shortest sensor interval.
const REPEAT_SECONDS: i64 = 30;

/// Sorted readings with repeats less than `min_gap` after the last kept one dropped.
fn uniq(
    readings: &[(DateTime<Utc>, f64)],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    min_gap: Duration,
) -> Vec<(DateTime<Utc>, f64)> {
    let mut r: Vec<(DateTime<Utc>, f64)> = readings
        .iter()
        .copied()
        .filter(|(t, v)| *t >= start && *t < end && v.is_finite() && *v > 0.0)
        .collect();
    r.sort_by_key(|x| x.0);
    let mut out: Vec<(DateTime<Utc>, f64)> = Vec::with_capacity(r.len());
    for x in r {
        if out.last().is_none_or(|last| x.0 - last.0 >= min_gap) {
            out.push(x);
        }
    }
    out
}

/// GMI (%) from the mean glucose in mg/dL (Bergenstal et al., Diabetes Care 2018).
pub fn gmi(mean_mg_dl: f64) -> f64 {
    3.31 + 0.02392 * mean_mg_dl
}

/// The summary of `readings` (time, mg/dL) over `[start, end)` with the sensor's reading interval
/// (5 min for most sensors, 15 min for some Libre setups). Pure.
pub fn summarize(
    readings: &[(DateTime<Utc>, f64)],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    interval_minutes: f64,
) -> Result<CgmSummary> {
    if end <= start {
        return Err(Error::Invalid("the summary window ends before it starts".into()));
    }
    if !(interval_minutes.is_finite() && interval_minutes >= 1.0) {
        return Err(Error::Invalid(
            "the reading interval must be at least one minute".into(),
        ));
    }
    // half the interval: a repeat sits seconds from the reading it repeats, the next reading a whole
    // interval later, so jitter of a few seconds can never drop a reading or merge two
    let min_gap = Duration::seconds(((interval_minutes * 30.0) as i64).max(REPEAT_SECONDS));
    let r = uniq(readings, start, end, min_gap);
    let window_min = (end - start).num_seconds() as f64 / 60.0;
    let slots = (window_min / interval_minutes).ceil().max(1.0);
    let wear = (r.len() as f64 / slots).min(1.0);
    Ok(figures(&r, start, end, wear, Vec::new()))
}

/// The summary of kept readings `r` whose wear is `wear` (0..1): its validity, and its figures when valid.
fn figures(
    r: &[(DateTime<Utc>, f64)],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    wear: f64,
    sources: Vec<i16>,
) -> CgmSummary {
    let mut s = CgmSummary {
        start,
        end,
        readings: r.len() as i64,
        outside_range: None,
        wear_fraction: (wear * 1000.0).round() / 1000.0,
        valid: false,
        invalid_reason: None,
        mean_mg_dl: None,
        gmi_percent: None,
        very_low_pct: None,
        low_pct: None,
        in_range_pct: None,
        high_pct: None,
        very_high_pct: None,
        sources,
    };
    let reason = if r.is_empty() {
        Some("no_readings")
    } else if end - start < Duration::days(DEFAULT_DAYS) {
        Some("short_window")
    } else if wear < VALID_WEAR_FRACTION {
        Some("insufficient_wear")
    } else {
        None
    };
    if let Some(reason) = reason {
        s.invalid_reason = Some(reason.into());
        return s;
    }
    let n = r.len() as f64;
    let pct = |f: &dyn Fn(f64) -> bool| Some(round1(100.0 * r.iter().filter(|x| f(x.1)).count() as f64 / n));
    let mean = r.iter().map(|x| x.1).sum::<f64>() / n;
    s.valid = true;
    s.mean_mg_dl = Some(round1(mean));
    s.gmi_percent = Some(round1(gmi(mean)));
    s.very_low_pct = pct(&|v| v < 54.0);
    s.low_pct = pct(&|v| (54.0..70.0).contains(&v));
    s.in_range_pct = pct(&|v| (70.0..=180.0).contains(&v));
    s.high_pct = pct(&|v| v > 180.0 && v <= 250.0);
    s.very_high_pct = pct(&|v| v > 250.0);
    s
}

/// The reading intervals sensors write at, in minutes: Libre 2/3 read through xDrip or LibreLinkUp's
/// live feed (1), Dexcom, Medtronic and most others (5), LibreLinkUp's history (15).
pub const SENSOR_INTERVALS: [f64; 3] = [1.0, 5.0, 15.0];

/// The reading interval the data shows: the median gap between readings, snapped down to the nearest
/// interval a sensor writes at (`SENSOR_INTERVALS`). Wear is measured against this interval, so it must
/// not come from the gaps alone: a 5-minute sensor that loses every other reading has 10-minute gaps,
/// and an interval of 10 would read as full wear. Evenly sparse data at a real sensor interval (a
/// 5-minute sensor keeping one reading in three looks like a 15-minute one) cannot be told apart.
pub fn infer_interval(readings: &[(DateTime<Utc>, f64)]) -> f64 {
    let mut ts: Vec<DateTime<Utc>> = readings.iter().map(|r| r.0).collect();
    ts.sort();
    let mut gaps: Vec<i64> = ts
        .windows(2)
        .map(|w| (w[1] - w[0]).num_seconds())
        .filter(|g| *g >= REPEAT_SECONDS)
        .collect();
    if gaps.is_empty() {
        return DEFAULT_INTERVAL_MINUTES;
    }
    gaps.sort_unstable();
    let median = (gaps[gaps.len() / 2] as f64 / 60.0).round();
    SENSOR_INTERVALS
        .iter()
        .copied()
        .rfind(|i| *i <= median)
        .unwrap_or(SENSOR_INTERVALS[0])
}

/// One stream's readings: a sensor source, read at its own interval.
pub type Stream = (i16, Vec<(DateTime<Utc>, f64)>);

/// A kept reading: its time, its value, and the minutes it covers (its stream's interval that day).
type Kept = (DateTime<Utc>, f64, f64);

/// A time span `[from, to)`.
type Span = (DateTime<Utc>, DateTime<Utc>);

fn covers(k: &Kept, end: DateTime<Utc>) -> Span {
    (k.0, (k.0 + Duration::seconds((k.2 * 60.0) as i64)).min(end))
}

/// `spans` sorted and joined where they overlap or touch: the same time, each instant once.
fn union(mut spans: Vec<Span>) -> Vec<Span> {
    spans.sort();
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for (a, b) in spans {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Readings of `streams` (best first) merged once, as the module docs say; the time every stream's
/// readings cover, the readings priority left out included; and the streams that gave any.
///
/// The higher streams' spans are joined once per stream ([`union`]): disjoint and in time order. A
/// stream's readings come in time order too, so one cursor walks both. A reading is held when the first
/// joined span that ends after it starts within half its interval; every span before the cursor ends
/// at or before it, and every span after starts later. Each stream so costs O((n + m) log m) for its n
/// readings and m readings kept before it, not the n × m of a scan per reading.
fn merge(streams: &[Stream], start: DateTime<Utc>, end: DateTime<Utc>) -> (Vec<Kept>, Vec<Span>, Vec<i16>) {
    let mut kept: Vec<Kept> = Vec::new();
    let mut worn: Vec<Span> = Vec::new();
    let mut used = Vec::new();
    for (id, readings) in streams {
        let mut own: Vec<(DateTime<Utc>, f64)> = readings
            .iter()
            .copied()
            .filter(|(t, v)| *t >= start && *t < end && v.is_finite() && *v > 0.0)
            .collect();
        // equal times keep the lower value: never the order the rows came back in
        own.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let own = uniq(&own, start, end, Duration::seconds(REPEAT_SECONDS));
        let whole = infer_interval(&own);
        let mut days: std::collections::BTreeMap<chrono::NaiveDate, Vec<(DateTime<Utc>, f64)>> = Default::default();
        for r in &own {
            days.entry(r.0.date_naive()).or_default().push(*r);
        }
        let higher = union(kept.iter().map(|k| covers(k, end)).collect());
        let mut next = 0;
        let mut mine: Vec<Kept> = Vec::new();
        let mut last_worn: Option<DateTime<Utc>> = None;
        for day in days.values() {
            // a sensor change mid-window changes the cadence: the interval is read per day
            let every = if day.len() > 2 { infer_interval(day) } else { whole };
            let half = Duration::seconds(((every * 30.0) as i64).max(REPEAT_SECONDS));
            for &(t, v) in day {
                while higher.get(next).is_some_and(|(_, b)| *b <= t) {
                    next += 1;
                }
                let held = higher.get(next).is_some_and(|(a, _)| t + half > *a);
                let repeat = mine.last().is_some_and(|l| t - l.0 < half);
                let kept_here = !held && !repeat;
                if kept_here {
                    mine.push((t, v, every));
                }
                // the time a held reading covers is still worn; a repeat of the last worn one adds none
                if kept_here || last_worn.is_none_or(|w| t - w >= half) {
                    worn.push(covers(&(t, v, every), end));
                    last_worn = Some(t);
                }
            }
        }
        if !mine.is_empty() {
            used.push(*id);
            kept.extend(mine);
        }
    }
    kept.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    (kept, worn, used)
}

/// The summary of several streams (best first) over `[start, end)`: their readings merged once, wear
/// as the share of the window any stream's readings cover. Pure.
pub fn summarize_streams(streams: &[Stream], start: DateTime<Utc>, end: DateTime<Utc>) -> Result<CgmSummary> {
    if end <= start {
        return Err(Error::Invalid("the summary window ends before it starts".into()));
    }
    let (kept, worn, used) = merge(streams, start, end);
    let total: i64 = union(worn).iter().map(|(a, b)| (*b - *a).num_seconds()).sum();
    let wear = (total as f64 / (end - start).num_seconds() as f64).min(1.0);
    let readings: Vec<(DateTime<Utc>, f64)> = kept.iter().map(|k| (k.0, k.1)).collect();
    Ok(figures(&readings, start, end, wear, used))
}

/// The Low and High marks a profile's exports hold in `[start, end)`.
async fn outside_range(
    conn: &mut PgConnection,
    profile_id: Uuid,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<OutsideRange> {
    let (below, above): (i64, i64) = sqlx::query_as(
        "select count(*) filter (where x.side = 'below'), count(*) filter (where x.side = 'above') \
         from (select distinct on (provider, device, external_id, t) side from cgm_marker \
               where profile_id = $1 and t >= $2 and t < $3 \
               order by provider, device, external_id, t, document_id) x",
    )
    .bind(profile_id)
    .bind(start)
    .bind(end)
    .fetch_one(&mut *conn)
    .await?;
    // an import takes no reading dated more than a day ahead, and it makes the document's row itself, so
    // a file stored more than a day before the window starts holds nothing of it
    let exports_not_counted: i64 = sqlx::query_scalar(
        "select count(*) from document d where d.profile_id = $1 and d.status = 'active' \
         and d.flags ? 'cgm_csv' and d.flags #> '{cgm_csv,markers}' is null and d.created_at > $2",
    )
    .bind(profile_id)
    .bind(start - Duration::days(1))
    .fetch_one(&mut *conn)
    .await?;
    let known = |n: i64| (n > 0 || exports_not_counted == 0).then_some(n);
    Ok(OutsideRange {
        below: known(below),
        above: known(above),
        exports_not_counted,
    })
}

/// The summary of a profile's stored readings over the last `days` days before `end`, with the Low and
/// High marks its figures leave out.
pub async fn cgm_summary(
    conn: &mut PgConnection,
    profile_id: Uuid,
    end: DateTime<Utc>,
    days: i64,
) -> Result<CgmSummary> {
    if !(1..=90).contains(&days) {
        return Err(Error::Invalid("days must be between 1 and 90".into()));
    }
    let start = end - Duration::days(days);
    let rows: Vec<(i16, DateTime<Utc>, f32)> = sqlx::query_as(
        "select source_id, t, v from wearable_sample where profile_id = $1 and metric = $2 and t >= $3 and t < $4",
    )
    .bind(profile_id)
    .bind(METRIC)
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await?;
    // one stream per source, in the profile's priority for CGM glucose
    let order = ownhealth_ingest_structured::wearables::priority(&mut *conn, profile_id, METRIC).await?;
    let mut streams: Vec<Stream> = order.iter().map(|id| (*id, Vec::new())).collect();
    for (source, t, v) in rows {
        match streams.iter_mut().find(|s| s.0 == source) {
            Some(s) => s.1.push((t, f64::from(v))),
            None => streams.push((source, vec![(t, f64::from(v))])),
        }
    }
    let mut summary = summarize_streams(&streams, start, end)?;
    summary.outside_range = Some(outside_range(&mut *conn, profile_id, start, end).await?);
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(min: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).single().unwrap_or_default() + Duration::minutes(min)
    }

    fn series(days: i64, every: i64, f: impl Fn(i64) -> f64) -> Vec<(DateTime<Utc>, f64)> {
        (0..days * 1440 / every).map(|i| (at(i * every), f(i))).collect()
    }

    #[test]
    fn ranges_follow_the_consensus_boundaries() -> Result<()> {
        // 10 readings per value, one value per band edge
        let values = [53.0, 54.0, 69.0, 70.0, 180.0, 181.0, 250.0, 251.0];
        let r = series(14, 5, |i| values[(i as usize) % values.len()]);
        let s = summarize(&r, at(0), at(14 * 1440), 5.0)?;
        assert!(s.valid, "{s:?}");
        assert_eq!(s.very_low_pct, Some(12.5)); // 53
        assert_eq!(s.low_pct, Some(25.0)); // 54, 69
        assert_eq!(s.in_range_pct, Some(25.0)); // 70, 180
        assert_eq!(s.high_pct, Some(25.0)); // 181, 250
        assert_eq!(s.very_high_pct, Some(12.5)); // 251
        assert_eq!(s.wear_fraction, 1.0);
        Ok(())
    }

    #[test]
    fn mean_and_gmi() -> Result<()> {
        let r = series(14, 5, |_| 154.0);
        let s = summarize(&r, at(0), at(14 * 1440), 5.0)?;
        assert_eq!(s.mean_mg_dl, Some(154.0));
        // 3.31 + 0.02392 * 154 = 6.99
        assert_eq!(s.gmi_percent, Some(7.0));
        Ok(())
    }

    #[test]
    fn under_70_percent_wear_is_not_valid_and_shows_no_numbers() -> Result<()> {
        // readings on 9 of 14 days: 64% wear
        let r: Vec<_> = series(14, 5, |_| 120.0)
            .into_iter()
            .filter(|(t, _)| (*t - at(0)).num_days() < 9)
            .collect();
        let s = summarize(&r, at(0), at(14 * 1440), 5.0)?;
        assert!(!s.valid);
        assert_eq!(s.invalid_reason.as_deref(), Some("insufficient_wear"));
        assert!((s.wear_fraction - 9.0 / 14.0).abs() < 0.001, "{}", s.wear_fraction);
        assert_eq!((s.in_range_pct, s.mean_mg_dl, s.gmi_percent), (None, None, None));
        // 10 of 14 days: 71%, valid
        let r: Vec<_> = series(14, 5, |_| 120.0)
            .into_iter()
            .filter(|(t, _)| (*t - at(0)).num_days() < 10)
            .collect();
        assert!(summarize(&r, at(0), at(14 * 1440), 5.0)?.valid);
        Ok(())
    }

    #[test]
    fn a_short_window_or_no_data_is_not_valid() -> Result<()> {
        let r = series(7, 5, |_| 120.0);
        let s = summarize(&r, at(0), at(7 * 1440), 5.0)?;
        assert_eq!(s.invalid_reason.as_deref(), Some("short_window"));
        let s = summarize(&[], at(0), at(14 * 1440), 5.0)?;
        assert_eq!((s.readings, s.invalid_reason.as_deref()), (0, Some("no_readings")));
        assert!(summarize(&[], at(10), at(0), 5.0).is_err());
        assert!(summarize(&[], at(0), at(10), 0.0).is_err());
        Ok(())
    }

    #[test]
    fn repeats_within_half_an_interval_count_once_and_wear_counts_readings() -> Result<()> {
        let mut r = series(14, 5, |_| 100.0);
        // a second uploader writes every reading again 20 s later, all of them high
        let copies: Vec<_> = r.iter().map(|(t, _)| (*t + Duration::seconds(20), 300.0)).collect();
        r.extend(copies);
        let s = summarize(&r, at(0), at(14 * 1440), 5.0)?;
        assert_eq!(s.readings, 14 * 288);
        assert_eq!(s.in_range_pct, Some(100.0));
        assert_eq!(s.wear_fraction, 1.0);
        // an uploader that stamps the same readings 90 s late, at a 5-minute interval: still repeats
        let mut r = series(14, 5, |_| 100.0);
        let late: Vec<_> = r.iter().map(|(t, _)| (*t + Duration::seconds(90), 300.0)).collect();
        r.extend(late);
        let s = summarize(&r, at(0), at(14 * 1440), 5.0)?;
        assert_eq!((s.readings, s.in_range_pct), (14 * 288, Some(100.0)));
        // a 15-minute Libre setup read as 5-minute slots is a third of the wear
        let r = series(14, 15, |_| 100.0);
        assert!((summarize(&r, at(0), at(14 * 1440), 5.0)?.wear_fraction - 1.0 / 3.0).abs() < 0.001);
        assert_eq!(summarize(&r, at(0), at(14 * 1440), 15.0)?.wear_fraction, 1.0);
        Ok(())
    }

    #[test]
    fn the_interval_is_the_median_gap_snapped_to_a_sensor_interval() {
        assert_eq!(infer_interval(&series(1, 5, |_| 1.0)), 5.0);
        assert_eq!(infer_interval(&series(1, 15, |_| 1.0)), 15.0);
        assert_eq!(infer_interval(&series(1, 1, |_| 1.0)), 1.0);
        assert_eq!(infer_interval(&[]), DEFAULT_INTERVAL_MINUTES);
        assert_eq!(infer_interval(&series(1, 10, |_| 1.0)), 5.0);
        assert_eq!(infer_interval(&series(1, 3, |_| 1.0)), 1.0);
        assert_eq!(infer_interval(&series(1, 30, |_| 1.0)), 15.0);
    }

    /// `days` of readings every `every` minutes, each a few seconds off the minute, as uploaders write them.
    fn jittered(days: i64, every: i64) -> Vec<(DateTime<Utc>, f64)> {
        (0..days * 1440 / every)
            .map(|i| {
                (
                    at(i * every) + Duration::seconds([2, -2, 1, -3, 0][(i % 5) as usize]),
                    120.0,
                )
            })
            .collect()
    }

    #[test]
    fn a_fully_worn_sensor_with_jittered_timestamps_is_full_wear() -> Result<()> {
        for every in [1, 5, 15] {
            let r = jittered(14, every);
            let start = at(0) - Duration::seconds(30);
            let end = start + Duration::days(14);
            let interval = infer_interval(&uniq(&r, start, end, Duration::seconds(REPEAT_SECONDS)));
            assert_eq!(interval, every as f64);
            let s = summarize(&r, start, end, interval)?;
            assert!(s.valid, "every {every} min: {s:?}");
            assert_eq!(s.readings, 14 * 1440 / every, "every {every} min");
            assert!(s.wear_fraction >= 0.999, "every {every} min: {s:?}");
        }
        Ok(())
    }

    #[test]
    fn evenly_sparse_readings_do_not_look_like_full_wear() -> Result<()> {
        // a 5-minute sensor that lost every other reading for 14 days: half the wear, not valid
        let r: Vec<_> = series(14, 10, |_| 120.0);
        let interval = infer_interval(&r);
        assert_eq!(interval, 5.0);
        let s = summarize(&r, at(0), at(14 * 1440), interval)?;
        assert!((s.wear_fraction - 0.5).abs() < 0.001, "{s:?}");
        assert!(!s.valid);
        assert_eq!(s.invalid_reason.as_deref(), Some("insufficient_wear"));
        Ok(())
    }

    #[test]
    fn coverage_keeps_the_time_of_readings_priority_removed() -> Result<()> {
        // a full 15-minute feed below a 5-minute feed that misses every reading on the quarter hour:
        // the higher reading 5 minutes after each lower one holds it, so no lower reading counts, but
        // the time the lower feed covers was still worn
        let lower = series(14, 15, |_| 120.0);
        let higher: Vec<_> = series(14, 5, |_| 110.0)
            .into_iter()
            .filter(|(t, _)| (*t - at(0)).num_minutes() % 15 != 0)
            .collect();
        let alone = summarize_streams(&[(2, lower.clone())], at(0), at(14 * 1440))?;
        assert_eq!(alone.wear_fraction, 1.0, "{alone:?}");
        let s = summarize_streams(&[(1, higher), (2, lower)], at(0), at(14 * 1440))?;
        assert_eq!(s.wear_fraction, 1.0, "{s:?}");
        assert!(s.valid, "{s:?}");
        // the figures still come from the readings priority kept
        assert_eq!((s.sources.as_slice(), s.mean_mg_dl), (&[1][..], Some(110.0)));
        assert_eq!(s.readings, 14 * 1440 / 15 * 2);
        Ok(())
    }

    #[test]
    fn a_lower_reading_counts_only_where_no_higher_reading_covers_it() -> Result<()> {
        // pins the priority rule the merge keeps: the higher feed every 5 minutes on days 0-6 and 10-13,
        // the lower feed every 5 minutes 1 minute later on every day, so the lower one fills days 7-9
        // only, and its first reading after each higher run starts one interval after the last higher one
        let higher: Vec<_> = series(14, 5, |_| 100.0)
            .into_iter()
            .filter(|(t, _)| !(7..10).contains(&(*t - at(0)).num_days()))
            .collect();
        let lower: Vec<_> = series(14, 5, |_| 200.0)
            .into_iter()
            .map(|(t, v)| (t + Duration::minutes(1), v))
            .collect();
        let s = summarize_streams(&[(1, higher), (2, lower)], at(0), at(14 * 1440))?;
        assert_eq!(s.sources, [1, 2]);
        // 11 days of the higher feed, and the lower feed's readings from 00:01 on day 7 to 23:56 on day 9
        assert_eq!(s.readings, 11 * 288 + 3 * 288);
        assert_eq!(s.very_high_pct, Some(0.0));
        assert_eq!(s.high_pct, Some(round1(100.0 * (3 * 288) as f64 / (14 * 288) as f64)));
        assert_eq!(s.wear_fraction, 1.0);
        Ok(())
    }
}
