//! v0.3 Insight: family history and the pedigree (`core::family`, migration 1110).
//!
//! - `GET /profiles/{p}/family`: the current relatives and the catalog (relationship codes, condition
//!   kinds) the add/edit form offers.
//! - `POST /profiles/{p}/family`, `PUT /profiles/{p}/family/{id}` (a new version),
//!   `DELETE /profiles/{p}/family/{id}?reason=` (retract).
//! - `GET /profiles/{p}/pedigree`: the drawing data for this profile's own rows, placed by
//!   `relationships.yaml`, and under `patterns` the ownhealth.family/v1 document of the same rows:
//!   the guideline patterns they show (`ownhealth_rules::family`), worded in es and en.
//!
//! - `POST /profiles/{p}/family/gedcom/preview` (multipart `file`) and `POST /profiles/{p}/family/gedcom`
//!   (`file` and `self`): a GEDCOM family tree read in memory and never stored (`core::gedcom`). The
//!   preview lists its people by position with sex, birth year, death and links, never a name; the
//!   import turns each relative of `self` into a `family_proposal` review item. Both need the `import`
//!   action and `read:records`.
//!
//! - `GET /profiles/{p}/family-shares`: what this profile lets its results feed as hints in each other
//!   profile of the household (`family_share`, migration 1111), with that profile's minor flag and the
//!   degree of its relative row linked to this one. A profile the caller has no access to is masked:
//!   its id, no name, no minor flag, no degree. The degree needs `read:records` there (`history`), and
//!   a row with a sensitivity tag also `read:sensitive`. `PUT` `{target, categories}` sets one pair;
//!   widening it needs step-up, narrowing does not. `DELETE ?target=` revokes it. Only this profile's
//!   manager reads or writes them, and a minor's profile shares nothing.
//!
//! Reading needs `read:records`; a row with a sensitivity tag is left out without `read:sensitive`.
//! A relative linked to their own profile shows that profile's name only when the caller can read
//! it (`read:records` there); otherwise the row comes back masked: no name, no years, no conditions.
//! Writing needs the role action `write`. A masked row can only be removed, or unlinked by a new
//! version that holds what the caller sends. Nothing here enters the hashed state body.

use axum::extract::multipart::MultipartRejection;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Datelike;
use ownhealth_core::Runtime;
use ownhealth_core::access::{self, Permission, Principal, accessible_profiles, effective_permission};
use ownhealth_core::audit::{AuditEvent, write_audit, write_audit_at};
use ownhealth_core::family::{
    self, Catalog, DerivedPlacement, EdgeIn, FamilyDocument, FamilyEdge, LinkChange, Member, MemberIn,
};
use ownhealth_core::family::{ancestors, gate};
use ownhealth_core::gedcom;
use ownhealth_core::langs::LANGS;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::ApiError;
use crate::extract::Caller;

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/profiles/{p}/family", get(list).post(add))
        .route("/profiles/{p}/family/{id}", axum::routing::put(update).delete(retract))
        .route("/profiles/{p}/family/documents", get(document_choices))
        .route("/profiles/{p}/family/{id}/descendants", post(share_ancestor))
        .route(
            "/profiles/{p}/family/evidence",
            get(staged_evidence)
                .post(stage_ancestor_document)
                .layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/profiles/{p}/family/{id}/documents",
            post(upload_ancestor_document).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/profiles/{p}/family/{id}/documents/{doc}", get(ancestor_file))
        .route("/profiles/{p}/family/edges", post(add_edge))
        .route(
            "/profiles/{p}/family/edges/{id}",
            axum::routing::put(update_edge).delete(retract_edge),
        )
        .route("/profiles/{p}/pedigree", get(pedigree))
        .route(
            "/profiles/{p}/family/gedcom/preview",
            post(gedcom_preview).layer(DefaultBodyLimit::max(gedcom::MAX_BYTES + FORM_SLACK)),
        )
        .route(
            "/profiles/{p}/family/gedcom",
            post(gedcom_import).layer(DefaultBodyLimit::max(gedcom::MAX_BYTES + FORM_SLACK)),
        )
        .route(
            "/profiles/{p}/family-shares",
            get(list_shares).put(put_share).delete(delete_share),
        )
}

type Answer = Result<(StatusCode, Json<Value>), ApiError>;

/// Room for the multipart framing and the `self` field around a tree file of the largest size.
const FORM_SLACK: usize = 64 * 1024;
pub const PROMOTION_SEPARATE_DETACH_MESSAGE: &str =
    "Detach the documents in a separate request, then make this relative shared.";

fn bad_input(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "bad_input", message)
}

fn unknown() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "unknown", "No such relative.")
}

fn body_object(body: Result<Json<Value>, JsonRejection>) -> Result<Map<String, Value>, ApiError> {
    match body {
        Ok(Json(Value::Object(m))) => Ok(m),
        Ok(_) => Err(bad_input("The body must be a JSON object.")),
        Err(e) => Err(bad_input(format!("JSON decode error: {}", e.body_text()))),
    }
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    action: &str,
    ids: &[String],
) -> Result<(), ApiError> {
    write_audit(conn, &event(principal, perm, action, ids)).await?;
    Ok(())
}

async fn audit_edge(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    action: &str,
    ids: &[String],
) -> Result<(), ApiError> {
    let mut e = event(principal, perm, action, ids);
    e.resource_type = Some("family_edge".into());
    write_audit(conn, &e).await?;
    Ok(())
}

fn event(principal: &Principal, perm: &Permission, action: &str, ids: &[String]) -> AuditEvent {
    let via = if principal.kind == ownhealth_core::access::PrincipalKind::Token {
        "api"
    } else {
        "ui"
    };
    let mut ev = AuditEvent::new(principal.actor_kind(), via, action);
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.tool = Some("family".into());
    ev.profile_id = Some(perm.profile.id);
    ev.resource_type = Some(family::TABLE.into());
    ev.resource_ids = Some(ids.to_vec());
    ev.rows_out = Some(i32::try_from(ids.len()).unwrap_or(i32::MAX));
    ev
}

/// The linked profile as the caller may see it: `Some((slug, name))` when readable.
async fn readable(
    conn: &mut PgConnection,
    principal: &Principal,
    profile_id: Uuid,
    include_emergency: bool,
) -> Result<Option<(String, String)>, ApiError> {
    Ok(match effective_permission(conn, principal, profile_id).await {
        Ok(perm) if perm.own_scopes.contains("read:records") || (include_emergency && perm.has("read:records")) => {
            perm.record_read(&["read:records"]);
            Some((perm.profile.slug, perm.profile.display_name))
        }
        Ok(_) | Err(ownhealth_core::Error::AccessDenied { .. }) => None,
        Err(e) => return Err(e.into()),
    })
}

/// One relative as the caller may see it.
struct Shown {
    member: Member,
    /// `Some` when linked and readable; a linked row that is not readable is masked.
    linked: Option<(String, String)>,
    documents: Vec<FamilyDocument>,
    /// A shared link's own profile documents, private to this profile (kept from the local
    /// relative it was promoted from). A local relative's profile documents are `documents`.
    profile_documents: Vec<FamilyDocument>,
    can_edit_shared: bool,
}

impl Shown {
    fn masked(&self) -> bool {
        self.member.linked_profile_id.is_some() && self.linked.is_none()
    }

    fn name(&self) -> Value {
        if self.masked() {
            return Value::Null;
        }
        match (&self.member.display_name, &self.linked) {
            (Some(n), _) => json!(n),
            (None, Some((_, n))) => json!(n),
            _ => Value::Null,
        }
    }

    fn out(&self, can_read: bool) -> Value {
        let m = &self.member;
        let masked = self.masked() || !can_read;
        let hide = |v: Value| if masked { Value::Null } else { v };
        let mut out = json!({
            "id": m.id,
            "relationship": m.relationship,
            "display_name": hide(json!(m.display_name)),
            "name": if can_read { self.name() } else { Value::Null },
            "sex_at_birth": m.sex_at_birth,
            "born_year": hide(json!(m.born_year)),
            "deceased": can_read && m.deceased,
            "death_age": hide(json!(m.death_age)),
            "born_date": hide(json!(m.born_date)),
            "born_precision": hide(json!(m.born_precision)),
            "born_place": hide(json!(m.born_place)),
            "death_date": hide(json!(m.death_date)),
            "death_precision": hide(json!(m.death_precision)),
            "death_place": hide(json!(m.death_place)),
            "notes": hide(json!(m.notes)),
            "documents": self.documents,
            "conditions": if masked { json!([]) } else { json!(m.conditions.0) },
            "sensitivity": m.sensitivity,
            "shared": !masked && m.ancestor_id.is_some(),
            "shared_revision": hide(json!(m.ancestor_revision)),
            "can_edit_shared": self.can_edit_shared,
            "linked": m.linked_profile_id.is_some(),
            "linked_profile": self.linked.as_ref().map(|(slug, name)| json!({"slug": slug, "display_name": name})),
            "masked": masked,
            "src": m.citation(),
            "supersedes": m.supersedes,
            "recorded_at": m.recorded_at,
        });
        if m.ancestor_id.is_some() {
            out["profile_documents"] = json!(self.profile_documents);
        }
        out
    }
}

async fn shown(conn: &mut PgConnection, principal: &Principal, perm: &Permission) -> Result<Vec<Shown>, ApiError> {
    let rows = gate::relatives(&mut *conn, perm).await?;
    let mut out = Vec::with_capacity(rows.len());
    for member in rows {
        let linked = match member.linked_profile_id {
            Some(id) => readable(&mut *conn, principal, id, true).await?,
            None => None,
        };
        if member.is_sensitive() {
            perm.record_read(&["read:sensitive"]);
        }
        let can_edit_shared = match (member.ancestor_id, principal.user_id) {
            (Some(id), Some(user)) if perm.can("write") => ancestors::can_edit(&mut *conn, id, user).await?,
            _ => false,
        };
        out.push(Shown {
            member,
            linked,
            documents: Vec::new(),
            profile_documents: Vec::new(),
            can_edit_shared,
        });
    }
    Ok(out)
}

/// `base` with each registry language's text of a catalog name under `<prefix><lang>` (`en`,
/// `short_en`), the UI's `Localized` and `Suffixed`. A registry language the catalog lacks is null
/// here, never another language's text; `tests/langs.rs` names it.
fn with_texts(mut base: Value, prefix: &str, texts: Option<&[(&'static str, &str)]>) -> Value {
    if let Some(m) = base.as_object_mut() {
        for l in LANGS {
            let text = texts.and_then(|t| t.iter().find(|(c, _)| *c == l)).map(|(_, t)| *t);
            m.insert(format!("{prefix}{l}"), json!(text));
        }
    }
    base
}

fn catalog_out(cat: &Catalog) -> Value {
    json!({
        "version": cat.version,
        "relationships": cat.relationships.iter().map(|r| with_texts(json!({
            "code": r.code, "generation": r.generation, "side": r.side, "sex": r.sex,
        }), "", Some(&r.names()))).collect::<Vec<_>>(),
        "conditions": cat.conditions.iter().map(|c| with_texts(with_texts(json!({
            "kind": c.kind, "group": c.group,
        }), "", Some(&c.names())), "short_", Some(&c.shorts()))).collect::<Vec<_>>(),
    })
}

/// `linked_profile`: a slug or id of a profile the caller can read, in the same household.
async fn link_target(conn: &mut PgConnection, principal: &Principal, v: &Value) -> Result<Option<Uuid>, ApiError> {
    let refused = || bad_input("linked_profile: not a profile of this household you can read.");
    let s = match v {
        Value::Null => return Ok(None),
        Value::String(s) if !s.trim().is_empty() => s.trim(),
        _ => return Err(refused()),
    };
    let id = match Uuid::parse_str(s) {
        Ok(id) => id,
        Err(_) => accessible_profiles(&mut *conn, principal)
            .await?
            .into_iter()
            .find(|p| p.profile.slug == s)
            .map(|p| p.profile.id)
            .ok_or_else(refused)?,
    };
    readable(conn, principal, id, false).await?.ok_or_else(refused)?;
    Ok(Some(id))
}

/// `old` is the version corrected, only when the caller may read it.
fn member_in(profile_id: Uuid, body: &Map<String, Value>, old: Option<&Member>) -> Result<MemberIn, ApiError> {
    let mut data: Map<String, Value> = body
        .iter()
        .filter(|(k, _)| {
            !matches!(
                k.as_str(),
                "linked_profile"
                    | "reason"
                    | "profile_id"
                    | "fhir"
                    | "attach_document_ids"
                    | "detach_document_ids"
                    | "shared"
                    | "shared_revision"
            )
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    data.insert("profile_id".into(), json!(profile_id));
    if let Some(old) = old {
        if old.ancestor_id.is_some() {
            data.entry("deceased").or_insert(Value::Bool(true));
        }
        let legacy_birth_change =
            !data.contains_key("born_date") && data.get("born_year").is_some_and(|v| v != &json!(old.born_year));
        if !legacy_birth_change {
            data.entry("born_date").or_insert_with(|| json!(old.born_date));
            if data.get("born_date") == Some(&json!(old.born_date)) {
                data.entry("born_precision")
                    .or_insert_with(|| json!(old.born_precision));
            }
        }
        data.entry("born_place").or_insert_with(|| json!(old.born_place));
        if data.get("deceased") != Some(&Value::Bool(false)) {
            data.entry("death_date").or_insert_with(|| json!(old.death_date));
            if data.get("death_date") == Some(&json!(old.death_date)) {
                data.entry("death_precision")
                    .or_insert_with(|| json!(old.death_precision));
            }
            data.entry("death_place").or_insert_with(|| json!(old.death_place));
        }
        data.entry("notes").or_insert_with(|| json!(old.notes));
        if old.restricted {
            data.insert("restricted".into(), Value::Bool(true));
        }
    }
    let m: MemberIn = serde_json::from_value(Value::Object(data)).map_err(|e| bad_input(e.to_string()))?;
    m.normalized_correction(old, None).map_err(|e| bad_input(e.to_string()))
}

/// A profile appears at most once among one profile's current relatives.
async fn linked_once(
    conn: &mut PgConnection,
    profile_id: Uuid,
    link: Uuid,
    except: Option<Uuid>,
) -> Result<(), ApiError> {
    lock_profile(&mut *conn, profile_id).await?;
    if family::link_is_taken(conn, profile_id, link, except).await? {
        return Err(bad_input(
            "linked_profile: this profile is already linked to another relative.",
        ));
    }
    Ok(())
}

fn src(principal: &Principal, profile_id: Uuid) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile_id),
        label: Some("manual".into()), // a code: the UI says "entered by hand" in its language
        ..SrcIn::manual(principal.user_id)
    })
}

/// A current relative of this profile that the caller may change. A row linked to a profile the
/// caller cannot read is refused unless `masked_ok`: removing it, or unlinking it with a new version
/// that holds only what the caller sends, shows nothing of the linked profile.
async fn editable(
    conn: &mut PgConnection,
    principal: &Principal,
    perm: &Permission,
    id: &str,
    masked_ok: bool,
) -> Result<Member, ApiError> {
    let id = Uuid::parse_str(id).map_err(|_| unknown())?;
    // a change needs the caller's own grant to read the relative: emergency access only reads
    let m = gate::changeable(&mut *conn, perm, id).await?.ok_or_else(unknown)?;
    if let Some(l) = m.linked_profile_id
        && !masked_ok
        && readable(&mut *conn, principal, l, false).await?.is_none()
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "This relative is linked to a profile you cannot read.",
        ));
    }
    Ok(m)
}

fn documents_shown(perm: &Permission, row: &Shown) -> bool {
    !row.masked() && perm.has("read:records") && (!row.member.is_sensitive() || perm.may_read_sensitive("read:records"))
}

async fn fill_documents(conn: &mut PgConnection, perm: &Permission, row: &mut Shown) -> Result<(), ApiError> {
    fill_all_documents(conn, perm, std::slice::from_mut(row)).await
}

/// Local members' files, shared ancestors' evidence and shared links' private profile documents
/// each load in one batch; a link's private documents come from the caller's own grant, as the
/// shared relative itself does.
async fn fill_all_documents(conn: &mut PgConnection, perm: &Permission, rows: &mut [Shown]) -> Result<(), ApiError> {
    let ids = |shared: bool| -> Vec<Uuid> {
        rows.iter()
            .filter(|row| row.member.ancestor_id.is_some() == shared && documents_shown(perm, row))
            .map(|row| row.member.id)
            .collect()
    };
    let (local, links) = (ids(false), ids(true));
    let mut local = family::visible_documents_for(&mut *conn, perm, &local).await?;
    let own = perm.own_only();
    let mut private = if own.has("read:records") {
        family::visible_documents_for(&mut *conn, &own, &links).await?
    } else {
        Default::default()
    };
    let shared: Vec<Uuid> = if perm.own_scopes.contains("read:records") {
        rows.iter()
            .filter(|row| documents_shown(perm, row))
            .filter_map(|row| row.member.ancestor_id)
            .collect()
    } else {
        Vec::new()
    };
    let shared = ancestors::documents_for(&mut *conn, &shared, own.may_read_sensitive("read:records"), None).await?;
    for row in rows.iter_mut().filter(|row| documents_shown(perm, row)) {
        row.documents = match row.member.ancestor_id {
            Some(id) if perm.own_scopes.contains("read:records") => {
                row.profile_documents = private.remove(&row.member.id).unwrap_or_default();
                shared.get(&id).cloned().unwrap_or_default()
            }
            Some(_) => Vec::new(),
            None => local.remove(&row.member.id).unwrap_or_default(),
        };
    }
    Ok(())
}

async fn one(conn: &mut PgConnection, principal: &Principal, perm: &Permission, id: Uuid) -> Result<Value, ApiError> {
    let own = perm.own_only();
    // the caller wrote this row; its facts show only when the caller's own grant reads them
    let (member, seen) = gate::written(&mut *conn, &own, id).await?.ok_or_else(unknown)?;
    let linked = match member.linked_profile_id {
        Some(l) => readable(&mut *conn, principal, l, false).await?,
        None => None,
    };
    let can_edit_shared = match (member.ancestor_id, principal.user_id) {
        (Some(id), Some(user)) if perm.can("write") && perm.own_scopes.contains("read:records") => {
            ancestors::can_edit(&mut *conn, id, user).await?
        }
        _ => false,
    };
    let mut row = Shown {
        member,
        linked,
        documents: Vec::new(),
        profile_documents: Vec::new(),
        can_edit_shared,
    };
    if seen {
        fill_documents(conn, &own, &mut row).await?;
    }
    Ok(row.out(seen))
}

fn document_ids(body: &Map<String, Value>, key: &str) -> Result<Vec<Uuid>, ApiError> {
    let Some(value) = body.get(key) else {
        return Ok(Vec::new());
    };
    let ids: Vec<Uuid> = serde_json::from_value(value.clone()).map_err(|_| bad_input("Expected document IDs."))?;
    if ids.len() > family::MAX_DOCUMENT_CHANGES {
        return Err(bad_input("Too many document IDs."));
    }
    Ok(ids)
}

async fn wanted_documents(
    conn: &mut PgConnection,
    perm: &Permission,
    body: &Map<String, Value>,
    key: &str,
) -> Result<Vec<Uuid>, ApiError> {
    let ids = document_ids(body, key)?;
    for &id in &ids {
        if !perm.has("read:records") || !ownhealth_core::documents::file_opens(&mut *conn, perm, id).await? {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "unknown", "No such document."));
        }
    }
    Ok(ids)
}

async fn document_choices(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Answer {
    let search = q.get("q").map_or("", |s| s.trim());
    if search.chars().count() > 200 {
        return Err(bad_input("q: at most 200 characters."));
    }
    let mut tx = rt.pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let read_at = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    let perm = caller
        .require(&mut tx, &p, Some("read:records"), Some("write"))
        .await?
        .own_only();
    if !perm.has("read:records") {
        return Err(unknown());
    }
    let mut documents = Vec::new();
    let mut before = None;
    const BATCH_SIZE: usize = 64;
    const CHOICES: usize = 30;
    while documents.len() < CHOICES {
        let candidates = sqlx::query_as::<
            _,
            (
                Uuid,
                Option<String>,
                Option<chrono::DateTime<chrono::Utc>>,
                chrono::DateTime<chrono::Utc>,
            ),
        >(
            "select id, filename, collected_at, created_at from document where profile_id = $1
             and ($2 = '' or strpos(lower(filename), lower($2)) > 0)
             and ($3::timestamptz is null or created_at < $3 or (created_at = $3 and id > $4))
             order by created_at desc, id limit $5",
        )
        .bind(perm.profile.id)
        .bind(search)
        .bind(before.map(|(created_at, _)| created_at))
        .bind(before.map(|(_, id)| id))
        .bind(BATCH_SIZE as i64)
        .fetch_all(&mut *tx)
        .await?;
        let last_batch = candidates.len() < BATCH_SIZE;
        for (id, filename, collected_at, created_at) in candidates {
            before = Some((created_at, id));
            if ownhealth_core::documents::file_opens(&mut tx, &perm, id).await? {
                documents.push(FamilyDocument {
                    id,
                    filename,
                    collected_at,
                });
                if documents.len() == CHOICES {
                    break;
                }
            }
        }
        if last_batch {
            break;
        }
    }
    tx.commit().await?;
    let ids: Vec<_> = documents.iter().map(|doc| doc.id.to_string()).collect();
    let mut event = event(&caller.0, &perm, "read", &ids);
    event.resource_type = Some("document".into());
    let mut tx = rt.pool.begin().await?;
    write_audit_at(&mut tx, &event, Some(read_at)).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({"items": documents}))))
}

// ------------------------------------------------------------------ handlers ----

fn edge_out(e: &FamilyEdge) -> Value {
    json!({
        "id": e.id,
        "from_id": e.from_member_id,
        "to_id": e.to_member_id,
        "relationship": e.relationship,
        "src": e.src_id,
        "supersedes": e.supersedes,
        "recorded_at": e.recorded_at,
    })
}

fn visible_edges(rows: &[Shown], edges: &[FamilyEdge]) -> Vec<FamilyEdge> {
    let vis: std::collections::BTreeSet<Uuid> = rows.iter().map(|r| r.member.id).collect();
    edges
        .iter()
        .filter(|e| vis.contains(&e.from_member_id) && e.to_member_id.is_none_or(|t| vis.contains(&t)))
        .cloned()
        .collect()
}

fn placements_for(
    rows: &[Shown],
    edges: &[FamilyEdge],
    cat: &Catalog,
) -> std::collections::BTreeMap<Uuid, DerivedPlacement> {
    let members: Vec<Member> = rows.iter().map(|r| r.member.clone()).collect();
    family::derive_placements(&members, edges, cat)
}

async fn list(State(rt): State<Runtime>, caller: Caller, Path(p): Path<String>) -> Answer {
    let mut tx = rt.pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    let read_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let mut rows = shown(&mut tx, &caller.0, &perm).await?;
    fill_all_documents(&mut tx, &perm, &mut rows).await?;
    let all_edges = family::list_edges(&mut tx, perm.profile.id).await?;
    let edges = visible_edges(&rows, &all_edges);
    let ids: Vec<String> = rows.iter().map(|r| r.member.id.to_string()).collect();
    tx.commit().await?;
    let mut tx = rt.pool.begin().await?;
    write_audit_at(&mut tx, &event(&caller.0, &perm, "read", &ids), Some(read_at)).await?;
    tx.commit().await?;
    let cat = family::catalog()?;
    let placed = placements_for(&rows, &edges, cat);
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut v = r.out(true);
            if let (Some(obj), Some(pl)) = (v.as_object_mut(), placed.get(&r.member.id)) {
                obj.insert("generation".into(), json!(pl.generation));
                obj.insert("degree".into(), json!(pl.degree));
                obj.insert("side".into(), json!(pl.side));
            }
            v
        })
        .collect();
    let edge_items: Vec<Value> = edges.iter().map(edge_out).collect();
    Ok((
        StatusCode::OK,
        Json(json!({"items": items, "edges": edge_items, "catalog": catalog_out(cat)})),
    ))
}

async fn add(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let body = body_object(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, Some("write")).await?;
    let member = member_in(perm.profile.id, &body, None)?;
    let own = perm.own_only();
    // the new version's own sensitivity, labels or restriction: the caller must be able to read it
    if member.is_sensitive() && !own.may_read_sensitive("read:records") {
        return Err(ownhealth_core::Error::access_denied("insufficient_scope", "This needs read:sensitive.").into());
    }
    lock_profile(&mut tx, perm.profile.id).await?;
    let link = match body.get("linked_profile") {
        Some(v) => link_target(&mut tx, &caller.0, v).await?,
        None => None,
    };
    if let Some(l) = link {
        linked_once(&mut tx, perm.profile.id, l, None).await?;
    }
    let create_shared = match body.get("shared") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(bad_input("shared: expected a boolean.")),
    };
    let source = src(&caller.0, perm.profile.id);
    let done = if create_shared {
        if !own.has("read:records") || link.is_some() || !document_ids(&body, "detach_document_ids")?.is_empty() {
            return Err(bad_input(
                "Shared ancestors use their own documents and a descendant link.",
            ));
        }
        let user = caller.0.user_id.ok_or_else(unknown)?;
        let added = ancestors::create(&mut tx, &member, &source, "person", Some(user)).await?;
        let ancestor = gate::ancestor_of(&mut tx, &perm, added.id).await?.ok_or_else(unknown)?;
        let staged = document_ids(&body, "attach_document_ids")?;
        ancestors::change_documents(&mut tx, &own, ancestor, user, &staged, &[]).await?;
        added
    } else {
        let attach = wanted_documents(&mut tx, &own, &body, "attach_document_ids").await?;
        let detach = wanted_documents(&mut tx, &own, &body, "detach_document_ids").await?;
        let added = family::add(&mut tx, &member, &source, "person", None, link).await?;
        family::change_documents(&mut tx, added.id, &attach, &detach, true).await?;
        added
    };
    audit(&mut tx, &caller.0, &perm, "write", &[done.id.to_string()]).await?;
    let out = one(&mut tx, &caller.0, &perm, done.id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(out)))
}

fn shared_relative_changed() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "stale_version",
        "The shared relative has changed.",
    )
}

/// Body: the full new version. `linked_profile` absent keeps the link, null removes it.
async fn update(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let body = body_object(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, Some("write")).await?;
    let unlink = body.get("linked_profile") == Some(&Value::Null);
    lock_profile(&mut tx, perm.profile.id).await?;
    let old = editable(&mut tx, &caller.0, &perm, &id, unlink).await?;
    let keep = match old.linked_profile_id {
        Some(l) if unlink => readable(&mut tx, &caller.0, l, false).await?.is_some(),
        _ => true,
    };
    // A stale draft of a shared relative is refused before its dates merge with the current record.
    if old.ancestor_id.is_some() {
        if body.get("linked_profile").is_some_and(|value| !value.is_null()) {
            return Err(bad_input("A shared ancestor has their own record."));
        }
        if body.get("shared_revision") != Some(&json!(old.ancestor_revision)) {
            return Err(shared_relative_changed());
        }
    }
    // Nothing of a version the caller may not read decides the new one.
    let member = member_in(perm.profile.id, &body, keep.then_some(&old))?;
    let own = perm.own_only();
    // the new version's own sensitivity, labels or restriction: the caller must be able to read it
    if member.is_sensitive() && !own.may_read_sensitive("read:records") {
        return Err(ownhealth_core::Error::access_denied("insufficient_scope", "This needs read:sensitive.").into());
    }
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or("corrected")
        .to_string();
    if let Some(ancestor) = old.ancestor_id {
        let user = caller.0.user_id.ok_or_else(unknown)?;
        ancestors::correct_from(&mut tx, &old, &member, user, &src(&caller.0, old.profile_id), &reason)
            .await
            .map_err(|error| match error {
                ownhealth_core::Error::Lifecycle(message) if message == ancestors::SHARED_RELATIVE_CHANGED => {
                    shared_relative_changed()
                }
                error => error.into(),
            })?;
        // A detach names shared evidence or one of this link's own profile documents.
        let mut detach = document_ids(&body, "detach_document_ids")?;
        let private = if own.has("read:records") {
            family::own_attached_documents(&mut tx, &own, old.id, &detach).await?
        } else {
            Vec::new()
        };
        if !private.is_empty() {
            detach.retain(|id| !private.contains(id));
            family::change_documents(&mut tx, old.id, &[], &private, true).await?;
        }
        ancestors::change_documents(
            &mut tx,
            &own,
            ancestor,
            user,
            &document_ids(&body, "attach_document_ids")?,
            &detach,
        )
        .await?;
        audit(&mut tx, &caller.0, &perm, "correct", &[old.id.to_string()]).await?;
        let out = one(&mut tx, &caller.0, &perm, old.id).await?;
        tx.commit().await?;
        return Ok((StatusCode::OK, Json(out)));
    }
    if body.get("shared") == Some(&Value::Bool(true)) {
        if !own.has("read:records") || body.get("linked_profile").is_some_and(|value| !value.is_null()) {
            return Err(bad_input("Shared ancestors use their own evidence."));
        }
        if !document_ids(&body, "detach_document_ids")?.is_empty() {
            return Err(bad_input(PROMOTION_SEPARATE_DETACH_MESSAGE));
        }
        let user = caller.0.user_id.ok_or_else(unknown)?;
        let done = ancestors::promote(&mut tx, &old, &member, &src(&caller.0, perm.profile.id), user, &reason).await?;
        let ancestor = gate::ancestor_of(&mut tx, &perm, done.id).await?.ok_or_else(unknown)?;
        ancestors::change_documents(
            &mut tx,
            &own,
            ancestor,
            user,
            &document_ids(&body, "attach_document_ids")?,
            &[],
        )
        .await?;
        audit(
            &mut tx,
            &caller.0,
            &perm,
            "correct",
            &[old.id.to_string(), done.id.to_string()],
        )
        .await?;
        let out = one(&mut tx, &caller.0, &perm, done.id).await?;
        tx.commit().await?;
        return Ok((StatusCode::OK, Json(out)));
    }
    let attach = wanted_documents(&mut tx, &own, &body, "attach_document_ids").await?;
    let detach = wanted_documents(&mut tx, &own, &body, "detach_document_ids").await?;
    let link = match body.get("linked_profile") {
        None => LinkChange::Keep,
        Some(v) => match link_target(&mut tx, &caller.0, v).await? {
            Some(l) => {
                linked_once(&mut tx, perm.profile.id, l, Some(old.id)).await?;
                LinkChange::To(l)
            }
            None => LinkChange::Remove,
        },
    };
    let done = family::supersede(
        &mut tx,
        old.id,
        &member,
        &src(&caller.0, perm.profile.id),
        "person",
        &reason,
        link,
    )
    .await?;
    family::change_documents(&mut tx, done.id, &attach, &detach, keep).await?;
    audit(
        &mut tx,
        &caller.0,
        &perm,
        "correct",
        &[old.id.to_string(), done.id.to_string()],
    )
    .await?;
    let out = one(&mut tx, &caller.0, &perm, done.id).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(out)))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DescendantIn {
    profile: String,
    relationship: String,
    editor: Option<bool>,
}

async fn share_ancestor(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    Json(input): Json<DescendantIn>,
) -> Result<StatusCode, ApiError> {
    let mut tx = rt.pool.begin().await?;
    let perm = caller
        .require(&mut tx, &p, Some("read:records"), Some("write"))
        .await?
        .own_only();
    let member = editable(&mut tx, &caller.0, &perm, &id, false).await?;
    let ancestor = member.ancestor_id.ok_or_else(unknown)?;
    let user = caller.0.user_id.ok_or_else(unknown)?;
    if !ancestors::can_edit(&mut tx, ancestor, user).await? {
        return Err(unknown());
    }
    let target = match Uuid::parse_str(&input.profile) {
        Ok(pid) => ownhealth_core::access::get_profile(&mut tx, pid).await?,
        Err(_) => {
            ownhealth_core::access::get_profile_by_slug(&mut tx, perm.profile.household_id, &input.profile).await?
        }
    };
    let target = target
        .filter(|target| target.household_id == perm.profile.household_id)
        .ok_or_else(unknown)?;
    // A profile with a login holds the link for its person. A profile without one is held by whoever
    // manages it, so the caller must manage it: an owner or guardian grant of their own (#413).
    if target.user_id.is_none() {
        if !manages(&mut tx, &caller.0, target.id).await? {
            return Err(unknown());
        }
        // editing a shared relative goes to an account; a profile without a login has none
        if input.editor == Some(true) {
            return Err(ownhealth_core::Error::Invalid(
                "Only a profile with its own login can edit a shared relative.".into(),
            )
            .into());
        }
        // The caller's grant on the target is what lets this link through, so it must still hold when
        // the link commits. Hold that grant row (and the caller's account) until then: a revocation
        // deletes or rewrites the row, so it either waits for this link or this waits for it, and the
        // authority is read again under the lock. The history head comes before any profile lock.
        family::shared::lock_history_of_profile(&mut tx, target.id).await?;
        if !access::lock_profile_with_grant(&mut tx, target.id, user, access::ProfileLock::NoKeyUpdate).await?
            || !manages(&mut tx, &caller.0, target.id).await?
        {
            return Err(unknown());
        }
    }
    ancestors::link_descendant(
        &mut tx,
        &member,
        target.id,
        &input.relationship,
        perm.may_read_sensitive("read:records"),
        user,
        &src(&caller.0, target.id),
    )
    .await
    .map_err(|err| match err {
        ownhealth_core::Error::NotFound(_) => unknown(),
        other => other.into(),
    })?;
    if let Some(edit) = input.editor
        && target.user_id.is_some()
    {
        ancestors::set_editor(&mut tx, ancestor, user, target.id, edit).await?;
    }
    audit(&mut tx, &caller.0, &perm, "share", &[member.id.to_string()]).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The caller manages `profile` on a grant of their own: owner or guardian, never an emergency grant.
async fn manages(conn: &mut PgConnection, principal: &Principal, profile: Uuid) -> Result<bool, ApiError> {
    match ownhealth_core::access::effective_permission(conn, principal, profile).await {
        Ok(p) => Ok(p.has_ordinary_grant
            && !p.break_glass
            && matches!(p.role.as_str(), "owner" | "guardian")
            && p.can("write")),
        Err(ownhealth_core::Error::AccessDenied { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

async fn shared_for(conn: &mut PgConnection, perm: &Permission, raw: &str) -> Result<Member, ApiError> {
    let id = Uuid::parse_str(raw).map_err(|_| unknown())?;
    gate::relative(conn, perm, id, family::Cutoff::Now)
        .await?
        .filter(|row| row.status == "current" && row.ancestor_id.is_some())
        .ok_or_else(unknown)
}

#[derive(serde::Deserialize)]
struct EvidenceQuery {
    #[serde(default)]
    sensitive: bool,
}

async fn upload_ancestor_document(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    Query(EvidenceQuery { sensitive }): Query<EvidenceQuery>,
    multipart: Multipart,
) -> Answer {
    let upload = read_evidence_upload(multipart).await?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller
        .require(&mut tx, &p, Some("read:records"), Some("write"))
        .await?
        .own_only();
    lock_profile(&mut tx, perm.profile.id).await?;
    let member = shared_for(&mut tx, &perm, &id).await?;
    let ancestor = member.ancestor_id.ok_or_else(unknown)?;
    ancestors::lock(&mut tx, &[ancestor]).await?;
    let member = shared_for(&mut tx, &perm, &id).await?;
    let user = caller.0.user_id.ok_or_else(unknown)?;
    if (sensitive && !perm.may_read_sensitive("read:records")) || !ancestors::can_edit(&mut tx, ancestor, user).await? {
        return Err(unknown());
    }
    let result = store_ancestor_document(&rt, &mut tx, upload, Some(ancestor), None, user, sensitive).await?;
    audit(&mut tx, &caller.0, &perm, "write", &[member.id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(result))))
}

async fn staged_evidence(State(rt): State<Runtime>, caller: Caller, Path(p): Path<String>) -> Answer {
    let mut tx = rt.pool.begin().await?;
    let own = caller
        .require(&mut tx, &p, Some("read:records"), Some("write"))
        .await?
        .own_only();
    if !own.has("read:records") {
        return Err(unknown());
    }
    let user = caller.0.user_id.ok_or_else(unknown)?;
    let docs = ancestors::staged_documents(
        &mut tx,
        own.profile.id,
        user,
        own.may_read_sensitive("read:records"),
        None,
    )
    .await?;
    let ids: Vec<_> = docs.iter().map(|doc| doc.document.id.to_string()).collect();
    let mut event = event(&caller.0, &own, "read", &ids);
    event.resource_type = Some("family_ancestor_document".into());
    write_audit(&mut tx, &event).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({"items": docs}))))
}

async fn stage_ancestor_document(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(EvidenceQuery { sensitive }): Query<EvidenceQuery>,
    multipart: Multipart,
) -> Answer {
    let upload = read_evidence_upload(multipart).await?;
    let mut tx = rt.pool.begin().await?;
    let own = caller
        .require(&mut tx, &p, Some("read:records"), Some("write"))
        .await?
        .own_only();
    if !own.has("read:records") || (sensitive && !own.may_read_sensitive("read:records")) {
        return Err(unknown());
    }
    let user = caller.0.user_id.ok_or_else(unknown)?;
    if !access::lock_profile_for_share(&mut tx, own.profile.id).await? {
        return Err(unknown());
    }
    let result = store_ancestor_document(&rt, &mut tx, upload, None, Some(own.profile.id), user, sensitive).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!(result))))
}

struct EvidenceUpload {
    filename: Option<String>,
    bytes: axum::body::Bytes,
}

async fn read_evidence_upload(mut multipart: Multipart) -> Result<EvidenceUpload, ApiError> {
    let field = multipart
        .next_field()
        .await
        .map_err(|_| bad_input("Invalid upload."))?
        .filter(|field| field.name() == Some("file"))
        .ok_or_else(|| bad_input("Choose a file."))?;
    let filename = field
        .file_name()
        .map(|name| name.chars().take(255).filter(|c| !c.is_control()).collect::<String>());
    let bytes = field.bytes().await.map_err(|_| bad_input("Invalid upload."))?;
    if bytes.is_empty() {
        return Err(bad_input("Choose a file with content."));
    }
    Ok(EvidenceUpload { filename, bytes })
}

async fn store_ancestor_document(
    rt: &Runtime,
    conn: &mut PgConnection,
    EvidenceUpload { filename, bytes }: EvidenceUpload,
    ancestor: Option<Uuid>,
    staged_profile: Option<Uuid>,
    user: Uuid,
    sensitive: bool,
) -> Result<FamilyDocument, ApiError> {
    let id = Uuid::new_v4();
    // lands under this transaction's write claim, held until the row that names it commits
    let (hash, size) = ownhealth_core::arrive::store_bytes(
        &mut *conn,
        &rt.blobs,
        ownhealth_core::blobs::BlobOwner::Pending(id),
        bytes.to_vec(),
    )
    .await?;
    sqlx::query(
        "insert into family_ancestor_document
           (id, ancestor_id, staged_profile_id, blob_sha256, filename, mime, size_bytes, sensitivity, uploaded_by, created_at)
         values ($1, $2, $3, decode($4, 'hex'), $5, 'application/octet-stream', $6, $7, $8, clock_timestamp())",
    )
    .bind(id)
    .bind(ancestor)
    .bind(staged_profile)
    .bind(hash)
    .bind(&filename)
    .bind(i64::try_from(size).map_err(|_| bad_input("The file is too large."))?)
    .bind(sensitive)
    .bind(user)
    .execute(conn)
    .await?;
    Ok(FamilyDocument {
        id,
        filename,
        collected_at: None,
    })
}

async fn ancestor_file(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id, raw_doc)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    let mut tx = rt.pool.begin().await?;
    let perm = caller
        .require(&mut tx, &p, Some("read:records"), None)
        .await?
        .own_only();
    if !perm.has("read:records") {
        return Err(unknown());
    }
    let member = Uuid::parse_str(&id).map_err(|_| unknown())?;
    let id = Uuid::parse_str(&raw_doc).map_err(|_| unknown())?;
    let doc = ancestors::document(
        &mut tx,
        member,
        perm.profile.id,
        id,
        perm.may_read_sensitive("read:records"),
    )
    .await?
    .ok_or_else(unknown)?;
    let (file, size) = rt
        .blobs
        .open_async(ownhealth_core::blobs::BlobOwner::Pending(doc.id), &doc.sha)
        .await
        .map_err(ownhealth_core::Error::from)?;
    let mut event = event(&caller.0, &perm, "read", &[doc.id.to_string()]);
    event.resource_type = Some("family_ancestor_document".into());
    write_audit(&mut tx, &event).await?;
    tx.commit().await?;
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file));
    Ok((
        super::documents::file_headers(&doc.mime),
        [
            (header::CONTENT_DISPOSITION, "attachment".to_string()),
            (header::CONTENT_LENGTH, size.to_string()),
        ],
        body,
    )
        .into_response())
}

async fn retract(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    Query(q): Query<Vec<(String, String)>>,
) -> Answer {
    let reason = q
        .iter()
        .rev()
        .find(|(k, _)| k == "reason")
        .map(|(_, v)| v.trim().to_string())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "removed".into());
    if reason.chars().count() > 500 {
        return Err(bad_input("reason: at most 500 characters"));
    }
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, Some("write")).await?;
    // a retraction of a shared relative advances the household's history head, which comes before
    // the profile (#305 review round 6)
    family::shared::lock_history_of_profile(&mut tx, perm.profile.id).await?;
    lock_profile(&mut tx, perm.profile.id).await?;
    check_edge_graph_visibility(&perm)?;
    let old = editable(&mut tx, &caller.0, &perm, &id, true).await?;
    family::retract(&mut tx, old.id, &reason).await?;
    audit(&mut tx, &caller.0, &perm, "retract", &[old.id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({"id": old.id, "status": "retracted"}))))
}

fn edge_in(profile_id: Uuid, body: &Map<String, Value>) -> Result<EdgeIn, ApiError> {
    let from_str = body
        .get("from_id")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_input("from_id: required UUID of a visible relative."))?;
    let from_member_id = Uuid::parse_str(from_str).map_err(|_| bad_input("from_id: invalid UUID."))?;
    let to_member_id = match body.get("to_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(Uuid::parse_str(s).map_err(|_| bad_input("to_id: invalid UUID."))?),
        Some(_) => return Err(bad_input("to_id: must be a UUID or null.")),
    };
    let relationship = match body.get("relationship") {
        None | Some(Value::Null) => family::EDGE_PARENT_OF.to_string(),
        Some(Value::String(r)) => r.clone(),
        Some(_) => return Err(bad_input("relationship: must be a string.")),
    };
    Ok(EdgeIn {
        profile_id,
        from_member_id,
        to_member_id,
        relationship,
    })
}

/// Serialize graph mutations and visibility checks against concurrent member or edge writes
/// on the same profile, matching the profile lock order used in `ownhealth_core::family`.
/// Lock the household's family history head, then the profile: every family write takes the head
/// before any other write lock (docs/design/shared-ancestor-sources.md, section 5.3).
async fn lock_profile(conn: &mut PgConnection, profile_id: Uuid) -> Result<(), ApiError> {
    family::shared::lock_history_of_profile(&mut *conn, profile_id).await?;
    access::lock_profile_for_update(&mut *conn, profile_id).await?;
    Ok(())
}

/// Callers without `read:sensitive` cannot add or update parent links, regardless of whether any
/// sensitive relatives currently exist. Answering the same way in both cases prevents both an
/// existence oracle on sensitive relatives and cycle-validation probing over hidden branches.
fn check_edge_graph_visibility(perm: &Permission) -> Result<(), ApiError> {
    if perm.own_only().may_read_sensitive("read:records") {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        "forbidden",
        "Editing parent links requires read:sensitive.",
    ))
}

async fn edge_endpoint_visible(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<bool, ApiError> {
    Ok(gate::changeable(&mut *conn, perm, id).await?.is_some())
}

async fn check_edge_endpoint(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<(), ApiError> {
    if !edge_endpoint_visible(&mut *conn, perm, id).await? {
        return Err(unknown());
    }
    Ok(())
}

async fn editable_edge(conn: &mut PgConnection, perm: &Permission, id: &str) -> Result<FamilyEdge, ApiError> {
    let id = Uuid::parse_str(id).map_err(|_| unknown())?;
    let e = family::get_edge(&mut *conn, id)
        .await?
        .filter(|e| e.profile_id == perm.profile.id && e.status == "current")
        .ok_or_else(unknown)?;
    if !edge_endpoint_visible(&mut *conn, perm, e.from_member_id).await? {
        return Err(unknown());
    }
    if let Some(to_id) = e.to_member_id
        && !edge_endpoint_visible(&mut *conn, perm, to_id).await?
    {
        return Err(unknown());
    }
    Ok(e)
}

async fn add_edge(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let body = body_object(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, Some("write")).await?;
    lock_profile(&mut tx, perm.profile.id).await?;
    check_edge_graph_visibility(&perm)?;
    let edge = edge_in(perm.profile.id, &body)?;
    check_edge_endpoint(&mut tx, &perm, edge.from_member_id).await?;
    if let Some(to_id) = edge.to_member_id {
        check_edge_endpoint(&mut tx, &perm, to_id).await?;
    }
    let done = family::add_edge(&mut tx, &edge, &src(&caller.0, perm.profile.id), "person", None)
        .await
        .map_err(|e| match e {
            ownhealth_core::Error::Invalid(m) => bad_input(m),
            other => other.into(),
        })?;
    audit_edge(&mut tx, &caller.0, &perm, "write", &[done.id.to_string()]).await?;
    let created = family::get_edge(&mut tx, done.id).await?.ok_or_else(unknown)?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(edge_out(&created))))
}

async fn update_edge(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let body = body_object(body)?;
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, Some("write")).await?;
    lock_profile(&mut tx, perm.profile.id).await?;
    check_edge_graph_visibility(&perm)?;
    let old = editable_edge(&mut tx, &perm, &id).await?;
    let edge = edge_in(perm.profile.id, &body)?;
    check_edge_endpoint(&mut tx, &perm, edge.from_member_id).await?;
    if let Some(to_id) = edge.to_member_id {
        check_edge_endpoint(&mut tx, &perm, to_id).await?;
    }
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("edited");
    if reason.chars().count() > 500 {
        return Err(bad_input("reason: at most 500 characters"));
    }
    let done = family::supersede_edge(
        &mut tx,
        old.id,
        &edge,
        &src(&caller.0, perm.profile.id),
        "person",
        reason,
    )
    .await
    .map_err(|e| match e {
        ownhealth_core::Error::Invalid(m) => bad_input(m),
        other => other.into(),
    })?;
    audit_edge(&mut tx, &caller.0, &perm, "write", &[done.id.to_string()]).await?;
    let created = family::get_edge(&mut tx, done.id).await?.ok_or_else(unknown)?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(edge_out(&created))))
}

async fn retract_edge(
    State(rt): State<Runtime>,
    caller: Caller,
    Path((p, id)): Path<(String, String)>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Answer {
    let reason = q
        .get("reason")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("removed");
    if reason.chars().count() > 500 {
        return Err(bad_input("reason: at most 500 characters"));
    }
    let mut tx = rt.pool.begin().await?;
    let perm = caller.require(&mut tx, &p, None, Some("write")).await?;
    lock_profile(&mut tx, perm.profile.id).await?;
    check_edge_graph_visibility(&perm)?;
    let old = editable_edge(&mut tx, &perm, &id).await?;
    family::retract_edge(&mut tx, old.id, reason)
        .await
        .map_err(|e| match e {
            ownhealth_core::Error::Invalid(m) => bad_input(m),
            other => other.into(),
        })?;
    audit_edge(&mut tx, &caller.0, &perm, "write", &[old.id.to_string()]).await?;
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({"id": old.id, "status": "retracted"}))))
}

/// The drawing: the proband and this profile's relatives, each placed by its relationship row.
async fn pedigree(State(rt): State<Runtime>, caller: Caller, Path(p): Path<String>) -> Answer {
    let mut tx = rt.pool.begin().await?;
    // one snapshot for the nodes and the patterns, so a pattern never names a relative the drawing lacks
    sqlx::query("set transaction isolation level repeatable read")
        .execute(&mut *tx)
        .await?;
    // the start of the read (now() is the transaction's start): the time the audit row carries
    let read_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *tx).await?;
    let perm = caller.require(&mut tx, &p, Some("read:records"), None).await?;
    let rows = shown(&mut tx, &caller.0, &perm).await?;
    let all_edges = family::list_edges(&mut tx, perm.profile.id).await?;
    let edges = visible_edges(&rows, &all_edges);
    let ids: Vec<String> = rows.iter().map(|r| r.member.id.to_string()).collect();
    let today = ownhealth_core::access::today_utc();
    // the guideline patterns of these same relatives (ownhealth.family/v1), for the patterns card
    let patterns = ownhealth_rules::family::build_rendered(&mut tx, &caller.0, &perm, today).await?;
    tx.commit().await?;
    // the audit chain links a row at commit, which a repeatable read snapshot cannot do, so the row
    // goes in its own transaction, stamped with the start of the read
    let mut tx = rt.pool.begin().await?;
    write_audit_at(&mut tx, &event(&caller.0, &perm, "read", &ids), Some(read_at)).await?;
    tx.commit().await?;
    let cat = family::catalog()?;
    let placed = placements_for(&rows, &edges, cat);
    let nodes: Vec<Value> = rows
        .iter()
        .filter_map(|r| {
            let rel = cat.relationship(&r.member.relationship)?;
            let pl = placed.get(&r.member.id);
            let masked = r.masked();
            let m = &r.member;
            let age = (!masked && !m.deceased)
                .then(|| m.born_year.map(|y| today.year() - y))
                .flatten();
            let conditions: Vec<Value> = if masked {
                Vec::new()
            } else {
                m.conditions
                    .0
                    .iter()
                    .map(|c| {
                        let k = cat.condition(&c.kind);
                        let mut row = json!({
                            "kind": c.kind,
                            "text": c.text,
                            "group": k.map(|k| k.group.as_str()),
                            "onset_age": c.onset_age, "onset_approx": c.onset_approx,
                        });
                        if let Some(value) = c.contributed_to_death {
                            row["contributed_to_death"] = json!(value);
                        }
                        let row = with_texts(row, "", k.map(|k| k.names()).as_ref().map(|n| &n[..]));
                        with_texts(row, "short_", k.map(|k| k.shorts()).as_ref().map(|n| &n[..]))
                    })
                    .collect()
            };
            Some(json!({
                "id": m.id,
                "relationship": rel.code,
                "label": with_texts(json!({}), "", Some(&rel.names())),
                "generation": pl.map_or(rel.generation, |x| x.generation),
                "side": pl.map_or(rel.side.as_str(), |x| x.side.as_str()),
                "degree": pl.map_or(rel.degree, |x| x.degree),
                "slot": pl.map_or(rel.slot, |x| x.slot),
                "union": pl.map_or(rel.union.as_deref(), |x| x.union.as_deref()),
                "child_of": pl.map_or(rel.child_of.as_deref(), |x| x.child_of.as_deref()),
                "sex_at_birth": m.sex_at_birth,
                "name": r.name(),
                "age": age,
                "deceased": m.deceased,
                "death_age": if masked { None } else { m.death_age },
                "conditions": conditions,
                "linked": m.linked_profile_id.is_some(),
                "masked": masked,
                "src": m.citation(),
            }))
        })
        .collect();
    let prof = &perm.profile;
    Ok((
        StatusCode::OK,
        Json(json!({
            "profile": {
                "slug": prof.slug,
                "name": prof.display_name,
                "sex_at_birth": prof.sex_at_birth,
                "age": prof.age_on(today),
                "deceased": prof.deceased,
                "slot": 25,
                "union": "self",
                "child_of": "parents",
            },
            "as_of": today.to_string(),
            "rules": cat.version,
            "nodes": nodes,
            "edges": edges.iter().map(|e| json!({
                "id": e.id,
                "from_id": e.from_member_id,
                "to_id": e.to_member_id,
                "relationship": e.relationship,
            })).collect::<Vec<_>>(),
            "patterns": patterns,
        })),
    ))
}

// ------------------------------------------------------------------ GEDCOM ----

/// A family tree file in memory: its bytes (at most `gedcom::MAX_BYTES`) and the `self` field. The file
/// is never written anywhere, and its name is never read.
async fn gedcom_form(form: Result<Multipart, MultipartRejection>) -> Result<(Vec<u8>, Option<String>), ApiError> {
    let too_large = || {
        ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "A family tree file is at most 10 MiB.",
        )
    };
    // a body past the route's limit fails while it is read: that is the size answer, not a parse error
    let bad_body = |e: axum::extract::multipart::MultipartError| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            too_large()
        } else {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "There was an error parsing the body",
            )
        }
    };
    let mut file: Option<Vec<u8>> = None;
    let mut me: Option<String> = None;
    if let Ok(mut form) = form {
        while let Some(mut field) = form.next_field().await.map_err(bad_body)? {
            match field.name() {
                Some("file") if file.is_none() => {
                    let mut buf = Vec::new();
                    while let Some(chunk) = field.chunk().await.map_err(bad_body)? {
                        if buf.len() + chunk.len() > gedcom::MAX_BYTES {
                            return Err(too_large());
                        }
                        buf.extend_from_slice(&chunk);
                    }
                    file = Some(buf);
                }
                Some("self") if me.is_none() => {
                    let mut buf = Vec::new();
                    while let Some(chunk) = field.chunk().await.map_err(bad_body)? {
                        if buf.len() + chunk.len() > 16 {
                            return Err(bad_input("self: the position of a person in the file."));
                        }
                        buf.extend_from_slice(&chunk);
                    }
                    me = Some(String::from_utf8_lossy(&buf).trim().to_string());
                }
                _ => {}
            }
        }
    }
    let file = file.ok_or_else(|| bad_input("file: a GEDCOM family tree file is required."))?;
    Ok((file, me))
}

/// Parse off the async runtime: a 10 MiB file is a few hundred milliseconds of work.
async fn gedcom_tree(bytes: Vec<u8>) -> Result<gedcom::Tree, ApiError> {
    let parsed = tokio::task::spawn_blocking(move || gedcom::parse(&bytes))
        .await
        .map_err(|e| ownhealth_core::Error::Other(e.into()))?;
    parsed.map_err(|r| {
        let status = if r.code == "too_large" {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::UNPROCESSABLE_ENTITY
        };
        let code = if r.code == "too_large" {
            "too_large"
        } else {
            "bad_gedcom"
        };
        ApiError::new(status, code, r.message())
            .with("reason", json!(r.code))
            .with("line", json!(r.line))
    })
}

/// Sending a tree takes the `import` action and `read:records` (the proposals it makes are family
/// history). Checked before the file is read.
async fn gedcom_access(rt: &Runtime, caller: &Caller, p: &str) -> Result<(), ApiError> {
    let mut tx = rt.pool.begin().await?;
    caller.require(&mut tx, p, Some("read:records"), Some("import")).await?;
    tx.rollback().await?;
    Ok(())
}

/// `POST /profiles/{p}/family/gedcom/preview`, multipart `file`: the people of the tree by position,
/// with sex, birth year, death and links, so the person can pick themselves. Nothing is stored.
async fn gedcom_preview(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    form: Result<Multipart, MultipartRejection>,
) -> Answer {
    gedcom_access(&rt, &caller, &p).await?;
    let (bytes, _) = gedcom_form(form).await?;
    let tree = gedcom_tree(bytes).await?;
    // the answer is in proportion to the file, but still the size of the tree: built off the runtime too
    let out = tokio::task::spawn_blocking(move || json!({"version": tree.version, "people": tree.people_out()}))
        .await
        .map_err(|e| ownhealth_core::Error::Other(e.into()))?;
    Ok((StatusCode::OK, Json(out)))
}

/// `POST /profiles/{p}/family/gedcom`, multipart `file` and `self` (the person's position in the
/// file): each relative the catalog has a code for becomes a `family_proposal` review item.
async fn gedcom_import(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    form: Result<Multipart, MultipartRejection>,
) -> Answer {
    gedcom_access(&rt, &caller, &p).await?;
    let (bytes, me) = gedcom_form(form).await?;
    let me = me
        .as_deref()
        .and_then(|m| m.parse::<usize>().ok())
        .ok_or_else(|| bad_input("self: the position of a person in the file."))?;
    let tree = gedcom_tree(bytes).await?;
    if me >= tree.people.len() {
        return Err(bad_input("self: no person at that position in the file."));
    }
    let mut tx = rt.pool.begin().await?;
    let perm = caller
        .require(&mut tx, &p, Some("read:records"), Some("import"))
        .await?;
    // a relative counts as already there only as the family list shows it to the caller: a sensitive row
    // it leaves out, or a linked row whose birth year it masks, would otherwise answer for a hidden value
    let recorded: Vec<_> = shown(&mut tx, &caller.0, &perm)
        .await?
        .into_iter()
        .filter(|s| !s.masked())
        .map(|s| s.member)
        .collect();
    let out = gedcom::propose(
        &mut tx,
        perm.profile.household_id,
        perm.profile.id,
        &tree,
        me,
        &recorded,
    )
    .await?;
    let mut ev = event(&caller.0, &perm, "import", &[]);
    ev.tool = Some("gedcom".into());
    ev.resource_type = Some("review_item".into());
    ev.resource_ids = Some(out.proposed.iter().map(Uuid::to_string).collect());
    ev.rows_out = Some(i32::try_from(out.proposed.len()).unwrap_or(i32::MAX));
    write_audit(&mut tx, &ev).await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "proposed": out.proposed,
            "already": out.already,
            "left_out": out.left_out,
            "outside": out.outside,
        })),
    ))
}

// ------------------------------------------------------------- consent ----

/// The source profile, for its manager only (owner, or guardian of an unclaimed profile).
async fn share_manager(conn: &mut PgConnection, caller: &Caller, p: &str) -> Result<Permission, ApiError> {
    let perm = caller.require(&mut *conn, p, None, None).await?;
    Ok(ownhealth_auth::household::require_manage(perm)?)
}

/// The source's manager for a write. The source's profile row is locked first and the permission read
/// again after it, so a claim of that profile (which updates the row) finishes before the check, and
/// two writes of one source's shares run one after the other.
async fn share_writer(conn: &mut PgConnection, caller: &Caller, p: &str) -> Result<Permission, ApiError> {
    let perm = share_manager(&mut *conn, caller, p).await?;
    // no key update: it still waits for a claim and for another write of this source, and it lets a
    // share that references this profile check its foreign key meanwhile (no A-to-B, B-to-A deadlock)
    access::lock_profile_for_update(&mut *conn, perm.profile.id).await?;
    share_manager(conn, caller, p).await
}

/// Like [`share_writer`], and also locks the target profile row `FOR SHARE` in ascending id order
/// so a `cascade` share and `put_identity` (`FOR UPDATE`) serialize around the target's minor gate,
/// and two opposite `cascade` shares (`A -> B`, `B -> A`) never deadlock.
async fn share_writer_with_target(
    conn: &mut PgConnection,
    caller: &Caller,
    p: &str,
    target_ref: &str,
) -> Result<(Permission, ownhealth_core::access::Profile), ApiError> {
    let source = share_manager(&mut *conn, caller, p).await?;
    let target = share_target(&mut *conn, &source, target_ref).await?;
    let (src_id, tgt_id) = (source.profile.id, target.id);
    if src_id < tgt_id {
        access::lock_profile_for_update(&mut *conn, src_id).await?;
        access::lock_profile_for_share(&mut *conn, tgt_id).await?;
    } else {
        access::lock_profile_for_share(&mut *conn, tgt_id).await?;
        access::lock_profile_for_update(&mut *conn, src_id).await?;
    }
    // Re-read both rows after locking so any concurrent claim or birth-date edit is visible.
    let perm = share_manager(&mut *conn, caller, p).await?;
    let target = share_target(conn, &perm, target_ref).await?;
    Ok((perm, target))
}

async fn is_minor(conn: &mut PgConnection, profile: &ownhealth_core::access::Profile) -> Result<bool, ApiError> {
    let aom = ownhealth_core::access::majority(&mut *conn, profile.household_id).await?;
    Ok(profile.is_minor(ownhealth_core::access::today(), aom))
}

/// Another profile of the source's household, by slug or id; it need not be readable by the caller.
async fn share_target(
    conn: &mut PgConnection,
    source: &Permission,
    target: &str,
) -> Result<ownhealth_core::access::Profile, ApiError> {
    let refused = || bad_input("target: not another profile of this household.");
    let target = target.trim();
    let found = match Uuid::parse_str(target) {
        Ok(id) => ownhealth_core::access::get_profile(&mut *conn, id).await?,
        Err(_) => ownhealth_core::access::get_profile_by_slug(&mut *conn, source.profile.household_id, target).await?,
    };
    found
        .filter(|t| t.household_id == source.profile.household_id && t.id != source.profile.id)
        .ok_or_else(refused)
}

async fn share_audit(
    conn: &mut PgConnection,
    principal: &Principal,
    source: &Permission,
    target: Uuid,
    categories: &[String],
) -> Result<(), ApiError> {
    let via = if principal.kind == ownhealth_core::access::PrincipalKind::Token {
        "api"
    } else {
        "ui"
    };
    let mut ev = AuditEvent::new(principal.actor_kind(), via, "consent_change");
    ev.actor_id = principal.user_id;
    ev.token_id = principal.token_id;
    ev.tool = Some("family_share".into());
    ev.profile_id = Some(source.profile.id);
    ev.resource_type = Some("profile".into());
    ev.resource_ids = Some(vec![target.to_string()]);
    ev.args_summary = Some(format!("categories={}", categories.join(",")));
    write_audit(conn, &ev).await?;
    Ok(())
}

/// How the caller may see another profile of the household in the consent list: `None` when it has no
/// access there (the profile is masked), otherwise whether it reads that profile's relative rows
/// (`read:records`) and their tagged rows (`read:sensitive`).
async fn share_view(
    conn: &mut PgConnection,
    principal: &Principal,
    profile_id: Uuid,
) -> Result<Option<(bool, bool)>, ApiError> {
    Ok(match effective_permission(conn, principal, profile_id).await {
        Ok(perm) => {
            perm.record_read(&["read:records"]);
            Some((perm.has("read:records"), perm.may_read_sensitive("read:records")))
        }
        Err(ownhealth_core::Error::AccessDenied { .. }) => None,
        Err(e) => return Err(e.into()),
    })
}

/// The address of a target in answers: its slug when the caller has access there, otherwise its id,
/// so an answer never names a profile the consent list masks.
async fn target_label(
    conn: &mut PgConnection,
    principal: &Principal,
    target: &ownhealth_core::access::Profile,
) -> Result<String, ApiError> {
    Ok(match effective_permission(conn, principal, target.id).await {
        Ok(perm) if perm.has_ordinary_grant => target.slug.clone(),
        Ok(_) | Err(ownhealth_core::Error::AccessDenied { .. }) => target.id.to_string(),
        Err(e) => return Err(e.into()),
    })
}

/// Every other profile of the household with what this one shares with it. A profile the caller has
/// no access to comes back masked: its id, no name, no minor flag and no degree.
async fn list_shares(State(rt): State<Runtime>, caller: Caller, Path(p): Path<String>) -> Answer {
    let mut tx = rt.pool.begin().await?;
    let perm = share_manager(&mut tx, &caller, &p).await?;
    let source_minor = is_minor(&mut tx, &perm.profile).await?;
    type Row = (Uuid, Option<Vec<String>>, Option<chrono::DateTime<chrono::Utc>>);
    let rows: Vec<Row> = sqlx::query_as(
        "select t.id, s.categories, s.granted_at from profile t \
         left join family_share s on s.source_profile_id = $1 and s.target_profile_id = t.id \
         where t.household_id = $2 and t.id <> $1 order by t.slug",
    )
    .bind(perm.profile.id)
    .bind(perm.profile.household_id)
    .fetch_all(&mut *tx)
    .await?;
    let cat = family::catalog()?;
    let mut items = Vec::with_capacity(rows.len());
    for (id, categories, granted_at) in rows {
        let Some(t) = ownhealth_core::access::get_profile(&mut tx, id).await? else {
            continue;
        };
        let categories = categories.unwrap_or_default();
        let Some((read_records, read_sensitive)) = share_view(&mut tx, &caller.0, t.id).await? else {
            items.push(json!({
                "profile": t.id,
                "display_name": null,
                "masked": true,
                "minor": null,
                "history": false,
                "degree": null,
                "categories": categories,
                "granted_at": granted_at,
            }));
            continue;
        };
        // the relationship of its current relative row linked to this one, read as GET /family would:
        // only with read:records there, and a tagged row only with read:sensitive
        let rel: Option<String> = if !read_records {
            None
        } else {
            sqlx::query_scalar(
                "select m.relationship from family_member m join family_member_link l on l.family_member_id = m.id \
             join family_member_access access on access.id = m.id \
             where m.profile_id = $1 and m.status = 'current' and l.linked_profile_id = $2 \
             and ($3 or not access.sensitive) limit 1",
            )
            .bind(t.id)
            .bind(perm.profile.id)
            .bind(read_sensitive)
            .fetch_optional(&mut *tx)
            .await?
        };
        let degree = rel
            .as_deref()
            .and_then(|r| cat.relationship(r))
            .map(|r| r.degree)
            .filter(|d| *d > 0);
        items.push(json!({
            "profile": t.slug,
            "display_name": t.display_name,
            "masked": false,
            "minor": is_minor(&mut tx, &t).await?,
            "history": read_records,
            "degree": degree,
            "categories": categories,
            "granted_at": granted_at,
        }));
    }
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({
            "profile": perm.profile.slug,
            "minor": source_minor,
            "categories": ownhealth_rules::family::SHARE_CATEGORIES,
            "items": items,
        })),
    ))
}

/// Body `{target, categories}`: the whole set this profile shares with the target. An empty set
/// revokes. Adding a category needs step-up; taking one away does not.
async fn put_share(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Answer {
    let body = body_object(body)?;
    let wanted: Vec<String> = match body.get("categories") {
        Some(Value::Array(a)) => a
            .iter()
            .map(|c| c.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| bad_input("categories: a list of labs and cascade."))?,
        _ => return Err(bad_input("categories: a list of labs and cascade.")),
    };
    if let Some(c) = wanted
        .iter()
        .find(|c| !ownhealth_rules::family::SHARE_CATEGORIES.contains(&c.as_str()))
    {
        return Err(bad_input(format!("categories: unknown category {c}.")));
    }
    // canonical order, no repeats
    let categories: Vec<String> = ownhealth_rules::family::SHARE_CATEGORIES
        .iter()
        .filter(|c| wanted.iter().any(|w| w == *c))
        .map(|c| (*c).to_string())
        .collect();
    let target = body
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_input("target: the slug or id of another profile of this household."))?;
    let mut tx = rt.pool.begin().await?;
    let (perm, target) = if categories.iter().any(|c| c == "cascade") {
        share_writer_with_target(&mut tx, &caller, &p, target).await?
    } else {
        let perm = share_writer(&mut tx, &caller, &p).await?;
        let target = share_target(&mut tx, &perm, target).await?;
        (perm, target)
    };
    if !categories.is_empty() && is_minor(&mut tx, &perm.profile).await? {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "minor",
            "A minor's results never feed hints in another profile.",
        ));
    }
    if categories.iter().any(|c| c == "cascade") && is_minor(&mut tx, &target).await? {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "minor_target",
            "A genetic finding never feeds a hint in a minor's profile.",
        ));
    }
    let had: Vec<String> = sqlx::query_scalar(
        "select categories from family_share where source_profile_id = $1 and target_profile_id = $2",
    )
    .bind(perm.profile.id)
    .bind(target.id)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or_default();
    if categories.iter().any(|c| !had.contains(c)) {
        ownhealth_auth::sessions::require_step_up(&mut tx, &caller.0, ownhealth_auth::sessions::STEP_UP_SECONDS)
            .await?;
    }
    if categories.is_empty() {
        sqlx::query("delete from family_share where source_profile_id = $1 and target_profile_id = $2")
            .bind(perm.profile.id)
            .bind(target.id)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query(
            "insert into family_share (source_profile_id, target_profile_id, categories, granted_by) \
             values ($1, $2, $3, $4) on conflict (source_profile_id, target_profile_id) do update \
             set categories = excluded.categories, granted_by = excluded.granted_by, granted_at = now()",
        )
        .bind(perm.profile.id)
        .bind(target.id)
        .bind(&categories)
        .bind(caller.0.user_id)
        .execute(&mut *tx)
        .await?;
    }
    if categories != had {
        share_audit(&mut tx, &caller.0, &perm, target.id, &categories).await?;
    }
    let label = target_label(&mut tx, &caller.0, &target).await?;
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({"profile": perm.profile.slug, "target": label, "categories": categories})),
    ))
}

/// `?target=`: revoke everything this profile shares with the target, with no step-up.
async fn delete_share(
    State(rt): State<Runtime>,
    caller: Caller,
    Path(p): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
) -> Answer {
    let target = q
        .iter()
        .rev()
        .find(|(k, _)| k == "target")
        .map(|(_, v)| v.clone())
        .ok_or_else(|| bad_input("target: the slug or id of another profile of this household."))?;
    let mut tx = rt.pool.begin().await?;
    let perm = share_writer(&mut tx, &caller, &p).await?;
    let target = share_target(&mut tx, &perm, &target).await?;
    let n = sqlx::query("delete from family_share where source_profile_id = $1 and target_profile_id = $2")
        .bind(perm.profile.id)
        .bind(target.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n > 0 {
        share_audit(&mut tx, &caller.0, &perm, target.id, &[]).await?;
    }
    let label = target_label(&mut tx, &caller.0, &target).await?;
    tx.commit().await?;
    Ok((
        StatusCode::OK,
        Json(json!({"profile": perm.profile.slug, "target": label, "categories": []})),
    ))
}
