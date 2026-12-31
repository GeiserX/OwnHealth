//! Lane G: `api/family.py`. Household: members, relatives without a login, invites, grants, locks,
//! sensitive switches, deletion.
//!
//! Changes that widen access (a grant, removing a lock, turning a sensitive switch on) and deletions
//! need step-up; changes that only narrow access do not.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post, put};
use axum::{Extension, Router};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use ownhealth_auth::household::{self, Deleted};
use ownhealth_auth::{AuthError, sessions};
use ownhealth_core::Runtime;
use ownhealth_core::access::Scopes;
use ownhealth_core::access::{
    Permission, Principal, accessible_profiles, all_scopes, effective_permission, majority, revoke_grant, scope_set,
    set_genome_switches, set_grant, set_locks,
};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::lock_set::{RowMode, lock_profiles};
use ownhealth_core::net::Egress;
use ownhealth_core::pyjson::{parse_datetime, pydantic_datetime_utc};
use ownhealth_inbox::folder;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::auth::{
    Body, Check, Fail, Params, R, answer, date_field, delete_cookie, detail, ok, person_fields, uuid_param,
};
use super::connectors::{self, EgressOverride};
use super::core::{household_majority, summaries};
use crate::error::ApiError;
use crate::extract::{Caller, SessionCaller};

/// `family._fail`: 409 for `already_claimed`, `last_manager` and `delete_blocked`, else 400.
fn fail(e: AuthError) -> Fail {
    match e {
        AuthError::Refused { code, message, extra } => {
            let status = if matches!(code.as_str(), "already_claimed" | "last_manager" | "delete_blocked") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            let mut err = ApiError::new(status, &code, message);
            err.extra = Box::new(extra);
            Fail::Api(err)
        }
        AuthError::Core(e) => e.into(),
    }
}

struct Audit<'a> {
    action: &'a str,
    tool: &'a str,
    profile_id: Option<Uuid>,
    resource_type: Option<&'a str>,
    resource_ids: Option<Vec<String>>,
    args_summary: Option<String>,
    rows_out: Option<i32>,
}

impl<'a> Audit<'a> {
    fn new(action: &'a str, tool: &'a str, profile_id: Option<Uuid>) -> Audit<'a> {
        Audit {
            action,
            tool,
            profile_id,
            resource_type: None,
            resource_ids: None,
            args_summary: None,
            rows_out: None,
        }
    }
}

async fn audit(conn: &mut PgConnection, p: &Principal, a: Audit<'_>) -> R<()> {
    write_audit(
        conn,
        &AuditEvent {
            actor_id: p.user_id,
            tool: Some(a.tool.into()),
            profile_id: a.profile_id,
            resource_type: a.resource_type.map(str::to_string),
            resource_ids: a.resource_ids,
            args_summary: a.args_summary,
            rows_out: a.rows_out,
            ..AuditEvent::new("user", "ui", a.action)
        },
    )
    .await?;
    Ok(())
}

async fn manage(conn: &mut PgConnection, p: &Principal, r: &str) -> R<Permission> {
    let perm = Caller(p.clone()).require(conn, r, None, None).await?;
    Ok(household::require_manage(perm)?)
}

async fn step_up(conn: &mut PgConnection, p: &Principal) -> R<()> {
    sessions::require_step_up(conn, p, sessions::STEP_UP_SECONDS).await?;
    Ok(())
}

// ------------------------------------------------------------------- read ----

#[derive(sqlx::FromRow)]
struct Member {
    id: Uuid,
    display_name: String,
    locale: String,
    passkeys: i64,
    oidc: bool,
    password: bool,
    invite_pending: bool,
    own_profile: Option<String>,
}

#[derive(sqlx::FromRow)]
struct GrantRow {
    user_id: Uuid,
    slug: String,
    role: String,
    categories: Vec<String>,
    expires_at: Option<DateTime<Utc>>,
    granted_at: DateTime<Utc>,
}

async fn get_household(State(rt): State<Runtime>, SessionCaller(p): SessionCaller) -> R {
    let mut tx = rt.pool.begin().await?;
    let perms = accessible_profiles(&mut tx, &p).await?;
    let managed: Vec<Uuid> = perms
        .iter()
        .filter(|x| household::can_manage(x))
        .map(|x| x.profile.id)
        .collect();
    let members: Vec<Member> = sqlx::query_as(
        "select u.id, u.display_name, u.locale, \
         (select count(*) from passkey k where k.user_id = u.id) as passkeys, \
         u.oidc_subject is not null as oidc, u.password_hash is not null as password, \
         exists (select 1 from auth_challenge c where c.user_id = u.id and c.purpose = 'invite' \
           and c.used_at is null and c.expires_at > now()) as invite_pending, \
         (select p.slug from profile p where p.user_id = u.id) as own_profile \
         from app_user u where u.household_id = $1 and u.disabled_at is null order by u.created_at, u.id",
    )
    .bind(p.household_id)
    .fetch_all(&mut *tx)
    .await?;
    let grants: Vec<GrantRow> = sqlx::query_as(
        "select g.user_id, p.slug, g.role, g.categories, g.expires_at, g.granted_at from profile_grant g \
         join profile p on p.id = g.profile_id where p.household_id = $1 \
         and (g.profile_id = any($2) or g.user_id = $3) order by p.slug, g.user_id",
    )
    .bind(p.household_id)
    .bind(&managed)
    .bind(p.user_id)
    .fetch_all(&mut *tx)
    .await?;
    let aom = household_majority(&mut tx, &perms).await?;
    let transfer_pending = household::transfer_pending(&mut tx, &perms, ownhealth_core::access::today()).await?;
    let former_access = match p.user_id {
        Some(uid) => household::former_access(&mut tx, &perms, uid).await?,
        None => Vec::new(),
    };
    let is_owner = perms.iter().any(|x| x.role == "owner");
    let managed_invitees = match (is_owner, p.household_id) {
        (false, Some(hid)) => household::managed_claim_invitees(&mut tx, hid, &managed).await?,
        _ => std::collections::HashSet::new(),
    };
    let blocked_remove: std::collections::HashSet<Uuid> = sqlx::query_scalar(
        "select distinct u.id from app_user u \
         where u.household_id = $1 and u.disabled_at is null \
         and (exists (select 1 from profile_grant g where g.user_id = u.id and not (g.profile_id = any($2))) \
              or exists (select 1 from break_glass_contact c where c.contact_user_id = u.id \
                and not (c.profile_id = any($2))))",
    )
    .bind(p.household_id)
    .bind(&managed)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    tx.commit().await?;
    let profiles: Vec<Value> = summaries(&perms, &p, aom)
        .into_iter()
        .map(|mut row| {
            let id = row["id"].as_str().and_then(|i| Uuid::parse_str(i).ok());
            if let (Some(perm), Some(obj)) = (perms.iter().find(|x| Some(x.profile.id) == id), row.as_object_mut()) {
                obj.insert("claimed".into(), json!(perm.profile.user_id.is_some()));
                let locks: Vec<String> = perm.profile.locks().into_iter().collect();
                obj.insert("locks".into(), json!(locks));
                obj.insert(
                    "genome_sensitive_agents".into(),
                    json!(perm.profile.genome_sensitive_agents),
                );
                // the form that corrects a profile shows its birth date; only to those who may correct it
                let birth = perm.profile.birth_date.filter(|_| household::can_manage(perm));
                obj.insert("birth_date".into(), json!(birth));
                obj.insert("deceased".into(), json!(perm.profile.deceased));
            }
            row
        })
        .collect();
    let members: Vec<Value> = members
        .into_iter()
        .map(|m| {
            let enrolled = m.passkeys > 0 || m.oidc || m.password;
            let can_manage = !enrolled && m.own_profile.is_none() && (is_owner || managed_invitees.contains(&m.id));
            let can_remove = can_manage && !blocked_remove.contains(&m.id);
            json!({
                "user_id": m.id,
                "display_name": m.display_name,
                "locale": m.locale,
                "logins": {"passkeys": m.passkeys, "oidc": m.oidc, "password": m.password},
                "enrolled": enrolled,
                "invite_pending": m.invite_pending,
                "own_profile": m.own_profile,
                "is_me": Some(m.id) == p.user_id,
                "can_manage": can_manage,
                "can_remove": can_remove,
            })
        })
        .collect();
    let grants: Vec<Value> = grants
        .into_iter()
        .map(|g| {
            let mut cats = g.categories;
            cats.sort();
            json!({
                "user_id": g.user_id,
                "profile": g.slug,
                "role": g.role,
                "categories": cats,
                "expires_at": g.expires_at.as_ref().map(pydantic_datetime_utc),
                "granted_at": pydantic_datetime_utc(&g.granted_at),
            })
        })
        .collect();
    ok(json!({
        "members": members,
        "profiles": profiles,
        "grants": grants,
        "age_of_majority": aom,
        "transfer_pending": transfer_pending,
        "former_access": former_access,
    }))
}

#[derive(Debug, Deserialize)]
struct SettingsIn {
    age_of_majority: i32,
}

/// The household's age of majority. Only the household's owner changes it, with step-up: it decides
/// who is a minor on every screen and for every agent.
async fn put_settings(State(rt): State<Runtime>, SessionCaller(p): SessionCaller, Body(body): Body<SettingsIn>) -> R {
    let years = body.age_of_majority;
    if !household::MAJORITY_RANGE.contains(&years) {
        let (lo, hi) = (household::MAJORITY_RANGE.start(), household::MAJORITY_RANGE.end());
        Check::body()
            .push(
                "value_error",
                "age_of_majority",
                &format!("Between {lo} and {hi}"),
                json!(years),
            )
            .done()?;
    }
    let (Some(household_id), Some(uid)) = (p.household_id, p.user_id) else {
        return Err(ApiError::unauthenticated().into());
    };
    let mut tx = rt.pool.begin().await?;
    if !household::is_household_owner(&mut tx, household_id, uid).await? {
        return Err(detail(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Only the household's owner changes its settings.",
        ));
    }
    step_up(&mut tx, &p).await?;
    // it can make a person of age a minor again: the ClinVar alerts of their guardians follow in the same transaction
    let persons = ownhealth_genome::clinvar::persons_with_genome(&mut tx, household_id).await?;
    for &person in &persons {
        ownhealth_genome::withdrawal::lock_person(&mut tx, person).await?;
    }
    household::set_majority(&mut tx, household_id, years).await?;
    for &person in &persons {
        ownhealth_genome::clinvar::settle_alerts(&mut tx, person).await?;
    }
    audit(
        &mut tx,
        &p,
        Audit {
            args_summary: Some(format!("age_of_majority={years}")),
            ..Audit::new("settings_change", "PUT /api/household/settings", None)
        },
    )
    .await?;
    tx.commit().await?;
    ok(json!({"age_of_majority": years}))
}

// ---------------------------------------------------------- people, invites ----

#[derive(Debug, Deserialize)]
struct RelativeIn {
    display_name: String,
    role: String,
    #[serde(default)]
    relationship: Option<String>,
    #[serde(default)]
    birth_date: Option<String>,
    #[serde(default)]
    sex_at_birth: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    slug: Option<String>,
}

/// A profile without a login (a child, a parent). Its creator is its guardian.
async fn add_relative(State(rt): State<Runtime>, SessionCaller(p): SessionCaller, Body(body): Body<RelativeIn>) -> R {
    let mut c = Check::body();
    c.len("display_name", Some(&body.display_name), 1, 80)
        .literal("role", Some(&body.role), &["guardian", "caregiver"])
        .literal("relationship", body.relationship.as_deref(), &household::RELATIONSHIPS);
    let birth = date_field(&mut c, "birth_date", body.birth_date.as_deref());
    c.literal(
        "sex_at_birth",
        body.sex_at_birth.as_deref(),
        &["female", "male", "unknown"],
    )
    .len("country", body.country.as_deref(), 2, 2)
    .len("slug", body.slug.as_deref(), 0, 40)
    .done()?;
    person_fields(birth, body.country.as_deref())?;
    let country = body.country.as_deref().map(str::to_ascii_uppercase);
    let (Some(household_id), Some(uid)) = (p.household_id, p.user_id) else {
        return Err(ApiError::unauthenticated().into());
    };
    let mut tx = rt.pool.begin().await?;
    let (pid, slug) = household::add_relative(
        &mut tx,
        &household::RelativeIn {
            household_id,
            created_by: uid,
            display_name: &body.display_name,
            role: &body.role,
            relationship: body.relationship.as_deref(),
            birth_date: birth,
            sex_at_birth: body.sex_at_birth.as_deref(),
            country: country.as_deref(),
            slug: body.slug.as_deref(),
        },
    )
    .await
    .map_err(fail)?;
    audit(
        &mut tx,
        &p,
        Audit {
            args_summary: Some(format!("create;role={}", body.role)),
            ..Audit::new("grant_change", "POST /api/household/profiles", Some(pid))
        },
    )
    .await?;
    tx.commit().await?;
    Ok(answer(StatusCode::CREATED, json!({"id": pid, "slug": slug}), &[]))
}

#[derive(Debug, Deserialize)]
struct InviteIn {
    display_name: String,
    #[serde(default = "es")]
    locale: String,
    #[serde(default)]
    claim_profile: Option<String>,
}

fn es() -> String {
    "es".into()
}

/// A login for another person, with a one-time link valid 7 days. With `claim_profile` (a profile
/// nobody has claimed yet) that person becomes its owner when they enrol.
async fn invite(State(rt): State<Runtime>, SessionCaller(p): SessionCaller, Body(body): Body<InviteIn>) -> R {
    Check::body()
        .len("display_name", Some(&body.display_name), 1, 80)
        .literal("locale", Some(&body.locale), &ownhealth_core::langs::LANGS)
        .done()?;
    let (Some(household_id), Some(uid)) = (p.household_id, p.user_id) else {
        return Err(ApiError::unauthenticated().into());
    };
    let mut tx = rt.pool.begin().await?;
    let perms = accessible_profiles(&mut tx, &p).await?;
    let mut claim_id = None;
    if let Some(claim) = body.claim_profile.as_deref().filter(|c| !c.is_empty()) {
        let perm = Caller(p.clone()).require(&mut tx, claim, None, None).await?;
        if !(household::can_manage(&perm) || perm.role == "caregiver") {
            return Err(detail(
                StatusCode::FORBIDDEN,
                "forbidden",
                "You do not manage this profile.",
            ));
        }
        if !household::claim_invite_allowed(&mut tx, perm.profile.id, uid).await? {
            return Err(detail(
                StatusCode::FORBIDDEN,
                "forbidden",
                "A guardian manages this profile: they send the invite.",
            ));
        }
        claim_id = Some(perm.profile.id);
    } else if !perms.iter().any(|x| x.role == "owner") {
        return Err(detail(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Only an owner can invite a member.",
        ));
    }
    // Where a password is the login, the name is the login identifier: refuse one another password
    // login already uses, as rename and enrollment do.
    if !ownhealth_auth::password::passkeys_possible(&rt.settings.base_url)
        && household::password_name_taken(&mut tx, body.display_name.trim(), Uuid::nil()).await?
    {
        return Err(detail(
            StatusCode::CONFLICT,
            "name_taken",
            "Another login uses this name.",
        ));
    }
    let (new_user, code) =
        household::invite_member(&mut tx, household_id, uid, &body.display_name, &body.locale, claim_id)
            .await
            .map_err(fail)?;
    audit(
        &mut tx,
        &p,
        Audit {
            resource_type: Some("user"),
            resource_ids: Some(vec![new_user.to_string()]),
            ..Audit::new("invite", "POST /api/household/invites", claim_id)
        },
    )
    .await?;
    tx.commit().await?;
    Ok(answer(
        StatusCode::CREATED,
        json!({
            "user_id": new_user,
            "code": code,
            "url": format!("{}/enroll?code={code}", rt.settings.base_url),
            "expires_in_days": household::INVITE_TTL_DAYS,
        }),
        &[],
    ))
}

#[derive(Debug, Deserialize)]
struct RenameMemberIn {
    display_name: String,
}

/// The caller's managed profile ids, when the caller may manage the invited member `target_id`: an
/// owner, or a manager of a profile the member was invited to claim.
async fn invitee_manager(tx: &mut sqlx::PgConnection, p: &Principal, target_id: Uuid) -> R<Vec<Uuid>> {
    let perms = accessible_profiles(&mut *tx, p).await?;
    let managed_ids: Vec<Uuid> = perms
        .iter()
        .filter(|x| household::can_manage(x))
        .map(|x| x.profile.id)
        .collect();
    let allowed = perms.iter().any(|x| x.role == "owner")
        || household::is_managed_claim_invitee(&mut *tx, target_id, &managed_ids).await?;
    if !allowed {
        return Err(detail(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Only an owner can manage an invited member.",
        ));
    }
    Ok(managed_ids)
}

/// Verify the caller may manage an invited member, lock the target's `app_user` row `FOR UPDATE`
/// (serializing with invite redemption and concurrent grant/break-glass writes), and verify the
/// target is an active, unenrolled member of the same household. Returns the caller's managed
/// profile ids, as read once the target is locked.
async fn check_unenrolled_invitee(tx: &mut sqlx::PgConnection, p: &Principal, target_id: Uuid) -> R<Vec<Uuid>> {
    let household_id = p.household_id.ok_or_else(ApiError::unauthenticated)?;
    // refuse a caller with no authority before waiting for the target's lock
    invitee_manager(&mut *tx, p, target_id).await?;
    // Lock only the target app_user row (serializing with redeem_invite and grant/break-glass
    // writers) before reading passkey and profile ownership.
    let row: Option<(bool, bool)> = sqlx::query_as(
        "select u.oidc_subject is not null, u.password_hash is not null \
         from app_user u where u.id = $1 and u.household_id = $2 and u.disabled_at is null \
         for update",
    )
    .bind(target_id)
    .bind(household_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((oidc, password)) = row else {
        return Err(detail(StatusCode::NOT_FOUND, "not_found", "Member not found."));
    };
    // A grant can be revoked or expire while this waited for the lock: decide, and clean up, on the
    // caller's authority as it is now.
    let managed_ids = invitee_manager(&mut *tx, p, target_id).await?;
    let (passkeys, has_profile): (i64, bool) = sqlx::query_as(
        "select (select count(*) from passkey k where k.user_id = $1), \
                exists (select 1 from profile p where p.user_id = $1)",
    )
    .bind(target_id)
    .fetch_one(&mut *tx)
    .await?;
    if passkeys > 0 || oidc || password || has_profile {
        return Err(detail(
            StatusCode::CONFLICT,
            "member_enrolled",
            "An enrolled member cannot be renamed or removed here.",
        ));
    }
    Ok(managed_ids)
}

/// Rename an invited household member who has not enrolled yet (pending or expired invite).
async fn rename_member(
    State(rt): State<Runtime>,
    SessionCaller(p): SessionCaller,
    Path(id): Path<String>,
    Body(body): Body<RenameMemberIn>,
) -> R {
    let target_id = Uuid::parse_str(&id)
        .map_err(|_| detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid_id", "Invalid member id."))?;
    let name = body.display_name.trim();
    Check::body().len("display_name", Some(name), 1, 80).done()?;
    let mut tx = rt.pool.begin().await?;
    check_unenrolled_invitee(&mut tx, &p, target_id).await?;
    // Where a password is the login, the name is the login identifier: refuse one that enrollment
    // would refuse, so the invite stays redeemable.
    if !ownhealth_auth::password::passkeys_possible(&rt.settings.base_url)
        && household::password_name_taken(&mut tx, name, target_id).await?
    {
        return Err(detail(
            StatusCode::CONFLICT,
            "name_taken",
            "Another login uses this name.",
        ));
    }
    sqlx::query("update app_user set display_name = $1 where id = $2")
        .bind(name)
        .bind(target_id)
        .execute(&mut *tx)
        .await?;
    audit(
        &mut tx,
        &p,
        Audit {
            resource_type: Some("user"),
            resource_ids: Some(vec![target_id.to_string()]),
            ..Audit::new("member_rename", "PUT /api/household/members/{id}", None)
        },
    )
    .await?;
    tx.commit().await?;
    ok(json!({"user_id": target_id, "display_name": name}))
}

/// The profiles an invitee has a grant on or is an emergency contact of.
async fn invitee_profiles(conn: &mut PgConnection, target_id: Uuid) -> R<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select profile_id from profile_grant where user_id = $1 \
         union \
         select profile_id from break_glass_contact where contact_user_id = $1",
    )
    .bind(target_id)
    .fetch_all(conn)
    .await?)
}

/// Remove an invited household member who has not enrolled yet (pending or expired invite),
/// revoking any open invite codes, grants, and break-glass contacts tied to them.
async fn remove_member(State(rt): State<Runtime>, SessionCaller(p): SessionCaller, Path(id): Path<String>) -> R {
    let target_id = Uuid::parse_str(&id)
        .map_err(|_| detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid_id", "Invalid member id."))?;
    let mut tx = rt.pool.begin().await?;
    // The profiles the invitee reaches before their account, as a grant change locks them: a manager who
    // closes their login meanwhile sees this removal, or this sees that they no longer manage.
    let managed = invitee_manager(&mut tx, &p, target_id).await?;
    let locked: BTreeMap<Uuid, RowMode> = invitee_profiles(&mut tx, target_id)
        .await?
        .into_iter()
        .filter(|id| managed.contains(id))
        .map(|id| (id, RowMode::NoKeyUpdate))
        .collect();
    lock_profiles(&mut tx, &locked, None).await?;
    let managed_ids = check_unenrolled_invitee(&mut tx, &p, target_id).await?;
    let affected_profiles = invitee_profiles(&mut tx, target_id).await?;
    if affected_profiles.iter().any(|pid| !managed_ids.contains(pid)) {
        return Err(detail(
            StatusCode::FORBIDDEN,
            "forbidden",
            "This invited member has access or emergency-contact entries on a profile you do not manage.",
        ));
    }
    if affected_profiles.iter().any(|pid| !locked.contains_key(pid)) {
        return Err(ownhealth_core::Error::Lifecycle("This member's access just changed. Try again.".into()).into());
    }
    if !affected_profiles.is_empty() {
        step_up(&mut tx, &p).await?;
    }
    for sql in [
        "delete from profile_grant where user_id = $1",
        "delete from auth_challenge where user_id = $1",
        "delete from break_glass_contact where contact_user_id = $1",
        "update app_user set disabled_at = now(), display_name = 'Removed invitee' where id = $1",
    ] {
        sqlx::query(sql).bind(target_id).execute(&mut *tx).await?;
    }
    audit(
        &mut tx,
        &p,
        Audit {
            resource_type: Some("user"),
            resource_ids: Some(vec![target_id.to_string()]),
            ..Audit::new("member_remove", "DELETE /api/household/members/{id}", None)
        },
    )
    .await?;
    tx.commit().await?;
    ok(json!({"user_id": target_id, "removed": true}))
}

// --------------------------------------------------------------------- grants ----

#[derive(Debug, Deserialize)]
struct GrantIn {
    user_id: String,
    profile: String,
    role: String,
    #[serde(default)]
    categories: Option<Vec<String>>,
    #[serde(default)]
    expires_at: Option<String>,
}

/// A pydantic `datetime`: aware as given, naive read as UTC (the database session runs in UTC).
fn datetime_field(c: &mut Check, field: &str, value: Option<&str>) -> Option<DateTime<Utc>> {
    let v = value?;
    if let Ok(t) = parse_datetime(v) {
        return Some(t.with_timezone(&Utc));
    }
    let t = v.trim().replacen(' ', "T", 1);
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(&t, fmt) {
            return Some(n.and_utc());
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(&t, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|n| n.and_utc());
    }
    c.push(
        "datetime_from_date_parsing",
        field,
        "Input should be a valid datetime or date, invalid character in year",
        json!(v),
    );
    None
}

async fn target_user(conn: &mut PgConnection, p: &Principal, user_id: Uuid) -> R<()> {
    let hit: Option<i32> = sqlx::query_scalar(
        "select 1 from app_user where id = $1 and household_id = $2 and disabled_at is null for share",
    )
    .bind(user_id)
    .bind(p.household_id)
    .fetch_optional(conn)
    .await?;
    if hit.is_none() {
        return Err(detail(
            StatusCode::NOT_FOUND,
            "unknown",
            "No such member in this household.",
        ));
    }
    Ok(())
}

async fn is_owner_grant(conn: &mut PgConnection, user_id: Uuid, profile_id: Uuid) -> R<bool> {
    let role: Option<String> =
        sqlx::query_scalar("select role from profile_grant where user_id = $1 and profile_id = $2")
            .bind(user_id)
            .bind(profile_id)
            .fetch_optional(conn)
            .await?;
    Ok(role.as_deref() == Some("owner"))
}

fn owner_grant() -> Fail {
    detail(
        StatusCode::CONFLICT,
        "owner_grant",
        "The owner's own access cannot change.",
    )
}

/// Lock the profile for a grant change and say whether it has a live manager: an owner or guardian
/// grant that has not expired and is not an emergency grant (as `household::orphaned_profiles` counts).
/// The lock makes two changes of the same profile's grants take turns, so each sees the other's result.
async fn lock_managers(conn: &mut PgConnection, profile_id: Uuid) -> R<bool> {
    ownhealth_core::access::lock_profile(&mut *conn, profile_id, ownhealth_core::access::ProfileLock::NoKeyUpdate)
        .await?;
    live_manager(conn, profile_id).await
}

async fn live_manager(conn: &mut PgConnection, profile_id: Uuid) -> R<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from profile_grant where profile_id = $1 and role in ('owner', 'guardian') \
         and not break_glass and (expires_at is null or expires_at > clock_timestamp()))",
    )
    .bind(profile_id)
    .fetch_one(conn)
    .await?)
}

/// Refuse a grant change that leaves a managed profile with nobody to manage it; the caller's
/// transaction then rolls back.
async fn keep_a_manager(conn: &mut PgConnection, had_manager: bool, perm: &Permission) -> R<()> {
    if had_manager && !live_manager(conn, perm.profile.id).await? {
        return Err(fail(household::last_manager(vec![perm.profile.slug.clone()])));
    }
    Ok(())
}

/// Python's `sorted(set)` repr: `['a', 'b']`.
fn py_list(items: &Scopes) -> String {
    let quoted: Vec<String> = items.iter().map(|s| format!("'{s}'")).collect();
    format!("[{}]", quoted.join(", "))
}

async fn put_grant(State(rt): State<Runtime>, SessionCaller(p): SessionCaller, Body(body): Body<GrantIn>) -> R {
    let mut c = Check::body();
    let user_id = uuid_param(&mut c, "user_id", Some(&body.user_id));
    c.literal("role", Some(&body.role), &["guardian", "caregiver", "viewer"]);
    let expires_at = datetime_field(&mut c, "expires_at", body.expires_at.as_deref());
    c.done()?;
    let Some(user_id) = user_id else {
        return Err(ApiError::not_found().into());
    };
    let mut tx = rt.pool.begin().await?;
    step_up(&mut tx, &p).await?;
    let perm = manage(&mut tx, &p, &body.profile).await?;
    let had_manager = lock_managers(&mut tx, perm.profile.id).await?;
    target_user(&mut tx, &p, user_id).await?;
    if is_owner_grant(&mut tx, user_id, perm.profile.id).await? {
        return Err(owner_grant());
    }
    let cats: Option<Scopes> = body.categories.as_ref().map(scope_set);
    if let Some(cats) = &cats {
        let unknown: Scopes = cats.difference(&all_scopes()).cloned().collect();
        if !unknown.is_empty() {
            return Err(detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "bad_input",
                &format!("Unknown categories {}", py_list(&unknown)),
            ));
        }
    }
    set_grant(
        &mut tx,
        user_id,
        perm.profile.id,
        &body.role,
        cats.as_ref(),
        p.user_id,
        expires_at,
    )
    .await?;
    keep_a_manager(&mut tx, had_manager, &perm).await?;
    let cats_text = cats.as_ref().map_or_else(
        || "default".to_string(),
        |c| c.iter().cloned().collect::<Vec<_>>().join(","),
    );
    audit(
        &mut tx,
        &p,
        Audit {
            resource_type: Some("user"),
            resource_ids: Some(vec![user_id.to_string()]),
            args_summary: Some(format!("role={};categories={cats_text}", body.role)),
            ..Audit::new("grant_change", "PUT /api/grants", Some(perm.profile.id))
        },
    )
    .await?;
    tx.commit().await?;
    ok(json!({"ok": true}))
}

fn required(c: &mut Check, field: &str, value: Option<&String>) -> Option<String> {
    match value {
        Some(v) => Some(v.clone()),
        None => {
            c.push("missing", field, "Field required", Value::Null);
            None
        }
    }
}

async fn delete_grant(State(rt): State<Runtime>, SessionCaller(p): SessionCaller, Query(q): Params) -> R {
    let mut c = Check::query();
    let user_id = uuid_param(&mut c, "user_id", q.get("user_id"));
    let profile = required(&mut c, "profile", q.get("profile"));
    c.done()?;
    let (Some(user_id), Some(profile)) = (user_id, profile) else {
        return Err(ApiError::not_found().into());
    };
    let mut tx = rt.pool.begin().await?;
    step_up(&mut tx, &p).await?;
    let perm = manage(&mut tx, &p, &profile).await?;
    let had_manager = lock_managers(&mut tx, perm.profile.id).await?;
    if is_owner_grant(&mut tx, user_id, perm.profile.id).await? {
        return Err(owner_grant());
    }
    if !revoke_grant(&mut tx, user_id, perm.profile.id).await? {
        return Err(detail(StatusCode::NOT_FOUND, "unknown", "No such grant."));
    }
    keep_a_manager(&mut tx, had_manager, &perm).await?;
    audit(
        &mut tx,
        &p,
        Audit {
            resource_type: Some("user"),
            resource_ids: Some(vec![user_id.to_string()]),
            args_summary: Some("revoke".into()),
            ..Audit::new("grant_change", "DELETE /api/grants", Some(perm.profile.id))
        },
    )
    .await?;
    tx.commit().await?;
    ok(json!({"ok": true}))
}

// ------------------------------------------------------------- the person ----

#[derive(Debug, Deserialize)]
struct IdentityIn {
    display_name: String,
    #[serde(default)]
    birth_date: Option<String>,
    #[serde(default)]
    sex_at_birth: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    deceased: Option<bool>,
}

/// Whether `profile_id` has a non-retracted genome dataset (whose uploaded facts document is also
/// not retracted) or a `family_share` row where minor status protects the minor's own privacy:
/// sharing results out (`source_profile_id`, `family_history.rs`) or receiving genetic `cascade`
/// hints (`target_profile_id` with `cascade`).
async fn birth_date_drives_minor_gate(conn: &mut sqlx::PgConnection, profile_id: Uuid) -> Result<bool, Fail> {
    let locked: bool = sqlx::query_scalar(
        "select exists (             select 1 from genome_dataset d             where d.profile_id = $1 and d.status <> 'retracted'               and not exists (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted')          ) or exists (             select 1 from family_share s             where s.source_profile_id = $1                or (s.target_profile_id = $1 and 'cascade' = any(s.categories))          )",
    )
    .bind(profile_id)
    .fetch_one(conn)
    .await?;
    Ok(locked)
}

/// Correct a profile's name, birth date, sex at birth and country: a typo there sets the wrong
/// reference ranges and makes the person's own lab reports look like someone else's. All four are
/// replaced (absent or null clears the three optional ones); the slug stays. Whoever manages the
/// profile, with step-up. While a profile has no non-retracted genome dataset and no protected
/// `family_share` row, a guardian may correct its birth date either way (subject to `of_age`); once
/// either exists, any birth-date change where the stored or new date makes the person a minor today,
/// or clears the date, is refused (409 `minor`), while adult-to-adult corrections stay allowed. A
/// child of age whose profile nobody has claimed keeps an adult's birth date: her claim ends the
/// guardians' access only while she is of age (409 `of_age`). A person who corrects their own name
/// renames their login too, and for the household founder (relationship `self`), the household while
/// it carries the old name. Documents already imported are not matched again. The audit row names
/// each field that changed, the codes with their old and new value; a request that changes nothing
/// writes none.
async fn put_identity(
    State(rt): State<Runtime>,
    SessionCaller(p): SessionCaller,
    Path(profile): Path<String>,
    Body(body): Body<IdentityIn>,
) -> R {
    let mut c = Check::body();
    c.len("display_name", Some(&body.display_name), 1, 80);
    let birth = date_field(&mut c, "birth_date", body.birth_date.as_deref());
    c.literal(
        "sex_at_birth",
        body.sex_at_birth.as_deref(),
        &["female", "male", "unknown"],
    )
    .len("country", body.country.as_deref(), 2, 2)
    .done()?;
    person_fields(birth, body.country.as_deref())?;
    let mut tx = rt.pool.begin().await?;
    let found = manage(&mut tx, &p, &profile).await?;
    // the birth date and deceased flag as they are now, under the row lock that set_identity takes again
    ownhealth_core::access::lock_profile(&mut tx, found.profile.id, ownhealth_core::access::ProfileLock::Update)
        .await?;
    let (born, was_deceased): (Option<NaiveDate>, bool) =
        sqlx::query_as("select birth_date, deceased from profile where id = $1")
            .bind(found.profile.id)
            .fetch_one(&mut *tx)
            .await?;
    // a claim that committed while this waited on the lock ends a guardian's right: ask again
    let perm = manage(&mut tx, &p, &profile).await?;
    let today = ownhealth_core::access::today();
    let aom = majority(&mut tx, perm.profile.household_id).await?;
    let with = |birth_date: Option<NaiveDate>| {
        let mut who = perm.profile.clone();
        who.birth_date = birth_date;
        who
    };
    // Her claim ends the guardians' access only while she is of age (household::claim_profile).
    if perm.profile.user_id.is_none()
        && household::at_majority(&with(born), aom, today)
        && !household::at_majority(&with(birth), aom, today)
    {
        return Err(detail(
            StatusCode::CONFLICT,
            "of_age",
            "This person is of age, so guardian access ends when they claim the profile: the birth date cannot be removed or moved to a minor's age.",
        ));
    }
    // Free until genome (or protected family-hint sharing): once present, a minor's birth date is
    // frozen both ways and an adult's cannot be cleared or turned into a minor's age.
    if birth != born
        && (with(born).is_minor(today, aom) || with(birth).is_minor(today, aom) || birth.is_none())
        && birth_date_drives_minor_gate(&mut tx, perm.profile.id).await?
    {
        return Err(detail(
            StatusCode::CONFLICT,
            "minor",
            "Once a profile has genome data or family sharing, a minor's birth date cannot be changed, and an adult's cannot be removed or set to a minor's age: genome findings and family hints depend on it.",
        ));
    }
    step_up(&mut tx, &p).await?;
    let (before, after) = household::set_identity(
        &mut tx,
        perm.profile.id,
        &household::Identity {
            display_name: body.display_name,
            birth_date: birth,
            sex_at_birth: body.sex_at_birth,
            country: body.country.map(|c| c.to_ascii_uppercase()),
        },
    )
    .await
    .map_err(fail)?;
    let mut changes = after.changes(&before);
    if let Some(deceased) = body.deceased
        && deceased != was_deceased
    {
        sqlx::query("update profile set deceased = $2 where id = $1")
            .bind(perm.profile.id)
            .bind(deceased)
            .execute(&mut *tx)
            .await?;
        changes.push(("deceased", format!("deceased={was_deceased}>{deceased}")));
    }
    if let (Some(me), Some(own)) = (p.user_id, perm.profile.user_id)
        && me == own
    {
        let follows = household::follow_own_name(
            &mut tx,
            me,
            perm.profile.household_id,
            perm.profile.relationship.as_deref() == Some("self"),
            &before.display_name,
            &after.display_name,
        )
        .await
        .map_err(fail)?;
        changes.extend(follows);
    }
    if !changes.is_empty() {
        let summary: Vec<&str> = changes.iter().map(|(_, part)| part.as_str()).collect();
        audit(
            &mut tx,
            &p,
            Audit {
                args_summary: Some(summary.join(";")),
                ..Audit::new("profile_change", "PUT /api/profiles/identity", Some(perm.profile.id))
            },
        )
        .await?;
    }
    tx.commit().await?;
    let changed: Vec<&str> = changes.iter().map(|(k, _)| *k).collect();
    ok(json!({"ok": true, "slug": perm.profile.slug, "changed": changed}))
}

// ------------------------------------------------------ locks, sensitive switches ----

#[derive(Debug, Deserialize)]
struct LocksIn {
    locks: Vec<String>,
}

/// Categories switched off for everyone but the owner. Removing a lock needs step-up.
async fn put_locks(
    State(rt): State<Runtime>,
    SessionCaller(p): SessionCaller,
    Path(profile): Path<String>,
    Body(body): Body<LocksIn>,
) -> R {
    let mut tx = rt.pool.begin().await?;
    let perm = manage(&mut tx, &p, &profile).await?;
    let new = scope_set(&body.locks);
    let unknown: Scopes = new.difference(&all_scopes()).cloned().collect();
    if !unknown.is_empty() {
        return Err(detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "bad_input",
            &format!("Unknown scopes {}", py_list(&unknown)),
        ));
    }
    if perm.profile.locks().difference(&new).next().is_some() {
        step_up(&mut tx, &p).await?;
    }
    set_locks(&mut tx, perm.profile.id, &new).await?;
    let joined = new.iter().cloned().collect::<Vec<_>>().join(",");
    audit(
        &mut tx,
        &p,
        Audit {
            args_summary: Some(joined),
            ..Audit::new("lock_change", "PUT /api/profiles/locks", Some(perm.profile.id))
        },
    )
    .await?;
    tx.commit().await?;
    ok(json!({"ok": true, "locks": new}))
}

#[derive(Debug, Deserialize)]
struct SensitiveIn {
    #[serde(default)]
    ui: Option<bool>,
    #[serde(default)]
    agents: Option<bool>,
}

fn py_opt_bool(b: Option<bool>) -> &'static str {
    match b {
        Some(true) => "True",
        Some(false) => "False",
        None => "None",
    }
}

/// The two consents for sensitive genome findings: show them in the app, share them with agents.
async fn put_sensitive(
    State(rt): State<Runtime>,
    SessionCaller(p): SessionCaller,
    Path(profile): Path<String>,
    Body(body): Body<SensitiveIn>,
) -> R {
    let mut tx = rt.pool.begin().await?;
    let perm = manage(&mut tx, &p, &profile).await?;
    let turning_on = (body.ui == Some(true) && !perm.profile.genome_sensitive_ui)
        || (body.agents == Some(true) && !perm.profile.genome_sensitive_agents);
    if turning_on {
        if perm.profile.is_minor(
            ownhealth_core::access::today(),
            majority(&mut tx, perm.profile.household_id).await?,
        ) {
            return Err(detail(
                StatusCode::CONFLICT,
                "minor",
                "Sensitive findings stay withheld until the age of majority.",
            ));
        }
        step_up(&mut tx, &p).await?;
    }
    set_genome_switches(&mut tx, perm.profile.id, body.ui, body.agents).await?;
    audit(
        &mut tx,
        &p,
        Audit {
            args_summary: Some(format!(
                "ui={};agents={}",
                py_opt_bool(body.ui),
                py_opt_bool(body.agents)
            )),
            ..Audit::new("consent_change", "PUT /api/profiles/sensitive", Some(perm.profile.id))
        },
    )
    .await?;
    let after = effective_permission(&mut tx, &p, perm.profile.id).await?.profile;
    tx.commit().await?;
    ok(json!({"ok": true, "ui": after.genome_sensitive_ui, "agents": after.genome_sensitive_agents}))
}

// ------------------------------------------------------------------- deletion ----

/// Own transaction, so the blob files go only after the rows are gone for good. The retries of the files
/// and folders that cannot go at once are queued in it too, so they survive a crash after the commit.
///
/// Before it, each of the profile's connections is revoked at its vendor, best effort (the delete
/// removes the tokens either way); the answer lists those outcomes under `connectors` when there are any.
async fn delete_profile_now(rt: &Runtime, p: &Principal, profile_id: Uuid, slug: &str, egress: &Egress) -> R<Value> {
    let revoked = connectors::revoke_before_delete(rt, p, profile_id, egress).await;
    let mut tx = rt.pool.begin().await?;
    let result: Deleted = household::delete_profile(&mut tx, profile_id).await.map_err(fail)?;
    // The profile's drops and filed copies in the folder inboxes. The demo never reads a folder, and
    // its stack shares the inbox folder with the real install, so a demo delete leaves it alone.
    let folders: Vec<(Value, bool)> = if rt.settings.demo {
        Vec::new()
    } else {
        result.folders.iter().map(|f| (f.config.clone(), f.own)).collect()
    };
    let forget_job = if folders.is_empty() {
        None
    } else {
        folder::queue_forget(&mut tx, result.household_id, slug, &folders).await?
    };
    // Orthanc knows no profiles: the sweep deletes the studies no record names now (slice 43), and
    // finishes later when Orthanc is down. A sweep that runs already may have read the record before
    // this delete, so this one is queued under a key of its own.
    if rt.settings.orthanc.is_some() {
        ownhealth_imaging::sweep::enqueue_after_delete(&mut tx, profile_id).await?;
    }
    audit(
        &mut tx,
        p,
        Audit {
            resource_type: Some("profile"),
            resource_ids: Some(vec![profile_id.to_string()]),
            rows_out: Some(i32::try_from(result.total_rows()).unwrap_or(i32::MAX)),
            ..Audit::new("purge", "DELETE /api/profiles", Some(profile_id))
        },
    )
    .await?;
    tx.commit().await?;
    // The key went with the rows; the keyring file loses it now, before any file goes, so a backup
    // taken before the delete no longer opens the profile's files once older copies of the keyring
    // are gone. When it cannot be written, the retry job stays whole and writes it.
    let keyring_left = match rewrite_keyring(rt).await {
        Ok(()) => false,
        Err(e) => {
            tracing::warn!(error = %e, "could not rewrite the keyring after a profile delete: a job retries it");
            true
        }
    };
    let (mut removed, mut stuck) = (0usize, Vec::new());
    let owner = ownhealth_core::blobs::BlobOwner::Profile(profile_id);
    // A backup copying the files now may still name every file of the profile: then they all stay,
    // and the retry job removes them once the copy is done.
    let mut guard = match removal_guard(rt).await {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(error = %e, "could not take the blob removal lock: a job removes the files");
            None
        }
    };
    for sha in &result.blobs {
        let Some(tx) = guard.as_mut() else {
            stuck.push(Value::from(sha.as_str()));
            continue;
        };
        // the deleted profile's copy, and the plain copy unless a writer of any owner claims the same
        // bytes now (`blobs::claim`)
        let removal =
            match ownhealth_core::blobs::claim(tx, owner, sha, ownhealth_core::blobs::ClaimMode::RemoveForgotten).await
            {
                Ok(ownhealth_core::blobs::Claimed::Remove(removal)) => removal,
                Ok(_) => {
                    stuck.push(Value::from(sha.as_str()));
                    continue;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "could not claim a blob for removal: a job retries it");
                    stuck.push(Value::from(sha.as_str()));
                    continue;
                }
            };
        // a row of another profile that came after the delete keeps the plain copy
        match ownhealth_core::blobs::unlink_unheld(tx, &rt.blobs, &removal).await {
            Ok(unlinked) => {
                removed += usize::from(unlinked.gone);
                // another writer or removal holds the plain copy's claim: the retry job comes back for it
                if unlinked.plain_busy {
                    stuck.push(Value::from(sha.as_str()));
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "blob delete failed: a job retries it");
                stuck.push(Value::from(sha.as_str()));
            }
        }
    }
    // The profile's key went with its rows, so its sealed files no longer open; the rest of them (a
    // file another profile also holds, which keeps its own copy) go with the profile's folder, and the
    // folders of its held mail and staged ancestor evidence go too. When a folder stays, or the
    // keyring above was not written, the retry job stays whole and finishes it.
    let mut folder_left = guard.is_none() || keyring_left;
    if guard.is_some() {
        if let Err(e) = rt.blobs.forget_profile(profile_id) {
            tracing::warn!(error = %e, "removing the profile's sealed files failed; they no longer open, a job retries it");
            folder_left = true;
        }
        for item in &result.pending {
            if let Err(e) = rt.blobs.forget_pending(*item) {
                tracing::warn!(error = %e, "removing a pending blob folder failed; they no longer open, a job retries it");
                folder_left = true;
            }
        }
    }
    if let Some(tx) = guard
        && let Err(e) = tx.commit().await
    {
        tracing::warn!(error = %e, "could not end the blob removal lock");
    }
    let failed = folder::forget_folders(&rt.pool, &rt.settings, result.household_id, slug, folders).await;
    let folders_pending = failed.len();
    let failed: Vec<Value> = failed
        .into_iter()
        .map(|(config, own)| json!({"config": config, "own": own}))
        .collect();
    if !folder_left {
        settle(rt, result.unlink_job, "blobs", stuck.clone()).await;
    }
    settle(rt, forget_job, "folders", failed).await;
    // what really happened to the files: removed now, and waiting for the retry
    let pending = stuck.len();
    // The delete is done: a failure from here on is only logged, never shown as a failed delete.
    let said = async {
        let mut conn = rt.pool.acquire().await?;
        audit(
            &mut conn,
            p,
            Audit {
                resource_type: Some("blob"),
                resource_ids: Some(vec![profile_id.to_string()]),
                rows_out: Some(i32::try_from(removed).unwrap_or(i32::MAX)),
                args_summary: Some(format!("blobs={removed} pending={pending}")),
                ..Audit::new("purge", "DELETE /api/profiles", Some(profile_id))
            },
        )
        .await
    }
    .await;
    if let Err(e) = said {
        tracing::warn!(
            error = ?e,
            profile_id = %profile_id,
            removed,
            pending,
            "could not audit what a done delete did with the files"
        );
    }
    let mut out = json!({"deleted": slug, "rows": result.rows_json(), "blobs": removed, "blobs_pending": pending, "folders_pending": folders_pending});
    if !revoked.is_empty() {
        out["connectors"] = Value::Array(revoked);
    }
    // keyring.json still holds the key until the retry writes it, so older backups still open the
    // profile's files: the page says so instead of saying the files are gone
    if keyring_left {
        out["keyring_pending"] = Value::Bool(true);
    }
    Ok(out)
}

/// The keyring file without the keys the profile deletes shredded (`keyfile::rewrite`).
async fn rewrite_keyring(rt: &Runtime) -> Result<(), ownhealth_core::Error> {
    let mut conn = rt.pool.acquire().await?;
    ownhealth_core::keyfile::rewrite(&mut conn, &rt.settings).await?;
    Ok(())
}

/// The removal side of the blob copy lock, in a transaction of its own: None while a backup copies
/// the files (`blobs::claim_folders`).
async fn removal_guard(
    rt: &Runtime,
) -> Result<Option<sqlx::Transaction<'static, sqlx::Postgres>>, ownhealth_core::Error> {
    let mut tx = rt.pool.begin().await?;
    let free = ownhealth_core::blobs::claim_folders(&mut tx).await?;
    Ok(free.then_some(tx))
}

/// After the delete's own try: drop the queued retry when nothing is left, or keep it with only what
/// is left under `key`. A failure here is only logged: the retry then redoes everything, and each step
/// of it is safe to repeat.
async fn settle(rt: &Runtime, job: Option<i64>, key: &str, left: Vec<Value>) {
    let Some(job) = job else { return };
    let done = if left.is_empty() {
        sqlx::query("delete from job where id = $1 and state = 'queued'")
            .bind(job)
            .execute(&rt.pool)
            .await
    } else {
        sqlx::query(
            "update job set payload = jsonb_set(payload, array[$2::text], $3) where id = $1 and state = 'queued'",
        )
        .bind(job)
        .bind(key)
        .bind(Value::Array(left))
        .execute(&rt.pool)
        .await
    };
    if let Err(e) = done {
        tracing::warn!(error = %e, job, "could not trim a delete's retry: it redoes everything");
    }
}

/// Hard delete of the profile's rows and files. `confirm` must repeat the slug. Older backups keep its
/// rows until they expire; their copies of its files no longer open once every older copy of the
/// keyring file is gone.
async fn delete_profile(
    State(rt): State<Runtime>,
    SessionCaller(p): SessionCaller,
    Path(profile): Path<String>,
    Query(q): Params,
    o: Option<Extension<EgressOverride>>,
) -> R {
    let mut c = Check::query();
    let confirm = required(&mut c, "confirm", q.get("confirm"));
    c.done()?;
    let confirm = confirm.unwrap_or_default();
    let perm = {
        let mut tx = rt.pool.begin().await?;
        step_up(&mut tx, &p).await?;
        let perm = manage(&mut tx, &p, &profile).await?;
        if confirm != perm.profile.slug {
            return Err(detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "confirm_mismatch",
                "Type the profile's short name.",
            ));
        }
        tx.commit().await?;
        perm
    };
    let egress = connectors::egress(&rt, &o);
    ok(delete_profile_now(&rt, &p, perm.profile.id, &perm.profile.slug, &egress).await?)
}

/// A query bool as pydantic reads it.
fn bool_param(c: &mut Check, field: &str, value: Option<&String>) -> bool {
    let Some(v) = value else { return false };
    match v.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "t" | "y" => true,
        "false" | "0" | "no" | "off" | "f" | "n" => false,
        _ => {
            c.push(
                "bool_parsing",
                field,
                "Input should be a valid boolean, unable to interpret input",
                json!(v),
            );
            false
        }
    }
}

/// Close my login; with `delete_profile=true` also hard-delete my own profile. `confirm` repeats my
/// name.
async fn delete_my_account(
    State(rt): State<Runtime>,
    SessionCaller(p): SessionCaller,
    Query(q): Params,
    o: Option<Extension<EgressOverride>>,
) -> R {
    let mut c = Check::query();
    let confirm = required(&mut c, "confirm", q.get("confirm"));
    let with_profile = bool_param(&mut c, "delete_profile", q.get("delete_profile"));
    c.done()?;
    let confirm = confirm.unwrap_or_default();
    let uid = p.user_id.ok_or_else(ApiError::unauthenticated)?;
    let own = {
        let mut tx = rt.pool.begin().await?;
        step_up(&mut tx, &p).await?;
        let name: Option<String> = sqlx::query_scalar("select display_name from app_user where id = $1")
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?;
        if Some(confirm.trim()) != name.as_deref() {
            return Err(detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "confirm_mismatch",
                "Type your name as shown.",
            ));
        }
        let own: Option<(Uuid, String)> = sqlx::query_as("select id, slug from profile where user_id = $1")
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?;
        if with_profile && let Some((_, slug)) = &own {
            manage(&mut tx, &p, slug).await?;
        }
        let except = own.as_ref().filter(|_| with_profile).map(|(id, _)| *id);
        let stranded = household::orphaned_profiles(&mut tx, uid, except).await?;
        if !stranded.is_empty() {
            return Err(fail(household::last_manager(stranded)));
        }
        tx.commit().await?;
        own
    };
    let mut deleted = Value::Null;
    if with_profile && let Some((id, slug)) = &own {
        deleted = delete_profile_now(&rt, &p, *id, slug, &connectors::egress(&rt, &o)).await?;
    }
    let mut tx = rt.pool.begin().await?;
    household::delete_account(&mut tx, uid).await.map_err(fail)?;
    audit(
        &mut tx,
        &p,
        Audit {
            resource_type: Some("user"),
            resource_ids: Some(vec![uid.to_string()]),
            ..Audit::new("account_delete", "DELETE /api/account", None)
        },
    )
    .await?;
    tx.commit().await?;
    Ok(answer(
        StatusCode::OK,
        json!({"ok": true, "profile_deleted": deleted}),
        &[delete_cookie(sessions::COOKIE)],
    ))
}

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/household", get(get_household))
        .route("/household/settings", put(put_settings))
        .route("/household/profiles", post(add_relative))
        .route("/household/invites", post(invite))
        .route("/household/members/{id}", put(rename_member).delete(remove_member))
        .route("/grants", put(put_grant).delete(delete_grant))
        .route("/profiles/{p}/locks", put(put_locks))
        .route("/profiles/{p}/sensitive", put(put_sensitive))
        .route("/profiles/{p}/identity", put(put_identity))
        .route("/profiles/{p}", delete(delete_profile))
        .route("/account", delete(delete_my_account))
}
