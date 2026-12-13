//! Long notes, versioned current-state narratives, and bounded source quotations (MCP v2 lane C).
//!
//! Extends the existing `note` table from migration 0001 with explicit v2 kinds (`note`,
//! `current_state`, `visit_note`, `visit_prep`, `records_request`), narrative length limits
//! (4,000 chars for short notes; 24,000 chars for narrative kinds), visit and family-relative
//! links, and separately stored document quotes (`note_quote`) gated at read time.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::Permission;
use crate::blobs::{BlobOwner, BlobStore};
use crate::documents::page_words::{lines, read_words};
use crate::error::{Error, Result, is_unique_violation};
use crate::lifecycle;
use crate::observations::SENSITIVITY;
use crate::provenance::{SrcRef, ensure_src};
use crate::visibility::{Audience, Domain, Fact};

/// Note kinds introduced by MCP v2.
pub const NOTE_KINDS: [&str; 5] = ["note", "current_state", "visit_note", "visit_prep", "records_request"];

/// Legacy note kinds from migration 0001 that remain readable and correctable.
pub const LEGACY_NOTE_KINDS: [&str; 3] = ["priorities", "journal", "finding_comment"];

/// Narrative kinds allowed up to 24,000 characters.
pub const NARRATIVE_KINDS: [&str; 4] = ["current_state", "visit_note", "visit_prep", "records_request"];

/// Valid quote origin labels.
pub const QUOTE_ORIGINS: [&str; 3] = ["document_region", "document_page", "ocr_text"];

pub const SHORT_BODY_MAX_CHARS: usize = 4_000;
pub const NARRATIVE_BODY_MAX_CHARS: usize = 24_000;
pub const TITLE_MAX_CHARS: usize = 500;
pub const REASON_MAX_CHARS: usize = 500;
pub const MAX_QUOTES: usize = 4;
pub const MAX_QUOTE_CHARS: usize = 2_000;
pub const MAX_TOTAL_QUOTE_CHARS: usize = 4_000;

/// Maximum body length in Unicode scalar values for a given note kind.
pub fn body_limit(kind: &str) -> usize {
    if NARRATIVE_KINDS.contains(&kind) {
        NARRATIVE_BODY_MAX_CHARS
    } else {
        SHORT_BODY_MAX_CHARS
    }
}

pub fn is_valid_note_kind(kind: &str, allow_legacy: bool) -> bool {
    NOTE_KINDS.contains(&kind) || (allow_legacy && LEGACY_NOTE_KINDS.contains(&kind))
}

/// Lifecycle filter for listing notes and private records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleFilter {
    #[default]
    Current,
    History,
    All,
}

impl LifecycleFilter {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "current" => Ok(Self::Current),
            "history" => Ok(Self::History),
            "all" => Ok(Self::All),
            _ => Err(Error::Invalid(format!(
                "lifecycle must be 'current', 'history', or 'all' (got {s:?})"
            ))),
        }
    }

    pub(crate) fn statuses(self) -> &'static [&'static str] {
        match self {
            Self::Current => &["current"],
            Self::History => &["superseded", "retracted"],
            Self::All => &["current", "superseded", "retracted"],
        }
    }
}

/// A bounded document quotation attached to a note.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteQuoteIn {
    pub src_id: String,
    pub page_no: i32,
    #[serde(default)]
    pub bbox: Option<[f32; 4]>,
    #[serde(default = "default_quote_origin")]
    pub origin: String,
    pub quoted_text: String,
    /// Accepted for wire compatibility; ignored on write and computed by the server
    /// from whether the matched excerpt is a strict subset of the cited bbox or page.
    #[serde(default)]
    pub clipped: bool,
}

fn default_quote_origin() -> String {
    "document_region".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct NoteQuote {
    pub id: Uuid,
    pub note_id: Uuid,
    pub position: i16,
    pub src_id: String,
    pub document_id: Option<Uuid>,
    pub page_no: i32,
    pub bbox: Option<Vec<f32>>,
    pub origin: String,
    pub quoted_text: String,
    pub clipped: bool,
    pub created_at: DateTime<Utc>,
}

/// Input for creating or correcting a note.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteIn {
    pub profile_id: Uuid,
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    pub body: String,
    #[serde(default = "default_author_kind")]
    pub author_kind: String,
    #[serde(default)]
    pub author_id: Option<Uuid>,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub attach_to: Option<String>,
    #[serde(default)]
    pub visit_id: Option<Uuid>,
    #[serde(default)]
    pub relative_ids: Vec<Uuid>,
    #[serde(default)]
    pub effective_at: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
    #[serde(default)]
    pub quotes: Vec<NoteQuoteIn>,
}

fn default_author_kind() -> String {
    "person".into()
}

/// A stored note row (without quotes; see [`NoteDetail`] for read-time-gated quotes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct NoteRow {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub kind: String,
    pub title: Option<String>,
    pub author_kind: String,
    pub author_id: Option<Uuid>,
    pub lang: Option<String>,
    pub attach_to: Option<String>,
    pub body: String,
    pub visit_id: Option<Uuid>,
    pub relative_ids: Vec<Uuid>,
    pub effective_at: Option<DateTime<Utc>>,
    pub recorded_at: DateTime<Utc>,
    pub src_id: Option<String>,
    pub status: String,
    pub status_reason: Option<String>,
    pub supersedes: Option<Uuid>,
    pub superseded_at: Option<DateTime<Utc>>,
    pub sensitivity: Vec<String>,
}

impl NoteRow {
    pub fn written_at(&self) -> DateTime<Utc> {
        self.effective_at.unwrap_or(self.recorded_at)
    }

    pub fn is_sensitive(&self) -> bool {
        !self.sensitivity.is_empty()
    }
}

/// A single note returned with its read-time-gated quotes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteDetail {
    #[serde(flatten)]
    pub note: NoteRow,
    pub quotes: Vec<NoteQuote>,
}

/// Filter parameters for [`list_notes`].
#[derive(Debug, Clone, Default)]
pub struct NoteListFilter {
    pub kind: Option<String>,
    pub visit_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub lifecycle: LifecycleFilter,
}

const NOTE_COLS: &str = "id, profile_id, kind, title, author_kind, author_id, lang, attach_to, \
                         body, visit_id, relative_ids, effective_at, recorded_at, src_id, \
                         status, status_reason, supersedes, superseded_at, sensitivity";

fn check_no_nul(field: &str, value: &str) -> Result<()> {
    if value.contains('\0') {
        return Err(Error::Invalid(format!("{field} cannot contain NUL characters.")));
    }
    Ok(())
}

pub fn validate_sensitivity(labels: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(labels.len());
    for label in labels {
        if !SENSITIVITY.contains(&label.as_str()) {
            return Err(Error::Invalid(format!("unknown sensitivity label: {label}")));
        }
        if seen.insert(label.as_str()) {
            out.push(label.clone());
        }
    }
    Ok(out)
}

pub fn validate_reason(reason: &str) -> Result<String> {
    check_no_nul("reason", reason)?;
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Err(Error::Invalid("reason must not be blank.".into()));
    }
    if trimmed.chars().count() > REASON_MAX_CHARS {
        return Err(Error::Invalid(format!(
            "reason must be at most {REASON_MAX_CHARS} characters."
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_note_input(input: &NoteIn, allow_legacy_kind: bool) -> Result<(Option<String>, Vec<String>, Vec<Uuid>)> {
    if !is_valid_note_kind(&input.kind, allow_legacy_kind) {
        return Err(Error::Invalid(format!("unsupported note kind: {}", input.kind)));
    }
    if !matches!(input.author_kind.as_str(), "person" | "agent" | "import") {
        return Err(Error::Invalid(format!(
            "unsupported author_kind: {}",
            input.author_kind
        )));
    }
    check_no_nul("body", &input.body)?;
    if let Some(lang) = &input.lang {
        check_no_nul("lang", lang)?;
    }
    if let Some(attach_to) = &input.attach_to {
        check_no_nul("attach_to", attach_to)?;
    }
    if input.body.trim().is_empty() {
        return Err(Error::Invalid("note body must not be blank.".into()));
    }
    let limit = body_limit(&input.kind);
    if input.body.chars().count() > limit {
        return Err(Error::Invalid(format!(
            "note body for kind '{}' must be at most {limit} characters.",
            input.kind
        )));
    }
    let title = match &input.title {
        Some(t) => {
            check_no_nul("title", t)?;
            let trimmed = t.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > TITLE_MAX_CHARS {
                return Err(Error::Invalid(format!(
                    "title must be at most {TITLE_MAX_CHARS} characters."
                )));
            } else {
                Some(trimmed.to_string())
            }
        }
        None => None,
    };
    let sensitivity = validate_sensitivity(&input.sensitivity)?;

    if input.quotes.len() > MAX_QUOTES {
        return Err(Error::Invalid(format!("at most {MAX_QUOTES} quotes are allowed.")));
    }
    let mut total_quote_chars = 0usize;
    for q in &input.quotes {
        check_no_nul("quote.src_id", &q.src_id)?;
        check_no_nul("quote.quoted_text", &q.quoted_text)?;
        if q.quoted_text.trim().is_empty() {
            return Err(Error::Invalid("quoted_text must not be blank.".into()));
        }
        total_quote_chars += validate_quote_length(&q.quoted_text)?;
        if q.page_no < 1 {
            return Err(Error::Invalid("quote page_no must be >= 1.".into()));
        }
        if !QUOTE_ORIGINS.contains(&q.origin.as_str()) {
            return Err(Error::Invalid(format!("unsupported quote origin: {}", q.origin)));
        }
        if let Some([left, top, right, bottom]) = q.bbox
            && (![left, top, right, bottom].iter().all(|v| v.is_finite()) || left >= right || top >= bottom)
        {
            return Err(Error::Invalid(
                "quote bbox must be a finite rectangle with positive area.".into(),
            ));
        }
    }
    validate_total_quote_length(total_quote_chars)?;

    let mut seen_rel = HashSet::new();
    let mut relative_ids = Vec::with_capacity(input.relative_ids.len());
    for id in &input.relative_ids {
        if seen_rel.insert(*id) {
            relative_ids.push(*id);
        }
    }

    Ok((title, sensitivity, relative_ids))
}

/// The same kind-specific scope used by source lookup.
pub fn read_scope(kind: &str) -> &'static str {
    note_domain(kind).scope()
}

fn note_domain(kind: &str) -> Domain {
    if LEGACY_NOTE_KINDS.contains(&kind) {
        Domain::Summary
    } else {
        Domain::Records
    }
}

fn require_note_read(perm: &Permission) -> Result<()> {
    if !perm.has("read:records") && !perm.has("read:summary") {
        return Err(Error::access_denied(
            "insufficient_scope",
            "Notes need read:records or read:summary.",
        ));
    }
    Ok(())
}

/// The attachment can cite a different source from the note itself (a repeated measurement
/// or a correction). Every observation on that source, including older versions, must be visible.
/// A standalone journal or a non-observation attachment adds no requirement.
pub fn visible_attachment_sql(audience: &Audience, alias: &str) -> String {
    let visible = audience.observation_sql("o");
    format!(
        "not exists (select 1 from observation o where o.profile_id = {alias}.profile_id \
         and o.src_id = {alias}.attach_to and not ({visible}))"
    )
}

async fn readable_note(conn: &mut PgConnection, perm: &Permission, row: &NoteRow) -> Result<bool> {
    let audience = Audience::peek(perm);
    if row.profile_id != perm.profile.id || !audience.sees(Fact::new(note_domain(&row.kind), row.is_sensitive())) {
        return Ok(false);
    }
    if row.attach_to.is_none() {
        return Ok(true);
    }
    let attachment = visible_attachment_sql(&audience, "note");
    let sql = format!("select {attachment} from note where id = $1");
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(row.id)
        .fetch_optional(conn)
        .await?
        .unwrap_or(false))
}

fn require_sensitive_write(perm: &Permission, kind: &str) -> Result<()> {
    if !perm.own_only().may_read_sensitive(read_scope(kind)) {
        return Err(Error::access_denied(
            "insufficient_scope",
            "read:sensitive scope is required for sensitive notes.",
        ));
    }
    Ok(())
}

async fn validate_links(
    conn: &mut PgConnection,
    perm: &Permission,
    visit_id: Option<Uuid>,
    relative_ids: &[Uuid],
) -> Result<()> {
    let own = perm.own_only();
    if !own.has("read:records") && (visit_id.is_some() || !relative_ids.is_empty()) {
        return Err(Error::NotFound("Referenced records are not available.".into()));
    }
    let sensitive = own.may_read_sensitive("read:records");
    if let Some(vid) = visit_id {
        let row: Option<(Uuid, String, Vec<String>)> =
            sqlx::query_as("select profile_id, status, sensitivity from encounter where id = $1")
                .bind(vid)
                .fetch_optional(&mut *conn)
                .await?;
        match row {
            Some((pid, status, sens))
                if pid == perm.profile.id && status == "current" && (sens.is_empty() || sensitive) => {}
            _ => return Err(Error::NotFound("Referenced visit is not available.".into())),
        }
    }
    if !relative_ids.is_empty() {
        // A shared relative's sensitivity is its ancestor's, which `family_member_access` reads.
        let rows: Vec<(Uuid, bool, bool)> = sqlx::query_as(
            "select m.id, m.ancestor_id is not null, access.sensitive from family_member m \
             join family_member_access access on access.id = m.id \
             where m.profile_id = $1 and m.status = 'current' and m.id = any($2)",
        )
        .bind(perm.profile.id)
        .bind(relative_ids)
        .fetch_all(&mut *conn)
        .await?;
        let visible: HashSet<Uuid> = rows
            .into_iter()
            .filter(|(_, shared, sensitive)| crate::family::relative_visible(&own, *shared, *sensitive))
            .map(|(id, _, _)| id)
            .collect();
        if relative_ids.iter().any(|id| !visible.contains(id)) {
            return Err(Error::NotFound(
                "One or more referenced relatives are not available.".into(),
            ));
        }
    }
    Ok(())
}

struct ResolvedQuote {
    document_id: Uuid,
    text: String,
    clipped: bool,
}

/// Keep the profile-before-document lock order used by document metadata writes.
async fn lock_quote_profile(conn: &mut PgConnection, profile: Uuid, quotes: &[NoteQuoteIn]) -> Result<()> {
    if !quotes.is_empty() {
        sqlx::query("select id from profile where id = $1 for share")
            .bind(profile)
            .fetch_optional(conn)
            .await?
            .ok_or_else(|| Error::NotFound("This profile is unavailable.".into()))?;
    }
    Ok(())
}

fn validate_quote_length(text: &str) -> Result<usize> {
    let count = text.chars().count();
    if count > MAX_QUOTE_CHARS {
        return Err(Error::Invalid(format!(
            "each quote must be at most {MAX_QUOTE_CHARS} characters."
        )));
    }
    Ok(count)
}

fn validate_total_quote_length(count: usize) -> Result<()> {
    if count > MAX_TOTAL_QUOTE_CHARS {
        return Err(Error::Invalid(format!(
            "total quote text must be at most {MAX_TOTAL_QUOTE_CHARS} characters."
        )));
    }
    Ok(())
}

async fn resolve_quote_documents(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    perm: &Permission,
    quotes: &[NoteQuoteIn],
    allow_genome_quotes: bool,
) -> Result<Vec<ResolvedQuote>> {
    let own = perm.own_only();
    if !quotes.is_empty() && !own.has("read:documents_text") {
        return Err(Error::access_denied(
            "insufficient_scope",
            "read:documents_text scope is required to quote documents.",
        ));
    }
    let mut resolved = Vec::with_capacity(quotes.len());
    let mut total_quote_chars = 0;
    for q in quotes {
        let unknown = || Error::NotFound("Referenced quote source is not available.".into());
        let (doc_id, pages): (Uuid, Option<i32>) = sqlx::query_as(
            "select d.id, d.pages from src s join document d on d.id = s.document_id \
             where s.id = $1 and s.profile_id = $2 and d.profile_id = $2 and d.status = 'active' \
             for share of d",
        )
        .bind(&q.src_id)
        .bind(own.profile.id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(unknown)?;
        if !crate::documents::file_opens(&mut *conn, &own, doc_id).await? {
            return Err(unknown());
        }
        if !allow_genome_quotes
            && crate::documents::document_profile_scope(&mut *conn, doc_id).await?
                == Some((Some(own.profile.id), "read:genome"))
        {
            return Err(Error::access_denied(
                "step_up_required",
                "Confirm it is you before quoting a genome document.",
            ));
        }
        if let Some(page_count) = pages
            && q.page_no > page_count
        {
            return Err(Error::Invalid(format!(
                "quote page_no {} exceeds document page count ({page_count}).",
                q.page_no
            )));
        }
        type PageEvidence = (bool, String, Option<String>, Option<Vec<u8>>);
        let page: Option<PageEvidence> = sqlx::query_as(
            "select text_layer_ok, word_layer, text_content, words_blob from document_page \
             where document_id = $1 and page_no = $2",
        )
        .bind(doc_id)
        .bind(q.page_no)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((text_layer_ok, word_layer, text_content, words_blob)) = page else {
            return Err(Error::Invalid(format!(
                "quote page_no {} cannot be verified without a stored document page.",
                q.page_no
            )));
        };
        let ocr_layer = matches!(word_layer.as_str(), "ocr" | "paperless_ocr");
        let has_layer = word_layer != "none" && (text_layer_ok || ocr_layer);
        let owner = BlobOwner::Profile(own.profile.id);
        let (source_text, not_found_msg) = if let Some(bbox) = q.bbox {
            let Some(hash) = words_blob.filter(|_| has_layer) else {
                return Err(Error::Invalid("quote bbox needs a stored word layer.".into()));
            };
            // Source boxes round to hundredths of a point, while OCR words keep full precision.
            let tolerance_pt = if ocr_layer { 0.01 } else { 0.0 };
            (
                visible_words_text(blobs, owner, &hash, Some((bbox, tolerance_pt)))?,
                "quote quoted_text does not appear inside the cited bbox.",
            )
        } else if let Some(hash) = words_blob.filter(|_| has_layer) {
            (
                visible_words_text(blobs, owner, &hash, None)?,
                "quote quoted_text must match whole words on the cited page.",
            )
        } else {
            let Some(stored) = text_content.filter(|_| has_layer) else {
                return Err(Error::Invalid(format!(
                    "quote page_no {} cannot be verified without stored page text.",
                    q.page_no
                )));
            };
            (stored, "quote quoted_text must match whole words on the cited page.")
        };
        let source_words: Vec<_> = source_text.split_whitespace().collect();
        let (text, clipped) = resolve_quote_excerpt(&source_words, &q.quoted_text, not_found_msg)?;
        total_quote_chars += validate_quote_length(&text)?;
        resolved.push(ResolvedQuote {
            document_id: doc_id,
            text,
            clipped,
        });
    }
    validate_total_quote_length(total_quote_chars)?;
    Ok(resolved)
}

/// Read visible words from a stored word layer, optionally filtered to a bounding box,
/// and return them joined in reading order.
fn visible_words_text(
    blobs: &BlobStore,
    owner: BlobOwner,
    hash: &[u8],
    bbox_filter: Option<([f32; 4], f32)>,
) -> Result<String> {
    let mut words = read_words(blobs, owner, hash)?;
    words.retain(|word| {
        if word.hidden.is_some() {
            return false;
        }
        let Some((bbox, tolerance_pt)) = bbox_filter else {
            return true;
        };
        let [left, top, right, bottom] = word.bbox.map(|point| point as f32);
        left >= bbox[0] - tolerance_pt
            && top >= bbox[1] - tolerance_pt
            && right <= bbox[2] + tolerance_pt
            && bottom <= bbox[3] + tolerance_pt
    });
    Ok(lines(&words)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join(" "))
}

/// Validate a requested quote against the words of its cited bbox or page,
/// returning the canonical source text and whether it is a strict excerpt (`clipped`).
fn resolve_quote_excerpt(source_words: &[&str], requested: &str, not_found_msg: &str) -> Result<(String, bool)> {
    let selected = matching_quote_words(source_words, requested).ok_or_else(|| Error::Invalid(not_found_msg.into()))?;
    Ok((selected.join(" "), selected.len() < source_words.len()))
}

fn matching_quote_words<'a>(words: &'a [&str], quote: &str) -> Option<&'a [&'a str]> {
    let requested: Vec<_> = quote.split_whitespace().collect();
    if requested.is_empty() {
        return None;
    }
    words.windows(requested.len()).find(|window| {
        window
            .iter()
            .zip(&requested)
            .enumerate()
            .all(|(i, (page, quote))| quote_word_matches(page, quote, i == 0 || i + 1 == requested.len()))
    })
}

fn quote_word_matches(page: &str, quote: &str, edge: bool) -> bool {
    if !edge || page == quote {
        return page == quote;
    }
    // A leading sign, comparator or decimal point can be part of a measured value.
    let leading = |c| {
        matches!(
            c,
            '(' | '['
                | '{'
                | '"'
                | '\''
                | '“'
                | '”'
                | '„'
                | '‘'
                | '’'
                | '‚'
                | '«'
                | '»'
                | '‹'
                | '›'
                | '¿'
                | '¡'
                | '…'
        )
    };
    let trailing = |c| {
        matches!(
            c,
            ')' | ']'
                | '}'
                | '"'
                | '\''
                | '“'
                | '”'
                | '‘'
                | '’'
                | '«'
                | '»'
                | '‹'
                | '›'
                | '.'
                | ','
                | ':'
                | ';'
                | '!'
                | '?'
                | '*'
                | '…'
        )
    };
    let quote = quote.trim_start_matches(leading).trim_end_matches(trailing);
    !quote.is_empty() && page.trim_start_matches(leading).trim_end_matches(trailing) == quote
}

async fn insert_quotes(
    conn: &mut PgConnection,
    note_id: Uuid,
    quotes: &[NoteQuoteIn],
    resolved: &[ResolvedQuote],
) -> Result<()> {
    for (idx, (q, quote)) in quotes.iter().zip(resolved).enumerate() {
        let bbox: Option<Vec<f32>> = q.bbox.map(|b| b.to_vec());
        let inserted = sqlx::query(
            "insert into note_quote (note_id, position, src_id, document_id, page_no, bbox, origin, quoted_text, clipped) \
             select $1, $2, $3, $4, $5, $6, $7, $8, $9 \
             from note n join document d on d.profile_id = n.profile_id \
             join src s on s.document_id = d.id and s.profile_id = n.profile_id \
             where n.id = $1 and d.id = $4 and s.id = $3 and d.status = 'active'",
        )
        .bind(note_id)
        .bind(i16::try_from(idx).unwrap_or(0))
        .bind(&q.src_id)
        .bind(quote.document_id)
        .bind(q.page_no)
        .bind(bbox)
        .bind(&q.origin)
        .bind(&quote.text)
        .bind(quote.clipped)
        .execute(&mut *conn)
        .await?;
        if inserted.rows_affected() == 0 {
            return Err(Error::NotFound("Referenced quote source is not available.".into()));
        }
    }
    Ok(())
}

/// Drop the linked visit and relative handles the caller could not read on their own: a sensitive
/// visit without `read:sensitive`, and a relative the family list hides (`family::relative_visible`).
async fn redact_linked_handles(conn: &mut PgConnection, perm: &Permission, rows: &mut [NoteRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    // Audit only emergency scopes used by attachments that passed the visibility check.
    if perm.emergency.is_some() {
        let sources: Vec<_> = rows.iter().filter_map(|row| row.attach_to.as_deref()).collect();
        if !sources.is_empty() {
            let facts: Vec<(String, bool)> = sqlx::query_as(
                "select distinct category, cardinality(sensitivity) > 0 from observation \
                 where profile_id = $1 and src_id = any($2)",
            )
            .bind(perm.profile.id)
            .bind(sources)
            .fetch_all(&mut *conn)
            .await?;
            for (category, sensitive) in facts {
                perm.record_read(&[Domain::of_observation(&category).scope()]);
                if sensitive {
                    perm.record_read(&["read:sensitive"]);
                }
            }
        }
    }
    if !perm.has("read:records") {
        for row in rows {
            row.visit_id = None;
            row.relative_ids.clear();
        }
        return Ok(());
    }
    let sensitive = perm.may_read_sensitive("read:records");
    let visit_ids: Vec<Uuid> = rows.iter().filter_map(|r| r.visit_id).collect();
    let hidden_visits: HashSet<Uuid> = if sensitive || visit_ids.is_empty() {
        HashSet::new()
    } else {
        sqlx::query_scalar("select id from encounter where id = any($1) and cardinality(sensitivity) > 0")
            .bind(&visit_ids)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect()
    };
    let rel_ids: Vec<Uuid> = rows.iter().flat_map(|r| r.relative_ids.iter().copied()).collect();
    let hidden_rels: HashSet<Uuid> = if rel_ids.is_empty() {
        HashSet::new()
    } else {
        let rels: Vec<(Uuid, bool, bool)> = sqlx::query_as(
            "select m.id, m.ancestor_id is not null, access.sensitive from family_member m \
             join family_member_access access on access.id = m.id where m.id = any($1)",
        )
        .bind(&rel_ids)
        .fetch_all(&mut *conn)
        .await?;
        rels.into_iter()
            .filter(|(_, shared, sensitive)| !crate::family::relative_visible(perm, *shared, *sensitive))
            .map(|(id, _, _)| id)
            .collect()
    };
    for r in rows {
        if r.visit_id.is_some_and(|id| hidden_visits.contains(&id)) {
            r.visit_id = None;
        }
        if !r.relative_ids.is_empty() {
            r.relative_ids.retain(|id| !hidden_rels.contains(id));
        }
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct QuoteAccess {
    note_id: Uuid,
    quote_id: Uuid,
    scope: Option<String>,
    sensitive: bool,
}

/// Check quote visibility for active documents on this profile, independent of confirmation freshness.
async fn quote_access(conn: &mut PgConnection, perm: &Permission, note_ids: &[Uuid]) -> Result<Vec<QuoteAccess>> {
    if note_ids.is_empty() {
        return Ok(Vec::new());
    }
    let audience = Audience::peek(perm);
    let visible = visible_version_sql("note", &audience);
    let (kinds, sensitive_kinds) = visible_note_kinds(&audience);
    let scope = crate::documents::scope_sql();
    let sensitive = crate::documents::sensitive_document_sql("d.id");
    let sql = format!(
        "select q.note_id, q.id as quote_id, case when s.id is not null then {scope} end as scope, \
                {sensitive} as sensitive from note_quote q \
         join document d on d.id = q.document_id and d.profile_id = $2 and d.status = 'active' \
         left join src s on s.id = q.src_id and s.document_id = d.id and s.profile_id = $2 \
         where q.note_id = any($1) and exists ( \
             select 1 from note where note.id = q.note_id and note.profile_id = $2 and {visible})"
    );
    let mut quotes: Vec<QuoteAccess> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(note_ids)
        .bind(perm.profile.id)
        .bind(kinds)
        .bind(sensitive_kinds)
        .fetch_all(&mut *conn)
        .await?;
    let can_read_text = perm.has("read:documents_text");
    let genome_allowed = can_read_text
        && perm.has("read:genome")
        && quotes.iter().any(|quote| quote.scope.as_deref() == Some("read:genome"))
        && crate::documents::may_read_genome_document(conn, perm).await?;
    for quote in &mut quotes {
        let readable = quote.scope.as_deref().is_some_and(|scope| {
            can_read_text
                && perm.has(scope)
                && (!quote.sensitive || perm.may_read_sensitive(scope))
                && (scope != "read:genome" || genome_allowed)
        });
        if !readable {
            quote.scope = None;
        }
    }
    Ok(quotes)
}

/// Resolve quote handles only when the cited source and its document are still active and visible.
async fn visible_quote_ids(
    conn: &mut PgConnection,
    perm: &Permission,
    note_ids: &[Uuid],
    allow_genome_quotes: bool,
) -> Result<Vec<(Uuid, Uuid)>> {
    if !perm.has("read:documents_text") {
        return Ok(Vec::new());
    }
    let mut visible = Vec::new();
    for quote in quote_access(conn, perm, note_ids).await? {
        let Some(scope) = quote.scope.as_deref() else { continue };
        if scope == "read:genome" && !allow_genome_quotes {
            continue;
        }
        if quote.sensitive {
            perm.record_read(&[scope, "read:sensitive", "read:documents_text"]);
        } else {
            perm.record_read(&[scope, "read:documents_text"]);
        }
        visible.push((quote.note_id, quote.quote_id));
    }
    Ok(visible)
}

/// Apply the same profile and sensitivity gates as a direct read of a predecessor.
pub(crate) async fn redact_supersedes<'a>(
    conn: &mut PgConnection,
    perm: &Permission,
    table: &'static str,
    links: impl Iterator<Item = &'a mut Option<Uuid>>,
) -> Result<()> {
    let links: Vec<_> = links.filter(|link| link.is_some()).collect();
    if links.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = links.iter().filter_map(|link| **link).collect();
    let audience = Audience::peek(perm);
    let visible_clause = visible_version_sql(table, &audience);
    let sql = format!("select id from {table} where profile_id = $1 and id = any($2) and ({visible_clause})");
    let query = sqlx::query_scalar(AssertSqlSafe(sql)).bind(perm.profile.id).bind(ids);
    let query = if table == "note" {
        let (kinds, sensitive_kinds) = visible_note_kinds(&audience);
        query.bind(kinds).bind(sensitive_kinds)
    } else {
        query.bind(perm.may_read_sensitive("read:records"))
    };
    let visible: HashSet<Uuid> = query.fetch_all(&mut *conn).await?.into_iter().collect();
    for link in links {
        *link = link.filter(|id| visible.contains(id));
    }
    Ok(())
}

/// Omit a superseded record's correction reason when the caller cannot open its successor.
pub(crate) async fn redact_hidden_successor_reasons<'a>(
    conn: &mut PgConnection,
    perm: &Permission,
    table: &'static str,
    rows: impl Iterator<Item = (Uuid, &'a str, &'a mut Option<String>)>,
) -> Result<()> {
    let mut candidates: Vec<(Uuid, &mut Option<String>)> = rows
        .filter_map(|(id, status, reason)| (status == "superseded" && reason.is_some()).then_some((id, reason)))
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = candidates.iter().map(|(id, _)| *id).collect();
    let audience = Audience::peek(perm);
    let visible_clause = visible_version_sql(table, &audience);
    let sql = format!(
        "select supersedes from {table} where supersedes = any($1) and (profile_id <> $2 or not ({visible_clause}))"
    );
    let query = sqlx::query_scalar(AssertSqlSafe(sql)).bind(ids).bind(perm.profile.id);
    let query = if table == "note" {
        let (kinds, sensitive_kinds) = visible_note_kinds(&audience);
        query.bind(kinds).bind(sensitive_kinds)
    } else {
        query.bind(perm.may_read_sensitive("read:records"))
    };
    let hidden_parents: HashSet<Uuid> = query.fetch_all(&mut *conn).await?.into_iter().collect();
    for (id, reason) in &mut candidates {
        if hidden_parents.contains(id) {
            **reason = None;
        }
    }
    Ok(())
}

fn visible_note_kinds(audience: &Audience) -> (Vec<&'static str>, Vec<&'static str>) {
    let kinds = NOTE_KINDS.into_iter().chain(LEGACY_NOTE_KINDS);
    (
        kinds.clone().filter(|kind| audience.has(note_domain(kind))).collect(),
        kinds
            .filter(|kind| audience.sees(Fact::new(note_domain(kind), true)))
            .collect(),
    )
}

fn visible_version_sql(table: &str, audience: &Audience) -> String {
    if table == "note" {
        let attachment = visible_attachment_sql(audience, "note");
        format!("kind = any($3) and (kind = any($4) or cardinality(sensitivity) = 0) and {attachment}")
    } else {
        "$3::bool or cardinality(sensitivity) = 0".into()
    }
}

pub(crate) fn list_notes_sql(lifecycle: LifecycleFilter, audience: &Audience) -> String {
    let lifecycle_clause = match lifecycle {
        LifecycleFilter::Current => "status = 'current'",
        LifecycleFilter::History => "status in ('superseded', 'retracted')",
        LifecycleFilter::All => "status in ('current', 'superseded', 'retracted')",
    };
    let visible_clause = visible_version_sql("note", audience);
    format!(
        "select {NOTE_COLS} from note \
         where profile_id = $1 \
           and ({visible_clause}) \
           and ($2::text is null or kind = $2) \
           and ($5::uuid is null or visit_id = $5) \
           and {lifecycle_clause} \
           and ($6::date is null or (coalesce(effective_at, recorded_at) at time zone 'UTC')::date >= $6) \
           and ($7::date is null or (coalesce(effective_at, recorded_at) at time zone 'UTC')::date <= $7) \
         order by coalesce(effective_at, recorded_at) desc, id desc"
    )
}

/// List notes visible to `perm`, applying sensitivity gating before filtering.
pub async fn list_notes(conn: &mut PgConnection, perm: &Permission, filter: &NoteListFilter) -> Result<Vec<NoteRow>> {
    require_note_read(perm)?;
    if let Some(kind) = filter.kind.as_deref() {
        check_no_nul("kind", kind)?;
    }
    if filter.visit_id.is_some() && !perm.has("read:records") {
        return Ok(Vec::new());
    }
    let sensitive_records = perm.may_read_sensitive("read:records");
    if let Some(vid) = filter.visit_id
        && !sensitive_records
    {
        let visit_visible: bool = sqlx::query_scalar(
            "select exists( \
               select 1 from encounter \
               where id = $1 and profile_id = $2 and cardinality(sensitivity) = 0 \
             )",
        )
        .bind(vid)
        .bind(perm.profile.id)
        .fetch_one(&mut *conn)
        .await?;
        if !visit_visible {
            return Ok(Vec::new());
        }
    }
    let audience = Audience::peek(perm);
    let sql = list_notes_sql(filter.lifecycle, &audience);
    let (kinds, sensitive_kinds) = visible_note_kinds(&audience);
    let mut rows: Vec<NoteRow> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(perm.profile.id)
        .bind(filter.kind.as_deref())
        .bind(kinds)
        .bind(sensitive_kinds)
        .bind(filter.visit_id)
        .bind(filter.from)
        .bind(filter.to)
        .fetch_all(&mut *conn)
        .await?;

    redact_linked_handles(&mut *conn, perm, &mut rows).await?;
    for row in &rows {
        record_note_read(perm, row);
    }
    redact_supersedes(&mut *conn, perm, "note", rows.iter_mut().map(|row| &mut row.supersedes)).await?;
    redact_hidden_successor_reasons(
        &mut *conn,
        perm,
        "note",
        rows.iter_mut()
            .map(|row| (row.id, row.status.as_str(), &mut row.status_reason)),
    )
    .await?;
    Ok(rows)
}

/// Count visible quotes per note ID for list metadata.
pub async fn quote_counts(
    conn: &mut PgConnection,
    perm: &Permission,
    note_ids: &[Uuid],
    allow_genome_quotes: bool,
) -> Result<HashMap<Uuid, i64>> {
    let mut counts = HashMap::new();
    for (note_id, _) in visible_quote_ids(conn, perm, note_ids, allow_genome_quotes).await? {
        *counts.entry(note_id).or_insert(0) += 1;
    }
    Ok(counts)
}

fn record_note_read(perm: &Permission, row: &NoteRow) {
    if row.visit_id.is_some() || !row.relative_ids.is_empty() {
        perm.record_read(&["read:records"]);
    }
    let scope = read_scope(&row.kind);
    if row.is_sensitive() {
        perm.record_read(&[scope, "read:sensitive"]);
    } else {
        perm.record_read(&[scope]);
    }
}

/// Read one note and its read-time-gated quotes. Returns `None` if hidden or missing.
pub async fn get_note(
    conn: &mut PgConnection,
    perm: &Permission,
    note_id: Uuid,
    allow_genome_quotes: bool,
) -> Result<Option<NoteDetail>> {
    require_note_read(perm)?;
    let sql = format!("select {NOTE_COLS} from note where id = $1 and profile_id = $2");
    let Some(mut row) = sqlx::query_as::<_, NoteRow>(AssertSqlSafe(sql.as_str()))
        .bind(note_id)
        .bind(perm.profile.id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    if !readable_note(conn, perm, &row).await? {
        return Ok(None);
    }
    redact_linked_handles(&mut *conn, perm, std::slice::from_mut(&mut row)).await?;
    record_note_read(perm, &row);
    redact_supersedes(&mut *conn, perm, "note", std::iter::once(&mut row.supersedes)).await?;
    redact_hidden_successor_reasons(
        &mut *conn,
        perm,
        "note",
        std::iter::once((row.id, row.status.as_str(), &mut row.status_reason)),
    )
    .await?;

    let quote_ids: Vec<Uuid> = visible_quote_ids(&mut *conn, perm, &[note_id], allow_genome_quotes)
        .await?
        .into_iter()
        .map(|(_, quote_id)| quote_id)
        .collect();
    let mut quotes: Vec<NoteQuote> = sqlx::query_as(
        "select id, note_id, position, src_id, document_id, page_no, bbox, origin, quoted_text, clipped, created_at \
         from note_quote where id = any($1) order by position",
    )
    .bind(&quote_ids)
    .fetch_all(&mut *conn)
    .await?;
    for (idx, q) in quotes.iter_mut().enumerate() {
        q.position = i16::try_from(idx).unwrap_or(i16::MAX);
    }

    Ok(Some(NoteDetail { note: row, quotes }))
}

/// Walk the version chain (`supersedes`) of a note, omitting sensitive versions if unauthorized.
pub async fn note_history(conn: &mut PgConnection, perm: &Permission, note_id: Uuid) -> Result<Vec<NoteRow>> {
    require_note_read(perm)?;
    let mut chain = Vec::new();
    let mut current_id = Some(note_id);
    let mut seen = HashSet::new();
    let sql = format!("select {NOTE_COLS} from note where id = $1 and profile_id = $2");
    while let Some(id) = current_id {
        if !seen.insert(id) {
            break;
        }
        let Some(row) = sqlx::query_as::<_, NoteRow>(AssertSqlSafe(sql.as_str()))
            .bind(id)
            .bind(perm.profile.id)
            .fetch_optional(&mut *conn)
            .await?
        else {
            break;
        };
        let visible = readable_note(conn, perm, &row).await?;
        if id == note_id && !visible {
            break;
        }
        current_id = row.supersedes;
        if visible {
            chain.push(row);
        }
    }
    redact_linked_handles(&mut *conn, perm, &mut chain).await?;
    for row in &chain {
        record_note_read(perm, row);
    }
    redact_supersedes(
        &mut *conn,
        perm,
        "note",
        chain.iter_mut().map(|row| &mut row.supersedes),
    )
    .await?;
    redact_hidden_successor_reasons(
        &mut *conn,
        perm,
        "note",
        chain
            .iter_mut()
            .map(|row| (row.id, row.status.as_str(), &mut row.status_reason)),
    )
    .await?;
    Ok(chain)
}

/// A replacement must not drop active excerpts outside the caller's ordinary grant.
async fn check_predecessor_quotes(
    conn: &mut PgConnection,
    perm: &Permission,
    note_id: Uuid,
    allow_genome_quotes: bool,
) -> Result<()> {
    let quotes = quote_access(conn, &perm.own_only(), &[note_id]).await?;
    if quotes.iter().any(|quote| quote.scope.is_none()) {
        return Err(Error::access_denied(
            "insufficient_scope",
            "You need access to the excerpts before replacing this note.",
        ));
    }
    if !allow_genome_quotes && quotes.iter().any(|quote| quote.scope.as_deref() == Some("read:genome")) {
        return Err(Error::access_denied(
            "step_up_required",
            "Confirm it is you before replacing a note that quotes a genome document.",
        ));
    }
    Ok(())
}

/// Where a new note or a new version attaches. A version keeps its predecessor's attachment when it
/// names none, and a measurement comment never becomes a standalone journal. Any other target must
/// be a measurement the writer can see; the `status` anchor is allowed only off a measurement. A
/// missing source and a hidden measurement both get the same refusal before anything is written, so
/// the answer does not reveal a hidden measurement.
async fn revision_attachment(
    conn: &mut PgConnection,
    perm: &Permission,
    old: Option<&NoteRow>,
    requested: Option<String>,
) -> Result<Option<String>> {
    let kept = old.and_then(|old| old.attach_to.as_ref());
    let measured = match kept {
        Some(src) => {
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from observation where profile_id = $1 and src_id = $2)",
            )
            .bind(perm.profile.id)
            .bind(src)
            .fetch_one(&mut *conn)
            .await?
        }
        None => false,
    };
    let target = match requested {
        None if measured => return Ok(kept.cloned()),
        None => return Ok(None),
        Some(target) if Some(&target) == kept || (target == "status" && !measured) => return Ok(Some(target)),
        Some(target) => target,
    };
    let visible = visible_attachment_sql(&Audience::peek(perm), "t");
    let sql = format!(
        "select exists(select 1 from observation o where o.profile_id = t.profile_id \
         and o.src_id = t.attach_to) and {visible} \
         from (select $1::uuid as profile_id, $2::text as attach_to) t"
    );
    let seen: bool = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .bind(&target)
        .fetch_one(&mut *conn)
        .await?;
    if !seen {
        return Err(Error::NotFound("Unknown source in attach_to.".into()));
    }
    Ok(Some(target))
}

/// Add a new note. For `current_state`, atomically supersedes the existing current version
/// (verifying `expected_supersedes` when supplied).
pub async fn add_note(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    perm: &Permission,
    input: &NoteIn,
    src: &SrcRef,
    expected_supersedes: Option<Uuid>,
    allow_genome_quotes: bool,
) -> Result<NoteDetail> {
    if input.profile_id != perm.profile.id {
        return Err(Error::Invalid("note profile_id does not match target profile.".into()));
    }
    if expected_supersedes.is_some() && input.kind != "current_state" {
        return Err(Error::Invalid(
            "supersedes on add is only allowed for current_state notes.".into(),
        ));
    }
    let (title, sensitivity, relative_ids) = validate_note_input(input, false)?;
    if !sensitivity.is_empty() {
        require_sensitive_write(perm, &input.kind)?;
    }
    validate_links(&mut *conn, perm, input.visit_id, &relative_ids).await?;
    lock_quote_profile(&mut *conn, perm.profile.id, &input.quotes).await?;
    let resolved_quotes = resolve_quote_documents(&mut *conn, blobs, perm, &input.quotes, allow_genome_quotes).await?;

    let mut supersedes: Option<Uuid> = None;
    let mut attach_to = input.attach_to.clone();
    if input.kind == "current_state" {
        let sql = format!(
            "select {NOTE_COLS} from note \
             where profile_id = $1 and kind = 'current_state' and status = 'current' for update"
        );
        let existing: Option<NoteRow> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(perm.profile.id)
            .fetch_optional(&mut *conn)
            .await?;
        let own = perm.own_only();
        let may_replace_sensitive = own.may_read_sensitive("read:records");
        match (existing, expected_supersedes) {
            (Some(old), expected)
                if expected.is_none_or(|id| id == old.id) && readable_note(conn, &own, &old).await? =>
            {
                check_predecessor_quotes(&mut *conn, perm, old.id, allow_genome_quotes).await?;
                attach_to = revision_attachment(conn, &own, Some(&old), attach_to).await?;
                supersedes = Some(old.id);
            }
            // Creating a first version and replacing a hidden head must answer alike.
            (None, None) if may_replace_sensitive => {}
            _ => return Err(Error::Lifecycle("The current-state note has changed.".into())),
        }
    }
    if supersedes.is_none() {
        attach_to = revision_attachment(conn, &perm.own_only(), None, attach_to).await?;
    }

    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    if let Some(old_id) = supersedes {
        lifecycle::mark_superseded(&mut *conn, "note", old_id, Some("superseded")).await?;
    }
    let effective_at = input.effective_at.map(|d| d.with_timezone(&Utc));
    let id: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, title, author_kind, author_id, lang, attach_to, body, \
         visit_id, relative_ids, effective_at, src_id, supersedes, sensitivity) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
         returning id",
    )
    .bind(perm.profile.id)
    .bind(&input.kind)
    .bind(title)
    .bind(&input.author_kind)
    .bind(input.author_id)
    .bind(&input.lang)
    .bind(attach_to)
    .bind(&input.body)
    .bind(input.visit_id)
    .bind(&relative_ids)
    .bind(effective_at)
    .bind(&src_id)
    .bind(supersedes)
    .bind(&sensitivity)
    .fetch_one(&mut *conn)
    .await
    .map_err(|err| {
        if is_unique_violation(&err, "note_one_current_state") {
            Error::Lifecycle("The current-state note has changed.".into())
        } else {
            Error::Db(err)
        }
    })?;

    insert_quotes(&mut *conn, id, &input.quotes, &resolved_quotes).await?;

    get_note(&mut *conn, perm, id, allow_genome_quotes)
        .await?
        .ok_or_else(|| Error::NotFound("Inserted note could not be read back.".into()))
}

/// Correct a current note by superseding it with a new immutable version.
///
pub struct NoteCorrection<'a> {
    pub input: &'a NoteIn,
    /// If absent, keep the prior sensitivity labels.
    pub sensitivity_override: Option<&'a [String]>,
    pub reason: &'a str,
}

pub async fn correct_note(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    perm: &Permission,
    note_id: Uuid,
    correction: NoteCorrection<'_>,
    src: &SrcRef,
    allow_genome_quotes: bool,
) -> Result<NoteDetail> {
    let NoteCorrection {
        input,
        sensitivity_override,
        reason,
    } = correction;
    let reason = validate_reason(reason)?;
    lock_quote_profile(&mut *conn, perm.profile.id, &input.quotes).await?;
    let sql = format!("select {NOTE_COLS} from note where id = $1 for update");
    let Some(old) = sqlx::query_as::<_, NoteRow>(AssertSqlSafe(sql.as_str()))
        .bind(note_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Err(Error::NotFound("No such note.".into()));
    };
    if !readable_note(conn, &perm.own_only(), &old).await? {
        return Err(Error::NotFound("No such note.".into()));
    }
    if old.status != "current" {
        return Err(Error::Lifecycle(format!(
            "note {note_id} is {}; only current notes can be corrected.",
            old.status
        )));
    }
    if old.kind != input.kind {
        return Err(Error::Invalid("note kind cannot change on correction.".into()));
    }
    check_predecessor_quotes(&mut *conn, perm, note_id, allow_genome_quotes).await?;

    let mut effective_input = input.clone();
    effective_input.profile_id = perm.profile.id;
    effective_input.sensitivity = match sensitivity_override {
        Some(labels) => labels.to_vec(),
        None => old.sensitivity.clone(),
    };
    let allow_legacy = LEGACY_NOTE_KINDS.contains(&old.kind.as_str());
    let (title, sensitivity, relative_ids) = validate_note_input(&effective_input, allow_legacy)?;
    effective_input.attach_to =
        revision_attachment(conn, &perm.own_only(), Some(&old), effective_input.attach_to).await?;

    if !sensitivity.is_empty() {
        require_sensitive_write(perm, &input.kind)?;
    }

    validate_links(&mut *conn, perm, effective_input.visit_id, &relative_ids).await?;
    let resolved_quotes =
        resolve_quote_documents(&mut *conn, blobs, perm, &effective_input.quotes, allow_genome_quotes).await?;

    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    lifecycle::mark_superseded(&mut *conn, "note", note_id, Some(&reason)).await?;
    let effective_at = effective_input
        .effective_at
        .map(|d| d.with_timezone(&Utc))
        .or(old.effective_at);

    let new_id: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, title, author_kind, author_id, lang, attach_to, body, \
         visit_id, relative_ids, effective_at, src_id, supersedes, sensitivity) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
         returning id",
    )
    .bind(perm.profile.id)
    .bind(&effective_input.kind)
    .bind(title)
    .bind(&effective_input.author_kind)
    .bind(effective_input.author_id)
    .bind(effective_input.lang.as_deref().or(old.lang.as_deref()))
    .bind(effective_input.attach_to.as_deref().or(old.attach_to.as_deref()))
    .bind(&effective_input.body)
    .bind(effective_input.visit_id)
    .bind(&relative_ids)
    .bind(effective_at)
    .bind(&src_id)
    .bind(note_id)
    .bind(&sensitivity)
    .fetch_one(&mut *conn)
    .await?;

    insert_quotes(&mut *conn, new_id, &effective_input.quotes, &resolved_quotes).await?;

    get_note(&mut *conn, perm, new_id, allow_genome_quotes)
        .await?
        .ok_or_else(|| Error::NotFound("Corrected note could not be read back.".into()))
}

/// Retract a current note with a required reason; preserves full history.
pub async fn retract_note(conn: &mut PgConnection, perm: &Permission, note_id: Uuid, reason: &str) -> Result<()> {
    let reason = validate_reason(reason)?;
    let sql = format!("select {NOTE_COLS} from note where id = $1 for update");
    let Some(old) = sqlx::query_as::<_, NoteRow>(AssertSqlSafe(sql.as_str()))
        .bind(note_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Err(Error::NotFound("No such note.".into()));
    };
    if !readable_note(conn, &perm.own_only(), &old).await? {
        return Err(Error::NotFound("No such note.".into()));
    }
    if old.status != "current" {
        return Err(Error::Lifecycle(format!(
            "note {note_id} is {}; only current notes can be retracted.",
            old.status
        )));
    }
    lifecycle::retract(&mut *conn, "note", note_id, &reason).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn quote_edges_accept_either_quote_style() {
        for page in ["„Hb“", "‚Hb‘", "»Hb«", "«Hb»", "“Hb”", "‹Hb›…"] {
            assert!(super::quote_word_matches(page, "Hb", true), "{page}");
        }
        assert!(!super::quote_word_matches("„Hbx“", "Hb", true));
        assert!(!super::quote_word_matches("„Hb“", "Hb", false));
    }

    use super::*;

    #[test]
    fn list_notes_sql_filters_lifecycle_and_utc_date_in_sql() {
        let audience = Audience::of_scopes(&crate::access::all_scopes());
        let current = list_notes_sql(LifecycleFilter::Current, &audience);
        assert!(current.contains("status = 'current'"), "{current}");
        assert!(
            current.contains("(coalesce(effective_at, recorded_at) at time zone 'UTC')::date >= $6"),
            "{current}"
        );
        assert!(
            current.contains("(coalesce(effective_at, recorded_at) at time zone 'UTC')::date <= $7"),
            "{current}"
        );

        let history = list_notes_sql(LifecycleFilter::History, &audience);
        assert!(history.contains("status in ('superseded', 'retracted')"), "{history}");

        let all = list_notes_sql(LifecycleFilter::All, &audience);
        assert!(
            all.contains("status in ('current', 'superseded', 'retracted')"),
            "{all}"
        );
    }

    #[test]
    fn resolve_quote_excerpt_computes_clipped_and_rejects_partial_words() {
        let page = ["Synthetic", "reading:", "142", "mg/dL"];

        let (text, clipped) = resolve_quote_excerpt(&page, "reading 142", "no match").expect("partial excerpt matches");
        assert_eq!(text, "reading: 142");
        assert!(clipped);

        let (text, clipped) = resolve_quote_excerpt(&page, "Synthetic reading: 142 mg/dL", "no match")
            .expect("full page excerpt matches");
        assert_eq!(text, "Synthetic reading: 142 mg/dL");
        assert!(!clipped);

        assert!(resolve_quote_excerpt(&page, "42", "no match").is_err());
        assert!(resolve_quote_excerpt(&page, "   ", "no match").is_err());
    }
}
