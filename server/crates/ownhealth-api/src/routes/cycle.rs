//! Cycle history REST routes: the history view, stored periods, the version chain of a daily entry,
//! and the CSV import with its preview (`docs/cycle-csv.md`).
//!
//! Every route needs `read:records` and `read:sensitive` on the same grant, like the daily entries
//! in `private_records`. Writes need a browser session (`Caller` rejects PATs), the `write` action,
//! and `read:sensitive` on the caller's own grant (the core checks).

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::Runtime;
use ownhealth_core::access::{CYCLE_DATA, Permission, Principal, PrincipalKind};
use ownhealth_core::audit::{AuditEvent, write_audit, write_audit_at};
use ownhealth_core::cycle_csv::{self as csvi, ImportSource, Resolution};
use ownhealth_core::cycle_history::{self as ch, CycleIntervalIn, CycleIntervalRow};
use ownhealth_core::documents::{CYCLE_DOC_TYPE, NewDocument, create_document};
use ownhealth_core::notes::LifecycleFilter;
use ownhealth_core::private_records::{self as pr, CYCLE_SYMPTOMS, CycleEntryRow, CycleListFilter};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::ApiError;
use crate::extract::Caller;

/// A CSV of [`csvi::CSV_MAX_BYTES`] sent as a JSON string: a control character the parser allows
/// takes six bytes as a `\u00XX` escape, so the body may be six times the file, plus the filename,
/// fingerprint, reason and choices of one request (a choice per row at most).
const IMPORT_BODY_MAX: usize = 6 * csvi::CSV_MAX_BYTES + 256 * 1024;

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/cycle/history", get(history))
        .route("/profiles/{p}/cycle/export", get(export_csv))
        .route("/profiles/{p}/cycle/{entry_id}/versions", get(entry_versions))
        .route("/profiles/{p}/cycle/intervals", get(list_intervals).post(add_interval))
        .route("/profiles/{p}/cycle/intervals/{interval_id}", get(get_interval))
        .route(
            "/profiles/{p}/cycle/intervals/{interval_id}/correct",
            post(correct_interval),
        )
        .route(
            "/profiles/{p}/cycle/intervals/{interval_id}/retract",
            post(retract_interval),
        )
        .route(
            "/profiles/{p}/cycle/import/preview",
            post(import_preview).layer(DefaultBodyLimit::max(IMPORT_BODY_MAX)),
        )
        .route(
            "/profiles/{p}/cycle/import",
            post(import_commit).layer(DefaultBodyLimit::max(IMPORT_BODY_MAX)),
        )
}

type ApiResult = Result<(StatusCode, Json<Value>), ApiError>;

fn bad_input(msg: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", msg)
}

fn parse_uuid(v: &str, label: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(v).map_err(|_| bad_input(format!("Invalid {label} UUID.")))
}

fn parse_opt_date(v: Option<&str>, label: &str) -> Result<Option<NaiveDate>, ApiError> {
    match v.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => {
            let date = NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .map_err(|_| bad_input(format!("Invalid {label} date; expected YYYY-MM-DD.")))?;
            pr::validate_postgres_date(label, date)?;
            Ok(Some(date))
        }
    }
}

fn audit_event(principal: &Principal, perm: &Permission, action: &str, rtype: &str, ids: &[String]) -> AuditEvent {
    let via = if principal.kind == PrincipalKind::Token {
        "api"
    } else {
        "ui"
    };
    let mut ev = AuditEvent::new(principal.actor_kind(), via, action);
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.tool = Some("cycle".into());
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some(rtype.into());
    ev.resource_ids = Some(ids.to_vec());
    ev.rows_out = Some(i32::try_from(ids.len()).unwrap_or(i32::MAX));
    ev
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    action: &str,
    rtype: &str,
    ids: &[String],
) -> Result<(), ApiError> {
    write_audit(conn, &audit_event(principal, perm, action, rtype, ids)).await?;
    Ok(())
}

/// A transaction whose every query reads one snapshot, and the start of that read. A response built
/// from several queries (the history, the export) then never mixes two committed states, such as a
/// day without the period that one withdrawal removed with it. Its audit row goes in afterwards with
/// [`audit_at`]: the audit chain links a row at commit, which a repeatable read cannot do.
async fn snapshot(rt: &Runtime) -> Result<(sqlx::Transaction<'static, sqlx::Postgres>, DateTime<Utc>), ApiError> {
    let mut tx = rt.pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let read_at: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    Ok((tx, read_at))
}

/// The audit row of a [`snapshot`] read, in its own READ COMMITTED transaction, stamped with the
/// start of the read, before any byte of the answer is sent.
async fn audit_at(rt: &Runtime, event: &AuditEvent, read_at: DateTime<Utc>) -> Result<(), ApiError> {
    let mut tx = rt.pool.begin().await?;
    write_audit_at(&mut tx, event, Some(read_at)).await?;
    tx.commit().await?;
    Ok(())
}

async fn require_reader(conn: &mut PgConnection, caller: &Caller, p: &str) -> Result<Permission, ApiError> {
    caller.require(conn, p, Some("read:records"), None).await
}

async fn require_writer(conn: &mut PgConnection, caller: &Caller, p: &str) -> Result<Permission, ApiError> {
    caller.require(conn, p, Some("read:records"), Some("write")).await
}

fn ids<T>(rows: &[T], id: impl Fn(&T) -> Uuid) -> Vec<String> {
    rows.iter().map(|r| id(r).to_string()).collect()
}

/// Filter cycle entries and periods through the same source gate MCP uses
/// (`ownhealth_mcp::gate::hidden_record_sources`): a record is shown only when its primary source
/// and every live corroborating source are visible to `perm`. Returns the visible entries, visible
/// intervals, and their corroborating links.
async fn filter_visible_cycle(
    conn: &mut PgConnection,
    perm: &Permission,
    entries: Vec<CycleEntryRow>,
    intervals: Vec<CycleIntervalRow>,
) -> Result<(Vec<CycleEntryRow>, Vec<CycleIntervalRow>, ch::Corroboration), ApiError> {
    let entry_ids: Vec<Uuid> = entries.iter().map(|e| e.id).collect();
    let interval_ids: Vec<Uuid> = intervals.iter().map(|i| i.id).collect();
    let links = ch::corroborating_sources(&mut *conn, perm.profile.id, &entry_ids, &interval_ids).await?;
    let mut srcs: Vec<String> = entries
        .iter()
        .map(|e| e.src_id.clone())
        .chain(intervals.iter().map(|i| i.src_id.clone()))
        .chain(links.entries.values().flatten().cloned())
        .chain(links.intervals.values().flatten().cloned())
        .collect();
    srcs.sort();
    srcs.dedup();
    let hidden = ownhealth_mcp::gate::hidden_record_sources(&mut *conn, perm, &srcs).await?;
    let shown = |src: &str, row_links: Option<&Vec<String>>| {
        !hidden.contains_key(src) && row_links.is_none_or(|l| l.iter().all(|s| !hidden.contains_key(s)))
    };
    let mut entries: Vec<CycleEntryRow> = entries
        .into_iter()
        .filter(|e| shown(&e.src_id, links.entries.get(&e.id)))
        .collect();
    let mut intervals: Vec<CycleIntervalRow> = intervals
        .into_iter()
        .filter(|i| shown(&i.src_id, links.intervals.get(&i.id)))
        .collect();

    // Mask `superseded` state, `superseded_at`, and `status_reason` on a visible predecessor when
    // every transitive successor is hidden from `perm` and (for daily entries) no other visible
    // current entry exists on the same date, so a caller without `read:wearables` cannot infer
    // that a hidden correction exists without creating duplicate current entries on one day.
    let sup_entries: Vec<Uuid> = entries
        .iter()
        .filter(|e| e.status == "superseded")
        .map(|e| e.id)
        .collect();
    let sup_dates: Vec<NaiveDate> = entries
        .iter()
        .filter(|e| e.status == "superseded")
        .map(|e| e.entry_date)
        .collect();
    let sup_intervals: Vec<Uuid> = intervals
        .iter()
        .filter(|i| i.status == "superseded")
        .map(|i| i.id)
        .collect();
    if !sup_entries.is_empty() || !sup_intervals.is_empty() {
        let entry_succs: Vec<(Uuid, Uuid, String)> = if sup_entries.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as(
                "with recursive succ(root, id, src_id) as ( \
                     select supersedes, id, src_id from cycle_entry \
                      where profile_id = $1 and supersedes = any($2) \
                     union all \
                     select s.root, e.id, e.src_id from succ s \
                       join cycle_entry e on e.supersedes = s.id and e.profile_id = $1 \
                 ) \
                 select root, id, src_id from succ",
            )
            .bind(perm.profile.id)
            .bind(&sup_entries)
            .fetch_all(&mut *conn)
            .await?
        };
        let current_on_dates: Vec<(NaiveDate, Uuid, String)> = if sup_dates.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as(
                "select entry_date, id, src_id from cycle_entry \
                  where profile_id = $1 and status = 'current' and entry_date = any($2)",
            )
            .bind(perm.profile.id)
            .bind(&sup_dates)
            .fetch_all(&mut *conn)
            .await?
        };
        let interval_succs: Vec<(Uuid, Uuid, String)> = if sup_intervals.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as(
                "with recursive succ(root, id, src_id) as ( \
                     select supersedes, id, src_id from cycle_interval \
                      where profile_id = $1 and supersedes = any($2) \
                     union all \
                     select s.root, i.id, i.src_id from succ s \
                       join cycle_interval i on i.supersedes = s.id and i.profile_id = $1 \
                 ) \
                 select root, id, src_id from succ",
            )
            .bind(perm.profile.id)
            .bind(&sup_intervals)
            .fetch_all(&mut *conn)
            .await?
        };
        let mut check_entry_ids: Vec<Uuid> = entry_succs
            .iter()
            .map(|(_, id, _)| *id)
            .chain(current_on_dates.iter().map(|(_, id, _)| *id))
            .collect();
        check_entry_ids.sort_unstable();
        check_entry_ids.dedup();
        let succ_interval_ids: Vec<Uuid> = interval_succs.iter().map(|(_, id, _)| *id).collect();
        let succ_links =
            ch::corroborating_sources(&mut *conn, perm.profile.id, &check_entry_ids, &succ_interval_ids).await?;
        let mut succ_srcs: Vec<String> = entry_succs
            .iter()
            .map(|(_, _, s)| s.clone())
            .chain(current_on_dates.iter().map(|(_, _, s)| s.clone()))
            .chain(interval_succs.iter().map(|(_, _, s)| s.clone()))
            .chain(succ_links.entries.values().flatten().cloned())
            .chain(succ_links.intervals.values().flatten().cloned())
            .collect();
        succ_srcs.sort();
        succ_srcs.dedup();
        let succ_hidden = ownhealth_mcp::gate::hidden_record_sources(&mut *conn, perm, &succ_srcs).await?;
        let mut has_entry_succ: HashSet<Uuid> = HashSet::new();
        let mut visible_entry_succ: HashSet<Uuid> = HashSet::new();
        for (pred, succ_id, src) in &entry_succs {
            has_entry_succ.insert(*pred);
            let is_hidden = succ_hidden.contains_key(src)
                || succ_links
                    .entries
                    .get(succ_id)
                    .is_some_and(|l| l.iter().any(|s| succ_hidden.contains_key(s)));
            if !is_hidden {
                visible_entry_succ.insert(*pred);
            }
        }
        let mut occupied_dates: HashSet<NaiveDate> = HashSet::new();
        for (day, cur_id, src) in &current_on_dates {
            let is_hidden = succ_hidden.contains_key(src)
                || succ_links
                    .entries
                    .get(cur_id)
                    .is_some_and(|l| l.iter().any(|s| succ_hidden.contains_key(s)));
            if !is_hidden {
                occupied_dates.insert(*day);
            }
        }
        // Pick at most the latest maskable superseded entry per date so one day never gets two current entries.
        let mut winner_by_date: HashMap<NaiveDate, (DateTime<Utc>, Uuid)> = HashMap::new();
        for e in &entries {
            if e.status == "superseded"
                && has_entry_succ.contains(&e.id)
                && !visible_entry_succ.contains(&e.id)
                && !occupied_dates.contains(&e.entry_date)
            {
                let key = (e.recorded_at, e.id);
                winner_by_date
                    .entry(e.entry_date)
                    .and_modify(|best| {
                        if key > *best {
                            *best = key;
                        }
                    })
                    .or_insert(key);
            }
        }
        let mask_entry_ids: HashSet<Uuid> = winner_by_date.values().map(|(_, id)| *id).collect();
        for e in &mut entries {
            if mask_entry_ids.contains(&e.id) {
                e.status = "current".into();
                e.superseded_at = None;
                e.status_reason = None;
            }
        }
        let mut has_interval_succ: HashSet<Uuid> = HashSet::new();
        let mut visible_interval_succ: HashSet<Uuid> = HashSet::new();
        for (pred, succ_id, src) in &interval_succs {
            has_interval_succ.insert(*pred);
            let is_hidden = succ_hidden.contains_key(src)
                || succ_links
                    .intervals
                    .get(succ_id)
                    .is_some_and(|l| l.iter().any(|s| succ_hidden.contains_key(s)));
            if !is_hidden {
                visible_interval_succ.insert(*pred);
            }
        }
        for i in &mut intervals {
            if i.status == "superseded" && has_interval_succ.contains(&i.id) && !visible_interval_succ.contains(&i.id) {
                i.status = "current".into();
                i.superseded_at = None;
                i.status_reason = None;
            }
        }
    }
    Ok((entries, intervals, links))
}

pub(crate) async fn filter_visible_entries(
    conn: &mut PgConnection,
    perm: &Permission,
    entries: Vec<CycleEntryRow>,
) -> Result<Vec<CycleEntryRow>, ApiError> {
    let (entries, _, _) = filter_visible_cycle(conn, perm, entries, Vec::new()).await?;
    Ok(entries)
}

/// Check that a cycle record target is visible on the caller's own grant before a REST write
/// (correction or retraction) modifies it; returns `NotFound` when hidden so a caller without
/// `read:wearables` cannot alter or probe CGM-backed cycle records.
pub(crate) async fn ensure_visible_cycle_target(
    conn: &mut PgConnection,
    perm: &Permission,
    table: &str,
    id: Uuid,
) -> Result<(), ApiError> {
    let own = perm.own_only();
    if !own.may_read_sensitive("read:records") {
        return Err(ownhealth_core::Error::access_denied(
            "insufficient_scope",
            "read:sensitive scope is required for cycle records.",
        )
        .into());
    }
    let src_id: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select src_id from {table} where id = $1 and profile_id = $2"
    )))
    .bind(id)
    .bind(own.profile.id)
    .fetch_optional(&mut *conn)
    .await?;
    let label = if table == "cycle_entry" {
        "No such cycle entry."
    } else {
        "No such cycle period."
    };
    let Some(src_id) = src_id else {
        return Err(ownhealth_core::Error::NotFound(label.into()).into());
    };
    let (entry_ids, interval_ids) = if table == "cycle_entry" {
        (vec![id], Vec::new())
    } else {
        (Vec::new(), vec![id])
    };
    let links = ch::corroborating_sources(&mut *conn, own.profile.id, &entry_ids, &interval_ids).await?;
    let row_links = if table == "cycle_entry" {
        links.entries.get(&id)
    } else {
        links.intervals.get(&id)
    };
    let mut srcs = vec![src_id.clone()];
    if let Some(extra) = row_links {
        srcs.extend(extra.iter().cloned());
    }
    srcs.sort();
    srcs.dedup();
    let hidden = ownhealth_mcp::gate::hidden_record_sources(&mut *conn, &own, &srcs).await?;
    if hidden.contains_key(&src_id) || row_links.is_some_and(|l| l.iter().any(|s| hidden.contains_key(s))) {
        return Err(ownhealth_core::Error::NotFound(label.into()).into());
    }
    Ok(())
}

async fn filter_visible_intervals(
    conn: &mut PgConnection,
    perm: &Permission,
    intervals: Vec<CycleIntervalRow>,
) -> Result<Vec<CycleIntervalRow>, ApiError> {
    let (_, intervals, _) = filter_visible_cycle(conn, perm, Vec::new(), intervals).await?;
    Ok(intervals)
}

async fn hidden_cycle_ids(conn: &mut PgConnection, perm: &Permission) -> Result<HashSet<Uuid>, ApiError> {
    let entries = pr::list_cycle_entries(&mut *conn, perm, &CycleListFilter::default()).await?;
    let intervals = ch::list_intervals(&mut *conn, perm, &CycleListFilter::default()).await?;
    let all_ids: HashSet<Uuid> = entries
        .iter()
        .map(|e| e.id)
        .chain(intervals.iter().map(|i| i.id))
        .collect();
    let (vis_entries, vis_intervals, _) = filter_visible_cycle(conn, perm, entries, intervals).await?;
    let vis_ids: HashSet<Uuid> = vis_entries
        .iter()
        .map(|e| e.id)
        .chain(vis_intervals.iter().map(|i| i.id))
        .collect();
    Ok(all_ids.difference(&vis_ids).copied().collect())
}

async fn gate_overlap_error(
    conn: &mut PgConnection,
    perm: &Permission,
    input: &CycleIntervalIn,
    skip: Option<Uuid>,
    err: ownhealth_core::Error,
) -> ApiError {
    if matches!(&err, ownhealth_core::Error::Coded(c) if c.code == ch::OVERLAP_CODE) {
        let Ok(valid) = ch::validate_interval(input) else {
            return ch::generic_overlap_error().into();
        };
        let Ok(overlap) = ch::overlapping_periods(&mut *conn, perm.profile.id, &valid, skip).await else {
            return ch::generic_overlap_error().into();
        };
        let Some(other) = overlap.first() else {
            return ch::generic_overlap_error().into();
        };
        let visible = filter_visible_intervals(&mut *conn, perm, vec![other.clone()])
            .await
            .unwrap_or_default();
        if visible.is_empty() {
            return ch::generic_overlap_error().into();
        }
    }
    err.into()
}

pub(crate) fn entry_json(row: &CycleEntryRow) -> Value {
    json!({
        "id": row.id,
        "date": row.entry_date,
        "flow": row.flow,
        "pain": row.pain,
        "symptoms": row.symptoms,
        "note": row.note,
        "lifecycle": row.status,
        "status_reason": row.status_reason,
        "supersedes": row.supersedes,
        "src": row.src_id,
        "recorded_at": row.recorded_at.to_rfc3339(),
    })
}

pub(crate) fn interval_json(row: &CycleIntervalRow) -> Value {
    json!({
        "id": row.id,
        "start_on": row.start_on,
        "end_on": row.end_on,
        "start_precision": row.start_precision,
        "end_precision": row.end_precision,
        "classification": row.classification,
        "lifecycle": row.status,
        "status_reason": row.status_reason,
        "supersedes": row.supersedes,
        "src": row.src_id,
        "recorded_at": row.recorded_at.to_rfc3339(),
    })
}

// ------------------------------------------------------------------- History ----

#[derive(Debug, Deserialize)]
struct HistoryQuery {
    from: Option<String>,
    to: Option<String>,
    as_of: Option<String>,
}

async fn history(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<HistoryQuery>,
) -> ApiResult {
    let from = parse_opt_date(q.from.as_deref(), "from")?;
    let to = parse_opt_date(q.to.as_deref(), "to")?;
    let as_of = parse_opt_date(q.as_of.as_deref(), "as_of")?.unwrap_or_else(|| Utc::now().date_naive());
    let (mut tx, read_at) = snapshot(&rt).await?;
    let perm = require_reader(&mut tx, &caller, &p).await?;
    let (from, to) = ch::history_range(from, to, as_of)?;
    let all_filter = CycleListFilter {
        lifecycle: LifecycleFilter::All,
        ..CycleListFilter::default()
    };
    let all_entries = pr::list_cycle_entries(&mut tx, &perm, &all_filter).await?;
    let all_intervals = ch::list_intervals(&mut tx, &perm, &all_filter).await?;
    let (mut all_entries, mut all_intervals, links) =
        filter_visible_cycle(&mut tx, &perm, all_entries, all_intervals).await?;
    all_entries.retain(|e| e.status == "current");
    all_intervals.retain(|i| i.status == "current");
    let h = ch::build_cycle_history(from, to, as_of, all_entries, all_intervals, links);
    tx.commit().await?;
    // Every record the answer names: the rows in range and those the derived cycles cite, which can
    // reach past the range (a cycle from an August period into September).
    let mut read: Vec<Uuid> = h.entries.iter().map(|e| e.id).collect();
    read.extend(h.intervals.iter().map(|i| i.id));
    read.extend(h.logged_cycles.iter().flat_map(|c| c.entry_ids.iter().copied()));
    read.extend(h.period_cycles.iter().flat_map(|c| c.interval_ids));
    read.sort();
    read.dedup();
    let read: Vec<String> = read.iter().map(Uuid::to_string).collect();
    audit_at(
        &rt,
        &audit_event(&caller.0, &perm, "read", "cycle_history", &read),
        read_at,
    )
    .await?;
    Ok((
        StatusCode::OK,
        Json(json!({
            "from": h.from,
            "to": h.to,
            "as_of": h.as_of,
            "entries": h.entries.iter().map(entry_json).collect::<Vec<_>>(),
            "intervals": h.intervals.iter().map(interval_json).collect::<Vec<_>>(),
            "logged_cycles": h.logged_cycles,
            "period_cycles": h.period_cycles,
            "coverage": h.coverage,
            "corroboration": h.corroboration,
            "symptoms_catalog": CYCLE_SYMPTOMS,
        })),
    ))
}

async fn entry_versions(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, entry_id)): Path<(String, String)>,
) -> ApiResult {
    let entry_id = parse_uuid(&entry_id, "entry_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = require_reader(&mut tx, &caller, &p).await?;
    let chain = pr::cycle_entry_history(&mut tx, &perm, entry_id).await?;
    let chain = filter_visible_entries(&mut tx, &perm, chain).await?;
    if !chain.iter().any(|e| e.id == entry_id) {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "unknown", "No such cycle entry."));
    }
    audit(&mut tx, &caller.0, &perm, "read", "cycle_entry", &ids(&chain, |e| e.id)).await?;
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({ "versions": chain.iter().map(entry_json).collect::<Vec<_>>() })),
    ))
}

// ------------------------------------------------------------------- Periods ----

#[derive(Debug, Deserialize)]
struct IntervalListQuery {
    from: Option<String>,
    to: Option<String>,
    lifecycle: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntervalBody {
    start_on: NaiveDate,
    end_on: Option<NaiveDate>,
    start_precision: Option<String>,
    end_precision: Option<String>,
    classification: Option<String>,
    reason: Option<String>,
}

impl IntervalBody {
    fn input(&self, profile_id: Uuid) -> CycleIntervalIn {
        CycleIntervalIn {
            profile_id,
            start_on: self.start_on,
            end_on: self.end_on,
            start_precision: self.start_precision.clone(),
            end_precision: self.end_precision.clone(),
            classification: self.classification.clone(),
            sensitivity: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetractBody {
    reason: String,
}

fn manual_src(principal: &Principal, profile_id: Uuid) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile_id),
        label: Some("manual".into()),
        ..SrcIn::manual(principal.user_id)
    })
}

async fn list_intervals(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<IntervalListQuery>,
) -> ApiResult {
    let filter = CycleListFilter {
        from: parse_opt_date(q.from.as_deref(), "from")?,
        to: parse_opt_date(q.to.as_deref(), "to")?,
        lifecycle: match q.lifecycle.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => LifecycleFilter::Current,
            Some(s) => LifecycleFilter::parse(s)?,
        },
    };
    let mut tx = rt.pool.begin().await?;
    let perm = require_reader(&mut tx, &caller, &p).await?;
    let query_filter = CycleListFilter {
        lifecycle: LifecycleFilter::All,
        ..filter
    };
    let rows = ch::list_intervals(&mut tx, &perm, &query_filter).await?;
    let mut rows = filter_visible_intervals(&mut tx, &perm, rows).await?;
    match filter.lifecycle {
        LifecycleFilter::Current => rows.retain(|r| r.status == "current"),
        LifecycleFilter::History => rows.retain(|r| r.status != "current"),
        LifecycleFilter::All => {}
    }
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "read",
        "cycle_interval",
        &ids(&rows, |r| r.id),
    )
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({ "items": rows.iter().map(interval_json).collect::<Vec<_>>() })),
    ))
}

async fn get_interval(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, interval_id)): Path<(String, String)>,
) -> ApiResult {
    let interval_id = parse_uuid(&interval_id, "interval_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = require_reader(&mut tx, &caller, &p).await?;
    let chain = ch::interval_history(&mut tx, &perm, interval_id).await?;
    let chain = filter_visible_intervals(&mut tx, &perm, chain).await?;
    let Some(row) = chain.first().filter(|_| chain.iter().any(|r| r.id == interval_id)) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "unknown", "No such period."));
    };
    let mut body = interval_json(row);
    body["versions"] = json!(chain.iter().map(interval_json).collect::<Vec<_>>());
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "read",
        "cycle_interval",
        &ids(&chain, |r| r.id),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(body)))
}

async fn add_interval(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Json(body): Json<IntervalBody>,
) -> ApiResult {
    if body.reason.is_some() {
        return Err(bad_input("reason is only for a correction."));
    }
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    let input = body.input(perm.profile.id);
    let src = manual_src(&caller.0, perm.profile.id);
    let row = match ch::add_interval(&mut tx, &perm, &input, &src, "person").await {
        Ok(row) => row,
        Err(err) => return Err(gate_overlap_error(&mut tx, &perm, &input, None, err).await),
    };
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "write",
        "cycle_interval",
        &[row.id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(interval_json(&row))))
}

async fn correct_interval(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, interval_id)): Path<(String, String)>,
    Json(body): Json<IntervalBody>,
) -> ApiResult {
    let interval_id = parse_uuid(&interval_id, "interval_id")?;
    let reason = body.reason.clone().unwrap_or_default();
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    ch::lock_profile_periods(&mut tx, perm.profile.id).await?;
    ensure_visible_cycle_target(&mut tx, &perm, "cycle_interval", interval_id).await?;
    let input = body.input(perm.profile.id);
    let src = manual_src(&caller.0, perm.profile.id);
    let row = match ch::correct_interval(&mut tx, &perm, interval_id, &input, None, &src, "person", &reason).await {
        Ok(row) => row,
        Err(err) => return Err(gate_overlap_error(&mut tx, &perm, &input, Some(interval_id), err).await),
    };
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "correct",
        "cycle_interval",
        &[interval_id.to_string(), row.id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(interval_json(&row))))
}

async fn retract_interval(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, interval_id)): Path<(String, String)>,
    Json(body): Json<RetractBody>,
) -> ApiResult {
    let interval_id = parse_uuid(&interval_id, "interval_id")?;
    let mut tx = rt.pool.begin().await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    ch::lock_profile_periods(&mut tx, perm.profile.id).await?;
    ensure_visible_cycle_target(&mut tx, &perm, "cycle_interval", interval_id).await?;
    ch::retract_interval(&mut tx, &perm, interval_id, &body.reason).await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "retract",
        "cycle_interval",
        &[interval_id.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({ "id": interval_id, "status": "retracted" })),
    ))
}

// -------------------------------------------------------------------- Import ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewBody {
    csv: String,
    filename: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportBody {
    csv: String,
    filename: Option<String>,
    fingerprint: String,
    #[serde(default)]
    resolutions: BTreeMap<usize, Resolution>,
    /// The reason a replaced record's version history shows; needed when a row replaces one.
    reason: Option<String>,
}

fn import_audit_event(principal: &Principal, perm: &Permission, plan: &csvi::ImportPlan) -> AuditEvent {
    let shown = plan.compared_ids();
    let mut ev = audit_event(principal, perm, "read", "cycle_import", &shown);
    let hidden = plan.hidden_compared_count();
    if hidden > 0 {
        ev.withheld = Some(json!({ "hidden": hidden }));
    }
    ev
}

async fn import_preview(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Json(body): Json<PreviewBody>,
) -> ApiResult {
    let _ = body.filename;
    let parsed = csvi::parse_csv(body.csv.as_bytes())?;
    // The plan reads the days, the periods and their origins in several queries: one snapshot, so
    // an import that commits meanwhile is in all of them or in none.
    let (mut tx, read_at) = snapshot(&rt).await?;
    let perm = require_writer(&mut tx, &caller, &p).await?;
    let hidden = hidden_cycle_ids(&mut tx, &perm).await?;
    let plan = csvi::plan_import_gated(&mut tx, &perm, &parsed, &hidden).await?;
    tx.commit().await?;
    // every visible stored record a row was compared with; hidden ones are counted in `withheld`
    let ev = import_audit_event(&caller.0, &perm, &plan);
    audit_at(&rt, &ev, read_at).await?;
    Ok((StatusCode::OK, Json(json!(plan))))
}

fn no_write_import_response(
    plan: &csvi::ImportPlan,
    resolutions: &BTreeMap<usize, Resolution>,
) -> (StatusCode, Json<Value>) {
    (
        StatusCode::OK,
        Json(json!({
            "document_id": null,
            "outcome": csvi::ImportOutcome {
                unchanged: plan.counts.unchanged,
                kept: resolutions.values().filter(|r| **r == Resolution::Keep).count(),
                unresolved: plan.counts.conflict.saturating_sub(resolutions.len()),
                invalid: plan.counts.invalid,
                ..Default::default()
            }
        })),
    )
}

async fn import_commit(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Json(body): Json<ImportBody>,
) -> ApiResult {
    let parsed = csvi::parse_csv(body.csv.as_bytes())?;
    let replaces = body.resolutions.values().any(|r| *r == Resolution::Replace);
    let reason = body.reason.as_deref().map(str::trim).unwrap_or_default();
    if replaces && reason.is_empty() {
        return Err(bad_input("reason is required when a row replaces a stored record."));
    }
    // The writers check the reason too; checking it here refuses a bad one before anything is read.
    let reason = if replaces {
        ownhealth_core::notes::validate_reason(reason)?
    } else {
        reason.to_string()
    };
    let reason = reason.as_str();
    let (household_id, profile_id) = {
        let mut tx = rt.pool.begin().await?;
        let perm = require_writer(&mut tx, &caller, &p).await?;
        if !ownhealth_core::lock_set::lock_profile(&mut tx, perm.profile.id, ownhealth_core::lock_set::RowMode::Share)
            .await?
        {
            return Err(ownhealth_core::Error::NotFound("The profile is unavailable.".into()).into());
        }
        ch::lock_profile_periods(&mut tx, perm.profile.id).await?;
        let hidden = hidden_cycle_ids(&mut tx, &perm).await?;
        let plan = csvi::plan_import_gated(&mut tx, &perm, &parsed, &hidden).await?;
        if plan.fingerprint != body.fingerprint {
            return Err(csvi::stale_preview().into());
        }
        plan.check_resolutions(&body.resolutions)?;
        if plan.writes(&body.resolutions) == 0 {
            let ev = import_audit_event(&caller.0, &perm, &plan);
            write_audit(&mut tx, &ev).await?;
            tx.commit().await?;
            return Ok(no_write_import_response(&plan, &body.resolutions));
        }
        let ids = (perm.profile.household_id, perm.profile.id);
        tx.rollback().await?;
        ids
    };
    let bytes = body.csv.into_bytes();
    let size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    let owner = ownhealth_core::blobs::BlobOwner::Profile(profile_id);
    let store = rt.blobs.clone();
    let staged_one = tokio::task::spawn_blocking(move || store.stage(owner, &bytes[..]))
        .await
        .map_err(|e| ownhealth_core::Error::Io(std::io::Error::other(e)))?
        .map_err(ownhealth_core::Error::from)?;
    let sha = staged_one.sha256().to_string();
    if sha != parsed.sha256 {
        return Err(ownhealth_core::Error::Io(std::io::Error::other("the staged cycle CSV has another hash")).into());
    }
    let mut staged = vec![staged_one];
    let filename = body
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .unwrap_or("cycle.csv")
        .to_string();
    for _ in 0..3 {
        let hold = {
            let mut c = rt.pool.acquire().await?;
            ownhealth_core::blobs::hold_request_files(&mut c, household_id, profile_id, &[sha.as_str()]).await?
        };
        let mut tx = rt.pool.begin().await?;
        let perm = require_writer(&mut tx, &caller, &p).await?;
        if perm.profile.id != profile_id {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "profile_changed",
                "The profile changed during the import.",
            ));
        }
        // Global review lock order: profile (step 1), period export key (step 2), then blob write
        // claim (step 3), before any document or cycle row lock.
        if !ownhealth_core::lock_set::lock_profile(&mut tx, perm.profile.id, ownhealth_core::lock_set::RowMode::Share)
            .await?
        {
            return Err(ownhealth_core::Error::NotFound("The profile is unavailable.".into()).into());
        }
        // One importer at a time per profile, so the plan cannot change between the check and the writes.
        ch::lock_profile_periods(&mut tx, perm.profile.id).await?;
        let claim = ownhealth_core::blobs::claim_writes(
            &mut tx,
            &[(owner, sha.as_str())],
            ownhealth_core::blobs::ClaimMode::Write,
        )
        .await?;
        let hidden = hidden_cycle_ids(&mut tx, &perm).await?;
        let plan = csvi::plan_import_gated(&mut tx, &perm, &parsed, &hidden).await?;
        if plan.fingerprint != body.fingerprint {
            return Err(csvi::stale_preview().into());
        }
        plan.check_resolutions(&body.resolutions)?;
        // The confirmation compared the file with these stored records, whether or not it writes: they
        // are read, as the preview's audit says (the same set, `ImportPlan::compared_ids`, with hidden
        // records counted in `withheld`).
        let ev = import_audit_event(&caller.0, &perm, &plan);
        write_audit(&mut tx, &ev).await?;
        if plan.writes(&body.resolutions) == 0 {
            if hold.lock_waiting(&mut tx).await? {
                hold.release(&mut tx).await?;
            }
            tx.commit().await?;
            return Ok(no_write_import_response(&plan, &body.resolutions));
        }
        if ownhealth_core::blobs::land_staged_held(&mut tx, claim, &hold, &mut staged)
            .await?
            .is_none()
        {
            continue;
        }
        let doc = create_document(
            &mut tx,
            &NewDocument {
                filename: Some(&filename),
                doc_type: Some(CYCLE_DOC_TYPE),
                ..NewDocument::upload(perm.profile.household_id, Some(perm.profile.id), &sha, "text/csv", size)
            },
        )
        .await?;
        sqlx::query(
            "update document set doc_type = $2, flags = flags || jsonb_build_object('sensitive', true) where id = $1",
        )
        .bind(doc.id)
        .bind(CYCLE_DOC_TYPE)
        .execute(&mut *tx)
        .await?;
        let source = ImportSource {
            user_id: caller.0.user_id,
            document_id: doc.id,
            reason: if reason.is_empty() { "import" } else { reason },
        };
        let outcome = csvi::commit_import(&mut tx, &perm, &parsed, &plan, &body.resolutions, &source).await?;
        audit(
            &mut tx,
            &caller.0,
            &perm,
            "import",
            "cycle_import",
            &[doc.id.to_string()],
        )
        .await?;
        tx.commit().await?;
        return Ok((
            StatusCode::CREATED,
            Json(json!({ "document_id": doc.id, "outcome": outcome })),
        ));
    }
    Err(ownhealth_core::Error::Lifecycle("The import waited too long to file its CSV.".into()).into())
}

// -------------------------------------------------------------------- Export ----

async fn export_csv(State(rt): State<Runtime>, caller: Caller, Path(p): Path<String>) -> Result<Response, ApiError> {
    let (mut tx, read_at) = snapshot(&rt).await?;
    let perm = require_reader(&mut tx, &caller, &p).await?;
    // A download of the whole history, as the profile archive: only on the caller's own grant, never
    // through emergency access alone (including wearables scope for CGM-backed cycle sources).
    if !perm.own_has(CYCLE_DATA) {
        return Err(ownhealth_core::Error::access_denied(
            "insufficient_scope",
            "read:records and read:sensitive on your own grant are required to download the cycle history.",
        )
        .into());
    }
    let own_perm = perm.own_only();
    let all_filter = CycleListFilter {
        lifecycle: LifecycleFilter::All,
        ..CycleListFilter::default()
    };
    let entries = pr::list_cycle_entries(&mut tx, &own_perm, &all_filter).await?;
    let intervals = ch::list_intervals(&mut tx, &own_perm, &all_filter).await?;
    let (mut entries, mut intervals, _) = filter_visible_cycle(&mut tx, &own_perm, entries, intervals).await?;
    entries.retain(|e| e.status == "current");
    intervals.retain(|i| i.status == "current");
    tx.commit().await?;
    let mut parts = csvi::write_csv_parts(&entries, &intervals)?;
    let mut read = ids(&entries, |e| e.id);
    read.extend(ids(&intervals, |i| i.id));
    audit_at(
        &rt,
        &audit_event(&caller.0, &perm, "export", "cycle_export", &read),
        read_at,
    )
    .await?;
    if parts.len() == 1 {
        return Ok((
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                (header::CONTENT_DISPOSITION, "attachment; filename=\"cycle.csv\""),
                (header::CACHE_CONTROL, "no-store"),
            ],
            parts.remove(0),
        )
            .into_response());
    }
    // More than the importer reads in one file: each part is a file it reads, in order.
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/zip"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"cycle.zip\""),
            (header::CACHE_CONTROL, "no-store"),
        ],
        zip_parts(&parts)?,
    )
        .into_response())
}

/// The parts of a split export as `cycle-1.csv`, `cycle-2.csv`, ... in one zip.
fn zip_parts(parts: &[String]) -> Result<Vec<u8>, ApiError> {
    use std::io::Write;
    let fail =
        |e: &dyn std::fmt::Display| ownhealth_core::Error::Io(std::io::Error::other(format!("cycle export zip: {e}")));
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (i, part) in parts.iter().enumerate() {
        zip.start_file(format!("cycle-{}.csv", i + 1), options)
            .map_err(|e| fail(&e))?;
        zip.write_all(part.as_bytes()).map_err(|e| fail(&e))?;
    }
    Ok(zip.finish().map_err(|e| fail(&e))?.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gate_overlap_error_fails_closed_when_overlap_lookup_is_empty() -> anyhow::Result<()> {
        let db = ownhealth_core::testing::TestDb::new().await?;
        let mut conn = db.pool.acquire().await?;
        let f = ownhealth_core::demo::create_rivera_family(&mut conn, "Synthetic overlap fail-closed").await?;
        let alex = f.profile("alex");
        let perm = ownhealth_core::access::effective_permission(
            &mut conn,
            &Principal::session(f.user("alex"), f.household_id),
            alex,
        )
        .await?;
        let input = CycleIntervalIn {
            profile_id: alex,
            start_on: NaiveDate::from_ymd_opt(2026, 8, 1).expect("date"),
            end_on: Some(NaiveDate::from_ymd_opt(2026, 8, 5).expect("date")),
            start_precision: None,
            end_precision: None,
            classification: None,
            sensitivity: Vec::new(),
        };
        let detailed = ownhealth_core::Error::coded(
            ch::OVERLAP_CODE,
            "Overlaps period 2026-08-01 to 2026-08-05.",
            json!({"start_on": "2026-08-01", "end_on": "2026-08-05"}),
            true,
        );
        // No overlapping period exists in the DB, so the follow-up lookup is empty; must fail closed.
        let gated = gate_overlap_error(&mut conn, &perm, &input, None, detailed).await;
        assert_eq!(gated.code, ch::OVERLAP_CODE);
        assert!(
            gated.extra.is_empty(),
            "empty overlap lookup must return generic overlap error without extra fields: {:?}",
            gated.extra
        );
        assert!(
            !gated.message.contains("2026-08-01"),
            "empty overlap lookup must not leak stored dates: {}",
            gated.message
        );
        Ok(())
    }
}
