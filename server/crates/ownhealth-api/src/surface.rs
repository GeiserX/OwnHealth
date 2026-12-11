//! Who may call each part of the server: one table for every REST route and every MCP tool, resource
//! and prompt, checked against the router itself.
//!
//! A server hosts several households. Most of what it serves belongs to one household and is reached
//! through that household's grants; a few things belong to the server (who may found a household, what
//! each household may use of the host, the whole audit chain), and only the person who runs it, the
//! instance operator (`ownhealth_core::instance`), reaches those. Each route says which it is here,
//! once:
//!
//! - [`ROUTES`] names the class of every method of every path the app serves.
//! - [`enforce`] runs before every route. It refuses a route that is not in the table (500
//!   `unclassified_route`), and refuses an operator route to anyone but the operator before the
//!   handler runs (each handler checks again).
//! - [`verify`] reads the paths from the built router and asks each method of each path which class it
//!   has. The server refuses to start, and a test fails, when a routed method has no class or a class
//!   names a method that is not routed.
//! - [`MCP`] does the same for the agent surface, checked against the tool, resource and prompt
//!   registries of `ownhealth-mcp`.
//!
//! The household isolation walk (`ownhealth/tests/household_isolation.rs`) walks every entry of both
//! tables and fails on one it has no fixture for.

use std::collections::BTreeSet;

use axum::Router;
use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum_extra::extract::CookieJar;
use ownhealth_auth::principal;
use ownhealth_auth::sessions::COOKIE;
use ownhealth_core::Runtime;
use ownhealth_core::access::PrincipalKind;
use ownhealth_core::instance;
use tower::ServiceExt;

use crate::ApiError;

/// Who may call a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Surface {
    /// Anyone: health probes, OAuth metadata, sign-in and enrollment ceremonies (each checks the code
    /// or credential it is given). Answers nothing of a household to a caller without one.
    Public,
    /// A bearer link the URL carries (a share link, a calendar feed, an imaging viewer session). The
    /// link names one profile and checks that its maker may still share it.
    Link,
    /// A signed-in person. Reaches only rows of their own household, through its grants.
    Household,
    /// The instance operator only, checked by [`enforce`] before the handler.
    Operator,
    /// A push source's token. Writes only into that source's household.
    Push,
    /// An agent's token on /mcp. Each tool, resource and prompt is classified in [`MCP`].
    Agent,
}

impl Surface {
    pub fn name(self) -> &'static str {
        match self {
            Surface::Public => "public",
            Surface::Link => "link",
            Surface::Household => "household",
            Surface::Operator => "operator",
            Surface::Push => "push",
            Surface::Agent => "agent",
        }
    }
}

use Surface::{Agent, Household, Link, Operator, Public, Push};

/// Every route: (methods, path as the router matches it, class). `*` is a route that answers every
/// method; HEAD follows GET unless it is listed. Sorted by path.
pub const ROUTES: &[(&str, &str, Surface)] = &[
    ("GET", "/.well-known/oauth-authorization-server", Public),
    ("GET", "/.well-known/oauth-protected-resource", Public),
    ("GET", "/.well-known/oauth-protected-resource/mcp", Public),
    ("DELETE", "/api/account", Household),
    ("POST", "/api/aliases", Household),
    ("GET", "/api/audit", Household),
    ("GET", "/api/audit/chain", Operator),
    ("GET", "/api/audit/integrity", Household),
    ("GET", "/api/audit/who", Household),
    ("POST", "/api/auth/enroll/begin", Public),
    ("POST", "/api/auth/enroll/finish", Public),
    ("POST", "/api/auth/enroll/password", Public),
    ("POST", "/api/auth/household-enroll/begin", Public),
    ("POST", "/api/auth/household-enroll/finish", Public),
    ("POST", "/api/auth/household-enroll/info", Public),
    ("POST", "/api/auth/household-enroll/password", Public),
    ("GET", "/api/auth/invite/{code}", Public),
    ("POST", "/api/auth/login/begin", Public),
    ("POST", "/api/auth/login/finish", Public),
    ("POST", "/api/auth/logout", Public),
    ("GET", "/api/auth/oidc/callback", Public),
    ("GET", "/api/auth/oidc/login", Public),
    ("GET", "/api/auth/passkeys", Household),
    ("POST", "/api/auth/passkeys/begin", Household),
    ("POST", "/api/auth/passkeys/finish", Household),
    ("DELETE", "/api/auth/passkeys/{credential_id}", Household),
    ("POST", "/api/auth/password/login", Public),
    ("POST", "/api/auth/recovery", Public),
    ("POST", "/api/auth/recovery-codes", Household),
    ("POST", "/api/auth/setup/begin", Public),
    ("POST", "/api/auth/setup/finish", Public),
    ("POST", "/api/auth/setup/password", Public),
    ("GET", "/api/auth/state", Public),
    ("POST", "/api/auth/step-up/begin", Household),
    ("POST", "/api/auth/step-up/finish", Household),
    ("GET POST", "/api/brands", Household),
    ("GET", "/api/break-glass", Household),
    ("POST", "/api/break-glass/requests", Household),
    ("GET", "/api/break-glass/requests/{id}", Household),
    ("GET", "/api/connectors/callback", Public),
    ("GET POST", "/api/connectors/clients", Household),
    ("DELETE", "/api/connectors/clients/{id}", Household),
    ("POST", "/api/connectors/launch/{kind}", Household),
    ("GET", "/api/connectors/profiles", Household),
    ("DELETE", "/api/connectors/{id}", Household),
    ("POST", "/api/connectors/{id}/hide", Household),
    ("POST", "/api/connectors/{id}/reconnect", Household),
    ("GET", "/api/documents/{document_id}", Household),
    ("POST", "/api/documents/{document_id}/assign", Household),
    ("GET", "/api/documents/{document_id}/file", Household),
    ("GET", "/api/documents/{document_id}/pages/{page_no}/words", Household),
    ("GET", "/api/documents/{document_id}/pages/{page}", Household),
    ("POST", "/api/documents/{document_id}/retract", Household),
    ("GET", "/api/genome/carrier-couple", Household),
    ("PUT DELETE", "/api/grants", Household),
    ("GET", "/api/household", Household),
    ("POST", "/api/household/invites", Household),
    ("POST", "/api/household/profiles", Household),
    ("PUT", "/api/household/settings", Household),
    ("GET HEAD", "/api/ics/{file}", Link),
    ("POST", "/api/imaging/import", Household),
    ("DELETE", "/api/imaging/imports/{import_id}", Household),
    ("POST", "/api/imports", Household),
    ("GET", "/api/imports/review/{proposal_id}", Household),
    ("GET POST", "/api/inboxes", Household),
    ("GET", "/api/inboxes/health", Household),
    ("GET", "/api/inboxes/quarantine", Household),
    ("DELETE", "/api/inboxes/quarantine/{id}", Household),
    ("POST", "/api/inboxes/quarantine/{id}/release", Household),
    ("GET PATCH DELETE", "/api/inboxes/{id}", Household),
    ("GET", "/api/inboxes/{id}/health", Household),
    ("GET", "/api/inboxes/{id}/runs", Household),
    ("GET POST", "/api/inboxes/{id}/senders", Household),
    ("POST", "/api/inboxes/{id}/sync", Household),
    ("POST", "/api/inboxes/{id}/token", Household),
    ("POST", "/api/ingest/health-auto-export", Push),
    ("POST", "/api/ingest/paperless", Push),
    ("POST", "/api/ingest/share", Household),
    ("POST", "/api/ingest/shortcut", Push),
    ("GET", "/api/instance", Operator),
    ("GET POST", "/api/instance/enrollments", Operator),
    ("DELETE", "/api/instance/enrollments/{id}", Operator),
    ("PUT", "/api/instance/households/{id}/host-access", Operator),
    ("PUT", "/api/instance/operator", Operator),
    ("GET", "/api/jobs", Household),
    ("GET", "/api/mcp/session-report", Household),
    ("PUT", "/api/mcp/session-report/consent", Household),
    ("GET", "/api/me", Household),
    ("GET", "/api/notifications", Household),
    ("POST", "/api/notifications/read", Household),
    ("GET", "/api/oauth/consents", Household),
    ("DELETE", "/api/oauth/consents/{id}", Household),
    ("GET", "/api/oauth/requests/{id}", Household),
    ("POST", "/api/oauth/requests/{id}/approve", Household),
    ("POST", "/api/oauth/requests/{id}/deny", Household),
    ("DELETE", "/api/pdf-passwords/{id}", Household),
    ("GET", "/api/profiles", Household),
    ("DELETE", "/api/profiles/{p}", Household),
    ("GET POST", "/api/profiles/{p}/appointments", Household),
    ("GET", "/api/profiles/{p}/appointments/{appointment_id}", Household),
    (
        "POST",
        "/api/profiles/{p}/appointments/{appointment_id}/correct",
        Household,
    ),
    (
        "POST",
        "/api/profiles/{p}/appointments/{appointment_id}/retract",
        Household,
    ),
    ("GET", "/api/profiles/{p}/break-glass", Household),
    ("PUT DELETE", "/api/profiles/{p}/break-glass/contacts/{user}", Household),
    ("POST", "/api/profiles/{p}/break-glass/requests/{id}/cancel", Household),
    ("POST", "/api/profiles/{p}/break-glass/requests/{id}/revoke", Household),
    ("GET", "/api/profiles/{p}/calculators", Household),
    ("GET POST", "/api/profiles/{p}/calendar-feeds", Household),
    ("PATCH DELETE", "/api/profiles/{p}/calendar-feeds/{id}", Household),
    ("GET", "/api/profiles/{p}/cgm/summary", Household),
    ("GET POST", "/api/profiles/{p}/cycle", Household),
    ("GET", "/api/profiles/{p}/cycle/{entry_id}", Household),
    ("POST", "/api/profiles/{p}/cycle/{entry_id}/correct", Household),
    ("POST", "/api/profiles/{p}/cycle/{entry_id}/retract", Household),
    ("GET", "/api/profiles/{p}/dashboard", Household),
    ("GET POST", "/api/profiles/{p}/directives", Household),
    ("GET", "/api/profiles/{p}/directives/{directive_id}", Household),
    ("POST", "/api/profiles/{p}/directives/{directive_id}/correct", Household),
    ("POST", "/api/profiles/{p}/directives/{directive_id}/retract", Household),
    ("GET", "/api/profiles/{p}/documents", Household),
    ("GET", "/api/profiles/{p}/drug-check", Household),
    ("GET", "/api/profiles/{p}/due", Household),
    ("POST DELETE", "/api/profiles/{p}/due/{item_key}/decision", Household),
    ("POST", "/api/profiles/{p}/export", Household),
    ("GET POST", "/api/profiles/{p}/family", Household),
    ("GET PUT DELETE", "/api/profiles/{p}/family-shares", Household),
    ("GET", "/api/profiles/{p}/family/documents", Household),
    ("POST", "/api/profiles/{p}/family/edges", Household),
    ("PUT DELETE", "/api/profiles/{p}/family/edges/{id}", Household),
    ("GET POST", "/api/profiles/{p}/family/evidence", Household),
    ("POST", "/api/profiles/{p}/family/gedcom", Household),
    ("POST", "/api/profiles/{p}/family/gedcom/preview", Household),
    ("PUT DELETE", "/api/profiles/{p}/family/{id}", Household),
    ("POST", "/api/profiles/{p}/family/{id}/descendants", Household),
    ("POST", "/api/profiles/{p}/family/{id}/documents", Household),
    ("GET", "/api/profiles/{p}/family/{id}/documents/{doc}", Household),
    ("GET", "/api/profiles/{p}/gaps", Household),
    ("GET", "/api/profiles/{p}/gaps/{key}/letter.pdf", Household),
    ("GET", "/api/profiles/{p}/genome", Household),
    ("POST", "/api/profiles/{p}/genome/consent", Household),
    ("GET", "/api/profiles/{p}/genome/events", Household),
    ("GET", "/api/profiles/{p}/genome/variant", Household),
    ("GET POST", "/api/profiles/{p}/ice", Household),
    ("PUT", "/api/profiles/{p}/identity", Household),
    ("POST", "/api/profiles/{p}/imaging/studies/{uid}/open", Household),
    ("PUT", "/api/profiles/{p}/locks", Household),
    ("POST", "/api/profiles/{p}/manual-observations", Household),
    ("GET", "/api/profiles/{p}/next-draw", Household),
    ("GET", "/api/profiles/{p}/next-draw.pdf", Household),
    ("GET POST", "/api/profiles/{p}/notes", Household),
    ("GET", "/api/profiles/{p}/notes/{note_id}", Household),
    ("POST", "/api/profiles/{p}/notes/{note_id}/correct", Household),
    ("POST", "/api/profiles/{p}/notes/{note_id}/retract", Household),
    ("GET", "/api/profiles/{p}/observations", Household),
    ("GET", "/api/profiles/{p}/pedigree", Household),
    ("GET PUT", "/api/profiles/{p}/prevention-answers", Household),
    (
        "POST",
        "/api/profiles/{p}/records/medication/{record_id}/label",
        Household,
    ),
    ("GET POST", "/api/profiles/{p}/records/{kind}", Household),
    ("GET", "/api/profiles/{p}/records/{kind}/{record_id}", Household),
    (
        "POST",
        "/api/profiles/{p}/records/{kind}/{record_id}/correct",
        Household,
    ),
    (
        "POST",
        "/api/profiles/{p}/records/{kind}/{record_id}/retract",
        Household,
    ),
    ("PUT", "/api/profiles/{p}/sensitive", Household),
    ("GET POST", "/api/profiles/{p}/shl", Household),
    ("DELETE", "/api/profiles/{p}/shl/{id}", Household),
    ("GET", "/api/profiles/{p}/shl/{id}/access", Household),
    ("GET", "/api/profiles/{p}/status", Household),
    ("POST", "/api/profiles/{p}/summary.pdf", Household),
    ("GET POST", "/api/profiles/{p}/supplement-plans", Household),
    ("GET", "/api/profiles/{p}/supplement-plans/{plan_id}", Household),
    (
        "POST",
        "/api/profiles/{p}/supplement-plans/{plan_id}/correct",
        Household,
    ),
    (
        "POST",
        "/api/profiles/{p}/supplement-plans/{plan_id}/retract",
        Household,
    ),
    ("GET", "/api/profiles/{p}/timeline", Household),
    ("GET", "/api/profiles/{p}/trend", Household),
    ("GET", "/api/profiles/{p}/vendor-scores", Household),
    ("GET", "/api/profiles/{p}/wearables/summary", Household),
    ("GET", "/api/profiles/{p}/wearables/{metric}", Household),
    ("GET", "/api/review", Household),
    ("POST", "/api/review/bulk-accept", Household),
    ("GET", "/api/review/{item_id}", Household),
    ("POST", "/api/review/{item_id}/accept", Household),
    ("POST", "/api/review/{item_id}/dismiss", Household),
    ("POST", "/api/review/{item_id}/reject", Household),
    ("POST", "/api/review/{item_id}/reopen", Household),
    ("GET", "/api/rules", Household),
    ("DELETE", "/api/senders/{id}", Household),
    ("POST", "/api/senders/{id}/pdf-passwords", Household),
    ("POST", "/api/shc", Household),
    ("POST OPTIONS", "/api/shl/{id}", Link),
    ("GET HEAD", "/api/shl/{id}/file/{ticket}", Link),
    ("GET HEAD", "/api/shl/{id}/ice", Link),
    ("GET", "/api/sources/{src_id}", Household),
    ("GET POST", "/api/tokens", Household),
    ("DELETE", "/api/tokens/{token_id}", Household),
    ("GET", "/api/tokens/{token_id}/usage", Household),
    ("GET", "/api/wearables/setup", Household),
    ("*", "/dicom-web", Link),
    ("*", "/dicom-web/", Link),
    ("*", "/dicom-web/{*rest}", Link),
    ("GET", "/healthz", Public),
    ("*", "/mcp", Agent),
    ("GET", "/oauth/authorize", Public),
    ("POST", "/oauth/token", Public),
    ("*", "/ohif", Link),
    ("*", "/ohif/", Link),
    ("*", "/ohif/{*rest}", Link),
    ("*", "/ow", Public),
    ("*", "/ow/", Public),
    ("*", "/ow/{*path}", Public),
    ("GET", "/readyz", Public),
];

/// What an agent's call reaches on /mcp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpScope {
    /// One profile the token is granted: the call names it, or the token's default is used. Another
    /// household's profile is refused like any profile the token was not granted.
    Profile,
    /// A row named by its id (a source, a document page): served only when the row's profile is one
    /// the token is granted.
    Row,
    /// What the token reaches, listed: only the token's own profiles.
    Listing,
    /// Reference text that carries no household's data (the rules, a prompt's wording).
    Reference,
}

/// Every MCP tool (`tool:`), resource or resource template (`resource:`) and prompt (`prompt:`).
pub const MCP: &[(&str, McpScope)] = &[
    ("tool:append_import_chunk", McpScope::Profile),
    ("tool:begin_import", McpScope::Profile),
    ("tool:check_drug", McpScope::Profile),
    ("tool:get_document_page", McpScope::Row),
    ("tool:get_family_history", McpScope::Profile),
    ("tool:get_genome_findings", McpScope::Profile),
    ("tool:get_health_status", McpScope::Profile),
    ("tool:get_import_status", McpScope::Profile),
    ("tool:get_source", McpScope::Row),
    ("tool:get_timeline", McpScope::Profile),
    ("tool:get_trend", McpScope::Profile),
    ("tool:get_wearables", McpScope::Profile),
    ("tool:list_documents", McpScope::Profile),
    ("tool:list_genome_comparisons", McpScope::Profile),
    ("tool:list_pending_documents", McpScope::Profile),
    ("tool:list_profiles", McpScope::Listing),
    ("tool:list_records", McpScope::Profile),
    ("tool:lookup_variant", McpScope::Profile),
    ("tool:propose", McpScope::Profile),
    ("tool:propose_change", McpScope::Profile),
    ("tool:search_observations", McpScope::Profile),
    ("tool:submit_import", McpScope::Profile),
    ("resource:ownhealth://profiles", McpScope::Listing),
    ("resource:ownhealth://rules/{version}", McpScope::Reference),
    ("resource:ownhealth://source/{src_id}", McpScope::Row),
    ("resource:ownhealth://profile/{id}/status", McpScope::Profile),
    ("resource:ownhealth://profile/{id}/status.md", McpScope::Profile),
    ("resource:ownhealth://profile/{id}/access-log", McpScope::Profile),
    ("resource:ownhealth://profile/{id}/calculators", McpScope::Profile),
    ("prompt:check-before-new-drug", McpScope::Reference),
    ("prompt:prepare-doctor-visit", McpScope::Reference),
    ("prompt:what-to-measure-next", McpScope::Reference),
];

/// The resources an agent reads at a fixed address (the rest are templates `ownhealth-mcp` lists).
pub const MCP_FIXED_RESOURCES: [&str; 2] = ["ownhealth://profiles", "ownhealth://rules/{version}"];

/// The class of `method` on the route `path` (as the router matched it); None when unclassified.
pub fn classify(method: &Method, path: &str) -> Option<Surface> {
    let wanted = method.as_str();
    let listed = |m: &str| {
        ROUTES
            .iter()
            .find(|(ms, p, _)| *p == path && ms.split(' ').any(|x| x == m || x == "*"))
    };
    listed(wanted)
        .or_else(|| (method == Method::HEAD).then(|| listed("GET")).flatten())
        .map(|(_, _, s)| *s)
}

/// The class of a path served for every method (a `*` entry); None when unclassified.
fn classify_any(path: &str) -> Option<Surface> {
    ROUTES
        .iter()
        .find(|(ms, p, _)| *p == path && ms.split(' ').any(|x| x == "*"))
        .map(|(_, _, s)| *s)
}

/// The strictest class any method of `path` has: what a method the table does not list on a listed
/// path runs behind. Such a method is one the route does not serve ([`verify`] refuses to start the
/// server otherwise), so it gets the route's own 405, after the same checks as the route.
fn path_class(path: &str) -> Option<Surface> {
    let classes: Vec<Surface> = ROUTES
        .iter()
        .filter(|(_, p, _)| *p == path)
        .map(|(_, _, s)| *s)
        .collect();
    classes
        .iter()
        .find(|s| **s == Operator)
        .or_else(|| classes.first())
        .copied()
}

/// Marks a request [`verify`] sends: [`enforce`] answers it with the route's class and runs nothing
/// else. Only code in this process can set it; no header or body does.
#[derive(Debug, Clone, Copy)]
pub struct Probe;

/// The header a probe's answer carries the class in.
pub const CLASS_HEADER: &str = "x-ownhealth-surface";
/// The header a probe's answer carries the matched route in.
pub const ROUTE_HEADER: &str = "x-ownhealth-route";

/// The layer every route runs behind (`Router::route_layer` on the whole app).
pub async fn enforce(State(rt): State<Runtime>, req: Request, next: Next) -> Response {
    let path = req.extensions().get::<MatchedPath>().map(|m| m.as_str().to_owned());
    let class = path.as_deref().and_then(|p| classify(req.method(), p));
    if req.extensions().get::<Probe>().is_some() {
        let mut res = StatusCode::NO_CONTENT.into_response();
        let h = res.headers_mut();
        h.insert(
            CLASS_HEADER,
            HeaderValue::from_static(class.map_or("none", Surface::name)),
        );
        if let Some(v) = path.as_deref().and_then(|p| HeaderValue::from_str(p).ok()) {
            h.insert(ROUTE_HEADER, v);
        }
        return res;
    }
    // a method the route does not serve: the route answers 405, behind its path's checks
    let class = class.or_else(|| path.as_deref().and_then(path_class));
    match class {
        None => {
            tracing::error!(method = %req.method(), path = ?path, "a route without a class in surface::ROUTES");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unclassified_route",
                "This route has no access class, so it serves nothing.",
            )
            .into_response()
        }
        Some(Surface::Operator) => match operator_only(&rt, req.headers().clone()).await {
            Ok(()) => next.run(req).await,
            Err(e) => e.into_response(),
        },
        Some(_) => next.run(req).await,
    }
}

/// The caller is a person signed in as the instance operator. Takes the headers, not the request: a
/// request body is not `Sync`, so holding a reference to it across an await would make the layer's
/// future not `Send`.
async fn operator_only(rt: &Runtime, headers: axum::http::HeaderMap) -> Result<(), ApiError> {
    let authorization = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let jar = CookieJar::from_headers(&headers);
    let secret = jar.get(COOKIE).map(|c| c.value().to_string());
    let mut conn = rt.pool.acquire().await?;
    let p = principal::resolve(&mut conn, &rt.settings, authorization, secret.as_deref())
        .await?
        .ok_or_else(ApiError::unauthenticated)?;
    if p.kind == PrincipalKind::Token {
        return Err(ownhealth_core::Error::access_denied(
            "forbidden",
            "Access tokens work only on /mcp. Use the web app.",
        )
        .into());
    }
    instance::require_operator(&mut conn, p.user_id).await?;
    Ok(())
}

/// What one routed path serves: the methods it routes, or every method (a nested service such as
/// `/mcp` or the viewer's files).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Served {
    Methods(BTreeSet<String>),
    Any,
}

/// The paths `app` routes and the methods each serves, read from the router's own description: axum
/// lists each route's path (nested routers flattened to their full paths) and, for each method of a
/// route, whether a handler is there (`None` when not) and whether its fallback is axum's own 405
/// (`Default`) or a handler for every method (`any`). Method-not-allowed answers come from inside
/// the route, behind the same layers, so asking the router is the only way to tell them apart.
pub fn routed(app: &Router) -> Vec<(String, Served)> {
    let text = format!("{app:?}");
    // only the routes, not the fallback router
    let main = text.split("fallback_router").next().unwrap_or_default();
    let (routes, node) = main.split_once("node: Node").unwrap_or((main, ""));
    let mut paths = std::collections::BTreeMap::new();
    for piece in node.split("RouteId(").skip(1) {
        let (id, rest) = piece.split_at(piece.find(|c: char| !c.is_ascii_digit()).unwrap_or(0));
        if let Some(path) = rest.strip_prefix("): \"").and_then(|r| r.split('"').next())
            && !path.contains("__private__axum")
        {
            paths.insert(id.to_string(), path.to_string());
        }
    }
    let mut out = std::collections::BTreeMap::new();
    for piece in routes.split("RouteId(").skip(1) {
        let (id, rest) = piece.split_at(piece.find(|c: char| !c.is_ascii_digit()).unwrap_or(0));
        let Some(path) = paths.get(id) else { continue };
        let Some(rest) = rest.strip_prefix("): ") else { continue };
        let served = if let Some(fields) = rest.strip_prefix("MethodRouter(MethodRouter { ") {
            let (fields, fallback) = fields.split_once("fallback: ").unwrap_or((fields, "Default"));
            // `any(handler)` routes every method through the route's own fallback, which is then not
            // axum's default 405 answer
            if !fallback.starts_with("Default") {
                out.insert(path.clone(), Served::Any);
                continue;
            }
            Served::Methods(
                fields
                    .split(", ")
                    .filter_map(|f| f.split_once(": "))
                    .filter(|(_, v)| !v.starts_with("None"))
                    .map(|(m, _)| m.trim().to_ascii_uppercase())
                    .collect(),
            )
        } else {
            Served::Any
        };
        out.insert(path.clone(), served);
    }
    out.into_iter().collect()
}

/// A concrete path that matches `template`: each parameter filled with a value no static route uses.
fn sample(template: &str) -> String {
    template
        .split('/')
        .map(|seg| if seg.starts_with('{') { "zz-probe" } else { seg })
        .collect::<Vec<_>>()
        .join("/")
}

/// Every routed method of every path `app` serves has exactly one class, and every class names a routed
/// method: the problems, empty when the table and the router agree. Each routed method is also probed
/// through the app, so the class the layer applies is the one the table says.
pub async fn verify(app: &Router) -> Vec<String> {
    let mut problems = Vec::new();
    let served = routed(app);
    if served.len() < ROUTES.len() / 2 {
        problems.push(format!(
            "the router lists only {} paths: did axum change its description?",
            served.len()
        ));
    }
    for (path, what) in &served {
        let methods: Vec<String> = match what {
            Served::Any => vec!["GET".into()],
            Served::Methods(m) => m.iter().cloned().collect(),
        };
        if methods.is_empty() {
            problems.push(format!(
                "{path}: the router lists no method for it: did axum change its description?"
            ));
        }
        for m in methods {
            let Ok(method) = Method::from_bytes(m.as_bytes()) else {
                problems.push(format!("{m} {path}: not a method"));
                continue;
            };
            let mut req = match Request::builder()
                .method(method.clone())
                .uri(sample(path))
                .body(Body::empty())
            {
                Ok(r) => r,
                Err(e) => {
                    problems.push(format!("{method} {path}: {e}"));
                    continue;
                }
            };
            req.extensions_mut().insert(Probe);
            let res = match app.clone().oneshot(req).await {
                Ok(r) => r,
                Err(e) => match e {},
            };
            let header = |h: &str| {
                res.headers()
                    .get(h)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string()
            };
            if res.status() != StatusCode::NO_CONTENT || header(ROUTE_HEADER) != *path {
                problems.push(format!(
                    "{method} {path}: the probe reached {:?} ({}), not the route",
                    header(ROUTE_HEADER),
                    res.status()
                ));
                continue;
            }
            let wanted = match what {
                Served::Any => classify_any(path),
                Served::Methods(_) => classify(&method, path),
            };
            if wanted.is_none() {
                problems.push(format!("{method} {path} is routed but has no class in surface::ROUTES"));
            } else if header(CLASS_HEADER) != wanted.map_or("none", Surface::name) {
                problems.push(format!(
                    "{method} {path}: the layer applied {:?}, the table says {:?}",
                    header(CLASS_HEADER),
                    wanted.map(Surface::name)
                ));
            }
        }
    }
    let lookup: std::collections::BTreeMap<&str, &Served> = served.iter().map(|(p, s)| (p.as_str(), s)).collect();
    for (methods, path, _) in ROUTES {
        for m in methods.split(' ') {
            let found = match lookup.get(path) {
                None => false,
                Some(Served::Any) => m == "*",
                Some(Served::Methods(ms)) => ms.contains(m) || (m == "HEAD" && ms.contains("GET")),
            };
            if !found {
                problems.push(format!(
                    "surface::ROUTES lists {m} {path}, which the router does not serve"
                ));
            }
        }
    }
    problems.extend(verify_mcp());
    problems
}

/// The MCP table names exactly the tools, resources and prompts `ownhealth-mcp` serves.
pub fn verify_mcp() -> Vec<String> {
    let mut served: BTreeSet<String> = ownhealth_mcp::tools::REGISTRY
        .iter()
        .map(|t| format!("tool:{}", t.name))
        .collect();
    served.extend(
        ownhealth_mcp::resources::list_templates()
            .iter()
            .filter_map(|t| t["uriTemplate"].as_str())
            .map(|u| format!("resource:{u}")),
    );
    served.extend(MCP_FIXED_RESOURCES.iter().map(|u| format!("resource:{u}")));
    served.extend(
        ownhealth_mcp::prompts::PROMPTS
            .iter()
            .map(|p| format!("prompt:{}", p.name)),
    );
    let listed: BTreeSet<String> = MCP.iter().map(|(n, _)| (*n).to_string()).collect();
    let mut problems: Vec<String> = served
        .difference(&listed)
        .map(|n| format!("{n} is served on /mcp but has no scope in surface::MCP"))
        .collect();
    problems.extend(
        listed
            .difference(&served)
            .map(|n| format!("surface::MCP lists {n}, which /mcp does not serve")),
    );
    problems
}
