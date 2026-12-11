//! Browser review for stored archive originals, PDF candidates, and JSONL sidecars.

use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use ownhealth_core::access::{Permission, Principal, lock_own_permission};
use ownhealth_core::archive::{self, Fact, Lab, Locator, Outcome, RecordKind};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::observations::ObservationIn;
use ownhealth_core::review::{self, ReviewItem};
use ownhealth_core::{Error, Runtime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::Caller;
use crate::routes::auth::R;

use super::documents::{Doc, visible_document};

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/documents/{id}/archive", get(preview).post(approve))
        .route("/documents/{id}/facts", get(document_facts))
}

#[derive(Serialize)]
struct Entry {
    key: String,
    line: Option<usize>,
    kind: Option<RecordKind>,
    label: Option<String>,
    value: Option<String>,
    unit: Option<String>,
    detail: Option<String>,
    date: Option<String>,
    reasons: Vec<String>,
    page: Option<i32>,
    document_id: Option<Uuid>,
    outcome: Outcome,
    matches: Vec<Fact>,
    #[serde(skip)]
    pdf: Option<ReviewItem>,
    #[serde(skip)]
    locator: Option<Locator>,
}

impl Entry {
    fn skipped(key: String, line: Option<usize>) -> Self {
        Self {
            key,
            line,
            kind: None,
            label: None,
            value: None,
            unit: None,
            detail: None,
            date: None,
            reasons: Vec::new(),
            page: None,
            document_id: None,
            outcome: Outcome::Skipped,
            matches: Vec::new(),
            pdf: None,
            locator: None,
        }
    }

    fn can_link(&self, target: Uuid) -> bool {
        matches!(self.outcome, Outcome::Exact | Outcome::Identity | Outcome::Ambiguous)
            && self.matches.iter().any(|fact| fact.id == target && fact.exact)
    }
}

async fn review_document(
    conn: &mut PgConnection,
    principal: &Principal,
    id: Uuid,
    approving: bool,
) -> R<(Doc, Permission)> {
    let doc = visible_document(conn, principal, id, None, true).await?;
    let permission = lock_own_permission(conn, principal, doc.perm.profile.id).await?;
    if !permission.can("review") || principal.user_id.is_none() || principal.token_id.is_some() {
        return Err(Error::NotFound("Archive review is unavailable.".into()).into());
    }
    if approving {
        archive::lock_profile(conn, permission.profile.id).await?;
    }
    lock_active(conn, &permission, id).await?;
    Ok((doc, permission))
}

async fn lock_active(conn: &mut PgConnection, permission: &Permission, id: Uuid) -> R<()> {
    let active: Option<Uuid> =
        sqlx::query_scalar("select id from document where id = $1 and profile_id = $2 and status = 'active' for share")
            .bind(id)
            .bind(permission.profile.id)
            .fetch_optional(&mut *conn)
            .await?;
    if active.is_none() || !ownhealth_core::documents::file_opens(conn, permission, id).await? {
        return Err(Error::NotFound("Archive source is unavailable.".into()).into());
    }
    Ok(())
}

async fn mark_linked(conn: &mut PgConnection, entry: &mut Entry, kind: RecordKind, identity: Option<&str>) -> R<()> {
    let (Some(id), Some(page)) = (entry.document_id, entry.page) else {
        return Ok(());
    };
    if entry.outcome == Outcome::Exact {
        if archive::already_linked(conn, kind, entry.matches[0].id, id, page).await? {
            entry.outcome = Outcome::Linked;
        } else if identity != Some("matched") {
            entry.outcome = Outcome::Identity;
        }
    }
    Ok(())
}

async fn sidecar(conn: &mut PgConnection, rt: &Runtime, doc: &Doc, perm: &Permission) -> R<Vec<Entry>> {
    let blobs = rt.blobs.clone();
    let owner = BlobOwner::Profile(perm.profile.id);
    let sha = doc.blob_sha256.clone();
    let rows = tokio::task::spawn_blocking(move || archive::parse(&blobs.get_bytes(owner, &sha)?))
        .await
        .map_err(|err| Error::Other(err.into()))??;
    let mut entries = Vec::with_capacity(rows.len());
    for (line, row) in rows {
        let mut entry = Entry::skipped(line.to_string(), Some(line));
        if let Some(row) = row
            && perm.has(row.kind.scope())
        {
            entry.kind = Some(row.kind);
            entry.label = row.lab.as_ref().map(|lab| lab.name.clone()).or_else(|| {
                row.fields
                    .as_ref()?
                    .get(row.kind.label_field())?
                    .as_str()
                    .map(str::to_string)
            });
            if let Some(lab) = &row.lab {
                entry.value = Some(lab.value.clone());
                entry.unit = lab.unit.clone();
                entry.detail = lab.range.clone();
                entry.date = Some(lab.at.map_or_else(|| lab.date.to_string(), |time| time.to_rfc3339()));
            } else if let Some(fields) = &row.fields {
                entry.detail = fields
                    .get(row.kind.detail_field())
                    .and_then(Value::as_str)
                    .map(str::to_string);
                entry.date = fields
                    .get(row.kind.date_field())
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            entry.outcome = Outcome::SourceUnavailable;
            if let Some(page) = archive::resolve_page(conn, perm, &row.source).await? {
                let comparison = archive::compare(
                    conn,
                    perm,
                    row.kind,
                    row.lab.as_ref(),
                    row.fields.as_ref(),
                    row.record_id,
                )
                .await?;
                entry.outcome = comparison.outcome;
                entry.matches = comparison.matches;
                entry.page = Some(row.source.page);
                entry.document_id = Some(page.id);
                entry.locator = Some(row.source);
                mark_linked(conn, &mut entry, row.kind, page.identity_match.as_deref()).await?;
            }
        }
        entries.push(entry);
    }
    Ok(entries)
}

pub(super) fn is_sidecar(doc: &Doc) -> bool {
    doc.row
        .get("flags")
        .and_then(|f| f.get("clinical_archive"))
        .and_then(Value::as_bool)
        == Some(true)
}

async fn pdf(conn: &mut PgConnection, doc: &Doc, perm: &Permission, id: Uuid) -> R<Vec<Entry>> {
    if !perm.has("read:labs") {
        return Ok(Vec::new());
    }
    let items: Vec<ReviewItem> = sqlx::query_as(
        "select * from review_item where document_id = $1 and profile_id = $2
         and kind = 'candidate_row' and status = 'open' and payload ? 'archive_pdf'
         order by (payload->>'page_no')::integer, created_at, id",
    )
    .bind(id)
    .bind(perm.profile.id)
    .fetch_all(&mut *conn)
    .await?;
    let identity = doc.row.get("identity_match").and_then(Value::as_str);
    let mut entries = Vec::new();
    for item in items {
        if !ownhealth_mcp::review_shown::visible(&item, perm) {
            continue;
        }
        let observation = ObservationIn::from_json(item.payload["observation"].clone())?;
        let lab = Lab::from_pdf(&observation, item.payload["archive_time_known"] == true);
        let mut entry = Entry::skipped(item.id.to_string(), None);
        entry.kind = Some(RecordKind::Observation);
        entry.label = Some(lab.name.clone());
        entry.value = Some(lab.value.clone());
        entry.unit = observation.printed_unit;
        entry.detail = lab.range.clone();
        entry.date = Some(lab.at.map_or_else(|| lab.date.to_string(), |time| time.to_rfc3339()));
        entry.reasons.clone_from(&item.reasons);
        entry.page = item.payload["page_no"]
            .as_i64()
            .and_then(|page| i32::try_from(page).ok());
        entry.document_id = Some(id);
        if identity == Some("mismatch") {
            entry.outcome = Outcome::SourceUnavailable;
        } else if item.reasons.iter().all(|reason| reason == "identity_missing") {
            let comparison = archive::compare(conn, perm, RecordKind::Observation, Some(&lab), None, None).await?;
            entry.outcome = comparison.outcome;
            entry.matches = comparison.matches;
            let clean_identity = identity.filter(|_| item.row_conf.is_some_and(|confidence| confidence >= 0.95));
            mark_linked(conn, &mut entry, RecordKind::Observation, clean_identity).await?;
            if entry.outcome == Outcome::Unmatched
                && (clean_identity != Some("matched") || !perm.may_read_sensitive("read:labs"))
            {
                entry.outcome = Outcome::Skipped;
            }
        }
        entry.pdf = Some(item);
        entries.push(entry);
    }
    Ok(entries)
}

async fn entries(conn: &mut PgConnection, rt: &Runtime, doc: &Doc, perm: &Permission, id: Uuid) -> R<Vec<Entry>> {
    if is_sidecar(doc) {
        sidecar(conn, rt, doc, perm).await
    } else {
        pdf(conn, doc, perm, id).await
    }
}

fn version(entries: &[Entry]) -> R<String> {
    let digest = Sha256::digest(serde_json::to_vec(entries).map_err(Error::from)?);
    Ok(super::documents::hex(&digest))
}

fn response(value: Value) -> Response {
    ([(header::CACHE_CONTROL, "private, no-store")], Json(value)).into_response()
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    id: Uuid,
    profile: Uuid,
    action: &str,
    count: usize,
) -> R<()> {
    let mut event = AuditEvent::new(principal.actor_kind(), "ui", action);
    event.actor_id = principal.user_id;
    event.profile_id = Some(profile);
    event.resource_type = Some("document".into());
    event.resource_ids = Some(vec![id.to_string()]);
    event.rows_out = i32::try_from(count).ok();
    write_audit(conn, &event).await?;
    Ok(())
}

async fn preview(State(rt): State<Runtime>, Caller(principal): Caller, Path(id): Path<Uuid>) -> R<Response> {
    let mut tx = rt.pool.begin().await?;
    let (doc, perm) = review_document(&mut tx, &principal, id, false).await?;
    let entries = entries(&mut tx, &rt, &doc, &perm, id).await?;
    let version = version(&entries)?;
    audit(
        &mut tx,
        &principal,
        id,
        perm.profile.id,
        "archive_preview",
        entries.len(),
    )
    .await?;
    tx.commit().await?;
    Ok(response(json!({"version": version, "rows": entries})))
}

#[derive(Deserialize)]
struct Decision {
    version: String,
    key: Option<String>,
    target: Option<Uuid>,
}

async fn approve(
    State(rt): State<Runtime>,
    Caller(principal): Caller,
    Path(id): Path<Uuid>,
    Json(decision): Json<Decision>,
) -> R<Response> {
    let user = principal
        .user_id
        .ok_or_else(|| Error::NotFound("Archive review is unavailable.".into()))?;
    let mut tx = rt.pool.begin().await?;
    let (doc, perm) = review_document(&mut tx, &principal, id, true).await?;
    let entries = entries(&mut tx, &rt, &doc, &perm, id).await?;
    if version(&entries)? != decision.version {
        return Err(Error::Review("The archive preview changed. Refresh it before approving.".into()).into());
    }
    let mut n = 0;
    for entry in entries {
        let target = match (&decision.key, decision.target) {
            (None, None) if entry.outcome == Outcome::Exact => Some(entry.matches[0].id),
            (Some(key), Some(target)) if *key == entry.key && entry.can_link(target) => Some(target),
            (Some(key), None) if *key == entry.key && entry.outcome == Outcome::Linked => {
                // An already cited PDF row can be closed with the original version as its result.
                entry.matches.first().map(|fact| fact.id)
            }
            (Some(key), None) if *key == entry.key && entry.outcome == Outcome::Unmatched && entry.pdf.is_some() => {
                if let Some(item) = &entry.pdf
                    && perm.may_read_sensitive("read:labs")
                {
                    let observation = ObservationIn::from_json(item.payload["observation"].clone())?;
                    ownhealth_core::dedup::lock_manual_entry(&mut tx, perm.profile.id, &observation.alias_group)
                        .await?;
                    let lab = Lab::from_pdf(&observation, item.payload["archive_time_known"] == true);
                    if archive::compare(&mut tx, &perm, RecordKind::Observation, Some(&lab), None, None)
                        .await?
                        .outcome
                        != Outcome::Unmatched
                    {
                        return Err(Error::Review("The saved records changed. Refresh the preview.".into()).into());
                    }
                    review::accept(&mut tx, item.id, user, None).await?;
                    n += 1;
                }
                continue;
            }
            _ => None,
        };
        let (Some(target), Some(kind), Some(source_id)) = (target, entry.kind, entry.document_id) else {
            continue;
        };
        lock_active(&mut tx, &perm, source_id).await?;
        if let Some(item) = entry.pdf {
            review::accept_archive_link(&mut tx, &item, user, target).await?;
        } else if let (Some(locator), Some(line)) = (entry.locator, entry.line) {
            let page = archive::resolve_page(&mut tx, &perm, &locator).await?;
            if page.as_ref().is_none_or(|page| {
                page.id != source_id || (decision.key.is_none() && page.identity_match.as_deref() != Some("matched"))
            }) {
                return Err(Error::Review("The source changed. Refresh the preview.".into()).into());
            }
            let source = archive::manifest_citation(
                &mut tx,
                perm.profile.id,
                user,
                source_id,
                &locator,
                &doc.blob_sha256,
                line,
            )
            .await?;
            archive::link(&mut tx, kind, target, source).await?;
        }
        n += 1;
    }
    if decision.key.is_some() && n == 0 {
        return Err(Error::Review("This source row cannot be approved with that selection.".into()).into());
    }
    audit(&mut tx, &principal, id, perm.profile.id, "archive_approve", n).await?;
    tx.commit().await?;
    Ok(response(json!({"accepted": n})))
}

async fn document_facts(State(rt): State<Runtime>, Caller(principal): Caller, Path(id): Path<Uuid>) -> R<Response> {
    let mut tx = rt.pool.begin().await?;
    let doc = visible_document(&mut tx, &principal, id, None, true).await?;
    let facts = if doc.row["status"] == "active" {
        archive::accepted_facts(&mut tx, &doc.perm, id).await?
    } else {
        Vec::new()
    };
    audit(
        &mut tx,
        &principal,
        id,
        doc.perm.profile.id,
        "document_facts",
        facts.len(),
    )
    .await?;
    tx.commit().await?;
    Ok(response(json!({"facts": facts})))
}
