//! The instance's own settings, for the person who runs it (`ownhealth_core::instance`).
//!
//! Every route here is an operator route in [`crate::surface`]: the router refuses anyone else before
//! a handler runs, and each handler checks again. A household owner manages their household on the
//! family and inbox pages; what belongs to the instance (who may found a household, what each household
//! may use of the host, who runs the server) is decided here only.
//!
//! | Route | What |
//! |---|---|
//! | `GET /instance` | the households on this server and what each may use of the host |
//! | `PUT /instance/households/{id}/host-access` | `{private_network, local_files, drop_dir, imaging}` (step-up) |
//! | `PUT /instance/operator` | `{user_id}`: hand the role to another login of the operator's household (step-up) |
//! | `GET /instance/enrollments` | the open household enrollment links (never their codes) |
//! | `POST /instance/enrollments` | `{display_name, locale}`: a single-use link, valid 7 days (step-up) |
//! | `DELETE /instance/enrollments/{id}` | cancel an open link |

use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, put};
use ownhealth_auth::household;
use ownhealth_auth::sessions;
use ownhealth_core::access::Principal;
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::instance::{self, HostAccess};
use ownhealth_core::pyjson::pydantic_datetime_utc;
use ownhealth_core::{Error, Runtime};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::auth::{Body, Check, R, answer, ok};
use crate::error::ApiError;
use crate::extract::SessionCaller;

pub fn router() -> Router<Runtime> {
    Router::new()
        .route("/instance", get(overview))
        .route("/instance/households/{id}/host-access", put(put_host_access))
        .route("/instance/operator", put(put_operator))
        .route("/instance/enrollments", get(list_enrollments).post(issue_enrollment))
        .route("/instance/enrollments/{id}", delete(cancel_enrollment))
}

async fn operator(conn: &mut PgConnection, p: &Principal) -> R<Uuid> {
    Ok(instance::require_operator(conn, p.user_id).await?)
}

async fn audit(conn: &mut PgConnection, p: &Principal, action: &str, kind: &str, id: String) -> R<()> {
    write_audit(
        conn,
        &AuditEvent {
            actor_id: p.user_id,
            tool: Some("instance".into()),
            resource_type: Some(kind.into()),
            resource_ids: Some(vec![id]),
            ..AuditEvent::new("user", "ui", action)
        },
    )
    .await?;
    Ok(())
}

fn unknown_household() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", "No household has that id.")
}

#[derive(sqlx::FromRow)]
struct HouseholdRow {
    id: Uuid,
    name: String,
    created_at: chrono::DateTime<chrono::Utc>,
    open_logins: i64,
    private_network: Option<bool>,
    local_files: Option<bool>,
    drop_dir: Option<String>,
    imaging: Option<bool>,
}

/// The households on this server: name, when it was founded, how many open logins it has, and what it
/// may use of the host. Never a profile, a person or a record of another household.
async fn overview(State(rt): State<Runtime>, SessionCaller(p): SessionCaller) -> R {
    let mut tx = rt.pool.begin().await?;
    let me = operator(&mut tx, &p).await?;
    let a = instance::authority(&mut tx).await?;
    let mine: Uuid = sqlx::query_scalar("select household_id from app_user where id = $1")
        .bind(me)
        .fetch_one(&mut *tx)
        .await?;
    let rows: Vec<HouseholdRow> = sqlx::query_as(
        "select h.id, h.name, h.created_at, \
         (select count(*) from app_user u where u.household_id = h.id and u.disabled_at is null) as open_logins, \
         a.private_network, a.local_files, a.drop_dir, a.imaging \
         from household h left join household_host_access a on a.household_id = h.id order by h.created_at, h.id",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut households = Vec::new();
    for r in rows {
        let access = if a.hosts_households {
            HostAccess {
                private_network: r.private_network.unwrap_or(false),
                local_files: r.local_files.unwrap_or(false),
                drop_dir: r.drop_dir,
                imaging: r.imaging.unwrap_or(false),
            }
        } else {
            HostAccess::full()
        };
        households.push(json!({
            "id": r.id,
            "name": r.name,
            "created_at": pydantic_datetime_utc(&r.created_at),
            "open_logins": r.open_logins,
            "yours": r.id == mine,
            "host_access": access,
        }));
    }
    tx.commit().await?;
    ok(json!({
        "hosts_households": a.hosts_households,
        "inbox_dir_set": rt.settings.inbox_dir.is_some(),
        "imaging_on": rt.settings.orthanc.is_some(),
        "households": households,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostAccessIn {
    private_network: bool,
    local_files: bool,
    #[serde(default)]
    drop_dir: Option<String>,
    imaging: bool,
}

/// What one household may use of the host. Before any other household joined, the operator's own
/// household uses everything and there is nothing to set.
async fn put_host_access(
    State(rt): State<Runtime>,
    SessionCaller(p): SessionCaller,
    Path(id): Path<String>,
    Body(b): Body<HostAccessIn>,
) -> R {
    let household = Uuid::parse_str(&id).map_err(|_| unknown_household())?;
    let mut tx = rt.pool.begin().await?;
    let me = operator(&mut tx, &p).await?;
    sessions::require_step_up(&mut tx, &p, sessions::STEP_UP_SECONDS).await?;
    if !instance::authority(&mut tx).await?.hosts_households {
        return Err(Error::Invalid(
            "this server hosts one household, which uses everything; there is nothing to set until another joins"
                .into(),
        )
        .into());
    }
    let granted = instance::grant_host_access(
        &mut tx,
        me,
        household,
        &HostAccess {
            private_network: b.private_network,
            local_files: b.local_files,
            drop_dir: b.drop_dir,
            imaging: b.imaging,
        },
    )
    .await?;
    audit(&mut tx, &p, "host_access", "household", household.to_string()).await?;
    tx.commit().await?;
    ok(json!({"household_id": household, "host_access": granted}))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OperatorIn {
    user_id: Uuid,
}

/// Hand the role to another open login of the operator's own household. The links the operator issued
/// stop working. Handing it to someone in another household is a host command
/// (`ownhealth operator --user <id>`), never a click.
async fn put_operator(State(rt): State<Runtime>, SessionCaller(p): SessionCaller, Body(b): Body<OperatorIn>) -> R {
    let mut tx = rt.pool.begin().await?;
    let me = operator(&mut tx, &p).await?;
    sessions::require_step_up(&mut tx, &p, sessions::STEP_UP_SECONDS).await?;
    let same: bool = sqlx::query_scalar(
        "select exists (select 1 from app_user a join app_user b on b.household_id = a.household_id \
         where a.id = $1 and b.id = $2 and b.disabled_at is null)",
    )
    .bind(me)
    .bind(b.user_id)
    .fetch_one(&mut *tx)
    .await?;
    if !same {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "unknown_user",
            "No open login of your household has that id.",
        )
        .into());
    }
    instance::transfer_operator(&mut tx, me, b.user_id).await?;
    audit(&mut tx, &p, "operator_transfer", "user", b.user_id.to_string()).await?;
    tx.commit().await?;
    ok(json!({"operator": b.user_id}))
}

/// The open household enrollment links the operator issued (never their codes).
async fn list_enrollments(State(rt): State<Runtime>, SessionCaller(p): SessionCaller) -> R {
    let mut tx = rt.pool.begin().await?;
    let me = operator(&mut tx, &p).await?;
    let open = household::open_household_enrollments(&mut tx, me).await?;
    tx.commit().await?;
    let rows: Vec<Value> = open
        .into_iter()
        .map(|e| {
            json!({
                "id": e.id,
                "display_name": e.display_name,
                "created_at": pydantic_datetime_utc(&e.created_at),
                "expires_at": pydantic_datetime_utc(&e.expires_at),
            })
        })
        .collect();
    ok(json!({"enrollments": rows}))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollmentIn {
    display_name: String,
    #[serde(default = "es")]
    locale: String,
}

fn es() -> String {
    "es".into()
}

/// A single-use link, valid 7 days, for one person to found a household of their own on this server:
/// their own login, profile, keys, grants and agent tokens, invisible to this household and it to them.
/// The code goes in the link's fragment, which no browser sends to a server or a proxy log.
async fn issue_enrollment(
    State(rt): State<Runtime>,
    SessionCaller(p): SessionCaller,
    Body(body): Body<EnrollmentIn>,
) -> R {
    Check::body()
        .len("display_name", Some(&body.display_name), 1, 80)
        .literal("locale", Some(&body.locale), &ownhealth_core::langs::LANGS)
        .done()?;
    let mut tx = rt.pool.begin().await?;
    let me = operator(&mut tx, &p).await?;
    sessions::require_step_up(&mut tx, &p, sessions::STEP_UP_SECONDS).await?;
    let (id, code) = household::issue_household_enrollment(&mut tx, me, &body.display_name, &body.locale).await?;
    audit(
        &mut tx,
        &p,
        "household_enrollment",
        "household_enrollment",
        id.to_string(),
    )
    .await?;
    tx.commit().await?;
    Ok(answer(
        StatusCode::CREATED,
        json!({
            "id": id,
            "code": code,
            "url": format!("{}/join#code={code}", rt.settings.base_url.trim_end_matches('/')),
            "expires_in_days": household::HOUSEHOLD_ENROLL_TTL_DAYS,
        }),
        &[],
    ))
}

/// Cancel one of the operator's open links.
async fn cancel_enrollment(State(rt): State<Runtime>, SessionCaller(p): SessionCaller, Path(id): Path<String>) -> R {
    let Ok(id) = Uuid::parse_str(&id) else {
        return Err(ApiError::not_found().into());
    };
    let mut tx = rt.pool.begin().await?;
    let me = operator(&mut tx, &p).await?;
    if !household::cancel_household_enrollment(&mut tx, me, id).await? {
        return Err(ApiError::not_found().into());
    }
    audit(
        &mut tx,
        &p,
        "household_enrollment_cancel",
        "household_enrollment",
        id.to_string(),
    )
    .await?;
    tx.commit().await?;
    ok(json!({"ok": true}))
}
