//! People and logins (`auth/household.py`): first-run owner, invites, relatives without a login,
//! claiming, deletion.
//!
//! Who manages a profile (grants, locks, sensitive switches, export, deletion): its `owner`; while
//! nobody has claimed the profile (`profile.user_id is null`: a child, an elderly parent), a
//! `guardian`. A `caregiver` reads and imports but never manages; it may only invite the person to
//! claim their own profile.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use ownhealth_core::access::{
    Permission, Profile, ProfileIn, create_household, create_profile, get_profile, majority, set_genome_switches,
    set_grant,
};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::{
    BlobOwner, BlobStore, ClaimMode, Claimed, HOLD_JOB, REMOVE_UPLOAD_JOB, Removed, claim, claim_folders, holders,
    remove_queued_upload, unlink_unheld,
};
use ownhealth_core::documents::{DROP_MOVED_JOB, Moved};
use ownhealth_core::jobs::{EnqueueOptions, HandlerResult, Job, JobContext, JobError, enqueue, register_handler};
use ownhealth_core::keys;
use ownhealth_core::lock_set::{MAX_LOCK_ATTEMPTS, RowMode, lock_profile, lock_profiles};
use ownhealth_core::{Error, Result};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::challenges::{self, Challenge, Issue};
use crate::{AuthError, AuthResult, sha256, truncate_chars};

pub const INVITE_TTL_DAYS: i64 = 7;
/// Advisory lock id for first-run setup.
const SETUP_LOCK: i64 = 0x0E_0600;

pub fn can_manage(perm: &Permission) -> bool {
    perm.can_manage()
}

pub fn require_manage(perm: Permission) -> Result<Permission> {
    if !can_manage(&perm) {
        return Err(Error::access_denied(
            "forbidden",
            format!("The role {} cannot manage this profile.", perm.role),
        ));
    }
    Ok(perm)
}

/// The first word of the name, ASCII-folded, as a slug (`slugify`).
pub fn slugify(name: &str) -> String {
    let ascii: String = name.nfkd().filter(char::is_ascii).collect::<String>().to_lowercase();
    let first = ascii.split_whitespace().next().unwrap_or("person");
    let mut slug = String::new();
    let mut dash = false;
    for c in first.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if dash && !slug.is_empty() {
                slug.push('-');
            }
            dash = false;
            slug.push(c);
        } else {
            dash = true;
        }
    }
    // Python strips the dashes, then cuts at 40 (a dash at the cut stays)
    let slug: String = slug.chars().take(40).collect();
    if slug.is_empty() || slug == "me" {
        "person".into()
    } else {
        slug
    }
}

/// `^[a-z0-9][a-z0-9-]{0,39}$`
fn is_slug(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 40
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

pub async fn unique_slug(conn: &mut PgConnection, household_id: Uuid, wanted: &str) -> Result<String> {
    let base = if !is_slug(wanted) || wanted == "me" {
        slugify(wanted)
    } else {
        wanted.to_string()
    };
    let taken: BTreeSet<String> = sqlx::query_scalar::<_, String>("select slug from profile where household_id = $1")
        .bind(household_id)
        .fetch_all(conn)
        .await?
        .into_iter()
        .collect();
    let (mut slug, mut n) = (base.clone(), 2);
    while taken.contains(&slug) {
        let suffix = format!("-{n}");
        let keep: String = base.chars().take(40 - suffix.len()).collect();
        slug = format!("{keep}{suffix}");
        n += 1;
    }
    Ok(slug)
}

pub async fn users_exist(conn: &mut PgConnection) -> Result<bool> {
    Ok(sqlx::query_scalar("select exists (select 1 from app_user)")
        .fetch_one(conn)
        .await?)
}

/// A registry language (`ownhealth_core::langs::LANGS`), else the default, es.
fn locale_or_es(locale: &str) -> &str {
    ownhealth_core::langs::lang_or_default(locale)
}

// ------------------------------------------------------------------ first run ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub household_id: Uuid,
    pub user_id: Uuid,
    pub profile_id: Uuid,
    pub slug: String,
}

#[derive(Debug, Clone, Default)]
pub struct OwnerIn<'a> {
    pub user_id: Option<Uuid>,
    pub household_name: &'a str,
    pub display_name: &'a str,
    pub locale: &'a str,
    pub oidc_subject: Option<&'a str>,
    pub birth_date: Option<NaiveDate>,
    pub sex_at_birth: Option<&'a str>,
    pub country: Option<&'a str>,
}

/// Create the household, its first login and that person's own profile, as owner.
///
/// Only while the instance has no user at all; two racing setups serialise on an advisory lock.
/// The lock lasts until the caller's transaction ends (a savepoint here inside one), or until the
/// owner exists when `conn` is in autocommit (a transaction of its own here).
pub async fn setup_owner(conn: &mut PgConnection, o: &OwnerIn<'_>) -> AuthResult<Owner> {
    let mut tx = conn.begin().await?;
    let owner = setup_owner_locked(&mut tx, o).await?;
    tx.commit().await?;
    Ok(owner)
}

async fn setup_owner_locked(conn: &mut PgConnection, o: &OwnerIn<'_>) -> AuthResult<Owner> {
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(SETUP_LOCK)
        .execute(&mut *conn)
        .await?;
    if users_exist(&mut *conn).await? {
        return Err(AuthError::refused(
            "already_set_up",
            "This instance already has an owner. Log in instead.",
        ));
    }
    let display_name = truncate_chars(o.display_name.trim(), 80);
    if display_name.is_empty() {
        return Err(AuthError::refused("bad_input", "A name is needed."));
    }
    let hh_name = truncate_chars(o.household_name.trim(), 80);
    let h = create_household(&mut *conn, if hh_name.is_empty() { display_name } else { hh_name }).await?;
    let uid = o.user_id.unwrap_or_else(Uuid::new_v4);
    sqlx::query(
        "insert into app_user (id, household_id, display_name, locale, oidc_subject) values ($1, $2, $3, $4, $5)",
    )
    .bind(uid)
    .bind(h)
    .bind(display_name)
    .bind(locale_or_es(o.locale))
    .bind(o.oidc_subject)
    .execute(&mut *conn)
    .await?;
    let slug = unique_slug(&mut *conn, h, display_name).await?;
    let pid = create_profile(
        &mut *conn,
        &ProfileIn {
            household_id: h,
            slug: slug.clone(),
            display_name: display_name.into(),
            relationship: Some("self".into()),
            birth_date: o.birth_date,
            sex_at_birth: o.sex_at_birth.map(str::to_string),
            country: o.country.map(str::to_string),
            user_id: Some(uid),
            unit_pref: None,
        },
    )
    .await?;
    set_grant(&mut *conn, uid, pid, "owner", None, None, None).await?;
    Ok(Owner {
        household_id: h,
        user_id: uid,
        profile_id: pid,
        slug,
    })
}

// -------------------------------------------------------------------- invites ----

/// Create a login that has nothing yet (grants come separately) and a 7-day invite code.
///
/// With `claim_profile_id` the invited person becomes that profile's owner when they enrol.
pub async fn invite_member(
    conn: &mut PgConnection,
    household_id: Uuid,
    invited_by: Uuid,
    display_name: &str,
    locale: &str,
    claim_profile_id: Option<Uuid>,
) -> AuthResult<(Uuid, String)> {
    let display_name = truncate_chars(display_name.trim(), 80);
    if display_name.is_empty() {
        return Err(AuthError::refused("bad_input", "A name is needed."));
    }
    if let Some(pid) = claim_profile_id {
        let claimed: Option<Option<Uuid>> =
            sqlx::query_scalar("select user_id from profile where id = $1 and household_id = $2")
                .bind(pid)
                .bind(household_id)
                .fetch_optional(&mut *conn)
                .await?;
        if !matches!(claimed, Some(None)) {
            return Err(AuthError::refused(
                "already_claimed",
                "That profile already belongs to a login.",
            ));
        }
    }
    let uid: Uuid = sqlx::query_scalar(
        "insert into app_user (household_id, display_name, locale) values ($1, $2, $3) returning id",
    )
    .bind(household_id)
    .bind(display_name)
    .bind(locale_or_es(locale))
    .fetch_one(&mut *conn)
    .await?;
    let code = crate::token_urlsafe(24);
    let mut data = Map::new();
    data.insert("invited_by".into(), json!(invited_by.to_string()));
    data.insert(
        "claim_profile_id".into(),
        json!(claim_profile_id.map(|p| p.to_string())),
    );
    challenges::issue(
        conn,
        "invite",
        &sha256(&code),
        Issue {
            user_id: Some(uid),
            data,
            ttl_seconds: INVITE_TTL_DAYS * 86_400,
            ..Issue::default()
        },
    )
    .await?;
    Ok((uid, code))
}

pub async fn peek_invite(conn: &mut PgConnection, code: &str) -> AuthResult<Option<Challenge>> {
    challenges::peek(conn, &sha256(code), &["invite"]).await
}

fn invite_invalid(message: &str) -> AuthError {
    AuthError::refused("invite_invalid", message)
}

/// Lock the profile the invite claims, then the invited user's `app_user` row `FOR UPDATE`, before
/// enrollment consumes any challenge of theirs. The profile comes first, as in a grant change and a
/// closure: enrollment that held the account and waited for the profile could close a cycle with both.
/// Removing an invitee locks that row first and then deletes their challenges, so enrollment takes the
/// same order: whichever comes second waits for the other instead of deadlocking with it. An invite
/// whose user was removed meanwhile answers `invite_invalid`. A code that names no live invite is left
/// to the consumption that follows, which refuses it.
pub async fn lock_invitee(conn: &mut PgConnection, code: &str) -> AuthResult<()> {
    let Some(ch) = peek_invite(&mut *conn, code).await? else {
        return Ok(());
    };
    let Some(user_id) = ch.user_id else {
        return Ok(());
    };
    if let Some(claim) = ch.text("claim_profile_id").and_then(|id| Uuid::parse_str(id).ok()) {
        lock_profile(&mut *conn, claim, RowMode::NoKeyUpdate).await?;
    }
    let active: Option<bool> = sqlx::query_scalar("select disabled_at is null from app_user where id = $1 for update")
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?;
    if active != Some(true) {
        return Err(invite_invalid("This invite link expired or was already used."));
    }
    Ok(())
}

/// Whether another password login already uses `name`, compared without case: on an install that
/// enrolls with a password, the name is the login identifier.
pub async fn password_name_taken(conn: &mut PgConnection, name: &str, user_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from app_user where lower(display_name) = lower($1) and id <> $2 \
         and password_hash is not null)",
    )
    .bind(name)
    .bind(user_id)
    .fetch_one(conn)
    .await?)
}

/// Consume the invite; claim its profile if it names one. Returns the invited user's id.
pub async fn redeem_invite(conn: &mut PgConnection, code: &str) -> AuthResult<Uuid> {
    lock_invitee(&mut *conn, code).await?;
    let ch = match challenges::consume(&mut *conn, &sha256(code), &["invite"]).await {
        Ok(ch) => ch,
        Err(AuthError::Refused { .. }) => {
            return Err(invite_invalid("This invite link expired or was already used."));
        }
        Err(e) => return Err(e),
    };
    let user_id = ch
        .user_id
        .ok_or_else(|| invite_invalid("This invite link expired or was already used."))?;
    // Serialize enrollment with concurrent invitee rename/removal on the same app_user row.
    let active: Option<bool> = sqlx::query_scalar("select disabled_at is null from app_user where id = $1 for update")
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?;
    if active != Some(true) {
        return Err(invite_invalid("This invite link expired or was already used."));
    }
    if let Some(claim) = ch.text("claim_profile_id") {
        let parse = |s: Option<&str>| s.and_then(|v| Uuid::parse_str(v).ok());
        let (Some(claim), Some(inviter)) = (parse(Some(claim)), parse(ch.text("invited_by"))) else {
            return Err(invite_invalid("This invite link expired or was already used."));
        };
        if !claim_invite_allowed(&mut *conn, claim, inviter).await? {
            return Err(invite_invalid(
                "Someone else manages this profile now. Ask them for a new invite.",
            ));
        }
        claim_profile(conn, claim, user_id, Some(inviter), ownhealth_core::access::today()).await?;
    }
    Ok(user_id)
}

/// A claim invite counts when its sender manages the profile (owner, or guardian of an unclaimed
/// one), or when nobody does. A caregiver's own invite must not turn a login they hold into the owner
/// of a profile its guardians manage. By the clock: the claim may have waited for the profile while the
/// sender's grant ended.
pub async fn claim_invite_allowed(conn: &mut PgConnection, profile_id: Uuid, inviter: Uuid) -> Result<bool> {
    let ok: Option<bool> = sqlx::query_scalar(
        "select exists (select 1 from profile_grant where profile_id = $1 and user_id = $2 \
         and role in ('owner', 'guardian') and (expires_at is null or expires_at > clock_timestamp())) \
         or not exists (select 1 from profile_grant where profile_id = $1 \
         and role in ('owner', 'guardian') and (expires_at is null or expires_at > clock_timestamp()))",
    )
    .bind(profile_id)
    .bind(inviter)
    .fetch_one(conn)
    .await?;
    Ok(ok.unwrap_or(false))
}

/// Unenrolled invitee user ids in `household_id` invited to claim a profile in `managed`,
/// checking both active/expired `auth_challenge` rows and the immutable `invite` audit event
/// so guardians keep management authority after challenge cleanup.
pub async fn managed_claim_invitees(
    conn: &mut PgConnection,
    household_id: Uuid,
    managed: &[Uuid],
) -> Result<std::collections::HashSet<Uuid>> {
    if managed.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let managed_strs: Vec<String> = managed.iter().map(Uuid::to_string).collect();
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select distinct u.id from app_user u \
         where u.household_id = $1 and u.disabled_at is null \
         and (exists (select 1 from auth_challenge c where c.user_id = u.id and c.purpose = 'invite' \
                and c.data->>'claim_profile_id' = any($2)) \
              or exists (select 1 from audit_event e where e.action = 'invite' \
                and e.resource_type = 'user' and u.id::text = any(e.resource_ids) \
                and e.profile_id = any($3)))",
    )
    .bind(household_id)
    .bind(&managed_strs)
    .bind(managed)
    .fetch_all(&mut *conn)
    .await?;
    Ok(ids.into_iter().collect())
}

/// Whether `target_id` was invited to claim any profile in `managed` (via `auth_challenge` or the
/// immutable `invite` audit event).
pub async fn is_managed_claim_invitee(conn: &mut PgConnection, target_id: Uuid, managed: &[Uuid]) -> Result<bool> {
    if managed.is_empty() {
        return Ok(false);
    }
    let managed_strs: Vec<String> = managed.iter().map(Uuid::to_string).collect();
    Ok(sqlx::query_scalar::<_, bool>(
        "select exists (select 1 from auth_challenge where user_id = $1 and purpose = 'invite' \
          and data->>'claim_profile_id' = any($2)) \
         or exists (select 1 from audit_event where action = 'invite' and resource_type = 'user' \
          and $1::text = any(resource_ids) and profile_id = any($3))",
    )
    .bind(target_id)
    .bind(&managed_strs)
    .bind(managed)
    .fetch_one(&mut *conn)
    .await?)
}

/// A child's profile whose person has reached the household's age of majority on `on`: she takes it
/// over when she claims it. A relative with no birth date, or who is not the household's child (an
/// elderly parent), is not.
pub fn at_majority(profile: &Profile, majority: i32, on: NaiveDate) -> bool {
    profile.relationship.as_deref() == Some("child") && profile.birth_date.is_some() && !profile.is_minor(on, majority)
}

/// The profiles among `perms` that wait for their person to take them over: managed by the caller as
/// guardian, nobody's login yet, and past the age of majority. `invited` is true while a claim invite
/// for it is still open, so nobody sends a second one.
pub async fn transfer_pending(conn: &mut PgConnection, perms: &[Permission], on: NaiveDate) -> Result<Vec<Value>> {
    let Some(first) = perms.first() else {
        return Ok(Vec::new());
    };
    let aom = majority(&mut *conn, first.profile.household_id).await?;
    let mut out = Vec::new();
    for p in perms
        .iter()
        .filter(|p| p.role == "guardian" && p.profile.user_id.is_none() && at_majority(&p.profile, aom, on))
    {
        let invited: bool = sqlx::query_scalar(
            "select exists (select 1 from auth_challenge where purpose = 'invite' and used_at is null \
             and expires_at > now() and data->>'claim_profile_id' = $1)",
        )
        .bind(p.profile.id.to_string())
        .fetch_one(&mut *conn)
        .await?;
        out.push(json!({"profile": p.profile.slug, "invited": invited}));
    }
    Ok(out)
}

/// Who had access to the profiles the caller owns until she took them over at majority, and has none
/// now: one entry per person, from the claim's `grant_change` audit rows (never a capped page of them).
pub async fn former_access(conn: &mut PgConnection, perms: &[Permission], user_id: Uuid) -> Result<Vec<Value>> {
    let owned: Vec<Uuid> = perms
        .iter()
        .filter(|p| p.role == "owner" && p.profile.user_id == Some(user_id))
        .map(|p| p.profile.id)
        .collect();
    if owned.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "select slug, who, args_summary, ts from ( \
           select distinct on (e.profile_id, e.resource_ids[1]) p.slug, e.resource_ids[1] as who, \
             e.args_summary, e.ts, e.id \
           from audit_event e join profile p on p.id = e.profile_id \
           where e.profile_id = any($1) and e.action = 'grant_change' and e.args_summary like 'majority;%' \
           and e.resource_ids[1] is not null \
           and not exists (select 1 from profile_grant g where g.profile_id = e.profile_id \
             and g.user_id::text = e.resource_ids[1]) \
           order by e.profile_id, e.resource_ids[1], e.id desc \
         ) latest order by id desc",
    )
    .bind(&owned)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(slug, user, args, ts)| {
            let field = |k: &str| {
                args.split(';')
                    .find_map(|part| part.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
                    .unwrap_or("")
                    .to_string()
            };
            let categories: Vec<String> = field("categories")
                .split(',')
                .filter(|c| !c.is_empty())
                .map(str::to_string)
                .collect();
            let expires = field("expires");
            json!({
                "profile": slug,
                "user_id": user,
                "role": field("role"),
                "categories": categories,
                "expires_at": if expires.is_empty() { Value::Null } else { json!(expires) },
                "ended_at": ownhealth_core::pyjson::pydantic_datetime_utc(&ts),
            })
        })
        .collect())
}

/// The person takes over their own profile: it is linked to their login and they become owner.
///
/// A child past the age of majority on `on` takes it over whole: the guardians' grants end, each
/// written to the audit log as a `grant_change` of hers so she sees who had access and can give it
/// back, and both sensitive genome switches start off until she turns them on. Otherwise (a minor,
/// an adult relative) guardian and caregiver grants stay until the new owner changes them.
pub async fn claim_profile(
    conn: &mut PgConnection,
    profile_id: Uuid,
    user_id: Uuid,
    granted_by: Option<Uuid>,
    on: NaiveDate,
) -> AuthResult<()> {
    let n = sqlx::query("update profile set user_id = $1 where id = $2 and user_id is null")
        .bind(user_id)
        .bind(profile_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    if n != 1 {
        return Err(AuthError::refused(
            "already_claimed",
            "That profile already belongs to a login.",
        ));
    }
    set_grant(conn, user_id, profile_id, "owner", None, granted_by, None).await?;
    let Some(profile) = get_profile(&mut *conn, profile_id).await? else {
        return Ok(());
    };
    if !at_majority(&profile, majority(&mut *conn, profile.household_id).await?, on) {
        return Ok(());
    }
    // A grant that had already expired gave no access: it goes without a word, and only live ones are
    // listed as hers to give back, each with the end date it had.
    type Ended = (Uuid, Vec<String>, Option<chrono::DateTime<chrono::Utc>>, bool);
    let ended: Vec<Ended> = sqlx::query_as(
        "delete from profile_grant where profile_id = $1 and role = 'guardian' and user_id <> $2 \
         returning user_id, categories, expires_at, (expires_at is null or expires_at > now())",
    )
    .bind(profile_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    set_genome_switches(&mut *conn, profile_id, Some(false), Some(false)).await?;
    // her results feed no relative's hints until she shares them herself (migration 1111)
    sqlx::query("delete from family_share where source_profile_id = $1")
        .bind(profile_id)
        .execute(&mut *conn)
        .await?;
    let event = |action: &str, args: String| AuditEvent {
        actor_id: Some(user_id),
        tool: Some("claim_profile".into()),
        profile_id: Some(profile_id),
        args_summary: Some(args),
        ..AuditEvent::new("user", "ui", action)
    };
    write_audit(
        &mut *conn,
        &event("consent_change", "ui=False;agents=False;majority".into()),
    )
    .await?;
    for (guardian, mut categories, expires_at, live) in ended {
        if !live {
            continue;
        }
        categories.sort();
        let mut args = format!("majority;role=guardian;categories={}", categories.join(","));
        if let Some(at) = expires_at {
            args.push_str(&format!(
                ";expires={}",
                ownhealth_core::pyjson::pydantic_datetime_utc(&at)
            ));
        }
        write_audit(
            &mut *conn,
            &AuditEvent {
                resource_type: Some("user".into()),
                resource_ids: Some(vec![guardian.to_string()]),
                ..event("grant_change", args)
            },
        )
        .await?;
    }
    Ok(())
}

/// The household's founder: the login whose own profile is the household's `self`. Only they change
/// household settings.
pub async fn is_household_owner(conn: &mut PgConnection, household_id: Uuid, user_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from profile where household_id = $1 and user_id = $2 and relationship = 'self')",
    )
    .bind(household_id)
    .bind(user_id)
    .fetch_one(conn)
    .await?)
}

/// The ages a household may set as its age of majority.
pub const MAJORITY_RANGE: std::ops::RangeInclusive<i32> = 14..=21;

/// Store the household's age of majority.
pub async fn set_majority(conn: &mut PgConnection, household_id: Uuid, years: i32) -> Result<()> {
    sqlx::query(
        "insert into household_setting (household_id, key, value) values ($1, 'age_of_majority', $2) \
         on conflict (household_id, key) do update set value = excluded.value",
    )
    .bind(household_id)
    .bind(json!(years))
    .execute(conn)
    .await?;
    Ok(())
}

/// What a relative's profile can be to the household's founder (`profile.relationship`, besides the
/// founder's own `self`).
pub const RELATIONSHIPS: [&str; 5] = ["partner", "child", "parent", "sibling", "other"];

#[derive(Debug, Clone, Default)]
pub struct RelativeIn<'a> {
    pub household_id: Uuid,
    pub created_by: Uuid,
    pub display_name: &'a str,
    pub role: &'a str,
    pub relationship: Option<&'a str>,
    pub birth_date: Option<NaiveDate>,
    pub sex_at_birth: Option<&'a str>,
    pub country: Option<&'a str>,
    pub slug: Option<&'a str>,
}

/// A profile without a login (a child, a parent), managed by its creator as guardian.
///
/// Only guardian: a caregiver cannot manage, so a profile with only a caregiver grant would have
/// nobody to grant access, delete it or let its creator close their account.
pub async fn add_relative(conn: &mut PgConnection, r: &RelativeIn<'_>) -> AuthResult<(Uuid, String)> {
    if r.role != "guardian" {
        return Err(AuthError::refused(
            "bad_input",
            "The creator of a relative's profile is its guardian.",
        ));
    }
    let display_name = truncate_chars(r.display_name.trim(), 80);
    if display_name.is_empty() {
        return Err(AuthError::refused("bad_input", "A name is needed."));
    }
    // The creator's open account, held until this commits: a closure of it either waits and finds this
    // profile, or came first and this is refused. Else the profile would have a closed login as guardian.
    let open: Option<i32> =
        sqlx::query_scalar("select 1 from app_user where id = $1 and disabled_at is null for share")
            .bind(r.created_by)
            .fetch_optional(&mut *conn)
            .await?;
    if open.is_none() {
        return Err(Error::access_denied("login_closed", "This login is closed.").into());
    }
    let wanted = r.slug.filter(|s| !s.is_empty()).unwrap_or(display_name);
    let s = unique_slug(&mut *conn, r.household_id, wanted).await?;
    let pid = create_profile(
        &mut *conn,
        &ProfileIn {
            household_id: r.household_id,
            slug: s.clone(),
            display_name: display_name.into(),
            relationship: r.relationship.map(str::to_string),
            birth_date: r.birth_date,
            sex_at_birth: r.sex_at_birth.map(str::to_string),
            country: r.country.map(str::to_string),
            user_id: None,
            unit_pref: None,
        },
    )
    .await?;
    set_grant(conn, r.created_by, pid, r.role, None, Some(r.created_by), None).await?;
    Ok((pid, s))
}

/// A profile's name, birth date, sex at birth and country as a person typed them.
#[derive(Debug, Clone, PartialEq, Eq, Default, sqlx::FromRow)]
pub struct Identity {
    pub display_name: String,
    pub birth_date: Option<NaiveDate>,
    pub sex_at_birth: Option<String>,
    pub country: Option<String>,
}

impl Identity {
    /// The fields that differ from `before`, in a fixed order, each with its part of the audit row: the
    /// name and the birth date only as `<field>=changed` (a hash of a date or a name is found again by
    /// trying every value, and the audit row outlives the profile), the two codes as `<field>=<old>><new>`,
    /// `-` for none.
    pub fn changes(&self, before: &Identity) -> Vec<(&'static str, String)> {
        let plain = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".to_string());
        let mut out = Vec::new();
        if self.display_name != before.display_name {
            out.push(("display_name", "display_name=changed".to_string()));
        }
        if self.birth_date != before.birth_date {
            out.push(("birth_date", "birth_date=changed".to_string()));
        }
        if self.sex_at_birth != before.sex_at_birth {
            out.push((
                "sex_at_birth",
                format!(
                    "sex_at_birth={}>{}",
                    plain(&before.sex_at_birth),
                    plain(&self.sex_at_birth)
                ),
            ));
        }
        if self.country != before.country {
            out.push((
                "country",
                format!("country={}>{}", plain(&before.country), plain(&self.country)),
            ));
        }
        out
    }
}

/// A person corrected the name of their own profile: the name of their login follows while it is still
/// the old name, and for the household founder (`is_founder`, profile relationship `self`), so does the
/// household's name (setup names the household after its founder when no household name is typed). A
/// login or household named otherwise keeps its name. Answers the audit parts of what moved,
/// `account_name=changed` and `household_name=changed`.
pub async fn follow_own_name(
    conn: &mut PgConnection,
    user_id: Uuid,
    household_id: Uuid,
    is_founder: bool,
    old: &str,
    new: &str,
) -> AuthResult<Vec<(&'static str, String)>> {
    let mut out = Vec::new();
    if old == new {
        return Ok(out);
    }
    let login = sqlx::query("update app_user set display_name = $3 where id = $1 and display_name = $2")
        .bind(user_id)
        .bind(old)
        .bind(new)
        .execute(&mut *conn)
        .await?;
    if login.rows_affected() > 0 {
        out.push(("account_name", "account_name=changed".to_string()));
    }
    if is_founder {
        let home = sqlx::query("update household set name = $3 where id = $1 and name = $2")
            .bind(household_id)
            .bind(old)
            .bind(new)
            .execute(&mut *conn)
            .await?;
        if home.rows_affected() > 0 {
            out.push(("household_name", "household_name=changed".to_string()));
        }
    }
    Ok(out)
}

/// Replace the name, birth date, sex at birth and country of a profile; the slug stays. Answers the
/// values it had (read under a row lock, so two corrections at once both see what the other wrote) and
/// the values it has now. Whoever calls it checks who may manage the profile.
///
/// Sex at birth and age pick the reference range that judges a lab result, so a change of either
/// queues a re-derivation of the profile's stored results (issue 518). The job runs after the
/// caller's transaction commits, and reads the corrected values.
pub async fn set_identity(
    conn: &mut PgConnection,
    profile_id: Uuid,
    new: &Identity,
) -> AuthResult<(Identity, Identity)> {
    let display_name = truncate_chars(new.display_name.trim(), 80);
    if display_name.is_empty() {
        return Err(AuthError::refused("bad_input", "A name is needed."));
    }
    let after = Identity {
        display_name: display_name.to_string(),
        ..new.clone()
    };
    let before: Option<Identity> =
        if ownhealth_core::access::lock_profile(&mut *conn, profile_id, ownhealth_core::access::ProfileLock::Update)
            .await?
            .is_some()
        {
            sqlx::query_as("select display_name, birth_date, sex_at_birth, country from profile where id = $1")
                .bind(profile_id)
                .fetch_optional(&mut *conn)
                .await?
        } else {
            None
        };
    let Some(before) = before else {
        return Err(AuthError::refused("unknown", "No such profile."));
    };
    sqlx::query("update profile set display_name = $2, birth_date = $3, sex_at_birth = $4, country = $5 where id = $1")
        .bind(profile_id)
        .bind(&after.display_name)
        .bind(after.birth_date)
        .bind(&after.sex_at_birth)
        .bind(&after.country)
        .execute(&mut *conn)
        .await?;
    if (before.birth_date, &before.sex_at_birth) != (after.birth_date, &after.sex_at_birth) {
        ownhealth_core::jobs::enqueue_after_commit(
            &mut *conn,
            "normalize.rederive",
            &serde_json::json!({"profile_id": profile_id.to_string()}),
            &format!("normalize.rederive:identity:{profile_id}"),
        )
        .await?;
    }
    Ok((before, after))
}

// ------------------------------------------------------------------- deletion ----

/// Every column that names a blob by its sha256, with the condition that picks the rows profile `$1`
/// owns: the one list of `ownhealth_core::blobs`, which also says who holds a file
/// (`blobs::holders`). A blob is collected from a deleted profile's rows and deleted only when no live row
/// or job still names it. `tests/blob_columns_mirror.rs` fails when the schema has a blob column missing
/// there and in [`HOUSEHOLD_BLOB_COLUMNS`].
pub use ownhealth_core::blobs::BLOB_COLUMNS;

/// The condition of `table` in [`BLOB_COLUMNS`].
fn owned(table: &str) -> &'static str {
    BLOB_COLUMNS
        .iter()
        .find(|c| c.table == table)
        .map_or("false", |c| c.owned)
}

/// The job that retries removing the files a profile delete could not remove at once.
pub use ownhealth_core::blobs::UNLINK_JOB;
/// Blob columns that never belong to one profile, so a profile delete leaves them alone. None yet.
pub const HOUSEHOLD_BLOB_COLUMNS: &[(&str, &str)] = &[];
/// `profile_key` is not deleted but shredded (`keys::shred`), so a key write that races the delete
/// refuses instead of making a new key.
const KEEP: [&str; 4] = ["profile", "profile_grant", "audit_event", "profile_key"];

/// Every table with a profile_id column (other lanes add their own), minus the ones we keep.
async fn profile_tables(conn: &mut PgConnection) -> Result<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "select c.table_name::text from information_schema.columns c join information_schema.tables t \
         on t.table_schema = c.table_schema and t.table_name = c.table_name \
         where c.table_schema = current_schema() and c.column_name = 'profile_id' \
         and t.table_type = 'BASE TABLE' order by c.table_name",
    )
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().filter(|t| !KEEP.contains(&t.as_str())).collect())
}

async fn profile_blobs(conn: &mut PgConnection, profile_id: Uuid) -> Result<BTreeSet<Vec<u8>>> {
    let mut shas = BTreeSet::new();
    for c in BLOB_COLUMNS {
        let sql = format!(
            "select unnest(array[{}]) from {} where {}",
            c.columns.join(", "),
            c.table,
            c.owned
        );
        let rows: Vec<Option<Vec<u8>>> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
        shas.extend(rows.into_iter().flatten());
    }
    Ok(shas)
}

/// Once a document's move committed: the copies of its files stored for the profile it left, unless
/// a row of that profile still names the same bytes. A copy left behind would stay readable under the
/// old profile's key after the new profile is deleted. Each check and removal holds the removal claim
/// of that copy (`blobs::claim`), which waits for an upload of the same bytes to that profile, so an
/// upload in flight keeps its file. A backup that copies the files now may still show the document
/// under the profile it left: then nothing more goes and the answer says so, so the job runs again
/// after the copy instead of waiting for it. So does a plain copy that another transaction claims. The
/// move queues this as [`DROP_MOVED_JOB`].
pub async fn drop_moved_copies(conn: &mut PgConnection, blobs: &BlobStore, moved: Moved) -> Result<Dropped> {
    match moved.from {
        BlobOwner::Profile(_) => {}
        // a document that had no profile: its item key was shredded with the move, and its folder
        // holds only that document's files
        BlobOwner::Pending(item) => {
            let mut tx = conn.begin().await?;
            if !claim_folders(&mut tx).await? {
                return Ok(Dropped::BackupCopying);
            }
            let blobs = blobs.clone();
            let gone = tokio::task::spawn_blocking(move || blobs.forget_pending(item))
                .await
                .map_err(|e| Error::Other(anyhow::anyhow!("blob task failed: {e}")))??;
            tx.commit().await?;
            return Ok(Dropped::Gone(if gone { moved.shas.len() } else { 0 }));
        }
        BlobOwner::Reference => return Ok(Dropped::Gone(0)),
    }
    let mut gone = 0;
    for sha in &moved.shas {
        let mut tx = conn.begin().await?;
        let removal = match claim(&mut tx, moved.from, sha, ClaimMode::Remove).await? {
            Claimed::Remove(removal) => removal,
            _ => return Ok(Dropped::BackupCopying),
        };
        let unlinked = unlink_unheld(&mut tx, blobs, &removal).await?;
        tx.commit().await?;
        gone += usize::from(unlinked.gone);
        // nobody holds the bytes now, and another transaction claims the plain copy: run again for it
        if unlinked.plain_busy {
            return Ok(Dropped::PlainBusy);
        }
    }
    Ok(Dropped::Gone(gone))
}

/// What [`drop_moved_copies`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// Every copy nobody holds went: how many files.
    Gone(usize),
    /// A backup copies the files now: nothing more went, and the job runs again after the copy.
    BackupCopying,
    /// Nobody holds the bytes, but another transaction claims their plain copy: the job runs again.
    PlainBusy,
}

/// What `delete_profile` removed: rows per table (only tables with rows) and the blob hashes nobody
/// references any more, which the caller deletes after the transaction commits, with the profile's
/// folders of the folder inboxes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    pub household_id: Uuid,
    pub rows: Vec<(String, u64)>,
    pub blobs: Vec<String>,
    /// The queued retry of `blobs`, for the caller to trim after its own unlinks.
    pub unlink_job: Option<i64>,
    /// The household's folder inboxes, read before the delete: their folders may hold the profile's files.
    pub folders: Vec<FolderInbox>,
    /// The caller removes these sealed folders after commit. Their keys are shredded with the
    /// profile's mail and staged ancestor evidence.
    pub pending: Vec<Uuid>,
}

/// A folder inbox's settings, and whether it was the deleted profile's own (its root files were the
/// profile's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderInbox {
    pub config: Value,
    pub own: bool,
}

impl Deleted {
    pub fn rows_json(&self) -> Value {
        Value::Object(self.rows.iter().map(|(t, n)| (t.clone(), json!(n))).collect())
    }

    pub fn total_rows(&self) -> u64 {
        self.rows.iter().map(|(_, n)| n).sum()
    }
}

/// Hard delete every row of the profile (security-privacy.md 12).
///
/// The audit log keeps its events (ids only, no payloads). Tokens drop the profile; a token left with
/// no profile is deleted.
pub async fn delete_profile(conn: &mut PgConnection, profile_id: Uuid) -> AuthResult<Deleted> {
    // The delete removes the profile's shared links, placements and publications, and each of those
    // writes advances the household's history head (#305 review round 6), so the head comes first,
    // before the profile and its links.
    ownhealth_core::family::shared::lock_history_of_profile(&mut *conn, profile_id).await?;
    // Then the profile, and the consents and tokens that name it before its shared relatives: a token
    // refresh takes the consent before the token, and the closure of a login takes both before the
    // relatives it made. The updates near the end write these rows.
    let own = BTreeMap::from([(profile_id, RowMode::Update)]);
    lock_profiles(&mut *conn, &own, None).await?;
    for sql in [
        "select 1 from oauth_consent where $1 = any(profile_ids) or default_profile = $1 \
         or cardinality(profile_ids) = 0 order by id for update",
        "select 1 from api_token where $1 = any(profile_ids) or default_profile = $1 order by id for update",
    ] {
        sqlx::query(sql).bind(profile_id).execute(&mut *conn).await?;
    }
    let ancestors = ownhealth_core::family::ancestors::lock_profile_links_for_delete(&mut *conn, profile_id).await?;
    // The profile's files feed shared relatives through publications that go with it. Those
    // relatives resolve again from what is left, so their conflicts are checked as a file move or a
    // retraction checks them: a value the files settled may be in dispute again, and a dispute the
    // files caused may be over.
    let mut fed: Vec<Uuid> =
        sqlx::query_scalar("select distinct ancestor_id from family_publication where profile_id = $1")
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
    let candidates = profile_blobs(&mut *conn, profile_id).await?;
    // The credentials the profile's inboxes keep (a mailbox password, a Nightscout token) and the PDF
    // passwords of the sender rules that file mail to it, as removing the inbox does: the source and
    // sender rows go with the profile, and `secret` would keep the sealed values with nothing naming them.
    let secrets: Vec<Uuid> = sqlx::query_scalar(
        "select secret_id from source where profile_id = $1 and secret_id is not null union \
         select pr.secret_id from pdf_password_rule pr join sender_rule r on r.id = pr.sender_rule_id \
         where r.profile_id = $1 or r.source_id in (select id from source where profile_id = $1)",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    // A household inbox stays, and so do its items, but the bytes it filed to the profile are the
    // profile's. A scanner folder item names the person's short name and file name, and the file itself
    // goes, so the item goes. A mailbox or Paperless item keeps only its message or document id, so the
    // next poll does not import it again into another profile. This runs before the documents and the
    // released mail go, since the conditions read them. The held mail is picked first: a message released
    // with nothing to import is found through its item, which the update below detaches.
    let mail: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(format!(
        "select id from quarantine_item where {}",
        owned("quarantine_item")
    )))
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    let items = owned("source_item");
    sqlx::query(AssertSqlSafe(format!(
        "delete from source_item where source_id in (select id from source where kind = 'folder') and ({items})"
    )))
    .bind(profile_id)
    .execute(&mut *conn)
    .await?;
    // The item forgets the profile too, or the delete of every profile_id row below would take it.
    sqlx::query(AssertSqlSafe(format!(
        "update source_item set blob_sha256 = null, profile_id = null \
         where (blob_sha256 is not null or profile_id is not null) and ({items})"
    )))
    .bind(profile_id)
    .execute(&mut *conn)
    .await?;
    // Mail held on the profile's own mailbox (`quarantine_item.source_id` is set null when the source
    // goes, which would keep the message and its raw blob), and mail released into the profile.
    let held = sqlx::query("delete from quarantine_item where id = any($1)")
        .bind(&mail)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    // An adopted evidence row belongs to the shared ancestor. Only unadopted uploads use this
    // staging profile. The delete returns their key IDs before the profile cascade can remove them.
    let staged: Vec<Uuid> =
        sqlx::query_scalar("delete from family_ancestor_document where staged_profile_id = $1 returning id")
            .bind(profile_id)
            .fetch_all(&mut *conn)
            .await?;
    let staged_count = staged.len() as u64;
    let mut pending = mail;
    pending.extend(staged);
    keys::shred_pending(&mut *conn, &pending).await.map_err(Error::from)?;
    // A Paperless tag rule that files to the profile goes; the household inbox keeps its other rules. The
    // settings route takes any id form `Uuid::parse_str` reads (hyphens or not, braces, a URN), so the
    // value is compared without those; a value that is no id at all stays and never stops the delete.
    sqlx::query(
        "update source set config = jsonb_set(config, '{profile_by_tag}', coalesce((select jsonb_object_agg(k, v) \
         from jsonb_each(config->'profile_by_tag') e(k, v) \
         where regexp_replace(lower(v #>> '{}'), '^urn:uuid:|[{}-]', '', 'g') is distinct from $1), '{}'::jsonb)) \
         where jsonb_typeof(config->'profile_by_tag') = 'object' \
         and exists (select 1 from jsonb_each(config->'profile_by_tag') e(k, v) \
         where regexp_replace(lower(v #>> '{}'), '^urn:uuid:|[{}-]', '', 'g') = $1)",
    )
    .bind(profile_id.simple().to_string())
    .execute(&mut *conn)
    .await?;
    let household_id: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(profile_id)
        .fetch_one(&mut *conn)
        .await?;
    // The folder inboxes whose folders hold the profile's files: the caller removes them after the commit.
    let folders: Vec<(Value, bool)> = sqlx::query_as(
        "select s.config, coalesce(s.profile_id = $1, false) from source s join profile p \
         on p.household_id = s.household_id where p.id = $1 and s.kind = 'folder' order by s.created_at",
    )
    .bind(profile_id)
    .fetch_all(&mut *conn)
    .await?;
    // candidate_row -> observation -> src -> candidate_row is a cycle: cut it first.
    sqlx::query(
        "update candidate_row set observation_id = null where observation_id in \
         (select id from observation where profile_id = $1) or extraction_run_id in \
         (select r.id from extraction_run r join document d on d.id = r.document_id where d.profile_id = $1)",
    )
    .bind(profile_id)
    .execute(&mut *conn)
    .await?;
    let mut todo = profile_tables(&mut *conn).await?;
    let mut counts: Vec<(String, u64)> = vec![
        ("quarantine_item".into(), held),
        ("family_ancestor_document".into(), staged_count),
    ];
    while !todo.is_empty() {
        let mut failed = Vec::new();
        for table in &todo {
            let mut sp = (*conn).begin().await?;
            let res = sqlx::query(AssertSqlSafe(format!("delete from \"{table}\" where profile_id = $1")))
                .bind(profile_id)
                .execute(&mut *sp)
                .await;
            match res {
                Ok(r) => {
                    sp.commit().await?;
                    counts.push((table.clone(), r.rows_affected()));
                }
                Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23503") => {
                    // a foreign key from a table not deleted yet
                    sp.rollback().await?;
                    failed.push(table.clone());
                }
                Err(e) => return Err(e.into()),
            }
        }
        if failed.len() == todo.len() {
            let list: Vec<String> = failed.iter().map(|t| format!("'{t}'")).collect();
            return Err(AuthError::refused(
                "delete_blocked",
                format!("Rows in [{}] are still referenced.", list.join(", ")),
            ));
        }
        todo = failed;
    }
    sqlx::query(
        "update api_token set profile_ids = array_remove(profile_ids, $1), \
         default_profile = case when default_profile = $1 then (array_remove(profile_ids, $1))[1] \
         else default_profile end where $1 = any(profile_ids) or default_profile = $1",
    )
    .bind(profile_id)
    .execute(&mut *conn)
    .await?;
    let tokens = sqlx::query("delete from api_token where cardinality(profile_ids) = 0")
        .execute(&mut *conn)
        .await?
        .rows_affected();
    counts.push(("api_token".into(), tokens));
    // OAuth consents drop the profile the same way, so a refresh never reissues it; a consent left with
    // no profile is revoked with whatever it issued.
    sqlx::query(
        "update oauth_consent set profile_ids = array_remove(profile_ids, $1), \
         default_profile = case when default_profile = $1 then (array_remove(profile_ids, $1))[1] \
         else default_profile end where $1 = any(profile_ids) or default_profile = $1",
    )
    .bind(profile_id)
    .execute(&mut *conn)
    .await?;
    let emptied: Vec<Uuid> = sqlx::query_scalar(
        "update oauth_consent set revoked_at = coalesce(revoked_at, now()) \
         where cardinality(profile_ids) = 0 returning id",
    )
    .fetch_all(&mut *conn)
    .await?;
    if !emptied.is_empty() {
        sqlx::query("update api_token set revoked_at = now() where consent_id = any($1) and revoked_at is null")
            .bind(&emptied)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "update oauth_refresh_token set revoked_at = now() where consent_id = any($1) and revoked_at is null",
        )
        .bind(&emptied)
        .execute(&mut *conn)
        .await?;
    }
    let sealed = sqlx::query("delete from secret where id = any($1)")
        .bind(&secrets)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    counts.push(("secret".into(), sealed));
    // The key is shredded, not deleted, in this transaction: a key write that races the delete then
    // refuses instead of making a new one. Keys a profile create left behind when it rolled back go too.
    // This comes after the profile's source rows went: a token refresh holds its source row while it
    // looks the key up on a connection of its own (`connector_oauth::access_token`), so the delete must
    // not hold this key row while it waits for that source row.
    let shredded = keys::shred(&mut *conn, profile_id).await.map_err(Error::from)?;
    counts.push(("profile_key".into(), shredded));
    keys::shred_orphans(&mut *conn).await.map_err(Error::from)?;
    sqlx::query("delete from profile where id = $1")
        .bind(profile_id)
        .execute(&mut *conn)
        .await?;
    ownhealth_core::family::ancestors::prune_links(&mut *conn, &ancestors, household_id).await?;
    fed.extend(&ancestors);
    fed.sort();
    fed.dedup();
    ownhealth_core::family::intake::flag_conflicts(&mut *conn, household_id, &fed).await?;
    let mut orphans = Vec::new();
    for sha in candidates {
        let sha = hex::encode(sha);
        if !holders(&mut *conn, None, &sha).await?.any {
            orphans.push(sha);
        }
    }
    orphans.sort();
    // The retry of a file the caller cannot remove after the commit (a busy or read-only disk), and of
    // the profile's sealed folder, queued here so it commits with the rows: a crash between the commit
    // and the unlinks leaves the job. Queued even with no plain file to remove, for the folder. The
    // caller trims it to the files that stuck, or drops it when none did and the folder went.
    let unlink_job = enqueue(
        &mut *conn,
        UNLINK_JOB,
        // The household owns the review item. The existing "mail" key lists pending blob owners.
        &json!({"household_id": household_id, "profile_id": profile_id, "blobs": orphans, "mail": pending}),
        EnqueueOptions {
            run_after: Some(chrono::Utc::now() + chrono::Duration::seconds(60)),
            ..EnqueueOptions::default()
        },
    )
    .await?;
    Ok(Deleted {
        household_id,
        unlink_job,
        rows: counts.into_iter().filter(|(_, n)| *n > 0).collect(),
        blobs: orphans,
        folders: folders
            .into_iter()
            .map(|(config, own)| FolderInbox { config, own })
            .collect(),
        pending,
    })
}

async fn unlink_job(ctx: JobContext, job: Job) -> HandlerResult {
    let shas: Vec<String> = job
        .payload
        .get("blobs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    // the profile's sealed files: its key went with its rows, so they no longer open, and they go here
    let profile = job
        .payload
        .get("profile_id")
        .and_then(Value::as_str)
        .and_then(|p| Uuid::parse_str(p).ok());
    let owner = profile.map_or(BlobOwner::Reference, BlobOwner::Profile);
    // Pending folders whose keys went with the profile.
    let pending: Vec<Uuid> = job
        .payload
        .get("mail")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter_map(|m| Uuid::parse_str(m).ok())
                .collect()
        })
        .unwrap_or_default();
    let mut conn = ctx.pool.acquire().await?;
    let (mut removed, mut failed) = (0i32, 0usize);
    // the profile's key out of the keyring file: the delete did it at once, unless that failed
    if let Err(e) = ownhealth_core::keyfile::rewrite(&mut conn, &ctx.settings).await {
        tracing::warn!(error = %e, "rewriting the keyring after a profile delete failed again");
        failed += 1;
    }
    // a backup that copies the files now may still name every file of the profile: run again after its
    // copy, without holding a worker while it copies
    let mut tx = conn.begin().await?;
    if !claim_folders(&mut tx).await? {
        return Err(backup_copying());
    }
    if let Some(p) = profile
        && let Err(e) = ctx.blobs.forget_profile(p)
    {
        tracing::warn!(error = %e, "removing a deleted profile's sealed files failed again");
        failed += 1;
    }
    for item in pending {
        if let Err(e) = ctx.blobs.forget_pending(item) {
            tracing::warn!(error = %e, "removing a deleted pending blob folder failed again");
            failed += 1;
        }
    }
    // any file a process that still held a key landed after its folder went; a folder that is not
    // this delete's and cannot go is left to the periodic sweep, so it does not fail this job
    if let Err(e) = ctx.blobs.sweep_unkeyed(&mut tx).await {
        tracing::warn!(error = %e, "removing sealed folders whose key is gone failed; the sweep tries again");
    }
    let mut plain_busy = false;
    for sha in &shas {
        if ownhealth_core::blobs::sha256_hex(sha).is_err() {
            continue;
        }
        // the deleted profile's copy, and the plain copy unless a writer of any owner claims the same
        // bytes now; the holders are read under that claim
        let removal = match claim(&mut tx, owner, sha, ClaimMode::RemoveForgotten).await? {
            Claimed::Remove(removal) => removal,
            _ => return Err(backup_copying()),
        };
        // Another writer or removal holds the plain copy's claim: it stays for now. That writer may roll
        // back and that removal may have seen a row that is gone, so this job runs again for it.
        match unlink_unheld(&mut tx, &ctx.blobs, &removal).await {
            Ok(unlinked) => {
                removed += i32::from(unlinked.gone);
                plain_busy |= unlinked.plain_busy;
            }
            Err(e) => {
                tracing::warn!(error = %e, "blob delete failed again");
                failed += 1;
            }
        }
    }
    tx.commit().await?;
    if removed > 0 {
        write_audit(
            &mut conn,
            &AuditEvent {
                resource_type: Some("blob".into()),
                rows_out: Some(removed),
                args_summary: Some(format!("blobs={removed}")),
                ..AuditEvent::new("system", "job", "purge")
            },
        )
        .await?;
    }
    if failed > 0 {
        return Err(JobError::retry(format!(
            "{failed} files, folders or keyring entries could not be removed yet"
        )));
    }
    if plain_busy {
        return Err(plain_claimed());
    }
    Ok(Some(json!({"removed": removed})))
}

/// [`DROP_MOVED_JOB`]: the copies a moved document left under the profile it left. A failure waits for
/// the next attempt; each step is safe to repeat.
async fn drop_moved_job(ctx: JobContext, job: Job) -> HandlerResult {
    let from = match job.payload.get("pending_id") {
        Some(_) => BlobOwner::Pending(job.uuid("pending_id")?),
        None => BlobOwner::Profile(job.uuid("profile_id")?),
    };
    let shas: Vec<String> = job
        .payload
        .get("blobs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let mut conn = ctx.pool.acquire().await?;
    let moved = Moved { from, shas };
    match drop_moved_copies(&mut conn, &ctx.blobs, moved).await {
        Ok(Dropped::Gone(removed)) => Ok(Some(json!({"removed": removed}))),
        Ok(Dropped::BackupCopying) => Err(backup_copying()),
        Ok(Dropped::PlainBusy) => Err(plain_claimed()),
        Err(e) => {
            tracing::warn!(error = %e, "removing a moved document's old copies failed");
            Err(JobError::retry(
                "the old copies of a moved document could not be removed yet",
            ))
        }
    }
}

/// [`REMOVE_UPLOAD_JOB`]: the copy of an upload whose reference a caller released (a duplicate arrival,
/// a FIT import, an old push body), named as `blob`; and [`HOLD_JOB`], a hold of a file whose time came
/// ([`ownhealth_core::blobs::Hold`]), named as `blob_sha256`. The job frees its dedupe key and ends its own hold as it starts, so a release after
/// this point queues the next pass. While a backup copies the files it runs again later, holding no
/// worker meanwhile; a failure waits for the next attempt. The removal reads the holders again each time.
async fn remove_upload_job(ctx: JobContext, job: Job) -> HandlerResult {
    let profile = job.uuid("profile_id")?;
    let named = job.str("blob").or_else(|| job.str("blob_sha256"));
    let Some(sha) = named.filter(|s| !s.is_empty()).map(str::to_string) else {
        return Err(JobError::permanent("the job names no file"));
    };
    let mut conn = ctx.pool.acquire().await?;
    // a transaction that holds nothing else: the removal claim waits only for writers of the copy. While
    // a backup copies, the job keeps its dedupe key, so one removal per file waits in the queue.
    let removed = async {
        let mut tx = conn.begin().await?;
        let ran = remove_queued_upload(&mut tx, &ctx.blobs, job.id, profile, &sha).await?;
        tx.commit().await?;
        Ok::<_, Error>(ran)
    }
    .await;
    match removed {
        Ok(Removed::Done(removed)) => Ok(Some(json!({"removed": removed}))),
        Ok(Removed::BackupCopying) => Err(backup_copying()),
        Ok(Removed::PlainBusy) => Err(plain_claimed()),
        Err(e) => {
            tracing::warn!(error = %e, "removing an upload's copy failed");
            Err(JobError::retry("an upload's copy could not be removed yet"))
        }
    }
}

/// A removal job's answer while a backup copies the files: it runs again later without spending an
/// attempt, and no worker waits for the copy meanwhile.
fn backup_copying() -> JobError {
    JobError {
        waits: true,
        ..JobError::retry("a backup is copying the files; the removal runs again after it")
    }
}

/// A removal job's answer while another transaction claims the plain copy it found unheld: a writer that
/// may roll back, or a removal that saw a row now gone. It runs again later, without spending an
/// attempt, so the plain copy is never left behind.
fn plain_claimed() -> JobError {
    JobError {
        waits: true,
        ..JobError::retry("another transaction claims the plain copy; the removal runs again after it")
    }
}

pub fn register() {
    ownhealth_core::documents::import_transfer::register_cleanup();
    register_handler(UNLINK_JOB, |ctx, job| Box::pin(unlink_job(ctx, job)));
    register_handler(DROP_MOVED_JOB, |ctx, job| Box::pin(drop_moved_job(ctx, job)));
    register_handler(REMOVE_UPLOAD_JOB, |ctx, job| Box::pin(remove_upload_job(ctx, job)));
    register_handler(HOLD_JOB, |ctx, job| Box::pin(remove_upload_job(ctx, job)));
}

/// Slugs of profiles nobody else could manage once this login closes (no other owner or guardian;
/// the user's own profile becomes unclaimed, so a guardian could take over). By the clock, not the
/// transaction's start: a closure may have waited for a profile while the other manager's grant ended.
pub async fn orphaned_profiles(
    conn: &mut PgConnection,
    user_id: Uuid,
    except_profile: Option<Uuid>,
) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "select p.slug from profile_grant g join profile p on p.id = g.profile_id where g.user_id = $1 \
         and p.id is distinct from $2 and not exists \
         (select 1 from profile_grant o where o.profile_id = g.profile_id and o.user_id <> $1 \
         and o.role in ('owner', 'guardian') and (o.expires_at is null or o.expires_at > clock_timestamp())) \
         order by p.slug",
    )
    .bind(user_id)
    .bind(except_profile)
    .fetch_all(conn)
    .await?)
}

/// Close a login. Reviewed facts keep pointing at the user id (clinical rows are immutable), so the
/// user row stays, disabled and renamed; every way in (passkeys, sessions, tokens, codes, OIDC link,
/// password, grants) is removed and their own profile becomes unclaimed. A token that sent a proposal
/// stays too, revoked and renamed, because the proposal points at it. On a profile they were the last
/// owner of, break-glass ends: open requests are cancelled or revoked and contacts removed.
///
/// Refused while a profile would be left with nobody to manage it: delete it or grant someone first.
pub async fn delete_account(conn: &mut PgConnection, user_id: Uuid) -> AuthResult<Value> {
    for _ in 0..MAX_LOCK_ATTEMPTS {
        // a savepoint: its rollback lets go of the locks, so the next attempt takes them in order again
        let mut attempt = conn.begin().await?;
        if let Some(closed) = close_login(&mut attempt, user_id).await? {
            attempt.commit().await?;
            return Ok(closed);
        }
        attempt.rollback().await?;
    }
    Err(Error::Lifecycle("the profiles this login reaches changed repeatedly; try again".into()).into())
}

/// One attempt of [`delete_account`]; None when the login was given a profile this attempt did not lock.
async fn close_login(conn: &mut PgConnection, user_id: Uuid) -> AuthResult<Option<Value>> {
    // Every profile the login reaches, locked before asking who else manages it, as a grant change locks
    // it: another manager's closure, or the removal of their grant, commits before this check or waits
    // and sees this closure. First of all locks, in id order (step 1 of `lock_set`).
    let reached: Vec<Uuid> = sqlx::query_scalar("select profile_id from profile_grant where user_id = $1")
        .bind(user_id)
        .fetch_all(&mut *conn)
        .await?;
    let mut reached: BTreeMap<Uuid, RowMode> = reached.into_iter().map(|id| (id, RowMode::NoKeyUpdate)).collect();
    // Their own profile changes its key near the end (`profile.user_id`), so it is locked for that now: an app
    // that gets a token holds the key while it waits for its consent, which this closure takes before then.
    let own: Vec<Uuid> = sqlx::query_scalar("select id from profile where user_id = $1")
        .bind(user_id)
        .fetch_all(&mut *conn)
        .await?;
    reached.extend(own.into_iter().map(|id| (id, RowMode::Update)));
    lock_profiles(&mut *conn, &reached, None).await?;
    let orphaned = orphaned_profiles(&mut *conn, user_id, None).await?;
    if !orphaned.is_empty() {
        return Err(last_manager(orphaned));
    }
    // Break-glass on a profile this login is the last owner of would run on with nobody told and nobody
    // able to stop it (cancel, revoke and contacts need an owner). It ends here, as removing each
    // contact would end it: open requests cancelled or revoked, contacts removed.
    let last_owned: Vec<Uuid> = sqlx::query_scalar(
        "select g.profile_id from profile_grant g where g.user_id = $1 and g.role = 'owner' \
         and not g.break_glass and not exists (select 1 from profile_grant o where o.profile_id = g.profile_id \
         and o.user_id <> $1 and o.role = 'owner' and not o.break_glass \
         and (o.expires_at is null or o.expires_at > clock_timestamp())) order by g.profile_id",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for sql in [
        // The challenge before the passkey, as confirming with a passkey takes them.
        "delete from auth_challenge where user_id = $1",
        "delete from passkey where user_id = $1",
        "delete from recovery_code where user_id = $1",
        // The consents before the tokens issued under them, as a token refresh takes them. Revoked, so a
        // refresh that waited here issues nothing for a closed login.
        "select 1 from oauth_consent where user_id = $1 order by id for update",
        "update oauth_consent set revoked_at = now() where user_id = $1 and revoked_at is null",
        // In id order, as the deletion of a profile they name takes them.
        "select 1 from api_token where user_id = $1 order by id for update",
        // A proposal keeps the token that sent it, so the review history stays whole: that token stays as
        // the account does, revoked and without its label. The others go.
        "update api_token set revoked_at = coalesce(revoked_at, now()), label = 'Deleted user' where user_id = $1 \
         and id in (select proposed_by_token from review_item where proposed_by_token is not null)",
        "delete from api_token where user_id = $1 \
         and id not in (select proposed_by_token from review_item where proposed_by_token is not null)",
        "update user_session set revoked_at = now() where user_id = $1 and revoked_at is null",
        // The account, before the contacts: naming a contact holds the owner's open account FOR SHARE
        // until it commits, so a contact named now is either visible to the delete below or refused.
        "select 1 from app_user where id = $1 for no key update",
    ] {
        sqlx::query(sql).bind(user_id).execute(&mut *conn).await?;
    }
    // Giving someone a grant, or adding a relative, holds their open account FOR SHARE, so no grant
    // arrives from here on. One that arrived since the first read is on a profile this attempt did not
    // check under its lock: start over.
    let now: Vec<Uuid> = sqlx::query_scalar("select profile_id from profile_grant where user_id = $1")
        .bind(user_id)
        .fetch_all(&mut *conn)
        .await?;
    if now.iter().any(|id| !reached.contains_key(id)) {
        return Ok(None);
    }
    sqlx::query("delete from profile_grant where user_id = $1")
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    // Break-glass ends before the profile and the account change their keys (`profile.user_id`,
    // `app_user.oidc_subject`): a request holds its contact and then reads both keys (FOR KEY SHARE, as
    // its foreign keys and its owner notice do), and `settle` holds a request the same way, so locking
    // the contacts and requests after those key updates would wait on a transaction that waits on us.
    for profile in last_owned {
        // contact rows first, then their requests: the order `remove_contact` and `request` lock in
        let contacts: Vec<Uuid> = sqlx::query_scalar(
            "with gone as (delete from break_glass_contact where profile_id = $1 returning contact_user_id) \
             select contact_user_id from gone union select contact_user_id from break_glass_request \
             where profile_id = $1 and status in ('requested', 'active') order by 1",
        )
        .bind(profile)
        .fetch_all(&mut *conn)
        .await?;
        for contact in contacts {
            ownhealth_core::break_glass::end_open(&mut *conn, profile, contact, user_id).await?;
        }
    }
    for sql in [
        "update profile set user_id = null where user_id = $1",
        "update app_user set disabled_at = now(), display_name = 'Deleted user', oidc_subject = null, \
         password_hash = null where id = $1",
    ] {
        sqlx::query(sql).bind(user_id).execute(&mut *conn).await?;
    }
    // The creator administers the ACL. Closing that login retires the grants while leaving
    // descendants' links and the ancestor's history intact. The closed user's own grants also end.
    let ancestors: Vec<Uuid> = sqlx::query_scalar(
        "select id from family_ancestor where created_by = $1
         union select ancestor_id from family_ancestor_editor where user_id = $1",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    ownhealth_core::family::ancestors::lock(conn, &ancestors).await?;
    sqlx::query(
        "delete from family_ancestor_editor e using family_ancestor a
         where a.id = e.ancestor_id and a.id = any($2)
           and (a.created_by = $1 or e.user_id = $1)",
    )
    .bind(user_id)
    .bind(&ancestors)
    .execute(&mut *conn)
    .await?;
    Ok(Some(json!({"user_id": user_id, "disabled": true})))
}

/// 409 `last_manager` with the stranded profiles.
pub fn last_manager(profiles: Vec<String>) -> AuthError {
    AuthError::refused(
        "last_manager",
        "Nobody else can reach these profiles. Delete them or grant someone access first.",
    )
    .with("profiles", json!(profiles))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slugify("Lucía Rivera"), "lucia");
        assert_eq!(slugify("Mateo Rivera"), "mateo");
        assert_eq!(slugify("  "), "person");
        assert_eq!(slugify("Me"), "person");
        assert_eq!(slugify("José-María Ortega"), "jose-maria");
        assert_eq!(slugify("O'Brien"), "o-brien");
        assert_eq!(slugify("_x_"), "x");
        assert_eq!(slugify("Ñandú"), "nandu");
        assert!(is_slug("carmen") && !is_slug("Carmen") && !is_slug("-x") && !is_slug(""));
    }
}
