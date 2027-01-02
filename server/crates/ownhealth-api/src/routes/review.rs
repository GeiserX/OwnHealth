//! Lane I: `api/review.py`. The review queue the split view works from.
//!
//! ```text
//! GET  /api/review                     ?status=open&profile=&kind=&document_id=&limit=100&offset=0
//! GET  /api/review/{id}
//! GET  /api/review/{id}/family-preview ?ancestor_id=
//! POST /api/review/{id}/accept         {"edits": {...} | null, "kind": "candidate_row" | null,
//!                                       "day": "YYYY-MM-DD" | null, "seen": "v1:..."}
//!      A lab result's edits can carry "shown_range": {"ref_low", "ref_high", "printed_ref_range"}, the
//!      range the card showed. An edit of the range needs it when that is no longer the one first queued.
//!      409 without it then, and when the range has changed since the card. An edit on a card that hides
//!      the range replaces it whole, with or without "shown_range"
//!      409 `date_order_unanswered` while the row's date is only one reading of an unclear date order and
//!      the edits name no "effective_at", and 409 `collection_date_missing` while no date was read for it and the
//!      edits name none. A changed value (`amended_report`) replaces a result of its own day:
//!      409 on another day, as the edits name it or as the row holds it. When that result was only derived again
//!      and shows the caller the same, its newest version is replaced. 409 `earlier_result_changed` when it shows
//!      something else or a person corrected it, unless "seen" comes with it, and 409 `conflict` when it was withdrawn
//!      An update from the source (`candidate_row` with "supersedes") follows the same rule, but "seen" does not speak
//!      for the result it replaces: 409 `conflict` when that one changed. It is stored on its own when that result
//!      was withdrawn
//!      "kind" is the item's kind as the caller saw it. 409 `review_item_changed` when the item has another one
//!      now, and without it on a row that an answer about the date order moved (`amended_report` to
//!      `candidate_row` or back)
//!      "day" is the day of a `candidate_row` or `amended_report` as the caller saw it, the first ten characters of its
//!      `payload.observation.effective_at`. 409 `review_item_changed` when the row has another one now
//!      or, for null (the caller saw no day), when it has one. It is compared before the edits
//!      "seen" is the `seen` of the item as the caller read it, which an open `candidate_row`, `amended_report` or
//!      `agent_proposal` has (routes/review_seen.rs). 409 `review_item_changed` when the card shows something else
//!      now, and for any other value, null included. Without it nothing is compared. With it a changed value
//!      replaces the newest version of the earlier result, the one the card shows
//! POST /api/review/{id}/reject         {"reason": "..."}
//! POST /api/review/{id}/reopen         no body needed
//! POST /api/review/{id}/dismiss        optional {"reason": "..."}
//! POST /api/review/{id}/recheck        current FHIR Observation checks; no approval
//! POST /api/review/bulk-accept         {"document_id": uuid, "min_row_conf": 0.0, "collected_on": "YYYY-MM-DD" | null}
//! POST /api/review/date-order          {"document_id": uuid, "order": "day_first" | "month_first"}
//!      accept, reject, reopen, dismiss, bulk-accept and date-order also take "as": the id of the account the page shows
//!      (routes/review_page.rs). 409 `another_account` when somebody else is signed in now, and for any other value,
//!      null included. Without it nothing is compared
//!      accept also takes "alone": true for a `candidate_row` or `amended_report` that the caller takes as the only row
//!      of its report for that test and time. 409 `row_not_alone` when their own rights show them another open one now.
//!      Emergency access does not count
//! ```
//!
//! An item on a profile the caller cannot review, whose held values the caller's scopes would not
//! show, or whose document the caller could not open (a pull's grouped item), answers 404 like an
//! unknown id. So does a sync-gap alert on a profile the caller does not manage. A `document_id`
//! filter on a document the caller cannot read lists nothing, as one on an unknown document does.

use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use ownhealth_core::access::{Permission, Principal, accessible_profiles, effective_permission, get_profile};
use ownhealth_core::audit::{AuditEvent, write_audit, write_audit_at};
use ownhealth_core::cycle_reach::ReviewBatch;
use ownhealth_core::documents::{import_transfer, without_digest_names};
use ownhealth_core::family::intake;
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_core::review_locks::{self, Decision};
use ownhealth_core::{Error, Runtime};
use ownhealth_genome::clinvar::{ALERT_KIND, alert_shown, is_minor_now};
use ownhealth_genome::ingest::{JOB as GENOME_JOB, error_for_a_minor, error_without_digest};
use ownhealth_mcp::review_shown::{
    SOURCE_GAP, Scan, count_shown_by_kind, gap_review_profiles, household_item_shows, household_reviewer,
    imaging_review_profiles, opens_document_in, opens_review_documents, record_replaced_read, replaced_result, visible,
};
pub(super) use ownhealth_mcp::review_shown::{count_shown, count_shown_on_profile, shown_per_document};
use serde_json::{Map, Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::Caller;
use crate::error::ApiError;
use crate::routes::auth::{Fail, R};
use crate::routes::review_page::{self, refuse_another_account};
use crate::routes::review_seen;
use crate::validate::{Errors, Params, body_str, json_object, param, pydantic_datetimes, uuid_path};

pub const ARCHIVE_REVIEW_REQUIRED: &str = "Open the clinical archive preview to reconcile this row.";

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/review", get(list))
        .route("/review/bulk-accept", post(bulk_accept))
        .route("/review/date-order", post(date_order))
        .route("/review/{item_id}", get(get_one))
        .route("/review/{item_id}/family-preview", get(family_preview))
        .route("/review/{item_id}/accept", post(accept))
        .route("/review/{item_id}/reject", post(reject))
        .route("/review/{item_id}/reopen", post(reopen))
        .route("/review/{item_id}/dismiss", post(dismiss))
        .route("/review/{item_id}/recheck", post(recheck))
}

async fn recheck(State(rt): State<Runtime>, caller: Caller, Path(item_id): Path<String>) -> R<Json<Value>> {
    let item_id = uuid_path("item_id", &item_id)?;
    let mut tx = rt.pool.begin().await?;
    let item = lock_changeable_item(&mut tx, &caller.0, item_id).await?;
    let permission = review_permission(&mut tx, &caller.0, item.profile_id.ok_or_else(no_item)?)
        .await?
        .own_only();
    let result = ownhealth_ingest_structured::fhir::recheck_observation(&mut tx, &item, &permission)
        .await
        .map_err(|error| match error {
            Error::Review(ref message) if message == ownhealth_ingest_structured::fhir::RECHECK_UNAVAILABLE => {
                ApiError::new(StatusCode::CONFLICT, "recheck_unavailable", message)
            }
            error => ApiError::from(error),
        })?;
    audit(&mut tx, &caller.0, &item, "read").await?;
    tx.commit().await?;
    Ok(Json(result))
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

/// Pre-resolved visible cycle `result_ids` for one page of accepted MCP cycle items, batched by
/// `(profile_id, record_kind)` so `GET /review` resolves all accepted cycle items on a page in
/// one pass per `(profile, kind)` instead of per row.
#[derive(Default)]
struct CycleResultBatch {
    loaded: bool,
    visible: HashMap<(Uuid, String), HashSet<Uuid>>,
}

impl CycleResultBatch {
    async fn read(conn: &mut PgConnection, perms: &[Permission], items: &[&ReviewItem]) -> R<Self> {
        let mut grouped: HashMap<(Uuid, String), (&Permission, Vec<Uuid>)> = HashMap::new();
        for &item in items {
            if item.kind != ownhealth_core::review::MCP_CHANGE_KIND || item.status != "accepted" {
                continue;
            }
            let Some(ids) = item.result_ids.as_deref() else {
                continue;
            };
            if ids.is_empty() {
                continue;
            }
            let Some((perm, record_kind)) = mcp_change_result_filter(perms, item) else {
                continue;
            };
            if !matches!(record_kind, "cycle_entry" | "cycle_interval") {
                continue;
            }
            grouped
                .entry((perm.profile.id, record_kind.to_string()))
                .or_insert_with(|| (perm, Vec::new()))
                .1
                .extend_from_slice(ids);
        }
        let mut visible = HashMap::with_capacity(grouped.len());
        for ((profile_id, record_kind), (perm, mut ids)) in grouped {
            ids.sort_unstable();
            ids.dedup();
            let shown =
                ownhealth_mcp::tools::change::visible_cycle_result_ids(&mut *conn, perm, &record_kind, &ids).await?;
            visible.insert((profile_id, record_kind), shown.into_iter().collect());
        }
        Ok(Self { loaded: true, visible })
    }

    async fn filter(
        &self,
        conn: &mut PgConnection,
        perm: &Permission,
        record_kind: &str,
        ids: &[Uuid],
    ) -> R<Vec<Uuid>> {
        if !matches!(record_kind, "cycle_entry" | "cycle_interval") {
            return Ok(ids.to_vec());
        }
        if self.loaded {
            let Some(shown) = self.visible.get(&(perm.profile.id, record_kind.to_string())) else {
                return Ok(Vec::new());
            };
            return Ok(ids.iter().copied().filter(|id| shown.contains(id)).collect());
        }
        Ok(ownhealth_mcp::tools::change::visible_cycle_result_ids(conn, perm, record_kind, ids).await?)
    }
}

/// The item as the caller sees it. The ids its agent read are the ones the cycle reach keeps
/// ([`ownhealth_core::cycle_reach::review_item`]): `ReviewItem` never serializes them itself.
/// None: the item names cycle data the caller does not read, and shows as if it did not exist.
/// `batch` holds the cycle ids of the items of a list page; an item it was not read for is looked up.
async fn item_out(
    conn: &mut PgConnection,
    perms: &[Permission],
    item: &ReviewItem,
    batch: &ReviewBatch,
    cycle_results: &CycleResultBatch,
) -> R<Option<Value>> {
    let reads = item
        .profile_id
        .and_then(|pid| perms.iter().find(|p| p.profile.id == pid))
        .is_some_and(ownhealth_core::cycle_reach::reads);
    let Some(context) = batch.review_item(conn, reads, item).await? else {
        return Ok(None);
    };
    let mut full = serde_json::to_value(item).map_err(Error::from)?;
    if let Some(obj) = full.as_object_mut() {
        obj.insert("context_src_ids".into(), json!(context.src_ids));
        obj.insert("context_documents".into(), json!(context.documents));
    }
    let mut out = Map::new();
    for k in OUT_KEYS {
        out.insert(k.into(), full.get(k).cloned().unwrap_or(Value::Null));
    }
    if item.kind == ALERT_KIND
        && let Some(perm) = item
            .profile_id
            .and_then(|pid| perms.iter().find(|p| p.profile.id == pid))
    {
        let Some(payload) = alert_shown(conn, item, &perm.profile).await? else {
            return Ok(None);
        };
        out.insert("payload".into(), payload);
    }
    // the error of a failed genome import quotes no digest (#599), and that of a minor names no single fact, as in
    // GET /api/jobs (#561)
    if item.kind == "job_failed"
        && item.payload["kind"] == GENOME_JOB
        && let Some(error) = item.payload["error"].as_str()
        && let Some(payload) = out.get_mut("payload")
    {
        let mut error = error_without_digest(error);
        if let Some(id) = item.profile_id
            && let Some(profile) = get_profile(&mut *conn, id).await?
            && is_minor_now(&mut *conn, &profile).await?
        {
            error = error_for_a_minor(&error);
        }
        payload["error"] = json!(error);
    }
    if item.kind == ownhealth_core::review::MCP_CHANGE_KIND {
        if let Some(payload) = out.get_mut("payload").and_then(Value::as_object_mut) {
            payload.shift_remove(review::RECORD_SOURCE_ACCESS);
            let perm = item
                .profile_id
                .and_then(|pid| perms.iter().find(|p| p.profile.id == pid));
            ownhealth_normalize::settle_change_checks(conn, perm, payload).await?;
        }
        if import_transfer::is_accepted_upload(&item.status, item.ref_table.as_deref())
            && let Some(payload) = out.get_mut("payload")
        {
            import_transfer::without_size(payload);
        }
        if item.status == "accepted"
            && let Some(ids) = item.result_ids.as_deref()
        {
            let visible_ids = match mcp_change_result_filter(perms, item) {
                Some((perm, record_kind)) => cycle_results.filter(conn, perm, record_kind, ids).await?,
                None => Vec::new(),
            };
            out.insert("result_ids".into(), json!(visible_ids));
        }
    } else {
        let perm = item
            .profile_id
            .and_then(|pid| perms.iter().find(|p| p.profile.id == pid));
        ownhealth_normalize::show_held_judgement(conn, perm, &mut out).await?;
        // a changed value is recorded below, once its earlier result is read
        if let Some(perm) = perm
            && item.kind != "amended_report"
        {
            record_replaced_read(conn, item, perm).await?;
        }
    }
    // an import without an id of its own is keyed by the digest of its file, and a held fact repeats that key
    if let Some(payload) = out.get_mut("payload") {
        if let Some(fields) = payload.as_object_mut() {
            fields.shift_remove(review::MOVED_FROM);
        }
        if let Some(src) = payload.get_mut("src").and_then(Value::as_object_mut) {
            src.shift_remove("fhir_bundle_key");
        }
        without_digest_names(payload);
    }
    // a held fact names the issuer that sent it in its source label and alias group: shown on the
    // terms of its own document, as the accepted row would show it to this reader
    if let Some(payload) = out.get_mut("payload") {
        shown_payload_issuer(conn, perms, item, payload).await?;
    }
    // a person can have given the earlier result another day or value than its report prints (issue 650). A decided
    // item keeps the result it names: the later version can be the very value that was accepted here
    if item.kind == "amended_report"
        && let Some(old) = replaced_result(item)
        && let Some(payload) = out.get_mut("payload").and_then(Value::as_object_mut)
    {
        let now = review::stored_now(&mut *conn, old, item.status == "open").await?;
        let stored = match &now {
            Some(now) => ownhealth_core::observations::get_observation(&mut *conn, now.id).await?,
            None => None,
        };
        // a version stored after the check that let the item show can be one that this reader may not read
        let perm = item
            .profile_id
            .and_then(|pid| perms.iter().find(|p| p.profile.id == pid));
        let fields = match perm {
            Some(perm) if ownhealth_normalize::observations_readable(&mut *conn, perm, &[old]).await? => {
                record_replaced_read(&mut *conn, item, perm).await?;
                // its range as this reader is shown it on the result itself
                let mut stored: Vec<_> = stored.into_iter().collect();
                show_results(&mut *conn, &mut stored, perm).await?;
                stored.first().map(ownhealth_core::observations::read_fields)
            }
            _ => return Ok(None),
        };
        payload.insert("old_fields".into(), json!(fields));
        // an open item names no day of a withdrawn result: the page offers that day for the new value (#648)
        let day = now
            .as_ref()
            .filter(|now| now.on_file || item.status != "open")
            .map(|now| now.day);
        payload.insert("old_effective_date".into(), json!(day));
        payload.insert(
            "old_printed_unit".into(),
            json!(now.as_ref().and_then(|now| now.value.printed_unit.as_ref())),
        );
        payload.insert(
            "old_corrected".into(),
            json!(now.as_ref().is_some_and(|now| now.corrected)),
        );
        payload.insert("old_value".into(), json!(now.map(|now| now.value)));
    }
    // an amendment names the file of the result it amends to who may open that file only (issue 621)
    if item.kind == "amended_report"
        && let Some(earlier) = out
            .get_mut("payload")
            .and_then(|payload| payload.get_mut("old_document_id"))
        && let Some(file) = earlier.as_str().and_then(|id| id.parse::<Uuid>().ok())
    {
        let perm = item
            .profile_id
            .and_then(|pid| perms.iter().find(|p| p.profile.id == pid));
        let opens = match perm {
            Some(perm) => ownhealth_core::documents::file_opens_anywhere(conn, perm, file).await?,
            None => false,
        };
        if !opens {
            *earlier = Value::Null;
        }
    }
    // a shared-relative item never names a target: the preview lists the ones the reader sees, and
    // what an approval wrote shows only in that approval's own answer (round 2, finding 2)
    if let Some(payload) = out.get_mut("payload") {
        intake::public_payload(&item.kind, payload);
    }
    if intake::is_family_kind(&item.kind) {
        out.insert("result_ids".into(), Value::Null);
    }
    if item.kind == "rederive_diff"
        && let Some(pid) = item.profile_id
        && let Some(payload) = out.get_mut("payload")
    {
        enrich_rederive_diff(conn, perms, pid, payload).await?;
    }
    // v0.2: the documents the proposing token read before the proposal; only on items that have them,
    // so the 0.2.0 item shape is unchanged everywhere else
    if let Some(docs) = full.get("context_documents").filter(|v| !v.is_null()) {
        out.insert("context_documents".into(), docs.clone());
    }
    // last, over what this reader is shown
    review_seen::add(&mut out);
    Ok(Some(Value::Object(out)))
}

/// Refuses the accept of a card that shows its caller something else now than when they read it. `seen` is what they
/// sent. Call it under the locks of the decision, with the newest version of the earlier result held. The card is
/// made with the same rights as the list, emergency access included. Only an accept that then succeeds records the use
/// of it: a refused answer records none.
async fn refuse_another_card(conn: &mut PgConnection, principal: &Principal, item: &ReviewItem, seen: &Value) -> R<()> {
    let perms = accessible_profiles(&mut *conn, principal).await?;
    let card = item_out(
        &mut *conn,
        &perms,
        item,
        &ReviewBatch::default(),
        &CycleResultBatch::default(),
    )
    .await?
    .ok_or_else(no_item)?;
    match (seen.as_str(), card.get(review_seen::FIELD).and_then(Value::as_str)) {
        (Some(seen), Some(now)) if seen == now => Ok(()),
        _ => Err(review_seen::refused().into()),
    }
}

/// Refuses the accept of a row when the caller's list has another open one of the same report for the same test and
/// time. Both are compared as the caller is shown them. A row that they may not see is not compared, not counted, not
/// locked and not named: a refusal for it would tell of it.
///
/// Emergency access only reads, so it does not count here: a row that only it shows refuses nothing, and no use of it
/// is recorded.
///
/// Call it under the locks of the decision. It is one read, so it sees every row that was committed before it. An import,
/// a page that is read later and an answer about the date order wait for those locks. A `reopen` does not: one that
/// commits after this read is as if the accept came first and the row was reopened after it.
async fn refuse_beside_another(conn: &mut PgConnection, principal: &Principal, item: &ReviewItem) -> R<()> {
    const RESULTS: [&str; 2] = ["candidate_row", "amended_report"];
    let (Some(document_id), Some(profile_id)) = (item.document_id, item.profile_id) else {
        return Ok(());
    };
    if !RESULTS.contains(&item.kind.as_str()) {
        return Ok(());
    }
    let others: Vec<ReviewItem> = sqlx::query_as(
        "select * from review_item where document_id = $1 and profile_id = $2 and status = 'open' \
         and kind = any($3) and id <> $4 order by created_at, id",
    )
    .bind(document_id)
    .bind(profile_id)
    .bind(RESULTS.map(String::from).to_vec())
    .bind(item.id)
    .fetch_all(&mut *conn)
    .await?;
    if others.is_empty() {
        return Ok(());
    }
    let perms = accessible_profiles(&mut *conn, principal).await?;
    let perms: Vec<Permission> = perms.iter().map(Permission::own_only).collect();
    let by_profile: HashMap<Uuid, &Permission> = perms.iter().map(|p| (p.profile.id, p)).collect();
    let cycle = ReviewBatch::read(&mut *conn, &others).await?;
    let row = compared(&mut *conn, &perms, item).await?;
    for other in &others {
        // nothing is read of a row before the list has it. `counted` is about items of no profile, and these have one
        if listed(&mut *conn, &by_profile, &[], other, &cycle).await?
            && review_page::same_result(&row, &compared(&mut *conn, &perms, other).await?)
        {
            return Err(review_page::not_alone().into());
        }
    }
    Ok(())
}

/// What [`review_page::same_result`] compares of an item. Of these fields a card changes only the group, which can name
/// an issuer.
///
/// With the caller's own rights only, two rows can have another group here than on a page that emergency access opens.
/// That is accepted: to read the issuer with emergency access would record a use of it.
async fn compared(conn: &mut PgConnection, perms: &[Permission], item: &ReviewItem) -> R<Value> {
    let mut payload = item.payload.clone();
    shown_payload_issuer(conn, perms, item, &mut payload).await?;
    Ok(json!({"document_id": item.document_id, "payload": payload}))
}

/// Whether `newest`, the version held of the earlier result that `item` names as `named`, was only derived again and
/// shows this caller the same result. The two are compared as the caller is shown them: a change of a range that they
/// may not see must not refuse their accept, as the refusal would tell of it. Call it after the check of their rights.
async fn shows_the_same(
    conn: &mut PgConnection,
    principal: &Principal,
    item: &ReviewItem,
    named: Uuid,
    newest: Uuid,
) -> R<bool> {
    let Some(profile_id) = item.profile_id else {
        return Ok(false);
    };
    let perm = profile_permission(&mut *conn, principal, profile_id).await?;
    let mut versions = Vec::new();
    for id in [named, newest] {
        versions.extend(ownhealth_core::observations::get_observation(&mut *conn, id).await?);
    }
    show_results(&mut *conn, &mut versions, &perm).await?;
    Ok(match versions.as_slice() {
        [named, newest] => ownhealth_core::observations::only_derived_again(named, newest),
        _ => false,
    })
}

/// Stored results as this reader is shown them: without a range that a pregnancy decides, when they may not read that.
/// Emergency access is recorded only when it shows such a range.
async fn show_results(
    conn: &mut PgConnection,
    results: &mut [ownhealth_core::observations::Observation],
    perm: &Permission,
) -> R<()> {
    if perm.emergency.is_some()
        && results.iter().any(|row| {
            ownhealth_normalize::pregnancy_assessment_withheld(row, &perm.own_only())
                && !ownhealth_normalize::pregnancy_assessment_withheld(row, perm)
        })
    {
        perm.read_scopes();
    }
    Ok(ownhealth_normalize::show_judgements(conn, results, perm, None).await?)
}

/// The issuer in a held fact's payload (`src.label`, `observation.alias_group`) as the caller may see
/// it, through the issuer helpers and judged by the payload's own document. A caller with no
/// permission on the item's profile sees neither issuer.
async fn shown_payload_issuer(
    conn: &mut PgConnection,
    perms: &[Permission],
    item: &ReviewItem,
    payload: &mut Value,
) -> R<()> {
    let text = |payload: &Value, at: &str| payload.pointer(at).and_then(Value::as_str).map(str::to_owned);
    let label = text(payload, "/src/label");
    let group = text(payload, "/observation/alias_group");
    if label.is_none() && group.is_none() {
        return Ok(());
    }
    let kind = text(payload, "/src/kind").unwrap_or_default();
    let doc = ["/src/document_id", "/observation/document_id"]
        .into_iter()
        .find_map(|at| text(payload, at).and_then(|d| Uuid::parse_str(&d).ok()))
        .or(item.document_id);
    let issuers = match doc {
        Some(d) => ownhealth_core::issuer::document_issuers(conn, &[d]).await?,
        None => HashMap::new(),
    };
    let issuer = doc.and_then(|d| issuers.get(&d));
    let perm = item
        .profile_id
        .and_then(|pid| perms.iter().find(|p| p.profile.id == pid));
    if let Some(label) = label {
        let shown = match perm {
            Some(perm) => ownhealth_core::issuer::src_label_shown(issuer, perm, &kind, &label).into_owned(),
            None => {
                ownhealth_core::issuer::src_label_shown(issuer, &ownhealth_core::access::Scopes::new(), &kind, &label)
                    .into_owned()
            }
        };
        if let Some(v) = payload.pointer_mut("/src/label") {
            *v = json!(shown);
        }
    }
    if let Some(group) = group {
        let groups = match (perm, item.profile_id) {
            (Some(perm), Some(pid)) => ownhealth_core::issuer::held_group(conn, perm, pid, &group, issuer).await?,
            _ => ownhealth_core::issuer::GroupsShown::default(),
        };
        let shown = groups.group_shown(&group).into_owned();
        if let Some(v) = payload.pointer_mut("/observation/alias_group") {
            *v = json!(shown);
        }
    }
    Ok(())
}

/// The reasons of a held item as its card shows them to `perm`, for a view that lists them without the card.
pub(super) async fn shown_reasons(conn: &mut PgConnection, perm: &Permission, item: &ReviewItem) -> R<Vec<String>> {
    let mut out = Map::new();
    out.insert("payload".into(), item.payload.clone());
    out.insert("reasons".into(), json!(item.reasons));
    out.insert("status".into(), json!(item.status));
    let reader = Some(perm).filter(|perm| item.profile_id == Some(perm.profile.id));
    ownhealth_normalize::show_held_judgement(conn, reader, &mut out).await?;
    let reasons = out.get("reasons").and_then(Value::as_array).into_iter().flatten();
    Ok(reasons.filter_map(Value::as_str).map(String::from).collect())
}

#[derive(sqlx::FromRow)]
struct RederiveObsRow {
    id: Uuid,
    printed_name: String,
    alias_group: String,
    loinc: Option<String>,
    effective_at: DateTime<Utc>,
    document_id: Option<Uuid>,
    doc_filename: Option<String>,
    is_sensitive: bool,
    printed_ref_range: Option<String>,
    ref_basis: Option<sqlx::types::Json<ownhealth_normalize::RefBasis>>,
    value_canonical: Option<String>,
}

/// Attach observation and document context to a `rederive_diff` payload so the review UI can show
/// what changed per document and link each row to its biomarker trend, including for items stored
/// before this detail was shown. Only enriches rows the caller's scopes allow reading.
async fn enrich_rederive_diff(
    conn: &mut PgConnection,
    perms: &[Permission],
    profile_id: Uuid,
    payload: &mut Value,
) -> R<()> {
    // the rows rederive rewrote, and the rows it held for review (issue 378), under the same reader
    // rules. A held row is named only to a caller who may read it, with its stored value read now
    for (key, held) in [("rows", false), ("held", true)] {
        if let Some(rows) = payload.get_mut(key).and_then(Value::as_array_mut) {
            enrich_rederive_rows(&mut *conn, perms, profile_id, rows, held).await?;
        } else if held && let Some(payload) = payload.as_object_mut() {
            // no list: nothing checked whether this reader may see what it names
            payload.shift_remove(key);
        }
    }
    // the test name of each group that the entries left show this reader, in every language
    let mut groups = Vec::new();
    for entry in ["rows", "held"]
        .into_iter()
        .filter_map(|key| payload.get(key).and_then(Value::as_array))
        .flatten()
    {
        groups.extend(entry.get("alias_group").and_then(Value::as_str).map(String::from));
        collect_group_pair(entry.pointer("/changed/alias_group"), &mut groups);
    }
    let names: Map<String, Value> = groups
        .into_iter()
        .filter_map(|group| {
            let named = ownhealth_normalize::tables::groups().get(&group)?;
            let names: Map<String, Value> = named
                .names()
                .into_iter()
                .map(|(lang, name)| (lang.to_string(), json!(name)))
                .collect();
            Some((group, Value::Object(names)))
        })
        .collect();
    if !names.is_empty() {
        payload["group_names"] = Value::Object(names);
    }
    Ok(())
}

async fn enrich_rederive_rows(
    conn: &mut PgConnection,
    perms: &[Permission],
    profile_id: Uuid,
    rows: &mut Vec<Value>,
    held: bool,
) -> R<()> {
    // the saved before-and-after pairs are lab values: they show only with the scopes that would show
    // the row itself, while the item and its Dismiss stay for every reviewer
    let Some(perm) = perms.iter().find(|p| p.profile.id == profile_id && p.has("read:labs")) else {
        if held {
            rows.clear();
        }
        rows.iter_mut().for_each(drop_changed);
        return Ok(());
    };
    let mut ids: Vec<Uuid> = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        for key in ["new", "old"] {
            if let Some(id) = row
                .get(key)
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
            {
                ids.push(id);
            }
        }
    }
    if ids.is_empty() {
        if held {
            rows.clear();
        }
        rows.iter_mut().for_each(drop_changed);
        return Ok(());
    }
    ids.sort_unstable();
    ids.dedup();
    let may_read_sensitive = perm.may_read_sensitive("read:labs");
    let fetched: Vec<RederiveObsRow> = sqlx::query_as(
        "select o.id, o.printed_name, o.alias_group, o.loinc, o.effective_at, \
                o.document_id, d.filename as doc_filename, o.sensitivity <> '{}' as is_sensitive, \
                o.printed_ref_range, o.ref_basis, o.value_canonical::text as value_canonical \
         from observation o \
         left join document d on d.id = o.document_id and d.profile_id = o.profile_id \
         where o.profile_id = $1 and o.id = any($2) and ($3 or o.sensitivity = '{}')",
    )
    .bind(profile_id)
    .bind(&ids)
    .bind(may_read_sensitive)
    .fetch_all(&mut *conn)
    .await?;
    // a row a band for pregnancy could judge is read unassessed by a reader without read:sensitive
    // (issue 432): the flag and bounds a re-derivation of it changed are no more shown to that
    // reader than the row's own are, pregnant or not. The same rule hides an item with no entry left
    // to show ([`ownhealth_normalize::rederive_row_withheld`])
    let by_id: HashMap<Uuid, RederiveObsRow> = fetched
        .into_iter()
        .filter(|r| {
            !ownhealth_normalize::rederive_row_withheld(
                perm,
                r.is_sensitive,
                r.printed_ref_range.as_deref(),
                r.ref_basis.as_deref(),
            )
        })
        .map(|r| (r.id, r))
        .collect();
    let mut groups_shown: Vec<String> = by_id.values().map(|o| o.alias_group.clone()).collect();
    for row in rows.iter() {
        if let Some(c) = row.get("changed").and_then(Value::as_object) {
            collect_group_pair(c.get("alias_group"), &mut groups_shown);
        }
    }
    let groups_shown =
        ownhealth_core::issuer::shown_groups(&mut *conn, perm, profile_id, groups_shown.iter().map(String::as_str))
            .await?;
    let mut readable_docs: HashMap<Uuid, bool> = HashMap::new();
    let mut read_labs = false;
    let mut read_sensitive = false;
    if held {
        // a held row the caller may not read is not named to them at all (CWE-200)
        rows.retain(|row| {
            row.get("old")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_some_and(|id| by_id.contains_key(&id))
        });
    }
    for row in rows.iter_mut() {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        if held && obj.get("reason").and_then(Value::as_str) == Some("specimen") {
            // no value was refused: the row is named for the test it is stored as
            obj.shift_remove("changed");
        } else if held {
            // the value the row keeps, read now; the refused one is never saved (#378)
            let kept = obj
                .get("old")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .and_then(|id| by_id.get(&id))
                .and_then(|o| o.value_canonical.clone());
            obj.insert("changed".into(), json!({"value_canonical": [kept, Value::Null]}));
        }
        if let Some(c) = obj.get_mut("changed").and_then(Value::as_object_mut) {
            mask_group_pair(c.get_mut("alias_group"), &groups_shown);
        }
        let named: Vec<Uuid> = ["new", "old"]
            .into_iter()
            .filter_map(|k| obj.get(k).and_then(Value::as_str).and_then(|s| Uuid::parse_str(s).ok()))
            .collect();
        // a pair shows only to a reader of both versions: a version the caller may not read (one a
        // label made sensitive) must not be read through the other one's change list
        let obs = if named.iter().all(|id| by_id.contains_key(id)) {
            named.first().and_then(|id| by_id.get(id))
        } else {
            None
        };
        let Some(obs) = obs else {
            if named.is_empty() {
                obj.shift_remove("changed");
                continue;
            }
            // nor through the entry itself: the link from a result the caller saw to a version it
            // may not read tells that a sensitive fact (a recorded pregnancy) changed that result,
            // so a reader of lab values sees no trace of it (issue 432)
            *row = Value::Null;
            continue;
        };
        read_labs = true;
        if obs.is_sensitive {
            read_sensitive = true;
        }
        obj.entry("printed_name".to_string())
            .or_insert_with(|| json!(obs.printed_name));
        obj.insert("alias_group".into(), json!(groups_shown.group_shown(&obs.alias_group)));
        if let Some(loinc) = &obs.loinc {
            obj.entry("loinc".to_string()).or_insert_with(|| json!(loinc));
        }
        obj.entry("effective_at".to_string())
            .or_insert_with(|| json!(obs.effective_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)));
        if let Some(doc_id) = obs.document_id {
            let can_read = if let Some(&cached) = readable_docs.get(&doc_id) {
                cached
            } else {
                let allowed = match document_reader(conn, perms, doc_id).await? {
                    Some((doc_perm, scope)) => {
                        doc_perm.record_read(&[scope]);
                        true
                    }
                    None => false,
                };
                readable_docs.insert(doc_id, allowed);
                allowed
            };
            if can_read {
                obj.entry("document_id".to_string())
                    .or_insert_with(|| json!(doc_id.to_string()));
                if let Some(name) = &obs.doc_filename {
                    obj.entry("document_name".to_string()).or_insert_with(|| json!(name));
                }
            }
        }
    }
    rows.retain(|row| !row.is_null());
    if read_labs {
        perm.record_read(&["read:labs"]);
    }
    if read_sensitive {
        perm.record_read(&["read:sensitive"]);
    }
    Ok(())
}

/// Remove a `rederive_diff` row's saved change pairs, for a caller who may not read the row.
fn drop_changed(row: &mut Value) {
    if let Some(obj) = row.as_object_mut() {
        obj.shift_remove("changed");
    }
}

fn collect_group_pair(val: Option<&Value>, out: &mut Vec<String>) {
    if let Some(arr) = val.and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                out.push(s.to_string());
            }
        }
    }
}

fn mask_group_pair(val: Option<&mut Value>, groups: &ownhealth_core::issuer::GroupsShown) {
    if let Some(arr) = val.and_then(Value::as_array_mut) {
        for v in arr {
            if let Some(s) = v.as_str() {
                *v = json!(groups.group_shown(s));
            }
        }
    }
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
        if item.kind == ownhealth_imaging::import::REVIEW_KIND || item.household_id != principal.household_id {
            return Err(no_item());
        }
        let perms = accessible_profiles(&mut *conn, principal).await?;
        if !household_item_shows(&mut *conn, &item, household_reviewer(&perms)).await? {
            return Err(no_item());
        }
        return Ok(item);
    };
    // a shared-relative item and a ClinVar alert check what they show before the role: a hidden one and a
    // missing one answer alike (#305 review round 2, finding 8; #561); other kinds keep the role's 403 first
    let perm = profile_permission(conn, principal, profile_id).await?;
    let allow_detach_receipt = !matches!(access, ReviewAccess::Change);
    let shows_first = intake::is_family_kind(&item.kind) || item.kind == ALERT_KIND;
    if shows_first && !perm.can("review") && !shows(conn, &item, &perm, allow_detach_receipt).await? {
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

/// The caller's right to accept `item`, checked before its household history head is locked, for
/// every kind: a caller without it gets the answer an unknown id gets (or the role's 403 the route
/// gives anyway) at once, never after a wait behind another writer that would tell the item exists
/// (#305 review round 3, finding 1). The history lock takes the proof this returns, so no kind
/// reaches the head unchecked. Every check runs again under the locks. A staged upload's
/// approval never comes here: it runs on its own connections and writes no family history.
async fn clear<'a>(conn: &mut PgConnection, principal: &Principal, item: &'a ReviewItem) -> R<review::Cleared<'a>> {
    if check(conn, principal, Some(item.clone()), ReviewAccess::Accept)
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

/// Check access before waiting on any locks, then authorize the version the decision will use.
async fn lock_changeable_item(conn: &mut PgConnection, principal: &Principal, item_id: Uuid) -> R<ReviewItem> {
    let found = review::get_item(conn, item_id).await?;
    let hint = check(conn, principal, found, ReviewAccess::Change).await?;
    let locked = review_locks::lock_review_item(conn, hint, Decision::Change).await?;
    check(conn, principal, locked, ReviewAccess::Change).await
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

/// Whether the review list has `item` for the caller: its own content, then the document it names, then what it cites of
/// the cycle history. `by_profile` has every profile of the caller, and `counted` the ones whose items they review.
async fn listed(
    conn: &mut PgConnection,
    by_profile: &HashMap<Uuid, &Permission>,
    counted: &[&Permission],
    item: &ReviewItem,
    cycle: &ReviewBatch,
) -> R<bool> {
    let perm = item.profile_id.and_then(|pid| by_profile.get(&pid).copied());
    let show = match (item.profile_id, perm) {
        (None, _) => household_item_shows(&mut *conn, item, household_reviewer(counted.iter().copied())).await?,
        (Some(_), Some(p)) => visible(item, p) && opens_document_in(&mut *conn, item, p, cycle).await?,
        (Some(_), None) => false,
    };
    if !show {
        return Ok(false);
    }
    let reads = perm.is_some_and(ownhealth_core::cycle_reach::reads);
    Ok(cycle.review_item(conn, reads, item).await?.is_some())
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
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let read_at: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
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
    // A page holds only items the caller sees: the query is read in batches inside one snapshot,
    // `offset` skips visible items only, and reading stops once the page is full or the query has
    // no more rows. Each item passes its visibility checks ([`listed`]) before `offset` is counted,
    // so skipped rows never run `item_out`'s result-id filter, hidden items never consume page
    // slots, and the audit names the exact items returned.
    let mut shown_ids: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    let mut page: Vec<(usize, ReviewItem)> = Vec::new();
    let mut review_batches: Vec<ReviewBatch> = Vec::new();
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
    while filter_readable && (page.len() as i64) < limit {
        let batch = scan.next(&mut tx).await?;
        if batch.is_empty() {
            break;
        }
        let cycle = ReviewBatch::read(&mut tx, &batch).await?;
        let batch_idx = review_batches.len();
        let mut kept_any = false;
        for i in batch {
            if (page.len() as i64) >= limit {
                break;
            }
            if !listed(&mut tx, &by_profile, &counted, &i, &cycle).await? {
                continue;
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            page.push((batch_idx, i));
            kept_any = true;
        }
        if kept_any {
            review_batches.push(cycle);
        }
    }
    let page_items: Vec<&ReviewItem> = page.iter().map(|(_, i)| i).collect();
    let cycle_results = CycleResultBatch::read(&mut tx, &perms, &page_items).await?;
    for (batch_idx, i) in page {
        let cycle = &review_batches[batch_idx];
        // `-> dict`: pydantic's JSON mode writes the datetimes with `Z` (GET /review/{id} did not)
        let Some(mut v) = item_out(&mut tx, &perms, &i, cycle, &cycle_results).await? else {
            continue;
        };
        if let Some(p) = i.profile_id.and_then(|pid| by_profile.get(&pid))
            && !visible(&i, &p.own_only())
        {
            p.read_scopes();
        }
        pydantic_datetimes(&mut v, &["decided_at", "created_at"]);
        hide_unread_document(&mut tx, &perms, &i, &mut v).await?;
        shown_ids.push(i.id.to_string());
        out.push(v);
    }
    let household = principal.household_id.unwrap_or_default();
    // per kind for the Import & review cards, which would otherwise count only this page
    let open_by_kind = count_shown_by_kind(&mut tx, household, &counted).await?;
    let open: i64 = open_by_kind.values().sum();
    tx.commit().await?;
    // The audit chain links entries in a READ COMMITTED transaction, stamped with the start of the
    // snapshot read, before any byte of the answer is sent.
    let mut audit = review_audit(principal, "read");
    if let [profile_id] = pids.as_slice() {
        audit.profile_id = Some(*profile_id);
    }
    audit.resource_ids = Some(shown_ids);
    audit.rows_out = i32::try_from(out.len()).ok();
    let mut audit_tx = rt.pool.begin().await?;
    write_audit_at(&mut audit_tx, &audit, Some(read_at)).await?;
    audit_tx.commit().await?;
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
    let perms = accessible_profiles(&mut tx, &caller.0).await?;
    let mut out = item_out(
        &mut tx,
        &perms,
        &item,
        &ReviewBatch::default(),
        &CycleResultBatch::default(),
    )
    .await?
    .ok_or_else(no_item)?;
    if item.document_id.is_some() {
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
    let saw = match body.get("kind") {
        None | Some(Value::Null) => None,
        Some(_) => {
            let mut e = Errors::new();
            let kind = body_str(&mut e, &body, "kind");
            e.done()?;
            kind
        }
    };
    let mut e = Errors::new();
    // a card that shows no day sends null, which is not the same as a caller that sends no day
    let saw_day = body.contains_key("day").then(|| body_day(&mut e, &body, "day"));
    e.done()?;
    // any value counts, null and a wrong type too: a page that lost what it saw must not pass as a caller that does
    // not know the field. It is never answered with the usual 422, which repeats what was sent
    let seen = body.get(review_seen::FIELD);
    let found = review::get_item(&mut *rt.pool.acquire().await?, item_id).await?;
    if let Some(item) = found.as_ref().filter(|item| {
        item.kind == review::MCP_CHANGE_KIND && item.ref_table.as_deref() == Some(import_transfer::REF_TABLE)
    }) {
        if seen.is_some() {
            check(
                &mut *rt.pool.acquire().await?,
                principal,
                Some(item.clone()),
                ReviewAccess::Accept,
            )
            .await?;
            return Err(review_seen::refused().into());
        }
        if let Err(another) = refuse_another_account(principal, &body) {
            // the same rights as the preparation asks for first, so that the answer without them is the same
            return Err(
                match import_transfer::may_approve(&mut *rt.pool.acquire().await?, principal, item).await {
                    Ok(()) => another.into(),
                    Err(Error::NotFound(_)) => no_item(),
                    Err(error) => error.into(),
                },
            );
        }
        // The preparation takes its own connections: it holds none while it waits for another
        // approval's verification of the same proposal.
        let result = match import_transfer::prepare_approval(&rt.pool, &rt.blobs, principal, item, edits.as_ref()).await
        {
            Ok(prepared) => {
                let mut conn = rt.pool.acquire().await?;
                import_transfer::approve(&mut conn, &rt.blobs, principal, prepared).await
            }
            Err(error) => Err(error),
        };
        let created = match result {
            Ok(ids) => ids,
            Err(Error::NotFound(_)) => return Err(no_item()),
            Err(error) => {
                audit_mcp_change_conflict(&mut *rt.pool.acquire().await?, principal, item).await?;
                return Err(error.into());
            }
        };
        return Ok(Json(
            json!({"id": item_id, "status": "accepted", "result_ids": created}),
        ));
    }
    let mut conn = rt.pool.acquire().await?;
    let mut tx = conn.begin().await?;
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
    let mut found = match found {
        Some(item) if item.kind == "agent_proposal" => {
            // Reject callers without profile access before they wait for a retry's row lock.
            if let Some(profile_id) = item.profile_id {
                review_permission(&mut tx, principal, profile_id).await?;
            }
            review_locks::lock_review_item(&mut tx, item, Decision::Accept(edits.as_ref())).await?
        }
        Some(item) if item.kind != "document_identity" && item.kind != review::MCP_CHANGE_KIND => {
            let item = check(&mut tx, principal, Some(item), ReviewAccess::Accept).await?;
            review_locks::lock_review_item(&mut tx, item, Decision::Accept(edits.as_ref())).await?
        }
        found => found,
    };
    // an amended value and an update from the source replace the newest version of the earlier result, held here until
    // they do. One stored during this wait can be one that the caller may not read, so the checks below read their
    // rights after it
    let mut earlier = None;
    if let Some(item) = &found
        && (item.kind == "amended_report" || item.payload["supersedes"].is_string())
        && let Some(old) = replaced_result(item)
    {
        earlier = Some((old, review_locks::hold_newest_version(&mut tx, old).await?));
    }
    // accepting a document_identity item moves its document: lock the profile (if assigned) before
    // the document row to match delete_profile's profile-before-document order, then lock the
    // document row as the assign route does so a move running at the same time commits before this
    // one reads the owner
    let mut source_document = None;
    let mut locked_destination = None;
    // The move's locks, which the approval below takes as they are instead of reading the move again.
    let mut locked_move = None;
    if let Some(item) = &found
        && item.kind == "document_identity"
        && let Some(d) = item.document_id
    {
        let item_profile = item.profile_id;
        // Use the valid destination for lock ordering. Return validation errors after access checks.
        let destination = ownhealth_ingest_pdf::identity_destination(item, edits.as_ref())
            .ok()
            .flatten();
        use ownhealth_core::lock_set::{RowMode, lock_profiles};
        use ownhealth_core::review_locks::{
            document_change_needs_profile_write, document_change_profiles, try_lock_document_change,
        };
        let document_hint = async |conn: &mut PgConnection| {
            sqlx::query_as::<_, (Option<Uuid>, String, bool, Option<String>)>(
                "select profile_id, mime, flags ? 'shc', doc_type from document where id = $1",
            )
            .bind(d)
            .fetch_optional(conn)
            .await
        };
        let mut hint = document_hint(&mut tx).await?;
        let mut attempts = 0usize;
        loop {
            let doc_owner_hint = hint.as_ref().and_then(|row| row.0);
            let needs_profile_write = hint
                .as_ref()
                .is_some_and(|row| document_change_needs_profile_write(&row.1, row.2, row.3.as_deref()));
            // Every profile the move locks, in ascending UUID order, each with the caller's grant FOR
            // SHARE so a concurrent grant revoke or downgrade serializes with approval before the document
            // row is locked: the item's, the document's owner (a write when moving a FHIR document can
            // retract family members there), the destination, and the owner of each document the source
            // brought in, which the move withdraws too.
            let mut modes = document_change_profiles(&mut tx, d, destination).await?;
            for pid in [item_profile, doc_owner_hint].into_iter().flatten() {
                modes.entry(pid).or_insert(RowMode::Share);
            }
            if let Some(owner) = doc_owner_hint
                && needs_profile_write
            {
                modes.insert(owner, RowMode::NoKeyUpdate);
            }
            let mut sp = tx.begin().await?;
            let held = lock_profiles(&mut sp, &modes, principal.user_id).await?;
            if item_profile.is_some_and(|pid| !held.has_profile(pid)) {
                sp.rollback().await?;
                found = None;
                break;
            }
            let missing_doc_owner = doc_owner_hint.is_some_and(|pid| !held.has_profile(pid));
            let grant_locked = destination
                .zip(principal.user_id)
                .is_some_and(|(pid, uid)| held.granted(pid, uid));
            let change = if missing_doc_owner {
                None
            } else {
                try_lock_document_change(&mut sp, d, doc_owner_hint, needs_profile_write, destination, &modes).await?
            };
            let Some(change) = change else {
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
            };
            if doc_owner_hint.is_some() {
                source_document = Some(d);
            }
            locked_destination = destination.filter(|_| grant_locked);
            locked_move = Some(change);
            sp.commit().await?;
            break;
        }
    }
    let is_mcp_change = found.as_ref().is_some_and(|item| item.kind == review::MCP_CHANGE_KIND);
    // Hold the profile through the approval checks. The MCP handler takes its document
    // dependencies before locking the proposal row.
    let found = if is_mcp_change {
        review_locks::lock_mcp_change_profile(&mut tx, item_id).await?
    } else {
        found
    };
    let item = check(&mut tx, principal, found, ReviewAccess::Accept).await?;
    if item.kind == review::MCP_CHANGE_KIND {
        refuse_another_account(principal, &body)?;
        if seen.is_some() {
            return Err(review_seen::refused().into());
        }
        let mut apply = (*tx).begin().await?;
        let result =
            ownhealth_mcp::tools::change::accept_queued(&mut apply, &rt, principal, item_id, edits.as_ref()).await;
        let created = match result {
            Ok(ids) => {
                apply.commit().await?;
                ids
            }
            Err(error) => {
                apply.rollback().await?;
                audit_mcp_change_conflict(&mut tx, principal, &item).await?;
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
    let mut can_touch_cycle = false;
    if item.kind == "document_identity" {
        if let Some(d) = source_document {
            let doc = changeable_document(&mut tx, principal, d, "import", "import on this profile").await?;
            can_touch_cycle = doc.perm.own_has(ownhealth_core::access::CYCLE_DATA);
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
    // after every check of the caller's rights, those of the document and of its destination too
    refuse_another_account(principal, &body)?;
    if review::archive_pdf(&item) {
        return Err(Error::Review(ARCHIVE_REVIEW_REQUIRED.into()).into());
    }
    ownhealth_ingest_pdf::date_order::refuse_another_kind(&mut tx, &item, saw.as_deref()).await?;
    ownhealth_ingest_pdf::date_order::refuse_another_day(&item, saw_day)?;
    if let Some(seen) = seen {
        refuse_another_card(&mut tx, principal, &item, seen).await?;
    }
    if review_page::takes_it_alone(&body) {
        refuse_beside_another(&mut tx, principal, &item).await?;
    }
    // the version of the earlier result that the caller knows: the one on their card, or one that shows them no other
    // result than the version the item names. The card of an update does not show that result, so its token does not
    // speak for it. The accept refuses any other version (#651)
    let mut seen_version = None;
    if let Some((named, newest)) = earlier {
        let on_card = seen.is_some() && item.kind == "amended_report";
        if on_card || (newest != named && shows_the_same(&mut tx, principal, &item, named, newest).await?) {
            seen_version = Some(newest);
        }
    }
    // a document_identity accept moves the document, its files with it (ingest-pdf assign_locked_document)
    let birth_date_hold = ownhealth_ingest_structured::apple_health::holds_birth_date(&item);
    // the range the caller's card shows in place of one it hides, which their edits of the range are made on. The
    // item and its profile are locked above, so a corrected sex or birth date waits for this accept
    let mut card_range = None;
    if let Some(profile_id) = item.profile_id
        && edits.as_ref().is_some_and(|edits| {
            ["shown_range", "printed_ref_range", "ref_low", "ref_high"]
                .iter()
                .any(|key| edits.get(key).is_some())
        })
    {
        let perm = review_permission(&mut tx, principal, profile_id).await?;
        card_range = ownhealth_normalize::hidden_card_range(&mut tx, &perm, &item.payload).await?;
    }
    let user_id = principal.user_id.unwrap_or_default();
    let mut apply = (*tx).begin().await?;
    let accepted = if card_range.is_some() || seen_version.is_some() {
        let card = review::OnCard {
            range: card_range,
            seen_version,
        };
        review::accept_on_card(&mut apply, item_id, user_id, edits.as_ref(), card).await
    } else {
        review::accept_with(
            &mut apply,
            &rt.blobs,
            item_id,
            user_id,
            edits.as_ref(),
            locked_move.as_ref(),
            can_touch_cycle,
        )
        .await
    };
    let created = match accepted {
        Ok(ids) => {
            apply.commit().await?;
            ids
        }
        // the profile's birth date changed while the export waited: nothing of the confirmation is
        // kept, the item now names the current dates (under the profile lock still held), and the
        // owner is asked again
        Err(Error::Review(m))
            if birth_date_hold && m == ownhealth_ingest_structured::apple_health::BIRTH_DATE_CHANGED =>
        {
            apply.rollback().await?;
            ownhealth_ingest_structured::apple_health::refresh_birth_date_hold(&mut tx, &item).await?;
            tx.commit().await?;
            return Err(Error::Review(m).into());
        }
        Err(error) => return Err(error.into()),
    };
    audit(&mut tx, principal, &item, "review_accept").await?;
    // the owner kept an export whose birth date is one day off the profile's: the audit names the pair
    // this accept stored on the document, which is the pair the owner was shown. None when nothing was
    // left to confirm (the profile meanwhile carries the export's date) or the export moved instead.
    if birth_date_hold
        && let Some(pair) = ownhealth_ingest_structured::apple_health::recorded_by(&mut tx, &item).await?
    {
        let mut e = review_audit(principal, "apple_health_birth_date_confirm");
        e.profile_id = item.profile_id;
        e.resource_type = Some("document".into());
        e.resource_ids = Some(
            item.document_id
                .iter()
                .map(Uuid::to_string)
                .chain([item.id.to_string()])
                .collect(),
        );
        e.args_summary = Some(format!(
            "export birth date {}; profile birth date {}",
            pair.export, pair.profile
        ));
        write_audit(&mut tx, &e).await?;
    }
    let mut out = json!({"id": item_id, "status": "accepted", "result_ids": created});
    if item.kind == intake::ADOPT {
        // the parent links the adoption dropped because they would close a cycle (#328 review round
        // 5), the ones the approver sees as the pedigree shows them (round 15)
        out[intake::DROPPED_EDGES] =
            intake::dropped_shown(&mut tx, &item, principal.user_id.unwrap_or_default()).await?;
    }
    tx.commit().await?;
    Ok(Json(out))
}

async fn audit_mcp_change_conflict(conn: &mut PgConnection, principal: &Principal, item: &ReviewItem) -> R<()> {
    let mut event = review_audit(principal, "mcp_change_accept_conflict");
    event.profile_id = item.profile_id;
    event.resource_type = Some("proposal".into());
    event.resource_ids = Some(vec![item.id.to_string()]);
    event.result_kind = Some("denied".into());
    write_audit(conn, &event).await?;
    Ok(())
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
    let item = lock_changeable_item(&mut tx, principal, item_id).await?;
    refuse_another_account(principal, &body)?;
    review::reject(&mut tx, item_id, principal.user_id.unwrap_or_default(), &reason).await?;
    audit(&mut tx, principal, &item, "review_reject").await?;
    let removed = settle_upload(&mut tx, principal, &item).await?;
    tx.commit().await?;
    Ok(Json(closed(item_id, "rejected", removed)))
}

async fn reopen(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(item_id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> R<Json<Value>> {
    let principal = &caller.0;
    let item_id = uuid_path("item_id", &item_id)?;
    let body = json_object(&headers, &bytes, false)?.unwrap_or_default();
    let mut tx = rt.pool.begin().await?;
    let item = lock_changeable_item(&mut tx, principal, item_id).await?;
    refuse_another_account(principal, &body)?;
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
    let body = json_object(&headers, &bytes, false)?;
    let mut e = Errors::new();
    let reason = match &body {
        // a body gives the reason, unless it only names the account of the page
        Some(body) if body.contains_key("reason") || !body.contains_key(review_page::AS) => {
            body_str(&mut e, body, "reason")
        }
        _ => None,
    };
    e.done()?;
    let body = body.unwrap_or_default();
    let mut tx = rt.pool.begin().await?;
    let item = lock_changeable_item(&mut tx, principal, item_id).await?;
    refuse_another_account(principal, &body)?;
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

/// An optional `YYYY-MM-DD` of a body.
fn body_day(e: &mut Errors, body: &Map<String, Value>, key: &str) -> Option<chrono::NaiveDate> {
    let (kind, message, input) = match body.get(key)? {
        Value::Null => return None,
        Value::String(s) => match chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            Ok(day) => return Some(day),
            Err(_) => (
                "date_from_datetime_parsing",
                "Input should be a valid date in the format YYYY-MM-DD",
                json!(s),
            ),
        },
        other => ("date_type", "Input should be a valid date", other.clone()),
    };
    e.push(kind, vec![json!("body"), json!(key)], message, input, None);
    None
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

/// The row's stored instant moved to `day`, keeping its clock and offset (`2026-03-11T08:15:00+01:00`
/// on 3 November is `2026-11-03T08:15:00+01:00`). A row with no readable instant takes midnight UTC, and so does one
/// without a date: its clock is the one of the import (#648).
fn on_day(item: &ReviewItem, day: chrono::NaiveDate) -> String {
    let at = item.payload["observation"]["effective_at"]
        .as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .filter(|_| !review::undated(&item.payload));
    match at.and_then(|at| day.and_time(at.time()).and_local_timezone(*at.offset()).single()) {
        Some(moved) => moved.to_rfc3339(),
        None => format!("{day}T00:00:00+00:00"),
    }
}

/// The body's `document_id`, a UUID.
fn body_document_id(e: &mut Errors, body: &Map<String, Value>) -> Option<Uuid> {
    match body.get("document_id") {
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
    }
}

/// #438: choose the order of a document's printed numeric dates (`11/03/2026`: 3 November or
/// 11 March) when its import could not tell. The choice is stored with the document and kept by every
/// later import; the document's held rows are dated again in it, and those that waited only for their
/// dates and pass every other check are accepted in the caller's name, as the import would have
/// accepted them. Accepted and rejected rows stay as they are. The same order again dates only the open rows
/// on another day than it gives whose date check failed or whose date was read in the other order. A changed value
/// that would replace an earlier result keeps that link only on the day of that result; on another day it waits as a
/// result of its own, and a person decides on it.
/// Needs `review` on the document's profile and the document's category on the caller's own grant,
/// like a bulk accept; a row the caller's own grant does not show is dated again, but never accepted
/// and never named in `held` or `released`.
async fn date_order(State(rt): State<Runtime>, caller: Caller, headers: HeaderMap, bytes: Bytes) -> R<Json<Value>> {
    use ownhealth_ingest_pdf::classify::DateOrder;
    let principal = &caller.0;
    let body = json_object(&headers, &bytes, true)?.unwrap_or_default();
    let mut e = Errors::new();
    let document_id = body_document_id(&mut e, &body);
    let loc = vec![json!("body"), json!("order")];
    let order = match body.get("order") {
        None => {
            e.missing(loc, Value::Object(body.clone()));
            None
        }
        Some(v) => {
            let order = v.as_str().and_then(DateOrder::parse);
            if order.is_none() {
                e.push(
                    "literal_error",
                    loc,
                    "Input should be 'day_first' or 'month_first'",
                    v.clone(),
                    Some(json!({"expected": "'day_first' or 'month_first'"})),
                );
            }
            order
        }
    };
    e.done()?;
    let (document_id, order) = (document_id.unwrap_or_default(), order.unwrap_or_default());

    let mut tx = rt.pool.begin().await?;
    let no_doc = || Fail::Api(ApiError::new(StatusCode::NOT_FOUND, "not_found", "No such document."));
    let state = review_locks::lock_document_for_change(&mut tx, document_id, None).await?;
    let Some(Some(profile_id)) = state.owner else {
        return Err(no_doc());
    };
    let doc = match super::documents::visible_document(&mut tx, principal, document_id, None, false).await {
        Ok(doc) => doc,
        Err(err) if err.status == StatusCode::NOT_FOUND => return Err(no_doc()),
        Err(err) => return Err(err.into()),
    };
    if !doc.perm.can("review") {
        return Err(cannot_review(&doc.perm));
    }
    doc.may_change("review", "review on this profile")?;
    refuse_another_account(principal, &body)?;
    let own = doc.perm.own_only();
    let closed = rows_of_unread_results(&mut tx, &own, document_id).await?;
    let change = ownhealth_ingest_pdf::date_order::set_date_order(
        &mut tx,
        document_id,
        order,
        principal.user_id.unwrap_or_default(),
        rt.settings.auto_accept_threshold,
        &|item| visible(item, &own) && !closed.contains(&item.id),
    )
    .await?;
    if change.changed {
        let mut a = AuditEvent::new(principal.actor_kind(), "ui", "review_date_order");
        a.actor_id = principal.user_id;
        a.tool = Some("review".into());
        a.profile_id = Some(profile_id);
        a.resource_type = Some("document".into());
        a.resource_ids = Some(vec![document_id.to_string()]);
        a.rows_out = Some(i32::try_from(change.released.len()).unwrap_or(i32::MAX));
        write_audit(&mut tx, &a).await?;
    }
    tx.commit().await?;
    Ok(Json(json!({
        "document_id": document_id,
        "order": change.order.as_str(),
        "changed": change.changed,
        "collected_at": change
            .collected_at
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        "dates": change.dates,
        "released": change.released,
        "held": change.held,
    })))
}

/// The open rows of the document that would replace a result `own` does not read, or did before an answer moved
/// them. Such a row is named to nobody who may not read that result, and none of them decides on it. Call it under
/// a lock that keeps every decision off the document, or once the rows to decide on are locked: a row that was
/// reopened just before is then among them.
async fn rows_of_unread_results(conn: &mut PgConnection, own: &Permission, document_id: Uuid) -> R<HashSet<Uuid>> {
    let replaced = ownhealth_ingest_pdf::date_order::replaced_results(&mut *conn, document_id).await?;
    let ids: Vec<Uuid> = replaced.iter().filter_map(|(_, old)| *old).collect();
    let unreadable = ownhealth_normalize::unreadable_observations(conn, own, &ids).await?;
    Ok(replaced
        .into_iter()
        .filter(|(_, old)| old.is_none_or(|old| unreadable.contains(&old)))
        .map(|(item, _)| item)
        .collect())
}

async fn bulk_accept(State(rt): State<Runtime>, caller: Caller, headers: HeaderMap, bytes: Bytes) -> R<Json<Value>> {
    let principal = &caller.0;
    let body = json_object(&headers, &bytes, true)?.unwrap_or_default();
    let mut e = Errors::new();
    let document_id = body_document_id(&mut e, &body);
    let min_row_conf = body_float(&mut e, &body, "min_row_conf", 0.0);
    // the collection date the person picked for a document held for its dates (#453): every row
    // accepted here takes that day, at the clock and offset it was read with
    let collected_on = body_day(&mut e, &body, "collected_on").filter(|day| {
        let future = *day > Utc::now().date_naive();
        if future {
            e.push(
                "date_future",
                vec![json!("body"), json!("collected_on")],
                "Date should be in the past",
                json!(body["collected_on"]),
                None,
            );
        }
        !future
    });
    e.done()?;
    let document_id = document_id.unwrap_or_default();

    let mut tx = rt.pool.begin().await?;
    let no_doc = || Fail::Api(ApiError::new(StatusCode::NOT_FOUND, "not_found", "No such document."));
    let profile_id = review_locks::lock_assigned_document(&mut tx, document_id)
        .await?
        .ok_or_else(no_doc)?;
    let doc = match super::documents::visible_document(&mut tx, principal, document_id, None, false).await {
        Ok(doc) => doc,
        Err(err) if err.status == StatusCode::NOT_FOUND => return Err(no_doc()),
        Err(err) => return Err(err.into()),
    };
    if !doc.perm.can("review") {
        return Err(cannot_review(&doc.perm));
    }
    doc.may_change("review", "review on this profile")?;
    refuse_another_account(principal, &body)?;
    let own = doc.perm.own_only();
    // A clinical archive PDF row is reconciled in the archive preview only, never in bulk.
    let items = review::lock_bulk_candidates(
        &mut tx,
        document_id,
        profile_id,
        min_row_conf,
        collected_on.is_some(),
        |item| visible(item, &own) && !review::archive_pdf(item),
    )
    .await?;
    let closed = rows_of_unread_results(&mut tx, &own, document_id).await?;
    let mut accepted = Vec::new();
    // the instant the first accepted row moved to: the document takes it, so its collection date
    // is the day picked where the row was taken, whatever the offset (`00:30+02:00` stays that day)
    let mut moved_to: Option<String> = None;
    for item in items {
        if closed.contains(&item.id) {
            continue;
        }
        let moved = collected_on.map(|day| on_day(&item, day));
        let edits = moved.as_ref().map(|at| json!({"effective_at": at}));
        review::accept(&mut tx, item.id, principal.user_id.unwrap_or_default(), edits.as_ref()).await?;
        if moved_to.is_none() {
            moved_to = moved;
        }
        accepted.push(item.id);
    }
    if let (Some(day), Some(at)) = (collected_on, moved_to) {
        // the document follows the date picked for it, once a row took it
        sqlx::query(
            "update document set collected_at = $1::timestamptz, \
             flags = flags || jsonb_build_object('dates', coalesce(flags->'dates', '{}'::jsonb) \
               || jsonb_build_object('chosen', $2::text)) where id = $3",
        )
        .bind(at)
        .bind(day.format("%Y-%m-%d").to_string())
        .bind(document_id)
        .execute(&mut *tx)
        .await?;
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

#[doc(hidden)]
pub fn mcp_change_result_filter<'a>(
    perms: &'a [Permission],
    item: &'a ReviewItem,
) -> Option<(&'a Permission, &'a str)> {
    let perm = item
        .profile_id
        .and_then(|pid| perms.iter().find(|p| p.profile.id == pid))?;
    let record_kind = item.payload.pointer("/draft/record_kind").and_then(Value::as_str)?;
    Some((perm, record_kind))
}

#[doc(hidden)]
pub async fn render_review_item_for_test(
    conn: &mut PgConnection,
    perms: &[Permission],
    item: &ReviewItem,
) -> ownhealth_core::Result<Option<Value>> {
    item_out(conn, perms, item, &ReviewBatch::default(), &CycleResultBatch::default())
        .await
        .map_err(|_| ownhealth_core::Error::Invalid("item_out failed".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepted_mcp_item(profile_id: Option<Uuid>, payload: Value) -> ReviewItem {
        ReviewItem {
            id: Uuid::new_v4(),
            household_id: None,
            profile_id,
            kind: ownhealth_core::review::MCP_CHANGE_KIND.into(),
            reasons: Vec::new(),
            document_id: None,
            candidate_row_id: None,
            observation_id: None,
            ref_table: None,
            ref_id: None,
            payload,
            row_conf: None,
            proposed_by_token: None,
            context_documents: None,
            context_src_ids: None,
            status: "accepted".into(),
            decided_by: None,
            decided_at: None,
            decision_reason: None,
            result_ids: Some(vec![Uuid::new_v4()]),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn mcp_change_result_filter_returns_none_without_matching_permission() {
        let profile_id = Uuid::new_v4();
        let with_kind = accepted_mcp_item(Some(profile_id), json!({"draft": {"record_kind": "condition"}}));
        assert!(mcp_change_result_filter(&[], &with_kind).is_none());

        let without_kind = accepted_mcp_item(Some(profile_id), json!({"draft": {}}));
        assert!(mcp_change_result_filter(&[], &without_kind).is_none());

        let no_profile = accepted_mcp_item(None, json!({"draft": {"record_kind": "condition"}}));
        assert!(mcp_change_result_filter(&[], &no_profile).is_none());
    }
}
