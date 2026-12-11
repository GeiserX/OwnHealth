//! Shared ancestors for a person with a mouse (data-gap design 7): who may edit, which profiles show
//! the relative, where each fact comes from, what supports or disputes it, and the change history.
//!
//! - `GET /profiles/{p}/family/{id}/shared`: the shared relative `id` of profile `p` in full. Its
//!   facts field by field, each with where its value comes from (a person, or files and how many), the
//!   values files disagree on, and the claims on it; the people who may edit it; the profiles of the
//!   household that show it and that the caller can read; the profiles it can still be linked to; and
//!   the first page of its change history.
//! - `GET /profiles/{p}/family/{id}/shared/history?before=<seq>`: the next page of that history.
//! - `POST /profiles/{p}/family/{id}/claims` `{field, assertion, document_id?, note?}`: say how a fact
//!   stands: `reported`, `documented` (with one of the relative's files) or `disputed`.
//! - `DELETE /profiles/{p}/family/{id}/claims/{claim}`: withdraw a claim.
//! - `PUT /profiles/{p}/family/{id}/editors` `{profile, editor}`: the creator lets the login of a
//!   linked profile edit the relative, or stops it.
//!
//! Every read and write needs the caller's own `read:records` on `p` (emergency access only reads the
//! family list), a sensitive relative also `read:sensitive`; a relative the caller may not see is
//! `404 unknown`, as a missing one. Writes need the role action `write` and editor rights on the
//! relative. A claim on a file the caller cannot open does not show, nor counts.

use std::collections::BTreeSet;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use ownhealth_core::Runtime;
use ownhealth_core::access::{self, Permission, Principal, effective_permission};
use ownhealth_core::audit::{AuditEvent, write_audit, write_audit_at};
use ownhealth_core::family::claims::{self, ClaimIn};
use ownhealth_core::family::resolve::{Provenance, Unit};
use ownhealth_core::family::{self, Member, ancestors, gate, shared};
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::error::ApiError;
use crate::extract::Caller;

/// Change sets on one page of the history.
const HISTORY_PAGE: i64 = 20;

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/family/{id}/shared", get(detail))
        .route("/profiles/{p}/family/{id}/shared/history", get(history_page))
        .route("/profiles/{p}/family/{id}/claims", post(add_claim))
        .route("/profiles/{p}/family/{id}/claims/{claim}", delete(withdraw_claim))
        .route("/profiles/{p}/family/{id}/editors", put(set_editor))
}

type Answer = Result<(StatusCode, Json<Value>), ApiError>;

fn unknown() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "unknown", "No such relative.")
}

fn bad_input(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", message)
}

fn event(principal: &Principal, perm: &Permission, action: &str, kind: &str, ids: &[String]) -> AuditEvent {
    let via = if principal.kind == access::PrincipalKind::Token {
        "api"
    } else {
        "ui"
    };
    let mut ev = AuditEvent::new(principal.actor_kind(), via, action);
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.tool = Some("family".into());
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some(kind.into());
    ev.resource_ids = Some(ids.to_vec());
    ev.rows_out = Some(i32::try_from(ids.len()).unwrap_or(i32::MAX));
    ev
}

/// The caller's own grant on `p`: reading a shared relative in full needs it, as editing does.
async fn own(conn: &mut PgConnection, caller: &Caller, p: &str, action: Option<&str>) -> Result<Permission, ApiError> {
    let perm = caller.require(conn, p, Some("read:records"), action).await?.own_only();
    if !perm.has("read:records") {
        return Err(unknown());
    }
    Ok(perm)
}

/// The current shared relative `raw` of the caller's profile, as the caller may see it now.
async fn shared_member(conn: &mut PgConnection, perm: &Permission, raw: &str) -> Result<(Member, Uuid), ApiError> {
    let id = Uuid::parse_str(raw).map_err(|_| unknown())?;
    let m = gate::relative(conn, perm, id, family::Cutoff::Now)
        .await?
        .filter(|row| row.status == "current")
        .ok_or_else(unknown)?;
    let ancestor = m.ancestor_id.ok_or_else(unknown)?;
    Ok((m, ancestor))
}

/// The profile as the caller may read it: `(slug, name)`, or `None`.
async fn readable(
    conn: &mut PgConnection,
    principal: &Principal,
    profile: Uuid,
) -> Result<Option<(String, String)>, ApiError> {
    Ok(match effective_permission(conn, principal, profile).await {
        Ok(perm) if perm.own_scopes.contains("read:records") => Some((perm.profile.slug, perm.profile.display_name)),
        Ok(_) | Err(ownhealth_core::Error::AccessDenied { .. }) => None,
        Err(e) => return Err(e.into()),
    })
}

/// A read of a shared relative in one snapshot: every query of the read sees one state of the
/// household, so a relative made sensitive during the read cannot pair the old check with the new
/// facts or history. Returns the transaction and the start of the read, which the audit row carries.
async fn snapshot(rt: &Runtime) -> Result<(Transaction<'static, Postgres>, DateTime<Utc>), ApiError> {
    let mut tx = rt.pool.begin().await?;
    // the isolation level must be set before the first query of the transaction
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let at: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    Ok((tx, at))
}

/// The audit row of a snapshot read: the audit chain links a row at commit, which a repeatable read
/// snapshot cannot do, so it goes in its own transaction, stamped with the start of the read, before
/// any byte of the answer is sent (as the export does).
async fn audit_read(rt: &Runtime, ev: &AuditEvent, at: DateTime<Utc>) -> Result<(), ApiError> {
    let mut tx = rt.pool.begin().await?;
    write_audit_at(&mut tx, ev, Some(at)).await?;
    tx.commit().await?;
    Ok(())
}

fn history_out(entries: Vec<claims::HistoryEntry>, me: Option<Uuid>) -> Value {
    let next = (entries.len() as i64 == HISTORY_PAGE)
        .then(|| entries.last().map(|e| e.seq))
        .flatten();
    let items: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            let you = me.is_some() && e.actor == me;
            let mut v = json!(e);
            v["you"] = json!(you);
            v
        })
        .collect();
    json!({"items": items, "next": next})
}

async fn detail(State(rt): State<Runtime>, caller: Caller, Path((p, id)): Path<(String, String)>) -> Answer {
    let (mut tx, read_at) = snapshot(&rt).await?;
    let perm = own(&mut tx, &caller, &p, None).await?;
    let (member, ancestor) = shared_member(&mut tx, &perm, &id).await?;
    let sensitive = perm.may_read_sensitive("read:records");
    let me = caller.0.user_id;
    let resolved = claims::facts_of(&mut tx, &member, shared::At::Current)
        .await?
        .ok_or_else(unknown)?;
    // the facts decide too: a relative they make sensitive is hidden, as a missing one
    if resolved.sensitive && !sensitive {
        return Err(unknown());
    }
    let can_edit = match me {
        Some(user) if perm.can("write") => ancestors::can_edit(&mut tx, ancestor, user).await?,
        _ => false,
    };
    let creator = claims::creator(&mut tx, ancestor).await?;
    let editors = claims::editors(&mut tx, ancestor).await?;
    let editor_ids: BTreeSet<Uuid> = editors.iter().map(|e| e.user_id).collect();
    let documents = ancestors::documents(&mut tx, ancestor, sensitive, None).await?;
    let mut claims_of = claims::list(&mut tx, &[ancestor], sensitive, None)
        .await?
        .remove(&ancestor)
        .unwrap_or_default();

    // Fields in the order a person reads them; conditions in the order they show.
    let mut units: Vec<Unit> = [
        Unit::DisplayName,
        Unit::SexAtBirth,
        Unit::Born,
        Unit::BornPlace,
        Unit::Death,
        Unit::DeathPlace,
        Unit::Notes,
    ]
    .into_iter()
    .chain(resolved.condition_order.iter().cloned())
    .collect();
    for c in &resolved.conflicts {
        if !units.contains(&c.unit) && c.unit != Unit::Sensitivity {
            units.push(c.unit.clone());
        }
    }
    let mut fields = Vec::new();
    for unit in &units {
        let key = unit.to_string();
        let value = resolved.facts.get(unit).cloned();
        let conflict = resolved.conflict(unit);
        let withheld = resolved.withheld.iter().any(|w| &w.unit == unit);
        let mine: Vec<claims::Claim> = claims_of.iter().filter(|c| c.unit == key).cloned().collect();
        claims_of.retain(|c| c.unit != key);
        if value.is_none() && conflict.is_none() && !withheld && mine.is_empty() {
            continue;
        }
        let (from, files) = match resolved.provenance.get(unit) {
            Some(Provenance::Authored { .. }) => ("person", 0),
            Some(Provenance::Sources(ids)) => ("files", ids.len()),
            None => ("none", 0),
        };
        let conflict = conflict.map(|c| {
            json!({
                "values": c.values.iter().map(|v| json!({
                    "value": v.value,
                    "files": v.publications.len(),
                    "shown": Some(&v.value) == value.as_ref(),
                })).collect::<Vec<_>>(),
                "withheld_by": c.withheld_by.as_ref().map(|(u, v)| json!({"field": u.to_string(), "value": v})),
            })
        });
        fields.push(json!({
            "field": key,
            "value": value,
            "from": from,
            "files": files,
            "conflict": conflict,
            "withheld": withheld,
            "claims": mine,
        }));
    }
    // A claim on a field the relative no longer shows stays visible, under its field: one entry per
    // field, however many claims it has.
    for (unit, list) in claims::group_by_unit(claims_of) {
        fields.push(json!({
            "field": unit, "value": Value::Null, "from": "none", "files": 0,
            "conflict": Value::Null, "withheld": false, "claims": list,
        }));
    }

    let mut descendants = Vec::new();
    let mut linked: BTreeSet<Uuid> = BTreeSet::new();
    for d in claims::descendants(&mut tx, ancestor).await? {
        linked.insert(d.profile_id);
        let Some((slug, name)) = readable(&mut tx, &caller.0, d.profile_id).await? else {
            continue;
        };
        descendants.push(json!({
            "profile": {"slug": slug, "display_name": name},
            "relationship": d.relationship,
            "has_login": d.user_id.is_some(),
            "editor": d.user_id.is_some_and(|u| editor_ids.contains(&u)),
            "creator": d.user_id.is_some() && d.user_id == creator,
            "you": d.user_id.is_some() && d.user_id == me,
            "this_profile": d.profile_id == perm.profile.id,
        }));
    }
    // Profiles with a login it can still be linked to: never one that already shows it and the caller
    // can read (those are listed above); a profile the caller cannot read is offered as the household
    // page names it, and linking it again keeps its link.
    let mut link_choices = Vec::new();
    if can_edit {
        let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
            "select id, slug, display_name from profile
             where household_id = $1 and user_id is not null and id <> $2 order by display_name, id",
        )
        .bind(perm.profile.household_id)
        .bind(perm.profile.id)
        .fetch_all(&mut *tx)
        .await?;
        for (pid, slug, name) in rows {
            if linked.contains(&pid) && readable(&mut tx, &caller.0, pid).await?.is_some() {
                continue;
            }
            link_choices.push(json!({"slug": slug, "display_name": name}));
        }
    }
    let history = claims::history(&mut tx, ancestor, None, None, HISTORY_PAGE).await?;
    tx.commit().await?;
    let mut ev = event(&caller.0, &perm, "read", family::TABLE, &[member.id.to_string()]);
    ev.rows_out = Some(1);
    audit_read(&rt, &ev, read_at).await?;
    Ok((
        StatusCode::OK,
        Json(json!({
            "id": member.id,
            "relationship": member.relationship,
            "shared_revision": resolved.token(),
            "sensitive": resolved.sensitive,
            "can_edit": can_edit,
            // the creator decides who else edits only while they may edit it themselves
            "creator": can_edit && me.is_some() && me == creator,
            "editors": editors.iter().map(|e| json!({
                "name": e.display_name, "creator": e.creator, "you": Some(e.user_id) == me,
            })).collect::<Vec<_>>(),
            "descendants": descendants,
            "link_choices": link_choices,
            "fields": fields,
            "documents": documents,
            "history": history_out(history, me),
        })),
    ))
}

#[derive(serde::Deserialize)]
struct HistoryQuery {
    before: Option<i64>,
}

async fn history_page(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    Query(q): Query<HistoryQuery>,
) -> Answer {
    let (mut tx, read_at) = snapshot(&rt).await?;
    let perm = own(&mut tx, &caller, &p, None).await?;
    let (member, ancestor) = shared_member(&mut tx, &perm, &id).await?;
    let entries = claims::history(&mut tx, ancestor, q.before, None, HISTORY_PAGE).await?;
    tx.commit().await?;
    audit_read(
        &rt,
        &event(&caller.0, &perm, "read", family::TABLE, &[member.id.to_string()]),
        read_at,
    )
    .await?;
    Ok((StatusCode::OK, Json(history_out(entries, caller.0.user_id))))
}

/// Lock the history head and the profile, read the relative again under the locks, lock its
/// ancestor and check the caller may edit it.
async fn editing(
    conn: &mut PgConnection,
    caller: &Caller,
    perm: &Permission,
    raw: &str,
) -> Result<(Member, Uuid, Uuid), ApiError> {
    shared::lock_history_of_profile(&mut *conn, perm.profile.id).await?;
    access::lock_profile_for_update(&mut *conn, perm.profile.id).await?;
    let (member, ancestor) = shared_member(&mut *conn, perm, raw).await?;
    ancestors::lock(&mut *conn, &[ancestor]).await?;
    let user = caller.0.user_id.ok_or_else(unknown)?;
    if !ancestors::can_edit(&mut *conn, ancestor, user).await? {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Only the people who may edit this shared relative can change it.",
        ));
    }
    Ok((member, ancestor, user))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimBody {
    field: String,
    assertion: String,
    #[serde(default)]
    document_id: Option<Uuid>,
    #[serde(default)]
    note: Option<String>,
}

async fn add_claim(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    body: Result<Json<ClaimBody>, JsonRejection>,
) -> Answer {
    let Json(body) = body.map_err(|e| bad_input(e.body_text()))?;
    let claim = ClaimIn::parse(&body.field, &body.assertion, body.document_id, body.note.as_deref())
        .map_err(|e| bad_input(e.to_string()))?;
    let mut tx = rt.pool.begin().await?;
    let perm = own(&mut tx, &caller, &p, Some("write")).await?;
    let (member, ancestor, user) = editing(&mut tx, &caller, &perm, &id).await?;
    let now = claims::facts_of(&mut tx, &member, shared::At::Current)
        .await?
        .ok_or_else(unknown)?;
    if !claims::claimable(&now.facts).any(|u| *u == claim.unit) && now.conflict(&claim.unit).is_none() {
        return Err(bad_input(
            "field: this relative shows no such fact; name one of the fields it shows.",
        ));
    }
    let sensitive = perm.may_read_sensitive("read:records");
    let claim_id = claims::add(&mut tx, ancestor, &claim, Some(user), None, sensitive)
        .await
        .map_err(|e| match e {
            ownhealth_core::Error::NotFound(m) => ApiError::new(StatusCode::NOT_FOUND, "unknown", m),
            e => e.into(),
        })?;
    write_audit(
        &mut tx,
        &event(
            &caller.0,
            &perm,
            "write",
            "family_claim",
            &[member.id.to_string(), claim_id.to_string()],
        ),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!({"id": claim_id}))))
}

async fn withdraw_claim(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id, claim)): Path<(String, String, String)>,
) -> Answer {
    let claim = Uuid::parse_str(&claim).map_err(|_| unknown())?;
    let mut tx = rt.pool.begin().await?;
    let perm = own(&mut tx, &caller, &p, Some("write")).await?;
    let (member, ancestor, user) = editing(&mut tx, &caller, &perm, &id).await?;
    claims::withdraw(
        &mut tx,
        ancestor,
        claim,
        Some(user),
        perm.may_read_sensitive("read:records"),
    )
    .await
    .map_err(|e| match e {
        ownhealth_core::Error::NotFound(m) => ApiError::new(StatusCode::NOT_FOUND, "unknown", m),
        e => e.into(),
    })?;
    write_audit(
        &mut tx,
        &event(
            &caller.0,
            &perm,
            "retract",
            "family_claim",
            &[member.id.to_string(), claim.to_string()],
        ),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({"id": claim, "status": "withdrawn"}))))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EditorBody {
    profile: String,
    editor: bool,
}

async fn set_editor(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    body: Result<Json<EditorBody>, JsonRejection>,
) -> Answer {
    let Json(body) = body.map_err(|e| bad_input(e.body_text()))?;
    let mut tx = rt.pool.begin().await?;
    let perm = own(&mut tx, &caller, &p, Some("write")).await?;
    let (member, ancestor, user) = editing(&mut tx, &caller, &perm, &id).await?;
    if claims::creator(&mut tx, ancestor).await? != Some(user) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Only the person who created this shared relative decides who else may edit it.",
        ));
    }
    let target = match Uuid::parse_str(&body.profile) {
        Ok(pid) => access::get_profile(&mut tx, pid).await?,
        Err(_) => access::get_profile_by_slug(&mut tx, perm.profile.household_id, &body.profile).await?,
    };
    let target = target
        .filter(|t| t.household_id == perm.profile.household_id)
        .ok_or_else(|| {
            bad_input("profile: a profile of this household that shows this relative and has its own login.")
        })?;
    ancestors::set_editor(&mut tx, ancestor, user, target.id, body.editor)
        .await
        .map_err(|e| match e {
            ownhealth_core::Error::NotFound(_) => {
                bad_input("profile: a profile of this household that shows this relative and has its own login.")
            }
            e => e.into(),
        })?;
    write_audit(
        &mut tx,
        &event(&caller.0, &perm, "share", family::TABLE, &[member.id.to_string()]),
    )
    .await?;
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({"profile": target.slug, "editor": body.editor})),
    ))
}
