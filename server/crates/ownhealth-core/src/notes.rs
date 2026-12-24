//! Long notes, versioned current-state narratives, and bounded source quotations (MCP v2 lane C).
//!
//! Extends the existing `note` table from migration 0001 with explicit v2 kinds (`note`,
//! `current_state`, `visit_note`, `visit_prep`, `records_request`, `profile_narrative`,
//! `doctor_brief`), narrative length limits (4,000 chars for short notes; 24,000 chars for
//! narrative kinds), visit, appointment and family-relative links, separately stored document
//! quotes (`note_quote`) gated at read time, and version-scoped citations (`note_source`).
//!
//! What a caller may see of a note is decided in one section of this module ("What a caller may
//! see"): the note itself, its earlier versions, the records it links and its citations. Every read
//! path (REST, MCP, history, comparison, proposals) gets notes through it, and every write path asks
//! it what its writer cannot see, so a new version keeps that. Citations pass the source gate of the
//! surface the caller reads through ([`SourceGate`]).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::Permission;
use crate::blobs::{BlobOwner, BlobStore};
use crate::documents::page_words::{lines, read_words};
use crate::error::{Error, Result, is_unique_violation};
use crate::lifecycle;
use crate::observations::{Observation, SENSITIVITY, category_scope};
use crate::provenance::{FACT_TABLES, SrcIn, SrcRef, create_src, ensure_src, get_src};

/// Note kinds introduced by MCP v2.
pub const NOTE_KINDS: [&str; 7] = [
    "note",
    "current_state",
    "visit_note",
    "visit_prep",
    "records_request",
    "profile_narrative",
    "doctor_brief",
];

/// Legacy note kinds from migration 0001 that remain readable and correctable.
pub const LEGACY_NOTE_KINDS: [&str; 3] = ["priorities", "journal", "finding_comment"];

/// Narrative kinds allowed up to 24,000 characters.
pub const NARRATIVE_KINDS: [&str; 6] = [
    "current_state",
    "visit_note",
    "visit_prep",
    "records_request",
    "profile_narrative",
    "doctor_brief",
];

/// Kinds with at most one current version per profile. A new version replaces the current one.
pub const SINGLETON_KINDS: [&str; 2] = ["current_state", "profile_narrative"];

/// Kinds that may point at the appointment they prepare for or follow up.
pub const APPOINTMENT_KINDS: [&str; 4] = ["visit_prep", "visit_note", "doctor_brief", "records_request"];

/// Citations a writer may send for one note version (`note_source`). A new version also keeps the
/// earlier version's citations its writer cannot open; those do not count against this limit, so the
/// limit says nothing about them.
pub const MAX_SOURCES: usize = 20;

/// Valid quote origin labels.
pub const QUOTE_ORIGINS: [&str; 3] = ["document_region", "document_page", "ocr_text"];

pub const SHORT_BODY_MAX_CHARS: usize = 4_000;
pub const NARRATIVE_BODY_MAX_CHARS: usize = 24_000;
pub const TITLE_MAX_CHARS: usize = 500;
pub const REASON_MAX_CHARS: usize = 500;
pub const MAX_QUOTES: usize = 4;
pub const MAX_QUOTE_CHARS: usize = 2_000;
pub const MAX_TOTAL_QUOTE_CHARS: usize = 4_000;

const SOURCES_UNAVAILABLE: &str = "One or more cited sources are not available.";
const SENSITIVE_NOTE: &str = "read:sensitive scope is required for sensitive notes.";
const KEPT_EXCERPTS: &str = "You need access to the excerpts before replacing this note.";
const KEPT_GENOME_EXCERPTS: &str = "Confirm it is you before replacing a note that quotes a genome document.";
const NO_SUCH_NOTE: &str = "No such note.";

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
    pub appointment_id: Option<Uuid>,
    #[serde(default)]
    pub relative_ids: Vec<Uuid>,
    #[serde(default)]
    pub effective_at: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub sensitivity: Vec<String>,
    #[serde(default)]
    pub quotes: Vec<NoteQuoteIn>,
    /// Source IDs this version cites, in order (`note_source`).
    #[serde(default)]
    pub sources: Vec<String>,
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
    pub appointment_id: Option<Uuid>,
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
        // gate: labels, a note's own labels; a relative it names is checked through `family::gate`
        !self.sensitivity.is_empty()
    }
}

/// A single note returned with its read-time-gated quotes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteDetail {
    #[serde(flatten)]
    pub note: NoteRow,
    pub quotes: Vec<NoteQuote>,
    /// The sources this version cites that the reader can open, in order.
    pub sources: Vec<String>,
}

/// Filter parameters for [`list_notes`].
#[derive(Debug, Clone, Default)]
pub struct NoteListFilter {
    pub kind: Option<String>,
    pub visit_id: Option<Uuid>,
    /// Any version of this appointment.
    pub appointment_id: Option<Uuid>,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub lifecycle: LifecycleFilter,
}

const NOTE_COLS: &str = "id, profile_id, kind, title, author_kind, author_id, lang, attach_to, \
                         body, visit_id, appointment_id, relative_ids, effective_at, recorded_at, src_id, \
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

    if input.appointment_id.is_some() && !APPOINTMENT_KINDS.contains(&input.kind.as_str()) {
        return Err(Error::Invalid(format!(
            "appointment_id is only allowed on note kinds {}.",
            APPOINTMENT_KINDS.join(", ")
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

/// The checks a new version of a v2 note passes before any database lookup: kind, lengths,
/// labels, quotes, links that need a kind, and citations.
pub fn validate_note(input: &NoteIn) -> Result<()> {
    validate_note_input(input, false)?;
    validate_sources(&input.sources)?;
    Ok(())
}

/// Check and de-duplicate a version's citations, keeping their order.
pub fn validate_sources(sources: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(sources.len());
    for id in sources {
        check_no_nul("sources", id)?;
        if !crate::ids::is_src_id(id) {
            return Err(Error::Invalid(format!("sources: {id:?} is not a source ID (src_...).")));
        }
        if seen.insert(id.as_str()) {
            out.push(id.clone());
        }
    }
    if out.len() > MAX_SOURCES {
        return Err(Error::Invalid(format!(
            "sources: at most {MAX_SOURCES} citations are allowed."
        )));
    }
    Ok(out)
}

/// The same kind-specific scope used by source lookup.
pub fn read_scope(kind: &str) -> &'static str {
    if LEGACY_NOTE_KINDS.contains(&kind) {
        "read:summary"
    } else {
        "read:records"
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

fn readable_note(perm: &Permission, row: &NoteRow) -> bool {
    let scope = read_scope(&row.kind);
    perm.has(scope) && (!row.is_sensitive() || perm.may_read_sensitive(scope))
}

fn require_sensitive_write(perm: &Permission, kind: &str) -> Result<()> {
    if !perm.own_only().may_read_sensitive(read_scope(kind)) {
        return Err(Error::access_denied("insufficient_scope", SENSITIVE_NOTE));
    }
    Ok(())
}

// ------------------------------------------------------------------ what a caller may see ----
//
// One place decides what a caller may see of a note: the note itself (`readable_note`, and
// `visible_version_sql` in lists), its earlier versions (`note_history`), the records it links
// (`link_visible`), the versions of a linked appointment (`appointment_versions`) and its
// citations (`SourceGate`, `visible_sources`). A write asks the same functions what its writer
// cannot see (`revision_links`, `revision_sources`), and the new version keeps it. A hidden note,
// link, version or citation answers like a missing one.

/// Why a gate is asked which sources a caller can open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceUse {
    /// The citations go into an answer. Emergency access counts, and a citation that only emergency
    /// access opens is recorded as an emergency use.
    Read,
    /// A change: which citations the writer may add, and which earlier ones they could not have
    /// chosen to drop. Only the writer's own grant counts, since emergency access only reads.
    Write,
}

/// The source gate of the surface a caller reads through (`GET /api/sources` for the browser, the
/// record gate for agents): the sources of `ids` the caller can open for `purpose`. The notes module
/// passes `purpose` itself ([`visible_sources`] reads, [`revision_sources`] writes), so no surface
/// decides it per route.
pub trait SourceGate: Send + Sync {
    fn openable<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        ids: &'a [String],
        purpose: SourceUse,
    ) -> BoxFuture<'a, Result<HashSet<String>>>;
}

/// A gate that opens no source, for server code that writes no citation of its own: every earlier
/// citation is kept, and a new one is refused.
pub struct OpensNoSource;

impl SourceGate for OpensNoSource {
    fn openable<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: &'a [String],
        _: SourceUse,
    ) -> BoxFuture<'a, Result<HashSet<String>>> {
        Box::pin(async { Ok(HashSet::new()) })
    }
}

/// A record a note can link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Visit,
    Appointment,
    Relative,
}

impl Link {
    /// The query of a visit or an appointment link; a relative is read through `family::gate`.
    fn select(self) -> Option<&'static str> {
        Some(match self {
            Link::Visit => {
                "select t.id, t.supersedes, t.profile_id, t.status, cardinality(t.sensitivity) > 0 as sensitive, \
                 false as shared, false as unavailable, t.src_id from encounter t"
            }
            Link::Appointment => {
                "select t.id, t.supersedes, t.profile_id, t.status, cardinality(t.sensitivity) > 0 as sensitive, \
                 false as shared, false as unavailable, t.src_id from appointment t"
            }
            Link::Relative => return None,
        })
    }

    /// The table of a visit or an appointment link; a relative's versions come from `family::gate`.
    fn table(self) -> Option<&'static str> {
        match self {
            Link::Visit => Some("encounter"),
            Link::Appointment => Some("appointment"),
            Link::Relative => None,
        }
    }

    fn unavailable(self) -> Error {
        Error::NotFound(
            match self {
                Link::Visit => "Referenced visit is not available.",
                Link::Appointment => "Referenced appointment is not available.",
                Link::Relative => "One or more referenced relatives are not available.",
            }
            .into(),
        )
    }
}

#[derive(sqlx::FromRow)]
struct LinkRow {
    id: Uuid,
    supersedes: Option<Uuid>,
    profile_id: Uuid,
    status: String,
    sensitive: bool,
    shared: bool,
    unavailable: bool,
    src_id: String,
}

/// Whether `perm` may see a linked visit, appointment or relative. The one rule for a read (a hidden
/// link reads as no link), for a new link (a hidden record is not available) and for an edit (a
/// hidden link stays).
fn link_visible(perm: &Permission, link: Link, row: &LinkRow) -> bool {
    match link {
        // the family gate's rule: a relative of this profile, available, and visible to `perm`
        Link::Relative => {
            row.profile_id == perm.profile.id
                && !row.unavailable
                && crate::family::gate::visible(perm, row.shared, row.sensitive)
        }
        Link::Visit | Link::Appointment => {
            perm.has("read:records") && (!row.sensitive || perm.may_read_sensitive("read:records"))
        }
    }
}

async fn link_rows(conn: &mut PgConnection, link: Link, ids: &[Uuid]) -> Result<HashMap<Uuid, LinkRow>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<LinkRow> = match link.select() {
        Some(select) => {
            let sql = format!("{select} where t.id = any($1)");
            sqlx::query_as(AssertSqlSafe(sql))
                .bind(ids)
                .fetch_all(&mut *conn)
                .await?
        }
        // a shared relative's sensitivity is its ancestor's, and its link may be unavailable: the
        // family gate reads both
        None => crate::family::gate::linked(&mut *conn, ids)
            .await?
            .into_iter()
            .map(|r| LinkRow {
                id: r.id,
                supersedes: r.supersedes,
                profile_id: r.profile_id,
                status: r.status,
                sensitive: r.sensitive,
                shared: r.shared,
                unavailable: r.unavailable,
                src_id: r.src_id,
            })
            .collect(),
    };
    Ok(rows.into_iter().map(|row| (row.id, row)).collect())
}

/// The linked records of `rows` that `perm` may not see. A record that no longer exists counts as
/// hidden.
#[derive(Default)]
struct HiddenLinks {
    visits: HashSet<Uuid>,
    appointments: HashSet<Uuid>,
    relatives: HashSet<Uuid>,
}

impl HiddenLinks {
    async fn of(conn: &mut PgConnection, perm: &Permission, rows: &[NoteRow]) -> Result<Self> {
        let visits: Vec<Uuid> = rows.iter().filter_map(|r| r.visit_id).collect();
        let appointments: Vec<Uuid> = rows.iter().filter_map(|r| r.appointment_id).collect();
        let relatives: Vec<Uuid> = rows.iter().flat_map(|r| r.relative_ids.iter().copied()).collect();
        Ok(Self {
            visits: hidden_of(conn, perm, Link::Visit, &visits).await?,
            appointments: hidden_of(conn, perm, Link::Appointment, &appointments).await?,
            relatives: hidden_of(conn, perm, Link::Relative, &relatives).await?,
        })
    }
}

async fn hidden_of(conn: &mut PgConnection, perm: &Permission, link: Link, ids: &[Uuid]) -> Result<HashSet<Uuid>> {
    let rows = link_rows(conn, link, ids).await?;
    Ok(ids
        .iter()
        .filter(|id| !rows.get(id).is_some_and(|row| link_visible(perm, link, row)))
        .copied()
        .collect())
}

/// A link the writer adds must be a current record of this profile that they can see.
async fn check_new_link(conn: &mut PgConnection, own: &Permission, link: Link, id: Uuid) -> Result<()> {
    let rows = link_rows(conn, link, &[id]).await?;
    match rows.get(&id) {
        Some(row) if row.profile_id == own.profile.id && row.status == "current" && link_visible(own, link, row) => {
            Ok(())
        }
        _ => Err(link.unavailable()),
    }
}

/// The newest version of a kept link that the writer can see: its successors are followed while the
/// writer sees them, so a corrected visit or relative is not an error, and a version they cannot see
/// is never named.
async fn newest_visible(conn: &mut PgConnection, own: &Permission, link: Link, id: Uuid) -> Result<Uuid> {
    let chain: Vec<Uuid> = match link.table() {
        Some(table) => {
            let sql = format!(
                "with recursive chain(id, depth) as ( \
                   select $1::uuid, 0 \
                   union all select t.id, chain.depth + 1 from {table} t join chain on t.supersedes = chain.id \
                   where chain.depth < 1000) \
                 select id from chain order by depth, id"
            );
            sqlx::query_scalar(AssertSqlSafe(sql))
                .bind(id)
                .fetch_all(&mut *conn)
                .await?
        }
        None => crate::family::gate::version_chain(&mut *conn, id).await?,
    };
    let rows = link_rows(conn, link, &chain).await?;
    let mut newest = id;
    for next in chain.iter().skip(1) {
        match rows.get(next) {
            Some(row)
                if row.supersedes == Some(newest)
                    && row.profile_id == own.profile.id
                    && link_visible(own, link, row) =>
            {
                newest = *next;
            }
            _ => break,
        }
    }
    Ok(newest)
}

/// The links of a new version.
struct RevisionLinks {
    visit_id: Option<Uuid>,
    appointment_id: Option<Uuid>,
    relative_ids: Vec<Uuid>,
}

/// Whether this writer sees every visit and appointment a note can link. A writer who does not may
/// find a visit or appointment slot of an existing note empty while it holds one hidden from them.
fn sees_every_link(own: &Permission) -> bool {
    own.has("read:records") && own.may_read_sensitive("read:records")
}

fn link_needs_sensitive(link: Link) -> Error {
    let what = if link == Link::Visit {
        "a visit"
    } else {
        "an appointment"
    };
    Error::access_denied(
        "insufficient_scope",
        format!(
            "Linking {what} to an existing note needs read:sensitive, because the note may already link one you cannot see."
        ),
    )
}

/// The links of a new version of `old` (or of a new note when `old` is `None`): the links the writer
/// sends, each kept one followed to its newest version they can see, then the links of `old` the
/// writer cannot see, which they could not have chosen to drop. Only a link the writer adds is
/// checked; one they cannot see is not available, whether or not `old` already had it.
///
/// A visit and an appointment each fill one slot. A writer who does not see every link may change a
/// slot they see filled, but not fill one they see empty on an existing note: it may hold a link
/// hidden from them, which would be lost. They get the same refusal whether or not it does.
async fn revision_links(
    conn: &mut PgConnection,
    perm: &Permission,
    old: Option<&NoteRow>,
    visit_id: Option<Uuid>,
    appointment_id: Option<Uuid>,
    relative_ids: &[Uuid],
) -> Result<RevisionLinks> {
    let own = perm.own_only();
    let hidden = match old {
        Some(old) => HiddenLinks::of(conn, &own, std::slice::from_ref(old)).await?,
        None => HiddenLinks::default(),
    };
    let kept = |previous: &[Uuid], hidden: &HashSet<Uuid>, id: Uuid| previous.contains(&id) && !hidden.contains(&id);
    let old_visit: Vec<Uuid> = old.and_then(|o| o.visit_id).into_iter().collect();
    let old_appointment: Vec<Uuid> = old.and_then(|o| o.appointment_id).into_iter().collect();
    let old_relatives: &[Uuid] = old.map_or(&[], |o| o.relative_ids.as_slice());

    let mut out = RevisionLinks {
        visit_id: None,
        appointment_id: None,
        relative_ids: Vec::with_capacity(relative_ids.len()),
    };
    for (link, sent, previous, hidden_set, slot) in [
        (Link::Visit, visit_id, &old_visit, &hidden.visits, &mut out.visit_id),
        (
            Link::Appointment,
            appointment_id,
            &old_appointment,
            &hidden.appointments,
            &mut out.appointment_id,
        ),
    ] {
        let seen_empty = previous.iter().all(|id| hidden_set.contains(id));
        *slot = match sent {
            Some(id) if kept(previous, hidden_set, id) => Some(newest_visible(conn, &own, link, id).await?),
            Some(_) if old.is_some() && seen_empty && !sees_every_link(&own) => {
                return Err(link_needs_sensitive(link));
            }
            Some(id) => {
                check_new_link(conn, &own, link, id).await?;
                Some(id)
            }
            None => previous.first().copied().filter(|id| hidden_set.contains(id)),
        };
    }
    for &id in relative_ids {
        let id = if kept(old_relatives, &hidden.relatives, id) {
            newest_visible(conn, &own, Link::Relative, id).await?
        } else {
            check_new_link(conn, &own, Link::Relative, id).await?;
            id
        };
        if !out.relative_ids.contains(&id) {
            out.relative_ids.push(id);
        }
    }
    for id in old_relatives {
        if hidden.relatives.contains(id) && !out.relative_ids.contains(id) {
            out.relative_ids.push(*id);
        }
    }
    Ok(out)
}

/// The sources of the visit, appointment and relatives a new version of `previous` (or a new note)
/// will link, after the same checks and the same following of corrected links as the write itself
/// ([`revision_links`]), hidden links included. For review checks only: who may approve a change
/// that stores these links, and whether it needs sensitive review; never part of an answer.
pub async fn revision_link_sources(
    conn: &mut PgConnection,
    perm: &Permission,
    previous: Option<Uuid>,
    input: &NoteIn,
) -> Result<Vec<String>> {
    let old = match previous {
        Some(id) => {
            let sql = format!("select {NOTE_COLS} from note where id = $1 and profile_id = $2");
            let row: Option<NoteRow> = sqlx::query_as(AssertSqlSafe(sql))
                .bind(id)
                .bind(perm.profile.id)
                .fetch_optional(&mut *conn)
                .await?;
            Some(row.ok_or_else(|| Error::NotFound(NO_SUCH_NOTE.into()))?)
        }
        None => None,
    };
    let mut relative_ids = Vec::with_capacity(input.relative_ids.len());
    for id in &input.relative_ids {
        if !relative_ids.contains(id) {
            relative_ids.push(*id);
        }
    }
    let links = revision_links(
        conn,
        perm,
        old.as_ref(),
        input.visit_id,
        input.appointment_id,
        &relative_ids,
    )
    .await?;
    let mut out = Vec::new();
    for (link, ids) in [
        (Link::Visit, links.visit_id.into_iter().collect::<Vec<_>>()),
        (Link::Appointment, links.appointment_id.into_iter().collect()),
        (Link::Relative, links.relative_ids),
    ] {
        out.extend(link_rows(&mut *conn, link, &ids).await?.into_values().map(|r| r.src_id));
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// The citations of each version that the gate opens, in order.
pub async fn visible_sources(
    conn: &mut PgConnection,
    gate: &dyn SourceGate,
    note_ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<String>>> {
    let mut cited = stored_sources(&mut *conn, note_ids).await?;
    let all: Vec<String> = cited
        .values()
        .flatten()
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if all.is_empty() {
        return Ok(cited);
    }
    let open = gate.openable(&mut *conn, &all, SourceUse::Read).await?;
    for sources in cited.values_mut() {
        sources.retain(|id| open.contains(id));
    }
    Ok(cited)
}

/// The citations a new version stores: the ones the writer sends (at most [`MAX_SOURCES`], each one
/// their own grant opens), then the citations of `previous` their own grant cannot open, which they could not have
/// chosen to drop. The limit counts only what the writer sends, so it says nothing about the hidden
/// ones. With nothing sent, the earlier list stays as it is.
///
/// The answer can hold citations the writer cannot open: it is for storage and review checks, never
/// for the writer.
pub async fn revision_sources(
    conn: &mut PgConnection,
    gate: &dyn SourceGate,
    previous: Option<Uuid>,
    sent: Option<&[String]>,
) -> Result<Vec<String>> {
    let before = match previous {
        Some(id) => stored_sources(&mut *conn, &[id]).await?.remove(&id).unwrap_or_default(),
        None => Vec::new(),
    };
    let Some(sent) = sent else {
        return Ok(before);
    };
    let mut out = validate_sources(sent)?;
    let mut asked = out.clone();
    asked.extend(before.iter().cloned());
    let open = if asked.is_empty() {
        HashSet::new()
    } else {
        gate.openable(&mut *conn, &asked, SourceUse::Write).await?
    };
    if out.iter().any(|id| !open.contains(id)) {
        return Err(Error::NotFound(SOURCES_UNAVAILABLE.into()));
    }
    for id in before {
        if !open.contains(&id) && !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// Every source a change to this version touches on the server's side: the version's own source, all
/// its citations and the records it links, hidden ones included. For review checks only (who may
/// approve the change, and whether it needs sensitive review); never part of an answer.
pub async fn review_sources(conn: &mut PgConnection, note_id: Uuid) -> Result<Vec<String>> {
    let sql = format!("select {NOTE_COLS} from note where id = $1");
    let Some(row) = sqlx::query_as::<_, NoteRow>(AssertSqlSafe(sql))
        .bind(note_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(Vec::new());
    };
    let mut out: Vec<String> = row.src_id.iter().cloned().collect();
    out.extend(
        stored_sources(&mut *conn, &[note_id])
            .await?
            .remove(&note_id)
            .unwrap_or_default(),
    );
    for (link, ids) in [
        (Link::Visit, row.visit_id.into_iter().collect::<Vec<_>>()),
        (Link::Appointment, row.appointment_id.into_iter().collect()),
        (Link::Relative, row.relative_ids.clone()),
    ] {
        out.extend(link_rows(&mut *conn, link, &ids).await?.into_values().map(|r| r.src_id));
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// Whether this writer may start a current-state note or profile narrative where they see none. A
/// current version they cannot see may exist, so only a writer who sees every version may start
/// one; any other writer gets the same answer whether or not a hidden one exists.
pub fn may_start_singleton(perm: &Permission) -> bool {
    perm.own_only().may_read_sensitive("read:records")
}

/// The current version of a singleton kind that this writer sees, and so may replace.
pub async fn visible_singleton(conn: &mut PgConnection, perm: &Permission, kind: &str) -> Result<Option<Uuid>> {
    let sql = format!("select {NOTE_COLS} from note where profile_id = $1 and kind = $2 and status = 'current'");
    let head: Option<NoteRow> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .bind(kind)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(head
        .filter(|row| readable_note(&perm.own_only(), row))
        .map(|row| row.id))
}

fn singleton_needs_sensitive(kind: &str) -> Error {
    let what = if kind == "profile_narrative" {
        "the profile narrative"
    } else {
        "the current-state note"
    };
    Error::access_denied(
        "insufficient_scope",
        format!("Starting {what} needs read:sensitive, because an earlier version may hold sensitive text."),
    )
}

/// The refusals and conflicts a person reads when a note change is refused, as the REST API returns
/// them, for the wording lint. Built by the same functions the writes use.
pub fn phrases() -> serde_json::Value {
    let text = |error: Error| serde_json::Value::String(error.to_string());
    serde_json::json!({
        "start_current_state": text(singleton_needs_sensitive("current_state")),
        "start_narrative": text(singleton_needs_sensitive("profile_narrative")),
        "changed_current_state": text(changed_singleton("current_state")),
        "changed_narrative": text(changed_singleton("profile_narrative")),
        "link_visit": text(link_needs_sensitive(Link::Visit)),
        "link_appointment": text(link_needs_sensitive(Link::Appointment)),
        "visit_unavailable": text(Link::Visit.unavailable()),
        "appointment_unavailable": text(Link::Appointment.unavailable()),
        "relatives_unavailable": text(Link::Relative.unavailable()),
        "sources_unavailable": SOURCES_UNAVAILABLE,
        "sources_limit": format!("sources: at most {MAX_SOURCES} citations are allowed."),
        "sensitive_note": SENSITIVE_NOTE,
        "kept_excerpts": KEPT_EXCERPTS,
        "kept_genome_excerpts": KEPT_GENOME_EXCERPTS,
        "no_such_note": NO_SUCH_NOTE,
    })
}

struct ResolvedQuote {
    document_id: Uuid,
    text: String,
    clipped: bool,
}

/// Keep the profile-before-document lock order used by document metadata writes.
async fn lock_quote_profile(conn: &mut PgConnection, profile: Uuid, quotes: &[NoteQuoteIn]) -> Result<()> {
    if !quotes.is_empty() && !crate::access::lock_profile_for_share(conn, profile).await? {
        return Err(Error::NotFound("This profile is unavailable.".into()));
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
    let unknown = || Error::NotFound("Referenced quote source is not available.".into());
    let quoted = "select d.id, d.pages from src s join document d on d.id = s.document_id \
         where s.id = $1 and s.profile_id = $2 and d.profile_id = $2 and d.status = 'active'";
    // Every quoted document first, then all their rows in one lock set, which takes them in id order: a
    // note that quotes B then A meets an upload that locks A then B in the same order.
    let mut documents = Vec::with_capacity(quotes.len());
    let mut set = crate::lock_set::LockSet::new();
    for q in quotes {
        let (doc_id, _): (Uuid, Option<i32>) = sqlx::query_as(quoted)
            .bind(&q.src_id)
            .bind(own.profile.id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(unknown)?;
        set.document(doc_id, crate::lock_set::RowMode::Share);
        documents.push(doc_id);
    }
    set.acquire(&mut *conn).await?;
    let mut resolved = Vec::with_capacity(quotes.len());
    let mut total_quote_chars = 0;
    for (q, doc_id) in quotes.iter().zip(documents) {
        // The same read under the lock, in the request's order: a document that left the profile or was
        // retracted meanwhile is no quote source.
        let (locked_id, pages): (Uuid, Option<i32>) = sqlx::query_as(quoted)
            .bind(&q.src_id)
            .bind(own.profile.id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(unknown)?;
        if locked_id != doc_id {
            return Err(unknown());
        }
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

/// Copy the quotes of note `from` to note `to`, except one whose document is gone.
async fn copy_quotes(conn: &mut PgConnection, from: Uuid, to: Uuid) -> Result<()> {
    sqlx::query(
        "insert into note_quote (note_id, position, src_id, document_id, page_no, bbox, origin, quoted_text, clipped) \
         select $1, position, src_id, document_id, page_no, bbox, origin, quoted_text, clipped \
         from note_quote where note_id = $2 and document_id is not null order by position",
    )
    .bind(to)
    .bind(from)
    .execute(conn)
    .await?;
    Ok(())
}

/// Store a version's citations, from [`revision_sources`]. Each must be a source of this profile.
async fn insert_sources(conn: &mut PgConnection, note_id: Uuid, sources: &[String]) -> Result<()> {
    if sources.is_empty() {
        return Ok(());
    }
    let positions: Vec<i16> = (0..sources.len())
        .map(|i| i16::try_from(i).unwrap_or(i16::MAX))
        .collect();
    let inserted = sqlx::query(
        "insert into note_source (note_id, position, src_id) \
         select $1, c.position, s.id from unnest($2::smallint[], $3::text[]) as c(position, src_id) \
         join src s on s.id = c.src_id join note n on n.id = $1 and s.profile_id = n.profile_id",
    )
    .bind(note_id)
    .bind(&positions)
    .bind(sources)
    .execute(&mut *conn)
    .await?;
    if inserted.rows_affected() != sources.len() as u64 {
        return Err(Error::NotFound(SOURCES_UNAVAILABLE.into()));
    }
    Ok(())
}

/// The citations of each version as stored, in order, hidden ones included. Private: a caller gets
/// citations through [`visible_sources`].
async fn stored_sources(conn: &mut PgConnection, note_ids: &[Uuid]) -> Result<HashMap<Uuid, Vec<String>>> {
    let mut out: HashMap<Uuid, Vec<String>> = HashMap::new();
    if note_ids.is_empty() {
        return Ok(out);
    }
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("select note_id, src_id from note_source where note_id = any($1) order by note_id, position")
            .bind(note_ids)
            .fetch_all(&mut *conn)
            .await?;
    for (note_id, src) in rows {
        out.entry(note_id).or_default().push(src);
    }
    Ok(out)
}

/// Every version of one appointment the caller can see that is reachable from it through versions
/// they can see: its predecessors and successors. The walk starts only at an appointment of this
/// profile the caller can see and never steps through one they cannot, so a hidden version answers
/// like a missing one and does not join the versions on either side of it.
pub async fn appointment_versions(
    conn: &mut PgConnection,
    perm: &Permission,
    appointment_id: Uuid,
) -> Result<Vec<Uuid>> {
    if !perm.has("read:records") {
        return Ok(Vec::new());
    }
    // The same rule as `link_visible` for an appointment, given read:records.
    let visible = "a.profile_id = $2 and ($3 or cardinality(a.sensitivity) = 0)";
    let sql = format!(
        "with recursive up(id, prev) as ( \
           select a.id, a.supersedes from appointment a where a.id = $1 and {visible} \
           union select a.id, a.supersedes from appointment a join up on a.id = up.prev where {visible}), \
         down(id) as ( \
           select id from up \
           union select a.id from appointment a join down on a.supersedes = down.id where {visible}) \
         select id from down"
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(appointment_id)
        .bind(perm.profile.id)
        .bind(perm.may_read_sensitive("read:records"))
        .fetch_all(conn)
        .await?)
}

/// Drop the linked visit, appointment and relative handles the caller may not see (`link_visible`).
async fn redact_linked_handles(conn: &mut PgConnection, perm: &Permission, rows: &mut [NoteRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let hidden = HiddenLinks::of(conn, perm, rows).await?;
    for r in rows.iter_mut() {
        if r.visit_id.is_some_and(|id| hidden.visits.contains(&id)) {
            r.visit_id = None;
        }
        if r.appointment_id.is_some_and(|id| hidden.appointments.contains(&id)) {
            r.appointment_id = None;
        }
        r.relative_ids.retain(|id| !hidden.relatives.contains(id));
    }
    redact_hidden_values(conn, perm, rows).await
}

/// Drop the source of a value the caller may not see. A note follows its value ([`move_value_notes`]), also
/// to a version with labels its reader has no access to, and the source of that version would say that it
/// exists.
async fn redact_hidden_values(conn: &mut PgConnection, perm: &Permission, rows: &mut [NoteRow]) -> Result<()> {
    let srcs: Vec<&str> = rows.iter().filter_map(|r| r.attach_to.as_deref()).collect();
    let hidden = hidden_values(conn, perm, &srcs).await?;
    for r in rows {
        if r.attach_to.as_ref().is_some_and(|src| hidden.contains(src)) {
            r.attach_to = None;
        }
    }
    Ok(())
}

/// Those of `srcs` that only results the caller may not read cite: results of a category outside their
/// access, or with labels they have no access to.
async fn hidden_values(conn: &mut PgConnection, perm: &Permission, srcs: &[&str]) -> Result<HashSet<String>> {
    if srcs.is_empty() {
        return Ok(HashSet::new());
    }
    let values: Vec<(String, String, bool)> = sqlx::query_as(
        "select distinct src_id, category, cardinality(sensitivity) > 0 from observation \
         where profile_id = $1 and src_id = any($2)",
    )
    .bind(perm.profile.id)
    .bind(srcs)
    .fetch_all(&mut *conn)
    .await?;
    let (closed, open): (Vec<_>, Vec<_>) = values.into_iter().partition(|(_, category, labelled)| {
        let scope = category_scope(category);
        // gate: labels, a result's own labels
        !perm.has(scope) || (*labelled && !perm.may_read_sensitive(scope))
    });
    let open: HashSet<String> = open.into_iter().map(|(src, ..)| src).collect();
    Ok(closed
        .into_iter()
        .map(|(src, ..)| src)
        .filter(|src| !open.contains(src))
        .collect())
}

/// The value the current note of a kind with one version per profile is on, when the writer can read the
/// note and not that value: they were shown no value, so a new version that names none keeps this one.
async fn unseen_singleton_value(
    conn: &mut PgConnection,
    perm: &Permission,
    kind: &str,
) -> Result<Option<(Uuid, String)>> {
    let sql = format!("select {NOTE_COLS} from note where profile_id = $1 and kind = $2 and status = 'current'");
    let head: Option<NoteRow> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .bind(kind)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(head) = head.filter(|row| readable_note(&perm.own_only(), row)) else {
        return Ok(None);
    };
    let Some(src) = head.attach_to else { return Ok(None) };
    let hidden = hidden_values(conn, perm, &[src.as_str()]).await?;
    Ok(hidden.contains(&src).then_some((head.id, src)))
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
    let scope = crate::documents::scope_sql();
    let sensitive = crate::documents::sensitive_document_sql("d.id");
    let sql = format!(
        "select q.note_id, q.id as quote_id, case when s.id is not null then {scope} end as scope, \
                {sensitive} as sensitive from note_quote q \
         join document d on d.id = q.document_id and d.profile_id = $2 and d.status = 'active' \
         left join src s on s.id = q.src_id and s.document_id = d.id and s.profile_id = $2 \
         where q.note_id = any($1)"
    );
    let mut quotes: Vec<QuoteAccess> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(note_ids)
        .bind(perm.profile.id)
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
    let visible_clause = visible_version_sql(table);
    let sql = format!("select id from {table} where profile_id = $1 and id = any($2) and ({visible_clause})");
    let query = sqlx::query_scalar(AssertSqlSafe(sql)).bind(perm.profile.id).bind(ids);
    let query = if table == "note" {
        let (kinds, sensitive_kinds) = visible_note_kinds(perm);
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
    let visible_clause = visible_version_sql(table);
    let sql = format!(
        "select supersedes from {table} where supersedes = any($1) and (profile_id <> $2 or not ({visible_clause}))"
    );
    let query = sqlx::query_scalar(AssertSqlSafe(sql)).bind(ids).bind(perm.profile.id);
    let query = if table == "note" {
        let (kinds, sensitive_kinds) = visible_note_kinds(perm);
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

fn visible_note_kinds(perm: &Permission) -> (Vec<&'static str>, Vec<&'static str>) {
    let kinds = NOTE_KINDS.into_iter().chain(LEGACY_NOTE_KINDS);
    (
        kinds.clone().filter(|kind| perm.has(read_scope(kind))).collect(),
        kinds.filter(|kind| perm.may_read_sensitive(read_scope(kind))).collect(),
    )
}

fn visible_version_sql(table: &str) -> &'static str {
    if table == "note" {
        "kind = any($3) and (kind = any($4) or cardinality(sensitivity) = 0)"
    } else {
        "$3::bool or cardinality(sensitivity) = 0"
    }
}

pub(crate) fn list_notes_sql(lifecycle: LifecycleFilter) -> String {
    let lifecycle_clause = match lifecycle {
        LifecycleFilter::Current => "status = 'current'",
        LifecycleFilter::History => "status in ('superseded', 'retracted')",
        LifecycleFilter::All => "status in ('current', 'superseded', 'retracted')",
    };
    let visible_clause = visible_version_sql("note");
    format!(
        "select {NOTE_COLS} from note \
         where profile_id = $1 \
           and ({visible_clause}) \
           and ($2::text is null or kind = $2) \
           and ($5::uuid is null or visit_id = $5) \
           and ($8::uuid[] is null or appointment_id = any($8)) \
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
    let appointment_versions = match filter.appointment_id {
        Some(id) => {
            let versions = appointment_versions(&mut *conn, perm, id).await?;
            if versions.is_empty() {
                return Ok(Vec::new());
            }
            Some(versions)
        }
        None => None,
    };
    let sql = list_notes_sql(filter.lifecycle);
    let (kinds, sensitive_kinds) = visible_note_kinds(perm);
    let mut rows: Vec<NoteRow> = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(perm.profile.id)
        .bind(filter.kind.as_deref())
        .bind(kinds)
        .bind(sensitive_kinds)
        .bind(filter.visit_id)
        .bind(filter.from)
        .bind(filter.to)
        .bind(appointment_versions)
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
    if row.visit_id.is_some() || row.appointment_id.is_some() || !row.relative_ids.is_empty() {
        perm.record_read(&["read:records"]);
    }
    let scope = read_scope(&row.kind);
    if row.is_sensitive() {
        perm.record_read(&[scope, "read:sensitive"]);
    } else {
        perm.record_read(&[scope]);
    }
}

/// Read one note, its read-time-gated quotes and the citations `gate` opens. Returns `None` if hidden
/// or missing.
pub async fn get_note(
    conn: &mut PgConnection,
    perm: &Permission,
    gate: &dyn SourceGate,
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
    if !readable_note(perm, &row) {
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

    let sources = visible_sources(&mut *conn, gate, &[note_id])
        .await?
        .remove(&note_id)
        .unwrap_or_default();
    Ok(Some(NoteDetail {
        note: row,
        quotes,
        sources,
    }))
}

/// Walk the version chain (`supersedes`) of a note, newest first. The walk stops at the first
/// version the caller cannot read: what lies behind it is not theirs to see, and a version that
/// jumped over a hidden one would show that one existed.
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
        if !readable_note(perm, &row) {
            break;
        }
        current_id = row.supersedes;
        chain.push(row);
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

/// Whether this writer may save a new version of `note_id` that keeps its document excerpts: the
/// check a correction makes before it is written, for a proposal to make before it is queued.
pub async fn check_kept_quotes(conn: &mut PgConnection, perm: &Permission, note_id: Uuid) -> Result<()> {
    check_predecessor_quotes(conn, perm, note_id, false).await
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
        return Err(Error::access_denied("insufficient_scope", KEPT_EXCERPTS));
    }
    if !allow_genome_quotes && quotes.iter().any(|quote| quote.scope.as_deref() == Some("read:genome")) {
        return Err(Error::access_denied("step_up_required", KEPT_GENOME_EXCERPTS));
    }
    Ok(())
}

/// Add a new note. For a singleton kind (`current_state`, `profile_narrative`), atomically
/// supersedes the existing current version (verifying `expected_supersedes` when supplied); the new
/// version then keeps the links and citations of that version its writer cannot see.
///
/// A writer who sees no current version may start one only with [`may_start_singleton`]; any other
/// writer gets one answer whether or not a hidden version exists.
#[allow(clippy::too_many_arguments)]
pub async fn add_note(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    perm: &Permission,
    gate: &dyn SourceGate,
    input: &NoteIn,
    src: &SrcRef,
    expected_supersedes: Option<Uuid>,
    allow_genome_quotes: bool,
) -> Result<NoteDetail> {
    if input.profile_id != perm.profile.id {
        return Err(Error::Invalid("note profile_id does not match target profile.".into()));
    }
    let singleton = SINGLETON_KINDS.contains(&input.kind.as_str());
    if expected_supersedes.is_some() && !singleton {
        return Err(Error::Invalid(format!(
            "supersedes on add is only allowed for {} notes.",
            SINGLETON_KINDS.join(" and ")
        )));
    }
    let (title, sensitivity, relative_ids) = validate_note_input(input, false)?;
    validate_sources(&input.sources)?;
    // gate: labels, the note's own labels
    if !sensitivity.is_empty() {
        require_sensitive_write(perm, &input.kind)?;
    }
    // the lock on the value must hold until the note is stored, whatever the caller runs in
    let mut tx = sqlx::Connection::begin(conn).await?;
    let conn: &mut PgConnection = &mut tx;
    lock_quote_profile(&mut *conn, perm.profile.id, &input.quotes).await?;
    // read before any note is locked, because the value is locked first; checked again below
    let unseen = if singleton && input.attach_to.is_none() {
        unseen_singleton_value(&mut *conn, perm, &input.kind).await?
    } else {
        None
    };
    let attach_to = lock_note_value(
        &mut *conn,
        perm.profile.id,
        Some(perm),
        input
            .attach_to
            .as_deref()
            .or(unseen.as_ref().map(|(_, src)| src.as_str())),
        &input.quotes,
    )
    .await?;
    let resolved_quotes = resolve_quote_documents(&mut *conn, blobs, perm, &input.quotes, allow_genome_quotes).await?;

    let mut previous: Option<NoteRow> = None;
    if singleton {
        let sql = format!(
            "select {NOTE_COLS} from note where profile_id = $1 and kind = $2 and status = 'current' for update"
        );
        let head: Option<NoteRow> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(perm.profile.id)
            .bind(&input.kind)
            .fetch_optional(&mut *conn)
            .await?;
        let seen = head.filter(|row| readable_note(&perm.own_only(), row));
        match (seen, expected_supersedes) {
            (Some(row), expected) if expected.is_none_or(|id| id == row.id) => {
                check_predecessor_quotes(&mut *conn, perm, row.id, allow_genome_quotes).await?;
                previous = Some(row);
            }
            // What the writer sees decides the answer, never a version hidden from them: with no
            // version in sight, only a writer who may start one gets further, whatever they name.
            (None, _) if !may_start_singleton(perm) => return Err(singleton_needs_sensitive(&input.kind)),
            (None, None) => {}
            _ => return Err(changed_singleton(&input.kind)),
        }
        // read again now that the note is locked: another version took its place, or its value was
        // corrected to one the writer cannot see, between the first read and the lock
        if input.attach_to.is_none() && unseen_singleton_value(&mut *conn, perm, &input.kind).await? != unseen {
            return Err(changed_singleton(&input.kind));
        }
    }
    let links = revision_links(
        &mut *conn,
        perm,
        previous.as_ref(),
        input.visit_id,
        input.appointment_id,
        &relative_ids,
    )
    .await?;
    let sources = revision_sources(
        &mut *conn,
        gate,
        previous.as_ref().map(|row| row.id),
        Some(input.sources.as_slice()),
    )
    .await?;

    let src_id = ensure_src(&mut *conn, src, Some(perm.profile.id)).await?;
    let supersedes = previous.as_ref().map(|row| row.id);
    if let Some(old_id) = supersedes {
        lifecycle::mark_superseded(&mut *conn, "note", old_id, Some("superseded")).await?;
    }
    let effective_at = input.effective_at.map(|d| d.with_timezone(&Utc));
    let id: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, title, author_kind, author_id, lang, attach_to, body, \
         visit_id, relative_ids, effective_at, src_id, supersedes, sensitivity, appointment_id) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
         returning id",
    )
    .bind(perm.profile.id)
    .bind(&input.kind)
    .bind(title)
    .bind(&input.author_kind)
    .bind(input.author_id)
    .bind(&input.lang)
    .bind(&attach_to)
    .bind(&input.body)
    .bind(links.visit_id)
    .bind(&links.relative_ids)
    .bind(effective_at)
    .bind(&src_id)
    .bind(supersedes)
    .bind(&sensitivity)
    .bind(links.appointment_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(|err| {
        if is_unique_violation(&err, "note_one_current_state")
            || is_unique_violation(&err, "note_one_profile_narrative")
        {
            changed_singleton(&input.kind)
        } else {
            Error::Db(err)
        }
    })?;

    insert_quotes(&mut *conn, id, &input.quotes, &resolved_quotes).await?;
    insert_sources(&mut *conn, id, &sources).await?;

    let saved = get_note(&mut *conn, perm, gate, id, allow_genome_quotes)
        .await?
        .ok_or_else(|| Error::NotFound("Inserted note could not be read back.".into()))?;
    tx.commit().await?;
    Ok(saved)
}

fn changed_singleton(kind: &str) -> Error {
    if kind == "profile_narrative" {
        Error::Lifecycle("The profile narrative has changed.".into())
    } else {
        Error::Lifecycle("The current-state note has changed.".into())
    }
}

/// Correct a current note by superseding it with a new immutable version.
pub struct NoteCorrection<'a> {
    /// The new version as its writer sees it. Its links are what the writer sends; the links of the
    /// current version they cannot see are kept (see [`revision_links`]). `input.sources` is not
    /// used: see `sources`.
    pub input: &'a NoteIn,
    /// If absent, keep the prior sensitivity labels.
    pub sensitivity_override: Option<&'a [String]>,
    pub reason: &'a str,
    /// Copy the predecessor's excerpts instead of `input.quotes`, which must then be empty. A
    /// reviewed agent revision uses this: it cannot quote a page, and must not drop what it saw.
    pub keep_quotes: bool,
    /// The citations the writer sends; `None` keeps the earlier list. Citations the writer cannot
    /// open are kept either way (see [`revision_sources`]).
    pub sources: Option<&'a [String]>,
}

#[allow(clippy::too_many_arguments)]
pub async fn correct_note(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    perm: &Permission,
    gate: &dyn SourceGate,
    note_id: Uuid,
    correction: NoteCorrection<'_>,
    src: &SrcRef,
    allow_genome_quotes: bool,
) -> Result<NoteDetail> {
    let NoteCorrection {
        input,
        sensitivity_override,
        reason,
        keep_quotes,
        sources,
    } = correction;
    if keep_quotes && !input.quotes.is_empty() {
        return Err(Error::Invalid(
            "quotes cannot be sent when the excerpts are kept.".into(),
        ));
    }
    let reason = validate_reason(reason)?;
    let mut tx = sqlx::Connection::begin(conn).await?;
    let conn: &mut PgConnection = &mut tx;
    lock_quote_profile(&mut *conn, perm.profile.id, &input.quotes).await?;
    let attach_to = lock_value_of_note(&mut *conn, perm, note_id, input.attach_to.as_deref(), &input.quotes).await?;
    let sql = format!("select {NOTE_COLS} from note where id = $1 for update");
    let Some(old) = sqlx::query_as::<_, NoteRow>(AssertSqlSafe(sql.as_str()))
        .bind(note_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Err(Error::NotFound(NO_SUCH_NOTE.into()));
    };
    if old.profile_id != perm.profile.id || !readable_note(&perm.own_only(), &old) {
        return Err(Error::NotFound(NO_SUCH_NOTE.into()));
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
    if let Some(sent) = sources {
        validate_sources(sent)?;
    }

    // gate: labels, the note's own labels
    if !sensitivity.is_empty() {
        require_sensitive_write(perm, &input.kind)?;
    }

    let links = revision_links(
        &mut *conn,
        perm,
        Some(&old),
        effective_input.visit_id,
        effective_input.appointment_id,
        &relative_ids,
    )
    .await?;
    let sources = revision_sources(&mut *conn, gate, Some(note_id), sources).await?;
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
         visit_id, relative_ids, effective_at, src_id, supersedes, sensitivity, appointment_id) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
         returning id",
    )
    .bind(perm.profile.id)
    .bind(&effective_input.kind)
    .bind(title)
    .bind(&effective_input.author_kind)
    .bind(effective_input.author_id)
    .bind(effective_input.lang.as_deref().or(old.lang.as_deref()))
    .bind(&attach_to)
    .bind(&effective_input.body)
    .bind(links.visit_id)
    .bind(&links.relative_ids)
    .bind(effective_at)
    .bind(&src_id)
    .bind(note_id)
    .bind(&sensitivity)
    .bind(links.appointment_id)
    .fetch_one(&mut *conn)
    .await?;

    if keep_quotes {
        copy_quotes(&mut *conn, note_id, new_id).await?;
    } else {
        insert_quotes(&mut *conn, new_id, &effective_input.quotes, &resolved_quotes).await?;
    }
    insert_sources(&mut *conn, new_id, &sources).await?;

    let saved = get_note(&mut *conn, perm, gate, new_id, allow_genome_quotes)
        .await?
        .ok_or_else(|| Error::NotFound("Corrected note could not be read back.".into()))?;
    tx.commit().await?;
    Ok(saved)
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
        return Err(Error::NotFound(NO_SUCH_NOTE.into()));
    };
    if old.profile_id != perm.profile.id || !readable_note(&perm.own_only(), &old) {
        return Err(Error::NotFound(NO_SUCH_NOTE.into()));
    }
    if old.status != "current" {
        return Err(Error::Lifecycle(format!(
            "note {note_id} is {}; only current notes can be retracted.",
            old.status
        )));
    }
    lifecycle::retract(&mut *conn, "note", note_id, &reason).await
}

/// Why a note stopped being current when its value was replaced. It is the reason of any new version, so it
/// does not say that the value has another one, which its reader may not be allowed to know. Migration 1909
/// writes the same reason.
const MOVED_WITH_VALUE: &str = "superseded";

/// One version of a result a note can be written on.
#[derive(sqlx::FromRow)]
struct ValueVersion {
    id: Uuid,
    src_id: String,
    supersedes: Option<Uuid>,
    status: String,
    category: String,
    sensitivity: Vec<String>,
    recorded_at: DateTime<Utc>,
}

impl ValueVersion {
    fn is_live(&self) -> bool {
        matches!(self.status.as_str(), "current" | "provisional")
    }

    /// Whether a note written on `named` may follow to this later version. A writer follows only to a
    /// version they can see. With no writer to ask, the version must need no access `named` does not.
    fn open_to(&self, writer: Option<&Permission>, named: &ValueVersion) -> bool {
        let scope = category_scope(&self.category);
        match writer {
            // gate: labels, a result's own labels
            Some(own) => own.has(scope) && (self.sensitivity.is_empty() || own.may_read_sensitive(scope)),
            None => {
                scope == category_scope(&named.category)
                    && self.sensitivity.iter().all(|label| named.sensitivity.contains(label))
            }
        }
    }
}

/// The results of `profile` that cite `src` and every later version of them, by id.
async fn value_versions(conn: &mut PgConnection, profile: Uuid, src: &str) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "with recursive version as ( \
           select id from observation where profile_id = $1 and src_id = $2 \
           union select o.id from observation o join version v on o.supersedes = v.id where o.profile_id = $1) \
         select id from version order by id",
    )
    .bind(profile)
    .bind(src)
    .fetch_all(conn)
    .await?)
}

/// Where a note written on source `attach_to` goes: `attach_to` itself while a live result cites it or
/// no live version follows, else the newest live version the writer can reach. A version hidden from
/// the writer ends the walk, and the note then stays where the writer put it.
fn note_value(writer: Option<&Permission>, versions: &[ValueVersion], attach_to: &str) -> String {
    let named: Vec<&ValueVersion> = versions.iter().filter(|version| version.src_id == attach_to).collect();
    if named.iter().any(|version| version.is_live()) {
        return attach_to.to_owned();
    }
    let mut newest: Option<&ValueVersion> = None;
    for start in named {
        let mut at = start;
        while let Some(next) = versions
            .iter()
            .find(|version| version.supersedes == Some(at.id) && version.open_to(writer, start))
        {
            at = next;
        }
        if at.is_live() && newest.is_none_or(|best| (at.recorded_at, at.id) > (best.recorded_at, best.id)) {
            newest = Some(at);
        }
    }
    newest.map_or_else(|| attach_to.to_owned(), |version| version.src_id.clone())
}

/// Hold the value a note is written on until the caller's transaction ends, and answer the source to
/// attach the note to. Every path that attaches a note to a source it was given calls this before it
/// locks or inserts a note.
///
/// A correction holds the old result `FOR UPDATE` and then moves its notes ([`move_value_notes`]). A
/// writer that comes first makes it wait, and its note is moved. A writer that comes second waits here,
/// then attaches to the version the correction stored. `attach_to` can name something that is no result
/// (`status`, a document): it comes back as it is. `quotes` are those of the new note: their documents
/// are locked in the same set. `writer` is None where the caller has no permission to ask.
pub async fn lock_note_value(
    conn: &mut PgConnection,
    profile: Uuid,
    writer: Option<&Permission>,
    attach_to: Option<&str>,
    quotes: &[NoteQuoteIn],
) -> Result<Option<String>> {
    let Some(attach_to) = attach_to else { return Ok(None) };
    let own = writer.map(Permission::own_only);
    let quoted: Vec<&str> = quotes.iter().map(|quote| quote.src_id.as_str()).collect();
    for _ in 0..crate::lock_set::MAX_LOCK_ATTEMPTS {
        // a savepoint: an attempt that finds a new version lets its locks go, so the next one takes
        // the documents of that version before any result
        let mut attempt = sqlx::Connection::begin(&mut *conn).await?;
        let ids = value_versions(&mut attempt, profile, attach_to).await?;
        if ids.is_empty() {
            attempt.commit().await?;
            return Ok(Some(attach_to.to_owned()));
        }
        crate::review_locks::lock_note_documents(&mut attempt, profile, &ids, &quoted).await?;
        let versions: Vec<ValueVersion> = sqlx::query_as(
            "select id, src_id, supersedes, status, category, sensitivity, recorded_at from observation \
             where id = any($1) order by id for share",
        )
        .bind(&ids)
        .fetch_all(&mut *attempt)
        .await?;
        if value_versions(&mut attempt, profile, attach_to).await? == ids {
            attempt.commit().await?;
            return Ok(Some(note_value(own.as_ref(), &versions, attach_to)));
        }
        attempt.rollback().await?;
    }
    Err(Error::Lifecycle(
        "The value this note is written on changed while the note was saved. Try again.".into(),
    ))
}

/// [`lock_note_value`] for a new version of note `note_id`, before that note is locked: on `attach_to`,
/// or on the value the note is on now.
pub async fn lock_value_of_note(
    conn: &mut PgConnection,
    perm: &Permission,
    note_id: Uuid,
    attach_to: Option<&str>,
    quotes: &[NoteQuoteIn],
) -> Result<Option<String>> {
    let current: Option<Option<String>> =
        sqlx::query_scalar("select attach_to from note where id = $1 and profile_id = $2")
            .bind(note_id)
            .bind(perm.profile.id)
            .fetch_optional(&mut *conn)
            .await?;
    let current = current.flatten();
    lock_note_value(
        conn,
        perm.profile.id,
        Some(perm),
        attach_to.or(current.as_deref()),
        quotes,
    )
    .await
}

/// Take the journal note a correction rewrites or clears off the value it corrects, before the value is
/// replaced: superseded when `rewritten` (the caller stores the next version), else retracted. The caller
/// holds the value's row. Returns the note's labels for its next version, or None, with nothing changed,
/// when the note is no longer current on this value (edited or removed while the correction waited).
pub async fn replace_value_note(
    conn: &mut PgConnection,
    value: &Observation,
    note_id: Uuid,
    rewritten: bool,
    reason: &str,
) -> Result<Option<Vec<String>>> {
    let labels: Option<Vec<String>> = sqlx::query_scalar(
        "select sensitivity from note where id = $1 and profile_id = $2 and attach_to = $3 \
         and status = 'current' and kind = 'journal' for update",
    )
    .bind(note_id)
    .bind(value.profile_id)
    .bind(&value.src_id)
    .fetch_optional(&mut *conn)
    .await?;
    if labels.is_some() {
        if rewritten {
            lifecycle::mark_superseded(&mut *conn, "note", note_id, Some(reason)).await?;
        } else {
            lifecycle::retract(&mut *conn, "note", note_id, reason).await?;
        }
    }
    Ok(labels)
}

/// Move every current note of a replaced result to its successor. A note row never changes, so the
/// move stores the next version of the note on `new_src`, with the same text, author, labels, links,
/// quotes, citations and times, and supersedes the one on `old_src`. The caller holds the replaced row
/// `FOR UPDATE`, and every note writer takes that row first ([`lock_note_value`]), so no note is missed.
///
/// A source another live result still cites keeps its notes: they are that result's too, so the
/// successor gets a copy of its own instead.
pub(crate) async fn move_value_notes(
    conn: &mut PgConnection,
    profile: Uuid,
    old_src: &str,
    new_src: &str,
) -> Result<()> {
    // a re-derived value keeps its source, and with it its notes
    if old_src == new_src {
        return Ok(());
    }
    let notes: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "select id, src_id from note where profile_id = $1 and attach_to = $2 and status = 'current' \
         order by id for update",
    )
    .bind(profile)
    .bind(old_src)
    .fetch_all(&mut *conn)
    .await?;
    if notes.is_empty() {
        return Ok(());
    }
    let shared: bool = sqlx::query_scalar(
        "select exists (select 1 from observation where profile_id = $1 and src_id = $2 \
         and status in ('current', 'provisional'))",
    )
    .bind(profile)
    .bind(old_src)
    .fetch_one(&mut *conn)
    .await?;
    for (id, note_src) in notes {
        // The moved note gets a source of its own, so the old one answers for a replaced note and the new one
        // for a current note. A source another fact cites stays: who may not see that fact may not see the
        // note, and a copy would show it to them.
        let note_src = match note_src {
            Some(src) if src != old_src && cited_by_another_fact(&mut *conn, &src, id).await? => Some(src),
            Some(src) => {
                let stored = get_src(conn, &src)
                    .await?
                    .ok_or_else(|| Error::NotFound("No such source.".into()))?;
                let mut source: SrcIn = serde_json::from_value(serde_json::Value::Object(stored))?;
                source.id = None;
                Some(create_src(conn, &source).await?)
            }
            None => None,
        };
        // before the insert: a kind with one current version per profile allows no second one
        if !shared {
            lifecycle::mark_superseded(&mut *conn, "note", id, Some(MOVED_WITH_VALUE)).await?;
        }
        let moved: Uuid = sqlx::query_scalar(
            "insert into note (profile_id, kind, title, author_kind, author_id, lang, attach_to, body, visit_id, \
             relative_ids, appointment_id, effective_at, recorded_at, src_id, sensitivity, supersedes) \
             select profile_id, kind, title, author_kind, author_id, lang, $1, body, visit_id, \
             relative_ids, appointment_id, effective_at, recorded_at, $2, sensitivity, $4 \
             from note where id = $3 returning id",
        )
        .bind(new_src)
        .bind(note_src)
        .bind(id)
        .bind((!shared).then_some(id))
        .fetch_one(&mut *conn)
        .await?;
        keep_note_evidence(&mut *conn, id, moved).await?;
    }
    Ok(())
}

/// Whether a fact other than note `note` cites `src`.
async fn cited_by_another_fact(conn: &mut PgConnection, src: &str, note: Uuid) -> Result<bool> {
    let cited: Vec<String> = FACT_TABLES
        .iter()
        .map(|table| format!("exists (select 1 from {table} where src_id = $1 and id <> $2)"))
        .collect();
    let sql = format!("select {}", cited.join(" or "));
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(src)
        .bind(note)
        .fetch_one(conn)
        .await?)
}

/// Give note `to`, the next version of note `from`, the quotes and citations of `from`, those its
/// writer cannot see included.
pub async fn keep_note_evidence(conn: &mut PgConnection, from: Uuid, to: Uuid) -> Result<()> {
    copy_quotes(&mut *conn, from, to).await?;
    sqlx::query(
        "insert into note_source (note_id, position, src_id) \
         select $1, position, src_id from note_source where note_id = $2",
    )
    .bind(to)
    .bind(from)
    .execute(conn)
    .await?;
    Ok(())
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

    /// One result per entry, each citing `src_<n>` and replacing the one before it.
    fn chain(versions: &[(&str, &[&str])]) -> Vec<ValueVersion> {
        let ids: Vec<Uuid> = versions.iter().map(|_| Uuid::new_v4()).collect();
        versions
            .iter()
            .enumerate()
            .map(|(n, (status, labels))| ValueVersion {
                id: ids[n],
                src_id: format!("src_{n}"),
                supersedes: n.checked_sub(1).map(|before| ids[before]),
                status: (*status).to_owned(),
                category: "laboratory".into(),
                sensitivity: labels.iter().map(|label| (*label).to_owned()).collect(),
                recorded_at: DateTime::UNIX_EPOCH,
            })
            .collect()
    }

    #[test]
    fn a_note_goes_to_the_newest_live_version_of_its_value() {
        let goes = |versions: &[(&str, &[&str])]| note_value(None, &chain(versions), "src_0");
        assert_eq!(goes(&[("current", &[])]), "src_0");
        assert_eq!(goes(&[("superseded", &[]), ("provisional", &[])]), "src_1");
        assert_eq!(
            goes(&[("superseded", &[]), ("superseded", &[]), ("current", &[])]),
            "src_2"
        );
        // no live version: the note stays where its writer put it
        assert_eq!(goes(&[("retracted", &[])]), "src_0");
        assert_eq!(goes(&[("superseded", &[]), ("retracted", &[])]), "src_0");
        // a later version that needs more access is not named
        assert_eq!(goes(&[("superseded", &[]), ("current", &["reproductive"])]), "src_0");
        assert_eq!(
            goes(&[("superseded", &["reproductive"]), ("current", &["reproductive"])]),
            "src_1"
        );
        // something that is no result, and a source a live result still cites
        assert_eq!(note_value(None, &[], "status"), "status");
        let mut shared = chain(&[("superseded", &[]), ("current", &[])]);
        shared.push(ValueVersion {
            src_id: "src_0".into(),
            ..chain(&[("current", &[])]).remove(0)
        });
        assert_eq!(note_value(None, &shared, "src_0"), "src_0");
    }

    #[test]
    fn list_notes_sql_filters_lifecycle_and_utc_date_in_sql() {
        let current = list_notes_sql(LifecycleFilter::Current);
        assert!(current.contains("status = 'current'"), "{current}");
        assert!(
            current.contains("(coalesce(effective_at, recorded_at) at time zone 'UTC')::date >= $6"),
            "{current}"
        );
        assert!(
            current.contains("(coalesce(effective_at, recorded_at) at time zone 'UTC')::date <= $7"),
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
