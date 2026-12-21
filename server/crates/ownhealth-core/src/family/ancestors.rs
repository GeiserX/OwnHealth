//! Household-owned deceased relatives. A descendant's family member row is a pedigree link.
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use super::resolve::{self, Op, Unit};
use super::shared;
use super::{Cutoff, Member, MemberIn, RevisionCitation, add_version};
use crate::error::{Error, Result};
use crate::jobs::{EnqueueOptions, enqueue};
use crate::observations::Committed;
use crate::provenance::{SrcIn, SrcRef, ensure_src};

/// The tag an export puts on a shared relative's FamilyMemberHistory. An import ignores it: an
/// imported relative stays on the profile that imported it.
pub const FHIR_TAG: &str = "urn:ownhealth:shared-ancestor";
/// The shared record moved on after the caller read it (`Error::Lifecycle`).
pub const SHARED_RELATIVE_CHANGED: &str = "the shared relative has changed";
/// A later import of the same file must still find the relative it imported on its profile, so an
/// imported relative is never made shared.
pub const PROMOTION_IMPORTED_MESSAGE: &str = "A relative from an imported file stays on this profile and cannot be shared. It can be added again as a new shared relative.";

async fn lock_profile(conn: &mut PgConnection, profile: Uuid) -> Result<Uuid> {
    crate::access::lock_profile(conn, profile, crate::access::ProfileLock::NoKeyUpdate)
        .await?
        .ok_or_else(unknown)
}

pub fn unknown() -> Error {
    Error::NotFound("No such shared relative.".into())
}

/// Fill a shared relative with its ancestor's facts at `cutoff` (the current ones without it, or
/// with a cutoff that has not passed yet), and tell whether the ancestor is sensitive now or at the
/// cutoff, read from the same snapshot as the facts; [`Member::is_sensitive`] reads the same answer. None when the facts are
/// unavailable: the link is not visible, or the cutoff falls after the cutover to resolved history
/// but before now, which only a history version can read
/// (`docs/design/shared-ancestor-sources.md`, section 5.3). A member that is not shared is never
/// sensitive through one.
pub async fn hydrate_with_current_sensitivity(
    conn: &mut PgConnection,
    member: &mut Member,
    cutoff: impl Into<Cutoff>,
) -> Result<Option<bool>> {
    if member.ancestor_id.is_none() {
        return Ok(Some(false));
    }
    let cutoff = cutoff.into();
    // the link, the facts and their sensitivity come from one snapshot of the history (#305 review
    // round 5); a try that saw the history move starts again from the row as the caller read it
    let households = shared::household_of_profile(&mut *conn, member.profile_id).await?;
    let mut snapshot = shared::Snapshot::begin(conn, &households).await?;
    loop {
        let mut filled = member.clone();
        let out = hydrate_once(snapshot.conn(), &mut filled, cutoff).await?;
        if snapshot.settled().await? {
            snapshot.finish().await?;
            *member = filled;
            return Ok(out);
        }
    }
}

async fn hydrate_once(conn: &mut PgConnection, member: &mut Member, cutoff: Cutoff) -> Result<Option<bool>> {
    let Some(ancestor) = member.ancestor_id else {
        return Ok(Some(false));
    };
    let ours: bool = sqlx::query_scalar(
        "select exists (select 1 from family_ancestor a join profile p on p.id = $2 and a.household_id = p.household_id
                        where a.id = $1)",
    )
    .bind(ancestor)
    .bind(member.profile_id)
    .fetch_one(&mut *conn)
    .await?;
    if !ours {
        return Ok(None);
    }
    let mut resolved = shared::current(&mut *conn, &[ancestor]).await?;
    let Some((now, loaded)) = resolved.remove(&ancestor) else {
        return Ok(None);
    };
    let cutoff = match cutoff {
        Cutoff::Time(t) => {
            let (cut, live): (DateTime<Utc>, bool) =
                sqlx::query_as("select at, $1 >= now() from family_history_cutover")
                    .bind(t)
                    .fetch_one(&mut *conn)
                    .await?;
            if live {
                Cutoff::Now
            } else if t < cut {
                Cutoff::Time(t)
            } else {
                // only a history token reads resolved history before now
                return Ok(None);
            }
        }
        other => other,
    };
    // Historical facts, like current ones, need a visible link now (an older version of a link: a
    // visible link of its profile to its ancestor). The link and the ancestor's present sensitivity
    // come from one statement read after the resolver, so a sensitive file that arrives, or a link
    // that comes back, between the two reads never pairs a visible link with an ordinary answer
    // (#305 review round 2, findings 8 and 10).
    #[cfg(any(test, feature = "testing"))]
    crate::testing::checkpoint("family.hydrate.resolved", member.id).await;
    let (visible, sensitive_now) = shared::endpoint_access(&mut *conn, member.id).await?;
    if !visible {
        return Ok(None);
    }
    // A read needs read:sensitive when the inputs are sensitive now or were at the read: a past
    // read must not show what a since-retracted sensitive file said (#305 review, finding 3).
    let mut sensitive = now.sensitive || sensitive_now;
    match cutoff {
        Cutoff::Now => shared::hydrate(member, &now, &loaded),
        Cutoff::History(history) => {
            let mut past = shared::resolved_at(&mut *conn, &[ancestor], history.at()).await?;
            let Some((then, loaded)) = past.remove(&ancestor) else {
                return Ok(None);
            };
            // the link must have been visible at the captured version too (finding 17)
            if !shared::link_visible_at(&mut *conn, member.id, history).await? {
                return Ok(None);
            }
            shared::hydrate(member, &then, &loaded);
            sensitive |= then.sensitive;
        }
        Cutoff::Time(t) => {
            let row: Option<(Uuid, Value, Option<String>, bool)> = sqlx::query_as(
                "select r.id, r.facts, s.id, r.previous_id is not null
                 from family_ancestor_revision r
                 left join src s on s.id = r.src_id and s.profile_id = $2
                 where r.ancestor_id = $1 and r.recorded_at <= $3
                 order by r.recorded_at desc, r.id desc limit 1",
            )
            .bind(ancestor)
            .bind(member.profile_id)
            .bind(t)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((revision, value, source, is_correction)) = row else {
                return Ok(None);
            };
            apply_revision(member, revision, value, source, is_correction)?;
        }
    }
    member.shared_sensitive = sensitive;
    Ok(Some(sensitive))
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
/// as a listed editor. A user holds the relative through a profile that has a link to it.
/// The creator holds it through any profile they can write (owner, guardian or caregiver, never
/// emergency access). An editor holds it only through a profile they own, because an editor grant
/// goes to the account of a linked profile. `can_edit` and `prune_links` both apply this one rule.
/// `holds_relative!()` counts the links a profile shows now (`family_link_visible`): who may edit
/// now. `holds_relative!(current)` counts every current link, a dormant one too (its file left and
/// can come back): who keeps a grant.
macro_rules! holds_relative {
    () => {
        holds_relative!(@ "family_link_visible")
    };
    (current) => {
        holds_relative!(@ "(select m.profile_id, m.ancestor_id from family_member m
                            where m.ancestor_id is not null and m.status = 'current' and m.unlinked_at is null)")
    };
    (@ $links:literal) => {
        concat!(
            "exists (
            select 1 from ",
            $links,
            " hm join profile hp on hp.id = hm.profile_id
            where hm.ancestor_id = h.ancestor_id
              and (hp.user_id = h.user_id or (h.creator and exists (
                select 1 from profile_grant hg where hg.profile_id = hp.id and hg.user_id = h.user_id
                and hg.role in ('owner', 'guardian', 'caregiver') and not hg.break_glass
                and (hg.expires_at is null or hg.expires_at > now()))))
          )"
        )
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

pub async fn create(
    conn: &mut PgConnection,
    member: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    actor: Option<Uuid>,
) -> Result<Committed> {
    create_record(conn, member, src, accepted_by, actor, None).await
}

/// Refuse to make a local relative shared when it came from an imported file. A relative came from
/// a file when any version in its correction chain on this profile did. A local correction gives the
/// new version a person's or an agent's source, but the relative is still the one the file sent.
/// Profile documents attached to the relative stay private to this profile: promotion carries them
/// to the profile's new link.
pub async fn ensure_promotable(conn: &mut PgConnection, member: Uuid) -> Result<()> {
    let imported: bool = sqlx::query_scalar(
        "with recursive chain (id, profile_id, src_id, supersedes) as (
             select id, profile_id, src_id, supersedes from family_member where id = $1
             union
             select p.id, p.profile_id, p.src_id, p.supersedes
             from family_member p join chain c on p.id = c.supersedes and p.profile_id = c.profile_id
         )
         select exists (select 1 from chain c join src s on s.id = c.src_id where s.kind = 'fhir_import')",
    )
    .bind(member)
    .fetch_one(&mut *conn)
    .await?;
    if imported {
        return Err(Error::Invalid(PROMOTION_IMPORTED_MESSAGE.into()));
    }
    Ok(())
}

pub async fn promote(
    conn: &mut PgConnection,
    old: &Member,
    member: &MemberIn,
    src: &SrcRef,
    actor: Uuid,
    reason: &str,
) -> Result<Committed> {
    if old.profile_id != member.profile_id || old.ancestor_id.is_some() || old.linked_profile_id.is_some() {
        return Err(Error::Invalid(
            "only a local family entry can become a shared ancestor".into(),
        ));
    }
    create_record(conn, member, src, "person", Some(actor), Some((old.id, reason))).await
}

async fn create_record(
    conn: &mut PgConnection,
    input: &MemberIn,
    src: &SrcRef,
    accepted_by: &str,
    actor: Option<Uuid>,
    replaces: Option<(Uuid, &str)>,
) -> Result<Committed> {
    let member = input.clone().normalized()?;
    if !member.deceased {
        return Err(Error::Invalid("only a deceased relative can be shared".into()));
    }
    let mut tx = sqlx::Connection::begin(conn).await?;
    shared::lock_history_of_profile(&mut tx, member.profile_id).await?;
    let household = lock_profile(&mut tx, member.profile_id).await?;
    let mut restricted = member.restricted || member.fhir.as_ref().is_some_and(super::restricted);
    if let Some((old, _)) = replaces {
        ensure_promotable(&mut tx, old).await?;
        restricted |= sqlx::query_scalar::<_, bool>("select restricted from family_member where id = $1")
            .bind(old)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or(false);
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
    let src = match src {
        SrcRef::New(new) if new.profile_id.is_none() => SrcRef::New(SrcIn {
            profile_id: Some(member.profile_id),
            ..new.clone()
        }),
        other => other.clone(),
    };
    let src_id = ensure_src(&mut tx, &src, Some(member.profile_id)).await?;
    let mut ops: Vec<(Unit, Op)> = resolve::units_of(&member)
        .into_iter()
        .map(|(unit, value)| (unit, Op::Set(value)))
        .collect();
    if restricted && ops.is_empty() {
        ops.push((Unit::Restricted, Op::Set(serde_json::Value::Bool(true))));
    }
    shared::author(
        &mut tx,
        id,
        &shared::ChangeSet {
            actor,
            src_id: Some(&src_id),
            reason: Some("created"),
            sensitive: restricted,
            ..shared::ChangeSet::default()
        },
        &ops,
    )
    .await?;
    let src = SrcRef::Id(src_id);
    if let Some((old, reason)) = replaces {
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
    if let Some((old, reason)) = replaces {
        // the local row's profile documents stay private to this profile, on its new link
        super::carry_relative(&mut tx, member.profile_id, old, link.id, reason).await?;
    }
    tx.commit().await?;
    Ok(link)
}

pub async fn correct(conn: &mut PgConnection, current: &Member, input: &MemberIn, actor: Uuid) -> Result<Option<Uuid>> {
    let source = SrcRef::New(SrcIn {
        profile_id: Some(current.profile_id),
        ..SrcIn::manual(Some(actor))
    });
    let mut member = input.clone();
    member.deceased = true;
    Ok(correct_from(conn, current, &member, actor, &source, "corrected")
        .await?
        .map(|(change_set, _)| change_set))
}

/// Record the correction and its source together, keeping the descendant's original link intact.
/// Returns `None` when the submitted values match the current values (no source or change set is
/// created, while revision checks and conflict reconciliation still run).
pub async fn correct_from(
    conn: &mut PgConnection,
    current: &Member,
    input: &MemberIn,
    actor: Uuid,
    source: &SrcRef,
    reason: &str,
) -> Result<Option<(Uuid, String)>> {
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
    shared::lock_history_of_profile(&mut tx, current.profile_id).await?;
    let household = lock_profile(&mut tx, current.profile_id).await?;
    let found: Option<Uuid> = sqlx::query_scalar(
        "select a.id from family_ancestor a join family_link_visible m on m.ancestor_id = a.id
         where a.id = $1 and a.household_id = $2 and m.member_id = $3",
    )
    .bind(ancestor)
    .bind(household)
    .bind(current.id)
    .fetch_optional(&mut *tx)
    .await?;
    found.ok_or_else(unknown)?;
    lock(&mut tx, &[ancestor]).await?;
    if !can_edit(&mut tx, ancestor, actor).await? {
        return Err(unknown());
    }
    let (now, loaded) = shared::current(&mut tx, &[ancestor])
        .await?
        .remove(&ancestor)
        .ok_or_else(unknown)?;
    if current.ancestor_revision != Some(now.token()) {
        return Err(Error::Lifecycle(SHARED_RELATIVE_CHANGED.into()));
    }
    let restricted = input.restricted || input.fhir.as_ref().is_some_and(super::restricted);
    let mut ops = shared::diff(&now.facts, &resolve::units_of(&input))?;
    let already_restricted = loaded
        .inputs
        .authored
        .iter()
        .any(|c| c.unit == Unit::Restricted && matches!(&c.op, Op::Set(serde_json::Value::Bool(true))));
    if restricted && !already_restricted {
        ops.push((Unit::Restricted, Op::Set(serde_json::Value::Bool(true))));
    }
    let authored = if ops.is_empty() {
        None
    } else {
        let source = ensure_src(&mut tx, source, Some(current.profile_id)).await?;
        let change_set = shared::author(
            &mut tx,
            ancestor,
            &shared::ChangeSet {
                actor: Some(actor),
                src_id: Some(&source),
                source_member: Some(current.id),
                reason: Some(reason),
                sensitive: restricted,
                ..shared::ChangeSet::default()
            },
            &ops,
        )
        .await?;
        Some((change_set, source))
    };
    // a correction can settle a conflict the review queue asks about, or raise one (#328 review
    // round 15)
    super::intake::flag_conflicts(&mut tx, household, &[ancestor]).await?;
    tx.commit().await?;
    Ok(authored)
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
    if !crate::review_locks::lock_profile_for_delete(conn, profile).await? {
        return Err(unknown());
    }
    let ancestors: Vec<Uuid> = sqlx::query_scalar(
        "select distinct ancestor_id from family_member
         where profile_id = $1 and status = 'current' and ancestor_id is not null",
    )
    .bind(profile)
    .fetch_all(&mut *conn)
    .await?;
    lock(conn, &ancestors).await?;
    Ok(ancestors)
}

/// Remove editor grants whose user no longer holds the relative through a current link
/// (`holds_relative!(current)`), and retire the evidence of a relative with no current link. A
/// dormant link counts: its file left, but the file can come back and the link shows again, so the
/// relative keeps its evidence and the link keeps its editor whatever order the file and the other
/// links leave in. Who may edit now still follows the links a profile shows (`can_edit`).
pub async fn prune_links(conn: &mut PgConnection, ancestors: &[Uuid], household: Uuid) -> Result<()> {
    if ancestors.is_empty() {
        return Ok(());
    }
    sqlx::query(concat!(
        "delete from family_ancestor_editor e where e.ancestor_id = any($1)
         and not exists (
             select 1 from (select e.ancestor_id, e.user_id, false as creator) h where ",
        holds_relative!(current),
        ")"
    ))
    .bind(ancestors)
    .execute(&mut *conn)
    .await?;
    let revoked = sqlx::query_as(
        "update family_ancestor_document d set revoked_at = now()
         where d.ancestor_id = any($1) and d.revoked_at is null
         and not exists (select 1 from family_member m where m.ancestor_id = d.ancestor_id
                         and m.status = 'current' and m.unlinked_at is null)
         returning d.id, encode(d.blob_sha256, 'hex')",
    )
    .bind(ancestors)
    .fetch_all(&mut *conn)
    .await?;
    dispose_evidence(conn, household, revoked).await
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
    // the new link takes a history version, and the history head comes before every other lock
    shared::lock_history_of_profile(&mut tx, target).await?;
    let household = lock_profile(&mut tx, target).await?;
    lock(&mut tx, &[ancestor]).await?;
    let exists: bool = sqlx::query_scalar(
        "select exists (select 1 from family_link_visible where member_id = $1 and ancestor_id = $2)",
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
    let existing: Option<(Uuid, String, bool)> = sqlx::query_as(
        "select m.id, m.relationship,
                exists (select 1 from family_link_visible v where v.member_id = m.id)
         from family_member m where m.profile_id = $1 and m.ancestor_id = $2 and m.status = 'current'",
    )
    .bind(target)
    .bind(ancestor)
    .fetch_optional(&mut *tx)
    .await?;
    let link = MemberIn::new(target, relationship);
    match existing {
        Some((_, existing, _)) if existing != relationship => {
            return Err(Error::Lifecycle(
                "This descendant already has a different relationship.".into(),
            ));
        }
        Some((_, _, true)) => {}
        // a file endpoint no file supports any more shows nothing: a person's link makes it a
        // manual one, which shows whatever the files do (#305 review round 2, finding 5)
        Some((dormant, _, false)) => {
            crate::lifecycle::mark_superseded(&mut tx, super::TABLE, dormant, Some("linked")).await?;
            let manual = add_version(&mut tx, &link, src, "person", Some(dormant), None, Some(ancestor)).await?;
            // the pedigree edges a person drew to the file endpoint (#305 review round 4) and the
            // private documents an adoption carried to it (#328 review round 14) follow the
            // relative, as a promotion's do
            super::carry_relative(&mut tx, target, dormant, manual.id, "linked").await?;
        }
        None => {
            add_version(&mut tx, &link, src, "person", None, None, Some(ancestor)).await?;
        }
    }
    // Making a link visible on a profile can expose an existing unresolved conflict there.
    super::intake::flag_conflicts(&mut tx, household, &[ancestor]).await?;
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
             select 1 from family_ancestor a join family_ancestor_sensitive s on s.ancestor_id = a.id
             where a.id = $1 and a.household_id = $2 and ($3 or not s.sensitive)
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
         join family_link_visible m on m.profile_id = p.id and m.ancestor_id = a.id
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
    Ok(documents_for(conn, &[ancestor], sensitive, cutoff)
        .await?
        .remove(&ancestor)
        .unwrap_or_default())
}

/// [`documents`] for many shared ancestors in one query, keyed by ancestor id; an ancestor with no
/// visible document has no entry.
pub async fn documents_for(
    conn: &mut PgConnection,
    ancestors: &[Uuid],
    sensitive: bool,
    cutoff: Option<DateTime<Utc>>,
) -> Result<std::collections::HashMap<Uuid, Vec<super::FamilyDocument>>> {
    #[derive(sqlx::FromRow)]
    struct Linked {
        ancestor_id: Uuid,
        #[sqlx(flatten)]
        document: super::FamilyDocument,
    }
    let mut out = std::collections::HashMap::new();
    if ancestors.is_empty() {
        return Ok(out);
    }
    let rows: Vec<Linked> = sqlx::query_as(
        "select ancestor_id, id, filename, null::timestamptz as collected_at
         from family_ancestor_document where ancestor_id = any($1) and revoked_at is null
         and ($2 or not sensitivity) and ($3::timestamptz is null or coalesce(attached_at, created_at) <= $3)
         order by ancestor_id, created_at, id",
    )
    .bind(ancestors)
    .bind(sensitive)
    .bind(cutoff)
    .fetch_all(conn)
    .await?;
    for row in rows {
        out.entry(row.ancestor_id).or_insert_with(Vec::new).push(row.document);
    }
    Ok(out)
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
         join family_ancestor_sensitive r on r.ancestor_id = a.id
         join family_link_visible v on v.member_id = m.id
         where m.id = $1 and p.id = $2
         and d.id = $3 and (d.revoked_at is not null) = $5
         and ($4 or (not d.sensitivity and not r.sensitive))",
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
             select 1 from family_link_visible m
             join family_ancestor a on a.id = m.ancestor_id
             join profile p on p.id = m.profile_id and p.household_id = a.household_id
             join family_ancestor_sensitive r on r.ancestor_id = a.id
             where m.profile_id = $2 and a.id = d.ancestor_id
                and ($3 or not r.sensitive)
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
