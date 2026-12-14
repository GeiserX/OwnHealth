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
    /// `Keep`, except that a closed total (`t_end` set) takes over a stored open one (`t_end` null):
    /// a day first imported while it was still going on is finished by a later export. The later
    /// export then owns the row; retracting it queues the profile's other active exports for import
    /// again (`retract::reimport_kind`), so the earlier export's total comes back.
    KeepOrClose,
    Refresh,
    Adopt,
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
        Conflict::Keep => "on conflict do nothing",
        Conflict::KeepOrClose => {
            "on conflict (profile_id, metric, source_id, t) do update set document_id = excluded.document_id, \
             v = excluded.v, t_end = excluded.t_end, tz_offset_min = coalesce(excluded.tz_offset_min, \
             wearable_sample.tz_offset_min) where wearable_sample.t_end is null and excluded.t_end is not null"
        }
        Conflict::Refresh => {
            "on conflict (profile_id, metric, source_id, t) do update set v = excluded.v, t_end = excluded.t_end, \
             tz_offset_min = excluded.tz_offset_min where wearable_sample.v is distinct from excluded.v \
             or wearable_sample.t_end is distinct from excluded.t_end \
             or wearable_sample.tz_offset_min is distinct from excluded.tz_offset_min"
        }
        Conflict::Adopt => {
            "on conflict (profile_id, metric, source_id, t) do update set document_id = excluded.document_id, \
             v = excluded.v, tz_offset_min = coalesce(excluded.tz_offset_min, wearable_sample.tz_offset_min) \
             where wearable_sample.document_id is distinct from excluded.document_id \
             or wearable_sample.v is distinct from excluded.v \
             or wearable_sample.tz_offset_min is distinct from coalesce(excluded.tz_offset_min, wearable_sample.tz_offset_min)"
        }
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
        let changed: Vec<(bool, String, i16, DateTime<Utc>)> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(profile_id)
            .bind(document_id)
            .bind(&metrics)
            .bind(&ts)
            .bind(&ends)
            .bind(&vs)
            .bind(&tzs)
            .bind(&srcs)
            .fetch_all(&mut *conn)
            .await?;
        for (inserted, metric, source, t) in changed {
            out.new += i64::from(inserted);
            out.refreshed += i64::from(!inserted);
            touched.metrics.insert(metric);
            touched.sources.insert(source);
            let (lo, hi) = touched.span.get_or_insert((t, t));
            *lo = (*lo).min(t);
            *hi = (*hi).max(t);
        }
    }
    Ok(out)
}
