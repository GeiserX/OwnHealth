//! People and logins (`auth/household.py`): first-run owner, invites, relatives without a login,
//! claiming, deletion.
//!
//! Who manages a profile (grants, locks, sensitive switches, export, deletion): its `owner`; while
//! nobody has claimed the profile (`profile.user_id is null`: a child, an elderly parent), a
//! `guardian`. A `caregiver` reads and imports but never manages; it may only invite the person to
//! claim their own profile.

use std::collections::BTreeSet;

use chrono::NaiveDate;
use ownhealth_core::access::{
    Permission, Profile, ProfileIn, create_household, create_profile, get_profile, majority, set_genome_switches,
    set_grant,
};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::{BlobOwner, BlobStore, removal_lock, sha256_hex_to_bytes};
use ownhealth_core::documents::{DROP_MOVED_JOB, Moved, lock_blob};
use ownhealth_core::jobs::{EnqueueOptions, HandlerResult, Job, JobContext, JobError, enqueue, register_handler};
use ownhealth_core::{Error, Result};
use ownhealth_core::{instance, keys};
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
    perm.role == "owner" || (perm.role == "guardian" && perm.profile.user_id.is_none())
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
    let owner = found_household(&mut *conn, o, None).await?;
    // the person who set the instance up runs it, until they hand that on
    instance::set_operator(conn, Some(owner.user_id)).await?;
    Ok(owner)
}

/// A new household with its first login and that person's own profile, as owner: no other login,
/// no other profile, no grant to anyone else. First run and household enrollment both make one.
/// `login_tag`: the tag a household founded through a link signs in with (none at first run).
async fn found_household(conn: &mut PgConnection, o: &OwnerIn<'_>, login_tag: Option<&str>) -> AuthResult<Owner> {
    let display_name = truncate_chars(o.display_name.trim(), 80);
    if display_name.is_empty() {
        return Err(AuthError::refused("bad_input", "A name is needed."));
    }
    let hh_name = truncate_chars(o.household_name.trim(), 80);
    let h = create_household(&mut *conn, if hh_name.is_empty() { display_name } else { hh_name }).await?;
    if let Some(tag) = login_tag {
        sqlx::query("update household set login_tag = $2 where id = $1")
            .bind(h)
            .bind(tag)
            .execute(&mut *conn)
            .await?;
    }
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

// -------------------------------------------------------- household enrollment ----

/// The `auth_challenge` purpose of a household enrollment link.
pub const HOUSEHOLD_ENROLL: &str = "household_enroll";
pub const HOUSEHOLD_ENROLL_TTL_DAYS: i64 = 7;

/// The instance's operator ([`ownhealth_core::instance`]): the login recorded as running the server.
/// Only they issue household enrollment links. None when nobody holds the role.
pub async fn instance_operator(conn: &mut PgConnection) -> Result<Option<Uuid>> {
    instance::operator(conn).await
}

pub async fn is_instance_operator(conn: &mut PgConnection, user_id: Uuid) -> Result<bool> {
    instance::is_operator(conn, user_id).await
}

fn not_operator() -> AuthError {
    AuthError::refused(
        "operator_only",
        "Only the person who runs this server can invite another household.",
    )
}

/// One open household enrollment link, as the operator sees it (never its code).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct OpenEnrollment {
    pub id: Uuid,
    pub display_name: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// A single-use link, valid 7 days, that lets one person found a household of their own on this
/// instance. It creates nothing until it is redeemed; `display_name` is only the name the link
/// suggests. Only the instance's operator issues one, and it works only while they still are.
pub async fn issue_household_enrollment(
    conn: &mut PgConnection,
    operator: Uuid,
    display_name: &str,
    locale: &str,
) -> AuthResult<(Uuid, String)> {
    let mut tx = conn.begin().await?;
    if instance::lock_authority(&mut tx).await?.operator != Some(operator) {
        return Err(not_operator());
    }
    let display_name = truncate_chars(display_name.trim(), 80);
    if display_name.is_empty() {
        return Err(AuthError::refused("bad_input", "A name is needed."));
    }
    let code = crate::token_urlsafe(24);
    let mut data = Map::new();
    data.insert("issued_by".into(), json!(operator.to_string()));
    data.insert("display_name".into(), json!(display_name));
    data.insert("locale".into(), json!(locale_or_es(locale)));
    let id = challenges::issue(
        &mut tx,
        HOUSEHOLD_ENROLL,
        &sha256(&code),
        Issue {
            data,
            ttl_seconds: HOUSEHOLD_ENROLL_TTL_DAYS * 86_400,
            ..Issue::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok((id, code))
}

/// The operator's open household enrollment links, newest first.
pub async fn open_household_enrollments(conn: &mut PgConnection, operator: Uuid) -> AuthResult<Vec<OpenEnrollment>> {
    if !is_instance_operator(&mut *conn, operator).await? {
        return Err(not_operator());
    }
    Ok(sqlx::query_as(
        "select id, coalesce(data->>'display_name', '') as display_name, created_at, expires_at \
         from auth_challenge where purpose = $1 and used_at is null and expires_at > clock_timestamp() \
         and data->>'issued_by' = $2 order by created_at desc, id",
    )
    .bind(HOUSEHOLD_ENROLL)
    .bind(operator.to_string())
    .fetch_all(conn)
    .await?)
}

/// Cancel one of the operator's open household enrollment links; false when there is none with that id.
pub async fn cancel_household_enrollment(conn: &mut PgConnection, operator: Uuid, id: Uuid) -> AuthResult<bool> {
    if !is_instance_operator(&mut *conn, operator).await? {
        return Err(not_operator());
    }
    let n = sqlx::query(
        "delete from auth_challenge where id = $1 and purpose = $2 and used_at is null and data->>'issued_by' = $3",
    )
    .bind(id)
    .bind(HOUSEHOLD_ENROLL)
    .bind(operator.to_string())
    .execute(conn)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// A link that can be redeemed now: unused, not expired by the clock (not by the transaction's start),
/// and issued by the person who runs the server now.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveEnrollment {
    pub challenge: Challenge,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    /// The operator who issued it.
    pub issued_by: Uuid,
}

type LinkRow = (
    Uuid,
    String,
    Vec<u8>,
    Option<Uuid>,
    Option<Uuid>,
    Value,
    chrono::DateTime<chrono::Utc>,
    bool,
);

/// The one check every step of a link makes (the consent screen, the passkey ceremony, the redemption).
/// `lock`: hold the link row until the transaction ends (redemption).
async fn live_enrollment(conn: &mut PgConnection, code: &str, lock: bool) -> AuthResult<Option<LiveEnrollment>> {
    let sql = format!(
        "select id, purpose, challenge, user_id, session_id, data, expires_at, expires_at > clock_timestamp() \
         from auth_challenge where challenge = $1 and purpose = $2 and used_at is null{}",
        if lock { " for update" } else { "" }
    );
    let row: Option<LinkRow> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(&sha256(code)[..])
        .bind(HOUSEHOLD_ENROLL)
        .fetch_optional(&mut *conn)
        .await?;
    // the clock is read after the lock: a redemption that waited past the deadline is refused
    let Some((id, purpose, challenge, user_id, session_id, data, expires_at, live)) = row else {
        return Ok(None);
    };
    if !live {
        return Ok(None);
    }
    let data = match data {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let ch = Challenge {
        id,
        purpose,
        challenge,
        user_id,
        session_id,
        data,
    };
    let Some(issued_by) = ch.text("issued_by").and_then(|u| Uuid::parse_str(u).ok()) else {
        return Ok(None);
    };
    // the person who made it still runs the server, with a login that is still open
    let open: bool = sqlx::query_scalar("select exists (select 1 from app_user where id = $1 and disabled_at is null)")
        .bind(issued_by)
        .fetch_one(&mut *conn)
        .await?;
    if !open || !is_instance_operator(&mut *conn, issued_by).await? {
        return Ok(None);
    }
    Ok(Some(LiveEnrollment {
        challenge: ch,
        expires_at,
        issued_by,
    }))
}

/// The live link without using it up (the consent screen and the start of the passkey ceremony).
pub async fn peek_household_enrollment(conn: &mut PgConnection, code: &str) -> AuthResult<Option<LiveEnrollment>> {
    live_enrollment(conn, code, false).await
}

fn enrollment_invalid() -> AuthError {
    AuthError::refused("enrollment_invalid", "This link expired or was already used.")
}

/// A short random tag for a household founded through a link: its logins sign in as `name@tag`, so
/// no two households ever compare their people's names.
async fn new_login_tag(conn: &mut PgConnection) -> Result<String> {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    loop {
        let mut bytes = [0u8; 6];
        rand::fill(&mut bytes[..]);
        let tag: String = bytes
            .iter()
            .map(|b| ALPHABET[usize::from(*b) % ALPHABET.len()] as char)
            .collect();
        let taken: bool = sqlx::query_scalar("select exists (select 1 from household where login_tag = $1)")
            .bind(&tag)
            .fetch_one(&mut *conn)
            .await?;
        if !taken {
            return Ok(tag);
        }
    }
}

/// Redeem a household enrollment link: the link is used up, and a new household, its login, that
/// person's own profile (owner) and the profile's data key are made together. It runs in a
/// transaction of its own (a savepoint inside the caller's), so either everything exists or nothing
/// does. No grant, relative or link to the issuing household is made; the household's name is the
/// person's own unless they typed one.
///
/// The instance's authority is locked first: a redemption and the operator closing their login (or
/// handing the role on) wait for each other, so a link never outlives the authority it was issued with.
pub async fn enroll_household(
    conn: &mut PgConnection,
    code: &str,
    o: &OwnerIn<'_>,
    kek: Option<&keys::Kek>,
) -> AuthResult<Owner> {
    let mut tx = conn.begin().await?;
    instance::lock_authority(&mut tx).await?;
    let Some(link) = live_enrollment(&mut tx, code, true).await? else {
        return Err(enrollment_invalid());
    };
    sqlx::query("update auth_challenge set used_at = clock_timestamp() where id = $1")
        .bind(link.challenge.id)
        .execute(&mut *tx)
        .await?;
    let operator_household: Uuid = sqlx::query_scalar("select household_id from app_user where id = $1")
        .bind(link.issued_by)
        .fetch_one(&mut *tx)
        .await?;
    instance::start_hosting(&mut tx, operator_household).await?;
    let tag = new_login_tag(&mut tx).await?;
    let owner = found_household(&mut tx, o, Some(&tag)).await?;
    if let Some(kek) = kek {
        keys::provision(&mut tx, kek, owner.profile_id)
            .await
            .map_err(Error::from)?;
    }
    tx.commit().await?;
    Ok(owner)
}

// ------------------------------------------------------------------ login names ----

/// Give a password login the name it signs in with, once: its display name in lower case, and in a
/// household founded through a link `@` and the household's tag. A later rename never changes it.
/// Returns the name. `name_taken` when another login of the same household already signs in with it
/// (names of other households never collide: their tags differ).
pub async fn assign_login_name(conn: &mut PgConnection, user_id: Uuid) -> AuthResult<String> {
    let mut tx = conn.begin().await?;
    let existing: Option<Option<String>> = sqlx::query_scalar("select login_name from app_user where id = $1")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
    match existing {
        None => return Err(AuthError::refused("unknown_user", "No such login.")),
        Some(Some(name)) => return Ok(name),
        Some(None) => {}
    }
    let set = sqlx::query_scalar::<_, String>(
        "update app_user u set login_name = replace(lower(btrim(u.display_name)), '@', ' ') \
         || coalesce('@' || h.login_tag, '') from household h where h.id = u.household_id and u.id = $1 \
         returning u.login_name",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await;
    let name = match set {
        Ok(name) => name,
        Err(sqlx::Error::Database(e))
            if e.code().as_deref() == Some("23505") && e.constraint() == Some("app_user_login_name") =>
        {
            return Err(AuthError::refused(
                "name_taken",
                "Another person in your household signs in with this name. Change the name, then try again.",
            ));
        }
        Err(e) => return Err(Error::from(e).into()),
    };
    tx.commit().await?;
    Ok(name)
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

/// Consume the invite; claim its profile if it names one. Returns the invited user's id.
pub async fn redeem_invite(conn: &mut PgConnection, code: &str) -> AuthResult<Uuid> {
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
/// of a profile its guardians manage.
pub async fn claim_invite_allowed(conn: &mut PgConnection, profile_id: Uuid, inviter: Uuid) -> Result<bool> {
    let ok: Option<bool> = sqlx::query_scalar(
        "select exists (select 1 from profile_grant where profile_id = $1 and user_id = $2 \
         and role in ('owner', 'guardian') and (expires_at is null or expires_at > now())) \
         or not exists (select 1 from profile_grant where profile_id = $1 \
         and role in ('owner', 'guardian') and (expires_at is null or expires_at > now()))",
    )
    .bind(profile_id)
    .bind(inviter)
    .fetch_one(conn)
    .await?;
    Ok(ok.unwrap_or(false))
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
        sqlx::query_as("select display_name, birth_date, sex_at_birth, country from profile where id = $1 for update")
            .bind(profile_id)
            .fetch_optional(&mut *conn)
            .await?;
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
    Ok((before, after))
}

// ------------------------------------------------------------------- deletion ----

/// Every column that names a blob by its sha256, with the condition that picks the rows profile `$1`
/// owns. A blob is collected from those rows and deleted only when no row of any of these columns
/// still names it. `tests/blob_columns_mirror.rs` fails when the schema has a blob column missing here
/// and in [`HOUSEHOLD_BLOB_COLUMNS`].
pub const BLOB_COLUMNS: &[(&str, &[&str], &str)] = &[
    ("document", &["blob_sha256"], "profile_id = $1"),
    (
        "family_ancestor_document",
        &["blob_sha256"],
        "staged_profile_id = $1 and revoked_at is null",
    ),
    (
        "document_page",
        &["words_blob", "image_blob"],
        "document_id in (select id from document where profile_id = $1)",
    ),
    (
        "genome_dataset",
        &[
            "facts_blob",
            "vcf_blob",
            "tbi_blob",
            "coverage_blob",
            "gvcf_blob",
            "gvcf_tbi_blob",
            "sites_blob",
            "sites_tbi_blob",
        ],
        "profile_id = $1",
    ),
    // the zip of a DICOM upload (a CD or a zip), kept so Orthanc can be rebuilt from it
    ("imaging_import", &["zip_blob"], "profile_id = $1"),
    (
        "ocr_run",
        &["words_blob"],
        "document_id in (select id from document where profile_id = $1)",
    ),
    // The raw bytes an inbox handed us: a push or export of the profile's own source (Health Auto
    // Export, Gadgetbridge), and what a household inbox (a shared mailbox, Paperless, the scanner
    // folder) filed to the profile: an item the inbox routed to it (a mail with nothing to import keeps
    // its .eml and no document), the item of one of its documents, the whole .eml of a mail released to
    // it, a structured file of its household's inboxes whose document the importer made (only for an item
    // that names no profile: rows older than migration 1249; an item that names someone else is theirs),
    // and a file in the profile's folder of a scanner folder.
    (
        "source_item",
        &["blob_sha256"],
        "profile_id = $1 \
         or source_id in (select id from source where profile_id = $1) \
         or document_id in (select id from document where profile_id = $1) \
         or quarantine_id in (select id from quarantine_item where released_document_ids \
            && array(select id from document where profile_id = $1)) \
         or (document_id is null and profile_id is null \
            and blob_sha256 in (select blob_sha256 from document where profile_id = $1) \
            and source_id in (select s.id from source s join profile p on p.household_id = s.household_id \
            where p.id = $1 and s.profile_id is null)) \
         or (source_id in (select s.id from source s join profile p on p.household_id = s.household_id \
            where p.id = $1 and s.kind = 'folder') \
            and starts_with(external_id, (select slug from profile where id = $1) || '/'))",
    ),
    // mail held on a profile's own mailbox, and mail a person released into the profile (its documents,
    // or its item when nothing in it became a document)
    (
        "quarantine_item",
        &["raw_blob"],
        "source_id in (select id from source where profile_id = $1) \
         or released_document_ids && array(select id from document where profile_id = $1) \
         or id in (select quarantine_id from source_item where profile_id = $1 and quarantine_id is not null)",
    ),
];

/// The condition of `table` in [`BLOB_COLUMNS`].
fn owned(table: &str) -> &'static str {
    BLOB_COLUMNS
        .iter()
        .find(|(t, _, _)| *t == table)
        .map_or("false", |(_, _, owned)| owned)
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
    for (table, cols, owned) in BLOB_COLUMNS {
        let sql = format!("select unnest(array[{}]) from {table} where {owned}", cols.join(", "));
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
/// old profile's key after the new profile is deleted. Each check and removal holds the lock an upload
/// of the same bytes to that profile takes (`documents::lock_blob`), so an upload in flight keeps its
/// file. Each removal waits while a backup copies the files (`blobs::removal_lock`): the backup's
/// snapshot may still show the document under the profile it left. Returns how many files went. The
/// move queues this as [`DROP_MOVED_JOB`].
pub async fn drop_moved_copies(conn: &mut PgConnection, blobs: &BlobStore, moved: Moved) -> Result<usize> {
    let profile_id = match moved.from {
        BlobOwner::Profile(p) => p,
        // a document that had no profile: its item key was shredded with the move, and its folder
        // holds only that document's files
        BlobOwner::Pending(item) => {
            let mut tx = conn.begin().await?;
            removal_lock(&mut tx, true).await?;
            let blobs = blobs.clone();
            let gone = tokio::task::spawn_blocking(move || blobs.forget_pending(item))
                .await
                .map_err(|e| Error::Other(anyhow::anyhow!("blob task failed: {e}")))??;
            tx.commit().await?;
            return Ok(if gone { moved.shas.len() } else { 0 });
        }
        BlobOwner::Reference => return Ok(0),
    };
    let mut gone = 0;
    for sha in &moved.shas {
        let mut tx = conn.begin().await?;
        removal_lock(&mut tx, true).await?;
        lock_blob(&mut tx, profile_id, sha, false).await?;
        if !held_by(&mut tx, profile_id, sha).await? && blobs.drop_sealed(moved.from, sha)? {
            gone += 1;
        }
        tx.commit().await?;
    }
    Ok(gone)
}

/// Whether a row of `profile_id` names the bytes `sha` (any blob column of [`BLOB_COLUMNS`]). Every
/// removal of a profile's copy of some bytes asks this (the imaging upload release too).
pub async fn held_by(conn: &mut PgConnection, profile_id: Uuid, sha: &str) -> Result<bool> {
    let bytes = sha256_hex_to_bytes(sha)?;
    for (table, cols, owned) in BLOB_COLUMNS {
        let cond: Vec<String> = cols.iter().map(|c| format!("{c} = $2")).collect();
        let sql = format!(
            "select 1 from {table} where ({owned}) and ({}) limit 1",
            cond.join(" or ")
        );
        let hit: Option<i32> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(profile_id)
            .bind(&bytes)
            .fetch_optional(&mut *conn)
            .await?;
        if hit.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether any row names the bytes `sha` (any blob column of [`BLOB_COLUMNS`], any owner).
pub async fn still_referenced(conn: &mut PgConnection, sha: &[u8]) -> Result<bool> {
    for (table, cols, _) in BLOB_COLUMNS {
        let cond: Vec<String> = cols.iter().map(|c| format!("{c} = $1")).collect();
        let live = if *table == "family_ancestor_document" {
            "and revoked_at is null"
        } else {
            ""
        };
        let sql = format!("select 1 from {table} where ({}) {live} limit 1", cond.join(" or "));
        let hit: Option<i32> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(sha)
            .fetch_optional(&mut *conn)
            .await?;
        if hit.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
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
    let ancestors = ownhealth_core::family::ancestors::lock_profile_links_for_delete(&mut *conn, profile_id).await?;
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
    let mut orphans = Vec::new();
    for sha in candidates {
        if !still_referenced(&mut *conn, &sha).await? {
            orphans.push(hex::encode(sha));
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
    // a backup that copies the files now may still name every file of the profile: wait for its copy
    let mut tx = conn.begin().await?;
    removal_lock(&mut tx, true).await.map_err(Error::from)?;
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
    for sha in &shas {
        let Ok(bytes) = sha256_hex_to_bytes(sha) else {
            continue;
        };
        if still_referenced(&mut tx, &bytes).await? {
            continue;
        }
        match ctx.blobs.delete(owner, sha) {
            Ok(true) => removed += 1,
            Ok(false) => {}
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
        Ok(removed) => Ok(Some(json!({"removed": removed}))),
        Err(e) => {
            tracing::warn!(error = %e, "removing a moved document's old copies failed");
            Err(JobError::retry(
                "the old copies of a moved document could not be removed yet",
            ))
        }
    }
}

pub fn register() {
    register_handler(UNLINK_JOB, |ctx, job| Box::pin(unlink_job(ctx, job)));
    register_handler(DROP_MOVED_JOB, |ctx, job| Box::pin(drop_moved_job(ctx, job)));
}

/// Slugs of profiles nobody else could manage once this login closes (no other owner or guardian;
/// the user's own profile becomes unclaimed, so a guardian could take over).
pub async fn orphaned_profiles(
    conn: &mut PgConnection,
    user_id: Uuid,
    except_profile: Option<Uuid>,
) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "select p.slug from profile_grant g join profile p on p.id = g.profile_id where g.user_id = $1 \
         and p.id is distinct from $2 and not exists \
         (select 1 from profile_grant o where o.profile_id = g.profile_id and o.user_id <> $1 \
         and o.role in ('owner', 'guardian') and (o.expires_at is null or o.expires_at > now())) \
         order by p.slug",
    )
    .bind(user_id)
    .bind(except_profile)
    .fetch_all(conn)
    .await?)
}

/// A login someone can still sign in with: open, and not an invite nobody can redeem any more. A login
/// made for an invite signs in only after its link is used, so while it has none of a passkey, a
/// password, OIDC or recovery codes it counts only while its link still works. A login made any other
/// way (first-run setup, the demo, dev sign-in) counts while it is open.
const USABLE_LOGIN: &str = "u.disabled_at is null and (exists (select 1 from passkey k where k.user_id = u.id) \
     or u.password_hash is not null or u.oidc_subject is not null \
     or exists (select 1 from recovery_code r where r.user_id = u.id) \
     or not exists (select 1 from auth_challenge c where c.user_id = u.id and c.purpose = 'invite') \
     or exists (select 1 from auth_challenge c where c.user_id = u.id and c.purpose = 'invite' \
       and c.used_at is null and c.expires_at > clock_timestamp()))";

/// When `household` (locked by the caller) has no usable login left, it closes: the invites still
/// waiting are withdrawn and their logins closed, its sources stop and their queued polls are cancelled,
/// and its name (often its founder's) goes. Its health data stays for the host's backup and deletion
/// tools. Returns whether it closed.
pub async fn close_if_last(conn: &mut PgConnection, household: Uuid) -> AuthResult<bool> {
    let sql = format!("select exists (select 1 from app_user u where u.household_id = $1 and {USABLE_LOGIN})");
    let usable: bool = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(household)
        .fetch_one(&mut *conn)
        .await?;
    if usable {
        return Ok(false);
    }
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "delete from auth_challenge c using app_user u where c.user_id = u.id and u.household_id = $1 \
         and c.purpose = 'invite' returning u.id",
    )
    .bind(household)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query(
        "update app_user set disabled_at = now(), login_name = null where household_id = $1 and disabled_at is null",
    )
    .bind(household)
    .execute(&mut *conn)
    .await?;
    let sources: Vec<Uuid> =
        sqlx::query_scalar("update source set enabled = false where household_id = $1 and enabled returning id")
            .bind(household)
            .fetch_all(&mut *conn)
            .await?;
    let ids: Vec<String> = sources.iter().map(Uuid::to_string).collect();
    sqlx::query("delete from job where state = 'queued' and payload->>'source_id' = any($1)")
        .bind(&ids)
        .execute(&mut *conn)
        .await?;
    sqlx::query("update household set name = 'Closed household' where id = $1")
        .bind(household)
        .execute(&mut *conn)
        .await?;
    tracing::info!(
        invites = waiting.len(),
        sources = sources.len(),
        "a household closed with its last login"
    );
    Ok(true)
}

/// Close a login. Reviewed facts keep pointing at the user id (clinical rows are immutable), so the
/// user row stays, disabled and renamed; every way in (passkeys, sessions, tokens, codes, OIDC link,
/// password, grants) is removed and their own profile becomes unclaimed.
///
/// Refused while a profile would be left with nobody to manage it: delete it or grant someone first.
pub async fn delete_account(conn: &mut PgConnection, user_id: Uuid) -> AuthResult<Value> {
    // The instance's authority, then the household, in that order everywhere: the operator's links
    // and role end with their login, and two logins of one household closing at once see each other.
    instance::release_operator(&mut *conn, user_id).await?;
    let household: Option<Uuid> = sqlx::query_scalar(
        "select h.id from household h join app_user u on u.household_id = h.id where u.id = $1 \
             for update of h",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let orphaned = orphaned_profiles(&mut *conn, user_id, None).await?;
    if !orphaned.is_empty() {
        return Err(last_manager(orphaned));
    }
    for sql in [
        "delete from passkey where user_id = $1",
        "delete from recovery_code where user_id = $1",
        "delete from api_token where user_id = $1",
        "delete from profile_grant where user_id = $1",
        "delete from auth_challenge where user_id = $1",
        "update user_session set revoked_at = now() where user_id = $1 and revoked_at is null",
        "update profile set user_id = null where user_id = $1",
        "update app_user set disabled_at = now(), display_name = 'Deleted user', oidc_subject = null, \
         password_hash = null, login_name = null where id = $1",
    ] {
        sqlx::query(sql).bind(user_id).execute(&mut *conn).await?;
    }
    if let Some(household) = household {
        close_if_last(&mut *conn, household).await?;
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
    Ok(json!({"user_id": user_id, "disabled": true}))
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
