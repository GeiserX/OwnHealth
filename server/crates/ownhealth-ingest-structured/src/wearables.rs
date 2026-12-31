//! Wearable samples, rollups and the source-priority rule (`wearables/__init__.py`; connectors.md 4,
//! architecture.md 6.4).
//!
//! Samples keep UTC (`t`) plus the original offset (`tz_offset_min`). Rollups are stored per source:
//! hourly buckets on the UTC hour, daily buckets on the local calendar date of the sample (stored as
//! that date at 00:00 UTC). Sleep counts on the date of waking: each stage is dated by the end of its
//! night.
//!
//! Source priority applies at query time, never at ingest: every raw sample is kept, and a daily
//! series takes, for each day, the highest-priority source that has data that day. That stops an
//! iPhone and an Apple Watch both counting the same steps. A `source_priority` row overrides the
//! default order (Watch, then iPhone, then anything else).
//!
//! HRV is the exception: each vendor measures it its own way, so an HRV series takes one source for
//! the whole window (the best one with data there) and names the sources it left out.
//!
//! The provider policy (`data/connectors/providers.yaml`) applies at query time too: a series read as
//! [`Reader::Shared`] (MCP) leaves out every provider the policy withholds and counts the buckets it
//! left out; only the Wearables page and its REST routes read as [`Reader::WearablesPage`].

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::Result;
pub use ownhealth_core::providers::Reader;
use ownhealth_core::providers::require_ingest;
use ownhealth_core::pyjson::{f32_json, py_isoformat_utc, pydantic_datetime_utc};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metric {
    pub key: String,
    pub unit: &'static str,
    /// `sum`: the day value is the total; `mean`: the day value is the average.
    pub agg: &'static str,
    /// One reading per day or night: coverage is 1 when present.
    pub daily: bool,
    pub label_en: String,
    pub label_es: String,
    /// The label in the registry languages beyond es and en ([`LABELS`]).
    pub more: &'static [(&'static str, &'static str)],
}

impl Metric {
    /// The label in each language [`METRICS`] and [`LABELS`] carry, for `langs::pick`.
    pub fn labels(&self) -> Vec<(&'static str, &str)> {
        let es_en = [("es", &self.label_es), ("en", &self.label_en)];
        es_en
            .into_iter()
            .map(|(l, t)| (l, t.as_str()))
            .chain(self.more.iter().copied())
            .collect()
    }
}

/// The registry languages a metric label or the left-out line lacks: [`METRICS`] carries es and en,
/// [`LABELS`] the rest, so a registry language without its label is named here (`tests/langs.rs`).
pub fn missing_langs(langs: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = METRICS
        .iter()
        .flat_map(|m| {
            ownhealth_core::langs::missing(&ownhealth_core::langs::codes(&metric(m.0).labels()), langs)
                .into_iter()
                .map(move |l| format!("wearable metric {} has no `{l}` label", m.0))
        })
        .collect();
    out.extend(
        ownhealth_core::langs::missing(&ownhealth_core::langs::codes(LEFT_OUT), langs)
            .into_iter()
            .map(|l| format!("the left-out line has no `{l}` text")),
    );
    out
}

type Spec = (
    &'static str,
    &'static str,
    &'static str,
    bool,
    &'static str,
    &'static str,
);

pub const METRICS: [Spec; 16] = [
    ("steps", "count", "sum", false, "Steps", "Pasos"),
    ("hr", "/min", "mean", false, "Heart rate", "Frecuencia cardiaca"),
    ("hr_resting", "/min", "mean", true, "Resting heart rate", "FC en reposo"),
    ("hrv_sdnn", "ms", "mean", true, "HRV (SDNN)", "VFC (SDNN)"),
    ("hrv_rmssd", "ms", "mean", true, "HRV (RMSSD)", "VFC (RMSSD)"),
    (
        "vo2max",
        "mL/kg/min",
        "mean",
        true,
        "VO₂max estimate",
        "VO₂máx estimado",
    ),
    ("spo2", "%", "mean", false, "Blood oxygen", "Oxígeno en sangre"),
    (
        "resp_rate",
        "/min",
        "mean",
        false,
        "Respiratory rate",
        "Frecuencia respiratoria",
    ),
    ("weight", "kg", "mean", true, "Weight", "Peso"),
    (
        "bp_systolic",
        "mm[Hg]",
        "mean",
        true,
        "Blood pressure, systolic",
        "Presión arterial sistólica",
    ),
    (
        "bp_diastolic",
        "mm[Hg]",
        "mean",
        true,
        "Blood pressure, diastolic",
        "Presión arterial diastólica",
    ),
    ("active_energy", "kcal", "sum", false, "Active energy", "Energía activa"),
    (
        "distance",
        "km",
        "sum",
        false,
        "Walking + running distance",
        "Distancia caminando y corriendo",
    ),
    (
        "sleep_asleep",
        "min",
        "sum",
        true,
        "Sleep duration",
        "Duración del sueño",
    ),
    ("sleep_in_bed", "min", "sum", true, "Time in bed", "Tiempo en cama"),
    ("glucose_cgm", "mg/dL", "mean", false, "Glucose (CGM)", "Glucosa (MCG)"),
];

/// The label of each metric of [`METRICS`] in the registry languages beyond es and en.
const LABELS: &[(&str, &[(&str, &str)])] = &[
    (
        "steps",
        &[
            ("de", "Schritte"),
            ("fr", "Pas"),
            ("ca", "Passos"),
            ("it", "Passi"),
            ("pt", "Passos"),
        ],
    ),
    (
        "hr",
        &[
            ("de", "Herzfrequenz"),
            ("fr", "Fréquence cardiaque"),
            ("ca", "Freqüència cardíaca"),
            ("it", "Frequenza cardiaca"),
            ("pt", "Frequência cardíaca"),
        ],
    ),
    (
        "hr_resting",
        &[
            ("de", "Ruheherzfrequenz"),
            ("fr", "Fréquence cardiaque au repos"),
            ("ca", "Freqüència cardíaca en repòs"),
            ("it", "Frequenza cardiaca a riposo"),
            ("pt", "Frequência cardíaca em repouso"),
        ],
    ),
    (
        "hrv_sdnn",
        &[
            ("de", "HRV (SDNN)"),
            ("fr", "VFC (SDNN)"),
            ("ca", "VFC (SDNN)"),
            ("it", "HRV (SDNN)"),
            ("pt", "VFC (SDNN)"),
        ],
    ),
    (
        "hrv_rmssd",
        &[
            ("de", "HRV (RMSSD)"),
            ("fr", "VFC (RMSSD)"),
            ("ca", "VFC (RMSSD)"),
            ("it", "HRV (RMSSD)"),
            ("pt", "VFC (RMSSD)"),
        ],
    ),
    (
        "vo2max",
        &[
            ("de", "VO₂max-Schätzung"),
            ("fr", "VO₂max estimée"),
            ("ca", "VO₂màx estimat"),
            ("it", "VO₂max stimato"),
            ("pt", "VO₂máx estimado"),
        ],
    ),
    (
        "spo2",
        &[
            ("de", "Blutsauerstoff"),
            ("fr", "Oxygène sanguin"),
            ("ca", "Oxigen en sang"),
            ("it", "Ossigeno nel sangue"),
            ("pt", "Oxigénio no sangue"),
        ],
    ),
    (
        "resp_rate",
        &[
            ("de", "Atemfrequenz"),
            ("fr", "Fréquence respiratoire"),
            ("ca", "Freqüència respiratòria"),
            ("it", "Frequenza respiratoria"),
            ("pt", "Frequência respiratória"),
        ],
    ),
    (
        "weight",
        &[
            ("de", "Gewicht"),
            ("fr", "Poids"),
            ("ca", "Pes"),
            ("it", "Peso"),
            ("pt", "Peso"),
        ],
    ),
    (
        "bp_systolic",
        &[
            ("de", "Blutdruck, systolisch"),
            ("fr", "Pression artérielle systolique"),
            ("ca", "Pressió arterial sistòlica"),
            ("it", "Pressione arteriosa sistolica"),
            ("pt", "Pressão arterial sistólica"),
        ],
    ),
    (
        "bp_diastolic",
        &[
            ("de", "Blutdruck, diastolisch"),
            ("fr", "Pression artérielle diastolique"),
            ("ca", "Pressió arterial diastòlica"),
            ("it", "Pressione arteriosa diastolica"),
            ("pt", "Pressão arterial diastólica"),
        ],
    ),
    (
        "active_energy",
        &[
            ("de", "Aktivitätsenergie"),
            ("fr", "Énergie active"),
            ("ca", "Energia activa"),
            ("it", "Energia attiva"),
            ("pt", "Energia ativa"),
        ],
    ),
    (
        "distance",
        &[
            ("de", "Distanz beim Gehen und Laufen"),
            ("fr", "Distance de marche et de course"),
            ("ca", "Distància caminant i corrent"),
            ("it", "Distanza camminata e corsa"),
            ("pt", "Distância a caminhar e a correr"),
        ],
    ),
    (
        "sleep_asleep",
        &[
            ("de", "Schlafdauer"),
            ("fr", "Durée du sommeil"),
            ("ca", "Durada del son"),
            ("it", "Durata del sonno"),
            ("pt", "Duração do sono"),
        ],
    ),
    (
        "sleep_in_bed",
        &[
            ("de", "Zeit im Bett"),
            ("fr", "Temps au lit"),
            ("ca", "Temps al llit"),
            ("it", "Tempo a letto"),
            ("pt", "Tempo na cama"),
        ],
    ),
    (
        "glucose_cgm",
        &[
            ("de", "Glukose (CGM)"),
            ("fr", "Glucose (MCG)"),
            ("ca", "Glucosa (MCG)"),
            ("it", "Glucosio (CGM)"),
            ("pt", "Glicose (MCG)"),
        ],
    ),
];

/// The values one stored sample of a metric can hold, in the registry unit: `(lowest, lowest allowed,
/// highest)`, both ends inclusive unless `lowest allowed` is false (then the value must be above it).
/// The limits are what a body or a device can physically produce, wide enough to keep real extremes (a
/// pulse of 250 in a sprint, an SpO2 of 60 in a crisis): they catch a negative count, a saturation
/// above 100 % or a number past what the store's 4-byte real holds, not an unusual reading.
const VALID: [(&str, f64, bool, f64); 16] = [
    ("steps", 0.0, true, 500_000.0),
    ("hr", 0.0, false, 350.0),
    ("hr_resting", 0.0, false, 250.0),
    ("hrv_sdnn", 0.0, false, 3_000.0),
    ("hrv_rmssd", 0.0, false, 3_000.0),
    ("vo2max", 0.0, false, 120.0),
    ("spo2", 0.0, false, 100.0),
    ("resp_rate", 0.0, false, 150.0),
    ("weight", 0.0, false, 700.0),
    ("bp_systolic", 0.0, false, 400.0),
    ("bp_diastolic", 0.0, false, 300.0),
    ("active_energy", 0.0, true, 50_000.0),
    ("distance", 0.0, true, 2_000.0),
    ("sleep_asleep", 0.0, false, 1_440.0),
    ("sleep_in_bed", 0.0, false, 1_440.0),
    ("glucose_cgm", 0.0, false, 2_000.0),
];

/// Whether `v` can be one sample of `key` in the registry unit ([`VALID`]). Every device writer checks
/// it after converting units and before storing, so an impossible number is reported, never averaged.
/// A metric without limits takes any finite number a 4-byte real holds.
pub fn plausible(key: &str, v: f64) -> bool {
    if !v.is_finite() || v.abs() > f64::from(f32::MAX) {
        return false;
    }
    VALID
        .iter()
        .find(|m| m.0 == key)
        .is_none_or(|&(_, lo, lo_in, hi)| (v > lo || (lo_in && v == lo)) && v <= hi)
}

pub const SLEEP_METRICS: [&str; 2] = ["sleep_asleep", "sleep_in_bed"];

pub fn daily_metrics() -> Vec<String> {
    METRICS.iter().filter(|m| m.3).map(|m| m.0.to_string()).collect()
}

/// Known metric, or a neutral description for one another importer added.
pub fn metric(key: &str) -> Metric {
    match METRICS.iter().find(|m| m.0 == key) {
        Some(&(key, unit, agg, daily, en, es)) => Metric {
            key: key.into(),
            unit,
            agg,
            daily,
            label_en: en.into(),
            label_es: es.into(),
            more: LABELS.iter().find(|(k, _)| *k == key).map_or(&[], |(_, l)| *l),
        },
        None => Metric {
            key: key.into(),
            unit: "",
            agg: "mean",
            daily: false,
            label_en: key.into(),
            label_es: key.into(),
            more: &[],
        },
    }
}

/// The metric as JSON (`key`, `unit`, `agg`, `daily`, `label_en`, `label_es`); None when unknown.
pub fn metric_info(key: &str) -> Option<Value> {
    METRICS.iter().find(|m| m.0 == key).map(|&(key, unit, agg, daily, en, es)| {
        json!({"key": key, "unit": unit, "agg": agg, "daily": daily, "label_en": en, "label_es": es})
    })
}

// ------------------------------------------------------------------- sources ----

/// Get or create the wearable source for one device of a provider allowed at ingest.
pub async fn source_id(
    conn: &mut PgConnection,
    profile_id: Uuid,
    provider: &str,
    device: Option<&str>,
    external_id: Option<&str>,
) -> Result<i16> {
    require_ingest(provider)?;
    loop {
        let sid: Option<i16> = sqlx::query_scalar(
            "select id from wearable_source where profile_id = $1 and provider = $2 \
             and coalesce(device, '') = coalesce(cast($3 as text), '') \
             and coalesce(external_id, '') = coalesce(cast($4 as text), '')",
        )
        .bind(profile_id)
        .bind(provider)
        .bind(device)
        .bind(external_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(id) = sid {
            return Ok(id);
        }
        let created: Option<i16> = sqlx::query_scalar(
            "insert into wearable_source (profile_id, provider, device, external_id) values ($1, $2, $3, $4) \
             on conflict do nothing returning id",
        )
        .bind(profile_id)
        .bind(provider)
        .bind(device)
        .bind(external_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(id) = created {
            return Ok(id);
        }
        // created by a concurrent import: read it again
    }
}

pub fn default_rank(device: Option<&str>) -> i32 {
    let d = device.unwrap_or_default().to_lowercase();
    if d.contains("watch") {
        0
    } else if d.contains("iphone") {
        1
    } else {
        2
    }
}

/// Source ids for one metric, best first: the profile's source_priority row, then the default order.
pub async fn priority(conn: &mut PgConnection, profile_id: Uuid, metric: &str) -> Result<Vec<i16>> {
    Ok(order(conn, profile_id, metric)
        .await?
        .into_iter()
        .map(|s| s.0)
        .collect())
}

/// `priority`, each source with its default rank, or None when the source_priority row places it.
async fn order(conn: &mut PgConnection, profile_id: Uuid, metric: &str) -> Result<Vec<(i16, Option<i32>)>> {
    let sources: Vec<(i16, Option<String>)> = sqlx::query_as(
        "select id, device from wearable_source where profile_id = $1 and provider <> 'derived_csv' order by id",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    let explicit: Vec<i16> =
        sqlx::query_scalar("select source_ids from source_priority where profile_id = $1 and metric = $2")
            .bind(profile_id)
            .bind(metric)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or_default();
    let mut rest: Vec<&(i16, Option<String>)> = sources.iter().filter(|s| !explicit.contains(&s.0)).collect();
    rest.sort_by_key(|s| (default_rank(s.1.as_deref()), s.0));
    Ok(explicit
        .iter()
        .map(|s| (*s, None))
        .chain(rest.into_iter().map(|s| (s.0, Some(default_rank(s.1.as_deref())))))
        .collect())
}

pub async fn set_priority(conn: &mut PgConnection, profile_id: Uuid, metric: &str, source_ids: &[i16]) -> Result<()> {
    sqlx::query(
        "insert into source_priority (profile_id, metric, source_ids) values ($1, $2, $3) \
         on conflict (profile_id, metric) do update set source_ids = excluded.source_ids",
    )
    .bind(profile_id)
    .bind(metric)
    .bind(source_ids)
    .execute(conn)
    .await?;
    Ok(())
}

// ------------------------------------------------------------------- rollups ----

/// The partition job's temporary store for samples past the prepared cutoff.
pub const STAGED_SAMPLES: &str = "wearable_sample_ahead";

/// Staged rows may outlive a document move, retraction, or deletion on an older preparation.
/// The partition job and rollup rebuild use the same rule for which rows to keep.
pub const STAGED_SAMPLE_IS_ACTIVE: &str = "exists (select 1 from profile p where p.id = h.profile_id) \
 and exists (select 1 from wearable_source ws where ws.id = h.source_id) \
 and (h.document_id is null or exists (select 1 from document d where d.id = h.document_id \
 and d.profile_id = h.profile_id and d.status = 'active'))";

/// Access to samples held aside during partition preparation.
pub enum StagingAccess {
    Absent,
    Usable,
    Denied,
}

/// Check for staging and whether the role has SELECT and, if requested, DELETE access.
pub async fn staging_access(conn: &mut PgConnection, write: bool) -> Result<StagingAccess> {
    let allowed: Option<bool> = sqlx::query_scalar(
        "select case when oid is not null then has_table_privilege(oid, 'SELECT') and \
         (not $2 or has_table_privilege(oid, 'DELETE')) end \
         from (select to_regclass($1) as oid) stage",
    )
    .bind(STAGED_SAMPLES)
    .bind(write)
    .fetch_one(conn)
    .await?;
    Ok(match allowed {
        None => StagingAccess::Absent,
        Some(true) => StagingAccess::Usable,
        Some(false) => StagingAccess::Denied,
    })
}

// The instant a sample counts at (`s.at`, with its offset `s.off`): sleep on waking, everything else
// at its start. A Watch writes a night as many short stages, so a sleep stage counts at the end of its
// session: stages less than SLEEP_GAP apart are one session (one night), dated by the local date of
// its last stage's end. Parameters: $1 profile, $2 metrics, $3 sources, $4 sleep metrics, $5 daily.
const SLEEP_GAP: &str = "2 hours";
pub(crate) const LOCAL_DAY: &str =
    "(date_trunc('day', (s.at at time zone 'UTC') + make_interval(mins => coalesce(s.off, 0))) at time zone 'UTC')";
const HOUR: &str = "(date_trunc('hour', s.at at time zone 'UTC') at time zone 'UTC')";

fn cols(a: &str) -> String {
    format!("{a}.profile_id, {a}.metric, {a}.t, {a}.t_end, {a}.v, {a}.tz_offset_min, {a}.source_id, {a}.document_id")
}

/// Live samples plus the active staged ones, as one table for [`samples`]: what the rollups count
/// while partition preparation holds samples aside. Use it only when staging is usable.
pub(crate) fn with_staged() -> String {
    let live = cols("w");
    let staged = cols("h");
    format!(
        "(select {live} from wearable_sample w union all \
         select {staged} from {STAGED_SAMPLES} h where {STAGED_SAMPLE_IS_ACTIVE})"
    )
}

/// wearable_sample rows matching `sel` (on alias w), with `at` and `off` added. `plain` narrows the
/// metrics that are not sleep only (sleep sessions are always read whole).
fn samples(table: &str, sel: &str, plain: &str) -> String {
    let part = |a: &str| format!("partition by {a}.profile_id, {a}.metric, {a}.source_id");
    format!(
        "(select {w}, w.t as at, w.tz_offset_min as off from {table} w where {sel} \
         and not w.metric = any(cast($4 as text[])) and {plain} \
         union all \
         select {z}, max(coalesce(z.t_end, z.t)) over ({pz}, z.sess), \
         first_value(z.tz_offset_min) over ({pz}, z.sess order by coalesce(z.t_end, z.t) desc) \
         from (select y.*, sum(y.brk) over ({py} order by y.t rows unbounded preceding) \
         as sess from (select {w}, case when w.t <= max(coalesce(w.t_end, w.t)) over \
         ({pw} order by w.t rows between unbounded preceding and 1 preceding) \
         + interval '{SLEEP_GAP}' then 0 else 1 end as brk from {table} w where {sel} \
         and w.metric = any(cast($4 as text[]))) y) z) s",
        w = cols("w"),
        z = cols("z"),
        pz = part("z"),
        py = part("y"),
        pw = part("w"),
    )
}

const STATS: &str = "count(*), min(s.v), max(s.v), avg(s.v), sum(s.v), percentile_cont(0.1) within group (order by s.v), \
     percentile_cont(0.5) within group (order by s.v), percentile_cont(0.9) within group (order by s.v)";

/// Rebuild the hour and day rollups of one profile from wearable_sample (all metrics, or these).
/// Returns the number of rollup rows written. Whole metrics are rebuilt (per source when `source_ids`
/// is given), so a bucket is never computed from part of its samples.
pub async fn recompute_rollups(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metrics: Option<&[String]>,
    source_ids: Option<&[i16]>,
) -> Result<i64> {
    recompute_rollups_between(conn, profile_id, metrics, source_ids, None).await
}

/// `recompute_rollups` after a write whose samples all lie in `span` (first and last `t`): metrics
/// other than sleep rebuild only the hour and day buckets those samples can reach, from three days
/// before the first sample's UTC day to three days after the last, reading the samples two days wider
/// each side so every rebuilt bucket sees all of its own (a local day reaches at most a day either side
/// of its UTC date). Sleep metrics are rebuilt whole: a new stage can join a session that began
/// earlier and move the date of all of it. `None` rebuilds everything.
pub async fn recompute_rollups_between(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metrics: Option<&[String]>,
    source_ids: Option<&[i16]>,
    span: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Result<i64> {
    let day = |t: DateTime<Utc>| t.date_naive().and_time(chrono::NaiveTime::MIN).and_utc();
    let (lo, hi) = match span {
        Some((a, b)) => (
            Some(day(a.min(b)) - chrono::Duration::days(3)),
            Some(day(a.max(b)) + chrono::Duration::days(4)),
        ),
        None => (None, None),
    };
    let sel = "w.profile_id = $1 and (cast($2 as text[]) is null or w.metric = any(cast($2 as text[]))) \
               and (cast($3 as smallint[]) is null or w.source_id = any(cast($3 as smallint[])))";
    let plain = "(cast($6 as timestamptz) is null or (w.t >= cast($6 as timestamptz) - interval '2 days' \
                 and w.t < cast($7 as timestamptz) + interval '2 days'))";
    // Hold the parent's lock across the catalog check and the rebuild. The switch can only
    // replace the live table or remove staging after this transaction releases the lock.
    let mut tx = conn.begin().await?;
    sqlx::query("lock table only wearable_sample in access share mode")
        .execute(&mut *tx)
        .await?;
    let from = match staging_access(&mut tx, false).await? {
        StagingAccess::Absent => samples("wearable_sample", sel, plain),
        StagingAccess::Usable => samples(&with_staged(), sel, plain),
        StagingAccess::Denied => {
            return Err(ownhealth_core::Error::PartitionState(format!(
                "cannot rebuild wearable rollups without SELECT on {STAGED_SAMPLES}"
            )));
        }
    };
    let sleep: Vec<String> = SLEEP_METRICS.iter().map(|s| s.to_string()).collect();
    let daily = daily_metrics();
    sqlx::query(
        "delete from wearable_rollup where profile_id = $1 \
         and (cast($2 as text[]) is null or metric = any(cast($2 as text[]))) \
         and (cast($3 as smallint[]) is null or source_id = any(cast($3 as smallint[]))) \
         and (cast($5 as timestamptz) is null or metric = any(cast($4 as text[])) \
              or (t >= cast($5 as timestamptz) and t < cast($6 as timestamptz)))",
    )
    .bind(profile_id)
    .bind(metrics)
    .bind(source_ids)
    .bind(&sleep)
    .bind(lo)
    .bind(hi)
    .execute(&mut *tx)
    .await?;
    let insert = |bucket: &str, t: &str, coverage: String| {
        format!(
            "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, \
             v_p10, v_p50, v_p90, coverage) select s.profile_id, s.metric, s.source_id, '{bucket}', {t}, {STATS}, \
             case when s.metric = any(cast($5 as text[])) then 1.0 else {coverage} end \
             from {from} group by 1, 2, 3, 5 having cast($6 as timestamptz) is null \
             or s.metric = any(cast($4 as text[])) or ({t} >= cast($6 as timestamptz) and {t} < cast($7 as timestamptz))"
        )
    };
    let hour_sql = insert(
        "hour",
        HOUR,
        "least(1.0, count(distinct floor(extract(minute from s.t at time zone 'UTC') / 5)) / 12.0)".into(),
    );
    // a day total (a sample that spans the day, as a vendor's daily steps) covers its whole day; other
    // samples cover the hours they fall in
    let day_sql = insert(
        "day",
        LOCAL_DAY,
        format!(
            "case when bool_or(s.t_end is not null and s.t_end - s.t >= interval '23 hours') then 1.0 \
             else least(1.0, count(distinct {HOUR}) / 24.0) end"
        ),
    );
    let mut written = 0i64;
    for sql in [hour_sql, day_sql] {
        let done = sqlx::query(AssertSqlSafe(sql.as_str()))
            .bind(profile_id)
            .bind(metrics)
            .bind(source_ids)
            .bind(&sleep)
            .bind(&daily)
            .bind(lo)
            .bind(hi)
            .execute(&mut *tx)
            .await?;
        written += done.rows_affected() as i64;
    }
    tx.commit().await?;
    Ok(written)
}

/// The imports each day point of `points` came from, for the points of `sources` only, keyed by
/// (`source_id`, day bucket `t`): the `apple_health` citations of the exports that own samples
/// counted in that day, oldest first. Days are bucketed from the same samples as `recompute_rollups` buckets them
/// (staged ones included while partition preparation holds them), so a sleep session counts on its
/// waking day. A day whose samples carry no document, or whose export has no citation, is absent; the
/// caller keeps the citation it gave before.
///
/// A sample belongs to the first export that brought it: an import skips a sample already stored. So
/// a day that every later export repeats cites the export that first brought it, which is the document
/// whose retraction removes those samples. A later export owns only the samples it added.
pub async fn day_sources(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metric_key: &str,
    points: &[Point],
    sources: &HashSet<i16>,
) -> Result<HashMap<(i16, DateTime<Utc>), Vec<String>>> {
    let points: Vec<_> = points.iter().filter(|p| sources.contains(&p.source_id)).collect();
    let shown: Vec<i16> = points
        .iter()
        .map(|p| p.source_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (Some(lo), Some(hi)) = (points.iter().map(|p| p.t).min(), points.iter().map(|p| p.t).max()) else {
        return Ok(HashMap::new());
    };
    let sel = "w.profile_id = $1 and w.metric = $2 and w.source_id = any($3)";
    let plain =
        "w.t >= cast($5 as timestamptz) - interval '2 days' and w.t < cast($6 as timestamptz) + interval '2 days'";
    // Hold the parent's lock across the catalog check and the read, as the rollup rebuild does, so
    // staging cannot be switched away between them. A role that cannot read staging gets no answer:
    // a day would cite too few imports, and one of them may be hidden from the reader.
    let mut tx = conn.begin().await?;
    sqlx::query("lock table only wearable_sample in access share mode")
        .execute(&mut *tx)
        .await?;
    let table = match staging_access(&mut tx, false).await? {
        StagingAccess::Absent => "wearable_sample".to_string(),
        StagingAccess::Usable => with_staged(),
        StagingAccess::Denied => {
            return Err(ownhealth_core::Error::PartitionState(format!(
                "cannot look up the imports of wearable days without SELECT on {STAGED_SAMPLES}"
            )));
        }
    };
    let sql = format!(
        "select d.source_id, d.t, array_agg(c.id order by c.created_at, c.id) \
         from (select s.source_id, {LOCAL_DAY} as t, s.document_id from {from} \
         where s.document_id is not null group by 1, 2, 3) d \
         join lateral (select c.id, c.created_at from src c \
           where c.profile_id = $1 and c.kind = 'apple_health' and c.document_id = d.document_id \
           order by c.created_at desc, c.id desc limit 1) c on true \
         where d.t >= $5 and d.t <= $6 group by d.source_id, d.t",
        from = samples(&table, sel, plain),
    );
    let sleep: Vec<String> = SLEEP_METRICS.iter().map(|s| s.to_string()).collect();
    let rows: Vec<(i16, DateTime<Utc>, Vec<String>)> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(metric_key)
        .bind(&shown)
        .bind(&sleep)
        .bind(lo)
        .bind(hi)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows.into_iter().map(|(s, t, ids)| ((s, t), ids)).collect())
}

/// The clocks of the Apple Health `sources` at `until`, for a reader who may not see the imports in `hidden`:
/// metric, source and minutes from UTC, for each one that has the day after `until` in UTC stored. The clock is
/// the one of the sample nearest to `until` that does not rest on a hidden import.
///
/// A sample rests on the import that brought it. One without an import counts as `newest_import`, but only when
/// no import brought any sample of its day: the days and their imports are the ones of [`day_sources`].
pub async fn visible_clocks(
    conn: &mut PgConnection,
    profile_id: Uuid,
    until: DateTime<Utc>,
    sources: &HashSet<i16>,
    hidden: &[String],
    newest_import: Option<&str>,
) -> Result<Vec<(String, i16, i16)>> {
    // no person's clock is more than 14 hours ahead of UTC
    let Some(day) = until
        .date_naive()
        .succ_opt()
        .map(day_start)
        .filter(|day| *day <= until + chrono::Duration::hours(14))
    else {
        return Ok(Vec::new());
    };
    // only the metrics that have that day: a profile without it reads no sample
    let sel = "w.profile_id = $1 and w.source_id = any($3) and w.metric = any(array(select r.metric \
         from wearable_rollup r where r.profile_id = $1 and r.bucket = 'day' and r.t = $2 and r.source_id = any($3)))";
    // the samples that can give the clock, and every other one of their days
    let plain =
        "w.t >= cast($5 as timestamptz) - interval '5 days' and w.t < cast($5 as timestamptz) + interval '5 days'";
    // the lock and the staging check are the ones of `day_sources`
    let mut tx = conn.begin().await?;
    sqlx::query("lock table only wearable_sample in access share mode")
        .execute(&mut *tx)
        .await?;
    let table = match staging_access(&mut tx, false).await? {
        StagingAccess::Absent => "wearable_sample".to_string(),
        StagingAccess::Usable => with_staged(),
        StagingAccess::Denied => {
            return Err(ownhealth_core::Error::PartitionState(format!(
                "cannot look up the imports of wearable days without SELECT on {STAGED_SAMPLES}"
            )));
        }
    };
    let sql = format!(
        "with cited as materialized (select distinct on (c.document_id) c.document_id, c.id from src c \
           where c.profile_id = $1 and c.kind = 'apple_health' and c.document_id is not null \
           order by c.document_id, c.created_at desc, c.id desc), \
         near as materialized (select s.metric, s.source_id, s.t, {LOCAL_DAY} as day, c.id as src \
           from {from} left join cited c on c.document_id = s.document_id), \
         days as (select distinct n.metric, n.source_id, n.day from near n where n.src is not null) \
         select distinct on (w.metric, w.source_id) w.metric, w.source_id, coalesce(w.tz_offset_min, 0::smallint) \
         from near n \
         join wearable_sample w on w.profile_id = $1 and w.metric = n.metric and w.source_id = n.source_id and w.t = n.t \
         left join days d on d.metric = n.metric and d.source_id = n.source_id and d.day = n.day \
         where n.t > $5 - interval '2 days' and n.t < $2 + interval '36 hours' \
         and coalesce(n.src, case when d.day is null then $7 end, '') <> all($6) \
         order by w.metric, w.source_id, abs(extract(epoch from w.t - $5)), w.t",
        from = samples(&table, sel, plain),
    );
    let shown: Vec<i16> = sources.iter().copied().collect();
    let sleep: Vec<String> = SLEEP_METRICS.iter().map(|s| s.to_string()).collect();
    let rows: Vec<(String, i16, i16)> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(day)
        .bind(&shown)
        .bind(&sleep)
        .bind(until)
        .bind(hidden)
        .bind(newest_import)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows)
}

// ------------------------------------------------------------------- queries ----

/// One point of a series: the rollup of the best source for that bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub t: DateTime<Utc>,
    /// The sum or the mean, by metric.
    pub value: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub mean: Option<f64>,
    pub median: Option<f64>,
    pub p10: Option<f64>,
    pub p90: Option<f64>,
    pub n: i32,
    pub coverage: f64,
    pub source_id: i16,
    pub device: Option<String>,
}

type RollupRow = (
    DateTime<Utc>,
    i16,
    i32,
    Option<f32>,
    Option<f32>,
    Option<f32>,
    Option<f32>,
    Option<f32>,
    Option<f32>,
    Option<f32>,
    f32,
    Option<String>,
    String,
);

/// A real as Python read it: the float of the text Postgres printed.
fn real(v: Option<f32>) -> Option<f64> {
    v.and_then(|x| f32_json(x).as_f64())
}

/// Metrics whose value depends on the vendor's own method: a series uses one source, never a mix.
pub fn one_source(metric_key: &str) -> bool {
    metric_key.starts_with("hrv_")
}

/// A series and the sources with data in the window that it left out (HRV only), best first.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    pub points: Vec<Point>,
    /// The device name, else the provider, of each source left out.
    pub left_out: Vec<String>,
    /// The same name for the one source an HRV series shows; None for every other metric.
    pub shown: Option<String>,
    /// Buckets in the window (days, for a daily series) that hold data of a provider the reader may
    /// not see; always 0 for [`Reader::WearablesPage`]. A count only: never a value or a name.
    pub withheld: usize,
}

/// One point per bucket with data, taken from the best source that has that bucket. Buckets without
/// data are absent; callers fill gaps if they draw them. An HRV series takes every point from one
/// source: the best one with data in the window. `reader` decides which providers count at all.
pub async fn points(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metric_key: &str,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    resolution: &str,
    reader: Reader,
) -> Result<Vec<Point>> {
    Ok(
        points_and_left_out(conn, profile_id, metric_key, since, until, resolution, reader)
            .await?
            .points,
    )
}

/// `points`, plus the sources an HRV series left out and the buckets the provider policy withheld.
pub async fn points_and_left_out(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metric_key: &str,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    resolution: &str,
    reader: Reader,
) -> Result<Series> {
    candidates(conn, profile_id, metric_key, since, until, resolution, reader)
        .await?
        .choose(conn)
        .await
}

/// Every bucket of every source the reader may see, before a source is chosen. A caller that may not
/// see some of them drops those with [`Candidates::retain`] first, so that they never decide which
/// source a series shows or names.
pub struct Candidates {
    metric: String,
    /// Each source with its default rank, best first (`order`).
    order: Vec<(i16, Option<i32>)>,
    rows: Vec<RollupRow>,
    withheld: usize,
}

/// The buckets [`points_and_left_out`] chooses from.
pub async fn candidates(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metric_key: &str,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    resolution: &str,
    reader: Reader,
) -> Result<Candidates> {
    let order = order(&mut *conn, profile_id, metric_key).await?;
    let mut rows = rollup_rows(conn, profile_id, metric_key, (since, until), resolution, None).await?;
    // the provider policy first: a withheld provider is neither a point, nor a choice, nor a name
    let mut withheld: BTreeSet<DateTime<Utc>> = BTreeSet::new();
    rows.retain(|r| {
        let sees = reader.sees(&r.12);
        if !sees {
            withheld.insert(r.0);
        }
        sees
    });
    Ok(Candidates {
        metric: metric_key.to_string(),
        order,
        rows,
        withheld: withheld.len(),
    })
}

impl Candidates {
    /// Every bucket as a point, more than one for a time that several sources have.
    pub fn points(&self) -> Vec<Point> {
        let agg = metric(&self.metric).agg;
        self.rows.iter().map(|r| rollup_point(r.clone(), agg)).collect()
    }

    /// Keep only the buckets `keep` accepts, by source and time.
    pub fn retain(&mut self, keep: impl Fn(i16, DateTime<Utc>) -> bool) {
        self.rows.retain(|r| keep(r.1, r.0));
    }

    /// The series: the best source of each bucket, or one source for HRV.
    pub async fn choose(self, conn: &mut PgConnection) -> Result<Series> {
        let Candidates {
            metric: metric_key,
            order,
            mut rows,
            withheld,
        } = self;
        let info = metric(&metric_key);
        let rank: HashMap<i16, usize> = order.iter().enumerate().map(|(i, s)| (s.0, i)).collect();
        // an explicit place is its own; a default rank is shared by every source that has it
        let place: HashMap<i16, (u8, i64)> = order
            .iter()
            .enumerate()
            .map(|(i, s)| {
                (
                    s.0,
                    s.1.map_or((0, i64::try_from(i).unwrap_or(i64::MAX)), |r| (1, i64::from(r))),
                )
            })
            .collect();
        let rank_of = |s: i16| rank.get(&s).copied().unwrap_or(99);
        // each source's points in the window and its newest one
        let mut seen: HashMap<i16, (usize, DateTime<Utc>)> = HashMap::new();
        for r in &rows {
            let e = seen.entry(r.1).or_insert((0, r.0));
            e.0 += 1;
            e.1 = e.1.max(r.0);
        }
        // HRV source order: its place, then more points in the window, then the newest point, then id
        let key = |s: i16| {
            let (n, newest) = seen.get(&s).copied().unwrap_or((0, DateTime::<Utc>::MIN_UTC));
            (place.get(&s).copied().unwrap_or((2, 0)), Reverse(n), Reverse(newest), s)
        };
        let mut left_out: Vec<i16> = Vec::new();
        let chosen = seen
            .keys()
            .copied()
            .min_by_key(|s| key(*s))
            .filter(|_| one_source(&metric_key));
        if let Some(chosen) = chosen {
            left_out = seen.keys().copied().filter(|s| *s != chosen).collect();
            left_out.sort_by_key(|s| key(*s));
            rows.retain(|r| r.1 == chosen);
        }
        let mut best: BTreeMap<DateTime<Utc>, RollupRow> = BTreeMap::new();
        for r in rows {
            match best.get(&r.0) {
                Some(cur) if rank_of(r.1) >= rank_of(cur.1) => {}
                _ => {
                    best.insert(r.0, r);
                }
            }
        }
        let names: Vec<(i16, String)> = match chosen {
            None => Vec::new(),
            Some(c) => {
                sqlx::query_as("select id, coalesce(device, provider) from wearable_source where id = any($1)")
                    .bind(left_out.iter().copied().chain([c]).collect::<Vec<i16>>())
                    .fetch_all(&mut *conn)
                    .await?
            }
        };
        let name = |id: i16| names.iter().find(|n| n.0 == id).map(|n| n.1.clone());
        let shown = chosen.and_then(name);
        let left_out = left_out.iter().filter_map(|id| name(*id)).collect();
        let points = best.into_values().map(|row| rollup_point(row, info.agg)).collect();
        Ok(Series {
            points,
            left_out,
            shown,
            withheld,
        })
    }
}

async fn rollup_rows(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metric_key: &str,
    window: (DateTime<Utc>, DateTime<Utc>),
    resolution: &str,
    source: Option<i16>,
) -> Result<Vec<RollupRow>> {
    Ok(sqlx::query_as(
        "select r.t, r.source_id, r.n, r.v_min, r.v_max, r.v_avg, r.v_sum, r.v_p10, r.v_p50, r.v_p90, r.coverage, \
         ws.device, ws.provider from wearable_rollup r join wearable_source ws on ws.id = r.source_id \
         where r.profile_id = $1 and r.metric = $2 and r.bucket = $3 and r.t >= $4 and r.t <= $5
         and ($6::smallint is null or r.source_id = $6) order by r.t",
    )
    .bind(profile_id)
    .bind(metric_key)
    .bind(resolution)
    .bind(window.0)
    .bind(window.1)
    .bind(source)
    .fetch_all(&mut *conn)
    .await?)
}

fn rollup_point(r: RollupRow, aggregation: &str) -> Point {
    Point {
        t: r.0,
        value: if aggregation == "sum" { real(r.6) } else { real(r.5) },
        min: real(r.3),
        max: real(r.4),
        mean: real(r.5),
        median: real(r.8),
        p10: real(r.7),
        p90: real(r.9),
        n: r.2,
        coverage: real(Some(r.10)).unwrap_or(0.0),
        source_id: r.1,
        device: r.11,
    }
}

/// A single device's daily buckets for the Wearables page's comparison.
pub async fn device_days(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metric: &str,
    from: NaiveDate,
    to: NaiveDate,
    source: i16,
) -> Result<Vec<Point>> {
    let rows = rollup_rows(
        conn,
        profile_id,
        metric,
        (day_start(from), day_start(to)),
        "day",
        Some(source),
    )
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| rollup_point(row, self::metric(metric).agg))
        .collect())
}

/// The source a one-source series shows and the other names it left out, when it left one out. A
/// left-out name equal to the shown one (two sources of one device) is not repeated.
pub fn left_out_names(series: &Series) -> Option<(&str, Vec<&str>)> {
    let shown = series.shown.as_deref().filter(|_| !series.left_out.is_empty())?;
    let mut names: Vec<&str> = Vec::new();
    for n in &series.left_out {
        if n != shown && !names.contains(&n.as_str()) {
            names.push(n);
        }
    }
    Some((shown, names))
}

/// The same limitation without the names, for MCP: device names come from imports, so the agent gets
/// them beside this sentence as untrusted text.
pub const LEFT_OUT_SENTENCE: &str =
    "HRV from one source only (shown). Not mixed with HRV from other sources in this window (left_out).";

/// The MCP limitation when a series left out days of a provider the policy withholds
/// (`ownhealth_core::providers`); the count is `withheld.vendor_terms`. It names no vendor.
pub const VENDOR_TERMS_SENTENCE: &str = "Days from a wearable vendor whose terms keep its data from AI agents are left out; \
     withheld.vendor_terms counts them.";

/// The limitation line of a one-source series per registry language; `{shown}` is the source shown,
/// `{rest}` the list of the others (empty, or `: a, b`).
const LEFT_OUT: &[(&str, &str)] = &[
    (
        "es",
        "VFC de una sola fuente: {shown}. No se mezcla con la VFC de otras fuentes en este periodo{rest}.",
    ),
    (
        "en",
        "HRV from one source only: {shown}. Not mixed with HRV from other sources in this window{rest}.",
    ),
    (
        "de",
        "HRV aus nur einer Quelle: {shown}. Nicht mit HRV aus anderen Quellen in diesem Zeitraum gemischt{rest}.",
    ),
    (
        "fr",
        "VFC d'une seule source : {shown}. Non mélangée avec la VFC d'autres sources sur cette période{rest}.",
    ),
    (
        "ca",
        "VFC d'una sola font: {shown}. No es barreja amb la VFC d'altres fonts en aquest període{rest}.",
    ),
    (
        "it",
        "HRV da una sola fonte: {shown}. Non mescolata con l'HRV di altre fonti in questo periodo{rest}.",
    ),
    (
        "pt",
        "VFC de uma só fonte: {shown}. Não é misturada com a VFC de outras fontes neste período{rest}.",
    ),
];

/// The limitation line of a one-source series that left a source out: which it shows and which not.
pub fn left_out_note(series: &Series, lang: &str) -> Option<String> {
    let (shown, names) = left_out_names(series)?;
    let rest = if names.is_empty() {
        String::new()
    } else {
        format!(": {}", names.join(", "))
    };
    // split, not replace: a device name is imported text and may hold a placeholder itself
    let t = ownhealth_core::langs::pick(LEFT_OUT, lang);
    let (head, tail) = t.split_once("{shown}").unwrap_or((t, ""));
    let (mid, end) = tail.split_once("{rest}").unwrap_or((tail, ""));
    Some(format!("{head}{shown}{mid}{rest}{end}"))
}

/// Every text this module writes for a person, for the wording lint.
pub fn phrases() -> Value {
    let series = Series {
        points: Vec::new(),
        left_out: vec!["Whoop 4.0".into()],
        shown: Some("Oura Ring".into()),
        withheld: 0,
    };
    let same = Series {
        left_out: vec!["Oura Ring".into()],
        ..series.clone()
    };
    let mut out: serde_json::Map<String, Value> = LEFT_OUT
        .iter()
        .map(|(l, _)| {
            (
                l.to_string(),
                json!([left_out_note(&series, l), left_out_note(&same, l)]),
            )
        })
        .collect();
    out.insert("mcp".into(), json!([LEFT_OUT_SENTENCE, VENDOR_TERMS_SENTENCE]));
    Value::Object(out)
}

/// Python's `wearables.series` as JSON: `t`, `value`, `min`, `max`, `mean`, `median`, `p10`, `p90`,
/// `n`, `coverage`, `source_id`, `device` per bucket. `since` and `until` default to everything.
pub async fn series(
    conn: &mut PgConnection,
    profile_id: Uuid,
    metric_key: &str,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    resolution: &str,
    reader: Reader,
) -> Result<Value> {
    let since = since.unwrap_or_else(|| day_start(NaiveDate::from_ymd_opt(1, 1, 1).unwrap_or_default()));
    let until = until.unwrap_or_else(|| day_start(NaiveDate::from_ymd_opt(9999, 12, 31).unwrap_or_default()));
    let pts = points(conn, profile_id, metric_key, since, until, resolution, reader).await?;
    Ok(Value::Array(
        pts.into_iter()
            .map(|p| {
                json!({
                    "t": py_isoformat_utc(&p.t),
                    "value": p.value,
                    "min": p.min,
                    "max": p.max,
                    "mean": p.mean,
                    "median": p.median,
                    "p10": p.p10,
                    "p90": p.p90,
                    "n": p.n,
                    "coverage": p.coverage,
                    "source_id": p.source_id,
                    "device": p.device,
                })
            })
            .collect(),
    ))
}

pub async fn metrics_present(conn: &mut PgConnection, profile_id: Uuid) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "select distinct metric from wearable_rollup where profile_id = $1 and bucket = 'day' order by 1",
    )
    .bind(profile_id)
    .fetch_all(conn)
    .await?)
}

/// The statement of [`devices`]: `$1` the profile, `$2` and `$3` the first and last day of the window.
/// One read of the profile's samples finds the newest one of every source: the unique key of
/// `wearable_sample` starts with the profile, and no index serves a lookup by source alone. A sample
/// has the profile of its source, because every writer takes the source from the profile it writes to.
/// The newest is the latest end, not the last start: a night can end after a sample that began later.
pub const DEVICES_SQL: &str = "select ws.id, ws.provider, ws.device, ws.external_id, newest.last_sample, \
     (select coalesce(sum(c), 0) from (select max(coverage) as c from wearable_rollup where source_id = ws.id \
       and bucket = 'day' and t >= $2 and t <= $3 group by t) d) as cov \
     from wearable_source ws left join (select source_id, max(coalesce(t_end, t)) as last_sample \
       from wearable_sample where profile_id = $1 \
       and t + make_interval(mins => coalesce(tz_offset_min, 0)) < $3 + interval '1 day' \
       group by source_id) newest on newest.source_id = ws.id \
     where ws.profile_id = $1 order by ws.id";

/// Every source of the profile with its newest sample up to the window's last day and its mean daily
/// coverage in the window. The last day ends where the chart's local day ends (the sample's own UTC
/// offset, as `LOCAL_DAY`), not at midnight UTC. A source whose first sample comes after the window is
/// not listed: a summary as of an earlier day shows the devices of that day, never a later one.
pub async fn devices(
    conn: &mut PgConnection,
    profile_id: Uuid,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Vec<Value>> {
    let days = ((until.date_naive() - since.date_naive()).num_days() + 1).max(1);
    type DeviceRow = (i16, String, Option<String>, Option<String>, Option<DateTime<Utc>>, f32);
    let rows: Vec<DeviceRow> = sqlx::query_as(DEVICES_SQL)
        .bind(profile_id)
        .bind(since)
        .bind(until)
        .fetch_all(conn)
        .await?;
    Ok(rows
        .into_iter()
        // a source whose samples were all retracted is not a device the person still has data from
        .filter(|row| row.4.is_some())
        .map(|(id, provider, device, external_id, last, cov)| {
            let cov = real(Some(cov)).unwrap_or(0.0);
            json!({
                "source_id": id,
                "provider": provider,
                "device": device,
                // the end of the device's own id (a sensor serial), so two sensors of one name differ
                "device_id": short_id(external_id.as_deref()),
                // sent by the annotated REST summary: pydantic writes UTC as `Z`
                "last_sample": last.map(|l| pydantic_datetime_utc(&l)),
                "coverage_pct": crate::py::round(100.0 * cov / days as f64, 1),
            })
        })
        .collect())
}

/// A device's own id as a tile shows it: whole up to 12 characters, else its last 6 after an ellipsis.
pub fn short_id(id: Option<&str>) -> Option<String> {
    let id = id.map(str::trim).filter(|s| !s.is_empty())?;
    let n = id.chars().count();
    Some(if n <= 12 {
        id.to_string()
    } else {
        format!("…{}", id.chars().skip(n - 6).collect::<String>())
    })
}

pub fn day_start(d: NaiveDate) -> DateTime<Utc> {
    d.and_hms_opt(0, 0, 0).map_or(DateTime::<Utc>::MIN_UTC, |n| n.and_utc())
}

#[cfg(test)]
mod note_tests {
    use super::*;

    #[test]
    fn impossible_values_are_not_samples_and_real_extremes_are() {
        // every charted metric has limits, so no device writer stores a number nothing could measure
        for m in METRICS {
            assert!(VALID.iter().any(|v| v.0 == m.0), "{} has no limits", m.0);
        }
        assert!(!plausible("spo2", 150.0));
        assert!(plausible("spo2", 100.0));
        assert!(!plausible("spo2", 0.0));
        assert!(plausible("spo2", 62.0));
        assert!(!plausible("hr", -60.0));
        assert!(plausible("hr", 230.0));
        assert!(!plausible("steps", -5.0));
        assert!(plausible("steps", 0.0));
        assert!(!plausible("sleep_asleep", 0.0));
        assert!(!plausible("weight", 1e39));
        assert!(!plausible("unknown_metric", 1e39));
        assert!(plausible("unknown_metric", -3.0));
        assert!(!plausible("hr", f64::NAN));
    }

    #[test]
    fn a_device_id_is_shown_by_its_end() {
        assert_eq!(short_id(Some("iOS G7")).as_deref(), Some("iOS G7"));
        assert_eq!(
            short_id(Some("0B5A1C2D-7E3F-4A90-8C61-5D2E0F1A9C3B")).as_deref(),
            Some("…1A9C3B")
        );
        assert_eq!(short_id(Some("  ")), None);
        assert_eq!(short_id(None), None);
    }

    fn series(shown: &str, left_out: &[&str]) -> Series {
        Series {
            points: Vec::new(),
            left_out: left_out.iter().map(|s| (*s).to_string()).collect(),
            shown: Some(shown.into()),
            withheld: 0,
        }
    }

    /// Two sources of one vendor, or of one name: the note never blames a vendor nor repeats the name.
    #[test]
    fn the_note_names_only_other_sources() {
        for lang in ["en", "es"] {
            let same = left_out_note(&series("Apple Watch", &["Apple Watch"]), lang).unwrap_or_default();
            assert_eq!(same.matches("Apple Watch").count(), 1, "{same}");
            assert!(!same.contains("vendor") && !same.contains("fabricante"), "{same}");
            let two =
                left_out_note(&series("Oura Ring", &["oura", "Whoop 4.0", "Whoop 4.0"]), lang).unwrap_or_default();
            assert!(two.ends_with(": oura, Whoop 4.0."), "{two}");
        }
        assert!(left_out_note(&series("Oura Ring", &[]), "en").is_none());
    }
}
