//! Write device samples into `wearable_sample` and rebuild the rollups of what changed.
//! Validate every source in a batch against the ingest policy before writing any rows.
//!
//! The unique key `(profile_id, metric, source_id, t)` makes every write idempotent. Two policies on a
//! sample that is already there:
//! - `Keep`: the first file to bring a sample owns it (Gadgetbridge exports, Nightscout readings);
//! - `Refresh`: a push may carry a newer value for the same bucket (Health Auto Export sums a minute or
//!   an hour that was still open at the previous push), so the value, the end and the UTC offset are
//!   replaced when one of them differs;
//! - `Adopt`: the newest file owns the samples it holds (Gadgetbridge exports are cumulative, so each
//!   holds the previous ones): a stored sample moves to the new document and takes its value and its
//!   UTC offset when the file states one (an offset already stored stays when it does not), and
//!   retracting an older export leaves what a newer one still holds.
//! - `Newer`: account exports (Garmin, Fitbit, Strava) are snapshots, and a later one can correct a
//!   day an earlier one held unfinished. The export with the later generation owns a key both hold:
//!   its newest reading, then its archive's first upload. Its document's flags keep it (`<flag>.latest`,
//!   `<flag>.uploaded`), so an older
//!   snapshot uploaded again, or imported again after a retraction, never takes a key back.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use ownhealth_core::providers::require_ingest;
use ownhealth_core::{Error, Result};
use ownhealth_ingest_structured::wearables;
use sqlx::PgConnection;
use uuid::Uuid;

/// Rows per INSERT statement.
const CHUNK: usize = 5_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub metric: &'static str,
    pub t: DateTime<Utc>,
    pub t_end: Option<DateTime<Utc>>,
    pub v: f64,
    /// The original UTC offset in minutes, when the source says it.
    pub tz: Option<i16>,
    /// `wearable_source.id`.
    pub source: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    Keep,
    Refresh,
    Adopt,
    /// `flag`: the document flag of the export kind; `latest`: this export's newest reading. A closed
    /// day total (`t_end` set) also takes over a stored open one (`t_end` null) that was its export's
    /// last day: a day first imported while it was still going on is finished by a later export. The
    /// export that takes a row owns it; retracting it queues the profile's other active exports for
    /// import again (`retract::reimport_kind`).
    Newer {
        flag: &'static str,
        latest: DateTime<Utc>,
    },
}

/// SQL: the generation of the export document `d`: its newest reading. An export whose generation is
/// not known (imported before exports kept one, and whose stored readings could not be read to find
/// it, `garmin_zip::resolve_legacy_exports`) counts as the newest: what cannot be ordered is never
/// replaced.
fn generation_sql(flag: &str) -> String {
    format!("coalesce(cast(d.flags -> cast({flag} as text) ->> 'latest' as timestamptz), 'infinity'::timestamptz)")
}

/// SQL: when the archive of export document `{d}` was first uploaded (`<flag>.uploaded`, the earliest
/// upload of the same archive file), else the document's own upload. The same archive sent again later
/// is filed as a new document when its projection changed (a day that ended since), and it must keep
/// the place of its first upload, or it would pass the exports that came between.
pub(crate) fn uploaded_sql(d: &str, flag: &str) -> String {
    format!("coalesce(cast({d}.flags -> cast({flag} as text) ->> 'uploaded' as timestamptz), {d}.created_at)")
}

/// SQL: the end of a day total that starts at `{t}`: 24 elapsed hours, as the import sets it, whatever
/// the session's time zone (`interval '1 day'` follows the zone's clock across a DST change).
fn day_after(t: &str) -> String {
    format!("({t} + interval '24 hours')")
}

/// SQL: the export that owns sample row `{row}` is of an older generation than this one, or there is
/// no active one. A generation is the export's newest reading, then its archive's first upload
/// ([`uploaded_sql`]). `flag`, `latest` and `doc` name the parameters holding the export flag, this
/// export's newest reading and its document.
fn older_owner(row: &str, flag: &str, latest: &str, doc: &str) -> String {
    format!(
        "not exists (select 1 from document d where d.id = {row}.document_id and d.status = 'active' \
         and ({generation}, {owner_uploaded}) >= (cast({latest} as timestamptz), \
         (select {uploaded} from document u where u.id = {doc})))",
        generation = generation_sql(flag),
        owner_uploaded = uploaded_sql("d", flag),
        uploaded = uploaded_sql("u", flag),
    )
}

/// SQL: an incoming sample whose end is `{end}` takes stored row `{row}` over: a closed day total
/// takes an open one whose day still held its export's newest reading (the day was going on when that
/// export was taken), and otherwise the export of the later generation owns the row ([`older_owner`]).
/// A day that ended before its export's newest reading was over when the export was taken, even when it
/// is stored without its end (an export imported before day totals kept one), so a closed total of an
/// older export never takes it.
fn takes_over(row: &str, end: &str, flag: &str, latest: &str, doc: &str) -> String {
    format!(
        "(({row}.t_end is null and {end} is not null and not exists (select 1 from document d \
         where d.id = {row}.document_id and d.status = 'active' and {generation} >= {end_of_day})) \
         or {older})",
        generation = generation_sql(flag),
        end_of_day = day_after(&format!("{row}.t")),
        older = older_owner(row, flag, latest, doc)
    )
}

/// The identity of a day total: its metric and the calendar day at its own UTC offset. Two totals of
/// one metric and source with the same local day are the same day, at whatever UTC instant each export
/// keyed it; two with different local days are different days, even at the same instant.
pub fn local_day(t: DateTime<Utc>, tz: Option<i16>) -> chrono::NaiveDate {
    (t + chrono::Duration::minutes(i64::from(tz.unwrap_or(0)))).date_naive()
}

/// [`local_day`] in SQL, for a row `{a}` with columns `t` and `tz`.
fn local_day_sql(a: &str) -> String {
    format!("cast((({a}.t at time zone 'UTC') + make_interval(mins => coalesce({a}.tz, 0))) as date)")
}

/// The distinct samples of a batch, as `insert` counts them in `Written::seen` (a value
/// `wearables::plausible` refuses is rejected, not seen).
pub fn distinct(samples: &[Sample]) -> i64 {
    samples
        .iter()
        .filter(|s| wearables::plausible(s.metric, s.v))
        .map(|s| (s.metric, s.source, s.t))
        .collect::<BTreeSet<_>>()
        .len() as i64
}

/// The reason code of a value no body or device could produce, in import summaries and run outcomes.
pub const INVALID_VALUE: &str = "invalid_value";

/// What a write did. `seen` counts distinct samples after merging repeats inside the batch;
/// `rejected` counts samples no body or device could produce (`wearables::plausible`), never stored.
/// A parser that rejects values itself adds them to `rejected` too ([`Written::reject`]), so every
/// impossible value reaches the summary through this one counter ([`Written::left_out`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Written {
    pub seen: i64,
    pub new: i64,
    pub refreshed: i64,
    pub rejected: i64,
}

impl Written {
    /// Samples that were already stored (refreshed or not).
    pub fn duplicate(&self) -> i64 {
        self.seen - self.new
    }

    /// Count `n` values the parser rejected before the write as rejected by it.
    pub fn reject(&mut self, n: i64) {
        self.rejected += n;
    }

    /// What the write left out, by reason, for an import summary: `duplicate` (already stored) and
    /// [`INVALID_VALUE`], each only when there are any. Their sum is the summary's skip count.
    pub fn left_out(&self) -> impl Iterator<Item = (&'static str, i64)> + use<> {
        [("duplicate", self.duplicate()), (INVALID_VALUE, self.rejected)]
            .into_iter()
            .filter(|(_, n)| *n > 0)
    }

    /// Add the rejected values to a run's skipped counts, under [`INVALID_VALUE`] (a run counts its
    /// duplicates apart).
    pub fn count_rejected(&self, skipped: &mut BTreeMap<String, i64>) {
        if self.rejected > 0 {
            *skipped.entry(INVALID_VALUE.into()).or_default() += self.rejected;
        }
    }

    /// Add another batch's counts (`insert` per batch, then one `rebuild`).
    pub fn add(&mut self, o: Written) {
        self.seen += o.seen;
        self.new += o.new;
        self.refreshed += o.refreshed;
        self.rejected += o.rejected;
    }
}

/// What a series of `insert`s changed, for one rollup rebuild at the end (`rebuild`).
#[derive(Debug, Clone, Default)]
pub struct Touched {
    metrics: BTreeSet<String>,
    sources: BTreeSet<i16>,
    /// The first and last sample time written, so the rebuild stays near them.
    span: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

/// The `wearable_source` of one device, linked to the connector `source` that brings it.
pub async fn device_source(
    conn: &mut PgConnection,
    profile_id: Uuid,
    provider: &str,
    device: Option<&str>,
    external_id: Option<&str>,
    source_id: Option<Uuid>,
) -> Result<i16> {
    let id = wearables::source_id(&mut *conn, profile_id, provider, device, external_id).await?;
    if let Some(s) = source_id {
        sqlx::query("update wearable_source set source_id = $2 where id = $1 and source_id is distinct from $2")
            .bind(id)
            .bind(s)
            .execute(conn)
            .await?;
    }
    Ok(id)
}

/// Insert `samples` for one profile, then rebuild the rollups of the metrics and sources that changed,
/// near the times written (`wearables::recompute_rollups_between`).
/// Repeats inside the batch (same metric, source and time) collapse to the last one.
pub async fn write(
    conn: &mut PgConnection,
    profile_id: Uuid,
    document_id: Option<Uuid>,
    samples: Vec<Sample>,
    conflict: Conflict,
) -> Result<Written> {
    let mut touched = Touched::default();
    let w = insert(&mut *conn, profile_id, document_id, samples, conflict, &mut touched).await?;
    rebuild(conn, profile_id, touched).await?;
    Ok(w)
}

impl Touched {
    fn mark(&mut self, metric: String, source: i16, t: DateTime<Utc>) {
        self.metrics.insert(metric);
        self.sources.insert(source);
        let (lo, hi) = self.span.get_or_insert((t, t));
        *lo = (*lo).min(t);
        *hi = (*hi).max(t);
    }
}

/// One metric of one delivery that holds every bucket of its source in `[lo, hi)`: what the phone
/// sends for a range replaces what it sent for that range before (`retire_superseded`).
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub metric: &'static str,
    pub lo: DateTime<Utc>,
    pub hi: DateTime<Utc>,
    /// The bucket starts the delivery holds: they stay, refreshed in place.
    pub keep: Vec<DateTime<Utc>>,
}

/// The windows of a delivery's samples, one per metric: from the first sample's start to the last
/// one's end. A bucket without its end lasts until the metric's next bucket; the last one lasts as long
/// as the shortest step between two buckets of the metric (an hour of hourly buckets), or of the whole
/// delivery when the metric has one bucket (the app buckets every metric of a push alike), and at least
/// until the delivery's last reading, since the push covers one range for all its metrics. A push whose
/// only reading is one bucket without its end says nothing of where that bucket ends, and its window
/// ends just past its start. Metrics in `lossy` lost points of the delivery, so it does not hold all of
/// their range and they get no window; so do metrics with a value `insert` rejects
/// (`wearables::plausible`): a refused value never revises what is stored.
pub fn windows(samples: &[Sample], lossy: &BTreeSet<&'static str>) -> Vec<Window> {
    let mut out: BTreeMap<&'static str, Window> = BTreeMap::new();
    let mut open: BTreeMap<&'static str, BTreeSet<DateTime<Utc>>> = BTreeMap::new();
    let refused: BTreeSet<&'static str> = samples
        .iter()
        .filter(|s| !wearables::plausible(s.metric, s.v))
        .map(|s| s.metric)
        .collect();
    for s in samples
        .iter()
        .filter(|s| !lossy.contains(s.metric) && !refused.contains(s.metric))
    {
        let end = s.t_end.filter(|e| *e > s.t);
        if end.is_none() {
            open.entry(s.metric).or_default().insert(s.t);
        }
        let end = end.unwrap_or(s.t + chrono::Duration::microseconds(1));
        let w = out.entry(s.metric).or_insert_with(|| Window {
            metric: s.metric,
            lo: s.t,
            hi: end,
            keep: Vec::new(),
        });
        w.lo = w.lo.min(s.t);
        w.hi = w.hi.max(end);
        w.keep.push(s.t);
    }
    let step_of =
        |starts: &BTreeSet<DateTime<Utc>>| starts.iter().zip(starts.iter().skip(1)).map(|(a, b)| *b - *a).min();
    let shortest = open.values().filter_map(step_of).min();
    // the delivery's last reading, of any metric: lossy ones too, they were in the push's range
    let last_reading = samples
        .iter()
        .filter(|s| wearables::plausible(s.metric, s.v))
        .map(|s| s.t_end.filter(|e| *e > s.t).unwrap_or(s.t))
        .max();
    for (metric, starts) in &open {
        let (Some(last), Some(w)) = (starts.last(), out.get_mut(metric)) else {
            continue;
        };
        if let Some(step) = step_of(starts).or(shortest) {
            w.hi = w.hi.max(*last + step);
        }
        if let Some(end) = last_reading {
            w.hi = w.hi.max(end);
        }
    }
    out.into_values().collect()
}

/// Retire the samples of `source` a newer delivery replaced: those of the window's metric that
/// overlap `[lo, hi)` at a start the delivery no longer holds. A night the watch revised from 23:00 to
/// 23:15, or an hour the phone sent as two half hours and then as one, is then stored once; a nap or
/// a bucket outside the window stays. Returns how many went; their rollups rebuild with `touched`.
pub async fn retire_superseded(
    conn: &mut PgConnection,
    profile_id: Uuid,
    source: i16,
    window: &Window,
    touched: &mut Touched,
) -> Result<i64> {
    let gone: Vec<DateTime<Utc>> = sqlx::query_scalar(
        "delete from wearable_sample where profile_id = $1 and source_id = $2 and metric = $3 \
         and t < $5 and coalesce(t_end, t + interval '1 microsecond') > $4 and not (t = any($6)) returning t",
    )
    .bind(profile_id)
    .bind(source)
    .bind(window.metric)
    .bind(window.lo)
    .bind(window.hi)
    .bind(&window.keep)
    .fetch_all(&mut *conn)
    .await?;
    for t in &gone {
        touched.mark(window.metric.to_string(), source, *t);
    }
    Ok(gone.len() as i64)
}

/// Settle the day totals an export keys at its local midnight (Garmin's daily summary: steps, calories,
/// resting heart rate of one calendar day) by their day identity ([`local_day`]), not their instant:
/// - inside the batch, one total per metric and local day: a closed one over an open one, else the
///   later one in the archive (the same day at two offsets would otherwise count twice);
/// - against a stored total of the same local day at another instant (the other export saw another
///   UTC offset that day), the rule of `Conflict::Newer` ([`takes_over`]) keeps one: a stored total it
///   takes is retired here, and an incoming one it does not take is left out;
/// - against a stored total of another local day at the same instant (a day at -10:00 and the next at
///   +14:00 share their UTC midnight), the incoming one is left out and counted as a collision: the
///   key cannot hold both, and it is never an update of the same day. Two such days inside the batch
///   are a collision too: the later day stays.
///
/// An incoming total retires a stored one only when no other stored total leaves it out. A value
/// `wearables::plausible` refuses takes no part: it is handed on untouched, for `insert` to count as
/// rejected, and never retires, replaces or shadows a stored total.
///
/// Returns the samples to insert and how many were left out as the same day or as a collision.
pub async fn settle_local_days(
    conn: &mut PgConnection,
    profile_id: Uuid,
    document_id: Uuid,
    source: i16,
    samples: Vec<Sample>,
    conflict: Conflict,
    touched: &mut Touched,
) -> Result<SettledDays> {
    let mut out = SettledDays::default();
    let Conflict::Newer { flag, latest } = conflict else {
        out.samples = samples;
        return Ok(out);
    };
    let (samples, refused): (Vec<Sample>, Vec<Sample>) =
        samples.into_iter().partition(|s| wearables::plausible(s.metric, s.v));
    let mut by_day: BTreeMap<(&'static str, chrono::NaiveDate), Sample> = BTreeMap::new();
    for s in samples {
        match by_day.entry((s.metric, local_day(s.t, s.tz))) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(s);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                out.same_day += 1;
                if !(slot.get().t_end.is_some() && s.t_end.is_none()) {
                    slot.insert(s);
                }
            }
        }
    }
    // two local days at one storage key (a day at -10:00 and the next at +14:00): the key holds one
    let mut by_key: BTreeMap<(&'static str, DateTime<Utc>), Sample> = BTreeMap::new();
    for s in by_day.into_values() {
        if by_key.insert((s.metric, s.t), s).is_some() {
            out.collisions += 1;
        }
    }
    let samples: Vec<Sample> = by_key.into_values().collect();
    if samples.is_empty() {
        out.samples = refused;
        return Ok(out);
    }
    let metrics: Vec<&str> = samples.iter().map(|s| s.metric).collect();
    let ts: Vec<DateTime<Utc>> = samples.iter().map(|s| s.t).collect();
    let tzs: Vec<Option<i16>> = samples.iter().map(|s| s.tz).collect();
    let ends: Vec<Option<DateTime<Utc>>> = samples.iter().map(|s| s.t_end).collect();
    let sql = format!(
        "select cast(x.i as bigint), w.t, w.t = x.t, {lw} = {lx}, {takes} from unnest(cast($3 as text[]), \
         cast($4 as timestamptz[]), cast($5 as smallint[]), cast($9 as timestamptz[])) with ordinality \
         as x(m, t, tz, te, i) join (select s.*, s.tz_offset_min as tz from wearable_sample s \
         where s.profile_id = $1 and s.source_id = $6 and (s.t_end is null or s.t_end = {closed})) w \
         on w.metric = x.m and w.t > x.t - interval '2 days' and w.t < x.t + interval '2 days' \
         and (w.t = x.t or {lw} = {lx})",
        takes = takes_over("w", "x.te", "$7", "$8", "$2"),
        closed = day_after("s.t"),
        lw = local_day_sql("w"),
        lx = local_day_sql("x"),
    );
    let found: Vec<(i64, DateTime<Utc>, bool, bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(profile_id)
        .bind(document_id)
        .bind(&metrics)
        .bind(&ts)
        .bind(&tzs)
        .bind(source)
        .bind(flag)
        .bind(latest)
        .bind(&ends)
        .fetch_all(&mut *conn)
        .await?;
    // Each incoming total is decided on every stored total it meets first; only one that passes all of
    // them retires anything, so a total left out never takes a stored one with it.
    let mut verdicts: BTreeMap<usize, Verdict> = BTreeMap::new();
    let mut retire: Vec<(usize, DateTime<Utc>)> = Vec::new();
    for (i, stored_t, same_instant, same_day, takes) in found {
        let i = usize::try_from(i - 1).unwrap_or(usize::MAX);
        if i >= samples.len() {
            continue;
        }
        let verdict = verdicts.entry(i).or_insert(Verdict::Kept);
        match (same_instant, same_day) {
            // the same key and day: the insert settles it
            (true, true) => {}
            (true, false) => *verdict = Verdict::Collision,
            (false, _) if takes => retire.push((i, stored_t)),
            (false, _) => {
                if *verdict == Verdict::Kept {
                    *verdict = Verdict::SameDay;
                }
            }
        }
    }
    let mut dropped: BTreeSet<usize> = BTreeSet::new();
    for (i, verdict) in verdicts {
        match verdict {
            Verdict::Kept => continue,
            Verdict::SameDay => out.same_day += 1,
            Verdict::Collision => out.collisions += 1,
        }
        dropped.insert(i);
    }
    let retire: Vec<(&'static str, DateTime<Utc>)> = retire
        .into_iter()
        .filter(|(i, _)| !dropped.contains(i))
        .map(|(i, t)| (samples[i].metric, t))
        .collect();
    for (metric, t) in retire {
        let gone = sqlx::query(
            "delete from wearable_sample where profile_id = $1 and source_id = $2 and metric = $3 and t = $4",
        )
        .bind(profile_id)
        .bind(source)
        .bind(metric)
        .bind(t)
        .execute(&mut *conn)
        .await?;
        if gone.rows_affected() > 0 {
            touched.mark(metric.to_string(), source, t);
        }
    }
    out.samples = samples
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !dropped.contains(i))
        .map(|(_, s)| s)
        .collect();
    out.samples.extend(refused);
    Ok(out)
}

/// What [`settle_local_days`] decides for one incoming total, on all the stored totals it meets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Kept,
    /// A stored export holds its day at another instant and is not taken over.
    SameDay,
    /// Another local day is stored at its instant.
    Collision,
}

/// What [`settle_local_days`] kept, and what it left out.
#[derive(Debug, Default)]
pub struct SettledDays {
    pub samples: Vec<Sample>,
    /// Totals of a day this batch or a stored export already holds at another instant.
    pub same_day: i64,
    /// Totals of another local day at an instant a stored total holds.
    pub collisions: i64,
}

/// Move the detail readings `keys` (metric, start) of export `document_id`, which it filed under its
/// own source `primary` before details had a source of their own, to `detail`. The caller reads the
/// keys from the export's own record of which file each reading came from, never from the time of
/// day. Without the move, a window spanning both keeps only one of the two sources and the older days
/// drop out of the series. A key both sources hold keeps the copy of the later generation
/// (`Conflict::Newer`): `conflict` is the legacy export's own, its generation read from its stored
/// readings. Returns how many readings moved or went.
#[allow(clippy::too_many_arguments)]
pub async fn move_legacy_details(
    conn: &mut PgConnection,
    profile_id: Uuid,
    document_id: Uuid,
    primary: i16,
    detail: i16,
    keys: &[(&'static str, DateTime<Utc>)],
    conflict: Conflict,
    touched: &mut Touched,
) -> Result<i64> {
    if keys.is_empty() || primary == detail {
        return Ok(0);
    }
    let Conflict::Newer { flag, latest } = conflict else {
        return Err(Error::Invalid(
            "a legacy export moves its details by its generation".into(),
        ));
    };
    let metrics: Vec<&str> = keys.iter().map(|k| k.0).collect();
    let ts: Vec<DateTime<Utc>> = keys.iter().map(|k| k.1).collect();
    let of_doc = "s.profile_id = $1 and s.source_id = $2 and s.document_id = $4 \
         and (s.metric, s.t) in (select * from unnest(cast($5 as text[]), cast($6 as timestamptz[])))";
    // a detail copy an export of an older generation wrote while the legacy one could not be read
    let older: Vec<(String, DateTime<Utc>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "delete from wearable_sample x where x.profile_id = $1 and x.source_id = $3 \
         and exists (select 1 from wearable_sample s where {of_doc} and s.metric = x.metric and s.t = x.t) \
         and {older} returning x.metric, x.t",
        older = older_owner("x", "$7", "$8", "$4"),
    )))
    .bind(profile_id)
    .bind(primary)
    .bind(detail)
    .bind(document_id)
    .bind(&metrics)
    .bind(&ts)
    .bind(flag)
    .bind(latest)
    .fetch_all(&mut *conn)
    .await?;
    for (metric, t) in &older {
        touched.mark(metric.clone(), detail, *t);
    }
    let gone: Vec<(String, DateTime<Utc>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "delete from wearable_sample s where {of_doc} and exists (select 1 from wearable_sample d \
         where d.profile_id = s.profile_id and d.metric = s.metric and d.source_id = $3 and d.t = s.t) \
         returning s.metric, s.t"
    )))
    .bind(profile_id)
    .bind(primary)
    .bind(detail)
    .bind(document_id)
    .bind(&metrics)
    .bind(&ts)
    .fetch_all(&mut *conn)
    .await?;
    let moved: Vec<(String, DateTime<Utc>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update wearable_sample s set source_id = $3 where {of_doc} returning s.metric, s.t"
    )))
    .bind(profile_id)
    .bind(primary)
    .bind(detail)
    .bind(document_id)
    .bind(&metrics)
    .bind(&ts)
    .fetch_all(&mut *conn)
    .await?;
    for (metric, t) in gone.iter().chain(&moved) {
        touched.mark(metric.clone(), primary, *t);
        touched.mark(metric.clone(), detail, *t);
    }
    Ok((older.len() + gone.len() + moved.len()) as i64)
}

/// The indexes of the `samples` a stored reading of their metric and source overlaps at another start:
/// a delivery that came later revised that range (a night moved from 01:00 to 01:30), so a retried
/// older push must not put its interval back. A sample at the very start a stored one holds is not
/// covered (the insert's conflict rule settles it).
///
/// A stored bucket without its end lasts as [`windows`] reads one: until the next bucket of its metric
/// and source, but never longer than the step to its neighbours (an hourly bucket covers its hour, and
/// a half hour sent late inside it is covered too). A bucket with no neighbour covers its start only.
pub async fn covered(conn: &mut PgConnection, profile_id: Uuid, samples: &[Sample]) -> Result<BTreeSet<usize>> {
    if samples.is_empty() {
        return Ok(BTreeSet::new());
    }
    let metrics: Vec<&str> = samples.iter().map(|s| s.metric).collect();
    let ts: Vec<DateTime<Utc>> = samples.iter().map(|s| s.t).collect();
    let ends: Vec<Option<DateTime<Utc>>> = samples.iter().map(|s| s.t_end).collect();
    let srcs: Vec<i16> = samples.iter().map(|s| s.source).collect();
    let covered: Vec<i64> = sqlx::query_scalar(
        "select cast(x.i as bigint) from unnest(cast($2 as text[]), cast($3 as timestamptz[]), \
         cast($4 as timestamptz[]), cast($5 as smallint[])) with ordinality as x(m, t, te, s, i) \
         where exists (select 1 from wearable_sample w where w.profile_id = $1 and w.source_id = x.s \
         and w.metric = x.m and w.t <> x.t and w.t < coalesce(x.te, x.t + interval '1 microsecond') \
         and coalesce(w.t_end, least( \
           (select min(n.t) from wearable_sample n where n.profile_id = w.profile_id \
            and n.source_id = w.source_id and n.metric = w.metric and n.t > w.t), \
           w.t + (w.t - (select max(p.t) from wearable_sample p where p.profile_id = w.profile_id \
            and p.source_id = w.source_id and p.metric = w.metric and p.t < w.t))), \
           w.t + interval '1 microsecond') > x.t)",
    )
    .bind(profile_id)
    .bind(&metrics)
    .bind(&ts)
    .bind(&ends)
    .bind(&srcs)
    .fetch_all(&mut *conn)
    .await?;
    Ok(covered
        .into_iter()
        .filter_map(|i| usize::try_from(i - 1).ok())
        .collect())
}

/// Rebuild the rollups of what the inserts touched.
pub async fn rebuild(conn: &mut PgConnection, profile_id: Uuid, touched: Touched) -> Result<()> {
    if !touched.metrics.is_empty() {
        let metrics: Vec<String> = touched.metrics.into_iter().collect();
        let sources: Vec<i16> = touched.sources.into_iter().collect();
        wearables::recompute_rollups_between(&mut *conn, profile_id, Some(&metrics), Some(&sources), touched.span)
            .await?;
    }
    Ok(())
}

/// Insert one batch without rebuilding rollups; what it touched is added to `touched`.
pub async fn insert(
    conn: &mut PgConnection,
    profile_id: Uuid,
    document_id: Option<Uuid>,
    samples: Vec<Sample>,
    conflict: Conflict,
    touched: &mut Touched,
) -> Result<Written> {
    if samples.is_empty() {
        return Ok(Written::default());
    }
    let sources: BTreeSet<i16> = samples.iter().map(|s| s.source).collect();
    let sources: Vec<i16> = sources.into_iter().collect();
    let providers: Vec<String> =
        sqlx::query_scalar("select provider from wearable_source where profile_id = $1 and id = any($2)")
            .bind(profile_id)
            .bind(&sources)
            .fetch_all(&mut *conn)
            .await?;
    if providers.len() != sources.len() {
        return Err(Error::NotFound(
            "Wearable source is unavailable for this profile.".into(),
        ));
    }
    for provider in providers {
        require_ingest(&provider)?;
    }

    let mut unique: BTreeMap<(&'static str, i16, DateTime<Utc>), Sample> = BTreeMap::new();
    let mut rejected = 0;
    for s in samples {
        // the one check every device writer passes: an impossible number (a negative count, an SpO2
        // above 100 %, a value past a 4-byte real) is counted, never stored or averaged
        if wearables::plausible(s.metric, s.v) {
            unique.insert((s.metric, s.source, s.t), s);
        } else {
            rejected += 1;
        }
    }
    let rows: Vec<Sample> = unique.into_values().collect();
    let mut out = Written {
        seen: rows.len() as i64,
        rejected,
        ..Written::default()
    };
    let on_conflict = match conflict {
        Conflict::Keep => "on conflict do nothing".to_string(),
        Conflict::Refresh => "on conflict (profile_id, metric, source_id, t) do update set v = excluded.v, \
             t_end = excluded.t_end, tz_offset_min = excluded.tz_offset_min \
             where wearable_sample.v is distinct from excluded.v \
             or wearable_sample.t_end is distinct from excluded.t_end \
             or wearable_sample.tz_offset_min is distinct from excluded.tz_offset_min"
            .to_string(),
        Conflict::Adopt => "on conflict (profile_id, metric, source_id, t) do update set \
             document_id = excluded.document_id, v = excluded.v, \
             tz_offset_min = coalesce(excluded.tz_offset_min, wearable_sample.tz_offset_min) \
             where wearable_sample.document_id is distinct from excluded.document_id \
             or wearable_sample.v is distinct from excluded.v \
             or wearable_sample.tz_offset_min is distinct from coalesce(excluded.tz_offset_min, wearable_sample.tz_offset_min)"
            .to_string(),
        Conflict::Newer { .. } => format!(
            "on conflict (profile_id, metric, source_id, t) do update set document_id = excluded.document_id, \
             v = excluded.v, t_end = excluded.t_end, tz_offset_min = excluded.tz_offset_min \
             where wearable_sample.document_id is distinct from excluded.document_id and {}",
            takes_over("wearable_sample", "excluded.t_end", "$9", "$10", "$2")
        ),
    };
    // `inserted`: the row was not there before this statement (its snapshot does not see the rows the
    // statement itself writes). Not `xmax = 0`: a partitioned wearable_sample (ownhealth-ops
    // partition.rs) cannot return a system column. One race differs from `xmax = 0`: a row another
    // transaction committed after this statement's snapshot, which ON CONFLICT DO UPDATE then updates,
    // counts as new instead of refreshed. Only the Written counts move; the rows are the same.
    let sql = format!(
        "insert into wearable_sample (profile_id, metric, t, t_end, v, tz_offset_min, source_id, document_id) \
         select $1, x.m, x.t, x.te, x.v, x.tz, x.s, $2 from unnest(cast($3 as text[]), cast($4 as timestamptz[]), \
         cast($5 as timestamptz[]), cast($6 as real[]), cast($7 as smallint[]), cast($8 as smallint[])) \
         as x(m, t, te, v, tz, s) {on_conflict} returning not exists (select 1 from wearable_sample o \
         where o.profile_id = wearable_sample.profile_id and o.metric = wearable_sample.metric \
         and o.source_id = wearable_sample.source_id and o.t = wearable_sample.t) as inserted, metric, source_id, t"
    );
    for chunk in rows.chunks(CHUNK) {
        let metrics: Vec<&str> = chunk.iter().map(|s| s.metric).collect();
        let ts: Vec<DateTime<Utc>> = chunk.iter().map(|s| s.t).collect();
        let ends: Vec<Option<DateTime<Utc>>> = chunk.iter().map(|s| s.t_end).collect();
        let vs: Vec<f32> = chunk.iter().map(|s| s.v as f32).collect();
        let tzs: Vec<Option<i16>> = chunk.iter().map(|s| s.tz).collect();
        let srcs: Vec<i16> = chunk.iter().map(|s| s.source).collect();
        let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(profile_id)
            .bind(document_id)
            .bind(&metrics)
            .bind(&ts)
            .bind(&ends)
            .bind(&vs)
            .bind(&tzs)
            .bind(&srcs);
        if let Conflict::Newer { flag, latest } = conflict {
            query = query.bind(flag).bind(latest);
        }
        let changed: Vec<(bool, String, i16, DateTime<Utc>)> = query.fetch_all(&mut *conn).await?;
        for (inserted, metric, source, t) in changed {
            out.new += i64::from(inserted);
            out.refreshed += i64::from(!inserted);
            touched.mark(metric, source, t);
        }
    }
    Ok(out)
}
