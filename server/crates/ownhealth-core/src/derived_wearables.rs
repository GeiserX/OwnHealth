//! Import and version daily values without sending them through the native rollup cache.

use std::collections::BTreeSet;

use chrono::{DateTime, Days, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::access::{Permission, Principal, lock_own_permission};
use crate::audit::{AuditEvent, write_audit};
use crate::blobs::BlobStore;
use crate::documents::import_transfer::StagedOriginal;
use crate::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document_without_reactivation};
use crate::provenance::{SrcIn, create_src};
use crate::providers::{self, Reader};
use crate::{Error, Result};

pub const KIND: &str = "wearable_derived_import";
pub const DAY_KIND: &str = "wearable_derived_day";
pub const FORMAT: &str = "wearable_daily_csv";
pub const MAX_BYTES: i64 = 1024 * 1024;
const MAX_ROWS: usize = 10_000;
const COLUMNS: [&str; 15] = [
    "date",
    "metric",
    "statistic",
    "value",
    "unit",
    "source_id",
    "providers",
    "method_key",
    "method_version",
    "config_digest",
    "timezone",
    "boundary",
    "coverage",
    "sample_count",
    "sensitive",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct Method {
    pub method_key: String,
    pub method_version: String,
    pub config_digest: Option<String>,
    pub timezone: String,
    pub boundary: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SeriesKey {
    pub metric: String,
    pub statistic: String,
    pub unit: String,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct Day {
    pub date: NaiveDate,
    pub value: Option<f64>,
    pub coverage: Option<f64>,
    pub sample_count: Option<i32>,
    pub row: i32,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct InputDay {
    #[serde(flatten)]
    pub key: SeriesKey,
    #[serde(flatten)]
    pub day: Day,
}

#[derive(Debug, Serialize)]
pub struct Preview {
    pub checksum: String,
    pub columns: Vec<String>,
    pub days: Vec<InputDay>,
    pub series: Vec<SeriesKey>,
    pub missing: usize,
    pub source: String,
    pub providers: Vec<String>,
    pub method: Method,
    pub sensitive: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("CSV line {line}, {field}: {expected}")]
pub struct CsvIssue {
    pub line: u64,
    pub field: &'static str,
    pub expected: &'static str,
}

impl From<CsvIssue> for Error {
    fn from(issue: CsvIssue) -> Self {
        Self::Invalid(issue.to_string())
    }
}

fn issue(line: u64, field: &'static str, expected: &'static str) -> CsvIssue {
    CsvIssue { line, field, expected }
}

fn text(s: &str) -> bool {
    !s.is_empty() && s.len() <= 120 && !s.chars().any(char::is_control)
}

fn nullable<T: std::str::FromStr>(s: &str) -> Option<Option<T>> {
    if s == "null" {
        Some(None)
    } else {
        s.parse().ok().map(Some)
    }
}

pub fn valid_value(value: Option<f64>) -> bool {
    value.is_none_or(|v| v.is_finite() && v >= 0.0)
}

fn line_breaks(bytes: &[u8]) -> Vec<usize> {
    bytes
        .iter()
        .enumerate()
        .filter_map(|(index, &byte)| match byte {
            b'\n' => Some(index + 1),
            b'\r' if bytes.get(index + 1) != Some(&b'\n') => Some(index + 1),
            _ => None,
        })
        .collect()
}

pub fn parse(bytes: &[u8]) -> std::result::Result<Preview, CsvIssue> {
    if bytes.len() > MAX_BYTES as usize {
        return Err(issue(1, "file", "at most 1 MiB"));
    }
    let mut csv = csv::ReaderBuilder::new().trim(csv::Trim::All).from_reader(bytes);
    let headers = csv.headers().map_err(|_| issue(1, "columns", "UTF-8 column names"))?;
    let columns = headers.iter().map(str::to_owned).collect();
    let indices = COLUMNS.map(|column| headers.iter().position(|name| name == column));
    if headers.len() != COLUMNS.len() || indices.contains(&None) {
        return Err(issue(1, "columns", "the columns in the daily CSV template"));
    }
    let indices = indices.map(|index| index.unwrap_or_default());
    let breaks = line_breaks(bytes);
    let physical_line = |position: Option<&csv::Position>| {
        let offset = position.map_or(0, |p| p.byte() as usize);
        // The reader records its position before it consumes a pending LF or skips blank lines.
        let skipped = bytes[offset..]
            .iter()
            .take_while(|&&byte| matches!(byte, b'\r' | b'\n'))
            .count();
        1 + breaks.partition_point(|&start| start <= offset + skipped) as u64
    };
    let mut metadata = None;
    let mut keys = BTreeSet::new();
    let mut series = Vec::new();
    let mut days = Vec::new();
    let mut missing = 0;
    let mut sensitive = false;
    for record in csv.records() {
        let record = record.map_err(|err| issue(physical_line(err.position()), "row", "one value per column"))?;
        let line = physical_line(record.position());
        if days.len() == MAX_ROWS {
            return Err(issue(line, "rows", "at most 10,000 data rows"));
        }
        let [
            date,
            metric,
            statistic,
            value,
            unit,
            source,
            provider_ids,
            method_key,
            method_version,
            digest,
            timezone,
            boundary,
            coverage,
            sample_count,
            sensitivity,
        ] = indices.map(|index| &record[index]);
        let date: NaiveDate = date
            .parse()
            .ok()
            .filter(|d: &NaiveDate| d.to_string() == date && ("0002-01-01"..="9998-12-31").contains(&date))
            .ok_or_else(|| issue(line, "date", "a local date in YYYY-MM-DD format"))?;
        let statistics = match (metric, unit) {
            ("steps", "count") => &["sum"][..],
            ("hrv_rmssd" | "hrv_sdnn", "ms") | ("hr_resting", "bpm") => &["mean", "median"][..],
            _ => {
                return Err(issue(
                    line,
                    "metric / unit",
                    "steps / count, hrv_rmssd / ms, hrv_sdnn / ms, or hr_resting / bpm",
                ));
            }
        };
        if !statistics.contains(&statistic) {
            return Err(issue(
                line,
                "statistic",
                "sum for steps, mean or median for heart measurements",
            ));
        }
        let value = nullable(value)
            .filter(|v| valid_value(*v))
            .ok_or_else(|| issue(line, "value", "a finite non-negative number or null"))?;
        let coverage = nullable(coverage)
            .filter(|v| v.is_none_or(|n| (0.0..=1.0).contains(&n)))
            .ok_or_else(|| issue(line, "coverage", "a number between 0 and 1 or null"))?;
        let sample_count = nullable(sample_count)
            .filter(|v| v.is_none_or(|n| n >= 0))
            .ok_or_else(|| issue(line, "sample_count", "a non-negative integer or null"))?;
        let zone: Tz = timezone
            .parse()
            .map_err(|_| issue(line, "timezone", "an IANA time zone such as Europe/Madrid"))?;
        let (starts_at, ends_at) = period(date, zone, boundary).ok_or_else(|| {
            issue(
                line,
                "boundary",
                "day or night with unambiguous local start and end times",
            )
        })?;
        if !text(source) || !text(method_key) || !text(method_version) {
            return Err(issue(
                line,
                "source_id / method_key / method_version",
                "1 to 120 bytes of plain text",
            ));
        }
        let config_digest = match digest {
            "null" => None,
            s if s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => Some(s.into()),
            _ => return Err(issue(line, "config_digest", "a lowercase SHA-256 digest or null")),
        };
        let providers: BTreeSet<_> = provider_ids.split('|').collect();
        if providers.len() > 20
            || providers.iter().any(|p| {
                if *p == "unknown" {
                    providers.len() != 1
                } else {
                    !providers::ingest_allowed(p)
                }
            })
        {
            return Err(issue(
                line,
                "providers",
                "supported provider IDs separated by |, or unknown",
            ));
        }
        sensitive |= sensitivity
            .parse::<bool>()
            .map_err(|_| issue(line, "sensitive", "true or false"))?;
        let method = Method {
            method_key: method_key.into(),
            method_version: method_version.into(),
            config_digest,
            timezone: timezone.into(),
            boundary: boundary.into(),
        };
        let rows_metadata = (
            source.to_owned(),
            providers.into_iter().map(str::to_owned).collect::<Vec<_>>(),
            method,
        );
        if metadata.get_or_insert_with(|| rows_metadata.clone()) != &rows_metadata {
            return Err(issue(
                line,
                "source / method",
                "the same source, providers, method and boundary on every row",
            ));
        }
        if !keys.insert((date, metric.to_owned(), statistic.to_owned())) {
            return Err(issue(
                line,
                "date / metric / statistic",
                "one row per date, metric and statistic",
            ));
        }
        let key = SeriesKey {
            metric: metric.into(),
            statistic: statistic.into(),
            unit: unit.into(),
        };
        if !series.contains(&key) {
            series.push(key.clone());
        }
        missing += usize::from(value.is_none());
        days.push(InputDay {
            key,
            day: Day {
                date,
                value,
                coverage,
                sample_count,
                row: line as i32,
                starts_at,
                ends_at,
            },
        });
    }
    let (source, providers, method) = metadata.ok_or_else(|| issue(2, "rows", "at least one data row"))?;
    Ok(Preview {
        checksum: hex::encode(Sha256::digest(bytes)),
        columns,
        days,
        series,
        missing,
        source,
        providers,
        method,
        sensitive,
    })
}

fn period(date: NaiveDate, zone: Tz, boundary: &str) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let (start, end, hour, named) = match boundary {
        "day" => (date, date.checked_add_days(Days::new(1))?, 0, [date, date]),
        "night" => {
            let before = date.checked_sub_days(Days::new(1))?;
            (before, date, 12, [before, date])
        }
        _ => return None,
    };
    // A boundary on a date the clocks skipped entirely would move to the next date that exists.
    if !named.into_iter().all(|d| date_exists(zone, d)) {
        return None;
    }
    let local = |d: NaiveDate| local_instant(zone, d.and_hms_opt(hour, 0, 0)?);
    let (start, end) = (local(start)?, local(end)?);
    (start < end).then_some((start, end))
}

/// Whether some instant falls on local `date` in `zone`. Pacific/Apia skipped all of 2011-12-30; a
/// date whose midnight alone is skipped (America/Havana) still exists.
fn date_exists(zone: Tz, date: NaiveDate) -> bool {
    let midnight = |d: NaiveDate| local_instant(zone, d.and_hms_opt(0, 0, 0)?);
    match (midnight(date), date.checked_add_days(Days::new(1)).and_then(midnight)) {
        (Some(start), Some(end)) => start < end,
        _ => false,
    }
}

/// The instant a local wall time names in `zone`. A time that happens twice (clocks go back)
/// takes the earlier one. A time the clocks skip (clocks go forward) takes the first instant
/// after the skip, so a day that starts inside a skipped hour starts when the clocks resume.
fn local_instant(zone: Tz, wall: NaiveDateTime) -> Option<DateTime<Utc>> {
    if let Some(t) = zone.from_local_datetime(&wall).earliest() {
        return Some(t.to_utc());
    }
    // Inside a gap: the first wall time after it is the transition instant. Gaps are at most
    // a day long (Pacific/Apia skipped 2011-12-30), so search forward minute by minute and
    // then back by seconds for transitions that are not on a whole minute.
    let mut after = (1..=24 * 60).find_map(|m| {
        let t = wall.checked_add_signed(TimeDelta::minutes(m))?;
        zone.from_local_datetime(&t).earliest().map(|t| t.to_utc())
    })?;
    while let Some(t) = after.checked_sub_signed(TimeDelta::seconds(1)) {
        let local = t.with_timezone(&zone).naive_local();
        if local < wall {
            break;
        }
        after = t;
    }
    Some(after)
}

/// Today's local date in a series' time zone, so a default window ends on the caller's
/// current local day rather than the UTC one.
pub fn local_today(timezone: &str, now: DateTime<Utc>) -> NaiveDate {
    timezone
        .parse::<Tz>()
        .map_or_else(|_| now.date_naive(), |zone| now.with_timezone(&zone).date_naive())
}

pub fn terms_allow(reader: Reader, providers: &[String]) -> bool {
    !providers.is_empty() && providers.iter().all(|provider| reader.sees(provider))
}

pub fn may_read(perm: &Permission, sensitive: bool) -> bool {
    perm.has("read:wearables") && (!sensitive || perm.may_read_sensitive("read:wearables"))
}

pub fn require_import(perm: &Permission, sensitive: bool) -> Result<()> {
    if perm.can("import") && may_read(perm, sensitive) {
        Ok(())
    } else {
        Err(Error::access_denied(
            "scope_missing",
            "Import needs the import role and read:wearables, plus read:sensitive for sensitive files.",
        ))
    }
}

/// The catalogue turn of one profile's daily series: exclusive while an import stamps a new series,
/// shared while a read compares series against a cutoff. Held to the end of the transaction.
pub async fn lock_catalogue(conn: &mut PgConnection, profile: Uuid, exclusive: bool) -> Result<()> {
    let sql = if exclusive {
        "select pg_advisory_xact_lock(hashtextextended($1, 1602))"
    } else {
        "select pg_advisory_xact_lock_shared(hashtextextended($1, 1602))"
    };
    sqlx::query(sql).bind(profile.to_string()).execute(conn).await?;
    Ok(())
}

/// Serialize a source's imports before taking any original document lock.
pub(crate) async fn lock_import(conn: &mut PgConnection, profile: Uuid, source: &str) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 1600))")
        .bind(format!("{profile}:{source}"))
        .execute(conn)
        .await?;
    Ok(())
}

/// The original bytes have been parsed against this preview before this operation.
/// The original file is the caller's to publish, with the decision ([`import`] publishes a
/// [`StagedOriginal`], the reviewed approval lands its spool under its own claim): this writes rows only.
pub async fn save(
    conn: &mut PgConnection,
    perm: &Permission,
    filename: &str,
    bytes: &[u8],
    preview: &Preview,
) -> Result<Uuid> {
    let pid = perm.profile.id;
    require_import(perm, preview.sensitive)?;
    if filename.trim().is_empty() || filename.contains(['\0', '/', '\\']) || filename.len() > 255 {
        return Err(Error::Invalid(
            "filename must be a base filename of up to 255 bytes".into(),
        ));
    }
    lock_import(conn, pid, &preview.source).await?;
    // Read before inserting, under the source's lock: an insert takes a value from the shared source
    // sequence even when it conflicts, and a retry must not use one up.
    let existing: Option<i16> = sqlx::query_scalar(
        "select id from wearable_source where profile_id = $1 and provider = 'derived_csv'
         and device is null and external_id = $2",
    )
    .bind(pid)
    .bind(&preview.source)
    .fetch_optional(&mut *conn)
    .await?;
    let source_id: i16 = match existing {
        Some(id) => id,
        None => {
            sqlx::query_scalar(
                "insert into wearable_source(profile_id, provider, external_id) values ($1, 'derived_csv', $2)
                 returning id",
            )
            .bind(pid)
            .bind(&preview.source)
            .fetch_one(&mut *conn)
            .await?
        }
    };
    let m = &preview.method;
    let prior = sqlx::query_as::<_, (Uuid, Uuid, bool)>(
        "select w.id, w.document_id, d.profile_id is not distinct from $1 and d.status = 'active'
                 and d.blob_sha256 = decode($8, 'hex') and (d.doc_type is not distinct from 'cycle') = false
         from wearable_derivation w join document d on d.id = w.document_id
         where w.profile_id = $1 and w.source_id = $2 and w.method_key = $3 and w.method_version = $4
         and w.config_digest is not distinct from $5 and w.timezone = $6 and w.boundary = $7",
    )
    .bind(pid)
    .bind(source_id)
    .bind(&m.method_key)
    .bind(&m.method_version)
    .bind(&m.config_digest)
    .bind(&m.timezone)
    .bind(&m.boundary)
    .bind(&preview.checksum)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((id, document, same)) = prior {
        // The same file again: lock its document in the review lock order (an approval already holds
        // it as the upload's duplicate) and read it again under that lock before answering the series.
        if same
            && crate::lock_set::lock_document(conn, document, crate::lock_set::RowMode::Share)
                .await?
                .taken()
        {
            let still: Option<bool> = sqlx::query_scalar(
                "select profile_id is not distinct from $1 and status = 'active' and blob_sha256 = decode($2, 'hex')
                 and (doc_type is not distinct from 'cycle') = false
                 from document where id = $3",
            )
            .bind(pid)
            .bind(&preview.checksum)
            .bind(document)
            .fetch_optional(&mut *conn)
            .await?;
            if still == Some(true) && crate::documents::file_opens(conn, perm, document).await? {
                return Ok(id);
            }
        }
        return Err(Error::Review(
            "This source and method already identify a series. Correct a day or use a distinct series identifier."
                .into(),
        ));
    }
    let doc = create_document_without_reactivation(
        conn,
        &NewDocument {
            filename: Some(filename),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                perm.profile.household_id,
                Some(pid),
                &preview.checksum,
                "text/csv",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    let active: bool = sqlx::query_scalar(
        "select exists(select 1 from document where id = $1 and profile_id = $2
         and status = 'active' and doc_type = 'wearables' and mime = 'text/csv')",
    )
    .bind(doc.id)
    .bind(pid)
    .fetch_one(&mut *conn)
    .await?;
    if !active || !crate::documents::file_opens(conn, perm, doc.id).await? {
        return Err(unavailable());
    }
    if preview.sensitive {
        sqlx::query("update document set flags = flags || '{\"sensitive\": true}'::jsonb where id = $1")
            .bind(doc.id)
            .execute(&mut *conn)
            .await?;
    }
    // Stamp the series after taking the catalogue's turn, not at the transaction's start: a catalogue
    // page that pinned an earlier cutoff either waited for this commit or holds the turn until it ends,
    // so no cutoff it handed to a later page admits a series it did not list ([`lock_catalogue`]).
    lock_catalogue(&mut *conn, pid, true).await?;
    let id: Uuid = sqlx::query_scalar(
        "insert into wearable_derivation(profile_id, source_id, document_id, method_key, method_version,
         config_digest, timezone, boundary, providers, sensitive, created_at)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,clock_timestamp())
         returning id",
    )
    .bind(pid)
    .bind(source_id)
    .bind(doc.id)
    .bind(&m.method_key)
    .bind(&m.method_version)
    .bind(&m.config_digest)
    .bind(&m.timezone)
    .bind(&m.boundary)
    .bind(&preview.providers)
    .bind(preview.sensitive)
    .fetch_one(&mut *conn)
    .await?;
    for InputDay { key, day } in &preview.days {
        let src = row_source(conn, pid, doc.id, day.row).await?;
        sqlx::query(
            "insert into wearable_derived_day(profile_id, derivation_id, metric, local_date, statistic, value_numeric,
             unit, sample_count, coverage, quality, source_row, src_id, starts_at, ends_at)
             values ($1,$2,$3,$4,$5,$6,$7,$8,$9,'supplied',$10,$11,$12,$13)",
        )
        .bind(pid)
        .bind(id)
        .bind(&key.metric)
        .bind(day.date)
        .bind(&key.statistic)
        .bind(day.value)
        .bind(&key.unit)
        .bind(day.sample_count)
        .bind(day.coverage)
        .bind(day.row)
        .bind(src)
        .bind(day.starts_at)
        .bind(day.ends_at)
        .execute(&mut *conn)
        .await?;
    }
    Ok(id)
}

/// Import a previewed CSV without review, for `principal` on `profile_id`. The caller checked the
/// permission before reading the file; this checks it again under lock before saving. The original is
/// staged and its cleanup job committed first, on a connection of its own, and published with the
/// decision ([`StagedOriginal`]): no import holds two connections at once, a rollback leaves no file,
/// and a retry whose original went missing stores it again. Writes `event` with the series id and
/// commits.
pub async fn import(
    pool: &sqlx::PgPool,
    blobs: &BlobStore,
    principal: &Principal,
    profile_id: Uuid,
    file: CsvFile<'_>,
    mut event: AuditEvent,
) -> Result<Uuid> {
    let CsvFile {
        filename,
        bytes,
        preview,
    } = file;
    let staged = {
        let mut conn = pool.acquire().await?;
        StagedOriginal::stage(&mut conn, blobs, profile_id, bytes).await?
    };
    let decided = async {
        let mut tx = pool.begin().await?;
        let saved = async {
            let perm = lock_own_permission(&mut tx, principal, profile_id).await?;
            require_import(&perm, preview.sensitive)?;
            // The series turn, then the file, as a reviewed approval takes them.
            lock_import(&mut tx, profile_id, &preview.source).await?;
            let claim = staged.lock(&mut tx).await?;
            let id = save(&mut tx, &perm, filename, bytes, preview).await?;
            event.resource_ids = Some(vec![id.to_string()]);
            write_audit(&mut tx, &event).await?;
            staged.publish(blobs, &claim)?;
            Ok::<_, Error>(id)
        }
        .await;
        match saved {
            Ok(id) => tx.commit().await.map(|()| id).map_err(Error::from),
            Err(error) => tx.rollback().await.map_err(Error::from).and(Err(error)),
        }
    }
    .await;
    // Without a connection the staged file's job settles it.
    if let Ok(mut conn) = pool.acquire().await {
        staged.settle(&mut conn, blobs).await;
    }
    decided
}

/// A previewed CSV and the name it was uploaded under.
pub struct CsvFile<'a> {
    pub filename: &'a str,
    pub bytes: &'a [u8],
    pub preview: &'a Preview,
}

async fn row_source(conn: &mut PgConnection, pid: Uuid, document: Uuid, row: i32) -> Result<String> {
    let mut src = SrcIn::new("device");
    src.document_id = Some(document);
    src.profile_id = Some(pid);
    src.import_ref = Some(format!("csv:line:{row}"));
    create_src(conn, &src).await
}

pub fn unavailable() -> Error {
    Error::NotFound("This daily series or row is unavailable.".into())
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Derivation {
    pub id: Uuid,
    pub document_id: Uuid,
    pub source: String,
    pub providers: Vec<String>,
    pub sensitive: bool,
    pub created_at: DateTime<Utc>,
    #[serde(flatten)]
    #[sqlx(flatten)]
    pub method: Method,
}

pub async fn derivations(conn: &mut PgConnection, perm: &Permission, id: Option<Uuid>) -> Result<Vec<Derivation>> {
    let found = sqlx::query_as::<_, Derivation>(
        "select w.*, s.external_id as source from wearable_derivation w join wearable_source s on s.id = w.source_id
         join document d on d.id = w.document_id and d.profile_id = w.profile_id and d.status = 'active'
         where w.profile_id = $1 and ($2::uuid is null or w.id = $2) order by w.created_at desc, w.id",
    )
    .bind(perm.profile.id)
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let documents: Vec<_> = found.iter().map(|d| d.document_id).collect();
    let visible = crate::documents::files_open(conn, perm, &documents).await?;
    Ok(found
        .into_iter()
        .filter(|d| may_read(perm, d.sensitive) && visible.contains(&d.document_id))
        .collect())
}

#[derive(Serialize, sqlx::FromRow)]
pub struct SeriesRange {
    pub metric: String,
    pub statistic: String,
    pub unit: String,
    pub first_day: NaiveDate,
    pub last_day: NaiveDate,
}

pub async fn series_keys(conn: &mut PgConnection, id: Uuid) -> Result<Vec<SeriesRange>> {
    Ok(sqlx::query_as(
        "select metric, statistic, unit, min(local_date) as first_day, max(local_date) as last_day
         from wearable_derived_day where derivation_id = $1 and status = 'current'
         group by metric, statistic, unit order by metric, statistic, unit",
    )
    .bind(id)
    .fetch_all(conn)
    .await?)
}

#[derive(Serialize, sqlx::FromRow)]
pub struct StoredDay {
    pub id: Uuid,
    pub recorded_at: DateTime<Utc>,
    pub derivation_id: Uuid,
    pub metric: String,
    pub statistic: String,
    pub unit: String,
    pub src: String,
    pub quality: String,
    pub status: String,
    #[serde(flatten)]
    #[sqlx(flatten)]
    pub day: Day,
}

const DAYS_QUERY: &str =
    "select id, derivation_id, recorded_at, metric, statistic, unit, src_id as src, quality, status, local_date as date,
     value_numeric as value, coverage, sample_count, source_row as row, starts_at, ends_at
     from wearable_derived_day";

pub async fn series(
    conn: &mut PgConnection,
    id: Uuid,
    metric: &str,
    statistic: &str,
    from: NaiveDate,
    to: NaiveDate,
    snapshot: Option<DateTime<Utc>>,
) -> Result<Vec<StoredDay>> {
    wait_for_correction(&mut *conn, id).await?;
    read_series(conn, id, metric, statistic, from, to, snapshot).await
}

/// Wait for a correction of this series still in progress: it stamps its revision under the exclusive side
/// of this lock and commits before letting go, so a revision a cutoff admits was visible to every read made
/// at that cutoff ([`correct`]).
pub async fn wait_for_correction(conn: &mut PgConnection, id: Uuid) -> Result<()> {
    lock_revisions(conn, id, false).await
}

/// [`series`] for a caller that waited for the corrections before it took its snapshot.
pub async fn read_series(
    conn: &mut PgConnection,
    id: Uuid,
    metric: &str,
    statistic: &str,
    from: NaiveDate,
    to: NaiveDate,
    snapshot: Option<DateTime<Utc>>,
) -> Result<Vec<StoredDay>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{DAYS_QUERY} where derivation_id = $1 and metric = $2 and statistic = $3 and local_date between $4 and $5
         and case when $6::timestamptz is null then status = 'current'
             else recorded_at <= $6 and (superseded_at is null or superseded_at > $6) end
         order by local_date"
    )))
    .bind(id)
    .bind(metric)
    .bind(statistic)
    .bind(from)
    .bind(to)
    .bind(snapshot)
    .fetch_all(conn)
    .await?)
}

/// The revision lock of one series: shared for a read, exclusive for a correction. Held to the
/// end of the transaction.
async fn lock_revisions(conn: &mut PgConnection, derivation: Uuid, exclusive: bool) -> Result<()> {
    let sql = if exclusive {
        "select pg_advisory_xact_lock(hashtextextended($1, 1601))"
    } else {
        "select pg_advisory_xact_lock_shared(hashtextextended($1, 1601))"
    };
    sqlx::query(sql).bind(derivation.to_string()).execute(conn).await?;
    Ok(())
}

pub async fn target(conn: &mut PgConnection, pid: Uuid, id: Uuid) -> Result<Option<StoredDay>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{DAYS_QUERY} where id = $1 and profile_id = $2"
    )))
    .bind(id)
    .bind(pid)
    .fetch_optional(conn)
    .await?)
}

pub async fn correct(conn: &mut PgConnection, original: &StoredDay, value: Option<f64>, reason: &str) -> Result<Uuid> {
    if !valid_value(value) {
        return Err(Error::Invalid(
            "value must be a finite non-negative number or null".into(),
        ));
    }
    // Stamp the revision after taking the series' revision lock, not at the transaction's start: a
    // read that pinned an earlier cutoff either waited for this commit or holds the lock until it
    // ends, so no cutoff it handed to a later page can admit a revision it did not see.
    lock_revisions(&mut *conn, original.derivation_id, true).await?;
    let stamped: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let changed = sqlx::query(
        "update wearable_derived_day set status = 'superseded', superseded_at = $2
         where id = $1 and status = 'current'",
    )
    .bind(original.id)
    .bind(stamped)
    .execute(&mut *conn)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(Error::Review(
            "This day changed after the proposal was made. Read the current value and try again.".into(),
        ));
    }
    crate::migrate::refuse_newer_schema(&mut *conn).await?;
    Ok(sqlx::query_scalar(
        "insert into wearable_derived_day(profile_id, derivation_id, metric, local_date, statistic, value_numeric,
         unit, sample_count, coverage, quality, source_row, src_id, supersedes, status_reason, starts_at, ends_at,
         recorded_at)
         select profile_id, derivation_id, metric, local_date, statistic, $2,
         unit, sample_count, coverage, 'corrected', source_row, src_id, id, $3, starts_at, ends_at, $4
         from wearable_derived_day where id = $1 returning id",
    )
    .bind(original.id)
    .bind(value)
    .bind(reason)
    .bind(stamped)
    .fetch_one(conn)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overnight_period_ends_on_the_named_date_across_summer_time_change() {
        let date = NaiveDate::from_ymd_opt(2026, 3, 29).expect("synthetic date");
        let (start, end) = period(date, chrono_tz::Europe::Madrid, "night").expect("mapped");
        assert_eq!((end - start).num_hours(), 23);
        assert_eq!(start.to_rfc3339(), "2026-03-28T11:00:00+00:00");
        assert_eq!(end.to_rfc3339(), "2026-03-29T10:00:00+00:00");
    }

    fn day(zone: Tz, y: i32, m: u32, d: u32) -> (String, String, i64) {
        let date = NaiveDate::from_ymd_opt(y, m, d).expect("synthetic date");
        let (start, end) = period(date, zone, "day").expect("a valid local day maps");
        (start.to_rfc3339(), end.to_rfc3339(), (end - start).num_hours())
    }

    #[test]
    fn a_day_whose_midnight_is_skipped_starts_when_the_clocks_resume() {
        let havana = chrono_tz::America::Havana;
        let midnight = NaiveDate::from_ymd_opt(2026, 3, 8)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .expect("synthetic time");
        assert!(
            havana.from_local_datetime(&midnight).single().is_none(),
            "midnight is skipped"
        );
        let resumed = "2026-03-08T05:00:00+00:00".to_string();
        assert_eq!(
            day(havana, 2026, 3, 7),
            ("2026-03-07T05:00:00+00:00".into(), resumed.clone(), 24)
        );
        assert_eq!(
            day(havana, 2026, 3, 8),
            (resumed, "2026-03-09T04:00:00+00:00".into(), 23)
        );
    }

    #[test]
    fn a_day_whose_midnight_happens_twice_starts_at_the_first() {
        let havana = chrono_tz::America::Havana;
        let midnight = NaiveDate::from_ymd_opt(2026, 11, 1)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .expect("synthetic time");
        assert!(
            havana.from_local_datetime(&midnight).single().is_none(),
            "midnight repeats"
        );
        let first = "2026-11-01T04:00:00+00:00".to_string();
        assert_eq!(
            day(havana, 2026, 10, 31),
            ("2026-10-31T04:00:00+00:00".into(), first.clone(), 24)
        );
        assert_eq!(
            day(havana, 2026, 11, 1),
            (first, "2026-11-02T05:00:00+00:00".into(), 25)
        );
    }

    #[test]
    fn csv_rows_on_and_before_a_midnight_clock_change_are_accepted() {
        let columns = COLUMNS.join(",");
        let sample = "steps,sum,560,count,Sample phone,apple_health,step-sum,1,null,America/Havana,day,0.25,18,false";
        let dates = ["2026-03-07", "2026-03-08", "2026-10-31", "2026-11-01"];
        let rows: Vec<_> = dates.iter().map(|d| format!("{d},{sample}")).collect();
        let preview = parse(format!("{columns}\n{}\n", rows.join("\n")).as_bytes()).expect("valid local days");
        assert_eq!(preview.days.len(), 4);
        let days: Vec<_> = preview.days.iter().map(|d| &d.day).collect();
        assert_eq!(days[0].ends_at, days[1].starts_at);
        assert_eq!(days[2].ends_at, days[3].starts_at);
    }

    #[test]
    fn a_date_the_clocks_skip_entirely_has_no_period() {
        // Pacific/Apia skipped all of 2011-12-30: that date has no instant, so no period.
        let apia = chrono_tz::Pacific::Apia;
        let skipped = NaiveDate::from_ymd_opt(2011, 12, 30).expect("synthetic date");
        assert!(period(skipped, apia, "day").is_none());
        let before = day(apia, 2011, 12, 29);
        let after = day(apia, 2011, 12, 31);
        assert_eq!(before.1, after.0, "the days either side stay contiguous");
    }

    #[test]
    fn a_night_that_names_a_skipped_date_has_no_period() {
        // Pacific/Apia skipped 2011-12-30: the night of the 30th ends, and the night of the 31st
        // starts, at a noon that never happened.
        let apia = chrono_tz::Pacific::Apia;
        let date = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).expect("synthetic date");
        assert!(period(date(2011, 12, 30), apia, "night").is_none());
        assert!(period(date(2011, 12, 31), apia, "night").is_none());
        assert!(period(date(2011, 12, 29), apia, "night").is_some());
        assert!(period(date(2012, 1, 1), apia, "night").is_some());
        // A date whose midnight alone is skipped still exists, by day and by night.
        let havana = chrono_tz::America::Havana;
        assert!(period(date(2026, 3, 8), havana, "night").is_some());
        assert!(period(date(2026, 3, 9), havana, "night").is_some());
        assert!(period(date(2026, 3, 8), havana, "day").is_some());
    }

    #[test]
    fn the_default_end_date_is_today_in_the_series_zone() {
        let now = Utc
            .with_ymd_and_hms(2026, 12, 14, 20, 0, 0)
            .single()
            .expect("synthetic instant");
        let date = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).expect("synthetic date");
        assert_eq!(local_today("Pacific/Auckland", now), date(2026, 12, 15));
        assert_eq!(local_today("America/Havana", now), date(2026, 12, 14));
        let early = Utc
            .with_ymd_and_hms(2026, 12, 14, 2, 0, 0)
            .single()
            .expect("synthetic instant");
        assert_eq!(local_today("America/Havana", early), date(2026, 12, 13));
    }

    #[test]
    fn every_input_provider_must_allow_agent_reads() {
        let input = vec!["apple_health".into(), "oura".into()];
        assert!(terms_allow(Reader::WearablesPage, &input));
        assert!(!terms_allow(Reader::Shared, &input));
        assert!(!terms_allow(Reader::Shared, &["unknown".into()]));
        assert!(terms_allow(Reader::Shared, &["apple_health".into()]));
    }

    #[test]
    fn csv_refuses_blank_values_and_duplicate_days() {
        let format = COLUMNS.join(",");
        let row = "2026-03-29,steps,sum,null,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,null,null,false";
        assert_eq!(
            parse(format!("{format}\n{row}\n").as_bytes()).expect("one row").missing,
            1
        );
        let blank = row.replace(",sum,null,", ",sum,,");
        assert_eq!(
            parse(format!("{format}\n{blank}").as_bytes())
                .expect_err("use null")
                .field,
            "value"
        );
        assert_eq!(
            parse(format!("{format}\n{row}\n{row}").as_bytes())
                .expect_err("duplicate")
                .line,
            3
        );
    }

    #[test]
    fn csv_cites_physical_lines_after_crlf_and_blank_rows() {
        let columns = COLUMNS.join(",");
        let sample = "steps,sum,560,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.25,18,false";
        let file = format!("{columns}\r\n\r\n2026-03-29,{sample}\r2026-03-30,{sample}\r\n");
        let preview = parse(file.as_bytes()).expect("CSV uses common line endings");
        assert_eq!(preview.days[0].day.row, 3);
        assert_eq!(preview.days[1].day.row, 4);
    }
}
