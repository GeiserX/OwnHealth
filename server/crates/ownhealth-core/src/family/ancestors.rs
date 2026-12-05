//! Household-owned deceased relatives. A descendant's family member row is a pedigree link.
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use super::{Member, MemberIn, RevisionCitation, add_version};
use crate::access::Permission;
use crate::error::{Error, Result};
use crate::jobs::{EnqueueOptions, enqueue};
use crate::observations::Committed;
use crate::provenance::{SrcIn, SrcRef, ensure_src};

pub const FHIR_TAG: &str = "urn:ownhealth:shared-ancestor";
pub const MOVE_EDITOR_REQUIRED_MESSAGE: &str =
    "Only an editor of this relative can change its shared facts. You can accept it without changes.";
/// The shared record moved on after the caller read it (`Error::Lifecycle`).
pub const SHARED_RELATIVE_CHANGED: &str = "the shared relative has changed";
pub const MOVE_REVIEW_CONFLICT_MESSAGE: &str =
    "The shared relative changed the same facts after this file arrived, so these edits conflict with it.";
pub const PROMOTION_OWNER_REQUIRED_MESSAGE: &str = "Only the profile owner can resolve this promotion request.";

pub fn tagged(resource: &Value) -> bool {
    resource
        .pointer("/meta/tag")
        .and_then(Value::as_array)
        .is_some_and(|tags| tags.iter().any(|tag| tag["system"] == FHIR_TAG))
}

async fn lock_profile(conn: &mut PgConnection, profile: Uuid) -> Result<Uuid> {
    sqlx::query_scalar("select household_id from profile where id = $1 for no key update")
        .bind(profile)
        .fetch_optional(conn)
        .await?
        .ok_or_else(unknown)
}

pub fn unknown() -> Error {
    Error::NotFound("No such shared relative.".into())
}

/// Clinical fields only. A shared ancestor never incorporates the enclosing profile or the
/// received FHIR patient reference. Each descendant gets FHIR with their own relationship.
fn facts(member: &MemberIn) -> Result<Value> {
    let mut value = serde_json::to_value(member)?;
    if let Some(map) = value.as_object_mut() {
        for field in ["profile_id", "relationship", "fhir", "deceased"] {
            map.shift_remove(field);
        }
    }
    Ok(value)
}

pub async fn hydrate(conn: &mut PgConnection, member: &mut Member, cutoff: Option<DateTime<Utc>>) -> Result<bool> {
    let Some(ancestor) = member.ancestor_id else {
        return Ok(true);
    };
    let row: Option<(Uuid, Value, Option<String>, bool)> = sqlx::query_as(
        "select r.id, r.facts, s.id, r.previous_id is not null from family_ancestor a
         join profile p on p.id = $2 and a.household_id = p.household_id
         join family_ancestor_revision r on r.ancestor_id = a.id
         left join src s on s.id = r.src_id and s.profile_id = p.id
         where a.id = $1 and (($3::timestamptz is null and r.id = a.revision_id) or r.recorded_at <= $3)
         order by r.recorded_at desc, (r.id = a.revision_id) desc, r.id desc limit 1",
    )
    .bind(ancestor)
    .bind(member.profile_id)
    .bind(cutoff)
    .fetch_optional(conn)
    .await?;
    let Some((revision, value, source, is_correction)) = row else {
        return Ok(false);
    };
    apply_revision(member, revision, value, source, is_correction)?;
    Ok(true)
}

pub(super) fn apply_revision(
    member: &mut Member,
    revision: Uuid,
    mut value: Value,
    source: Option<String>,
    is_correction: bool,
) -> Result<()> {
    value["profile_id"] = serde_json::json!(member.profile_id);
    value["relationship"] = serde_json::json!(member.relationship);
    value["deceased"] = serde_json::json!(true);
    let stored: MemberIn = serde_json::from_value(value)?;
    member.ancestor_revision = Some(revision);
    member.revision_citation = match source {
        Some(source) => RevisionCitation::Available(source),
        None if is_correction => RevisionCitation::Restricted,
        None => RevisionCitation::LinkSource,
    };
    member.display_name = stored.display_name;
    member.sex_at_birth = stored.sex_at_birth;
    member.born_year = stored.born_year;
    member.death_age = stored.death_age;
    member.born_date = stored.born_date;
    member.born_precision = stored.born_precision;
    member.born_place = stored.born_place;
    member.death_date = stored.death_date;
    member.death_precision = stored.death_precision;
    member.death_place = stored.death_place;
    member.notes = stored.notes;
    member.conditions = Json(stored.conditions);
    member.sensitivity = stored.sensitivity;
    Ok(())
}

/// Whether user `h.user_id` holds shared relative `h.ancestor_id`, as its creator (`h.creator`) or
/// as a listed editor. A user holds the relative through a profile that has a current link to it,
/// or through the exact link a pending move of a file withdrew (`taken_member_id`). A move that
/// withdrew no link, such as a second move of a file whose first move reused an independent link,
/// keeps nobody's hold. The creator holds it
/// through any profile they can write (owner, guardian or caregiver, never emergency access). An
/// editor holds it only through a profile they own, because an editor grant goes to the account of
/// a linked profile. `can_edit` and `prune_links` both apply this one rule.
macro_rules! holds_relative {
    () => {
        "(exists (
            select 1 from family_member hm join profile hp on hp.id = hm.profile_id
            where hm.ancestor_id = h.ancestor_id and hm.status = 'current'
              and (hp.user_id = h.user_id or (h.creator and exists (
                select 1 from profile_grant hg where hg.profile_id = hp.id and hg.user_id = h.user_id
                and hg.role in ('owner', 'guardian', 'caregiver') and not hg.break_glass
                and (hg.expires_at is null or hg.expires_at > now()))))
          ) or exists (
            select 1 from family_ancestor_document_move hmv
            join family_member taken on taken.id = hmv.taken_member_id and taken.ancestor_id = hmv.ancestor_id
            join profile hp on hp.id = taken.profile_id
            where hmv.ancestor_id = h.ancestor_id and hmv.pending
              and (hp.user_id = h.user_id or (h.creator and exists (
                select 1 from profile_grant hg where hg.profile_id = hp.id and hg.user_id = h.user_id
                and hg.role in ('owner', 'guardian', 'caregiver') and not hg.break_glass
                and (hg.expires_at is null or hg.expires_at > now()))))
          ))"
    };
}

/// The creator or a listed editor may edit while they hold the relative (`holds_relative`). Nobody
/// edits a relative whose creator's account is closed.
pub async fn can_edit(conn: &mut PgConnection, ancestor: Uuid, user: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(concat!(
        "select exists (
           select 1 from family_ancestor a join app_user creator on creator.id = a.created_by
           cross join lateral (select a.id as ancestor_id, $2::uuid as user_id, a.created_by = $2 as creator) h
           where a.id = $1 and creator.disabled_at is null
             and (h.creator or exists (
               select 1 from family_ancestor_editor e where e.ancestor_id = a.id and e.user_id = $2
             ))
             and ",
        holds_relative!(),
        ")"
    ))
    .bind(ancestor)
    .bind(user)
    .fetch_one(conn)
    .await?)
}

/// The issuer key a received resource is stored with.
#[derive(Clone, Copy, Debug)]
pub enum ReceivedIssuer<'a> {
    /// The key its file holds now. An import sets the file's key to each card's before it imports
    /// that card, so an import stores its own card's key.
    File,
    /// The key of the card that sent the resource, recorded when its review item was queued. A later
    /// card of the same file replaces the file's key before anyone approves the item.
    Card(Option<&'a str>),
}

/// `received_from` is the source that sent `member.fhir` and the descendant link it came through
/// (none yet while the import creating that link runs; [`create_record`] fills it in). A revision
/// keeps a received resource only when it received one, so each stored resource names the issuer,
/// resource and link it came from. `issuer` says which issuer key it stores.
#[allow(clippy::too_many_arguments)]
async fn write_revision(
    conn: &mut PgConnection,
    ancestor: Uuid,
    user: Option<Uuid>,
    previous: Option<Uuid>,
    member: &MemberIn,
    citation: Option<(&str, Uuid)>,
    reason: Option<&str>,
    received_from: Option<(&str, Option<Uuid>)>,
    issuer: ReceivedIssuer<'_>,
) -> Result<Uuid> {
    let received = member.fhir.as_ref().filter(|_| received_from.is_some());
    let received_from = received.and(received_from);
    let card = match issuer {
        ReceivedIssuer::File => None,
        ReceivedIssuer::Card(key) => Some(key),
    };
    let revision: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_revision
            (ancestor_id, previous_id, facts, changed_by, received_fhir, received_src_id, received_member_id,
             received_issuer, recorded_at, src_id, source_member_id, reason)
         select $1, $2, $3, $4, $5, $9, $10,
                case when $9 is null then null when $11 then $12
                     else (select d.flags->>'fhir_issuer' from src s join document d on d.id = s.document_id
                           where s.id = $9) end,
                greatest(clock_timestamp(), previous.recorded_at + interval '1 microsecond'), $6, $7, $8
         from (values ($2::uuid)) as parent(id)
         left join family_ancestor_revision previous on previous.id = parent.id
         returning id",
    )
    .bind(ancestor)
    .bind(previous)
    .bind(facts(member)?)
    .bind(user)
    .bind(received)
    .bind(citation.map(|(source, _)| source))
    .bind(citation.map(|(_, link)| link))
    .bind(reason)
    .bind(received_from.map(|(source, _)| source))
    .bind(received_from.and_then(|(_, link)| link))
    .bind(card.is_some())
    .bind(card.flatten())
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query("update family_ancestor set revision_id = $2 where id = $1")
        .bind(ancestor)
        .bind(revision)
        .execute(conn)
        .await?;
    Ok(revision)
}

pub async fn create(
    conn: &mut PgConnection,
    member: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    actor: Option<Uuid>,
    issuer: ReceivedIssuer<'_>,
) -> Result<Committed> {
    create_record(conn, member, src, accepted_by, actor, None, issuer).await
}

pub async fn ensure_promotion_preserves_documents(
    conn: &mut PgConnection,
    member: Uuid,
    permission: &Permission,
) -> Result<()> {
    // Moving a document to another profile leaves the old link behind.
    let attached: Vec<Uuid> = sqlx::query_scalar(
        "select d.id from family_member_document l
         join family_member m on m.id = l.family_member_id
         join document d on d.id = l.document_id and d.profile_id = m.profile_id
         where l.family_member_id = $1",
    )
    .bind(member)
    .fetch_all(&mut *conn)
    .await?;
    if attached.is_empty() {
        return Ok(());
    }
    let opened = crate::documents::files_open(conn, permission, &attached).await?;
    let message = if opened.len() == attached.len() {
        "Detach this relative's profile documents before making them shared."
    } else {
        PROMOTION_OWNER_REQUIRED_MESSAGE
    };
    Err(Error::Invalid(message.into()))
}

pub async fn promote(
    conn: &mut PgConnection,
    old: &Member,
    member: &MemberIn,
    src: &SrcRef,
    actor: Uuid,
    reason: &str,
    permission: &Permission,
) -> Result<Committed> {
    if old.profile_id != member.profile_id || old.ancestor_id.is_some() || old.linked_profile_id.is_some() {
        return Err(Error::Invalid(
            "only a local family entry can become a shared ancestor".into(),
        ));
    }
    create_record(
        conn,
        member,
        src,
        "person",
        Some(actor),
        Some((old.id, reason, permission)),
        ReceivedIssuer::File,
    )
    .await
}

async fn create_record(
    conn: &mut PgConnection,
    input: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    actor: Option<Uuid>,
    replaces: Option<(Uuid, &str, &Permission)>,
    issuer: ReceivedIssuer<'_>,
) -> Result<Committed> {
    let member = input.clone().normalized()?;
    if !member.deceased {
        return Err(Error::Invalid("only a deceased relative can be shared".into()));
    }
    let mut tx = sqlx::Connection::begin(conn).await?;
    let household = lock_profile(&mut tx, member.profile_id).await?;
    if let Some((old, _, permission)) = replaces {
        ensure_promotion_preserves_documents(&mut tx, old, permission).await?;
    }
    let actor = match actor {
        Some(user) => Some(user),
        None => {
            sqlx::query_scalar(
                "select coalesce(p.user_id, (
                    select g.user_id from profile_grant g where g.profile_id = p.id
                    and g.role in ('owner', 'guardian') and not g.break_glass
                    and (g.expires_at is null or g.expires_at > now())
                    order by g.granted_at, g.user_id limit 1
                 )) from profile p where p.id = $1",
            )
            .bind(member.profile_id)
            .fetch_one(&mut *tx)
            .await?
        }
    };
    let id: Uuid =
        sqlx::query_scalar("insert into family_ancestor (household_id, created_by) values ($1, $2) returning id")
            .bind(household)
            .bind(actor)
            .fetch_one(&mut *tx)
            .await?;
    // The link's source also names the resource this first revision received.
    let src = match src {
        SrcRef::New(new) if new.profile_id.is_none() => SrcRef::New(SrcIn {
            profile_id: Some(member.profile_id),
            ..new.clone()
        }),
        other => other.clone(),
    };
    let src_id = ensure_src(&mut tx, &src, Some(member.profile_id)).await?;
    let revision = write_revision(
        &mut tx,
        id,
        actor,
        None,
        &member,
        None,
        None,
        Some((&src_id, None)),
        issuer,
    )
    .await?;
    let src = SrcRef::Id(src_id);
    if let Some((old, reason, _)) = replaces {
        crate::lifecycle::lock_current(&mut tx, super::TABLE, old).await?;
        crate::lifecycle::mark_superseded(&mut tx, super::TABLE, old, Some(reason)).await?;
    }
    let link = add_version(
        &mut tx,
        &member,
        &src,
        accepted_by,
        replaces.map(|v| v.0),
        None,
        Some(id),
    )
    .await?;
    // The first resource came through the link it created.
    sqlx::query(
        "update family_ancestor_revision set received_member_id = $2 where id = $1 and received_src_id is not null",
    )
    .bind(revision)
    .bind(link.id)
    .execute(&mut *tx)
    .await?;
    if let Some((old, reason, _)) = replaces {
        super::repoint_edges_for_member(&mut tx, member.profile_id, old, link.id, reason).await?;
    }
    tx.commit().await?;
    Ok(link)
}

pub async fn correct(conn: &mut PgConnection, current: &Member, input: &MemberIn, actor: Uuid) -> Result<Uuid> {
    let source = SrcRef::New(SrcIn {
        profile_id: Some(current.profile_id),
        ..SrcIn::manual(Some(actor))
    });
    let mut member = input.clone();
    member.deceased = true;
    Ok(correct_from(
        conn,
        current,
        &member,
        actor,
        &source,
        "corrected",
        ReceivedIssuer::File,
    )
    .await?
    .0)
}

/// Record the correction and its source together, keeping the descendant's original link intact.
pub async fn correct_from(
    conn: &mut PgConnection,
    current: &Member,
    input: &MemberIn,
    actor: Uuid,
    source: &SrcRef,
    reason: &str,
    issuer: ReceivedIssuer<'_>,
) -> Result<(Uuid, String)> {
    let ancestor = current.ancestor_id.ok_or_else(unknown)?;
    if !input.deceased {
        return Err(Error::Invalid("A shared relative must be deceased.".into()));
    }
    let input = input.clone().normalized()?;
    if current.profile_id != input.profile_id || current.relationship != input.relationship {
        return Err(Error::Invalid(
            "a shared correction keeps this profile's relationship".into(),
        ));
    }
    let mut tx = sqlx::Connection::begin(conn).await?;
    let household = lock_profile(&mut tx, current.profile_id).await?;
    let previous = sqlx::query_scalar::<_, Uuid>(
        "select a.revision_id from family_ancestor a join family_member m on m.ancestor_id = a.id
         where a.id = $1 and a.household_id = $2 and m.id = $3 and m.status = 'current' for no key update of a",
    )
    .bind(ancestor)
    .bind(household)
    .bind(current.id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(unknown)?;
    if !can_edit(&mut tx, ancestor, actor).await? {
        return Err(unknown());
    }
    if current.ancestor_revision != Some(previous) {
        return Err(Error::Lifecycle(SHARED_RELATIVE_CHANGED.into()));
    }
    let source = ensure_src(&mut tx, source, Some(current.profile_id)).await?;
    let revision = write_revision(
        &mut tx,
        ancestor,
        Some(actor),
        Some(previous),
        &input,
        Some((&source, current.id)),
        Some(reason),
        Some((&source, Some(current.id))),
        issuer,
    )
    .await?;
    tx.commit().await?;
    Ok((revision, source))
}

/// Serialize changes to shared evidence and descendant links after locking any affected profiles.
pub async fn lock(conn: &mut PgConnection, ancestors: &[Uuid]) -> Result<()> {
    if !ancestors.is_empty() {
        sqlx::query("select id from family_ancestor where id = any($1) order by id for no key update")
            .bind(ancestors)
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// Lock a profile and its shared ancestors before removing its family member rows.
pub async fn lock_profile_links_for_delete(conn: &mut PgConnection, profile: Uuid) -> Result<Vec<Uuid>> {
    // DELETE needs FOR UPDATE. Take it before acquiring any dependent row locks.
    sqlx::query_scalar::<_, Uuid>("select id from profile where id = $1 for update")
        .bind(profile)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(unknown)?;
    let ancestors: Vec<Uuid> = sqlx::query_scalar(
        "select ancestor_id from family_member where profile_id = $1 and status = 'current' and ancestor_id is not null
         union
         select f.ancestor_id from family_ancestor_document_move f join document d on d.id = f.document_id
         where d.profile_id = $1 and f.pending",
    )
    .bind(profile)
    .fetch_all(&mut *conn)
    .await?;
    lock(conn, &ancestors).await?;
    Ok(ancestors)
}

/// Remove editor grants whose user no longer holds the relative (`holds_relative`). A pending move
/// keeps the grant of the user whose link it took and evidence stays until the move settles.
pub async fn prune_links(conn: &mut PgConnection, ancestors: &[Uuid], household: Uuid) -> Result<()> {
    if ancestors.is_empty() {
        return Ok(());
    }
    sqlx::query(concat!(
        "delete from family_ancestor_editor e where e.ancestor_id = any($1)
         and not exists (
             select 1 from (select e.ancestor_id, e.user_id, false as creator) h where ",
        holds_relative!(),
        ")"
    ))
    .bind(ancestors)
    .execute(&mut *conn)
    .await?;
    let revoked = sqlx::query_as(
        "update family_ancestor_document d set revoked_at = now()
         where d.ancestor_id = any($1) and d.revoked_at is null
         and not exists (select 1 from family_ancestor_document_move f where f.ancestor_id = d.ancestor_id and f.pending)
         and not exists (select 1 from family_member m where m.ancestor_id = d.ancestor_id and m.status = 'current')
         returning d.id, encode(d.blob_sha256, 'hex')",
    )
    .bind(ancestors)
    .fetch_all(&mut *conn)
    .await?;
    dispose_evidence(conn, household, revoked).await
}

/// Find each resource's ancestor from the current link or an accepted correction on this profile.
pub async fn document_move_sources(conn: &mut PgConnection, document: Uuid) -> Result<Vec<(String, Uuid)>> {
    Ok(sqlx::query_as(
        "select distinct on (s.import_ref) s.import_ref, m.ancestor_id
         from document d join src s on s.document_id = d.id and s.profile_id = d.profile_id
         join family_member m on m.profile_id = d.profile_id and m.status = 'current'
         join family_ancestor a on a.id = m.ancestor_id and a.household_id = d.household_id
         left join family_ancestor_revision r on r.ancestor_id = a.id and r.src_id = s.id
         where d.id = $1 and s.kind = 'fhir_import' and s.import_ref is not null
             and (m.src_id = s.id or r.id is not null)
         order by s.import_ref, coalesce(r.recorded_at, m.recorded_at) desc, m.id",
    )
    .bind(document)
    .fetch_all(conn)
    .await?)
}

/// The document and the affected ancestors are locked. Remember the imported resource before
/// withdrawing its link. A second move can carry an import still waiting for review. `withdrawn`
/// are the links this step withdraws; a link another active file keeps is not taken.
pub(super) async fn stage_document_move(
    conn: &mut PgConnection,
    document: Uuid,
    sources: Vec<(String, Uuid)>,
    withdrawn: &[Uuid],
) -> Result<()> {
    // A settled move may have reused an independent link. Carry it forward only if it still exists.
    sqlx::query(
        "delete from family_ancestor_document_move f using document d
         where d.id = $1 and f.document_id = d.id and not f.pending
         and not exists (select 1 from family_member m where m.profile_id = d.profile_id
                         and m.ancestor_id = f.ancestor_id and m.status = 'current')",
    )
    .bind(document)
    .execute(&mut *conn)
    .await?;
    let (references, ancestors): (Vec<_>, Vec<_>) = sources.into_iter().unzip();
    // Record the link of this document that the move withdraws now. A move still pending keeps the
    // link its first step withdrew; a settled move starts over from what this step withdraws.
    sqlx::query(
        "insert into family_ancestor_document_move (document_id, import_ref, ancestor_id, taken_member_id)
         select $1, source.import_ref, source.ancestor_id, (
             select m.id from family_member m join document d on d.id = $1
             where m.profile_id = d.profile_id and m.ancestor_id = source.ancestor_id
               and m.status = 'current' and m.id = any($4)
             order by m.id limit 1)
         from unnest($2::text[], $3::uuid[]) as source(import_ref, ancestor_id)
         on conflict (document_id, import_ref) do update set ancestor_id = excluded.ancestor_id, pending = true,
             taken_member_id = case when family_ancestor_document_move.pending
                 then coalesce(family_ancestor_document_move.taken_member_id, excluded.taken_member_id)
                 else excluded.taken_member_id end",
    )
    .bind(document)
    .bind(references)
    .bind(ancestors)
    .bind(withdrawn)
    .execute(&mut *conn)
    .await?;
    // A settled move this step does not withdraw again took no link this time.
    sqlx::query(
        "update family_ancestor_document_move set pending = true, taken_member_id = null
         where document_id = $1 and not pending",
    )
    .bind(document)
    .execute(conn)
    .await?;
    Ok(())
}

/// An import can activate several moved ancestors in one transaction.
pub async fn lock_document_moves(conn: &mut PgConnection, document: Uuid) -> Result<()> {
    sqlx::query(
        "select a.id from family_ancestor a where a.id in (
             select ancestor_id from family_ancestor_document_move where document_id = $1 and pending
         ) order by a.id for no key update",
    )
    .bind(document)
    .execute(conn)
    .await?;
    Ok(())
}

/// Look up the pending move for this exact resource on the document's current profile.
pub async fn moved_ancestor(conn: &mut PgConnection, source: &SrcIn) -> Result<Option<Uuid>> {
    if source.kind != "fhir_import" {
        return Ok(None);
    }
    let (Some(document), Some(reference), Some(profile)) = (source.document_id, &source.import_ref, source.profile_id)
    else {
        return Ok(None);
    };
    Ok(sqlx::query_scalar(
        "select a.id from family_ancestor_document_move f
         join document d on d.id = f.document_id
         join family_ancestor a on a.id = f.ancestor_id and a.household_id = d.household_id
         where f.document_id = $1 and f.import_ref = $2 and d.profile_id = $3 and d.status = 'active' and f.pending",
    )
    .bind(document)
    .bind(reference)
    .bind(profile)
    .fetch_optional(conn)
    .await?)
}

/// A settled move can keep an independent link. Its original source remains intact.
pub async fn already_reused_move(conn: &mut PgConnection, source: &SrcIn) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (
             select 1 from family_ancestor_document_move f
             join document d on d.id = f.document_id
             join family_member m on m.profile_id = d.profile_id and m.ancestor_id = f.ancestor_id
             where f.document_id = $1 and f.import_ref = $2 and not f.pending
               and d.profile_id = $3 and d.status = 'active' and m.status = 'current'
         )",
    )
    .bind(source.document_id)
    .bind(&source.import_ref)
    .bind(source.profile_id)
    .fetch_one(conn)
    .await?)
}

/// Reuse a current link, or let an authorized editor share the history with a new descendant.
/// The caller can import an independent ancestor when the move cannot link.
#[allow(clippy::too_many_arguments)]
pub async fn relink_document_move(
    conn: &mut PgConnection,
    ancestor: Uuid,
    member: &MemberIn,
    source: &SrcIn,
    accepted_by: &str,
    actor: Option<(&Permission, Uuid)>,
    received_before_edits: Option<&MemberIn>,
    issuer: ReceivedIssuer<'_>,
) -> Result<Option<Uuid>> {
    if source.profile_id != Some(member.profile_id) {
        return Err(unknown());
    }
    let Some((permission, actor)) = actor else {
        return Ok(None);
    };
    let household = permission.profile.household_id;
    if permission.profile.id != member.profile_id || !permission.has("read:records") {
        return Ok(None);
    }
    lock(&mut *conn, &[ancestor]).await?;
    if !visible_in_household(conn, ancestor, household, permission.may_read_sensitive("read:records")).await? {
        return Ok(None);
    }

    let current: Option<Uuid> = sqlx::query_scalar(
        "select id from family_member where profile_id = $1 and ancestor_id = $2 and status = 'current'",
    )
    .bind(member.profile_id)
    .bind(ancestor)
    .fetch_optional(&mut *conn)
    .await?;
    // The destination's source of this resource: the new link's, the moved receipts' and the
    // review's, so none of them depends on the profile the file left.
    let src_id = ensure_src(&mut *conn, &SrcRef::New(source.clone()), Some(member.profile_id)).await?;
    let src = SrcRef::Id(src_id.clone());
    let (link, settle_move) = if let Some(id) = current {
        (
            id,
            "update family_ancestor_document_move set pending = false, taken_member_id = null
             where document_id = $1 and import_ref = $2",
        )
    } else {
        if !can_edit(conn, ancestor, actor).await? {
            return Ok(None);
        }
        let added = add_version(conn, member, &src, accepted_by, None, None, Some(ancestor)).await?;
        // The new link itself now carries the document provenance.
        (
            added.id,
            "delete from family_ancestor_document_move where document_id = $1 and import_ref = $2",
        )
    };
    rehome_moved_receipts(conn, ancestor, source, link, &src_id).await?;
    if let Some(received) = received_before_edits {
        correct_moved_facts(conn, ancestor, link, member, received, actor, &src, issuer).await?;
    }
    sqlx::query(settle_move)
        .bind(source.document_id)
        .bind(&source.import_ref)
        .execute(&mut *conn)
        .await?;
    prune_links(conn, &[ancestor], household).await?;
    Ok(Some(link))
}

/// A settled move hands the resources this file sent for this relative to the destination link, so
/// only that link matches them from now on. The link they came through before stays withdrawn or
/// keeps only what other files sent it. Each resource now names the destination's source
/// (`destination`) instead of the source on the profile the file left, so deleting that profile
/// leaves it in place.
async fn rehome_moved_receipts(
    conn: &mut PgConnection,
    ancestor: Uuid,
    source: &SrcIn,
    link: Uuid,
    destination: &str,
) -> Result<()> {
    sqlx::query(
        "update family_ancestor_revision r set received_member_id = $4, received_src_id = $5
         from src s
         where s.id = r.received_src_id and r.ancestor_id = $1 and r.received_fhir is not null
           and s.document_id = $2 and s.import_ref = $3",
    )
    .bind(ancestor)
    .bind(source.document_id)
    .bind(&source.import_ref)
    .bind(link)
    .bind(destination)
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether the relative already received exactly `resource` from this file and resource id,
/// through any of its links, for example before the file moved to this profile.
pub async fn received_from_file(
    conn: &mut PgConnection,
    ancestor: Uuid,
    source: &SrcIn,
    resource: &Value,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (
             select 1 from family_ancestor_revision r join src s on s.id = r.received_src_id
             where r.ancestor_id = $1 and r.received_fhir = $4 and s.document_id = $2 and s.import_ref = $3
         )",
    )
    .bind(ancestor)
    .bind(source.document_id)
    .bind(&source.import_ref)
    .bind(resource)
    .fetch_one(conn)
    .await?)
}

/// Apply only changes made in review, keeping existing corrections to other shared fields.
#[allow(clippy::too_many_arguments)]
async fn correct_moved_facts(
    conn: &mut PgConnection,
    ancestor: Uuid,
    link: Uuid,
    member: &MemberIn,
    received: &MemberIn,
    actor: Uuid,
    src: &SrcRef,
    issuer: ReceivedIssuer<'_>,
) -> Result<()> {
    let before = facts(received)?;
    let after = facts(member)?;
    if before == after {
        return Ok(());
    }
    if !can_edit(conn, ancestor, actor).await? {
        return Err(Error::access_denied(
            "ancestor_editor_required",
            MOVE_EDITOR_REQUIRED_MESSAGE,
        ));
    }
    let (revision, mut latest, relationship): (Uuid, Value, String) = sqlx::query_as(
        "select r.id, r.facts, m.relationship
         from family_ancestor a join family_ancestor_revision r on r.id = a.revision_id
         join family_member m on m.ancestor_id = a.id
         where a.id = $1 and m.id = $2",
    )
    .bind(ancestor)
    .bind(link)
    .fetch_one(&mut *conn)
    .await?;
    merge_moved_facts(&before, &after, &mut latest)?;
    latest["relationship"] = Value::String(relationship);
    latest["profile_id"] = serde_json::json!(member.profile_id);
    latest["deceased"] = Value::Bool(true);
    // Each side was valid alone; facts that only clash once merged are a conflict too.
    let merged = serde_json::from_value::<MemberIn>(latest)?
        .normalized()
        .map_err(|error| match error {
            Error::Invalid(_) => move_review_conflict(),
            other => other,
        })?;
    let source = ensure_src(&mut *conn, src, Some(member.profile_id)).await?;
    write_revision(
        conn,
        ancestor,
        Some(actor),
        Some(revision),
        &merged,
        Some((&source, link)),
        Some("updated during document move review"),
        Some((&source, Some(link))),
        issuer,
    )
    .await?;
    Ok(())
}

fn move_review_conflict() -> Error {
    Error::Review(MOVE_REVIEW_CONFLICT_MESSAGE.into())
}

/// Facts that only hold together: a date and its precision (and the birth year it implies).
const FACT_UNITS: [&[&str]; 2] = [
    &["born_year", "born_date", "born_precision"],
    &["death_date", "death_precision"],
];

/// Three-way merge of a move review (`before` the file's facts, `after` the reviewer's) onto the
/// `latest` shared facts. A field, date unit or condition the reviewer left alone keeps the latest
/// value. One the reviewer changed takes the reviewer's value when the latest still holds the file's
/// value or already holds the reviewer's; otherwise both changed it and the review conflicts.
fn merge_moved_facts(before: &Value, after: &Value, latest: &mut Value) -> Result<()> {
    let field = |facts: &Value, name: &str| facts.get(name).cloned().unwrap_or(Value::Null);
    let current = latest.clone();
    let map = latest.as_object_mut().ok_or_else(unknown)?;
    // Optional fields disappear from the projection when a reviewer clears them.
    let mut put = |name: &str, value: Value| {
        if value.is_null() {
            map.shift_remove(name);
        } else {
            map.insert(name.to_owned(), value);
        }
    };
    let names: Vec<&String> = before
        .as_object()
        .into_iter()
        .chain(after.as_object())
        .flat_map(|facts| facts.keys())
        .collect();
    for name in names {
        if name == "conditions" || FACT_UNITS.iter().any(|unit| unit.contains(&name.as_str())) {
            continue;
        }
        let (was, wanted, now) = (field(before, name), field(after, name), field(&current, name));
        if was == wanted {
            continue;
        }
        if now != was && now != wanted {
            return Err(move_review_conflict());
        }
        put(name, wanted);
    }
    for unit in FACT_UNITS {
        let of = |facts: &Value| unit.iter().map(|name| field(facts, name)).collect::<Vec<_>>();
        let (was, wanted, now) = (of(before), of(after), of(&current));
        if was == wanted {
            continue;
        }
        if now != was && now != wanted {
            return Err(move_review_conflict());
        }
        for (name, value) in unit.iter().zip(wanted) {
            put(name, value);
        }
    }
    let (was, wanted) = (field(before, "conditions"), field(after, "conditions"));
    if was != wanted {
        put(
            "conditions",
            merge_conditions(&was, &wanted, &field(&current, "conditions"))?,
        );
    }
    Ok(())
}

/// Conditions match by kind and code, or by kind and text when they carry no code.
fn keyed_conditions(conditions: &Value) -> Result<Vec<(Value, Value)>> {
    let mut keyed: Vec<(Value, Value)> = Vec::new();
    for condition in conditions.as_array().into_iter().flatten() {
        let key = match condition.get("code").filter(|code| !code.is_null()) {
            Some(code) => serde_json::json!([condition["kind"], condition["code_system"], code]),
            None => serde_json::json!([condition["kind"], null, null, condition["text"]]),
        };
        if keyed.iter().any(|(seen, _)| *seen == key) {
            // Two entries for one condition cannot be told apart.
            return Err(move_review_conflict());
        }
        keyed.push((key, condition.clone()));
    }
    Ok(keyed)
}

fn merge_conditions(before: &Value, after: &Value, latest: &Value) -> Result<Value> {
    let (before, after, latest) = (
        keyed_conditions(before)?,
        keyed_conditions(after)?,
        keyed_conditions(latest)?,
    );
    let find = |list: &[(Value, Value)], key: &Value| list.iter().find(|(k, _)| k == key).map(|(_, c)| c.clone());
    let has = |list: &[(Value, Value)], key: &Value| list.iter().any(|(k, _)| k == key);
    // Renaming or recategorising a condition changes its key, within its kind or to another one
    // (`other / high blood pressure` to `hypertension`). When both sides dropped one condition and
    // each added a different one, they replaced it in two ways: keeping both would record one
    // condition twice, and keeping one would lose the other's change.
    let added = |side: &[(Value, Value)], other: &[(Value, Value)]| {
        side.iter().any(|(k, _)| !has(&before, k) && !has(other, k))
    };
    if before.iter().any(|(k, _)| !has(&after, k) && !has(&latest, k))
        && added(&after, &latest)
        && added(&latest, &after)
    {
        return Err(move_review_conflict());
    }
    let mut merged = Vec::new();
    for (key, now) in &latest {
        let (was, wanted) = (find(&before, key), find(&after, key));
        match (was, wanted) {
            (Some(was), Some(wanted)) if was == wanted => merged.push(now.clone()),
            (Some(was), wanted) if *now == was || wanted.as_ref() == Some(now) => merged.extend(wanted),
            (None, None) => merged.push(now.clone()),
            (None, Some(wanted)) if wanted == *now => merged.push(now.clone()),
            _ => return Err(move_review_conflict()),
        }
    }
    for (key, wanted) in &after {
        if find(&latest, key).is_some() {
            continue;
        }
        match find(&before, key) {
            None => merged.push(wanted.clone()),
            // The shared record removed it since the file arrived.
            Some(was) if was == *wanted => {}
            Some(_) => return Err(move_review_conflict()),
        }
    }
    Ok(Value::Array(merged))
}

/// A duplicate only settles a move when it already represents this ancestor on the destination.
pub async fn settle_duplicate_document_move(
    conn: &mut PgConnection,
    ancestor: Uuid,
    source: &SrcIn,
    duplicate: Uuid,
) -> Result<bool> {
    lock(&mut *conn, &[ancestor]).await?;
    let household: Option<Uuid> = sqlx::query_scalar(
        "update family_ancestor_document_move f set pending = false, taken_member_id = null
         from document d, family_member m
         where d.id = f.document_id and f.document_id = $1 and f.import_ref = $2
             and f.ancestor_id = $3 and f.pending
             and m.id = $4 and m.ancestor_id = f.ancestor_id and m.status = 'current'
             and m.profile_id = d.profile_id and d.profile_id = $5 and d.status = 'active'
         returning d.household_id",
    )
    .bind(source.document_id)
    .bind(&source.import_ref)
    .bind(ancestor)
    .bind(duplicate)
    .bind(source.profile_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(household) = household {
        let destination = ensure_src(&mut *conn, &SrcRef::New(source.clone()), source.profile_id).await?;
        rehome_moved_receipts(conn, ancestor, source, duplicate, &destination).await?;
        prune_links(conn, &[ancestor], household).await?;
    }
    Ok(household.is_some())
}

/// Discard the pending move and prune grants and evidence. A reopened item imports independently.
pub async fn discard_document_move(conn: &mut PgConnection, ancestor: Uuid, source: &SrcIn) -> Result<()> {
    lock(&mut *conn, &[ancestor]).await?;
    let household: Option<Uuid> = sqlx::query_scalar(
        "delete from family_ancestor_document_move f using document d
         where d.id = $1 and f.document_id = d.id and f.import_ref = $2 and f.ancestor_id = $3 and f.pending
         returning d.household_id",
    )
    .bind(source.document_id)
    .bind(&source.import_ref)
    .bind(ancestor)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(household) = household {
        prune_links(conn, &[ancestor], household).await?;
    }
    Ok(())
}

async fn dispose_evidence(conn: &mut PgConnection, household: Uuid, revoked: Vec<(Uuid, String)>) -> Result<()> {
    if !revoked.is_empty() {
        let (ids, hashes): (Vec<_>, Vec<_>) = revoked.into_iter().unzip();
        crate::keys::shred_pending(&mut *conn, &ids).await?;
        enqueue(
            conn,
            crate::blobs::UNLINK_JOB,
            &serde_json::json!({"household_id": household, "mail": ids, "blobs": hashes}),
            EnqueueOptions::default(),
        )
        .await?;
    }
    Ok(())
}

/// The actor has read/write access to the source link and can edit this ancestor. The recipient
/// may be outside the actor's profile grants. No read of the recipient's personal data is needed.
pub async fn link_descendant(
    conn: &mut PgConnection,
    current: &Member,
    target: Uuid,
    relationship: &str,
    sensitive: bool,
    actor: Uuid,
    src: &SrcRef,
) -> Result<()> {
    if super::catalog()?.relationship(relationship).is_none() {
        return Err(Error::Invalid("unknown descendant relationship".into()));
    }
    let ancestor = current.ancestor_id.ok_or_else(unknown)?;
    let mut tx = sqlx::Connection::begin(conn).await?;
    let household = lock_profile(&mut tx, target).await?;
    lock(&mut tx, &[ancestor]).await?;
    let exists: bool = sqlx::query_scalar(
        "select exists (select 1 from family_member where id = $1 and ancestor_id = $2 and status = 'current')",
    )
    .bind(current.id)
    .bind(ancestor)
    .fetch_one(&mut *tx)
    .await?;
    if !exists
        || !visible_in_household(&mut tx, ancestor, household, sensitive).await?
        || !can_edit(&mut tx, ancestor, actor).await?
    {
        return Err(unknown());
    }
    let existing: Option<String> = sqlx::query_scalar(
        "select relationship from family_member where profile_id = $1 and ancestor_id = $2 and status = 'current'",
    )
    .bind(target)
    .bind(ancestor)
    .fetch_optional(&mut *tx)
    .await?;
    match existing.as_deref() {
        Some(existing) if existing != relationship => {
            return Err(Error::Lifecycle(
                "This descendant already has a different relationship.".into(),
            ));
        }
        Some(_) => {}
        None => {
            let link = MemberIn::new(target, relationship);
            add_version(&mut tx, &link, src, "person", None, None, Some(ancestor)).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

async fn visible_in_household(
    conn: &mut PgConnection,
    ancestor: Uuid,
    household: Uuid,
    sensitive: bool,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (
             select 1 from family_ancestor a join family_ancestor_revision r on r.id = a.revision_id
             where a.id = $1 and a.household_id = $2 and ($3 or r.facts->'sensitivity' = '[]'::jsonb)
         )",
    )
    .bind(ancestor)
    .bind(household)
    .bind(sensitive)
    .fetch_one(conn)
    .await?)
}

/// Changing the editor ACL belongs to the creator. A recipient must have a linked account.
pub async fn set_editor(
    conn: &mut PgConnection,
    ancestor: Uuid,
    actor: Uuid,
    profile_id: Uuid,
    edit: bool,
) -> Result<()> {
    lock(&mut *conn, &[ancestor]).await?;
    // A creator who no longer edits the relative cannot hand out editing either.
    if !can_edit(&mut *conn, ancestor, actor).await? {
        return Err(unknown());
    }
    let user: Option<Uuid> = sqlx::query_scalar(
        "select p.user_id from family_ancestor a join profile p on p.household_id = a.household_id
         join app_user creator on creator.id = a.created_by and creator.disabled_at is null
         join family_member m on m.profile_id = p.id and m.ancestor_id = a.id and m.status = 'current'
         where a.id = $1 and a.created_by = $2 and p.id = $3 and p.user_id is not null",
    )
    .bind(ancestor)
    .bind(actor)
    .bind(profile_id)
    .fetch_optional(&mut *conn)
    .await?;
    let user = user.ok_or_else(unknown)?;
    let sql = if edit {
        "insert into family_ancestor_editor (ancestor_id, user_id) values ($1, $2) on conflict do nothing"
    } else {
        "delete from family_ancestor_editor where ancestor_id = $1 and user_id = $2"
    };
    sqlx::query(sql).bind(ancestor).bind(user).execute(conn).await?;
    Ok(())
}

/// Document bytes are owned by the ancestor's sealed store. A link never points to a personal file.
#[derive(Debug, sqlx::FromRow)]
pub struct Document {
    pub id: Uuid,
    pub mime: String,
    pub sha: String,
}

pub async fn documents(
    conn: &mut PgConnection,
    ancestor: Uuid,
    sensitive: bool,
    cutoff: Option<DateTime<Utc>>,
) -> Result<Vec<super::FamilyDocument>> {
    Ok(sqlx::query_as(
        "select id, filename, null::timestamptz as collected_at
         from family_ancestor_document where ancestor_id = $1 and revoked_at is null
         and ($2 or not sensitivity) and ($3::timestamptz is null or coalesce(attached_at, created_at) <= $3)
         order by created_at, id",
    )
    .bind(ancestor)
    .bind(sensitive)
    .bind(cutoff)
    .fetch_all(conn)
    .await?)
}

pub async fn document(
    conn: &mut PgConnection,
    member: Uuid,
    profile: Uuid,
    id: Uuid,
    sensitive: bool,
) -> Result<Option<Document>> {
    member_document(conn, member, profile, id, sensitive, false).await
}

/// The attachment is revoked, but its receipt can still be shown to a reader of this member.
pub async fn detached_evidence_for_receipt(
    conn: &mut PgConnection,
    permission: &crate::access::Permission,
    member: Uuid,
    id: Uuid,
) -> Result<bool> {
    let own = permission.own_only();
    Ok(own.has("read:records")
        && member_document(
            conn,
            member,
            own.profile.id,
            id,
            own.may_read_sensitive("read:records"),
            true,
        )
        .await?
        .is_some())
}

async fn member_document(
    conn: &mut PgConnection,
    member: Uuid,
    profile: Uuid,
    id: Uuid,
    sensitive: bool,
    revoked: bool,
) -> Result<Option<Document>> {
    Ok(sqlx::query_as(
        "select d.id, d.mime, encode(d.blob_sha256, 'hex') as sha
         from family_ancestor_document d
         join family_member m on m.ancestor_id = d.ancestor_id
         join family_ancestor a on a.id = d.ancestor_id
         join profile p on p.id = m.profile_id and p.household_id = a.household_id
         join family_ancestor_revision r on r.id = a.revision_id
         where m.id = $1 and p.id = $2 and m.status = 'current'
         and d.id = $3 and (d.revoked_at is not null) = $5
         and ($4 or (not d.sensitivity and r.facts->'sensitivity' = '[]'::jsonb))",
    )
    .bind(member)
    .bind(profile)
    .bind(id)
    .bind(sensitive)
    .bind(revoked)
    .fetch_optional(conn)
    .await?)
}

#[derive(serde::Serialize, sqlx::FromRow)]
pub struct StagedDocument {
    #[sqlx(flatten)]
    #[serde(flatten)]
    pub document: super::FamilyDocument,
    #[serde(skip_serializing)]
    pub created_at: DateTime<Utc>,
}

pub async fn staged_documents(
    conn: &mut PgConnection,
    profile: Uuid,
    actor: Uuid,
    sensitive: bool,
    cutoff: Option<DateTime<Utc>>,
) -> Result<Vec<StagedDocument>> {
    Ok(sqlx::query_as(
        "select id, filename, null::timestamptz as collected_at, created_at
         from family_ancestor_document where staged_profile_id = $1 and uploaded_by = $2
         and revoked_at is null and ($3 or not sensitivity)
         and ($4::timestamptz is null or created_at <= $4) order by created_at desc, id",
    )
    .bind(profile)
    .bind(actor)
    .bind(sensitive)
    .bind(cutoff)
    .fetch_all(conn)
    .await?)
}

/// Own profile access is required even while the file is staged. An ancestor's sensitive labels
/// always apply to every file once it has been linked.
pub async fn evidence_opens(conn: &mut PgConnection, perm: &crate::access::Permission, doc: Uuid) -> Result<bool> {
    evidence_scope(conn, perm, doc, None, None).await
}

pub async fn evidence_for_proposer(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    doc: Uuid,
    actor: Uuid,
    detach_from: Option<Uuid>,
) -> Result<bool> {
    evidence_scope(conn, perm, doc, Some(actor), detach_from).await
}

async fn evidence_scope(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    doc: Uuid,
    actor: Option<Uuid>,
    detach_from: Option<Uuid>,
) -> Result<bool> {
    let perm = perm.own_only();
    if !perm.has("read:records") {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "select exists (
           select 1 from family_ancestor_document d
           where d.id = $1 and d.revoked_at is null and ($3 or not d.sensitivity)
           and (($5::uuid is null and d.staged_profile_id = $2 and ($4::uuid is null or d.uploaded_by = $4))
                or (($4 is null or d.ancestor_id = $5) and exists (
             select 1 from family_member m
             join family_ancestor a on a.id = m.ancestor_id
             join profile p on p.id = m.profile_id and p.household_id = a.household_id
             join family_ancestor_revision r on r.id = a.revision_id
             where m.profile_id = $2 and m.status = 'current' and a.id = d.ancestor_id
                and ($3 or r.facts->'sensitivity' = '[]'::jsonb)
           )))
         )",
    )
    .bind(doc)
    .bind(perm.profile.id)
    .bind(perm.may_read_sensitive("read:records"))
    .bind(actor)
    .bind(detach_from)
    .fetch_one(conn)
    .await?)
}

/// Adopt evidence staged by the editing user. Family attachments and personal document rows use
/// separate stores and IDs. A correction cannot pull another file out of a person's profile.
pub async fn change_documents(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    ancestor: Uuid,
    actor: Uuid,
    attach: &[Uuid],
    detach: &[Uuid],
) -> Result<()> {
    let sens = perm.own_only().may_read_sensitive("read:records");
    for &id in attach {
        let changed = sqlx::query(
            "update family_ancestor_document set ancestor_id = $2, staged_profile_id = null, attached_at = clock_timestamp()
             where id = $1 and staged_profile_id = $3 and uploaded_by = $4 and revoked_at is null
             and ($5 or not sensitivity)",
        )
        .bind(id)
        .bind(ancestor)
        .bind(perm.profile.id)
        .bind(actor)
        .bind(sens)
        .execute(&mut *conn)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(unknown());
        }
    }
    let mut revoked = Vec::with_capacity(detach.len());
    for &id in detach {
        let row = sqlx::query_as(
            "update family_ancestor_document set revoked_at = now()
             where id = $1 and ancestor_id = $2 and revoked_at is null and ($3 or not sensitivity)
             returning id, encode(blob_sha256, 'hex')",
        )
        .bind(id)
        .bind(ancestor)
        .bind(sens)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(unknown)?;
        revoked.push(row);
    }
    dispose_evidence(conn, perm.profile.household_id, revoked).await
}
