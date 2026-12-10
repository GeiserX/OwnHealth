//! Lane I: `api/review.py`. The review queue the split view works from.
//!
//! ```text
//! GET  /api/review                     ?status=open&profile=&kind=&document_id=&limit=100&offset=0
//! GET  /api/review/{id}
//! GET  /api/review/{id}/family-preview ?ancestor_id=
//! POST /api/review/{id}/accept         {"edits": {...} | null}
//! POST /api/review/{id}/reject         {"reason": "..."}
//! POST /api/review/{id}/reopen
//! POST /api/review/{id}/dismiss        optional {"reason": "..."}
//! POST /api/review/bulk-accept         {"document_id": uuid, "min_row_conf": 0.0}
//! ```
//!
//! An item on a profile the caller cannot review, whose held values the caller's scopes would not
//! show, or whose document the caller could not open (a pull's grouped item), answers 404 like an
//! unknown id. So does a sync-gap alert on a profile the caller does not manage. A `document_id`
//! filter on a document the caller cannot read lists nothing, as one on an unknown document does.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use ownhealth_core::access::{Permission, Principal, accessible_profiles, effective_permission};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::family::intake;
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_core::{Error, Runtime};
use ownhealth_mcp::review_shown::{
    SOURCE_GAP, Scan, count_shown_by_kind, gap_review_profiles, household_item_shows, imaging_review_profiles,
    opens_document, opens_review_documents, shows_household_items, visible,
};
pub(super) use ownhealth_mcp::review_shown::{count_shown, count_shown_on_profile, shown_per_document};
use serde_json::{Map, Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::Caller;
use crate::error::ApiError;
use crate::routes::auth::{Fail, R};
use crate::validate::{Errors, Params, body_str, json_object, param, pydantic_datetimes, uuid_path};

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/review", get(list))
        .route("/review/bulk-accept", post(bulk_accept))
        .route("/review/{item_id}", get(get_one))
        .route("/review/{item_id}/family-preview", get(family_preview))
        .route("/review/{item_id}/accept", post(accept))
        .route("/review/{item_id}/reject", post(reject))
        .route("/review/{item_id}/reopen", post(reopen))
        .route("/review/{item_id}/dismiss", post(dismiss))
}

const OUT_KEYS: [&str; 17] = [
    "id",
    "kind",
    "profile_id",
    "status",
    "reasons",
    "document_id",
    "candidate_row_id",
    "observation_id",
    "payload",
    "row_conf",
    "proposed_by_token",
    "context_src_ids",
    "decided_by",
    "decided_at",
    "decision_reason",
    "result_ids",
    "created_at",
];

fn item_out(item: &ReviewItem) -> R<Value> {
    let full = serde_json::to_value(item).map_err(Error::from)?;
    let mut out = Map::new();
    for k in OUT_KEYS {
        out.insert(k.into(), full.get(k).cloned().unwrap_or(Value::Null));
    }
    if item.kind == ownhealth_core::review::MCP_CHANGE_KIND
        && let Some(payload) = out.get_mut("payload").and_then(Value::as_object_mut)
    {
        payload.shift_remove(ownhealth_mcp::tools::change::RECORD_SOURCE_ACCESS_FIELD);
    }
    if let Some(src) = out
        .get_mut("payload")
        .and_then(|payload| payload.get_mut("src"))
        .and_then(Value::as_object_mut)
    {
        src.shift_remove("fhir_bundle_key");
    }
    // a shared-relative item never names a target: the preview lists the ones the reader sees, and
    // what an approval wrote shows only in that approval's own answer (round 2, finding 2)
    if let Some(payload) = out.get_mut("payload") {
        intake::public_payload(&item.kind, payload);
    }
    if intake::is_family_kind(&item.kind) {
        out.insert("result_ids".into(), Value::Null);
    }
    // v0.2: the documents the proposing token read before the proposal; only on items that have them,
    // so the 0.2.0 item shape is unchanged everywhere else
    if let Some(docs) = full.get("context_documents").filter(|v| !v.is_null()) {
        out.insert("context_documents".into(), docs.clone());
    }
    Ok(Value::Object(out))
}

/// The caller's permission on the profile document `doc` is on now and the scope it needs, when the
/// caller may read it there; None for an unknown document, one with no profile, or one the caller
/// cannot read. The rule `GET /api/jobs` applies to a document's job.
async fn document_reader<'p>(
    conn: &mut PgConnection,
    perms: &'p [Permission],
    doc: Uuid,
) -> R<Option<(&'p Permission, &'static str)>> {
    Ok(
        match ownhealth_core::documents::document_profile_scope(conn, doc).await? {
            Some((Some(profile), scope)) => perms
                .iter()
                .find(|p| p.profile.id == profile && p.has(scope))
                .map(|p| (p, scope)),
            _ => None,
        },
    )
}

/// A household item (no profile) or a failed job can name a document the caller cannot read: one of
/// another profile, one that moved, or one whose scope the caller lacks (a lab report without
/// read:labs). Its `document_id`, and what its job wrote about that document (the error, the document
/// id the job was given), go out only to a caller who may read the document on the profile it is on
/// now, as `GET /api/jobs` decides for the job itself.
async fn hide_unread_document(
    conn: &mut PgConnection,
    perms: &[Permission],
    item: &ReviewItem,
    out: &mut Value,
) -> R<()> {
    let Some(doc) = item.document_id else {
        return Ok(());
    };
    if item.profile_id.is_some() && item.kind != "job_failed" {
        return Ok(());
    }
    match document_reader(conn, perms, doc).await? {
        Some((perm, scope)) => perm.record_read(&[scope]),
        None => {
            out["document_id"] = Value::Null;
            if let Some(payload) = out.get_mut("payload").and_then(Value::as_object_mut) {
                payload.shift_remove("error");
                payload.shift_remove("payload_document_id");
            }
        }
    }
    Ok(())
}

fn no_item() -> Fail {
    Fail::Api(ApiError::new(
        StatusCode::NOT_FOUND,
        "not_found",
        "No such review item.",
    ))
}

fn cannot_review(perm: &Permission) -> Fail {
    Error::access_denied(
        "forbidden",
        format!("The role {} cannot review on this profile.", perm.role),
    )
    .into()
}

async fn review_permission(conn: &mut PgConnection, principal: &Principal, profile_id: Uuid) -> R<Permission> {
    let perm = profile_permission(conn, principal, profile_id).await?;
    if !perm.can("review") {
        return Err(cannot_review(&perm));
    }
    Ok(perm)
}

/// The caller's permission on `profile_id`, with no role check: an item checks what it shows first,
/// so a hidden item answers as a missing one whatever the caller's role (#305 review round 2,
/// finding 8).
async fn profile_permission(conn: &mut PgConnection, principal: &Principal, profile_id: Uuid) -> R<Permission> {
    match effective_permission(conn, principal, profile_id).await {
        Ok(p) => Ok(p),
        Err(Error::AccessDenied { .. }) => Err(no_item()),
        Err(e) => Err(e.into()),
    }
}

/// Whether `item` shows to `perm`: its own content, then the files behind it.
async fn shows(conn: &mut PgConnection, item: &ReviewItem, perm: &Permission, allow_detach_receipt: bool) -> R<bool> {
    Ok(visible(item, perm) && opens_review_documents(conn, item, perm, allow_detach_receipt).await?)
}

#[derive(Clone, Copy)]
enum ReviewAccess {
    Read,
    Change,
    Accept,
}

/// Mutations need visibility on the caller's own grant because emergency access only reads.
async fn check(
    conn: &mut PgConnection,
    principal: &Principal,
    item: Option<ReviewItem>,
    access: ReviewAccess,
) -> R<ReviewItem> {
    let item = item.ok_or_else(no_item)?;
    let Some(profile_id) = item.profile_id else {
        if item.kind == ownhealth_imaging::import::REVIEW_KIND
            || item.household_id != principal.household_id
            || !household_item_shows(
                &item,
                shows_household_items(&accessible_profiles(&mut *conn, principal).await?),
            )
        {
            return Err(no_item());
        }
        return Ok(item);
    };
    // a shared-relative item checks what it shows before the role: a hidden one and a missing one
    // answer alike (#305 review round 2, finding 8); other kinds keep the role's 403 first
    let perm = profile_permission(conn, principal, profile_id).await?;
    let allow_detach_receipt = !matches!(access, ReviewAccess::Change);
    let family = intake::is_family_kind(&item.kind);
    if family && !perm.can("review") && !shows(conn, &item, &perm, allow_detach_receipt).await? {
        return Err(no_item());
    }
    if !perm.can("review") {
        return Err(cannot_review(&perm));
    }
    if !shows(conn, &item, &perm, allow_detach_receipt).await? {
        return Err(no_item());
    }
    let own = perm.own_only();
    if !matches!(access, ReviewAccess::Read) {
        if !visible(&item, &own) || !opens_review_documents(conn, &item, &own, allow_detach_receipt).await? {
            return Err(Error::access_denied(
                "break_glass",
                "Emergency access only reads; this item needs your own grant.",
            )
            .into());
        }
    } else if !visible(&item, &own) {
        perm.read_scopes();
    }
    Ok(item)
}

/// Whether `item` asks to approve a staged upload, which `import_transfer::approve` checks itself.
fn is_transfer(item: &ReviewItem) -> bool {
    item.kind == review::MCP_CHANGE_KIND
        && item.ref_table.as_deref() == Some(ownhealth_core::documents::import_transfer::REF_TABLE)
}

/// The caller's right to accept `item`, checked before its household history head is locked, for
/// every kind: a caller without it gets the answer an unknown id gets (or the role's 403 the route
/// gives anyway) at once, never after a wait behind another writer that would tell the item exists
/// (#305 review round 3, finding 1). The history lock takes the proof this returns, so no kind
/// reaches the head unchecked. Every check runs again under the locks.
async fn clear<'a>(conn: &mut PgConnection, principal: &Principal, item: &'a ReviewItem) -> R<review::Cleared<'a>> {
    if is_transfer(item) {
        // what `import_transfer::approve` asks, read without its locks: anyone it refuses gets a 404
        let profile_id = item.profile_id.ok_or_else(no_item)?;
        let perm = profile_permission(conn, principal, profile_id).await?.own_only();
        if principal.token_id.is_some()
            || !perm.can("review")
            || !perm.can("import")
            || !review::shows_mcp_change(item, &perm)
        {
            return Err(no_item());
        }
    } else if check(conn, principal, Some(item.clone()), ReviewAccess::Accept)
        .await
        .is_err()
    {
        // the check reads files a writer may hold and change, and `item` is from before it waited:
        // a writer that committed meanwhile (an approval of the same item) leaves a mix of before
        // and after, so the answer comes from the item as it is now
        let now = review::get_item(&mut *conn, item.id).await?;
        check(conn, principal, now, ReviewAccess::Accept).await?;
    }
    Ok(review::Cleared::checked(item))
}

/// The document a decision reads rows from, when the caller may change it: `action` on its profile and
/// the document's scope on the caller's own grant, since emergency access only reads. A single accept
/// and a bulk accept both check it, so neither takes a row from a document the other refuses.
async fn changeable_document(
    conn: &mut PgConnection,
    principal: &Principal,
    document_id: Uuid,
    action: &str,
    refused: &str,
) -> R<super::documents::Doc> {
    let doc = super::documents::visible_document(conn, principal, document_id, None, false).await?;
    doc.may_change(action, refused)?;
    Ok(doc)
}

fn review_audit(principal: &Principal, action: &str) -> AuditEvent {
    let mut e = AuditEvent::new(principal.actor_kind(), "ui", action);
    e.actor_id = principal.user_id;
    e.token_id = principal.token_id;
    e.tool = Some("review".into());
    e.resource_type = Some("review_item".into());
    e
}

async fn audit(conn: &mut PgConnection, principal: &Principal, item: &ReviewItem, action: &str) -> R<()> {
    let mut e = review_audit(principal, action);
    e.profile_id = item.profile_id;
    e.resource_ids = Some(vec![item.id.to_string()]);
    write_audit(conn, &e).await?;
    Ok(())
}

async fn list(State(rt): State<Runtime>, caller: Caller, Query(q): Query<Params>) -> R<Json<Value>> {
    let principal = &caller.0;
    let mut e = Errors::new();
    let limit = e.int("query", &q, "limit", 100, Some(0), Some(500));
    let offset = e.int("query", &q, "offset", 0, Some(0), None);
    let document_id = param(&q, "document_id").and_then(|d| e.uuid("query", "document_id", d));
    e.done()?;
    let status = param(&q, "status").unwrap_or("open");
    let profile = param(&q, "profile").filter(|p| !p.is_empty());
    let kind = param(&q, "kind").filter(|k| !k.is_empty());

    let mut tx = rt.pool.begin().await?;
    let perms = accessible_profiles(&mut tx, principal).await?;
    let pids: Vec<Uuid> = perms
        .iter()
        .filter(|p| p.can("review") && profile.is_none_or(|slug| p.profile.slug == slug))
        .map(|p| p.profile.id)
        .collect();
    let imaging_profiles = imaging_review_profiles(&perms);
    let gap_profiles = gap_review_profiles(&perms);
    let by_profile: HashMap<Uuid, &Permission> = perms.iter().map(|p| (p.profile.id, p)).collect();
    let counted: Vec<&Permission> = pids.iter().filter_map(|pid| by_profile.get(pid).copied()).collect();
    // a filter on a document the caller cannot read finds what one on a missing document finds:
    // nothing, so the answer does not tell whether an item names it
    let filter_readable = match document_id {
        Some(d) => document_reader(&mut tx, &perms, d).await?.is_some(),
        None => true,
    };
    // A page holds only items the caller sees: the query is read in batches, `offset` skips visible
    // items only, and reading stops once the page is full or the query has no more rows.
    let mut shown: Vec<ReviewItem> = Vec::new();
    let mut skipped = 0;
    let kinds = [
        (ownhealth_imaging::import::REVIEW_KIND, imaging_profiles.as_slice()),
        (SOURCE_GAP, gap_profiles.as_slice()),
    ];
    let mut scan = Scan::new(
        ItemQuery {
            household_id: principal.household_id,
            profile_ids: Some(pids.clone()),
            status: Some(status.to_string()).filter(|s| !s.is_empty()),
            kind: kind.map(str::to_string),
            document_id,
            ..ItemQuery::default()
        },
        &kinds,
    );
    while filter_readable && (shown.len() as i64) < limit {
        let batch = scan.next(&mut tx).await?;
        if batch.is_empty() {
            break;
        }
        for i in batch {
            if (shown.len() as i64) >= limit {
                break;
            }
            let show = match i.profile_id {
                None => household_item_shows(&i, shows_household_items(counted.iter().copied())),
                Some(pid) => match by_profile.get(&pid) {
                    Some(p) => visible(&i, p) && opens_document(&mut tx, &i, p).await?,
                    None => false,
                },
            };
            if !show {
                continue;
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            if let Some(p) = i.profile_id.and_then(|pid| by_profile.get(&pid))
                && !visible(&i, &p.own_only())
            {
                p.read_scopes();
            }
            shown.push(i);
        }
    }
    let household = principal.household_id.unwrap_or_default();
    // per kind for the Import & review cards, which would otherwise count only this page
    let open_by_kind = count_shown_by_kind(&mut tx, household, &counted).await?;
    let open: i64 = open_by_kind.values().sum();
    let mut audit = review_audit(principal, "read");
    if let [profile_id] = pids.as_slice() {
        audit.profile_id = Some(*profile_id);
    }
    audit.resource_ids = Some(shown.iter().map(|item| item.id.to_string()).collect());
    audit.rows_out = i32::try_from(shown.len()).ok();
    write_audit(&mut tx, &audit).await?;
    // `-> dict`: pydantic's JSON mode writes the datetimes with `Z` (GET /review/{id} did not)
    let mut out = Vec::with_capacity(shown.len());
    for i in &shown {
        let mut v = item_out(i)?;
        pydantic_datetimes(&mut v, &["decided_at", "created_at"]);
        hide_unread_document(&mut tx, &perms, i, &mut v).await?;
        out.push(v);
    }
    tx.commit().await?;
    // no count of the items left out: it would tell the caller that hidden items exist
    Ok(Json(json!({
        "items": out,
        "open": open,
        "open_by_kind": open_by_kind,
    })))
}

async fn get_one(State(rt): State<Runtime>, caller: Caller, Path(item_id): Path<String>) -> R<Json<Value>> {
    let item_id = uuid_path("item_id", &item_id)?;
    let mut tx = rt.pool.begin().await?;
    let found = review::get_item(&mut tx, item_id).await?;
    let open_detach = found.as_ref().is_some_and(|item| {
        item.kind == review::MCP_CHANGE_KIND
            && item.status == "open"
            && item.payload.pointer("/draft/fields/detach_document_ids").is_some()
    });
    let item = match check(&mut tx, &caller.0, found, ReviewAccess::Read).await {
        Err(Fail::Api(error)) if open_detach && error.status == StatusCode::NOT_FOUND => {
            // Approval revokes evidence in the same commit that changes the status. Recheck the
            // accepted receipt if the document check saw that commit after our first item read.
            let accepted = review::get_item(&mut tx, item_id)
                .await?
                .filter(|item| item.status == "accepted");
            check(&mut tx, &caller.0, accepted, ReviewAccess::Read).await?
        }
        result => result?,
    };
    audit(&mut tx, &caller.0, &item, "read").await?;
    let mut out = item_out(&item)?;
    if item.document_id.is_some() {
        let perms = accessible_profiles(&mut tx, &caller.0).await?;
        hide_unread_document(&mut tx, &perms, &item, &mut out).await?;
    }
    tx.commit().await?;
    Ok(Json(out))
}

/// The fields a `family_link` or `family_change` item would change on its shared relative, with the
/// current and incoming values and the digest an approval sends back, or the values a
/// `family_conflict` item asks to choose between (#305).
/// `ancestor_id` previews one of the item's candidates instead of its suggestion.
async fn family_preview(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(item_id): Path<String>,
    Query(q): Query<Params>,
) -> R<Json<Value>> {
    let item_id = uuid_path("item_id", &item_id)?;
    let mut e = Errors::new();
    let chosen = param(&q, "ancestor_id")
        .filter(|a| !a.is_empty())
        .and_then(|a| e.uuid("query", "ancestor_id", a));
    e.done()?;
    let mut tx = rt.pool.begin().await?;
    let found = review::get_item(&mut tx, item_id).await?;
    let item = check(&mut tx, &caller.0, found, ReviewAccess::Change).await?;
    let user = caller.0.user_id.unwrap_or_default();
    let preview = match item.kind.as_str() {
        intake::LINK | intake::CHANGE | intake::ADOPT => intake::preview(&mut tx, &item, user, chosen).await?,
        intake::CONFLICT => intake::preview_conflict(&mut tx, &item, user).await?,
        _ => return Err(no_item()),
    };
    audit(&mut tx, &caller.0, &item, "read").await?;
    tx.commit().await?;
    Ok(Json(preview))
}

async fn accept(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(item_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> R<Json<Value>> {
    let principal = &caller.0;
    let item_id = uuid_path("item_id", &item_id)?;
    let body = json_object(&headers, &bytes, true)?.unwrap_or_default();
    let edits: Option<Value> = match body.get("edits") {
        None | Some(Value::Null) => None,
        Some(v @ Value::Object(_)) => Some(v.clone()),
        Some(other) => {
            let mut e = Errors::new();
            e.push(
                "dict_type",
                vec![json!("body"), json!("edits")],
                "Input should be a valid dictionary",
                other.clone(),
                None,
            );
            e.done()?;
            None
        }
    };
    let mut tx = rt.pool.begin().await?;
    let found = review::get_item(&mut tx, item_id).await?;
    // the history head before every profile and document lock below (#305 review, finding 9), and
    // the caller's right to the item before the head, whatever its kind (round 3, finding 1)
    if let Some(item) = &found {
        let cleared = clear(&mut tx, principal, item).await?;
        // a move needs import on the file's profile and on the destination: a caller without it is
        // refused before waiting on the head; the same checks run again under the locks below, for
        // a move that commits meanwhile (#305 review round 4)
        if item.kind == "document_identity"
            && let Some(d) = item.document_id
        {
            let owner: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
                .bind(d)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
            if owner.is_some() {
                changeable_document(&mut tx, principal, d, "import", "import on this profile").await?;
            }
            if let Ok(Some(target)) = ownhealth_ingest_pdf::identity_destination(item, edits.as_ref()) {
                caller
                    .require(&mut tx, &target.to_string(), None, Some("import"))
                    .await?;
            }
        }
        review::lock_family_history(&mut tx, &cleared).await?;
    }
    let mut found = if let Some(item) = &found
        && item.kind == "agent_proposal"
    {
        // Reject callers without profile access before they wait for a retry's row lock.
        if let Some(profile_id) = item.profile_id {
            review_permission(&mut tx, principal, profile_id).await?;
            // Profile deletion locks the profile before it deletes the profile's review items. Take
            // the shared profile lock acceptance needs before the proposal row, in the same order.
            if ownhealth_core::access::lock_profile_for_share(&mut tx, profile_id).await? {
                // A retry can refresh the payload and document. Check both against the locked version.
                review::get_item_for_update(&mut tx, item_id)
                    .await?
                    .filter(|locked| locked.profile_id == Some(profile_id))
            } else {
                None
            }
        } else {
            review::get_item_for_update(&mut tx, item_id).await?
        }
    } else {
        found
    };
    // accepting a document_identity item moves its document: lock the profile (if assigned) before
    // the document row to match delete_profile's profile-before-document order, then lock the
    // document row as the assign route does so a move running at the same time commits before this
    // one reads the owner
    let mut source_document = None;
    let mut locked_destination = None;
    if let Some(item) = &found
        && item.kind == "document_identity"
        && let Some(d) = item.document_id
    {
        let item_profile = item.profile_id;
        // Use the valid destination for lock ordering. Return validation errors after access checks.
        let destination = ownhealth_ingest_pdf::identity_destination(item, edits.as_ref())
            .ok()
            .flatten();
        use ownhealth_ingest_structured::retract::{imports_family_members, try_lock_export_document};
        let document_hint = async |conn: &mut PgConnection| {
            sqlx::query_as::<_, (Option<Uuid>, String, bool)>(
                "select profile_id, mime, flags ? 'shc' from document where id = $1",
            )
            .bind(d)
            .fetch_optional(conn)
            .await
        };
        let mut hint = document_hint(&mut tx).await?;
        let mut attempts = 0usize;
        loop {
            let doc_owner_hint = hint.as_ref().and_then(|row| row.0);
            let family_import = hint.as_ref().is_some_and(|row| imports_family_members(&row.1, row.2));
            let mut profiles: Vec<Uuid> = [item_profile, doc_owner_hint, destination]
                .into_iter()
                .flatten()
                .collect();
            profiles.sort_unstable();
            profiles.dedup();
            let mut sp = tx.begin().await?;
            let mut missing_item_profile = false;
            let mut missing_doc_owner = false;
            let mut grant_locked = false;
            for pid in profiles {
                let profile_exists = if (Some(pid) == doc_owner_hint || Some(pid) == destination) && family_import {
                    // Moving a FHIR document can retract family members on the source profile, and
                    // add a shared relative's endpoint on the destination (round 2, finding 6).
                    ownhealth_core::access::lock_profile_for_update(&mut sp, pid).await?
                } else {
                    ownhealth_core::access::lock_profile_for_share(&mut sp, pid).await?
                };
                if !profile_exists {
                    if Some(pid) == item_profile {
                        missing_item_profile = true;
                        break;
                    }
                    if Some(pid) == doc_owner_hint {
                        missing_doc_owner = true;
                        break;
                    }
                    continue;
                }
                if let Some(uid) = principal.user_id {
                    // Lock the caller's grant row FOR SHARE in the same ascending profile order
                    // so a concurrent grant revoke/downgrade serializes with approval before the
                    // document row is locked.
                    let grant =
                        sqlx::query("select 1 from profile_grant where profile_id = $1 and user_id = $2 for share")
                            .bind(pid)
                            .bind(uid)
                            .fetch_optional(&mut *sp)
                            .await?;
                    if Some(pid) == destination {
                        grant_locked = grant.is_some();
                    }
                }
            }
            if missing_item_profile {
                sp.rollback().await?;
                found = None;
                break;
            }
            if missing_doc_owner || !try_lock_export_document(&mut sp, d, doc_owner_hint, family_import).await? {
                sp.rollback().await?;
                attempts += 1;
                if attempts >= ownhealth_ingest_structured::jobs::MAX_REASSIGN_RETRIES {
                    return Err(Error::Lifecycle(format!(
                        "document {d} was reassigned repeatedly during review approval"
                    ))
                    .into());
                }
                hint = document_hint(&mut tx).await?;
                continue;
            }
            if doc_owner_hint.is_some() {
                source_document = Some(d);
            }
            locked_destination = destination.filter(|_| grant_locked);
            sp.commit().await?;
            break;
        }
    }
    use ownhealth_core::documents::import_transfer;
    let is_mcp_change = found.as_ref().is_some_and(|item| item.kind == review::MCP_CHANGE_KIND);
    let is_transfer = found.as_ref().is_some_and(is_transfer);
    // Lock the profile (in the mode the mutation needs) and then the proposal row before running
    // the approval-specific document check, so overlapping approvals read the committed status and
    // preserve the detach receipt without deadlocking against profile deletion.
    let found = if is_mcp_change && !is_transfer {
        let profile_missing = if let Some(profile_id) = found.as_ref().and_then(|item| item.profile_id) {
            !ownhealth_core::access::lock_profile_for_update(&mut tx, profile_id).await?
        } else {
            false
        };
        if profile_missing {
            None
        } else {
            match review::lock_mcp_change(&mut tx, item_id).await {
                Ok(item) => Some(item),
                Err(Error::NotFound(_)) => None,
                Err(err) => return Err(err.into()),
            }
        }
    } else if let Some(profile_id) = found.as_ref().and_then(review::family_approval_profile) {
        let profile_exists = ownhealth_core::access::lock_profile_for_update(&mut tx, profile_id).await?;
        if profile_exists {
            review::get_item(&mut tx, item_id).await?
        } else {
            None
        }
    } else {
        found
    };
    let item = if is_transfer {
        found.ok_or_else(no_item)?
    } else {
        check(&mut tx, principal, found, ReviewAccess::Accept).await?
    };
    if item.kind == review::MCP_CHANGE_KIND {
        let mut apply = (*tx).begin().await?;
        let result = if is_transfer {
            import_transfer::approve(&mut apply, &rt.blobs, principal, item_id, edits.as_ref())
                .await
                .map_err(ownhealth_mcp::tools::Fail::Core)
        } else {
            ownhealth_mcp::tools::change::accept_queued(&mut apply, &rt, principal, item_id, edits.as_ref()).await
        };
        let created = match result {
            Ok(ids) => {
                apply.commit().await?;
                ids
            }
            Err(error) => {
                apply.rollback().await?;
                if is_transfer && matches!(error, ownhealth_mcp::tools::Fail::Core(Error::NotFound(_))) {
                    return Err(no_item());
                }
                let mut event = review_audit(principal, "mcp_change_accept_conflict");
                event.profile_id = item.profile_id;
                event.resource_type = Some("proposal".into());
                event.resource_ids = Some(vec![item_id.to_string()]);
                event.result_kind = Some("denied".into());
                write_audit(&mut tx, &event).await?;
                tx.commit().await?;
                return Err(change_error(error));
            }
        };
        tx.commit().await?;
        return Ok(Json(
            json!({"id": item_id, "status": "accepted", "result_ids": created}),
        ));
    }
    if item.kind != "document_identity"
        && let Some(d) = item.document_id
    {
        // rows read from a document: the same check as a bulk accept of that document
        changeable_document(&mut tx, principal, d, "review", "review on this profile").await?;
    }
    if item.kind == "document_identity" {
        if let Some(d) = source_document {
            changeable_document(&mut tx, principal, d, "import", "import on this profile").await?;
        }
        if let Some(target) = ownhealth_ingest_pdf::identity_destination(&item, edits.as_ref())? {
            caller
                .require(&mut tx, &target.to_string(), None, Some("import"))
                .await?;
            if locked_destination != Some(target) {
                return Err(Error::access_denied("profile_not_granted", "This profile is unavailable.").into());
            }
        }
    }
    // a document_identity accept moves the document, its files with it (ingest-pdf assign_document)
    let created = review::accept_with(
        &mut tx,
        &rt.blobs,
        item_id,
        principal.user_id.unwrap_or_default(),
        edits.as_ref(),
    )
    .await?;
    audit(&mut tx, principal, &item, "review_accept").await?;
    let mut out = json!({"id": item_id, "status": "accepted", "result_ids": created});
    if item.kind == intake::ADOPT {
        // the parent links the adoption dropped because they would close a cycle (#328 review round 5)
        let dropped: Option<Value> = sqlx::query_scalar("select payload->$2 from review_item where id = $1")
            .bind(item_id)
            .bind(intake::DROPPED_EDGES)
            .fetch_one(&mut *tx)
            .await?;
        out[intake::DROPPED_EDGES] = dropped.unwrap_or_else(|| json!([]));
    }
    tx.commit().await?;
    Ok(Json(out))
}

fn change_error(error: ownhealth_mcp::tools::Fail) -> Fail {
    match error {
        ownhealth_mcp::tools::Fail::Tool(error) => {
            let status = if error.code == "bad_input" {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::CONFLICT
            };
            ApiError::new(status, &error.code, error.message).into()
        }
        ownhealth_mcp::tools::Fail::Core(error) => error.into(),
    }
}

async fn reject(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(item_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> R<Json<Value>> {
    let principal = &caller.0;
    let item_id = uuid_path("item_id", &item_id)?;
    let body = json_object(&headers, &bytes, true)?.unwrap_or_default();
    let mut e = Errors::new();
    let reason = body_str(&mut e, &body, "reason");
    e.done()?;
    let reason = reason.unwrap_or_default();
    let mut tx = rt.pool.begin().await?;
    let found = review::get_item(&mut tx, item_id).await?;
    let item = check(&mut tx, principal, found, ReviewAccess::Change).await?;
    review::reject(&mut tx, item_id, principal.user_id.unwrap_or_default(), &reason).await?;
    audit(&mut tx, principal, &item, "review_reject").await?;
    let removed = settle_upload(&mut tx, principal, &item).await?;
    tx.commit().await?;
    Ok(Json(closed(item_id, "rejected", removed)))
}

async fn reopen(State(rt): State<Runtime>, caller: Caller, Path(item_id): Path<String>) -> R<Json<Value>> {
    let principal = &caller.0;
    let item_id = uuid_path("item_id", &item_id)?;
    let mut tx = rt.pool.begin().await?;
    let found = review::get_item(&mut tx, item_id).await?;
    let item = check(&mut tx, principal, found, ReviewAccess::Change).await?;
    review::reopen(&mut tx, item_id, principal.user_id.unwrap_or_default()).await?;
    audit(&mut tx, principal, &item, "review_reopen").await?;
    tx.commit().await?;
    Ok(Json(json!({"id": item_id, "status": "open"})))
}

async fn dismiss(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(item_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> R<Json<Value>> {
    let principal = &caller.0;
    let item_id = uuid_path("item_id", &item_id)?;
    let reason = match json_object(&headers, &bytes, false)? {
        None => None,
        Some(body) => {
            let mut e = Errors::new();
            let r = body_str(&mut e, &body, "reason");
            e.done()?;
            r
        }
    };
    let mut tx = rt.pool.begin().await?;
    let found = review::get_item(&mut tx, item_id).await?;
    let item = check(&mut tx, principal, found, ReviewAccess::Change).await?;
    review::dismiss(
        &mut tx,
        item_id,
        principal.user_id.unwrap_or_default(),
        reason.as_deref(),
    )
    .await?;
    audit(&mut tx, principal, &item, "review_dismiss").await?;
    let removed = settle_upload(&mut tx, principal, &item).await?;
    tx.commit().await?;
    Ok(Json(closed(item_id, "dismissed", removed)))
}

/// After a reject or a dismiss: closing the last held study of an upload that put nothing on the
/// record removes the upload (`ownhealth_imaging::remove::settle`), with the audit row a
/// `DELETE /api/imaging/imports/{id}` writes. Closing needs `review` and `read:records` already
/// (`check`, `visible`); the person closed every study of the upload, so no `import` action is asked.
async fn settle_upload(conn: &mut PgConnection, principal: &Principal, item: &ReviewItem) -> R<bool> {
    if !ownhealth_imaging::remove::settle(&mut *conn, item).await? {
        return Ok(false);
    }
    let mut e = AuditEvent::new(principal.actor_kind(), "ui", crate::routes::imaging::REMOVE_ACTION);
    e.actor_id = principal.user_id;
    e.token_id = principal.token_id;
    e.tool = Some("review".into());
    e.profile_id = item.profile_id;
    e.resource_type = Some("imaging_import".into());
    e.resource_ids = item.ref_id.map(|id| vec![id.to_string()]);
    write_audit(conn, &e).await?;
    Ok(true)
}

/// The answer to a reject or a dismiss. Closing the last held study of an upload that put nothing on
/// the record removes the upload (`ownhealth_imaging::remove::settle`): `upload_removed` says so.
fn closed(item_id: Uuid, status: &str, upload_removed: bool) -> Value {
    let mut out = json!({"id": item_id, "status": status});
    if upload_removed {
        out["upload_removed"] = json!(true);
    }
    out
}

/// pydantic's lax float: a JSON number, or a string that parses as one.
fn body_float(e: &mut Errors, body: &Map<String, Value>, key: &str, default: f64) -> f64 {
    let loc = vec![json!("body"), json!(key)];
    match body.get(key) {
        None => default,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::String(s)) => match s.trim().parse::<f64>() {
            Ok(v) => v,
            Err(_) => {
                e.push(
                    "float_parsing",
                    loc,
                    "Input should be a valid number, unable to parse string as a number",
                    json!(s),
                    None,
                );
                default
            }
        },
        Some(other) => {
            e.push("float_type", loc, "Input should be a valid number", other.clone(), None);
            default
        }
    }
}

/// Retry a concurrent owner change with a fresh profile lock before taking the document again.
async fn lock_bulk_source(conn: &mut PgConnection, document: Uuid) -> R<Option<Uuid>> {
    for _ in 0..ownhealth_ingest_structured::jobs::MAX_REASSIGN_RETRIES {
        let mut attempt = conn.begin().await?;
        let hint: Option<Uuid> = sqlx::query_scalar::<_, Option<Uuid>>("select profile_id from document where id = $1")
            .bind(document)
            .fetch_optional(&mut *attempt)
            .await?
            .flatten();
        let Some(hint) = hint else {
            return Ok(None);
        };
        if ownhealth_core::access::lock_profile_for_share(&mut attempt, hint).await? {
            let locked: Option<Option<Uuid>> =
                sqlx::query_scalar("select profile_id from document where id = $1 for share")
                    .bind(document)
                    .fetch_optional(&mut *attempt)
                    .await?;
            match locked {
                Some(Some(owner)) if owner == hint => {
                    attempt.commit().await?;
                    return Ok(Some(owner));
                }
                None | Some(None) => return Ok(None),
                _ => {}
            }
        }
        attempt.rollback().await?;
    }
    Err(Error::Lifecycle(format!(
        "document {document} was reassigned repeatedly during bulk approval"
    ))
    .into())
}

async fn bulk_accept(State(rt): State<Runtime>, caller: Caller, headers: HeaderMap, bytes: Bytes) -> R<Json<Value>> {
    let principal = &caller.0;
    let body = json_object(&headers, &bytes, true)?.unwrap_or_default();
    let mut e = Errors::new();
    let document_id = match body.get("document_id") {
        None => {
            e.missing(vec![json!("body"), json!("document_id")], Value::Object(body.clone()));
            None
        }
        Some(Value::String(s)) => e.uuid("body", "document_id", s),
        Some(other) => {
            e.push(
                "uuid_type",
                vec![json!("body"), json!("document_id")],
                "UUID input should be a string, bytes or UUID object",
                other.clone(),
                None,
            );
            None
        }
    };
    let min_row_conf = body_float(&mut e, &body, "min_row_conf", 0.0);
    e.done()?;
    let document_id = document_id.unwrap_or_default();

    let mut tx = rt.pool.begin().await?;
    let profile_id = lock_bulk_source(&mut tx, document_id)
        .await?
        .ok_or_else(|| Fail::Api(ApiError::new(StatusCode::NOT_FOUND, "not_found", "No such document.")))?;
    let perm = effective_permission(&mut tx, principal, profile_id).await?;
    if !perm.can("review") {
        return Err(cannot_review(&perm));
    }
    let doc = changeable_document(&mut tx, principal, document_id, "review", "review on this profile").await?;
    let own = doc.perm.own_only();
    let items = review::bulk_candidates(&mut tx, document_id, min_row_conf).await?;
    let mut accepted = Vec::new();
    for item in items {
        if item.profile_id == Some(profile_id) && visible(&item, &own) {
            review::accept(&mut tx, item.id, principal.user_id.unwrap_or_default(), None).await?;
            accepted.push(item.id);
        }
    }
    let mut a = AuditEvent::new(principal.actor_kind(), "ui", "review_bulk_accept");
    a.actor_id = principal.user_id;
    a.tool = Some("review".into());
    a.profile_id = Some(profile_id);
    a.resource_type = Some("document".into());
    a.resource_ids = Some(vec![document_id.to_string()]);
    a.rows_out = Some(i32::try_from(accepted.len()).unwrap_or(i32::MAX));
    write_audit(&mut tx, &a).await?;
    tx.commit().await?;
    Ok(Json(json!({"accepted": accepted})))
}
