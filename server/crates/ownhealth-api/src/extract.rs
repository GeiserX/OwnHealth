//! The caller of a REST request (`api/_deps.get_principal`, `auth/deps.py`): session cookie or
//! dev auth, with the CSRF check. A PAT is refused here; it works only on /mcp.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum_extra::extract::CookieJar;
use ownhealth_auth::sessions::COOKIE;
use ownhealth_auth::{csrf, principal};
use ownhealth_core::access::{Permission, Principal, PrincipalKind, ProfileRef, require};
use ownhealth_core::{Error, Runtime};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::ApiError;

/// The resolved caller of a REST route.
#[derive(Debug, Clone)]
pub struct Caller(pub Principal);

impl Caller {
    /// `core.access.require` for `{p}` (slug, `me` or uuid).
    pub async fn require(
        &self,
        conn: &mut PgConnection,
        p: &str,
        scope: Option<&str>,
        action: Option<&str>,
    ) -> Result<Permission, ApiError> {
        let r = match Uuid::parse_str(p) {
            Ok(id) => ProfileRef::Id(id),
            Err(_) => ProfileRef::Name(p),
        };
        Ok(require(conn, &self.0, r, scope, action).await?)
    }
}

impl FromRequestParts<Runtime> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, rt: &Runtime) -> Result<Self, Self::Rejection> {
        let authorization = parts
            .headers
            .get(http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let jar = CookieJar::from_headers(&parts.headers);
        let secret = jar.get(COOKIE).map(|c| c.value().to_string());
        let mut conn = rt.pool.acquire().await?;
        let p = principal::resolve(&mut conn, &rt.settings, authorization.as_deref(), secret.as_deref())
            .await?
            .ok_or_else(ApiError::unauthenticated)?;
        if p.kind == PrincipalKind::Token {
            // A PAT works only on /mcp, where the review queue, limits and identity mode apply.
            return Err(Error::access_denied("forbidden", "Access tokens work only on /mcp. Use the web app.").into());
        }
        csrf::check(&parts.method, &parts.headers, &p, &rt.settings.base_url)?;
        // Commit independently of a read that may now be denied to the former guardian.
        if let Some(household) = p.household_id {
            ownhealth_core::handover::settle(&mut conn, household, ownhealth_core::access::today()).await?;
        }
        if let (PrincipalKind::Session | PrincipalKind::Dev, Some(user)) = (p.kind, p.user_id) {
            // break-glass: a request whose time has come opens (or ends) at the next request of a
            // person, and an open one of this caller counts from here on, its uses recorded. A settle
            // that fails stops no request: the minute sweep tries again, and an open request whose
            // time ran out reads nothing meanwhile (`break_glass::active`)
            if let Err(e) = ownhealth_core::break_glass::settle(&mut conn, None).await {
                tracing::warn!(error = %e, "could not settle break-glass requests");
            }
            let path = parts
                .extensions
                .get::<axum::extract::MatchedPath>()
                .map_or_else(|| parts.uri.path().to_string(), |m| m.as_str().to_string());
            ownhealth_core::break_glass::arm(user, rt.pool.clone(), format!("{} {path}", parts.method));
        }
        Ok(Caller(p))
    }
}

/// `auth.deps.SessionOnly`: a person in the browser (sessions and dev auth).
#[derive(Debug, Clone)]
pub struct SessionCaller(pub Principal);

impl FromRequestParts<Runtime> for SessionCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, rt: &Runtime) -> Result<Self, Self::Rejection> {
        let Caller(p) = Caller::from_request_parts(parts, rt).await?;
        Ok(SessionCaller(p))
    }
}

/// v0.2: a push inbox (Paperless webhook, iOS Shortcut, Health Auto Export) authenticated by its
/// source token, `Authorization: Bearer oh_ing_...` or `X-OwnHealth-Secret: oh_ing_...` (Paperless
/// workflows can set a header but not a bearer). 401 without a token, or for an unknown or disabled
/// source. The route checks `source.kind` itself.
#[derive(Debug, Clone)]
pub struct SourceCaller(pub ownhealth_core::sources::Source);

impl FromRequestParts<Runtime> for SourceCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, rt: &Runtime) -> Result<Self, Self::Rejection> {
        let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
        // a phone app or a webhook cannot log in: say which token and which header this route reads
        let how = if parts.uri.path().ends_with("/paperless") {
            "the X-OwnHealth-Secret header"
        } else {
            "the Authorization: Bearer header"
        };
        let refused = |why: &str| {
            ApiError::new(
                axum::http::StatusCode::UNAUTHORIZED,
                "bad_push_token",
                format!("{why} It goes in {how}."),
            )
        };
        let invalid = "This push token is not valid for any source. Make a new one on the Inbox page.";
        let token = header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .or_else(|| header("x-ownhealth-secret"))
            .filter(|t| t.starts_with(ownhealth_core::sources::TOKEN_PREFIX))
            .ok_or_else(|| refused(invalid))?;
        let mut conn = rt.pool.acquire().await?;
        match ownhealth_core::sources::source_for_token(&mut conn, token).await? {
            Some(s) if s.enabled => Ok(SourceCaller(s)),
            Some(_) => Err(refused("This source is switched off. Turn it on on the Inbox page.")),
            None => Err(refused(invalid)),
        }
    }
}
