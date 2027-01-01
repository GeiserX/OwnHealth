//! Lane B: `api/documents.py`. The document vault: list and search documents, the original file,
//! page renders and word layers for the review split view, and the two corrections a person makes:
//! assign the document to another profile, or retract it.
//!
//! ```text
//! GET  /api/profiles/{p}/documents              ?q=&type=&limit=100
//! GET  /api/documents/{id}
//! GET  /api/documents/{id}/file
//! GET  /api/documents/{id}/pages/{n}.png        ?scale=2.0
//! GET  /api/documents/{id}/pages/{n}/words
//! POST /api/documents/{id}/assign               {"profile": "lucia"}
//! POST /api/documents/{id}/retract              {"reason": "..."}
//! ```
//!
//! Lab reports need `read:labs`, a raw wearables export (`doc_type` `wearables`: a FIT activity file,
//! a Gadgetbridge database, a CGM CSV export; and any document whose flags hold a CGM import,
//! `cgm_csv`) `read:wearables`, other documents `read:records`; page text and words also
//! need `read:documents_text`. A document on a profile the caller cannot read answers 404 like an unknown
//! id. Every read writes one audit row. Filenames and page text are untrusted and go out marked as
//! such. Without read:sensitive a document's import flags leave out the C-CDA section titles, the
//! sensitive and unprojected counts, the import summary and the Apple Health record types it did not
//! import; a SMART Health Card's rows show only to a reader the file would open for (anyone else gets
//! `flags.shc_withheld`); the list and the detail go out with `Cache-Control: private, no-store`; and
//! `open_review` counts only the open items the review list shows the reader (none when they cannot
//! review there). `reading` is there only for a device export whose readings a later import has to bring
//! back: `queued` while that import waits or runs, `failed` when none does (`documents::owed_readings`).

use std::collections::BTreeSet;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ownhealth_auth::sessions::require_step_up;
use ownhealth_core::access::{
    CYCLE_DATA, Permission, Principal, ProfileRef, accessible_profiles, effective_permission, lock_own_permission,
    require,
};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::documents::{
    document_is_sensitive, hides_existence, may_read_genome_document, owed_readings, scope_for, scope_sql,
    sensitive_document_sql,
};
use ownhealth_core::lock_set::RowMode;
use ownhealth_core::pyjson::{parse_datetime, pydantic_datetime, row_to_json};
use ownhealth_core::{Error, Runtime, import_total};
use serde_json::{Map, Value, json};
use sqlx::Connection as _;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row as _};
use uuid::Uuid;

use crate::Caller;
use crate::error::ApiError;
use crate::routes::auth::R;
use crate::validate::{Errors, Params, body_str, json_object, param, uuid_path};

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/documents", get(list_documents))
        .route("/documents/{document_id}", get(get_document))
        .route("/documents/{document_id}/file", get(document_file))
        .route("/documents/{document_id}/pages/{page}", get(page_png))
        .route("/documents/{document_id}/pages/{page_no}/words", get(page_word_layer))
        .route("/documents/{document_id}/assign", post(assign))
        .route("/documents/{document_id}/retract", post(retract))
}

const GENOME_STEP_UP_SECONDS: i64 = 300;

/// Page-text searches and previews can still return metadata when a login needs confirmation.
pub(super) async fn genome_step_up_is_fresh(conn: &mut PgConnection, principal: &Principal) -> Result<bool, ApiError> {
    match require_step_up(conn, principal, GENOME_STEP_UP_SECONDS).await {
        Ok(()) => Ok(true),
        Err(Error::AccessDenied { code, .. }) if code == "step_up_required" => Ok(false),
        Err(error) => Err(error.into()),
    }
}

const COLS: &str = "d.id, d.profile_id, d.filename, d.doc_type, d.provider_name, d.collected_at, d.pages, d.status, \
                    d.flags, d.mime, d.size_bytes, d.created_at, d.identity_match";

/// The import flags that tell what a document holds that the reader may not see: the C-CDA section
/// titles, how many sensitive or unprojected resources the import held, and the import's own summary,
/// whose review counts take in the items the review list hides. They need read:sensitive.
const SENSITIVE_FLAGS: [&str; 5] = ["ccda", "import", "sensitive", "unprojected", "clinical_archive"];

/// A SMART Health Card's rows: type, date and `name: value` of every resource on the card, so the
/// file's own content. They show on the terms of the file ([`visible_document`] with `content`): a
/// reader without read:sensitive does not get them from a sensitive document.
const SHC_FLAG: &str = "shc";

/// Set in place of [`SHC_FLAG`] when the card rows stay out: the reader learns only that the document
/// is a card whose rows they may not read, which the file route's 403 tells them anyway.
const SHC_WITHHELD: &str = "shc_withheld";

/// Whether the card rows of document `row` stay out of what `perm` is shown: it holds a card, the
/// reader may not read sensitive values of its scope, and something read from it is sensitive.
async fn card_rows_hidden(
    conn: &mut PgConnection,
    row: &Map<String, Value>,
    perm: &Permission,
) -> Result<bool, ApiError> {
    let flags = row.get("flags");
    if flags.and_then(|f| f.get(SHC_FLAG)).is_none() {
        return Ok(false);
    }
    let cgm = flags.and_then(|f| f.get("cgm_csv")).is_some();
    if perm.may_read_sensitive(scope_for(row.get("doc_type").and_then(Value::as_str), cgm)) {
        return Ok(false);
    }
    let Some(id) = row
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return Ok(true);
    };
    Ok(document_is_sensitive(conn, id).await?)
}

/// Leave the digest of a device archive out of the flags of document `row`, unless `perm` manages the profile and may
/// open the readings on their own grant: the rule of the log ([`ownhealth_core::documents::upload_digests`]).
async fn hide_archive_digest(
    conn: &mut PgConnection,
    row: &mut Map<String, Value>,
    perm: &Permission,
) -> Result<(), ApiError> {
    use ownhealth_core::documents::{ARCHIVE_DIGEST, DEVICE_ARCHIVES, file_opens, without_archive_digests};

    let id = row.get("id").and_then(Value::as_str).and_then(|id| id.parse().ok());
    let Some(flags) = row.get_mut("flags") else {
        return Ok(());
    };
    if DEVICE_ARCHIVES
        .iter()
        .all(|archive| flags[archive][ARCHIVE_DIGEST].is_null())
    {
        return Ok(());
    }
    let shows = match id {
        Some(id) if perm.can_manage() => file_opens(conn, &perm.own_only(), id).await?,
        _ => false,
    };
    if !shows {
        without_archive_digests(flags);
    }
    Ok(())
}

const FTS_CFG: &str = "cast(case d.language when 'es' then 'spanish' when 'en' then 'english' when 'de' then 'german' \
                       when 'fr' then 'french' else 'simple' end as regconfig)";

pub(super) fn untrusted(s: Option<&str>, origin: &str) -> Value {
    match s.filter(|s| !s.is_empty()) {
        Some(s) => json!({"trust": "untrusted_text", "origin": origin, "text": s}),
        None => Value::Null,
    }
}

fn unknown(message: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "unknown", message)
}

/// A document as the list and the detail show it to the reader `perm`. A CGM export's flags (its
/// counts, sensors and import summary) reach only a caller who may read wearables: [`scope_for`] lets
/// no one else list or open it. The [`SENSITIVE_FLAGS`] and the Apple Health record types an export
/// held but OwnHealth did not import (sexual activity, menstrual flow: `apple_health.not_imported`)
/// reach only a reader with read:sensitive. `hide_card_rows` ([`card_rows_hidden`]) leaves out the
/// SMART Health Card rows and sets [`SHC_WITHHELD`]. `open_review` counts the items the review list shows the reader
/// (`review::shown_per_document`). Without `breakdown` ([`import_total::opens_every_file`]) an import tells only how
/// many entries it read.
fn summary(
    row: &Map<String, Value>,
    snippet: Option<&str>,
    perm: &Permission,
    open_review: i64,
    hide_card_rows: bool,
    breakdown: bool,
) -> Map<String, Value> {
    let cgm = row.get("flags").and_then(|f| f.get("cgm_csv")).is_some();
    let scope = scope_for(row.get("doc_type").and_then(Value::as_str), cgm);
    let sensitive = perm.may_read_sensitive(scope);
    let mut flags: Map<String, Value> = row
        .get("flags")
        .and_then(Value::as_object)
        .map(|f| {
            f.iter()
                .filter(|(k, _)| !matches!(k.as_str(), "metadata_text" | "fhir_bundles"))
                .filter(|(k, _)| sensitive || !SENSITIVE_FLAGS.contains(&k.as_str()))
                .filter(|(k, _)| !(hide_card_rows && *k == SHC_FLAG))
                .map(|(k, v)| {
                    let mut v = v.clone();
                    if !sensitive
                        && k == "apple_health"
                        && let Some(apple) = v.as_object_mut()
                    {
                        apple.shift_remove("not_imported");
                    }
                    (k.clone(), v)
                })
                .collect()
        })
        .unwrap_or_default();
    if !breakdown {
        import_total::total_alone_in_flags(row.get("mime").and_then(Value::as_str), &mut flags);
    }
    if hide_card_rows {
        // the document is still a card: the page says its rows are withheld, and never renders (or
        // requests) a card photo as a plain scan
        flags.insert(SHC_WITHHELD.into(), Value::Bool(true));
    }
    let mut out = Map::new();
    for k in ["id", "profile_id"] {
        out.insert(k.into(), row.get(k).cloned().unwrap_or(Value::Null));
    }
    out.insert(
        "filename".into(),
        untrusted(row.get("filename").and_then(Value::as_str), "filename"),
    );
    for k in ["doc_type", "provider_name", "collected_at", "pages", "status"] {
        out.insert(k.into(), row.get(k).cloned().unwrap_or(Value::Null));
    }
    // the routes are annotated `-> dict`: pydantic writes the datetime with `Z`
    if let Some(Value::String(s)) = out.get_mut("collected_at")
        && let Ok(dt) = parse_datetime(s)
    {
        *s = pydantic_datetime(&dt);
    }
    out.insert("flags".into(), Value::Object(flags));
    out.insert("open_review".into(), json!(open_review));
    out.insert("snippet".into(), untrusted(snippet, "pdf_text_layer"));
    out
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    profile_id: Uuid,
    tool: &str,
    ids: Vec<String>,
    action: &str,
) -> ownhealth_core::Result<()> {
    let via = if principal.token_id.is_none() { "ui" } else { "api" };
    let mut e = AuditEvent::new(principal.actor_kind(), via, action);
    e.actor_id = principal.user_id;
    e.token_id = principal.token_id;
    e.tool = Some(tool.into());
    e.profile_id = Some(profile_id);
    e.resource_type = Some("document".into());
    e.rows_out = Some(i32::try_from(ids.len()).unwrap_or(i32::MAX));
    e.resource_ids = Some(ids);
    write_audit(conn, &e).await?;
    Ok(())
}

/// A visible document: its row (as JSON), its blob hash and the caller's permission on its profile.
pub struct Doc {
    pub row: Map<String, Value>,
    pub blob_sha256: String,
    pub perm: Permission,
}

impl Doc {
    fn str(&self, k: &str) -> Option<&str> {
        self.row.get(k).and_then(Value::as_str)
    }

    /// A change to this document (a move, a retraction): the role's `action`, and the scope the
    /// document needs on the caller's own grant, since emergency access only reads.
    pub(super) fn may_change(&self, action: &str, refused: &str) -> Result<(), ApiError> {
        if !self.perm.can(action) {
            let msg = format!("The role {} cannot {refused}.", self.perm.role);
            return Err(Error::access_denied("forbidden", msg).into());
        }
        let cgm = self.row.get("flags").and_then(|f| f.get("cgm_csv")).is_some();
        let scope = scope_for(self.str("doc_type"), cgm);
        if !self.perm.own_has(scope) {
            let msg = format!("Emergency access only reads; this needs {scope} on your own grant.");
            return Err(Error::access_denied("break_glass", msg).into());
        }
        Ok(())
    }
}

fn unknown_document() -> ApiError {
    unknown("Unknown document.")
}

async fn document_row(conn: &mut PgConnection, document_id: Uuid) -> Result<PgRow, ApiError> {
    let sql = format!("select {COLS}, d.blob_sha256 from document d where d.id = $1");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(document_id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(unknown_document)
}

fn document_profile(row: &PgRow) -> Result<Uuid, ApiError> {
    row.try_get::<Option<Uuid>, _>("profile_id")?
        .ok_or_else(unknown_document)
}

/// The document row and the caller's permission on its profile; 404 when it is not visible.
/// `content` (the file, page renders, words) also needs `read:sensitive` when a value read from the
/// document is sensitive.
pub async fn visible_document(
    conn: &mut PgConnection,
    principal: &Principal,
    document_id: Uuid,
    scope_extra: Option<&str>,
    content: bool,
) -> Result<Doc, ApiError> {
    let row = document_row(conn, document_id).await?;
    let profile = document_profile(&row)?;
    check_document_row(conn, principal, row, profile, scope_extra, content).await
}

async fn check_document_row(
    conn: &mut PgConnection,
    principal: &Principal,
    row: PgRow,
    profile_id: Uuid,
    scope_extra: Option<&str>,
    content: bool,
) -> Result<Doc, ApiError> {
    let sha: Vec<u8> = row.try_get("blob_sha256")?;
    let mut json_row = row_to_json(&row)?;
    json_row.shift_remove("blob_sha256");
    let perm = match effective_permission(&mut *conn, principal, profile_id).await {
        Ok(p) => p,
        Err(Error::AccessDenied { .. }) => return Err(unknown_document()),
        Err(e) => return Err(e.into()),
    };
    let doc_type = json_row.get("doc_type").and_then(Value::as_str);
    let cgm = json_row.get("flags").and_then(|f| f.get("cgm_csv")).is_some();
    let doc_scope = scope_for(doc_type, cgm);
    if hides_existence(doc_scope, &perm)
        || (json_row.get("flags").and_then(|f| f.get("archive_private")) == Some(&Value::Bool(true))
            && !perm.own_only().may_read_sensitive("read:records"))
    {
        return Err(unknown_document());
    }
    let scopes = [Some(doc_scope), scope_extra];
    for scope in scopes.into_iter().flatten() {
        if !perm.has(scope) {
            return Err(Error::access_denied("insufficient_scope", format!("This needs {scope}.")).into());
        }
    }
    if content && doc_scope == "read:genome" {
        if !may_read_genome_document(&mut *conn, &perm).await? {
            return Err(Error::access_denied(
                "insufficient_scope",
                "Permission to read unfiltered genome content is required.",
            )
            .into());
        }
        require_step_up(&mut *conn, principal, GENOME_STEP_UP_SECONDS).await?;
    }
    if content && !perm.may_read_sensitive(doc_scope) && document_is_sensitive(&mut *conn, row.try_get("id")?).await? {
        return Err(Error::access_denied(
            "insufficient_scope",
            "This document holds sensitive results; it needs read:sensitive.",
        )
        .into());
    }
    for scope in scopes.into_iter().flatten() {
        perm.record_read(&[scope]);
    }
    Ok(Doc {
        row: json_row,
        blob_sha256: hex(&sha),
        perm,
    })
}

pub(super) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// When a document counts as `done` evidence: its collection time, else its report time, the rule
/// prevention::evidence applies.
const EVIDENCE_AT: &str = "coalesce(d.collected_at, d.reported_at)";

/// What a document a FHIR import read carries: the issuer of its resources, written by every FHIR
/// file import and connector pull. An Apple Health export has its own tile.
const FHIR_IMPORT: &str = "(d.flags->'fhir_issuer' is not null and d.flags->'apple_health' is null)";

/// `GET /profiles/{p}/documents` for a resolved caller. `fhir_newest` (`latest=fhir`) lists only the
/// documents a FHIR import read, the newest stored first: a connector pull carries no date, so the
/// evidence order would put it behind every dated document.
pub async fn list_for(
    conn: &mut PgConnection,
    principal: &Principal,
    p: &str,
    q: Option<&str>,
    doc_type: Option<&str>,
    limit: i64,
    fhir_newest: bool,
) -> Result<Value, ApiError> {
    let r = match Uuid::parse_str(p) {
        Ok(id) => ProfileRef::Id(id),
        Err(_) => ProfileRef::Name(p),
    };
    let perm = require(&mut *conn, principal, r, None, None).await?;
    let scopes = ["read:labs", "read:records", "read:wearables", "read:genome", CYCLE_DATA];
    let readable: Vec<_> = scopes.into_iter().filter(|scope| perm.has(scope)).collect();
    if readable.is_empty() {
        return Err(Error::access_denied(
            "insufficient_scope",
            "This needs read:labs, read:records, read:wearables or read:genome.",
        )
        .into());
    }
    let q = q.filter(|q| !q.is_empty());
    let with_text = q.is_some() && perm.has("read:documents_text");
    let genome_text = with_text
        && perm.has("read:genome")
        && may_read_genome_document(&mut *conn, &perm).await?
        && genome_step_up_is_fresh(&mut *conn, principal).await?;
    // without read:sensitive, the page text of a sensitive document neither matches nor is quoted,
    // the rule visible_document applies to its file, renders and words
    let scope = scope_sql();
    let sensitive: Vec<_> = readable
        .iter()
        .copied()
        .filter(|scope| perm.may_read_sensitive(scope))
        .collect();
    let text_ok = format!(
        "((({scope}) <> 'read:genome' or {genome_text}) and (({scope}) in ('{}') or not {}))",
        sensitive.join("', '"),
        sensitive_document_sql("d.id"),
    );
    let mut wh = vec![
        "d.profile_id = $1".to_string(),
        format!("({scope}) in ('{}')", readable.join("', '")),
    ];
    if !perm.own_only().may_read_sensitive("read:records") {
        wh.push("not (d.flags ? 'archive_private')".into());
    }
    wh.push("($2::text is null or d.doc_type = $2)".into());
    if fhir_newest {
        wh.push(FHIR_IMPORT.into());
    }
    let emergency_text_filter = (with_text && perm.emergency.is_some()).then(|| wh.join(" and "));
    if q.is_some() {
        // page text is searchable only with read:documents_text; the filename always is
        wh.push(if with_text {
            format!(
                "(d.filename ilike '%' || $4 || '%' or ({text_ok} and exists (select 1 from document_page pg \
                 where pg.document_id = d.id and pg.fts @@ websearch_to_tsquery({FTS_CFG}, $4))))"
            )
        } else {
            "d.filename ilike '%' || $4 || '%'".into()
        });
    }
    let snippet = if with_text {
        format!(
            ", case when {text_ok} then (select ts_headline({FTS_CFG}, pg.text_content, \
             websearch_to_tsquery({FTS_CFG}, $4), 'MaxWords=18, MinWords=6') from document_page pg \
             where pg.document_id = d.id \
             order by (pg.fts @@ websearch_to_tsquery({FTS_CFG}, $4)) desc, pg.page_no limit 1) end as snippet"
        )
    } else {
        String::new()
    };
    // one rule for the evidence day and the order, so the newest evidence comes first and a report
    // dated only by its report date is never cut by the limit behind older collection-dated files
    let order = if fhir_newest {
        "d.created_at desc, d.id".to_string()
    } else {
        format!("{EVIDENCE_AT} desc nulls last, d.created_at desc")
    };
    let sql = format!(
        "select {COLS}, d.reported_at, ({scope}) as access_scope, {EVIDENCE_AT}::date as evidence_day{snippet} \
         from document d where {} and ($4::text is null or true) \
         order by {order} limit $3",
        wh.join(" and ")
    );
    // Use the search snapshot for the audit, including when the match query returns no rows.
    let sql = match &emergency_text_filter {
        Some(filter) => format!(
            "select d.*, inspected.scopes as inspected_scopes from ( \
               select array_agg(distinct ({scope})) as scopes from document d \
               where {filter} and {text_ok} \
                 and exists (select 1 from document_page pg where pg.document_id = d.id) \
             ) inspected left join ({sql}) d on true order by {order}"
        ),
        None => sql,
    };
    let mut rows: Vec<PgRow> = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(perm.profile.id)
        .bind(doc_type)
        .bind(limit)
        .bind(q)
        .fetch_all(&mut *conn)
        .await?;
    // Even an empty result can disclose that no readable page text matched the query.
    if with_text {
        perm.record_read(&["read:documents_text"]);
    }
    if let Some(row) = rows.first().filter(|_| emergency_text_filter.is_some()) {
        let scopes: Option<Vec<String>> = row.try_get("inspected_scopes")?;
        for scope in scopes.iter().flatten() {
            perm.record_read(&[scope]);
        }
        if row.try_get::<Option<Uuid>, _>("id")?.is_none() {
            rows.clear();
        }
    }
    let docs: Vec<Uuid> = rows.iter().map(|row| row.try_get("id")).collect::<Result<_, _>>()?;
    let open = super::review::shown_per_document(&mut *conn, &perm, &docs).await?;
    let owed = owed_readings(&mut *conn, &docs).await?;
    let perms = accessible_profiles(&mut *conn, principal).await?;
    let breakdown = import_total::opens_every_file(&mut *conn, &perms).await?;
    let mut items = Vec::new();
    let mut ids = Vec::new();
    for (row, doc) in rows.iter().zip(&docs) {
        let mut j = row_to_json(row)?;
        hide_archive_digest(&mut *conn, &mut j, &perm).await?;
        ids.push(j.get("id").and_then(Value::as_str).unwrap_or("").to_string());
        let snip = if with_text {
            j.get("snippet").and_then(Value::as_str)
        } else {
            None
        };
        perm.record_read(&[row.try_get("access_scope")?]);
        let hide = card_rows_hidden(&mut *conn, &j, &perm).await?;
        let open_review = open.get(doc).copied().unwrap_or(0);
        let mut item = summary(&j, snip, &perm, open_review, hide, breakdown);
        // the day this document counts as `done` evidence from: its collection day, else its report
        // day, the rule prevention::evidence applies
        item.insert(
            "evidence_day".into(),
            j.get("evidence_day").cloned().unwrap_or(Value::Null),
        );
        if let Some(state) = owed.get(doc) {
            item.insert("reading".into(), json!(state));
        }
        items.push(Value::Object(item));
    }
    let action = if q.is_some() { "search" } else { "read" };
    audit(
        conn,
        principal,
        perm.profile.id,
        "GET /api/profiles/{p}/documents",
        ids,
        action,
    )
    .await?;
    Ok(json!({ "items": items }))
}

async fn list_documents(
    State(rt): State<Runtime>,
    Caller(principal): Caller,
    Path(p): Path<String>,
    Query(qs): Query<Params>,
) -> R<Response> {
    let mut e = Errors::new();
    let q = e.str_max(&qs, "q", 200);
    let limit = e.int("query", &qs, "limit", 100, Some(1), Some(500));
    let latest = param(&qs, "latest");
    if let Some(v) = latest.filter(|v| *v != "fhir") {
        e.push(
            "literal_error",
            vec![json!("query"), json!("latest")],
            "Input should be 'fhir'",
            json!(v),
            Some(json!({"expected": "'fhir'"})),
        );
    }
    e.done()?;
    let doc_type = param(&qs, "type");
    let mut tx = rt.pool.begin().await?;
    let out = list_for(&mut tx, &principal, &p, q, doc_type, limit, latest.is_some()).await?;
    tx.commit().await?;
    Ok(private_json(out))
}

/// The list and the detail carry flags chosen for this reader (a card's rows, import counts), so no
/// browser or proxy cache keeps them, as no cache keeps the file.
fn private_json(v: Value) -> Response {
    ([(header::CACHE_CONTROL, "private, no-store")], Json(v)).into_response()
}

async fn get_document(
    State(rt): State<Runtime>,
    Caller(principal): Caller,
    Path(document_id): Path<String>,
) -> R<Response> {
    let document_id = uuid_path("document_id", &document_id)?;
    let mut tx = rt.pool.begin().await?;
    let mut doc = visible_document(&mut tx, &principal, document_id, None, false).await?;
    hide_archive_digest(&mut tx, &mut doc.row, &doc.perm).await?;
    let open = super::review::shown_per_document(&mut tx, &doc.perm, &[document_id]).await?;
    let owed = owed_readings(&mut tx, &[document_id]).await?;
    let hide_card_rows = card_rows_hidden(&mut tx, &doc.row, &doc.perm).await?;
    let perms = accessible_profiles(&mut tx, &principal).await?;
    let breakdown = import_total::opens_every_file(&mut tx, &perms).await?;
    let opens = ownhealth_core::documents::file_opens(&mut tx, &doc.perm, document_id).await?;
    let pages: Vec<PgRow> = sqlx::query(
        "select page_no, width_pt, height_pt, text_layer_ok, flags from document_page where document_id = $1 \
         order by page_no",
    )
    .bind(document_id)
    .fetch_all(&mut *tx)
    .await?;
    // the names of the pending tests are text of the file: none for a caller who may not open it, as for a report
    // that has none (#620)
    let expected: Vec<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "select printed_name, alias_group, reason from expected_test where report_document_id = $1 and $2",
    )
    .bind(document_id)
    .bind(opens)
    .fetch_all(&mut *tx)
    .await?;
    audit(
        &mut tx,
        &principal,
        doc.perm.profile.id,
        "GET /api/documents/{id}",
        vec![document_id.to_string()],
        "read",
    )
    .await?;
    tx.commit().await?;
    let mut out = summary(
        &doc.row,
        None,
        &doc.perm,
        open.get(&document_id).copied().unwrap_or(0),
        hide_card_rows,
        breakdown,
    );
    if let Some(state) = owed.get(&document_id) {
        out.insert("reading".into(), json!(state));
    }
    out.insert("mime".into(), doc.row.get("mime").cloned().unwrap_or(Value::Null));
    // the size tells of a file that the caller may not open (#599)
    if opens {
        out.insert(
            "size_bytes".into(),
            doc.row.get("size_bytes").cloned().unwrap_or(Value::Null),
        );
    }
    let pages_info = pages
        .iter()
        .map(|p| row_to_json(p).map(Value::Object))
        .collect::<Result<Vec<_>, _>>()?;
    out.insert("pages_info".into(), Value::Array(pages_info));
    let tests: Vec<Value> = expected
        .iter()
        .map(|(name, group, reason)| {
            json!({
                "printed_name": untrusted(name.as_deref(), "pdf_text_layer"),
                "alias_group": group,
                "reason": untrusted(reason.as_deref(), "pdf_text_layer"),
            })
        })
        .collect();
    out.insert("expected_tests".into(), Value::Array(tests));
    Ok(private_json(Value::Object(out)))
}

pub(super) fn file_headers(mime: &str) -> [(header::HeaderName, String); 4] {
    [
        (header::CONTENT_TYPE, mime.to_string()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        (header::CONTENT_SECURITY_POLICY, "sandbox".into()),
        (header::CACHE_CONTROL, "private, no-store".into()),
    ]
}

async fn document_file(
    State(rt): State<Runtime>,
    Caller(principal): Caller,
    Path(document_id): Path<String>,
) -> R<Response> {
    let document_id = uuid_path("document_id", &document_id)?;
    let mut tx = rt.pool.begin().await?;
    let doc = visible_document(&mut tx, &principal, document_id, None, true).await?;
    audit(
        &mut tx,
        &principal,
        doc.perm.profile.id,
        "GET /api/documents/{id}/file",
        vec![document_id.to_string()],
        "read",
    )
    .await?;
    // an Apple Health zip runs to hundreds of MB: stream it from disk, never hold it in memory
    let owner = BlobOwner::Profile(doc.perm.profile.id);
    let opened = rt.blobs.open_async(owner, &doc.blob_sha256).await;
    // the row is there but its file is not: `blob_missing`, without the hash
    let (file, size) = opened.map_err(Error::from)?;
    tx.commit().await?;
    let mime = doc.str("mime").unwrap_or("application/octet-stream");
    // the file opened (open_async checks a sealed file's first and last record), so a record that
    // fails later can only end the stream: the status went out, so the log is where it shows
    let stream = futures::TryStreamExt::inspect_err(tokio_util::io::ReaderStream::new(file), move |e| {
        tracing::error!(document = %document_id, error = %e, "a document's file stopped part way through");
    });
    let body = axum::body::Body::from_stream(stream);
    Ok((
        file_headers(mime),
        [
            (
                header::CONTENT_DISPOSITION,
                if mime == ownhealth_core::archive::MIME || mime == "application/octet-stream" {
                    "attachment".to_string()
                } else {
                    "inline".to_string()
                },
            ),
            (header::CONTENT_LENGTH, size.to_string()),
        ],
        body,
    )
        .into_response())
}

/// FastAPI's `page_no: int` path parameter.
fn page_param(raw: &str) -> R<i32> {
    let mut e = Errors::new();
    let n = e.int(
        "path",
        &[("page_no".to_string(), raw.to_string())],
        "page_no",
        0,
        None,
        None,
    );
    e.done()?;
    Ok(i32::try_from(n).unwrap_or(0))
}

async fn page_png(
    State(rt): State<Runtime>,
    Caller(principal): Caller,
    Path((document_id, page)): Path<(String, String)>,
    Query(qs): Query<Params>,
) -> R<Response> {
    let Some(page) = page.strip_suffix(".png") else {
        return Err(ApiError::not_found().into());
    };
    let document_id = uuid_path("document_id", &document_id)?;
    let page_no = page_param(page)?;
    let mut e = Errors::new();
    let scale = e.float(&qs, "scale", 2.0, 0.5, 4.0);
    e.done()?;
    let mut tx = rt.pool.begin().await?;
    let doc = visible_document(&mut tx, &principal, document_id, None, true).await?;
    let pages = doc.row.get("pages").and_then(Value::as_i64).unwrap_or(0);
    if doc.str("mime") != Some("application/pdf") || !(1..=pages).contains(&i64::from(page_no)) {
        return Err(unknown("No such page.").into());
    }
    let (blobs, sha, owner) = (
        rt.blobs.clone(),
        doc.blob_sha256.clone(),
        BlobOwner::Profile(doc.perm.profile.id),
    );
    let png =
        tokio::task::spawn_blocking(move || ownhealth_ingest_pdf::render_page_png(&blobs, owner, &sha, page_no, scale))
            .await
            .map_err(|e| Error::Other(e.into()))??;
    audit(
        &mut tx,
        &principal,
        doc.perm.profile.id,
        "GET /api/documents/{id}/pages/{n}.png",
        vec![document_id.to_string()],
        "read",
    )
    .await?;
    tx.commit().await?;
    Ok((file_headers("image/png"), png).into_response())
}

/// `GET /documents/{id}/pages/{n}/words` for a resolved caller.
pub async fn words_for(
    conn: &mut PgConnection,
    blobs: &ownhealth_core::blobs::BlobStore,
    principal: &Principal,
    document_id: Uuid,
    page_no: i32,
) -> Result<Value, ApiError> {
    let doc = visible_document(&mut *conn, principal, document_id, Some("read:documents_text"), true).await?;
    let page: Option<PgRow> =
        sqlx::query("select width_pt, height_pt, flags from document_page where document_id = $1 and page_no = $2")
            .bind(document_id)
            .bind(page_no)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(page) = page else {
        return Err(unknown("No such page."));
    };
    let page = row_to_json(&page)?;
    let words = ownhealth_ingest_pdf::page_words(&mut *conn, blobs, document_id, page_no).await?;
    audit(
        conn,
        principal,
        doc.perm.profile.id,
        "GET /api/documents/{id}/pages/{n}/words",
        vec![document_id.to_string()],
        "read",
    )
    .await?;
    let words: Vec<Value> = words
        .iter()
        .map(|w| json!({"text": w.text, "bbox": w.bbox, "bold": w.bold, "hidden": w.hidden}))
        .collect();
    Ok(json!({
        "trust": "untrusted_text",
        "origin": "pdf_text_layer",
        "page_no": page_no,
        "width_pt": page.get("width_pt"),
        "height_pt": page.get("height_pt"),
        "flags": page.get("flags"),
        "words": words,
    }))
}

async fn page_word_layer(
    State(rt): State<Runtime>,
    Caller(principal): Caller,
    Path((document_id, page_no)): Path<(String, String)>,
) -> R<Json<Value>> {
    let document_id = uuid_path("document_id", &document_id)?;
    let page_no = page_param(&page_no)?;
    let mut tx = rt.pool.begin().await?;
    let out = words_for(&mut tx, &rt.blobs, &principal, document_id, page_no).await?;
    tx.commit().await?;
    Ok(Json(out))
}

async fn assign(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(document_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> R<Json<Value>> {
    let principal = &caller.0;
    let document_id = uuid_path("document_id", &document_id)?;
    let body = json_object(&headers, &bytes, true)?.unwrap_or_default();
    let mut e = Errors::new();
    let profile = body_str(&mut e, &body, "profile");
    e.done()?;
    let confirmed = body.get("accept_unverified_recovery") == Some(&Value::Bool(true));
    let mut tx = rt.pool.begin().await?;
    let result = reassign_with_recovery_check(
        &mut tx,
        &rt.blobs,
        principal,
        document_id,
        profile.as_deref().unwrap_or_default(),
        confirmed,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(result))
}

async fn document_owner_changed(conn: &mut PgConnection, document_id: Uuid, expected: Uuid) -> Result<bool, Error> {
    let owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(document_id)
        .fetch_optional(conn)
        .await?
        .flatten();
    Ok(owner != Some(expected))
}

/// Older Gadgetbridge imports could accept mixed files. A retained export whose single-person check
/// has not passed (or whose replay already reported `several_people`) cannot guarantee it will
/// restore readings removed from the profile by retraction or reassignment.
async fn check_gadgetbridge_recovery(
    conn: &mut PgConnection,
    document_id: Uuid,
    mime: Option<&str>,
    accept_unverified_recovery: bool,
) -> R<()> {
    if accept_unverified_recovery || mime != ownhealth_core::documents::stored_mime("gadgetbridge_db") {
        return Ok(());
    }
    let unverified: bool = sqlx::query_scalar(
        "select exists (select 1 from document o join document d on d.profile_id = o.profile_id
         where d.id = $1 and o.id <> d.id and o.mime = d.mime and o.status = 'active'
         and ((o.flags ? 'gadgetbridge'
               and o.flags #> '{gadgetbridge,user_check_passed}' is distinct from 'true'::jsonb)
              or coalesce(o.flags #> '{import,reasons}' ? 'several_people', false)))",
    )
    .bind(document_id)
    .fetch_one(&mut *conn)
    .await?;
    if unverified {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "gadgetbridge_recovery_unverified",
            "An older Gadgetbridge export may contain several people's readings. It cannot restore them if it does. Check your single-person backup before withdrawing this export.",
        )
        .into());
    }
    Ok(())
}

/// Move a document with import authority on both profiles and keep the blob rekey and job in the
/// caller's transaction.
pub async fn reassign_document(
    conn: &mut PgConnection,
    blobs: &ownhealth_core::blobs::BlobStore,
    principal: &Principal,
    document_id: Uuid,
    profile: &str,
) -> R<Value> {
    reassign_with_recovery_check(conn, blobs, principal, document_id, profile, false).await
}

async fn reassign_with_recovery_check(
    conn: &mut PgConnection,
    blobs: &ownhealth_core::blobs::BlobStore,
    principal: &Principal,
    document_id: Uuid,
    profile: &str,
    accept_unverified_recovery: bool,
) -> R<Value> {
    use ownhealth_core::review_locks::{
        document_change_needs_profile_write, document_change_profiles, try_lock_document_change,
    };

    let target_ref = Uuid::parse_str(profile).map_or(ProfileRef::Name(profile), ProfileRef::Id);
    // A move of a document with shared-relative placements closes and opens them, which writes the
    // household's history: its head comes before the profile and document locks below (#305
    // review, finding 9). Only a document of the caller's household takes it: another household's
    // id waits on nothing. A document with no placements writes no history and takes no head,
    // unless a first family import adds placements before the locks below are held: the loop
    // then starts over with the head first (round 2, finding 6).
    let household_of = async |conn: &mut PgConnection| -> R<Option<Uuid>> {
        let h: Option<Uuid> = sqlx::query_scalar("select household_id from document where id = $1")
            .bind(document_id)
            .fetch_optional(&mut *conn)
            .await?;
        Ok(h.filter(|h| principal.household_id == Some(*h)))
    };
    let mut head = false;
    if household_of(&mut *conn).await?.is_some() {
        head = ownhealth_core::family::intake::lock_for_document_event(&mut *conn, document_id).await?;
    }
    let mut attempts = 0usize;
    let target = 'attempt: loop {
        attempts += 1;
        if attempts > ownhealth_ingest_structured::jobs::MAX_REASSIGN_RETRIES {
            return Err(
                Error::Lifecycle(format!("document {document_id} was reassigned repeatedly during move")).into(),
            );
        }
        // Read current and destination owners without locking, then lock both profiles in ascending
        // UUID order before taking the export and document locks (profile-before-document order).
        let row = document_row(&mut *conn, document_id).await?;
        let source_id = document_profile(&row)?;
        // Only the role is checked on this unlocked read: an import may still be classifying the
        // document, so its scope is checked on the locked row below.
        let doc_type: Option<String> = row.try_get("doc_type")?;
        let flags: Value = row.try_get("flags")?;
        let doc_scope = scope_for(doc_type.as_deref(), flags.get("cgm_csv").is_some());
        let early = match effective_permission(&mut *conn, principal, source_id).await {
            Ok(perm) if hides_existence(doc_scope, &perm) => Err(unknown_document()),
            Ok(perm) if perm.can("import") => Ok(()),
            Ok(perm) => Err(ApiError::from(Error::access_denied(
                "forbidden",
                format!("The role {} cannot import on this profile.", perm.role),
            ))),
            Err(Error::AccessDenied { .. }) => Err(unknown_document()),
            Err(error) => return Err(error.into()),
        };
        if let Err(error) = early {
            if document_owner_changed(&mut *conn, document_id, source_id).await? {
                continue;
            }
            return Err(error.into());
        }
        let mime: String = row.try_get("mime")?;
        // `flags` and `doc_type` were read above for the scope check.
        let needs_profile_write =
            document_change_needs_profile_write(&mime, flags.get("shc").is_some(), doc_type.as_deref());
        let lock_source = async |conn: &mut PgConnection, mode: RowMode| {
            if needs_profile_write || mode >= RowMode::NoKeyUpdate {
                ownhealth_core::access::lock_own_permission_for_update(conn, principal, source_id).await
            } else {
                lock_own_permission(conn, principal, source_id).await
            }
        };
        let target_hint = require(&mut *conn, principal, target_ref, None, Some("import")).await?;
        let target_id = target_hint.profile.id;
        // Every profile the move locks, in UUID order: the source and the destination with the caller's
        // grant, and the owner of each document the source brought in, which the move withdraws too.
        let modes = document_change_profiles(&mut *conn, document_id, Some(target_id)).await?;
        if !modes.contains_key(&source_id) {
            continue;
        }
        let mut sp = conn.begin().await?;
        let (mut source_perm, mut target_perm) = (None, None);
        for (&pid, &mode) in &modes {
            if pid == source_id {
                match lock_source(&mut sp, mode).await {
                    Ok(perm) => source_perm = Some(perm),
                    Err(error @ Error::AccessDenied { .. }) => {
                        sp.rollback().await?;
                        if document_owner_changed(&mut *conn, document_id, source_id).await? {
                            continue 'attempt;
                        }
                        return Err(error.into());
                    }
                    Err(error) => return Err(error.into()),
                }
                if pid == target_id {
                    target_perm.clone_from(&source_perm);
                }
            } else if pid == target_id {
                // In the mode the plan asks for: a child of the move that writes its profile needs more
                // than the grant check's share lock.
                target_perm = Some(if mode >= RowMode::NoKeyUpdate {
                    ownhealth_core::access::lock_own_permission_for_update(&mut sp, principal, target_id).await?
                } else {
                    lock_own_permission(&mut sp, principal, target_id).await?
                });
            } else {
                ownhealth_core::lock_set::lock_profile(&mut sp, pid, mode).await?;
            }
        }
        let (Some(source_perm), Some(target_perm)) = (source_perm, target_perm) else {
            sp.rollback().await?;
            continue;
        };
        if !target_perm.can("import") {
            return Err(Error::access_denied("forbidden", "The destination profile does not allow imports.").into());
        }
        let Some(locked) = try_lock_document_change(
            &mut sp,
            document_id,
            Some(source_id),
            needs_profile_write,
            Some(target_id),
            &modes,
        )
        .await?
        else {
            sp.rollback().await?;
            continue;
        };
        if !head && ownhealth_core::family::intake::tracked(&mut sp, document_id).await? {
            sp.rollback().await?;
            if let Some(household) = household_of(&mut *conn).await? {
                ownhealth_core::family::shared::lock_history(&mut *conn, household).await?;
                head = true;
            }
            continue;
        }
        // Classification and scope flags may have changed while we waited for the locks.
        let mut doc = visible_document(&mut sp, principal, document_id, None, false).await?;
        doc.perm = source_perm;
        doc.may_change("import", "import on this profile")?;
        if target_perm.profile.id != source_id {
            check_gadgetbridge_recovery(&mut sp, document_id, doc.str("mime"), accept_unverified_recovery).await?;
        }
        let can_touch_cycle = doc.perm.own_has(ownhealth_core::access::CYCLE_DATA);
        sp.commit().await?;
        break (target_perm, locked, can_touch_cycle);
    };
    let (target, locked, can_touch_cycle) = target;
    // The move uses the locks taken above, and takes none of a lower step after them.
    let job_id = ownhealth_ingest_pdf::assign_locked_document(
        &mut *conn,
        blobs,
        &locked,
        document_id,
        target.profile.id,
        principal.user_id.unwrap_or_default(),
        None,
        can_touch_cycle,
    )
    .await?;
    audit(
        conn,
        principal,
        target.profile.id,
        "POST /api/documents/{id}/assign",
        vec![document_id.to_string()],
        "import",
    )
    .await?;
    Ok(json!({"document_id": document_id, "profile": target.profile.slug, "job_id": job_id}))
}

/// Whether the caller may retract, or bring back, an imaging study of `profile_id`: `write` there,
/// with `read:records` on the caller's own grant.
async fn may_change_study(conn: &mut PgConnection, principal: &Principal, profile_id: Uuid) -> Result<bool, Error> {
    match effective_permission(&mut *conn, principal, profile_id).await {
        Ok(p) => Ok(p.can("write") && p.own_scopes.contains("read:records")),
        Err(Error::AccessDenied { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

/// A retraction of a report retracts its studies too, so each study's profile needs
/// [`may_change_study`], the report's own one included: the document's own check asks only the scope
/// of its type (`read:labs` for a lab report).
async fn may_retract_study(conn: &mut PgConnection, principal: &Principal, profile_id: Uuid) -> Result<(), ApiError> {
    if may_change_study(conn, principal, profile_id).await? {
        return Ok(());
    }
    Err(Error::access_denied(
        "forbidden",
        "A scan this report belongs to is on a profile you cannot change, so the report stays as it is.",
    )
    .into())
}

/// After an upload brought document `document_id` back (core `create_document`): each imaging study
/// retracted with it comes back where the caller may change its profile ([`may_change_study`], the
/// grant its retraction needs). A study on another profile stays retracted, and the upload goes
/// through.
pub async fn restore_studies(
    conn: &mut PgConnection,
    principal: &Principal,
    document_id: Uuid,
    locked_profiles: &BTreeSet<Uuid>,
) -> Result<bool, Error> {
    let Some(profiles) =
        ownhealth_core::review_locks::try_lock_retracted_studies(conn, document_id, locked_profiles).await?
    else {
        return Ok(false);
    };
    let mut allowed = Vec::new();
    for profile_id in profiles {
        if may_change_study(conn, principal, profile_id).await? {
            allowed.push(profile_id);
        }
    }
    if !allowed.is_empty() {
        ownhealth_core::documents::restore_studies(conn, document_id, &allowed).await?;
    }
    Ok(true)
}

/// Soft delete with a reason: the document leaves the vault, its values are retracted, its open
/// review items dismissed, and an imaging study whose report it is retracted with it. The blob stays
/// until the whole profile is deleted.
async fn retract(
    State(rt): State<Runtime>,
    Caller(principal): Caller,
    Path(document_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> R<Json<Value>> {
    let document_id = uuid_path("document_id", &document_id)?;
    let body = json_object(&headers, &bytes, true)?.unwrap_or_default();
    let mut e = Errors::new();
    let reason = body_str(&mut e, &body, "reason");
    e.done()?;
    let mut tx = rt.pool.begin().await?;
    let confirmed = body.get("accept_unverified_recovery") == Some(&Value::Bool(true));
    let result = retract_with_recovery_check(
        &mut tx,
        &principal,
        document_id,
        reason.as_deref().unwrap_or_default(),
        confirmed,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(result))
}

/// Retract the source and its dependent facts using the browser's lifecycle rules.
pub async fn retract_document(
    conn: &mut PgConnection,
    principal: &Principal,
    document_id: Uuid,
    reason: &str,
) -> R<Value> {
    retract_with_recovery_check(conn, principal, document_id, reason, false).await
}

async fn retract_with_recovery_check(
    conn: &mut PgConnection,
    principal: &Principal,
    document_id: Uuid,
    reason: &str,
    accept_unverified_recovery: bool,
) -> R<Value> {
    // As in assign: lock the profile first, then the export key and document row.
    // Read the owner under those locks so a concurrent move is authorized on its new profile.
    let locked = ownhealth_core::review_locks::lock_document_for_retraction(&mut *conn, document_id).await?;
    let doc = visible_document(&mut *conn, principal, document_id, None, false).await?;
    doc.may_change("write", "change this profile")?;
    let reason = ownhealth_core::documents::document_reason(reason)
        .map_err(|error| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", error.to_string()))?;
    if doc.str("status") == Some("retracted") {
        return Err(ApiError::new(StatusCode::CONFLICT, "conflict", "The document is already retracted.").into());
    }
    check_gadgetbridge_recovery(&mut *conn, document_id, doc.str("mime"), accept_unverified_recovery).await?;
    // A study whose report this is goes with it (slice 43): the person retracts a scan that is not
    // theirs through its report. Its row and its pixels in Orthanc stay; the viewer and the timeline
    // leave it out. Uploading the report again brings the study back with the status it had
    // (`restore_studies`). A move of the report (assign) leaves its studies on their own profile, so
    // each study's profile needs the caller's write and read:records there, the report's own profile
    // too; one that lacks it refuses the retraction.
    // The retraction's plan locked these studies with the report, in the lock order; a study linked
    // after that is not locked and stays as it is.
    let locked_studies: Vec<Uuid> = locked.studies().collect();
    let linked: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select id, profile_id from imaging_study where report_document_id = $1 \
         and status in ('current', 'provisional') and id = any($2) order by id",
    )
    .bind(document_id)
    .bind(&locked_studies)
    .fetch_all(&mut *conn)
    .await?;
    let study_profiles: BTreeSet<Uuid> = linked.iter().map(|(_, p)| *p).collect();
    for profile_id in &study_profiles {
        may_retract_study(&mut *conn, principal, *profile_id).await?;
    }
    let why = format!("{}{reason}", ownhealth_core::documents::RETRACTED_WITH_DOCUMENT);
    let can_touch_cycle = doc.perm.own_has(ownhealth_core::access::CYCLE_DATA);
    let mut out = ownhealth_ingest_structured::retract::retract_locked_document_facts(
        &mut *conn,
        document_id,
        &why,
        &locked,
        can_touch_cycle,
        ownhealth_ingest_structured::retract::WithdrawOp::Retract,
    )
    .await?;
    let ids: Vec<Uuid> = linked.iter().map(|(id, _)| *id).collect();
    let studies: Vec<Uuid> = sqlx::query_scalar(
        "update imaging_study set status = 'retracted', status_reason = $2, retracted_from = status \
         where id = any($1) returning id",
    )
    .bind(&ids)
    .bind(&why)
    .fetch_all(&mut *conn)
    .await?;
    if !studies.is_empty()
        && let Some(records) = out.get_mut("records").and_then(Value::as_object_mut)
    {
        records.insert(
            "imaging_study".into(),
            studies.iter().map(|id| json!(id.to_string())).collect(),
        );
    }
    // Every finding of the file is retracted. The answer for a minor names only those the minor rule shows,
    // as if the file did not hold the others (#561).
    if let Some(records) = out.get_mut("records").and_then(Value::as_object_mut)
        && records.contains_key("genome_finding")
        && ownhealth_genome::clinvar::is_minor_now(&mut *conn, &doc.perm.profile).await?
        && let Some(findings) = records.shift_remove("genome_finding")
    {
        let ids: Vec<Uuid> = serde_json::from_value(findings).map_err(Error::from)?;
        let ids = ownhealth_genome::clinvar::shown_to_a_minor(&mut *conn, &ids).await?;
        if !ids.is_empty() {
            records.insert("genome_finding".into(), json!(ids));
        }
    }
    // A ClinVar alert of this file moves to another current file of the person that shows the same
    // change; only an alert no other file stands for is dismissed below.
    ownhealth_genome::clinvar::hand_over_alerts(&mut *conn, document_id).await?;
    // Only the items the plan locked with their decision locks (a failed job's item can name another
    // profile than the document's). An item filed for the document after the locks waits for its row.
    let planned: Vec<Uuid> = locked.dismissals().collect();
    let open: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and status = 'open' and id = any($2) order by id",
    )
    .bind(document_id)
    .bind(&planned)
    .fetch_all(&mut *conn)
    .await?;
    for item_id in open {
        ownhealth_core::review::dismiss(
            &mut *conn,
            item_id,
            principal.user_id.unwrap_or_default(),
            Some("document retracted"),
        )
        .await?;
    }
    sqlx::query("update document set status = 'retracted', status_reason = $1 where id = $2")
        .bind(reason)
        .bind(document_id)
        .execute(&mut *conn)
        .await?;
    audit(
        &mut *conn,
        principal,
        doc.perm.profile.id,
        "POST /api/documents/{id}/retract",
        vec![document_id.to_string()],
        "delete",
    )
    .await?;
    // each retracted study on its own profile's audit trail
    for profile_id in &study_profiles {
        let mut e = AuditEvent::new(
            principal.actor_kind(),
            if principal.token_id.is_none() { "ui" } else { "api" },
            "delete",
        );
        e.actor_id = principal.user_id;
        e.token_id = principal.token_id;
        e.tool = Some("POST /api/documents/{id}/retract".into());
        e.profile_id = Some(*profile_id);
        e.resource_type = Some("imaging_study".into());
        let mine: Vec<String> = linked
            .iter()
            .filter(|(_, p)| p == profile_id)
            .map(|(id, _)| id.to_string())
            .collect();
        e.rows_out = Some(i32::try_from(mine.len()).unwrap_or(i32::MAX));
        e.resource_ids = Some(mine);
        write_audit(&mut *conn, &e).await?;
    }
    Ok(json!({
        "document_id": document_id,
        "status": "retracted",
        "retracted_observations": out.get("observations").cloned().unwrap_or_else(|| json!([])),
        "retracted_records": out.get("records").cloned().unwrap_or_else(|| json!({})),
        "deleted_wearable_samples": out.get("wearable_samples").cloned().unwrap_or_else(|| json!(0)),
    }))
}
