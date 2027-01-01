//! Three-level dedup (ingestion.md 4, ROADMAP v0.2), plus the per-source ledger in front of it.
//!
//! 0. **Source item**: the source's own id for an item (Message-ID, Paperless id, folder path, size
//!    and mtime) was seen already: nothing is stored again ([`seen_item`], [`record_item`]). A
//!    connector pull keys each resource it brought by its type, id, version and content, and imports only
//!    the ones its source did not send before ([`pulled_before`], [`record_pulled`]).
//! 1. **File hash**: the same bytes for the same profile are one document with one more
//!    `document_source` row (`documents::create_document` does it; [`existing_document`] asks).
//! 2. **Document fingerprint**: per page a 64-bit pHash of the rendered page (Hamming <= 6) and a
//!    64-bit simhash of the normalised text (Hamming <= 4). Every page needs its simhash: a scan is
//!    compared once OCR has read it, never on its pHash alone. A near-duplicate is still processed, then
//!    shown in review as "probably the same as document X" ([`find_near_duplicate`],
//!    [`flag_near_duplicate`]).
//! 3. **Observation match**: same profile, analyte group, canonical value, comparator, method and
//!    collection time, and not two different labs: one observation with one more provenance link
//!    ([`match_observation`], [`link_observation`]). A missing collection time or a different
//!    comparator is sent to review, never merged. A fact with no time and a timed one are compared one
//!    UTC day either side, in both orders; two facts with no time only on the same date.

use std::collections::HashMap;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, Utc};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::json;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::blobs::{BLOB_COLUMNS, BlobColumns, queue_removal, sha256_hex_to_bytes};
use crate::error::{Error, Result};
use crate::observations::ObservationIn;
use crate::review::{ReviewItemIn, create_item};

pub const PHASH_MAX_DISTANCE: u32 = 6;
/// Measured on synthetic LabNorte pages (SPIKES-v0.2.md 5): a changed footer moves 0 to 2 bits, another
/// report from the same template 8 to 20.
pub const SIMHASH_MAX_DISTANCE: u32 = 4;
/// A word pair whose second word has a digit (a value, a date, a report id) counts this many times
/// more than a template pair, so the same lab template with other values is not a near-duplicate.
const DIGIT_PAIR_WEIGHT: i64 = 8;

// ------------------------------------------------------- level 0: items ----

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SourceItem {
    pub source_id: Uuid,
    pub external_id: String,
    pub blob_sha256: Option<Vec<u8>>,
    pub document_id: Option<Uuid>,
    pub quarantine_id: Option<Uuid>,
    pub profile_id: Option<Uuid>,
    pub raw_released_at: Option<DateTime<Utc>>,
    pub seen_at: DateTime<Utc>,
}

pub async fn seen_item(conn: &mut PgConnection, source_id: Uuid, external_id: &str) -> Result<Option<SourceItem>> {
    Ok(sqlx::query_as(
        "select source_id, external_id, blob_sha256, document_id, quarantine_id, profile_id, raw_released_at, seen_at from source_item \
         where source_id = $1 and external_id = $2",
    )
    .bind(source_id)
    .bind(external_id)
    .fetch_optional(conn)
    .await?)
}

/// Remember an item, with the profile it was filed to (none for held mail). True when it was new. A
/// second call for the same id changes nothing, except the profile: the item names the profile it was
/// last filed to (a held message released into a profile, a push that came again after its inbox moved
/// to another profile), so a profile delete takes only the files that are that profile's.
pub async fn record_item(
    conn: &mut PgConnection,
    source_id: Uuid,
    external_id: &str,
    blob_sha256: Option<&str>,
    document_id: Option<Uuid>,
    quarantine_id: Option<Uuid>,
    profile_id: Option<Uuid>,
) -> Result<bool> {
    let sha = blob_sha256.map(sha256_hex_to_bytes).transpose()?;
    let inserted: Option<bool> = sqlx::query_scalar(
        "insert into source_item (source_id, external_id, blob_sha256, document_id, quarantine_id, profile_id) \
         values ($1, $2, $3, $4, $5, $6) on conflict (source_id, external_id) do update \
         set profile_id = excluded.profile_id where excluded.profile_id is not null \
         and source_item.profile_id is distinct from excluded.profile_id returning (xmax = 0)",
    )
    .bind(source_id)
    .bind(external_id)
    .bind(sha)
    .bind(document_id)
    .bind(quarantine_id)
    .bind(profile_id)
    .fetch_optional(conn)
    .await?;
    Ok(inserted == Some(true))
}

/// A connector pull's level 0: the source sent this item before, and the pull that brought it still
/// holds it (that document is active and still on this profile). An item whose pull was retracted or
/// moved to another profile counts as new, so the next pull brings it back.
pub async fn pulled_before(
    conn: &mut PgConnection,
    source_id: Uuid,
    external_id: &str,
    profile_id: Uuid,
) -> Result<bool> {
    Ok(pulled_by(conn, source_id, external_id, profile_id).await?.is_some())
}

/// The pull that brought this item, if it still holds it ([`pulled_before`]).
pub async fn pulled_by(
    conn: &mut PgConnection,
    source_id: Uuid,
    external_id: &str,
    profile_id: Uuid,
) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "select d.id from source_item i join document d on d.id = i.document_id \
         where i.source_id = $1 and i.external_id = $2 and d.status = 'active' and d.profile_id = $3",
    )
    .bind(source_id)
    .bind(external_id)
    .bind(profile_id)
    .fetch_optional(conn)
    .await?)
}

/// Give a pulled item its new key. The row keeps the pull it names and the file it holds. Nothing changes when the
/// source has a row with the new key already.
pub async fn rename_pulled(conn: &mut PgConnection, source_id: Uuid, old: &str, new: &str) -> Result<()> {
    sqlx::query(
        "update source_item set external_id = $3 where source_id = $1 and external_id = $2 \
         and not exists (select 1 from source_item where source_id = $1 and external_id = $3)",
    )
    .bind(source_id)
    .bind(old)
    .bind(new)
    .execute(conn)
    .await?;
    Ok(())
}

/// Remember a pulled item and the pull that brought it. An item that comes back (its earlier pull was
/// retracted or moved) names the newer pull from now on. The file it named before is let go: its removal
/// is queued in this transaction for the profile whose copy the row held (`blobs::BLOB_COLUMNS`), and the
/// job keeps a file that any row still names. A row that held no copy (held mail, a file released
/// before) queues nothing. One pull of a source runs at a time, so the row read here is the one replaced.
pub async fn record_pulled(
    conn: &mut PgConnection,
    source_id: Uuid,
    external_id: &str,
    blob_sha256: &str,
    document_id: Uuid,
    profile_id: Uuid,
) -> Result<()> {
    let Some(BlobColumns { owner, live, .. }) = BLOB_COLUMNS.iter().find(|c| c.table == "source_item") else {
        return Err(Error::Other(anyhow::anyhow!(
            "blobs::BLOB_COLUMNS lists no source_item"
        )));
    };
    let sql = format!(
        "select (select s.household_id from source s where s.id = source_item.source_id), ({owner})::uuid, \
         encode(blob_sha256, 'hex') from source_item \
         where source_id = $1 and external_id = $2 and blob_sha256 is not null and ({live})"
    );
    let before: Option<(Uuid, Option<Uuid>, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(source_id)
        .bind(external_id)
        .fetch_optional(&mut *conn)
        .await?;
    sqlx::query(
        "insert into source_item (source_id, external_id, blob_sha256, document_id, profile_id) \
         values ($1, $2, $3, $4, $5) on conflict (source_id, external_id) do update \
         set blob_sha256 = excluded.blob_sha256, document_id = excluded.document_id, \
         profile_id = excluded.profile_id, raw_released_at = null, seen_at = now()",
    )
    .bind(source_id)
    .bind(external_id)
    .bind(sha256_hex_to_bytes(blob_sha256)?)
    .bind(document_id)
    .bind(profile_id)
    .execute(&mut *conn)
    .await?;
    if let Some((household, Some(owner), sha)) = before
        && (owner, sha.as_str()) != (profile_id, blob_sha256.to_lowercase().as_str())
    {
        queue_removal(conn, household, owner, &sha).await?;
    }
    Ok(())
}

/// A retracted pull that the same bytes brought back is one document again, with none of its facts:
/// its ledger rows no longer hold anything, so they stop pointing at it. Returns how many.
pub async fn forget_pulled_by(conn: &mut PgConnection, source_id: Uuid, document_id: Uuid) -> Result<u64> {
    Ok(
        sqlx::query("update source_item set document_id = null where source_id = $1 and document_id = $2")
            .bind(source_id)
            .bind(document_id)
            .execute(conn)
            .await?
            .rows_affected(),
    )
}

// --------------------------------------------------- level 1: file hash ----

/// The ordinary (non-cycle) document holding these bytes for this profile (or the household, when unassigned).
pub async fn existing_document(
    conn: &mut PgConnection,
    household_id: Uuid,
    profile_id: Option<Uuid>,
    sha256: &str,
) -> Result<Option<Uuid>> {
    let sha = sha256_hex_to_bytes(sha256)?;
    Ok(crate::documents::find_by_blob(
        conn,
        Some(household_id),
        profile_id,
        &sha,
        crate::documents::DocumentFamily::Ordinary,
    )
    .await?
    .map(|d| d.id))
}

// --------------------------------------------- level 2: fingerprints ----

pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// FNV-1a, 64 bit: a stable hash for the simhash features (the same on every build and platform).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// 64-bit simhash of a page's text: lower-case alphanumeric words, features are word pairs, pairs
/// ending in a number weigh more. A changed footer moves a few bits; another report many more.
pub fn simhash64(text: &str) -> Option<u64> {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    if words.len() < 2 {
        return None;
    }
    let mut weights = [0i64; 64];
    for pair in words.windows(2) {
        let weight = if pair[1].chars().any(|c| c.is_ascii_digit()) {
            DIGIT_PAIR_WEIGHT
        } else {
            1
        };
        let h = fnv1a(format!("{} {}", pair[0], pair[1]).as_bytes());
        for (bit, w) in weights.iter_mut().enumerate() {
            *w += if h >> bit & 1 == 1 { weight } else { -weight };
        }
    }
    Some(
        weights
            .iter()
            .enumerate()
            .fold(0u64, |acc, (bit, w)| if *w > 0 { acc | 1 << bit } else { acc }),
    )
}

/// 64-bit perceptual hash (DCT pHash) of a grayscale image, row-major, `width * height` bytes: area
/// resize to 32x32, 2-D DCT-II, the 8x8 lowest frequencies without the DC term against their median.
pub fn phash64(gray: &[u8], width: usize, height: usize) -> Option<u64> {
    const N: usize = 32;
    if width == 0 || height == 0 || gray.len() < width * height {
        return None;
    }
    let mut small = [[0f64; N]; N];
    for (y, row) in small.iter_mut().enumerate() {
        let (y0, y1) = (y * height / N, ((y + 1) * height / N).max(y * height / N + 1));
        for (x, cell) in row.iter_mut().enumerate() {
            let (x0, x1) = (x * width / N, ((x + 1) * width / N).max(x * width / N + 1));
            let mut sum = 0f64;
            for yy in y0..y1.min(height) {
                for xx in x0..x1.min(width) {
                    sum += f64::from(gray[yy * width + xx]);
                }
            }
            *cell = sum / ((y1.min(height) - y0) * (x1.min(width) - x0)) as f64;
        }
    }
    let cos: Vec<Vec<f64>> = (0..8)
        .map(|u| {
            (0..N)
                .map(|x| ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / (2 * N) as f64).cos())
                .collect()
        })
        .collect();
    let mut coef = Vec::with_capacity(64);
    for u in 0..8 {
        for v in 0..8 {
            let mut s = 0f64;
            for (y, row) in small.iter().enumerate() {
                for (x, p) in row.iter().enumerate() {
                    s += p * cos[u][y] * cos[v][x];
                }
            }
            coef.push(s);
        }
    }
    let mut ac: Vec<f64> = coef[1..].to_vec();
    ac.sort_by(f64::total_cmp);
    let median = ac[ac.len() / 2];
    Some(coef.iter().enumerate().fold(
        0u64,
        |acc, (i, c)| if i > 0 && *c > median { acc | 1 << i } else { acc },
    ))
}

/// Store a page's fingerprints (either may be unknown: no text, or not rendered).
pub async fn store_page_fingerprint(
    conn: &mut PgConnection,
    document_id: Uuid,
    page_no: i32,
    phash: Option<u64>,
    simhash: Option<u64>,
) -> Result<()> {
    sqlx::query(
        "update document_page set phash = coalesce($3, phash), text_simhash = coalesce($4, text_simhash) \
         where document_id = $1 and page_no = $2",
    )
    .bind(document_id)
    .bind(page_no)
    .bind(phash.map(|p| p.to_be_bytes().to_vec()))
    .bind(simhash.map(|s| s as i64))
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NearDuplicate {
    pub document_id: Uuid,
    pub pages: i32,
    pub max_phash_distance: Option<u32>,
    pub max_simhash_distance: Option<u32>,
}

type Prints = HashMap<i32, (Option<u64>, Option<u64>)>;

fn prints_of(rows: &[sqlx::postgres::PgRow]) -> Result<HashMap<Uuid, Prints>> {
    let mut out: HashMap<Uuid, Prints> = HashMap::new();
    for r in rows {
        let doc: Uuid = r.try_get("document_id")?;
        let page: i32 = r.try_get("page_no")?;
        let ph: Option<Vec<u8>> = r.try_get("phash")?;
        let sh: Option<i64> = r.try_get("text_simhash")?;
        let ph = ph.and_then(|b| <[u8; 8]>::try_from(b.as_slice()).ok().map(u64::from_be_bytes));
        out.entry(doc).or_default().insert(page, (ph, sh.map(|s| s as u64)));
    }
    Ok(out)
}

/// Compare two documents page by page: every page needs its text simhash on both sides, and every
/// fingerprint both sides have must be within its distance. The pHash alone never decides: a page of
/// the same lab template looks the same whatever values it holds (0 to 2 bits apart), so a scan is
/// compared once OCR has given it words.
fn compare(a: &Prints, b: &Prints) -> Option<(Option<u32>, Option<u32>)> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let (mut max_p, mut max_s): (Option<u32>, Option<u32>) = (None, None);
    for (page, (pa, sa)) in a {
        let (pb, sb) = b.get(page)?;
        let d = hamming((*sa)?, (*sb)?);
        if d > SIMHASH_MAX_DISTANCE {
            return None;
        }
        max_s = Some(max_s.map_or(d, |m| m.max(d)));
        if let (Some(x), Some(y)) = (pa, pb) {
            let d = hamming(*x, *y);
            if d > PHASH_MAX_DISTANCE {
                return None;
            }
            max_p = Some(max_p.map_or(d, |m| m.max(d)));
        }
    }
    Some((max_p, max_s))
}

/// The closest earlier active document of the same profile whose pages match this one's
/// fingerprints, if any. The exact-hash twin is level 1's job and is not looked at here.
pub async fn find_near_duplicate(conn: &mut PgConnection, document_id: Uuid) -> Result<Option<NearDuplicate>> {
    let rows = sqlx::query(
        "with me as (select id, household_id, profile_id, blob_sha256, created_at from document where id = $1) \
         select p.document_id, p.page_no, p.phash, p.text_simhash from document_page p join document d on d.id = p.document_id, me \
         where coalesce(d.profile_id, d.household_id) = coalesce(me.profile_id, me.household_id) \
           and d.status = 'active' \
           and (d.id = me.id or (d.blob_sha256 <> me.blob_sha256 and d.created_at <= me.created_at)) \
           and (p.phash is not null or p.text_simhash is not null)",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    let prints = prints_of(&rows)?;
    let Some(mine) = prints.get(&document_id) else {
        return Ok(None);
    };
    let mut best: Option<NearDuplicate> = None;
    for (other, theirs) in &prints {
        if *other == document_id {
            continue;
        }
        if let Some((p, s)) = compare(mine, theirs) {
            let score = p.unwrap_or(0) + s.unwrap_or(0);
            if best
                .as_ref()
                .is_none_or(|b| score < b.max_phash_distance.unwrap_or(0) + b.max_simhash_distance.unwrap_or(0))
            {
                best = Some(NearDuplicate {
                    document_id: *other,
                    pages: mine.len() as i32,
                    max_phash_distance: p,
                    max_simhash_distance: s,
                });
            }
        }
    }
    Ok(best)
}

/// Mark `document_id` as probably the same as `near.document_id` and file one `near_duplicate`
/// review item (idempotent while it is open). The document is still processed; the review offers
/// "link instead of import".
pub async fn flag_near_duplicate(conn: &mut PgConnection, document_id: Uuid, near: &NearDuplicate) -> Result<Uuid> {
    crate::review_locks::hold_named_document(&mut *conn, near.document_id).await?;
    let (household_id, profile_id): (Uuid, Option<Uuid>) =
        sqlx::query_as("update document set near_duplicate_of = $2 where id = $1 returning household_id, profile_id")
            .bind(document_id)
            .bind(near.document_id)
            .fetch_one(&mut *conn)
            .await?;
    let open: Option<Uuid> = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'near_duplicate' and status = 'open'",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = open {
        return Ok(id);
    }
    create_item(
        conn,
        &ReviewItemIn {
            kind: "near_duplicate".into(),
            household_id: Some(household_id),
            profile_id,
            payload: json!({"document_id": document_id.to_string(), "same_as": near.document_id.to_string(),
                            "pages": near.pages, "max_phash_distance": near.max_phash_distance,
                            "max_simhash_distance": near.max_simhash_distance}),
            reasons: vec!["near_duplicate".into()],
            document_id: Some(document_id),
            ref_table: Some("document".into()),
            ref_id: Some(near.document_id),
            ..ReviewItemIn::default()
        },
    )
    .await
}

// --------------------------------------------- level 3: observations ----

/// The verdict of [`match_observation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "match", rename_all = "snake_case")]
pub enum ObservationMatch {
    /// No stored fact is the same: commit a new observation.
    New,
    /// This observation already holds the fact: link the new source to it, commit nothing.
    Same { observation_id: Uuid },
    /// Maybe the same fact, but a person must say: `reason` is `collection_time_unknown`,
    /// `comparator_differs`, or `range_or_interpretation_differs`.
    Review { observation_id: Uuid, reason: String },
}

fn same_number(a: Option<Decimal>, b: Option<Decimal>) -> Option<bool> {
    Some(a?.normalize() == b?.normalize())
}

fn fold(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// The reported date, or the collection instant with its original offset.
#[derive(Clone, Copy)]
pub(crate) enum DrawTime {
    Date(NaiveDate),
    Timed(DateTime<FixedOffset>),
}

impl DrawTime {
    pub(crate) fn utc_day(self) -> NaiveDate {
        match self {
            Self::Date(date) => date,
            Self::Timed(at) => at.with_timezone(&Utc).date_naive(),
        }
    }

    pub(crate) fn legacy(at: DateTime<Utc>) -> Self {
        if at.time() == NaiveTime::MIN {
            Self::Date(at.date_naive())
        } else {
            Self::Timed(at.fixed_offset())
        }
    }

    /// A saved reading's draw, read from its stored precision. A date-only reading stays a date even
    /// when its storage instant equals a printed midnight; only an exact reading has a clock.
    pub(crate) fn stored(at: DateTime<Utc>, precision: Option<&str>, date: Option<NaiveDate>) -> Self {
        match precision {
            Some("date") => Self::Date(date.unwrap_or(at.date_naive())),
            Some("exact") => Self::Timed(at.fixed_offset()),
            _ => Self::legacy(at),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrawMatch {
    DifferentDayOrTime,
    DifferentLab,
    Possible,
    SameDate,
    SameTime,
}

/// A date-only draw can fall a UTC day away from an instant. When the incoming time retains
/// its offset, compare it to the stored printed date in that offset, as the importer does.
pub(crate) fn compare_draw(
    incoming: DrawTime,
    stored: DrawTime,
    lab: Option<&str>,
    stored_lab: Option<&str>,
) -> DrawMatch {
    let close = (incoming.utc_day() - stored.utc_day()).num_days().abs() <= 1;
    let timing = match (incoming, stored) {
        (DrawTime::Date(a), DrawTime::Date(b)) if a == b => DrawMatch::SameDate,
        (DrawTime::Timed(a), DrawTime::Timed(b)) if a == b => DrawMatch::SameTime,
        (DrawTime::Date(_), DrawTime::Timed(_)) if close => DrawMatch::Possible,
        (DrawTime::Timed(at), DrawTime::Date(date)) if close && at.date_naive() == date => DrawMatch::Possible,
        _ => return DrawMatch::DifferentDayOrTime,
    };
    if lab.zip(stored_lab).is_some_and(|(a, b)| fold(a) != fold(b)) {
        DrawMatch::DifferentLab
    } else {
        timing
    }
}

/// Level 3 for one incoming fact. `lab` is the issuing lab of the incoming row when known (the
/// document's provider); `time_known` is false when the source printed only a date.
pub async fn match_observation(
    conn: &mut PgConnection,
    obs: &ObservationIn,
    lab: Option<&str>,
    time_known: bool,
) -> Result<ObservationMatch> {
    let all = match_observations(conn, obs, lab, time_known).await?;
    // a later exact match wins over an earlier difference
    let same = all.iter().position(|m| matches!(m, ObservationMatch::Same { .. }));
    Ok(all
        .into_iter()
        .nth(same.unwrap_or_default())
        .unwrap_or(ObservationMatch::New))
}

/// Every stored fact that is, or may be, this one, the first recorded first: what [`match_observation`]
/// picks from. What it says of one never depends on the others.
pub async fn match_observations(
    conn: &mut PgConnection,
    obs: &ObservationIn,
    lab: Option<&str>,
    time_known: bool,
) -> Result<Vec<ObservationMatch>> {
    let rows = sqlx::query(
        "select o.id, o.value_num, o.value_canonical, o.unit_ucum, o.unit_canonical, o.printed_value, o.value_cmp, \
         o.method, o.effective_at, o.effective_precision, o.effective_date, o.printed_ref_range, o.interpretation, \
         d.provider_name \
         from observation o left join document d on d.id = o.document_id \
         where o.profile_id = $1 and o.alias_group = $2 and o.status in ('current', 'provisional') \
           and abs((o.effective_at at time zone 'UTC')::date - ($3 at time zone 'UTC')::date) <= 1 \
         order by o.recorded_at",
    )
    .bind(obs.profile_id)
    .bind(&obs.alias_group)
    .bind(obs.effective_at)
    .fetch_all(conn)
    .await?;
    let mine = if time_known {
        DrawTime::Timed(obs.effective_at)
    } else {
        DrawTime::Date(obs.effective_at.with_timezone(&Utc).date_naive())
    };
    let my_titre = crate::titre::parse_titre(&obs.printed_value);
    let mut found = Vec::new();
    for r in &rows {
        let their_lab: Option<String> = r.try_get("provider_name")?;
        let at: DateTime<Utc> = r.try_get("effective_at")?;
        let stored = DrawTime::stored(at, r.try_get("effective_precision")?, r.try_get("effective_date")?);
        let timing = compare_draw(mine, stored, lab, their_lab.as_deref());
        if matches!(timing, DrawMatch::DifferentDayOrTime | DrawMatch::DifferentLab) {
            continue;
        }
        let canon = same_number(obs.value_canonical, r.try_get("value_canonical")?).filter(|_| {
            obs.unit_canonical.as_deref()
                == r.try_get::<Option<String>, _>("unit_canonical")
                    .ok()
                    .flatten()
                    .as_deref()
        });
        let num = same_number(obs.value_num, r.try_get("value_num")?)
            .map(|eq| eq && obs.unit_ucum == r.try_get::<Option<String>, _>("unit_ucum").ok().flatten());
        let their_printed: String = r.try_get("printed_value").unwrap_or_default();
        let their_titre = crate::titre::parse_titre(&their_printed);
        let same_value = canon.or(num).unwrap_or_else(|| {
            if let (Some(a), Some(b)) = (&my_titre, &their_titre) {
                a.label == b.label && a.denominator == b.denominator
            } else {
                fold(&obs.printed_value) == fold(&their_printed)
            }
        });
        if !same_value {
            continue;
        }
        let method: Option<String> = r.try_get("method")?;
        if method.as_deref().map(fold) != obs.method.as_deref().map(fold) {
            continue;
        }
        let same_time = timing == DrawMatch::SameTime;
        let id: Uuid = r.try_get("id")?;
        let cmp: Option<String> = r.try_get("value_cmp")?;
        let their_cmp = cmp
            .as_deref()
            .or_else(|| their_titre.as_ref().and_then(|t| t.comparator));
        let my_cmp = obs
            .value_cmp
            .as_deref()
            .or_else(|| my_titre.as_ref().and_then(|t| t.comparator));
        let reason = if their_cmp != my_cmp {
            "comparator_differs"
        } else if !same_time {
            "collection_time_unknown"
        } else if my_titre.is_some() && their_titre.is_some() {
            let their_range: Option<&str> = r.try_get("printed_ref_range")?;
            let my_range = obs.printed_ref_range.as_deref();
            let parse_titre = crate::titre::parse_titre;
            let same_range = their_range == my_range
                || their_range
                    .and_then(parse_titre)
                    .zip(my_range.and_then(parse_titre))
                    .is_some_and(|(a, b)| a == b);
            let their_interpretation: Option<&str> = r.try_get("interpretation")?;
            if same_range && their_interpretation == obs.interpretation.as_deref() {
                found.push(ObservationMatch::Same { observation_id: id });
                continue;
            }
            "range_or_interpretation_differs"
        } else {
            found.push(ObservationMatch::Same { observation_id: id });
            continue;
        };
        found.push(ObservationMatch::Review {
            observation_id: id,
            reason: reason.into(),
        });
    }
    Ok(found)
}

/// Whether an observation is still live (current or provisional), holding a share lock on it for the
/// rest of the transaction when it is. This is the rule for where a cited source lands: a link written
/// under this lock is on a live row, and a supersession of that row (which locks it for update first)
/// waits for this transaction, then carries the link to its successor ([`carry_observation_links`]).
/// A row superseded before the lock reads as not live, so the caller looks again instead of citing it.
pub async fn lock_live_observation(conn: &mut PgConnection, observation_id: Uuid) -> Result<bool> {
    let live: Option<i32> = sqlx::query_scalar(
        "select 1 from observation where id = $1 and status in ('current', 'provisional') for share",
    )
    .bind(observation_id)
    .fetch_optional(conn)
    .await?;
    Ok(live.is_some())
}

/// Add one more provenance link to an observation (level 3 "same"). Idempotent. The observation must
/// still be live ([`lock_live_observation`]): a link on a superseded row would never reach its successor.
pub async fn link_observation(
    conn: &mut PgConnection,
    observation_id: Uuid,
    src_id: &str,
    document_id: Option<Uuid>,
) -> Result<()> {
    if !lock_live_observation(&mut *conn, observation_id).await? {
        return Err(Error::Lifecycle(format!(
            "observation {observation_id} is no longer current; cite its current version instead"
        )));
    }
    sqlx::query(
        "insert into observation_link (observation_id, src_id, document_id) values ($1, $2, $3) on conflict do nothing",
    )
    .bind(observation_id)
    .bind(src_id)
    .bind(document_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Give a successor every source linked to the version it replaces, with the time each was linked.
/// Every path that supersedes an observation (a correction, an amended report, re-derivation) calls
/// it through `supersede_observation_with_options`, in the same transaction.
pub async fn carry_observation_links(conn: &mut PgConnection, old_id: Uuid, new_id: Uuid) -> Result<()> {
    sqlx::query(
        "insert into observation_link (observation_id, src_id, document_id, linked_at) \
         select $2, src_id, document_id, linked_at from observation_link where observation_id = $1 \
         on conflict do nothing",
    )
    .bind(old_id)
    .bind(new_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// The transaction lock a hand entry takes before it looks for a stored copy of itself: two identical
/// entries saved at once are then checked one after the other. Released at commit or rollback.
pub async fn lock_manual_entry(conn: &mut PgConnection, profile_id: Uuid, alias_group: &str) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('manual-observation:' || $1::text || ':' || $2, 0))")
        .bind(profile_id)
        .bind(alias_group)
        .execute(conn)
        .await?;
    Ok(())
}

/// Level 3 for a fact a person types by hand: the current hand-entered rows of the profile that already
/// hold this entry, oldest first. The instant, precision, value, comparator, unit, method, range,
/// flag, LOINC code, printed name, and the lab the person named (`lab`; none matches only none) must
/// match, so the same value typed for two labs stays two readings. The query only considers
/// self-reported rows:
/// - an entry with no time (precision `date`, or a midnight UTC instant with no stated precision) is
///   never matched: two results on one day can be two readings, which is the level-3 rule
///   (`collection_time_unknown` in [`match_observation`]);
/// - a row that carries a `document_id` (an imported fact, or a hand correction of one) is never
///   matched, so retracting a document can never take a hand-typed entry with it.
///
/// Call it inside the transaction that will store the entry: it takes a transaction lock on the
/// profile and alias group, so two identical entries sent at once are checked one after the other.
/// The caller keeps only the rows it may read.
pub async fn same_manual_observations(
    conn: &mut PgConnection,
    obs: &ObservationIn,
    precision: &str,
    lab: Option<&str>,
) -> Result<Vec<crate::observations::Observation>> {
    lock_manual_entry(&mut *conn, obs.profile_id, &obs.alias_group).await?;
    let midnight = obs.effective_at.with_timezone(&Utc).time() == chrono::NaiveTime::MIN;
    if precision == crate::observations::EffectivePrecision::Date.as_str()
        || (precision == crate::observations::EffectivePrecision::Unspecified.as_str() && midnight)
    {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        "select * from observation where profile_id = $1 and alias_group = $2 and status = 'current' \
           and document_id is null and source_kind = 'self_reported' \
           and category = $3 and effective_at = $4 and effective_precision = $5 \
           and value_num is not distinct from $6 \
           and (value_num is not null or lower(btrim(printed_value)) = lower(btrim($7))) \
           and value_cmp is not distinct from $8 and value_code is not distinct from $9 \
           and unit_ucum is not distinct from $10 \
           and (unit_ucum is not null or lower(btrim(coalesce(printed_unit, ''))) = lower(btrim(coalesce($11, '')))) \
           and lower(btrim(coalesce(method, ''))) = lower(btrim(coalesce($12, ''))) \
           and ref_low is not distinct from $13 and ref_high is not distinct from $14 \
           and printed_ref_range is not distinct from $15 and interpretation is not distinct from $16 \
           and loinc is not distinct from $17 and printed_name = $18 \
           and exists (select 1 from src s where s.id = observation.src_id \
                        and lower(btrim(coalesce(s.lab, ''))) = lower(btrim(coalesce($19, '')))) \
         order by recorded_at, id",
    )
    .bind(obs.profile_id)
    .bind(&obs.alias_group)
    .bind(&obs.category)
    .bind(obs.effective_at)
    .bind(precision)
    .bind(obs.value_num)
    .bind(&obs.printed_value)
    .bind(&obs.value_cmp)
    .bind(&obs.value_code)
    .bind(&obs.unit_ucum)
    .bind(&obs.printed_unit)
    .bind(&obs.method)
    .bind(obs.ref_low)
    .bind(obs.ref_high)
    .bind(&obs.printed_ref_range)
    .bind(&obs.interpretation)
    .bind(&obs.loinc)
    .bind(&obs.printed_name)
    .bind(lab)
    .fetch_all(conn)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_template_with_other_values_is_not_a_near_duplicate() {
        // A full page (30 rows). On a short page the footer weighs more and a re-download can be missed,
        // which is harmless: level 3 still matches the facts.
        let rows = [
            "Hemoglobina",
            "Hematocrito",
            "Leucocitos",
            "Plaquetas",
            "Glucosa",
            "Creatinina",
            "Urea",
            "Sodio",
            "Potasio",
            "Colesterol total",
            "HDL",
            "LDL",
            "Triglicéridos",
            "TSH",
            "T4 libre",
            "Ferritina",
            "Hierro",
            "Vitamina D",
            "Vitamina B12",
            "Ácido fólico",
            "GOT",
            "GPT",
            "GGT",
            "Fosfatasa alcalina",
            "Bilirrubina",
            "Proteínas totales",
            "Albúmina",
            "Calcio",
            "Fósforo",
            "Magnesio",
        ];
        let page = |seed: u32, printed: &str| {
            let mut s = format!("LabNorte Informe de resultados Paciente RIVERA ALEX Nº de informe LN-{seed} ");
            for (i, n) in rows.iter().enumerate() {
                let v = (i as u32 * 37 + seed * 13) % 200;
                s.push_str(&format!(
                    "{n} {v},{} mg/dL {} - {} ",
                    (i as u32 + seed) % 10,
                    v / 2,
                    v * 2
                ));
            }
            s + printed
        };
        assert_eq!(simhash64("one"), None);
        let a = simhash64(&page(0, "Impreso 14/09/2026 10:31")).expect("hash");
        let again = simhash64(&page(0, "Impreso 02/10/2026 08:02")).expect("hash");
        assert!(
            hamming(a, again) <= SIMHASH_MAX_DISTANCE,
            "re-download {} bits",
            hamming(a, again)
        );
        for seed in 1..20 {
            let next = simhash64(&page(seed, "Impreso 14/09/2026 10:31")).expect("hash");
            assert!(
                hamming(a, next) > SIMHASH_MAX_DISTANCE,
                "report {seed} only {} bits",
                hamming(a, next)
            );
        }
    }

    fn page(seed: u32, noise: u8) -> Vec<u8> {
        (0..200 * 280)
            .map(|i| {
                let (x, y) = (i % 200, i / 200);
                let ink = (x / 20 + y / 14 + seed).is_multiple_of(3) as u8 * 180;
                255 - ink - (i.wrapping_mul(2_654_435_761) >> 28) as u8 % (noise + 1)
            })
            .collect()
    }

    #[test]
    fn phash_is_close_for_a_noisy_copy_and_far_for_another_page() {
        let a = phash64(&page(0, 0), 200, 280).expect("hash");
        let noisy = phash64(&page(0, 12), 200, 280).expect("hash");
        let other = phash64(&page(1, 0), 200, 280).expect("hash");
        assert!(
            hamming(a, noisy) <= PHASH_MAX_DISTANCE,
            "noise moved {}",
            hamming(a, noisy)
        );
        assert!(
            hamming(a, other) > PHASH_MAX_DISTANCE,
            "another page only {}",
            hamming(a, other)
        );
        assert_eq!(phash64(&[], 0, 0), None);
    }

    #[test]
    fn pages_compare_on_every_fingerprint_both_sides_have() {
        let a: Prints = [(1, (Some(0u64), Some(0u64)))].into();
        let near: Prints = [(1, (Some(0b111u64), Some(0b1u64)))].into();
        let far_text: Prints = [(1, (Some(0u64), Some(0xffu64)))].into();
        let none: Prints = [(1, (None, None))].into();
        let picture_only: Prints = [(1, (Some(0b1u64), None))].into();
        assert_eq!(compare(&a, &near), Some((Some(3), Some(1))));
        assert_eq!(compare(&a, &picture_only), None, "the pHash alone never decides");
        assert_eq!(compare(&picture_only, &picture_only), None);
        assert_eq!(compare(&a, &far_text), None);
        assert_eq!(compare(&a, &none), None);
        let two: Prints = [(1, (Some(0u64), None)), (2, (Some(0u64), None))].into();
        assert_eq!(compare(&a, &two), None, "page counts differ");
    }
}
