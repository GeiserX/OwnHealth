//! Enrollment and handover are separate events. A household setting keyed by immutable profile
//! ID preserves the decision through relationship corrections and a later change of threshold.
//! Legacy children have no setting. Their original transfer already left a consent audit marker.

use crate::Result;
use crate::access::{Profile, get_profile, majority, set_genome_switches};
use crate::audit::{AuditEvent, write_audit};
use chrono::NaiveDate;
use sqlx::{Connection, PgConnection};
use uuid::Uuid;

pub fn key(id: Uuid) -> String {
    format!("majority_pending:{id}")
}

pub async fn remember(conn: &mut PgConnection, profile: &Profile, pending: bool) -> Result<()> {
    sqlx::query(
        "insert into household_setting (household_id,key,value) values ($1,$2,to_jsonb($3::boolean))
        on conflict (household_id,key) do update set value=excluded.value",
    )
    .bind(profile.household_id)
    .bind(key(profile.id))
    .bind(pending)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn pending(conn: &mut PgConnection, profile: &Profile) -> Result<bool> {
    let saved: Option<bool> =
        sqlx::query_scalar("select value::boolean from household_setting where household_id=$1 and key=$2")
            .bind(profile.household_id)
            .bind(key(profile.id))
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(saved) = saved {
        return Ok(saved);
    }
    if profile.relationship.as_deref() != Some("child") {
        return Ok(false);
    }
    Ok(!sqlx::query_scalar::<_,bool>("select exists(select 1 from audit_event where profile_id=$1 and action='consent_change' and args_summary='ui=False;agents=False;majority')")
        .bind(profile.id).fetch_one(conn).await?)
}

/// Serialize on the profile, then re-read the marker. A grant given back by the adult survives.
/// The read must fail if settlement fails. Nested callers are already inside a transaction.
pub async fn settle(conn: &mut PgConnection, household: Uuid, on: NaiveDate) -> Result<()> {
    let candidates: Vec<Uuid> = sqlx::query_scalar(
        "select p.id from profile p left join household_setting s on s.household_id=p.household_id
         and s.key='majority_pending:'||p.id::text where p.household_id=$1 and p.user_id is not null
         and p.birth_date is not null and coalesce(s.value::boolean,p.relationship='child') order by p.id",
    )
    .bind(household)
    .fetch_all(&mut *conn)
    .await?;
    if candidates.is_empty() {
        return Ok(());
    }
    let years = majority(conn, household).await?;
    for id in candidates {
        let Some(profile) = get_profile(conn, id).await? else {
            continue;
        };
        if profile.is_minor(on, years) || !pending(conn, &profile).await? {
            continue;
        }
        let mut tx = conn.begin().await?;
        sqlx::query("select id from profile where id=$1 for update")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if let Some(p) = get_profile(&mut tx, id).await?
            && let Some(user) = p.user_id
            && p.birth_date.is_some()
            && !p.is_minor(on, majority(&mut tx, household).await?)
            && pending(&mut tx, &p).await?
        {
            finish(&mut tx, &p, user).await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

/// Caller holds the profile row lock and has checked the pending state and birthday.
pub async fn finish(conn: &mut PgConnection, profile: &Profile, user_id: Uuid) -> Result<()> {
    let profile_id = profile.id;
    remember(conn, profile, false).await?;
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
            args.push_str(&format!(";expires={}", crate::pyjson::pydantic_datetime_utc(&at)));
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
