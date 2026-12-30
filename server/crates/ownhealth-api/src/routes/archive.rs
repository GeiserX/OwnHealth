//! Browser review for stored archive originals, PDF candidates, and JSONL sidecars.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use ownhealth_core::access::{Permission, Principal, lock_own_permission};
use ownhealth_core::archive::{
    self, Candidate, ComparisonInput, Fact, Lab, Locator, Outcome, Page, PrintedTiming, RecordKind,
};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::observations::ObservationIn;
use ownhealth_core::review::{self, ArchiveAnswer, ReviewItem};
use ownhealth_core::{Error, Runtime};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::Caller;
use crate::error::ApiError;
use crate::routes::auth::{Fail, R};
use crate::routes::review_page::refuse_page_of;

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
    matches: Vec<Candidate>,
    matches_truncated: bool,
    can_edit: bool,
    #[serde(skip)]
    identity_confirmed: bool,
    #[serde(skip)]
    source_page: Option<Page>,
    #[serde(skip)]
    pdf: Option<ReviewItem>,
    #[serde(skip)]
    locator: Option<Locator>,
    /// A row's reading or fields and pinned record, to compare again before a batch links it.
    #[serde(skip)]
    lab: Option<Lab>,
    #[serde(skip)]
    fields: Option<Map<String, Value>>,
    #[serde(skip)]
    record_id: Option<Uuid>,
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
            matches_truncated: false,
            can_edit: false,
            identity_confirmed: false,
            source_page: None,
            pdf: None,
            locator: None,
            lab: None,
            fields: None,
            record_id: None,
        }
    }

    /// A saved record this row may cite. A new citation also needs the complete match list.
    fn may_cite(&self, target: Uuid) -> bool {
        matches!(self.outcome, Outcome::Exact | Outcome::Identity | Outcome::Ambiguous)
            && self.matches.iter().any(|fact| fact.id == target && fact.exact)
    }

    fn can_link(&self, target: Uuid) -> bool {
        !self.matches_truncated && self.may_cite(target)
    }
}

/// The rows of a preview and one summary of each saved record they show.
struct Preview {
    entries: Vec<Entry>,
    facts: BTreeMap<Uuid, Fact>,
}

async fn review_document(
    conn: &mut PgConnection,
    principal: &Principal,
    id: Uuid,
    approving: bool,
) -> R<(Doc, Permission)> {
    let mut doc = visible_document(conn, principal, id, None, true).await?;
    let permission = lock_own_permission(conn, principal, doc.perm.profile.id).await?;
    if !permission.can("review") || principal.user_id.is_none() || principal.token_id.is_some() {
        return Err(Error::NotFound("Archive review is unavailable.".into()).into());
    }
    if approving {
        archive::lock_profile(conn, permission.profile.id).await?;
    }
    let (flags, identity, provider) = lock_active(conn, &permission, id).await?;
    doc.row.insert("flags".into(), flags);
    doc.row.insert("identity_match".into(), json!(identity));
    doc.row.insert("provider_name".into(), json!(provider));
    Ok((doc, permission))
}

async fn lock_active(
    conn: &mut PgConnection,
    permission: &Permission,
    id: Uuid,
) -> R<(Value, Option<String>, Option<String>)> {
    // The document row through the lock primitive (step 3), after the profile and the archive turn; the
    // read under it then decides.
    use ownhealth_core::lock_set::{RowMode, lock_document};
    if !lock_document(&mut *conn, id, RowMode::Share).await?.taken() {
        return Err(Error::NotFound("Archive source is unavailable.".into()).into());
    }
    let active: Option<(Value, Option<String>, Option<String>)> = sqlx::query_as(
        "select flags, identity_match, provider_name from document
         where id = $1 and profile_id = $2 and status = 'active'",
    )
    .bind(id)
    .bind(permission.profile.id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((flags, identity, provider)) = active
        && (flags["clinical_archive"] == true || flags["archive_source"] == true)
        && ownhealth_core::documents::file_opens(conn, permission, id).await?
    {
        return Ok((flags, identity, provider));
    }
    Err(Error::NotFound("Archive source is unavailable.".into()).into())
}

/// A row whose page already cites one of its exact matches is linked. The citation lookup runs in
/// the comparison query for every candidate, so it does not depend on the capped match list.
fn mark_linked(entries: &mut [Entry]) {
    for entry in entries {
        let cited = entry
            .matches
            .iter()
            .find(|fact| fact.linked && entry.may_cite(fact.id))
            .map(|fact| fact.id);
        if entry.outcome != Outcome::Linked
            && let Some(target) = cited
        {
            entry.outcome = Outcome::Linked;
            entry.matches.retain(|fact| fact.id == target);
            entry.matches_truncated = false;
        }
        if entry.outcome == Outcome::Exact && !entry.identity_confirmed {
            entry.outcome = Outcome::Identity;
        }
    }
}

async fn sidecar(conn: &mut PgConnection, rt: &Runtime, doc: &Doc, perm: &Permission, approving: bool) -> R<Preview> {
    let blobs = rt.blobs.clone();
    let owner = BlobOwner::Profile(perm.profile.id);
    let sha = doc.blob_sha256.clone();
    let mut rows = tokio::task::spawn_blocking(move || archive::parse(&blobs.get_bytes(owner, &sha)?))
        .await
        .map_err(|err| Error::Other(err.into()))??;
    for lab in rows.iter_mut().filter_map(|(_, row)| row.as_mut().ok()?.lab.as_mut()) {
        // The unit the normalizer reads from the printed one, as a PDF row's derivation does: through
        // the LOINC code it picks for the group, so CA 125's printed U/mL reads as [arb'U]/mL there too.
        use ownhealth_normalize::resolve;
        // Text it cannot read is not an empty cell: a ratio or an INR takes no unit from it (issue 383).
        // A unit code the row states is read first, as the structured import reads its source (#431).
        let (printed, unread) =
            ownhealth_normalize::units::read_unit_cell(lab.unit_code.as_deref(), lab.unit.as_deref());
        let specimen = resolve::specimen_code(lab.specimen.as_deref())
            .or_else(|| resolve::specimen_from_name(&ownhealth_normalize::tables::fold(&lab.name)).map(String::from));
        let methods = resolve::group_methods(&lab.alias_group);
        // A sidecar that copies `mg/dL (calc)` without a method field reads the note as a PDF row
        // does: after a method word in the name, and only for a group that tells the method apart.
        if lab.method.is_none() && resolve::method_from_name(&ownhealth_normalize::tables::fold(&lab.name)).is_none() {
            lab.method = lab
                .unit
                .as_deref()
                .and_then(ownhealth_normalize::units::method_note)
                .filter(|method| methods.contains(method))
                .map(String::from);
        }
        let method = lab.method.as_deref().filter(|method| methods.contains(method));
        let (code, _, _) = resolve::pick_code(
            &lab.alias_group,
            printed.as_deref(),
            unread,
            specimen.as_deref(),
            method,
            !lab.states_number(),
        );
        lab.unit_ucum = resolve::effective_unit(&lab.alias_group, printed.as_deref(), unread, code);
    }
    let pages = archive::resolve_pages(
        conn,
        perm,
        rows.iter()
            .filter_map(|(_, row)| row.as_ref().ok())
            .filter(|row| perm.has(row.kind.scope()))
            .map(|row| &row.source),
        approving,
    )
    .await?;
    let mut entries = Vec::with_capacity(rows.len());
    let mut comparisons = Vec::new();
    let mut indices = Vec::new();
    for (line, row) in &rows {
        let mut entry = Entry::skipped(line.to_string(), Some(*line));
        match row {
            Err(reason) => entry.reasons.push((*reason).into()),
            Ok(row) if !perm.has(row.kind.scope()) => entry.reasons.push("needs_scope".into()),
            Ok(row) => {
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
                if let Some(page) = pages.get(&row.source) {
                    indices.push(entries.len());
                    comparisons.push(ComparisonInput {
                        kind: row.kind,
                        lab: row.lab.as_ref(),
                        provider: page.provider_name.as_deref(),
                        fields: row.fields.as_ref(),
                        record_id: row.record_id,
                        source: Some((page.id, row.source.page)),
                    });
                    entry.page = Some(row.source.page);
                    entry.document_id = Some(page.id);
                    entry.locator = Some(row.source.clone());
                    entry.source_page = Some(page.clone());
                    entry.identity_confirmed = page.identity_match.as_deref() == Some("matched");
                    entry.lab.clone_from(&row.lab);
                    entry.fields.clone_from(&row.fields);
                    entry.record_id = row.record_id;
                } else {
                    entry.outcome = Outcome::SourceUnavailable;
                    entry.reasons.push("bad_source".into());
                }
            }
        }
        entries.push(entry);
    }
    let compared = archive::compare_many(conn, perm, &comparisons).await?;
    for (index, comparison) in indices.into_iter().zip(compared.rows) {
        entries[index].outcome = comparison.outcome;
        entries[index].matches = comparison.matches;
        entries[index].matches_truncated = comparison.matches_truncated;
    }
    Ok(Preview {
        entries,
        facts: compared.facts,
    })
}

/// The reasons that hold an archive PDF row only for its unit (text the normalizer cannot read, or a
/// unit of another dimension). Such a row can still cite a saved reading that matches it exactly.
const HELD_FOR_UNIT: [&str; 2] = ["unit_dimension_mismatch", "unit_unconvertible"];

pub(super) fn is_sidecar(doc: &Doc) -> bool {
    doc.row
        .get("flags")
        .and_then(|f| f.get("clinical_archive"))
        .and_then(Value::as_bool)
        == Some(true)
}

async fn pdf(conn: &mut PgConnection, doc: &Doc, perm: &Permission, id: Uuid) -> R<Preview> {
    if doc.row["flags"]["archive_source"] != true || !perm.has("read:labs") {
        return Ok(Preview {
            entries: Vec::new(),
            facts: BTreeMap::new(),
        });
    }
    let items: Vec<ReviewItem> = sqlx::query_as(
        "select * from review_item where document_id = $1 and profile_id = $2
         and kind = 'candidate_row' and status = 'open' and payload->'archive_pdf' = 'true'::jsonb
         order by (payload->>'page_no')::integer, created_at, id",
    )
    .bind(id)
    .bind(perm.profile.id)
    .fetch_all(&mut *conn)
    .await?;
    let identity = doc.row.get("identity_match").and_then(Value::as_str);
    let provider = doc.row["provider_name"].as_str();
    let mut entries = Vec::new();
    let mut candidates = Vec::new();
    for item in items {
        if !ownhealth_mcp::review_shown::visible(&item, perm) {
            continue;
        }
        let observation = ObservationIn::from_json(item.payload["observation"].clone())?;
        // a reason a result gave that this reviewer may not read is no reason here either (issue 551)
        let reasons = super::review::shown_reasons(&mut *conn, perm, &item).await?;
        let lab = Lab::from_pdf(&observation, PrintedTiming::of_payload(&item.payload));
        let mut entry = Entry::skipped(item.id.to_string(), None);
        entry.kind = Some(RecordKind::Observation);
        entry.label = Some(lab.name.clone());
        entry.value = Some(lab.value.clone());
        entry.unit = observation.printed_unit;
        entry.detail = lab.range.clone();
        entry.date = Some(lab.at.map_or_else(|| lab.date.to_string(), |time| time.to_rfc3339()));
        entry.reasons.clone_from(&reasons);
        if lab.timing == PrintedTiming::ClockDropped {
            entry.reasons.push("clock_not_kept".into());
        }
        entry.page = item.payload["page_no"]
            .as_i64()
            .and_then(|page| i32::try_from(page).ok());
        entry.document_id = Some(id);
        if identity == Some("mismatch") {
            entry.outcome = Outcome::SourceUnavailable;
        } else if reasons
            .iter()
            .all(|reason| reason == "identity_missing" || HELD_FOR_UNIT.contains(&reason.as_str()))
        {
            // A row held for its unit is still compared, so it can cite a saved reading it matches
            // exactly. It is never saved as a new reading from here, and a match needs its own approval.
            let held = reasons.iter().any(|reason| HELD_FOR_UNIT.contains(&reason.as_str()));
            entry.identity_confirmed =
                !held && identity == Some("matched") && item.row_conf.is_some_and(|confidence| confidence >= 0.95);
            entry.lab = Some(lab.clone());
            candidates.push((entries.len(), lab, held));
        }
        entry.pdf = Some(item);
        entries.push(entry);
    }
    let comparisons: Vec<_> = candidates
        .iter()
        .map(|(index, lab, _)| ComparisonInput {
            kind: RecordKind::Observation,
            lab: Some(lab),
            provider,
            fields: None,
            record_id: None,
            source: entries[*index].page.map(|page| (id, page)),
        })
        .collect();
    let compared = archive::compare_many(conn, perm, &comparisons).await?;
    for ((index, _, held), comparison) in candidates.iter().zip(compared.rows) {
        let entry = &mut entries[*index];
        entry.outcome = comparison.outcome;
        entry.matches = comparison.matches;
        entry.matches_truncated = comparison.matches_truncated;
        if entry.outcome == Outcome::Unmatched {
            if *held {
                // nothing saved to cite: the row stays held for a person, as before
                entry.outcome = Outcome::Skipped;
            } else if !perm.may_read_sensitive("read:labs") {
                entry.outcome = Outcome::Skipped;
                entry.reasons.push("needs_scope".into());
            } else if !entry.identity_confirmed {
                entry.outcome = Outcome::Skipped;
                if entry.reasons.is_empty() {
                    entry.reasons.push("check_row".into());
                }
            }
        }
    }
    Ok(Preview {
        entries,
        facts: compared.facts,
    })
}

async fn entries(
    conn: &mut PgConnection,
    rt: &Runtime,
    doc: &Doc,
    perm: &Permission,
    id: Uuid,
    approving: bool,
) -> R<Preview> {
    let mut preview = if is_sidecar(doc) {
        sidecar(conn, rt, doc, perm, approving).await?
    } else {
        pdf(conn, doc, perm, id).await?
    };
    mark_linked(&mut preview.entries);
    let shown: HashSet<Uuid> = preview
        .entries
        .iter()
        .flat_map(|entry| entry.matches.iter().map(|fact| fact.id))
        .collect();
    preview.facts.retain(|id, _| shown.contains(id));
    for entry in &mut preview.entries {
        if entry.matches_truncated {
            entry.reasons.push("too_many_matches".into());
        }
        // An undated reading would be saved on the import day, and the editor cannot set a date.
        entry.can_edit = entry
            .pdf
            .as_ref()
            .is_some_and(|item| PrintedTiming::of_payload(&item.payload) != PrintedTiming::Undated)
            && perm.may_read_sensitive("read:labs")
            && matches!(
                entry.outcome,
                Outcome::Skipped | Outcome::Conflict | Outcome::Identity | Outcome::Ambiguous
            )
            && !entry.reasons.iter().any(|r| r == "possible_injection");
    }
    Ok(preview)
}

/// Feeds serialized JSON straight into the digest, so the version needs no second copy of the preview.
struct DigestWriter(Sha256);

impl std::io::Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn version(preview: &Preview) -> R<String> {
    let mut digest = DigestWriter(Sha256::new());
    serde_json::to_writer(&mut digest, &(&preview.entries, &preview.facts)).map_err(Error::from)?;
    Ok(super::documents::hex(&digest.0.finalize()))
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
    src_ids: Vec<String>,
) -> R<()> {
    let mut event = AuditEvent::new(principal.actor_kind(), "ui", action);
    event.actor_id = principal.user_id;
    event.profile_id = Some(profile);
    event.resource_type = Some("document".into());
    event.resource_ids = Some(vec![id.to_string()]);
    event.rows_out = i32::try_from(count).ok();
    event.src_ids = (!src_ids.is_empty()).then_some(src_ids);
    write_audit(conn, &event).await?;
    Ok(())
}

async fn preview(State(rt): State<Runtime>, Caller(principal): Caller, Path(id): Path<Uuid>) -> R<Response> {
    let mut tx = rt.pool.begin().await?;
    let (doc, perm) = review_document(&mut tx, &principal, id, false).await?;
    let preview = entries(&mut tx, &rt, &doc, &perm, id, false).await?;
    let version = version(&preview)?;
    audit(
        &mut tx,
        &principal,
        id,
        perm.profile.id,
        "archive_preview",
        preview.entries.len(),
        Vec::new(),
    )
    .await?;
    tx.commit().await?;
    Ok(response(
        json!({"version": version, "rows": preview.entries, "facts": preview.facts}),
    ))
}

#[derive(Deserialize)]
struct Decision {
    version: String,
    key: Option<String>,
    target: Option<Uuid>,
    edits: Option<serde_json::Map<String, Value>>,
    /// The person was asked (409 `result_may_be_saved`) and says that the corrected row is a result of its own.
    /// The `question` of that refusal: the answer counts for that question only.
    separate_for: Option<String>,
    /// The account the page shows (`routes/review_page.rs`). `None` only when the body does not name one.
    #[serde(rename = "as", default, deserialize_with = "given")]
    shown: Option<Value>,
}

/// A field that the body has, null included.
fn given<'de, D: Deserializer<'de>>(field: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(field).map(Some)
}

/// A batch links each exact row to its one match. Hold the manual-entry turn of every analyte it links,
/// in name order, and the record-writer lock of every other kind of record it links, then compare every
/// exact row again, lab or not: a record saved after the preview, or while the batch waited for a turn,
/// can make a row ambiguous. Both kinds of lock stay held until the batch commits, so no writer can save
/// a version between this check and the links.
async fn recheck_exact(conn: &mut PgConnection, perm: &Permission, doc: &Doc, entries: &[Entry]) -> R<()> {
    let exact: Vec<(&Entry, RecordKind)> = entries
        .iter()
        .filter(|entry| entry.outcome == Outcome::Exact)
        .filter_map(|entry| Some((entry, entry.kind?)))
        .collect();
    let groups: BTreeSet<&str> = exact
        .iter()
        .filter_map(|(entry, _)| Some(entry.lab.as_ref()?.alias_group.as_str()))
        .collect();
    for group in groups {
        ownhealth_core::dedup::lock_manual_entry(&mut *conn, perm.profile.id, group).await?;
    }
    let tables: BTreeSet<&str> = exact
        .iter()
        .filter(|(_, kind)| *kind != RecordKind::Observation)
        .map(|(_, kind)| kind.table())
        .collect();
    let tables: Vec<&str> = tables.into_iter().collect();
    ownhealth_core::lock_set::lock_record_writers(&mut *conn, perm.profile.id, &tables).await?;
    let inputs: Vec<_> = exact
        .iter()
        .map(|(entry, kind)| ComparisonInput {
            kind: *kind,
            lab: entry.lab.as_ref(),
            provider: entry
                .source_page
                .as_ref()
                .map_or(doc.row["provider_name"].as_str(), |page| page.provider_name.as_deref()),
            fields: entry.fields.as_ref(),
            record_id: entry.record_id,
            source: None,
        })
        .collect();
    let compared = archive::compare_many(conn, perm, &inputs).await?;
    for ((entry, _), now) in exact.iter().zip(compared.rows) {
        if now.outcome != Outcome::Exact
            || now.matches.first().map(|fact| fact.id) != entry.matches.first().map(|fact| fact.id)
        {
            return Err(Error::Review("The saved records changed. Refresh the preview.".into()).into());
        }
    }
    Ok(())
}

async fn save_pdf_reading(
    conn: &mut PgConnection,
    item: Uuid,
    user: Uuid,
    edits: Option<&Value>,
    ask: Option<ArchiveAnswer<'_>>,
    src_ids: &mut Vec<String>,
) -> R<()> {
    let created = review::accept_archive_pdf(conn, item, user, edits, ask).await?;
    src_ids.extend(sources_of(conn, &created).await?);
    Ok(())
}

async fn sources_of(conn: &mut PgConnection, results: &[Uuid]) -> R<Vec<String>> {
    Ok(
        sqlx::query_scalar("select src_id from observation where id = any($1) order by id")
            .bind(results)
            .fetch_all(conn)
            .await?,
    )
}

/// The question whether a corrected row is a saved result names those results, so it is a read of them. The audit
/// keeps their sources, not the `question`.
async fn audit_question(
    conn: &mut PgConnection,
    principal: &Principal,
    id: Uuid,
    profile: Uuid,
    asked: &ApiError,
) -> R<()> {
    let named = asked.extra.get("result_ids").and_then(Value::as_array);
    let results: Vec<Uuid> = named
        .into_iter()
        .flatten()
        .filter_map(|id| id.as_str()?.parse().ok())
        .collect();
    let sources = sources_of(&mut *conn, &results).await?;
    audit(conn, principal, id, profile, "archive_match", results.len(), sources).await
}

async fn approve(
    State(rt): State<Runtime>,
    Caller(principal): Caller,
    Path(id): Path<Uuid>,
    Json(decision): Json<Decision>,
) -> R<Response> {
    if decision.target.is_some() && decision.key.is_none() {
        return Err(Error::Invalid("A target needs the key of the archive row that cites it.".into()).into());
    }
    if let Some(edits) = &decision.edits
        && (decision.key.is_none()
            || decision.target.is_some()
            || edits
                .keys()
                .any(|key| !["value_num", "unit_ucum", "loinc", "alias_group"].contains(&key.as_str())))
    {
        return Err(Error::Invalid("Select one archive row and edit its value, unit, LOINC or group.".into()).into());
    }
    if decision.separate_for.is_some() && decision.edits.is_none() {
        return Err(Error::Invalid("Only one edited archive row can be saved as a separate result.".into()).into());
    }
    let user = principal
        .user_id
        .ok_or_else(|| Error::NotFound("Archive review is unavailable.".into()))?;
    let mut tx = rt.pool.begin().await?;
    let (doc, perm) = review_document(&mut tx, &principal, id, true).await?;
    refuse_page_of(&principal, decision.shown.as_ref())?;
    let preview = entries(&mut tx, &rt, &doc, &perm, id, true).await?;
    if version(&preview)? != decision.version {
        return Err(Error::Review("The archive preview changed. Refresh it before approving.".into()).into());
    }
    if decision.key.is_none() {
        recheck_exact(&mut tx, &perm, &doc, &preview.entries).await?;
    }
    let mut n = 0;
    let mut citations = Vec::new();
    let mut src_ids = Vec::new();
    for entry in preview.entries {
        let is_selected = decision.key.as_deref() == Some(entry.key.as_str());
        if let Some(edits) = &decision.edits {
            if is_selected
                && entry.can_edit
                && decision.target.is_none()
                && let Some(item) = entry.pdf
            {
                let edits = Value::Object(edits.clone());
                let answer = ArchiveAnswer {
                    version: &decision.version,
                    separate_for: decision.separate_for.as_deref(),
                };
                let mut saving = sqlx::Connection::begin(&mut *tx).await?;
                let saved =
                    save_pdf_reading(&mut saving, item.id, user, Some(&edits), Some(answer), &mut src_ids).await;
                match saved {
                    Ok(()) => saving.commit().await?,
                    Err(Fail::Api(asked)) if asked.code == review::RESULT_MAY_BE_SAVED => {
                        // nothing of the accept stays, only the record of what the answer shows
                        saving.rollback().await?;
                        audit_question(&mut tx, &principal, id, perm.profile.id, &asked).await?;
                        tx.commit().await?;
                        return Err(Fail::Api(asked));
                    }
                    Err(other) => return Err(other),
                }
                n += 1;
            }
            continue;
        }
        let target = match (decision.key.as_ref(), decision.target) {
            (None, None) if entry.outcome == Outcome::Exact => Some(entry.matches[0].id),
            (Some(_), Some(target)) if is_selected && entry.can_link(target) => Some(target),
            (Some(_), None) if is_selected && entry.outcome == Outcome::Linked && entry.pdf.is_some() => {
                // An already cited PDF row can be closed with the original version as its result.
                entry.matches.first().map(|fact| fact.id)
            }
            (Some(_), None) if is_selected && entry.outcome == Outcome::Unmatched && entry.pdf.is_some() => {
                if let Some(item) = &entry.pdf
                    && perm.may_read_sensitive("read:labs")
                {
                    let observation = ObservationIn::from_json(item.payload["observation"].clone())?;
                    ownhealth_core::dedup::lock_manual_entry(&mut tx, perm.profile.id, &observation.alias_group)
                        .await?;
                    let lab = Lab::from_pdf(&observation, PrintedTiming::of_payload(&item.payload));
                    let input = ComparisonInput {
                        kind: RecordKind::Observation,
                        lab: Some(&lab),
                        provider: doc.row["provider_name"].as_str(),
                        fields: None,
                        record_id: None,
                        source: None,
                    };
                    if archive::compare(&mut tx, &perm, input).await?.outcome != Outcome::Unmatched {
                        return Err(Error::Review("The saved records changed. Refresh the preview.".into()).into());
                    }
                    // compared just above
                    save_pdf_reading(&mut tx, item.id, user, None, None, &mut src_ids).await?;
                    n += 1;
                }
                continue;
            }
            _ => None,
        };
        let (Some(target), Some(kind)) = (target, entry.kind) else {
            continue;
        };
        if let Some(item) = entry.pdf {
            if let Some(src) = review::accept_archive_link(&mut tx, &perm, &item, user, target).await? {
                src_ids.push(src);
            }
            n += 1;
        } else if let (Some(page), Some(locator), Some(line)) = (entry.source_page, entry.locator, entry.line) {
            let source = archive::manifest_citation(perm.profile.id, user, &page, &locator, &doc.blob_sha256, line);
            citations.push((kind, target, source));
        }
    }
    if decision.key.is_some() && n == 0 && citations.is_empty() {
        return Err(Error::Review("This source row cannot be approved with that selection.".into()).into());
    }
    let linked = archive::link_many(&mut tx, Some(&perm), citations).await?;
    n += linked.len();
    src_ids.extend(linked);
    audit(&mut tx, &principal, id, perm.profile.id, "archive_approve", n, src_ids).await?;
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
        Vec::new(),
    )
    .await?;
    tx.commit().await?;
    Ok(response(json!({"facts": facts})))
}
