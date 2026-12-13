//! The Due screen: the ownhealth.prevention/v1 document of one profile in one language, and what a
//! person decides and answers about it (migration 1130).
//!
//! ```text
//! GET    /api/profiles/{p}/due?as_of=&lang=              read:summary
//! POST   /api/profiles/{p}/due/{item_key}/decision      read:records + write   {kind, until?, reason?, evidence?}
//! DELETE /api/profiles/{p}/due/{item_key}/decision      read:records + write   (undo: the item is as before)
//! GET    /api/profiles/{p}/prevention-answers?lang=     read:records
//! PUT    /api/profiles/{p}/prevention-answers?lang=     read:records + write   {answer_key: "yes" | "no" | null}
//! ```
//!
//! Every item is a record, so a caller without read:records gets an empty list built from nothing
//! (no answer, decision or lab value moves it, nor `withheld`), and an item a lab
//! value shows also needs read:labs. The document is built from the rows and documents this reader
//! may see, so a reader without read:labs gets the list of a profile without lab values; what the
//! scopes still leave out is counted in `withheld`, and `withheld_scopes` names the scopes the reader
//! lacks whatever the profile holds. The `prevention_hash` covers that document: it is the same in
//! every language, but two readers with different scopes may get different hashes. A caller without
//! read:records gets none (the audit row keeps it).
//!
//! A decision is `snooze` (until a date, shown again the day after), `dismiss` (a reason is required)
//! or `done` (evidence: a current record or an active document of the same profile, neither one
//! sensitive, dated today or
//! earlier; for a document gap `gap:<key>`, an undated document counts from its upload day). A lab gap needs read:labs to act on, as to see it. A new decision
//! supersedes the current one; undo retracts it. A decision whose evidence the writer may not read
//! (a document of a domain they lack) stays as it is: a new decision or an undo gets the answer an
//! unknown item gets, so the writer neither learns of it nor replaces it. So does an undo on an item
//! the writer's scopes leave out of their list (a record hole a lab value bounds). A never-measured
//! analyte is `never:<rule>:<group>`;
//! a decision stored before, on the bare rule id, still covers each analyte of that rule without its
//! own decision, and undo on any of them retracts it. Answers are "yes" or "no" to the closed list of
//! `data/prevention/pack.yaml`; null retracts one. The audit rows carry ids and codes only: never a
//! reason or an answer value.

use std::collections::{BTreeMap, HashMap};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::NaiveDate;
use ownhealth_core::Runtime;
use ownhealth_core::access::{Permission, Principal, PrincipalKind, today_utc};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::provenance::{SrcIn, create_src};
use ownhealth_core::visibility::Audience;
use ownhealth_rules::prevention::{self, EVIDENCE_TABLES};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::auth::{Check, R, ok};
use super::status::{event, parse_date};
use crate::error::ApiError;
use crate::extract::Caller;

/// The longest reason a person may give, in characters (the column allows 500).
const REASON_MAX: usize = 500;
/// The furthest a snooze may reach, in days.
const SNOOZE_MAX_DAYS: i64 = 3660;

pub async fn due(
    rt: &Runtime,
    principal: &Principal,
    p: &str,
    as_of: Option<chrono::NaiveDate>,
    lang: Option<&str>,
) -> R<Value> {
    let mut tx = rt.pool.begin().await?;
    let perm = Caller(principal.clone())
        .require(&mut tx, p, Some("read:summary"), None)
        .await?;
    let doc = prevention::build_for(
        &mut tx,
        perm.profile.id,
        as_of.unwrap_or_else(today_utc),
        &Audience::of(&perm),
    )
    .await?;
    let mut e = event(principal, perm.profile.id, "GET /api/profiles/{p}/due");
    e.resource_type = Some("prevention".into());
    e.resource_ids = Some(vec![doc["prevention_hash"].as_str().unwrap_or_default().to_string()]);
    write_audit(&mut tx, &e).await?;
    // the person's own words stay out of the hashed document; the screen shows them beside the item
    let reasons: Vec<(String, Option<String>)> =
        sqlx::query_as("select item_key, reason from prevention_decision where profile_id = $1 and status = 'current'")
            .bind(perm.profile.id)
            .fetch_all(&mut *tx)
            .await?;
    tx.commit().await?;
    let pack = ownhealth_rules::load_pack().map_err(ownhealth_core::Error::from)?;
    let mut out = ownhealth_rules::prevention::render(&doc, &pack, lang.unwrap_or(&principal.lang), &perm.scopes)?;
    let reasons: HashMap<String, Option<String>> = reasons.into_iter().collect();
    for list in ["items", "hidden"] {
        for it in out.get_mut(list).and_then(Value::as_array_mut).into_iter().flatten() {
            let key = it["key"].as_str().unwrap_or_default();
            // the decision that counts: the item's own, else one on a never-measured analyte's bare rule id
            let reason = match reasons.get(key) {
                Some(r) => r.as_ref(),
                None => prevention::never_rule(key)
                    .and_then(|r| reasons.get(r))
                    .and_then(Option::as_ref),
            }
            .cloned();
            if let (Some(r), Some(d)) = (reason, it.get_mut("decision").and_then(Value::as_object_mut)) {
                d.insert("reason".into(), json!(r));
            }
        }
    }
    Ok(out)
}

async fn get_due(
    State(rt): State<Runtime>,
    Caller(c): Caller,
    Path(p): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> R {
    let mut check = Check::query();
    let as_of = parse_date(&q, &mut check);
    let lang = check.query_lang(q.get("lang").map(String::as_str));
    check.done()?;
    ok(due(&rt, &c, &p, as_of, lang).await?)
}

// ------------------------------------------------------------ person actions ----

type Answer = Result<(StatusCode, Json<Value>), ApiError>;

fn bad_input(code: &str, message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
}

fn body_object(body: Result<Json<Value>, JsonRejection>) -> Result<Map<String, Value>, ApiError> {
    match body {
        Ok(Json(Value::Object(m))) => Ok(m),
        Ok(_) => Err(bad_input("bad_input", "The body must be a JSON object.")),
        Err(e) => Err(bad_input("bad_input", format!("JSON decode error: {}", e.body_text()))),
    }
}

/// One audit row: ids and codes only (`args` is a kind and an item key, or answer keys).
async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    resource_type: &str,
    ids: &[Uuid],
    args: String,
) -> Result<(), ApiError> {
    let via = if principal.kind == PrincipalKind::Token {
        "api"
    } else {
        "ui"
    };
    let mut ev = AuditEvent::new(principal.actor_kind(), via, "write");
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.tool = Some("due".into());
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some(resource_type.into());
    ev.resource_ids = Some(ids.iter().map(Uuid::to_string).collect());
    ev.args_summary = Some(args);
    ev.rows_out = Some(i32::try_from(ids.len()).unwrap_or(i32::MAX));
    write_audit(conn, &ev).await?;
    Ok(())
}

/// The reason, trimmed; None when absent or blank.
fn reason_of(body: &Map<String, Value>) -> Result<Option<String>, ApiError> {
    match body.get("reason") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.chars().count() > REASON_MAX {
                return Err(bad_input(
                    "bad_input",
                    format!("reason: at most {REASON_MAX} characters."),
                ));
            }
            Ok((!s.is_empty()).then(|| s.to_string()))
        }
        Some(_) => Err(bad_input("bad_input", "reason: a string.")),
    }
}

fn until_of(body: &Map<String, Value>, today: NaiveDate) -> Result<NaiveDate, ApiError> {
    let d = body
        .get("until")
        .and_then(Value::as_str)
        .and_then(|s| NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok())
        .ok_or_else(|| bad_input("until_required", "A snooze needs `until`, a date (YYYY-MM-DD)."))?;
    // the screen offers the person's local today, which west of UTC is still yesterday here
    if d < today - chrono::Duration::days(1) || (d - today).num_days() > SNOOZE_MAX_DAYS {
        return Err(bad_input("bad_until", "until: a date from today on, within ten years."));
    }
    Ok(d)
}

/// `evidence`: {table: immunization | procedure | encounter | document, id}.
fn evidence_of(body: &Map<String, Value>) -> Result<(String, Uuid), ApiError> {
    let refused = || {
        bad_input(
            "evidence_required",
            "Done needs `evidence`: {table: immunization | procedure | encounter | document, id}.",
        )
    };
    let e = body.get("evidence").and_then(Value::as_object).ok_or_else(refused)?;
    let table = e.get("table").and_then(Value::as_str).unwrap_or_default();
    if table != "document" && !EVIDENCE_TABLES.contains(&table) {
        return Err(refused());
    }
    let id = e
        .get("id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(refused)?;
    Ok((table.to_string(), id))
}

/// Whether the profile's document today lists the item (shown or hidden) and the caller may see it:
/// a lab gap the caller's scopes withhold is unknown to them, so they can neither learn of it nor
/// hide it.
async fn known_item(conn: &mut PgConnection, pid: Uuid, key: &str, audience: &Audience) -> Result<bool, ApiError> {
    let doc = prevention::build_for(conn, pid, today_utc(), audience).await?;
    Ok(["items", "hidden"].iter().any(|l| {
        doc[*l].as_array().is_some_and(|a| {
            a.iter()
                .any(|i| i["key"].as_str() == Some(key) && prevention::visible(i, audience))
        })
    }))
}

/// Whether the key names a lab gap (`never:<rule>:<group>`, `stale:<rule>:<group>`, or the bare rule
/// id a never-measured analyte had before), which a caller without read:labs may not see.
fn lab_key(key: &str) -> Result<bool, ApiError> {
    let pack = ownhealth_rules::load_pack().map_err(ownhealth_core::Error::from)?;
    Ok(key.starts_with("stale:") || key.starts_with(prevention::NEVER_PREFIX) || pack.rule(key).is_some())
}

fn unknown_item() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "unknown", "No such due item for this profile.")
}

/// The current decision about one item, locked.
async fn current_decision(conn: &mut PgConnection, profile_id: Uuid, key: &str) -> Result<Option<Uuid>, ApiError> {
    Ok(sqlx::query_scalar(
        "select id from prevention_decision where profile_id = $1 and item_key = $2 and status = 'current' \
         for update",
    )
    .bind(profile_id)
    .bind(key)
    .fetch_optional(conn)
    .await?)
}

/// Whether the decision `id` cites evidence that holds for a reader with every scope but not for
/// this writer. Such a decision is in force only for readers who see its evidence: the writer sees the
/// item as open and must neither learn that the decision exists nor replace or retract it, so the
/// caller answers as for an item or decision that does not exist.
async fn hides_evidence(conn: &mut PgConnection, pid: Uuid, id: Uuid, writer: &Audience) -> Result<bool, ApiError> {
    let (table, record, document): (Option<String>, Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("select evidence_table, evidence_id, document_id from prevention_decision where id = $1")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
    let (table, evidence) = match (table, record, document) {
        (Some(t), Some(e), _) => (t, e),
        (_, _, Some(e)) => ("document".to_string(), e),
        _ => return Ok(false),
    };
    if prevention::evidence(&mut *conn, pid, &table, evidence, writer)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    let everyone = Audience::of_scopes(&ownhealth_core::access::all_scopes());
    Ok(prevention::evidence(conn, pid, &table, evidence, &everyone)
        .await?
        .is_some())
}

async fn decide(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, key)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let body = body_object(body)?;
    let kind = body.get("kind").and_then(Value::as_str).unwrap_or_default();
    if !["snooze", "dismiss", "done"].contains(&kind) {
        return Err(bad_input("bad_input", "kind: snooze, dismiss or done."));
    }
    let reason = reason_of(&body)?;
    if kind == "dismiss" && reason.is_none() {
        return Err(bad_input("reason_required", "A dismissal needs a reason."));
    }
    let today = today_utc();
    let until = if kind == "snooze" {
        Some(until_of(&body, today)?)
    } else {
        None
    };
    let evidence = if kind == "done" {
        Some(evidence_of(&body)?)
    } else {
        None
    };
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), Some("write")).await?;
    let audience = Audience::of(&perm.own_only());
    let pid = perm.profile.id;
    if !known_item(&mut tx, pid, &key, &audience).await? {
        return Err(unknown_item());
    }
    let old = current_decision(&mut tx, pid, &key).await?;
    // a decision stored on a never-measured analyte's bare rule id still covers this analyte
    let in_force = match (old, prevention::never_rule(&key)) {
        (None, Some(rule)) => current_decision(&mut tx, pid, rule).await?,
        (found, _) => found,
    };
    if let Some(id) = in_force
        && hides_evidence(&mut tx, pid, id, &audience).await?
    {
        return Err(unknown_item());
    }
    if let Some((table, id)) = &evidence {
        let Some(found) = prevention::evidence(&mut tx, pid, table, *id, &audience).await? else {
            return Err(bad_input(
                "evidence_refused",
                "For evidence.id, choose a current non-sensitive record or an active, non-sensitive medical document you can read on this profile.",
            ));
        };
        // an undated record proves nothing on any day, and a later one not yet (a document gap takes
        // an undated document from its upload day: it is the copy that was asked for)
        if found.day_for(&key).is_none_or(|d| d > today) {
            return Err(bad_input(
                "evidence_undated",
                "The evidence needs the day it was done, today or earlier.",
            ));
        }
    }
    if let Some(old) = old {
        sqlx::query(
            "update prevention_decision set status = 'superseded', superseded_at = clock_timestamp() where id = $1",
        )
        .bind(old)
        .execute(&mut *tx)
        .await?;
    }
    let (record, document) = match &evidence {
        Some((t, id)) if t == "document" => (None, Some(*id)),
        Some((t, id)) => (Some((t.clone(), *id)), None),
        None => (None, None),
    };
    let id: Uuid = sqlx::query_scalar(
        "insert into prevention_decision (profile_id, item_key, kind, until, reason, evidence_table, evidence_id, \
         document_id, decided_by, supersedes) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) returning id",
    )
    .bind(pid)
    .bind(&key)
    .bind(kind)
    .bind(until)
    .bind(&reason)
    .bind(record.as_ref().map(|(t, _)| t.clone()))
    .bind(record.as_ref().map(|(_, id)| *id))
    .bind(document)
    .bind(caller.0.user_id)
    .bind(old)
    .fetch_one(&mut *tx)
    .await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "prevention_decision",
        &[id],
        format!("{kind} {key}"),
    )
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({"id": id, "item_key": key, "kind": kind, "until": until})),
    ))
}

async fn undo(State(rt): State<Runtime>, caller: Caller, Path((p, key)): Path<(String, String)>) -> Answer {
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), Some("write")).await?;
    let audience = Audience::of(&perm.own_only());
    let pid = perm.profile.id;
    let known = known_item(&mut tx, pid, &key, &audience).await?;
    // a lab gap the caller's scopes withhold, or an item the profile lists for a reader with every
    // scope but not for this writer (a record hole a lab value bounds), has no decision they can see:
    // it is not theirs to learn of or to retract. An item no reader has any more (a gap since closed)
    // keeps its undo.
    let everyone = Audience::of_scopes(&ownhealth_core::access::all_scopes());
    let hidden = (lab_key(&key)? && !perm.own_scopes.contains("read:labs"))
        || (!known && known_item(&mut tx, pid, &key, &everyone).await?);
    let id = if hidden {
        None
    } else {
        match current_decision(&mut tx, pid, &key).await? {
            // a decision taken while never-measured analytes were keyed by their bare rule id covers
            // this item too: undo retracts it, for every analyte of the rule it covered. Only a
            // never-measured item the profile really has reaches it, so a made-up `never:` key
            // cannot retract the decision of another row.
            None => match prevention::never_rule(&key) {
                Some(rule) if known => current_decision(&mut tx, pid, rule).await?,
                _ => None,
            },
            found => found,
        }
    };
    // a decision whose evidence this writer may not see is not theirs to see or to retract
    let id = match id {
        Some(id) if hides_evidence(&mut tx, pid, id, &audience).await? => None,
        found => found,
    }
    .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown", "No decision about this item."))?;
    sqlx::query(
        "update prevention_decision set status = 'retracted', status_reason = 'undone', \
         superseded_at = clock_timestamp() where id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "prevention_decision",
        &[id],
        format!("undo {key}"),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({"item_key": key, "retracted": id}))))
}

// ------------------------------------------------------------------- answers ----

type AnswerRow = (String, String, String, chrono::DateTime<chrono::Utc>);

/// The questions that apply to the profile (its country's rows, for its sex and age) and every key it
/// already answered, with the current answers.
async fn answers_out(conn: &mut PgConnection, perm: &Permission, lang: &str) -> Result<Value, ApiError> {
    let pack = ownhealth_rules::load_pack().map_err(ownhealth_core::Error::from)?;
    let prev = prevention::load(&pack)?;
    let rows: Vec<AnswerRow> = sqlx::query_as(
        "select key, value, src_id, recorded_at from prevention_answer where profile_id = $1 and status = 'current'",
    )
    .bind(perm.profile.id)
    .fetch_all(conn)
    .await?;
    let given: BTreeMap<String, AnswerRow> = rows.into_iter().map(|r| (r.0.clone(), r)).collect();
    let applies = prevention::answer_keys_for(
        prev,
        perm.profile.country.as_deref(),
        perm.profile.sex_at_birth.as_deref(),
        perm.profile.age_on(today_utc()),
    );
    let items: Vec<Value> = prev
        .answer_keys
        .iter()
        .filter(|k| applies.contains(k) || given.contains_key(*k))
        .map(|k| {
            let a = given.get(k);
            json!({
                "key": k,
                "question": prevention::question(prev, k, lang),
                "value": a.map(|a| &a.1),
                "src": a.map(|a| &a.2),
                "recorded_at": a.map(|a| a.3),
            })
        })
        .collect();
    Ok(json!({"items": items}))
}

/// The `lang` of the answers routes, refused before anything is read or written.
fn answers_lang(q: &HashMap<String, String>) -> R<Option<&'static str>> {
    let mut check = Check::query();
    let lang = check.query_lang(q.get("lang").map(String::as_str));
    check.done()?;
    Ok(lang)
}

async fn list_answers(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> R<(StatusCode, Json<Value>)> {
    let lang = answers_lang(&q)?.unwrap_or(caller.0.lang.as_str());
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let out = answers_out(&mut tx, &perm, lang).await?;
    let mut ev = event(&caller.0, perm.profile.id, "GET /api/profiles/{p}/prevention-answers");
    ev.resource_type = Some("prevention_answer".into());
    write_audit(&mut tx, &ev).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(out)))
}

async fn put_answers(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Result<Json<Value>, JsonRejection>,
) -> R<(StatusCode, Json<Value>)> {
    // the reply speaks the screen's language, as the GET does
    let lang = answers_lang(&q)?.unwrap_or(caller.0.lang.as_str());
    let body = body_object(body)?;
    let pack = ownhealth_rules::load_pack().map_err(ownhealth_core::Error::from)?;
    let prev = prevention::load(&pack)?;
    let mut wanted: Vec<(String, Option<String>)> = Vec::new();
    for (k, v) in &body {
        if !prev.answer_keys.contains(k) {
            return Err(bad_input(
                "unknown_answer",
                format!("{k}: not one of {}.", prev.answer_keys.join(", ")),
            )
            .into());
        }
        let v = match v {
            Value::Null => None,
            Value::String(s) if s == "yes" || s == "no" => Some(s.clone()),
            _ => return Err(bad_input("bad_input", format!("{k}: \"yes\", \"no\" or null.")).into()),
        };
        wanted.push((k.clone(), v));
    }
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), Some("write")).await?;
    let pid = perm.profile.id;
    let mut ids = Vec::new();
    let mut keys = Vec::new();
    for (key, value) in wanted {
        let old: Option<(Uuid, String)> = sqlx::query_as(
            "select id, value from prevention_answer where profile_id = $1 and key = $2 and status = 'current' \
             for update",
        )
        .bind(pid)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        if old.as_ref().map(|o| &o.1) == value.as_ref() {
            continue;
        }
        if let Some((old_id, _)) = &old {
            let status = if value.is_some() { "superseded" } else { "retracted" };
            sqlx::query(
                "update prevention_answer set status = $2, status_reason = $3, superseded_at = clock_timestamp() \
                 where id = $1",
            )
            .bind(old_id)
            .bind(status)
            .bind(value.is_none().then_some("cleared"))
            .execute(&mut *tx)
            .await?;
            ids.push(*old_id);
        }
        if let Some(v) = value {
            let src = create_src(
                &mut tx,
                &SrcIn {
                    profile_id: Some(pid),
                    label: Some("manual".into()),
                    ..SrcIn::manual(caller.0.user_id)
                },
            )
            .await?;
            let id: Uuid = sqlx::query_scalar(
                "insert into prevention_answer (profile_id, key, value, src_id, supersedes) \
                 values ($1, $2, $3, $4, $5) returning id",
            )
            .bind(pid)
            .bind(&key)
            .bind(&v)
            .bind(&src)
            .bind(old.map(|o| o.0))
            .fetch_one(&mut *tx)
            .await?;
            ids.push(id);
        }
        keys.push(key);
    }
    if !ids.is_empty() {
        audit(&mut tx, &caller.0, &perm, "prevention_answer", &ids, keys.join(" ")).await?;
    }
    let out = answers_out(&mut tx, &perm, lang).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(out)))
}

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/due", get(get_due))
        .route("/profiles/{p}/due/{item_key}/decision", post(decide).delete(undo))
        .route("/profiles/{p}/prevention-answers", get(list_answers).put(put_answers))
}
