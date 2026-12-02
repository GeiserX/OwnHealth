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
use crate::error::{Error, Result, is_unique_violation};
use crate::lifecycle;
use crate::observations::SENSITIVITY;
use crate::provenance::{SrcRef, ensure_src};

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

    pub fn matches_status(self, status: &str) -> bool {
        match self {
            Self::Current => status == "current",
            Self::History => matches!(status, "superseded" | "retracted"),
            Self::All => matches!(status, "current" | "superseded" | "retracted"),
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
        let n = q.quoted_text.chars().count();
        if n > MAX_QUOTE_CHARS {
            return Err(Error::Invalid(format!(
                "each quote must be at most {MAX_QUOTE_CHARS} characters."
            )));
        }
        total_quote_chars += n;
        if q.page_no < 1 {
            return Err(Error::Invalid("quote page_no must be >= 1.".into()));
        }
        if !QUOTE_ORIGINS.contains(&q.origin.as_str()) {
            return Err(Error::Invalid(format!("unsupported quote origin: {}", q.origin)));
        }
        if let Some(b) = q.bbox
            && b.iter().any(|v| !v.is_finite())
        {
            return Err(Error::Invalid("quote bbox coordinates must be finite.".into()));
        }
    }
    if total_quote_chars > MAX_TOTAL_QUOTE_CHARS {
        return Err(Error::Invalid(format!(
            "total quote text must be at most {MAX_TOTAL_QUOTE_CHARS} characters."
        )));
    }

    let mut seen_rel = HashSet::new();
    let mut relative_ids = Vec::with_capacity(input.relative_ids.len());
    for id in &input.relative_ids {
        if seen_rel.insert(*id) {
            relative_ids.push(*id);
        }
    }

    Ok((title, sensitivity, relative_ids))
}

fn require_records_read(perm: &Permission) -> Result<()> {
    if !perm.has("read:records") {
        return Err(Error::access_denied(
            "insufficient_scope",
            "read:records scope is required.",
        ));
    }
    Ok(())
}

fn require_sensitive_write(perm: &Permission) -> Result<()> {
    if !perm.own_only().may_read_sensitive("read:records") {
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
    let sensitive = perm.own_only().may_read_sensitive("read:records");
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
        let rows: Vec<(Uuid, Vec<String>)> = sqlx::query_as(
            "select id, sensitivity from family_member where profile_id = $1 and status = 'current' and id = any($2)",
        )
        .bind(perm.profile.id)
        .bind(relative_ids)
        .fetch_all(&mut *conn)
        .await?;
        let visible: HashSet<Uuid> = rows
            .into_iter()
            .filter(|(_, sens)| sens.is_empty() || sensitive)
            .map(|(id, _)| id)
            .collect();
        if relative_ids.iter().any(|id| !visible.contains(id)) {
            return Err(Error::NotFound(
                "One or more referenced relatives are not available.".into(),
            ));
        }
    }
    Ok(())
}

fn fold_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn resolve_quote_documents(
    conn: &mut PgConnection,
    perm: &Permission,
    quotes: &[NoteQuoteIn],
) -> Result<Vec<Uuid>> {
    let own = perm.own_only();
    let mut doc_ids = Vec::with_capacity(quotes.len());
    for q in quotes {
        let unknown = || Error::NotFound("Referenced quote source is not available.".into());
        let (doc_id, pages): (Uuid, Option<i32>) = sqlx::query_as(
            "select d.id, d.pages from src s join document d on d.id = s.document_id \
             where s.id = $1 and s.profile_id = $2 and d.profile_id = $2 and d.status = 'active'",
        )
        .bind(&q.src_id)
        .bind(own.profile.id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(unknown)?;
        if !crate::documents::file_opens(&mut *conn, &own, doc_id).await? {
            return Err(unknown());
        }
        if let Some(page_count) = pages
            && q.page_no > page_count
        {
            return Err(Error::Invalid(format!(
                "quote page_no {} exceeds document page count ({page_count}).",
                q.page_no
            )));
        }
        let page: Option<(bool, String, Option<String>)> = sqlx::query_as(
            "select text_layer_ok, word_layer, text_content from document_page \
             where document_id = $1 and page_no = $2",
        )
        .bind(doc_id)
        .bind(q.page_no)
        .fetch_optional(&mut *conn)
        .await?;
        match page {
            Some((text_layer_ok, word_layer, text_content)) => {
                let has_layer =
                    word_layer != "none" && (text_layer_ok || matches!(word_layer.as_str(), "ocr" | "paperless_ocr"));
                if has_layer
                    && let Some(stored) = text_content
                    && !fold_whitespace(&stored).contains(&fold_whitespace(&q.quoted_text))
                {
                    return Err(Error::Invalid(
                        "quote quoted_text does not appear in the cited page text.".into(),
                    ));
                }
            }
            None => {
                if pages.is_none() {
                    return Err(Error::Invalid(format!(
                        "quote page_no {} cannot be verified without document page metadata.",
                        q.page_no
                    )));
                }
                let has_pages: bool =
                    sqlx::query_scalar("select exists(select 1 from document_page where document_id = $1)")
                        .bind(doc_id)
                        .fetch_one(&mut *conn)
                        .await?;
                if has_pages {
                    return Err(Error::Invalid(format!(
                        "quote page_no {} does not exist in the cited document.",
                        q.page_no
                    )));
                }
            }
        }
        doc_ids.push(doc_id);
    }
    Ok(doc_ids)
}

async fn insert_quotes(conn: &mut PgConnection, note_id: Uuid, quotes: &[NoteQuoteIn], doc_ids: &[Uuid]) -> Result<()> {
    for (idx, (q, doc_id)) in quotes.iter().zip(doc_ids.iter()).enumerate() {
        let bbox: Option<Vec<f32>> = q.bbox.map(|b| b.to_vec());
        sqlx::query(
            "insert into note_quote (note_id, position, src_id, document_id, page_no, bbox, origin, quoted_text, clipped) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(note_id)
        .bind(i16::try_from(idx).unwrap_or(0))
        .bind(&q.src_id)
        .bind(doc_id)
        .bind(q.page_no)
        .bind(bbox)
        .bind(&q.origin)
        .bind(&q.quoted_text)
        .bind(q.clipped)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Filter out sensitive linked visit/relative handles when the caller lacks `read:sensitive`.
async fn redact_linked_handles(conn: &mut PgConnection, perm: &Permission, rows: &mut [NoteRow]) -> Result<()> {
    if perm.may_read_sensitive("read:records") || rows.is_empty() {
        return Ok(());
    }
    let visit_ids: Vec<Uuid> = rows.iter().filter_map(|r| r.visit_id).collect();
    let hidden_visits: HashSet<Uuid> = if visit_ids.is_empty() {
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
        sqlx::query_scalar("select id from family_member where id = any($1) and cardinality(sensitivity) > 0")
            .bind(&rel_ids)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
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

/// Resolve quote handles only when the cited source and its document are still active and visible.
async fn visible_quote_ids(conn: &mut PgConnection, perm: &Permission, note_ids: &[Uuid]) -> Result<Vec<(Uuid, Uuid)>> {
    if note_ids.is_empty() {
        return Ok(Vec::new());
    }
    let cgm = crate::documents::CGM_SQL;
    let sensitive = crate::documents::sensitive_document_sql("d.id");
    let sql = format!(
        "select q.note_id, q.id, d.doc_type, {cgm}, {sensitive} from note_quote q \
         join document d on d.id = q.document_id \
         join src s on s.id = q.src_id and s.document_id = d.id \
         where q.note_id = any($1) and d.profile_id = $2 and s.profile_id = $2 and d.status = 'active'"
    );
    let rows: Vec<(Uuid, Uuid, Option<String>, bool, bool)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(note_ids)
        .bind(perm.profile.id)
        .fetch_all(&mut *conn)
        .await?;
    let mut visible = Vec::new();
    for (note_id, quote_id, doc_type, cgm, sensitive) in rows {
        let scope = crate::documents::scope_for(doc_type.as_deref(), cgm);
        if !perm.has(scope) || (sensitive && !perm.may_read_sensitive(scope)) {
            continue;
        }
        if sensitive {
            perm.record_read(&[scope, "read:sensitive"]);
        } else {
            perm.record_read(&[scope]);
        }
        visible.push((note_id, quote_id));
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
    let sql = format!(
        "select id from {table} where profile_id = $1 and id = any($2) \
         and ($3 or cardinality(sensitivity) = 0)"
    );
    let visible: HashSet<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .bind(ids)
        .bind(perm.may_read_sensitive("read:records"))
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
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
    let sensitive = perm.may_read_sensitive("read:records");
    let sql = format!(
        "select supersedes from {table} where supersedes = any($1) \
         and (profile_id <> $2 or (not $3 and cardinality(sensitivity) > 0))"
    );
    let hidden_parents: HashSet<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ids)
        .bind(perm.profile.id)
        .bind(sensitive)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
    for (id, reason) in &mut candidates {
        if hidden_parents.contains(id) {
            **reason = None;
        }
    }
    Ok(())
}

pub(crate) fn list_notes_sql(lifecycle: LifecycleFilter) -> String {
    let lifecycle_clause = match lifecycle {
        LifecycleFilter::Current => "status = 'current'",
        LifecycleFilter::History => "status in ('superseded', 'retracted')",
        LifecycleFilter::All => "status in ('current', 'superseded', 'retracted')",
    };
    format!(
        "select {NOTE_COLS} from note \
         where profile_id = $1 \
           and ($2::bool or cardinality(sensitivity) = 0) \
           and ($3::text is null or kind = $3) \
           and ($4::uuid is null or visit_id = $4) \
           and {lifecycle_clause} \
           and ($5::date is null or (coalesce(effective_at, recorded_at) at time zone 'UTC')::date >= $5) \
           and ($6::date is null or (coalesce(effective_at, recorded_at) at time zone 'UTC')::date <= $6) \
         order by coalesce(effective_at, recorded_at) desc, id desc"
    )
}

/// List notes visible to `perm`, applying sensitivity gating before filtering.
pub async fn list_notes(conn: &mut PgConnection, perm: &Permission, filter: &NoteListFilter) -> Result<Vec<NoteRow>> {
    require_records_read(perm)?;
    if let Some(kind) = filter.kind.as_deref() {
        check_no_nul("kind", kind)?;
    }
    let include_sensitive = perm.may_read_sensitive("read:records");
    if include_sensitive {
        perm.record_read(&["read:records", "read:sensitive"]);
    }
    if let Some(vid) = filter.visit_id
        && !include_sensitive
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
    let sql = list_notes_sql(filter.lifecycle);
    let mut rows: Vec<NoteRow> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(perm.profile.id)
        .bind(include_sensitive)
        .bind(filter.kind.as_deref())
        .bind(filter.visit_id)
        .bind(filter.from)
        .bind(filter.to)
        .fetch_all(&mut *conn)
        .await?;

    redact_linked_handles(&mut *conn, perm, &mut rows).await?;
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
pub async fn quote_counts(conn: &mut PgConnection, perm: &Permission, note_ids: &[Uuid]) -> Result<HashMap<Uuid, i64>> {
    let mut counts = HashMap::new();
    for (note_id, _) in visible_quote_ids(conn, perm, note_ids).await? {
        *counts.entry(note_id).or_insert(0) += 1;
    }
    Ok(counts)
}

/// Read one note and its read-time-gated quotes. Returns `None` if hidden or missing.
pub async fn get_note(conn: &mut PgConnection, perm: &Permission, note_id: Uuid) -> Result<Option<NoteDetail>> {
    require_records_read(perm)?;
    let include_sensitive = perm.may_read_sensitive("read:records");
    if include_sensitive {
        perm.record_read(&["read:records", "read:sensitive"]);
    }
    let sql = format!("select {NOTE_COLS} from note where id = $1 and profile_id = $2");
    let Some(mut row) = sqlx::query_as::<_, NoteRow>(AssertSqlSafe(sql.as_str()))
        .bind(note_id)
        .bind(perm.profile.id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    if row.is_sensitive() && !include_sensitive {
        return Ok(None);
    }
    redact_linked_handles(&mut *conn, perm, std::slice::from_mut(&mut row)).await?;
    redact_supersedes(&mut *conn, perm, "note", std::iter::once(&mut row.supersedes)).await?;
    redact_hidden_successor_reasons(
        &mut *conn,
        perm,
        "note",
        std::iter::once((row.id, row.status.as_str(), &mut row.status_reason)),
    )
    .await?;

    let quote_ids: Vec<Uuid> = visible_quote_ids(&mut *conn, perm, &[note_id])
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
    require_records_read(perm)?;
    let include_sensitive = perm.may_read_sensitive("read:records");
    if include_sensitive {
        perm.record_read(&["read:records", "read:sensitive"]);
    }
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
        if id == note_id && row.is_sensitive() && !include_sensitive {
            break;
        }
        current_id = row.supersedes;
        if !row.is_sensitive() || include_sensitive {
            chain.push(row);
        }
    }
    redact_linked_handles(&mut *conn, perm, &mut chain).await?;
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

/// Add a new note. For `current_state`, atomically supersedes the existing current version
/// (verifying `expected_supersedes` when supplied).
pub async fn add_note(
    conn: &mut PgConnection,
    perm: &Permission,
    input: &NoteIn,
    src: &SrcRef,
    expected_supersedes: Option<Uuid>,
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
        require_sensitive_write(perm)?;
    }
    validate_links(&mut *conn, perm, input.visit_id, &relative_ids).await?;
    let quote_docs = resolve_quote_documents(&mut *conn, perm, &input.quotes).await?;

    let mut supersedes: Option<Uuid> = None;
    if input.kind == "current_state" {
        let existing: Option<(Uuid, Vec<String>)> = sqlx::query_as(
            "select id, sensitivity from note \
             where profile_id = $1 and kind = 'current_state' and status = 'current' \
             for update",
        )
        .bind(perm.profile.id)
        .fetch_optional(&mut *conn)
        .await?;
        let may_replace_sensitive = perm.own_only().may_read_sensitive("read:records");
        match (existing, expected_supersedes) {
            (Some((old_id, old_sens)), expected)
                if (old_sens.is_empty() || may_replace_sensitive) && expected.is_none_or(|id| id == old_id) =>
            {
                supersedes = Some(old_id);
            }
            // Creating a first version and replacing a hidden head must answer alike.
            (None, None) if may_replace_sensitive => {}
            _ => return Err(Error::Lifecycle("The current-state note has changed.".into())),
        }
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
    .bind(&input.attach_to)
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

    insert_quotes(&mut *conn, id, &input.quotes, &quote_docs).await?;

    get_note(&mut *conn, perm, id)
        .await?
        .ok_or_else(|| Error::NotFound("Inserted note could not be read back.".into()))
}

/// Correct a current note by superseding it with a new immutable version.
///
/// If `sensitivity_override` is `None`, the prior sensitivity labels are preserved so a correction
/// cannot silently clear a protected label.
pub async fn correct_note(
    conn: &mut PgConnection,
    perm: &Permission,
    note_id: Uuid,
    input: &NoteIn,
    sensitivity_override: Option<&[String]>,
    src: &SrcRef,
    reason: &str,
) -> Result<NoteDetail> {
    let reason = validate_reason(reason)?;
    let sql = format!("select {NOTE_COLS} from note where id = $1 for update");
    let Some(old) = sqlx::query_as::<_, NoteRow>(AssertSqlSafe(sql.as_str()))
        .bind(note_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Err(Error::NotFound("No such note.".into()));
    };
    if old.profile_id != perm.profile.id {
        return Err(Error::NotFound("No such note.".into()));
    }
    if old.is_sensitive() && !perm.own_only().may_read_sensitive("read:records") {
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

    let mut effective_input = input.clone();
    effective_input.profile_id = perm.profile.id;
    effective_input.sensitivity = match sensitivity_override {
        Some(labels) => labels.to_vec(),
        None => old.sensitivity.clone(),
    };
    let allow_legacy = LEGACY_NOTE_KINDS.contains(&old.kind.as_str());
    let (title, sensitivity, relative_ids) = validate_note_input(&effective_input, allow_legacy)?;

    if !sensitivity.is_empty() {
        require_sensitive_write(perm)?;
    }

    validate_links(&mut *conn, perm, effective_input.visit_id, &relative_ids).await?;
    let quote_docs = resolve_quote_documents(&mut *conn, perm, &effective_input.quotes).await?;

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

    insert_quotes(&mut *conn, new_id, &effective_input.quotes, &quote_docs).await?;

    get_note(&mut *conn, perm, new_id)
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
    if old.profile_id != perm.profile.id {
        return Err(Error::NotFound("No such note.".into()));
    }
    if old.is_sensitive() && !perm.own_only().may_read_sensitive("read:records") {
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
    use super::*;

    #[test]
    fn list_notes_sql_filters_lifecycle_and_utc_date_in_sql() {
        let current = list_notes_sql(LifecycleFilter::Current);
        assert!(current.contains("status = 'current'"), "{current}");
        assert!(
            current.contains("(coalesce(effective_at, recorded_at) at time zone 'UTC')::date >= $5"),
            "{current}"
        );
        assert!(
            current.contains("(coalesce(effective_at, recorded_at) at time zone 'UTC')::date <= $6"),
            "{current}"
        );

        let history = list_notes_sql(LifecycleFilter::History);
        assert!(history.contains("status in ('superseded', 'retracted')"), "{history}");

        let all = list_notes_sql(LifecycleFilter::All);
        assert!(
            all.contains("status in ('current', 'superseded', 'retracted')"),
            "{all}"
        );
    }
}
