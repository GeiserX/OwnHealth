//! The one door to a profile's relatives for every reader outside the family module: HTTP routes,
//! MCP tools, review items and previews, rules and reports (#305 review, findings 1, 3, 4, 10, 17).
//!
//! A shared relative's facts come from its ancestor's resolved inputs, and so does its sensitivity:
//! a sensitive file behind it makes it sensitive with no label on the relative itself. Every check
//! here reads [`Member::is_sensitive`], never the labels alone, and needs the caller's own grant for
//! a shared relative, because emergency access never opens one. A relative the caller may not see
//! and a relative that does not exist give the same answer, so no response tells them apart.
//!
//! `server/crates/ownhealth-core/tests/family_gate_scan.rs` fails when code outside the family
//! module reads relatives or shared facts any other way.

use std::collections::HashSet;

use sqlx::PgConnection;
use uuid::Uuid;

use super::{Cutoff, Member, ancestors};
use crate::access::Permission;
use crate::error::Result;

/// Whether a caller may see a relative of its profile. A shared relative (`shared`) needs the
/// caller's own grant; `sensitive` is the relative's full sensitivity ([`Member::is_sensitive`], or
/// `family_member_access.sensitive` in SQL).
pub fn visible(perm: &Permission, shared: bool, sensitive: bool) -> bool {
    let sees = |p: &Permission| p.has("read:records") && (!sensitive || p.may_read_sensitive("read:records"));
    if shared { sees(&perm.own_only()) } else { sees(perm) }
}

/// Whether `perm` may see hydrated relative `m`.
pub fn sees(perm: &Permission, m: &Member) -> bool {
    visible(perm, m.ancestor_id.is_some(), m.is_sensitive())
}

/// Relative `id` of the caller's profile at `cutoff`, filled, when `perm` may see it. None when it
/// is missing, on another profile, unavailable at `cutoff`, or hidden from the caller.
pub async fn relative(
    conn: &mut PgConnection,
    perm: &Permission,
    id: Uuid,
    cutoff: impl Into<Cutoff>,
) -> Result<Option<Member>> {
    let Some(m) = super::get_at(conn, id, cutoff).await? else {
        return Ok(None);
    };
    Ok((m.profile_id == perm.profile.id && sees(perm, &m)).then_some(m))
}

/// The current relative `id` of the caller's profile that the caller may change. A change reads the
/// relative, so a shared relative needs the caller's own read:records and a sensitive one their own
/// read:sensitive: emergency access only reads. None when missing or hidden, alike.
pub async fn changeable(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<Option<Member>> {
    let Some(m) = super::get(conn, id).await? else {
        return Ok(None);
    };
    let own = perm.own_only();
    let allowed = m.profile_id == perm.profile.id
        && m.status == "current"
        && (m.ancestor_id.is_none() || own.has("read:records"))
        && (!m.is_sensitive() || own.may_read_sensitive("read:records"));
    Ok(allowed.then_some(m))
}

/// A relative of the caller's profile the caller just wrote, for the response: the row and whether
/// `perm` may see its facts. A write can leave a shared relative sensitive through its other inputs,
/// and then the response masks the facts.
pub async fn written(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<Option<(Member, bool)>> {
    let Some(m) = super::get(conn, id).await? else {
        return Ok(None);
    };
    if m.profile_id != perm.profile.id {
        return Ok(None);
    }
    let seen = sees(perm, &m);
    Ok(Some((m, seen)))
}

/// The ancestor a relative of the caller's profile links, with no facts read: the target of a write
/// the caller is making.
pub async fn ancestor_of(conn: &mut PgConnection, perm: &Permission, id: Uuid) -> Result<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("select ancestor_id from family_member where id = $1 and profile_id = $2")
            .bind(id)
            .bind(perm.profile.id)
            .fetch_optional(conn)
            .await?
            .flatten(),
    )
}

/// The current relatives of the caller's profile that `perm` may see, oldest first.
pub async fn relatives(conn: &mut PgConnection, perm: &Permission) -> Result<Vec<Member>> {
    let rows = super::list(conn, perm.profile.id, perm.may_read_sensitive("read:records")).await?;
    Ok(rows.into_iter().filter(|m| sees(perm, m)).collect())
}

/// Fill `member`, a row of the caller's profile that the caller's own query read, at `cutoff`, and
/// tell whether `perm` may see it there. A shared relative needs a link that is visible now and was
/// at a captured history version, and its sensitivity is the union of now and then.
pub async fn fill(
    conn: &mut PgConnection,
    perm: &Permission,
    member: &mut Member,
    cutoff: impl Into<Cutoff>,
) -> Result<bool> {
    if member.profile_id != perm.profile.id {
        return Ok(false);
    }
    if ancestors::hydrate_with_current_sensitivity(conn, member, cutoff)
        .await?
        .is_none()
    {
        return Ok(false);
    }
    Ok(sees(perm, member))
}

/// Of relatives `ids`, the ones `perm` may not see (or that do not exist), read in one statement
/// from `family_member_access`: a relative of another profile, a shared row whose link is not
/// visible (its last file left, or its ancestor is gone), or one too sensitive for `perm` is hidden.
/// With `current_on_profile`, a relative must also be a current row.
pub async fn hidden_among(
    conn: &mut PgConnection,
    perm: &Permission,
    ids: &[Uuid],
    current_on_profile: bool,
) -> Result<HashSet<Uuid>> {
    let rows: Vec<(Uuid, bool, bool)> = sqlx::query_as(
        "select m.id, m.ancestor_id is not null, access.sensitive from family_member m \
         join family_member_access access on access.id = m.id \
         where m.id = any($1) and m.profile_id = $2 and not access.unavailable \
           and (not $3 or m.status = 'current')",
    )
    .bind(ids)
    .bind(perm.profile.id)
    .bind(current_on_profile)
    .fetch_all(&mut *conn)
    .await?;
    let seen: HashSet<Uuid> = rows
        .into_iter()
        .filter(|(_, shared, sensitive)| visible(perm, *shared, *sensitive))
        .map(|(id, _, _)| id)
        .collect();
    Ok(ids.iter().copied().filter(|id| !seen.contains(id)).collect())
}

/// A relative as a note's link reads it: its version, its profile, and the facts [`visible`] takes
/// (`sensitive` is the full sensitivity from `family_member_access`). `unavailable`: a shared row whose
/// link is not visible (its last file left, or its ancestor is gone).
#[derive(Debug, sqlx::FromRow)]
pub struct LinkedRelative {
    pub id: Uuid,
    pub supersedes: Option<Uuid>,
    pub profile_id: Uuid,
    pub status: String,
    pub sensitive: bool,
    pub shared: bool,
    pub unavailable: bool,
    pub src_id: String,
}

/// Relatives `ids` as linked records, whatever their profile or status: the caller decides with
/// [`visible`], the profile and `unavailable`. Missing ids are left out. A shared row's availability
/// is the direct family read's ([`super::shared::ENDPOINT_VISIBLE`]): an older version reads while
/// its profile has a visible link to the same ancestor, so a note keeps a link a person restored by
/// hand and a correction can advance it to the successor.
pub async fn linked(conn: &mut PgConnection, ids: &[Uuid]) -> Result<Vec<LinkedRelative>> {
    let sql = format!(
        "select m.id, m.supersedes, m.profile_id, m.status, access.sensitive, \
         m.ancestor_id is not null as shared, \
         (access.unavailable and not {}) as unavailable, m.src_id \
         from family_member m join family_member_access access on access.id = m.id \
         where m.id = any($1)",
        super::shared::ENDPOINT_VISIBLE
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(conn)
        .await?)
}

/// Relative `id` and the versions that supersede it, nearest first (at most 1000 steps). Ids only:
/// a caller reads each with [`linked`] and stops at the first it may not see.
pub async fn version_chain(conn: &mut PgConnection, id: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "with recursive chain(id, depth) as ( \
           select $1::uuid, 0 \
           union all select m.id, chain.depth + 1 from family_member m join chain on m.supersedes = chain.id \
           where chain.depth < 1000) \
         select id from chain order by depth, id",
    )
    .bind(id)
    .fetch_all(conn)
    .await?)
}

/// Whether `user` sees shared relative `ancestor` on some profile of `household`: a profile with a
/// visible link to it where the user's own grant reads it (`sensitive`: the ancestor's full
/// sensitivity). A review shows a relative a person wrote only to someone who sees it this way.
pub async fn ancestor_seen(
    conn: &mut PgConnection,
    user: Uuid,
    household: Uuid,
    ancestor: Uuid,
    sensitive: bool,
) -> Result<bool> {
    let profiles: Vec<Uuid> = sqlx::query_scalar(
        "select distinct v.profile_id from family_link_visible v join profile p on p.id = v.profile_id
         where v.ancestor_id = $1 and p.household_id = $2",
    )
    .bind(ancestor)
    .bind(household)
    .fetch_all(&mut *conn)
    .await?;
    let principal = crate::access::Principal::session(user, household);
    for profile in profiles {
        match crate::access::effective_permission(&mut *conn, &principal, profile).await {
            Ok(perm) if visible(&perm.own_only(), true, sensitive) => return Ok(true),
            Ok(_) | Err(crate::error::Error::AccessDenied { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// Every current relative of `profile`, sensitive ones included, for an operator's whole-profile
/// export, which has no caller grant to check.
pub async fn whole_profile(conn: &mut PgConnection, profile: Uuid) -> Result<Vec<Member>> {
    super::list(conn, profile, true).await
}
