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
//! POST /api/review/{id}/recheck        current FHIR Observation checks; no approval
//! POST /api/review/bulk-accept         {"document_id": uuid, "min_row_conf": 0.0, "collected_on": "YYYY-MM-DD" | null}
//! POST /api/review/date-order          {"document_id": uuid, "order": "day_first" | "month_first"}
//! ```
//!
//! An item on a profile the caller cannot review, whose held values the caller's scopes would not
//! show, or whose document the caller could not open (a pull's grouped item), answers 404 like an
//! unknown id. So does a sync-gap alert on a profile the caller does not manage. A `document_id`
//! filter on a document the caller cannot read lists nothing, as one on an unknown document does.

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use ownhealth_core::access::{Permission, Principal, accessible_profiles, effective_permission};
use ownhealth_core::audit::{AuditEvent, write_audit, write_audit_at};
use ownhealth_core::cycle_reach::ReviewBatch;
use ownhealth_core::family::intake;
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_core::review_locks::{self, Decision};
use ownhealth_core::{Error, Runtime};
use ownhealth_mcp::review_shown::{
    SOURCE_GAP, Scan, count_shown_by_kind, gap_review_profiles, household_item_shows, imaging_review_profiles,
    opens_document_in, opens_review_documents, record_replaced_read, rederive_row_withheld, shows_household_items,
    visible,
};
pub(super) use ownhealth_mcp::review_shown::{count_shown, count_shown_on_profile, shown_per_document};
use serde_json::{Map, Value, json};
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

use crate::Caller;
use crate::error::ApiError;
use crate::routes::auth::{Fail, R};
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
    if item.kind == ownhealth_core::review::MCP_CHANGE_KIND {
        if let Some(payload) = out.get_mut("payload").and_then(Value::as_object_mut) {
            payload.shift_remove(ownhealth_mcp::tools::change::RECORD_SOURCE_ACCESS_FIELD);
            let perm = item
                .profile_id
                .and_then(|pid| perms.iter().find(|p| p.profile.id == pid));
            ownhealth_mcp::tools::change::settle_checks(conn, perm, payload).await?;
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
        show_held_judgement(conn, perms, item, &mut out).await?;
        if let Some(perm) = item
            .profile_id
            .and_then(|pid| perms.iter().find(|p| p.profile.id == pid))
        {
            record_replaced_read(conn, item, perm).await?;
        }
    }
    if let Some(src) = out
        .get_mut("payload")
        .and_then(|payload| payload.get_mut("src"))
        .and_then(Value::as_object_mut)
    {
        src.shift_remove("fhir_bundle_key");
    }
    // a held fact names the issuer that sent it in its source label and alias group: shown on the
    // terms of its own document, as the accepted row would show it to this reader
    if let Some(payload) = out.get_mut("payload") {
        shown_payload_issuer(conn, perms, item, payload).await?;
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
    Ok(Some(Value::Object(out)))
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

/// A result a review item holds (a candidate row, an amended report, each row an agent proposes) was
/// judged as if no pregnancy were recorded, as a stored row is (issue 517). When a band for pregnancy
/// could judge it, it is shown as a stored row is ([`ownhealth_normalize::show_judgements`]). A
/// reviewer without read:sensitive for its category is shown it unassessed, with no range check, and
/// without the reasons and the note that only a range check gave: the item reads the same whether or
/// not a pregnancy is recorded (issue 432). Any other reviewer is shown it unassessed when a recorded
/// pregnancy covers its date, with the check that says why. An agent's change to one record holds no
/// judged result, only checks ([`ownhealth_mcp::tools::change::settle_checks`]).
///
/// A check that a held result repeats or contradicts an accepted one names that one, so it is shown only to
/// a reviewer who may read it ([`show_held_match`], issues 550 and 551). A caller with no permission on the item's
/// profile is shown none.
async fn show_held_judgement(
    conn: &mut PgConnection,
    perms: &[Permission],
    item: &ReviewItem,
    out: &mut Map<String, Value>,
) -> R<()> {
    let perm = item
        .profile_id
        .and_then(|pid| perms.iter().find(|p| p.profile.id == pid));
    let Some(payload) = out.get_mut("payload") else {
        return Ok(());
    };
    let mut withheld = WithheldReasons::default();
    let mut days = None;
    if payload.get("observation").is_some_and(Value::is_object) {
        show_held_row(conn, perm, payload, &mut days, &mut withheld).await?;
    } else if let Some(rows) = payload.get_mut("rows").and_then(Value::as_array_mut) {
        for row in rows {
            show_held_row(conn, perm, row, &mut days, &mut withheld).await?;
        }
    }
    if !withheld.any {
        return Ok(());
    }
    if !withheld.failed
        && let Some(why_not) = payload.get_mut("why_not").and_then(Value::as_array_mut)
    {
        why_not.retain(|why| why.as_str() != Some("a check failed"));
    }
    if let Some(reasons) = out.get_mut("reasons").and_then(Value::as_array_mut) {
        reasons.retain(|reason| {
            reason
                .as_str()
                .is_none_or(|reason| !withheld.dropped.contains(reason) || withheld.kept.contains(reason))
        });
        for reason in withheld.added {
            if !reasons.contains(&json!(reason)) {
                reasons.push(json!(reason));
                // in the order a proposal is stored with, so the place of a reason tells nothing
                reasons.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            }
        }
    }
    Ok(())
}

/// The reasons of a held item as its card shows them to `perm`, for a view that lists them without the card.
pub(super) async fn shown_reasons(conn: &mut PgConnection, perm: &Permission, item: &ReviewItem) -> R<Vec<String>> {
    let mut out = Map::new();
    out.insert("payload".into(), item.payload.clone());
    out.insert("reasons".into(), json!(item.reasons));
    show_held_judgement(conn, std::slice::from_ref(perm), item, &mut out).await?;
    let reasons = out.get("reasons").and_then(Value::as_array).into_iter().flatten();
    Ok(reasons.filter_map(Value::as_str).map(String::from).collect())
}

/// What the results of one item leave of its reasons once range checks are withheld from a reviewer:
/// the reasons only a withheld range check gave (`dropped`), those another failed check gives
/// (`kept`), whether one of those failed at all, and the reasons of the checks added for this reviewer.
#[derive(Default)]
struct WithheldReasons {
    any: bool,
    dropped: BTreeSet<String>,
    kept: BTreeSet<String>,
    added: BTreeSet<String>,
    failed: bool,
}

/// [`show_held_judgement`] for one held result: `row` has its `observation` and its `checks`. `days`
/// are the recorded pregnancies, read once for the item and only for a reviewer who may read them.
async fn show_held_row(
    conn: &mut PgConnection,
    perm: Option<&Permission>,
    row: &mut Value,
    days: &mut Option<ownhealth_normalize::PregnantDays>,
    withheld: &mut WithheldReasons,
) -> R<()> {
    let date = ownhealth_core::review::payload_date(row);
    let Some(row) = row.as_object_mut() else {
        return Ok(());
    };
    ownhealth_core::review::settle_legacy_checks(row);
    // whether the result is shown unassessed, and whether a recorded pregnancy is why
    let (mut withhold, mut covered) = (false, false);
    if let Some(perm) = perm
        && let Some(observation) = row.get_mut("observation").and_then(Value::as_object_mut)
    {
        let category = observation
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or("laboratory");
        let reads_sensitive = perm.may_read_sensitive(ownhealth_core::observations::category_scope(category));
        let basis: Option<ownhealth_normalize::RefBasis> = observation
            .get("ref_basis")
            .and_then(|basis| serde_json::from_value(basis.clone()).ok());
        let banded = ownhealth_normalize::pregnancy_band_could_judge(
            observation.get("printed_ref_range").and_then(Value::as_str),
            basis.as_ref(),
            perm.profile.sex_at_birth.as_deref(),
        );
        if banded && reads_sensitive {
            if days.is_none() {
                *days = Some(ownhealth_normalize::PregnantDays::load(&mut *conn, perm.profile.id, None).await?);
            }
            if date.is_some_and(|date| days.as_ref().is_some_and(|days| days.covers(date))) {
                let flag = ownhealth_normalize::unjudged_flag(
                    basis.as_ref(),
                    observation.get("printed_flag").and_then(Value::as_str),
                );
                ownhealth_normalize::withhold_held_assessment(observation);
                observation.insert("interpretation".into(), json!(flag));
                (withhold, covered) = (true, true);
            }
        } else if banded {
            ownhealth_normalize::withhold_held_assessment(observation);
            withhold = true;
        }
    }
    withheld.any |= withhold;
    show_held_match(&mut *conn, perm, row, withheld).await?;
    // the checks that tell how the range judged an unassessed result go, with the reasons only they
    // gave; every other failed check of the item keeps its reason
    if let Some(checks) = row.get_mut("checks").and_then(Value::as_array_mut) {
        checks.retain(|check| {
            let range = withhold && ownhealth_normalize::check_tells_judgement(check);
            if check.get("ok").and_then(Value::as_bool) != Some(true) {
                let reason = check
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty())
                    .map(str::to_string);
                if range {
                    withheld.dropped.extend(reason);
                } else {
                    withheld.failed = true;
                    withheld.kept.extend(reason);
                }
            }
            !range
        });
        if covered {
            let why = ownhealth_normalize::pregnancy_unjudged_check();
            withheld.failed = true;
            withheld.kept.extend(why.reason.clone());
            checks.push(serde_json::to_value(why).map_err(Error::from)?);
        }
    }
    Ok(())
}

/// Which stored result a held row is said to repeat or contradict: one this reviewer may read. A row whose own
/// checks do not tell of all its matches holds them all, the one that counts first
/// ([`ownhealth_core::review::HIDDEN_CHECKS`]). When the reviewer may not read all its own checks tell of, or
/// the first match is not among them (an agent was not told of it), the first readable one is shown in place of
/// them, so the row reads as if no other were on file. A match always comes after the other checks: its place
/// must not tell what the agent was told.
///
/// A row a PDF import held has one check for each result it matches
/// ([`ownhealth_core::review::STORED_MATCHES`]): every reviewer is shown those of the results they may read, in
/// place of the row's own. Neither field itself ever shows.
async fn show_held_match(
    conn: &mut PgConnection,
    perm: Option<&Permission>,
    row: &mut Map<String, Value>,
    withheld: &mut WithheldReasons,
) -> R<()> {
    let all = row.shift_remove(review::HIDDEN_CHECKS);
    let all = all.as_ref().and_then(Value::as_array);
    let stored = row.shift_remove(review::STORED_MATCHES);
    let stored = stored.as_ref().and_then(Value::as_array);
    let Some(checks) = row.get("checks").and_then(Value::as_array) else {
        return Ok(());
    };
    let matches =
        |check: &Value| check["ok"] != true && check["name"].as_str().is_some_and(ownhealth_normalize::matches_result);
    let told: Vec<Value> = checks.iter().filter(|check| matches(check)).cloned().collect();
    let observation = row.get("observation").unwrap_or(&Value::Null);
    let mut shown = Vec::new();
    if let Some(perm) = perm {
        // a check that names no result is not among the stored ones: it keeps its own rule
        let unnamed = told
            .iter()
            .filter(|check| stored.is_none() || ownhealth_normalize::matched_observation(check).is_none());
        for check in stored.into_iter().flatten().chain(unnamed) {
            if match_readable(&mut *conn, perm, observation, check).await? {
                shown.push(check.clone());
            }
        }
        if stored.is_none()
            && let Some(all) = all
            && (shown.len() < told.len() || all.first() != told.first())
        {
            shown.clear();
            for check in all {
                if match_readable(&mut *conn, perm, observation, check).await? {
                    shown.push(check.clone());
                    break;
                }
            }
        }
        // shown only because of emergency access: that is a use of it, also when the row itself is not
        if perm.emergency.is_some() {
            let own = perm.own_only();
            for check in &shown {
                if !match_readable(&mut *conn, &own, observation, check).await? {
                    perm.read_scopes();
                    break;
                }
            }
        }
    }
    if let Some(checks) = row.get_mut("checks").and_then(Value::as_array_mut) {
        checks.retain(|check| !matches(check));
        checks.extend(shown.iter().cloned());
    }
    if shown == told {
        return Ok(());
    }
    let reasons = |checks: &[Value]| -> Vec<String> {
        let reasons = checks.iter().filter_map(|check| check["reason"].as_str());
        reasons.filter(|reason| !reason.is_empty()).map(String::from).collect()
    };
    withheld.any = true;
    withheld.dropped.extend(reasons(&told));
    withheld.added.extend(reasons(&shown));
    Ok(())
}

/// Whether `perm` may be shown a check of a held row that tells of a stored result: the one it names, or, from
/// an import that did not name it yet, every one it can be about.
async fn match_readable(conn: &mut PgConnection, perm: &Permission, observation: &Value, check: &Value) -> R<bool> {
    Ok(match ownhealth_normalize::matched_observation(check) {
        Some(id) => ownhealth_normalize::observations_readable(conn, perm, &[id]).await?,
        None => ownhealth_normalize::unnamed_match_readable(conn, perm, observation, check).await?,
    })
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
        }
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
    // to show ([`rederive_row_withheld`])
    let by_id: HashMap<Uuid, RederiveObsRow> = fetched
        .into_iter()
        .filter(|r| {
            !rederive_row_withheld(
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
        if held {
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
    // no more rows. Each item passes its visibility checks (`visible`, `opens_document_in`, and
    // `cycle.review_item`) before `offset` is counted, so skipped rows never run `item_out`'s
    // result-id filter, hidden items never consume page slots, and the audit names the exact items
    // returned.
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
            let show = match i.profile_id {
                None => household_item_shows(&i, shows_household_items(counted.iter().copied())),
                Some(pid) => match by_profile.get(&pid) {
                    Some(p) => visible(&i, p) && opens_document_in(&mut tx, &i, p, &cycle).await?,
                    None => false,
                },
            };
            if !show {
                continue;
            }
            let reads = i
                .profile_id
                .and_then(|pid| by_profile.get(&pid).copied())
                .is_some_and(ownhealth_core::cycle_reach::reads);
            if cycle.review_item(&mut tx, reads, &i).await?.is_none() {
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
    use ownhealth_core::documents::import_transfer;
    let found = review::get_item(&mut *rt.pool.acquire().await?, item_id).await?;
    if let Some(item) = found.as_ref().filter(|item| {
        item.kind == review::MCP_CHANGE_KIND && item.ref_table.as_deref() == Some(import_transfer::REF_TABLE)
    }) {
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
    if review::archive_pdf(&item) {
        return Err(Error::Review(ARCHIVE_REVIEW_REQUIRED.into()).into());
    }
    // a document_identity accept moves the document, its files with it (ingest-pdf assign_locked_document)
    let birth_date_hold = ownhealth_ingest_structured::apple_health::holds_birth_date(&item);
    let mut apply = (*tx).begin().await?;
    let accepted = review::accept_with(
        &mut apply,
        &rt.blobs,
        item_id,
        principal.user_id.unwrap_or_default(),
        edits.as_ref(),
        locked_move.as_ref(),
        can_touch_cycle,
    )
    .await;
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
    let item = lock_changeable_item(&mut tx, principal, item_id).await?;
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
    let item = lock_changeable_item(&mut tx, principal, item_id).await?;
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

/// The row's stored instant moved to `day`, keeping its clock and offset (`2026-03-11T08:15:00+01:00`
/// on 3 November is `2026-11-03T08:15:00+01:00`). A row with no readable instant takes midnight UTC.
fn on_day(item: &ReviewItem, day: chrono::NaiveDate) -> String {
    let at = item.payload["observation"]["effective_at"]
        .as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok());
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
/// accepted them. Accepted and rejected rows stay as they are. The same order again changes nothing.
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
    let own = doc.perm.own_only();
    let change = ownhealth_ingest_pdf::date_order::set_date_order(
        &mut tx,
        document_id,
        order,
        principal.user_id.unwrap_or_default(),
        rt.settings.auto_accept_threshold,
        &|item| visible(item, &own),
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

async fn bulk_accept(State(rt): State<Runtime>, caller: Caller, headers: HeaderMap, bytes: Bytes) -> R<Json<Value>> {
    let principal = &caller.0;
    let body = json_object(&headers, &bytes, true)?.unwrap_or_default();
    let mut e = Errors::new();
    let document_id = body_document_id(&mut e, &body);
    let min_row_conf = body_float(&mut e, &body, "min_row_conf", 0.0);
    // the collection date the person picked for a document held for its dates (#453): every row
    // accepted here takes that day, at the clock and offset it was read with
    let collected_on = match body.get("collected_on") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            Ok(day) if day > Utc::now().date_naive() => {
                e.push(
                    "date_future",
                    vec![json!("body"), json!("collected_on")],
                    "Date should be in the past",
                    json!(s),
                    None,
                );
                None
            }
            Ok(day) => Some(day),
            Err(_) => {
                e.push(
                    "date_from_datetime_parsing",
                    vec![json!("body"), json!("collected_on")],
                    "Input should be a valid date in the format YYYY-MM-DD",
                    json!(s),
                    None,
                );
                None
            }
        },
        Some(other) => {
            e.push(
                "date_type",
                vec![json!("body"), json!("collected_on")],
                "Input should be a valid date",
                other.clone(),
                None,
            );
            None
        }
    };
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
    let mut accepted = Vec::new();
    // the instant the first accepted row moved to: the document takes it, so its collection date
    // is the day picked where the row was taken, whatever the offset (`00:30+02:00` stays that day)
    let mut moved_to: Option<String> = None;
    for item in items {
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
