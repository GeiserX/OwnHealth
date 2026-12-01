//! Household-owned deceased relatives. A descendant's family member row is a pedigree link.
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use super::{Member, MemberIn, add_version};
use crate::error::{Error, Result};
use crate::observations::Committed;
use crate::provenance::SrcRef;

pub const FHIR_TAG: &str = "urn:ownhealth:shared-ancestor";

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
    let row: Option<(Uuid, Value)> = sqlx::query_as(
        "select r.id, r.facts from family_ancestor a
         join profile p on p.id = $2 and a.household_id = p.household_id
         join family_ancestor_revision r on r.ancestor_id = a.id
         where a.id = $1 and (($3::timestamptz is null and r.id = a.revision_id) or r.recorded_at <= $3)
         order by r.recorded_at desc, r.id desc limit 1",
    )
    .bind(ancestor)
    .bind(member.profile_id)
    .bind(cutoff)
    .fetch_optional(conn)
    .await?;
    let Some((revision, mut value)) = row else {
        return Ok(false);
    };
    value["profile_id"] = serde_json::json!(member.profile_id);
    value["relationship"] = serde_json::json!(member.relationship);
    value["deceased"] = serde_json::json!(true);
    let stored: MemberIn = serde_json::from_value(value)?;
    member.ancestor_revision = Some(revision);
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
    Ok(true)
}

pub async fn can_edit(conn: &mut PgConnection, ancestor: Uuid, user: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (
           select 1 from family_ancestor a where a.id = $1 and
             (a.created_by = $2 or exists (
               select 1 from family_ancestor_editor e where e.ancestor_id = a.id and e.user_id = $2
             ))
         )",
    )
    .bind(ancestor)
    .bind(user)
    .fetch_one(conn)
    .await?)
}

async fn write_revision(
    conn: &mut PgConnection,
    ancestor: Uuid,
    user: Option<Uuid>,
    previous: Option<Uuid>,
    member: &MemberIn,
) -> Result<Uuid> {
    let revision: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_revision (ancestor_id, previous_id, facts, changed_by, received_fhir)
         values ($1, $2, $3, $4, $5) returning id",
    )
    .bind(ancestor)
    .bind(previous)
    .bind(facts(member)?)
    .bind(user)
    .bind(&member.fhir)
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
) -> Result<Committed> {
    create_record(conn, member, src, accepted_by, actor, None).await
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
    let household = lock_profile(&mut tx, member.profile_id).await?;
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
    write_revision(&mut tx, id, actor, None, &member).await?;
    if let Some((old, reason)) = replaces {
        crate::lifecycle::lock_current(&mut tx, super::TABLE, old).await?;
        crate::lifecycle::mark_superseded(&mut tx, super::TABLE, old, Some(reason)).await?;
    }
    let link = add_version(
        &mut tx,
        &member,
        src,
        accepted_by,
        replaces.map(|v| v.0),
        None,
        Some(id),
    )
    .await?;
    if let Some((old, reason)) = replaces {
        super::repoint_edges_for_member(&mut tx, member.profile_id, old, link.id, reason).await?;
    }
    tx.commit().await?;
    Ok(link)
}

pub async fn correct(conn: &mut PgConnection, current: &Member, input: &MemberIn, actor: Uuid) -> Result<Uuid> {
    let ancestor = current.ancestor_id.ok_or_else(unknown)?;
    let mut input = input.clone();
    input.deceased = true;
    let input = input.normalized()?;
    if current.profile_id != input.profile_id || current.relationship != input.relationship {
        return Err(Error::Invalid(
            "a shared correction keeps this profile's relationship".into(),
        ));
    }
    let mut tx = sqlx::Connection::begin(conn).await?;
    let household = lock_profile(&mut tx, current.profile_id).await?;
    let previous = sqlx::query_scalar::<_, Uuid>(
        "select a.revision_id from family_ancestor a join family_member m on m.ancestor_id = a.id
         where a.id = $1 and a.household_id = $2 and m.id = $3 and m.status = 'current' for update of a",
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
        return Err(Error::Lifecycle("the shared relative has changed".into()));
    }
    let revision = write_revision(&mut tx, ancestor, Some(actor), Some(previous), &input).await?;
    tx.commit().await?;
    Ok(revision)
}

/// The actor has read/write access to the source link and can edit this ancestor. The recipient
/// may be outside the actor's profile grants. No read of the recipient's personal data is needed.
pub async fn link_descendant(
    conn: &mut PgConnection,
    current: &Member,
    target: Uuid,
    relationship: &str,
    actor: Uuid,
    src: &SrcRef,
) -> Result<()> {
    if super::catalog()?.relationship(relationship).is_none() {
        return Err(Error::Invalid("unknown descendant relationship".into()));
    }
    let ancestor = current.ancestor_id.ok_or_else(unknown)?;
    let mut tx = sqlx::Connection::begin(conn).await?;
    let household = lock_profile(&mut tx, target).await?;
    let exists: Option<Uuid> = sqlx::query_scalar(
        "select a.id from family_ancestor a join family_member m on m.ancestor_id = a.id
         where a.id = $1 and a.household_id = $2 and m.id = $3 and m.status = 'current' for no key update of a",
    )
    .bind(ancestor)
    .bind(household)
    .bind(current.id)
    .fetch_optional(&mut *tx)
    .await?;
    if exists.is_none() || !can_edit(&mut tx, ancestor, actor).await? {
        return Err(unknown());
    }
    let already: bool = sqlx::query_scalar(
        "select exists (select 1 from family_member where profile_id = $1
         and ancestor_id = $2 and status = 'current')",
    )
    .bind(target)
    .bind(ancestor)
    .fetch_one(&mut *tx)
    .await?;
    if !already {
        let link = MemberIn::new(target, relationship);
        add_version(&mut tx, &link, src, "person", None, None, Some(ancestor)).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Changing the editor ACL belongs to the creator. A recipient must have a linked account.
pub async fn set_editor(
    conn: &mut PgConnection,
    ancestor: Uuid,
    actor: Uuid,
    profile_id: Uuid,
    edit: bool,
) -> Result<()> {
    let user: Option<Uuid> = sqlx::query_scalar(
        "select p.user_id from family_ancestor a join profile p on p.household_id = a.household_id
         join family_member m on m.profile_id = p.id and m.ancestor_id = a.id and m.status = 'current'
         where a.id = $1 and a.created_by = $2 and p.id = $3 and p.user_id is not null for update of a",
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

pub async fn documents(conn: &mut PgConnection, ancestor: Uuid, sensitive: bool) -> Result<Vec<super::FamilyDocument>> {
    Ok(sqlx::query_as(
        "select id, filename, null::timestamptz as collected_at
         from family_ancestor_document where ancestor_id = $1 and revoked_at is null
         and ($2 or not sensitivity) order by created_at, id",
    )
    .bind(ancestor)
    .bind(sensitive)
    .fetch_all(conn)
    .await?)
}

pub async fn document(conn: &mut PgConnection, ancestor: Uuid, id: Uuid, sensitive: bool) -> Result<Option<Document>> {
    Ok(sqlx::query_as(
        "select id, mime, encode(blob_sha256, 'hex') as sha
         from family_ancestor_document where ancestor_id = $1 and id = $2
         and revoked_at is null and ($3 or not sensitivity)",
    )
    .bind(ancestor)
    .bind(id)
    .bind(sensitive)
    .fetch_optional(conn)
    .await?)
}

pub async fn staged_documents(
    conn: &mut PgConnection,
    profile: Uuid,
    actor: Uuid,
    sensitive: bool,
    cutoff: Option<DateTime<Utc>>,
) -> Result<Vec<super::FamilyDocument>> {
    Ok(sqlx::query_as(
        "select id, filename, null::timestamptz as collected_at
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
    evidence_scope(conn, perm, doc, None).await
}

pub async fn evidence_for_proposer(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    doc: Uuid,
    actor: Uuid,
) -> Result<bool> {
    evidence_scope(conn, perm, doc, Some(actor)).await
}

async fn evidence_scope(
    conn: &mut PgConnection,
    perm: &crate::access::Permission,
    doc: Uuid,
    actor: Option<Uuid>,
) -> Result<bool> {
    let perm = perm.own_only();
    if !perm.has("read:records") {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "select exists (
           select 1 from family_ancestor_document d
           where d.id = $1 and d.revoked_at is null and ($3 or not d.sensitivity)
           and ((d.staged_profile_id = $2 and ($4::uuid is null or d.uploaded_by = $4)) or exists (
             select 1 from family_member m
             join family_ancestor a on a.id = m.ancestor_id
             join profile p on p.id = m.profile_id and p.household_id = a.household_id
             join family_ancestor_revision r on r.id = a.revision_id
             where m.profile_id = $2 and m.status = 'current' and a.id = d.ancestor_id
                and ($3 or r.facts->'sensitivity' = '[]'::jsonb)
           ))
         )",
    )
    .bind(doc)
    .bind(perm.profile.id)
    .bind(perm.may_read_sensitive("read:records"))
    .bind(actor)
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
            "update family_ancestor_document set ancestor_id = $2, staged_profile_id = null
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
    for &id in detach {
        let changed = sqlx::query(
            "update family_ancestor_document set revoked_at = now()
             where id = $1 and ancestor_id = $2 and revoked_at is null and ($3 or not sensitivity)",
        )
        .bind(id)
        .bind(ancestor)
        .bind(sens)
        .execute(&mut *conn)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(unknown());
        }
    }
    Ok(())
}
