//! Two households on one server never see or change each other, on any surface, and every check that
//! keeps them apart is reached.
//!
//! The walk takes its list from `ownhealth_api::surface`, the table the server itself refuses to start
//! without, so a new route or MCP tool joins the walk by itself and fails it until it has a fixture
//! here. Each entry is called in pairs:
//!
//! - **own**: a household calls it on its own rows, with a valid body. It must succeed (2xx, or the
//!   answer [`Fx::own`] names with its reason). This proves the request got through the extractors and
//!   reached the handler's permission check with the right household.
//! - **foreign**: the other household sends the same request, its ids and body naming the first
//!   household's rows. A route that names a row in its path must refuse it (403 or 404). Every
//!   foreign answer (status line, headers and body) must carry no id or name of the other household,
//!   and the other household's rows must be the same after the call (count and digest per table).
//!
//! Operator routes run as the operator (success) and as the other household's owner (403
//! `operator_only`). Public and link routes run with a real secret (success) and a made-up one
//! (refused). MCP tools, resources and prompts run the same pairs through an agent token of each
//! household. Synthetic data only.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::LazyLock;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use ownhealth::app::build_app;
use ownhealth_api::surface::{self, McpScope, Surface};
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_auth::{household, sessions};
use ownhealth_core::Runtime;
use ownhealth_core::access::all_scopes;
use ownhealth_core::demo::{seed_demo, seed_demo_into};
use ownhealth_core::testing::TestDb;
use regex::Regex;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type R = anyhow::Result<()>;

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
        .unwrap_or_else(|_| unreachable!())
});
static SRC_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"src_[a-z0-9_]+").unwrap_or_else(|_| unreachable!()));
static PARAM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\*?([a-z_]+)\}").unwrap_or_else(|_| unreachable!()));

/// A synthetic family tree (nobody in it exists).
const GED: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../fixtures/gedcom/rivera-551.ged"
));

/// Tables a refused request may add to for the household it touched without showing anything of it:
/// the append-only audit trail, the caller's own sessions and the per-token counters.
const UNWATCHED: [&str; 3] = ["audit_event", "user_session", "mcp_call"];

/// Path parameters that name no row: filled with the same value for both households.
const FIXED: [(&str, &str); 8] = [
    ("kind", "condition"),
    ("metric", "resting_hr"),
    ("page_no", "1"),
    ("page", "1.png"),
    ("uid", "1.2.840.1"),
    ("rest", "x"),
    ("path", "x"),
    ("ticket", "x"),
];

/// When an entry is walked: rows are made first, read, changed, and removed last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Make,
    Read,
    Change,
    Remove,
    /// What ends a row other entries still use (a contact, the operator role, a profile).
    Last,
}

/// One multipart field: (field name, file name or value, content type, bytes).
type Part = (&'static str, String, &'static str, Vec<u8>);

/// The fixture of one method of one route.
#[derive(Clone, Copy)]
struct Fx {
    phase: Phase,
    /// A JSON body naming the given household's rows.
    body: Option<fn(&Home) -> Value>,
    /// A query string; `{name}` is filled like a path parameter.
    query: &'static str,
    /// The own call's answer when it is not a 2xx, and why that is the success of this route.
    own: Option<(u16, &'static str)>,
    /// Ids the own call's answer carries, kept for later entries: (kind, JSON pointer).
    keep: &'static [(&'static str, &'static str)],
    /// A multipart body: (field name, file name, content type, bytes).
    form: Option<fn(&Home) -> Vec<Part>>,
    /// Path parameters filled from another kind than their name: (parameter, kind).
    params: &'static [(&'static str, &'static str)],
    /// Error codes that also count as the own call's success, when the answer depends on which
    /// household calls (only one household holds the imaging server).
    own_codes: &'static [&'static str],
    /// Why the id in the path is a capability of no household, so another household holding it is
    /// answered: nothing of the first household may still show or change.
    shared: Option<&'static str>,
}

const fn fx(phase: Phase) -> Fx {
    Fx {
        phase,
        body: None,
        query: "",
        own: None,
        keep: &[],
        form: None,
        params: &[],
        own_codes: &[],
        shared: None,
    }
}

impl Fx {
    const fn body(mut self, b: fn(&Home) -> Value) -> Fx {
        self.body = Some(b);
        self
    }
    const fn query(mut self, q: &'static str) -> Fx {
        self.query = q;
        self
    }
    const fn own(mut self, status: u16, why: &'static str) -> Fx {
        self.own = Some((status, why));
        self
    }
    const fn keep(mut self, k: &'static [(&'static str, &'static str)]) -> Fx {
        self.keep = k;
        self
    }
    const fn shared(mut self, why: &'static str) -> Fx {
        self.shared = Some(why);
        self
    }
    const fn own_codes(mut self, codes: &'static [&'static str]) -> Fx {
        self.own_codes = codes;
        self
    }
    const fn params(mut self, p: &'static [(&'static str, &'static str)]) -> Fx {
        self.params = p;
        self
    }
    const fn form(mut self, f: fn(&Home) -> Vec<Part>) -> Fx {
        self.form = Some(f);
        self
    }
}

use Phase::{Change, Last, Make, Read, Remove};

fn reason() -> Value {
    json!({"reason": "walk"})
}

/// The fixture of every (method, route) of `surface::ROUTES`. A route without one fails the walk.
fn fixture(method: &str, route: &str) -> Option<Fx> {
    let r = route.strip_prefix("/api").unwrap_or(route);
    Some(match (method, r) {
        // ---- public: probes, OAuth metadata, sign-in ceremonies
        ("GET", "/healthz" | "/readyz" | "/auth/state" | "/auth/login/begin") => fx(Read),
        ("POST", "/auth/login/begin") => fx(Read),
        ("GET", "/.well-known/oauth-authorization-server")
        | ("GET", "/.well-known/oauth-protected-resource")
        | ("GET", "/.well-known/oauth-protected-resource/mcp") => fx(Read),
        ("GET", "/oauth/authorize") => fx(Read).own(400, "an authorize request with no client is refused before any login is read"),
        ("POST", "/oauth/token") => fx(Read).own(415, "a token request is a form; oauth_flow.rs trades a real code"),
        ("POST", "/auth/setup/begin" | "/auth/setup/finish" | "/auth/setup/password") => fx(Read).own(
            422,
            "the body is read before anything else; auth_sessions.rs shows a set-up server refuses a full one (409)",
        ),
        ("POST", "/auth/login/finish") => fx(Read)
            .body(|_| json!({"credential": {}}))
            .own(401, "a passkey assertion needs an authenticator; the auth tests sign in with one"),
        ("POST", "/auth/recovery") => fx(Read)
            .body(|_| json!({"code": "aaaa-bbbb-cccc"}))
            .own(401, "a recovery code nobody holds signs nobody in"),
        ("POST", "/auth/password/login") => fx(Read)
            .body(|_| json!({"name": "nobody", "password": "nothing at all"}))
            .own(403, "this walk's server is served over https, where passwords never run"),
        ("POST", "/auth/logout") => fx(Read),
        ("GET", "/auth/oidc/login" | "/auth/oidc/callback") => fx(Read).own(404, "no OpenID provider is set up here"),
        ("GET", "/auth/invite/{code}") => fx(Read),
        ("POST", "/auth/enroll/begin") => fx(Read).body(|h| json!({"code": h.id("invite_code")})),
        ("POST", "/auth/enroll/finish") => fx(Read)
            .body(|h| json!({"code": h.id("invite_code"), "credential": {}}))
            .own(400, "a passkey needs an authenticator; the auth tests enrol with one"),
        ("POST", "/auth/enroll/password") => fx(Read)
            .body(|h| json!({"code": h.id("invite_code"), "password": "a long synthetic pass"}))
            .own(403, "this walk's server is served over https, where passwords never run"),
        ("POST", "/auth/household-enroll/info") => fx(Read).body(|h| json!({"code": h.id("enroll_code")})),
        ("POST", "/auth/household-enroll/begin") => fx(Read).body(|h| {
            json!({"code": h.id("enroll_code"), "display_name": "Walk Person", "locale": "en", "country": "ES"})
        }),
        ("POST", "/auth/household-enroll/finish") => fx(Read)
            .body(|h| json!({"code": h.id("enroll_code"), "credential": {}}))
            .own(400, "a passkey needs an authenticator; household_enroll.rs founds households with one"),
        ("POST", "/auth/household-enroll/password") => fx(Read)
            .body(|h| json!({"code": h.id("enroll_code"), "password": "a long synthetic pass", "display_name": "Walk Person"}))
            .own(403, "this walk's server is served over https, where passwords never run"),
        ("GET", "/connectors/callback") => fx(Read).own(302, "a callback with no state goes back to the screen with an error"),
        ("*", "/ow" | "/ow/" | "/ow/{*path}") => fx(Read).own(404, "Open Wearables is not configured in this walk"),

        // ---- links: a real secret works, a made-up one is refused
        ("GET", "/ics/{file}") => fx(Read),
        ("HEAD", "/ics/{file}") => fx(Read).own(405, "a feed answers no HEAD, so a probe never reads the calendar"),
        ("POST", "/shl/{id}") => fx(Read)
            .body(|_| json!({"recipient": "walk"}))
            .params(&[("id", "shl_public")]),
        ("OPTIONS", "/shl/{id}") => fx(Read).params(&[("id", "shl_public")]),
        ("GET", "/shl/{id}/ice") => fx(Read)
            .params(&[("id", "shl_public")])
            .own(404, "a share link is not a card: ice_card.rs opens a card's link from its printed code"),
        ("HEAD", "/shl/{id}/ice") => fx(Read)
            .params(&[("id", "shl_public")])
            .own(405, "a card answers no HEAD"),
        ("GET", "/shl/{id}/file/{ticket}") => fx(Read)
            .params(&[("id", "shl_public")])
            .own(404, "a file ticket comes only inside a manifest answer; shl_share.rs downloads one"),
        ("HEAD", "/shl/{id}/file/{ticket}") => fx(Read)
            .params(&[("id", "shl_public")])
            .own(405, "a link file answers no HEAD"),
        ("*", "/ohif" | "/ohif/" | "/ohif/{*rest}" | "/dicom-web" | "/dicom-web/" | "/dicom-web/{*rest}") => {
            fx(Read).own(503, "imaging is off in this walk; a viewer session needs a running Orthanc (imaging tests)")
        }

        // ---- push sources
        ("POST", "/ingest/health-auto-export") => fx(Change).body(|_| json!({"data": {"metrics": []}})),
        ("POST", "/ingest/paperless") => fx(Change)
            .body(|_| json!({"document_id": 1}))
            .own(422, "a webhook naming no reachable Paperless document stores nothing"),
        ("POST", "/ingest/shortcut") => fx(Change).form(|_| vec![("file", "walk.txt".into(), "text/plain", b"walk".to_vec())]),

        // ---- operator
        ("GET", "/instance" | "/instance/enrollments") => fx(Read),
        ("POST", "/instance/enrollments") => fx(Make)
            .body(|_| json!({"display_name": "Walk Person", "locale": "en"}))
            .keep(&[("enrollments", "/id"), ("enroll_code", "/code")]),
        ("DELETE", "/instance/enrollments/{id}") => fx(Remove),
        ("PUT", "/instance/households/{id}/host-access") => fx(Change).body(|_| {
            json!({"private_network": true, "local_files": true, "drop_dir": "", "imaging": true})
        }),
        ("PUT", "/instance/operator") => fx(Last).body(|h| json!({"user_id": h.owner})),
        ("GET", "/audit/chain") => fx(Read),

        // ---- the caller's own account and household
        ("GET", "/me" | "/profiles" | "/household" | "/notifications" | "/review" | "/jobs" | "/rules") => fx(Read),
        ("GET", "/audit" | "/audit/who") => fx(Read).query("profile={p}"),
        ("GET", "/audit/integrity") => fx(Read),
        ("GET", "/break-glass") => fx(Read),
        ("POST", "/break-glass/requests") => fx(Make).body(|h| json!({"profile": h.id("contact_profile"), "reason": "walk"})),
        ("GET", "/break-glass/requests/{id}") => fx(Read),
        ("POST", "/notifications/read") => fx(Change).body(|_| json!({})),
        ("GET", "/auth/passkeys") => fx(Read),
        ("POST", "/auth/passkeys/begin") => fx(Read),
        ("POST", "/auth/passkeys/finish") => fx(Read)
            .body(|_| json!({"credential": {}}))
            .own(400, "a passkey needs an authenticator; auth_passkeys.rs adds one"),
        ("DELETE", "/auth/passkeys/{credential_id}") => fx(Remove),
        ("POST", "/auth/recovery-codes") => fx(Change),
        ("POST", "/auth/step-up/begin") => fx(Read),
        ("POST", "/auth/step-up/finish") => fx(Read)
            .body(|_| json!({"credential": {}}))
            .own(401, "a step-up assertion needs an authenticator; auth tests step up with one"),
        ("PUT", "/household/settings") => fx(Change).body(|_| json!({"age_of_majority": 18})),
        ("POST", "/household/profiles") => fx(Make)
            .body(|_| json!({"display_name": "Walk Relative", "role": "guardian"}))
            .keep(&[("doomed_profile", "/id"), ("doomed_slug", "/slug")]),
        ("POST", "/household/invites") => fx(Make)
            .body(|h| json!({"display_name": "Walk Member", "claim_profile": h.id("unclaimed")}))
            .keep(&[("invite_code", "/code")]),
        ("PUT", "/grants") => fx(Change).body(|h| {
            json!({"user_id": h.id("user"), "profile": h.profile.to_string(), "role": "viewer"})
        }),
        ("DELETE", "/grants") => fx(Remove).query("user_id={user}&profile={p}"),
        ("DELETE", "/account") => fx(Last)
            .query("confirm=nobody")
            .own(422, "closing an account needs its exact name; household_enroll.rs closes one"),
        ("GET", "/tokens") => fx(Read),
        ("POST", "/tokens") => fx(Make)
            .body(|h| json!({"label": "walk", "profiles": [h.profile.to_string()], "scopes": ["read:summary"], "days": 1}))
            .keep(&[("token_id", "/token/id")]),
        ("DELETE", "/tokens/{token_id}") => fx(Remove),
        ("GET", "/tokens/{token_id}/usage") => fx(Read),
        ("GET", "/oauth/consents") => fx(Read),
        ("DELETE", "/oauth/consents/{id}") => fx(Remove),
        ("GET", "/oauth/requests/{id}") => fx(Read).shared(
            "an agent's pending request belongs to no household until someone approves it: its id is what the agent hands the person",
        ),
        ("POST", "/oauth/requests/{id}/approve") => fx(Change)
            .body(|h| json!({"scopes": ["read:summary"], "profile_ids": [h.profile]}))
            .keep(&[("consents", "/consent_id")]),
        ("POST", "/oauth/requests/{id}/deny") => fx(Remove).own(404, "the approve step already settled this request"),
        ("GET", "/mcp/session-report") => fx(Read),
        ("PUT", "/mcp/session-report/consent") => fx(Change).body(|_| json!({"enabled": false})),
        ("GET", "/wearables/setup") => fx(Read),
        ("GET", "/connectors/profiles" | "/connectors/clients") => fx(Read),
        ("POST", "/connectors/clients") => fx(Make)
            .body(|_| json!({"vendor": "oracle", "client_id": "walk-client"}))
            .keep(&[("clients", "/client/id")]),
        ("DELETE", "/connectors/clients/{id}") => fx(Remove),
        ("POST", "/connectors/launch/{kind}") => fx(Change)
            .params(&[("kind", "launch_kind")])
            .body(|h| json!({"profile_id": h.profile, "client_id": h.id("clients")}))
            .own(422, "a launch needs the EHR's address; connector tests run one"),
        ("POST", "/connectors/{id}/reconnect" | "/connectors/{id}/hide") => {
            fx(Change).own(404, "no connection is made in this walk; connectors.rs reconnects and hides real ones")
        }
        ("DELETE", "/connectors/{id}") => {
            fx(Remove).own(404, "no connection is made in this walk; connectors.rs disconnects real ones")
        }
        ("GET", "/brands") => fx(Read).query("q=clinic"),
        ("POST", "/brands") => fx(Make),
        ("POST", "/aliases") => fx(Change)
            .body(|h| json!({"profile": h.profile.to_string(), "alias": "walk glucose", "alias_group": "ldl_c"})),
        ("POST", "/shc") => fx(Make)
            .form(|h| vec![("profile", h.profile.to_string(), "text/plain", Vec::new())])
            .own(400, "a form with no card stores nothing; shc tests receive real cards"),
        ("POST", "/ingest/share") => fx(Make)
            .form(|h| vec![("profile", h.profile.to_string(), "text/plain", Vec::new())])
            .own(422, "a share with no file stores nothing; ingest tests share real files"),
        ("POST", "/imports") => fx(Make).form(|h| {
            let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": []});
            vec![
                ("profile", h.profile.to_string(), "text/plain", Vec::new()),
                ("files", "walk.json".into(), "application/fhir+json", bundle.to_string().into_bytes()),
            ]
        }),
        ("GET", "/imports/review/{proposal_id}") => {
            fx(Read).own(404, "no agent transfer waits in this walk; the import transfer tests review real ones")
        }
        ("POST", "/imaging/import") => fx(Make).own(503, "imaging is off in this walk (imaging tests import studies)"),
        ("DELETE", "/imaging/imports/{import_id}") => {
            fx(Remove).own(404, "imaging is off in this walk; imaging_import.rs removes real uploads")
        }
        ("GET", "/genome/carrier-couple") => fx(Read).query("a={p}&b={doomed_profile}"),

        // ---- inbox sources
        ("GET", "/inboxes" | "/inboxes/health" | "/inboxes/quarantine") => fx(Read),
        ("POST", "/inboxes") => fx(Make)
            .body(|h| json!({"kind": "shortcut", "label": "walk", "profile_id": h.profile}))
            .keep(&[("inboxes", "/id")]),
        ("GET", "/inboxes/{id}" | "/inboxes/{id}/health" | "/inboxes/{id}/runs") => fx(Read),
        ("GET", "/inboxes/{id}/senders") => fx(Read).params(&[("id", "mailbox")]),
        ("PATCH", "/inboxes/{id}") => fx(Change).body(|_| json!({"label": "walk 2"})),
        ("DELETE", "/inboxes/{id}") => fx(Remove),
        ("POST", "/inboxes/{id}/token") => fx(Change),
        ("POST", "/inboxes/{id}/sync") => fx(Change).own(422, "a push inbox has nothing to fetch"),
        ("POST", "/inboxes/{id}/senders") => fx(Make)
            .params(&[("id", "mailbox")])
            .body(|h| json!({"pattern": "lab@walk.example", "profile_id": h.profile}))
            .keep(&[("senders", "/id")]),
        ("DELETE", "/senders/{id}") => fx(Remove),
        ("POST", "/senders/{id}/pdf-passwords") => fx(Change)
            .body(|_| json!({"password": "walk-pdf-pass", "label": "walk"}))
            .keep(&[("pdf-passwords", "/id")]),
        ("DELETE", "/pdf-passwords/{id}") => fx(Remove),
        ("DELETE", "/inboxes/quarantine/{id}") => {
            fx(Remove).own(404, "no mail is held in this walk; inbox_email.rs deletes held mail")
        }
        ("POST", "/inboxes/quarantine/{id}/release") => fx(Change)
            .body(|h| json!({"profile_id": h.profile}))
            .own(404, "no mail is held in this walk; inbox_email.rs releases held mail"),

        // ---- documents and review
        ("GET", "/documents/{document_id}" | "/documents/{document_id}/file") => fx(Read),
        ("GET", "/documents/{document_id}/pages/{page}" | "/documents/{document_id}/pages/{page_no}/words") => fx(Read),
        ("POST", "/documents/{document_id}/assign") => fx(Change)
            .body(|h| json!({"profile": h.profile.to_string()})),
        ("POST", "/documents/{document_id}/retract") => fx(Remove).body(|_| reason()),
        ("GET", "/sources/{src_id}") => fx(Read),
        ("GET", "/review/{item_id}") => fx(Read),
        ("POST", "/review/bulk-accept") => fx(Remove).body(|h| json!({"document_id": h.id("bulk_document")})),
        ("POST", "/review/{item_id}/accept") => fx(Change),
        ("POST", "/review/{item_id}/reopen") => fx(Last).params(&[("item_id", "item_reject")]),
        ("POST", "/review/{item_id}/reject") => fx(Remove)
            .params(&[("item_id", "item_reject")])
            .body(|_| reason()),
        ("POST", "/review/{item_id}/dismiss") => fx(Remove)
            .params(&[("item_id", "item_dismiss")])
            .body(|_| reason()),

        // ---- one profile
        ("DELETE", "/profiles/{p}") => fx(Last).query("confirm={doomed_slug}"),
        ("GET", "/profiles/{p}/observations") => fx(Read).query("category=laboratory"),
        ("GET", "/profiles/{p}/trend") => fx(Read).query("code=ldl_c"),
        ("GET", "/profiles/{p}/drug-check") => fx(Read).query("drug=atorvastatin"),
        ("GET", "/profiles/{p}/genome/variant") => fx(Read).query("rsid=rs4244285"),
        ("GET", "/profiles/{p}/cgm/summary") => fx(Read).query("end=2026-11-23"),
        ("GET", "/profiles/{p}/cycle") => fx(Read).query("as_of=2026-11-23"),
        ("GET", "/profiles/{p}/documents") => fx(Read),
        ("GET", "/profiles/{p}/gaps") => fx(Read).keep(&[("gap_key", "/items/0/key")]),
        ("GET", "/profiles/{p}/gaps/{key}/letter.pdf") => fx(Read),
        ("GET", "/profiles/{p}/due") => fx(Read).keep(&[("due_key", "/items/0/key")]),
        ("POST", "/profiles/{p}/due/{item_key}/decision") => {
            fx(Change).body(|_| json!({"kind": "snooze", "until": "2027-06-01"}))
        }
        ("DELETE", "/profiles/{p}/due/{item_key}/decision") => fx(Remove),
        ("GET" | "PUT", "/profiles/{p}/prevention-answers") => fx(Change).body(|_| json!({})),
        ("POST", "/profiles/{p}/manual-observations") => fx(Make)
            .body(|_| json!({"name": "Peso", "value": "70", "unit": "kg", "effective_at": "2026-11-01T08:00:00+01:00"})),
        ("POST", "/profiles/{p}/records/{kind}") => fx(Make)
            .body(|_| json!({"text": "Walk condition", "onset": "2023-01-01"}))
            .keep(&[("record_id", "/id")]),
        ("GET", "/profiles/{p}/records/{kind}" | "/profiles/{p}/records/{kind}/{record_id}") => fx(Read),
        ("POST", "/profiles/{p}/records/{kind}/{record_id}/correct") => fx(Change)
            .body(|_| json!({"text": "Walk condition, corrected", "onset": "2023-01-01", "reason": "walk"}))
            .keep(&[("record_id", "/id")]),
        ("POST", "/profiles/{p}/records/{kind}/{record_id}/retract") => fx(Remove).body(|_| reason()),
        ("POST", "/profiles/{p}/records/medication/{record_id}/label") => fx(Change)
            .params(&[("record_id", "medication")])
            .form(|_| vec![("file", "label.png".into(), "image/png", PNG.to_vec())]),
        ("POST", "/profiles/{p}/appointments") => fx(Make)
            .body(|_| json!({"title": "Walk visit", "starts_at": "2027-02-12T10:30:00+01:00", "appointment_status": "planned"}))
            .keep(&[("appointment_id", "/id")]),
        ("GET", "/profiles/{p}/appointments" | "/profiles/{p}/appointments/{appointment_id}") => fx(Read),
        ("POST", "/profiles/{p}/appointments/{appointment_id}/correct") => fx(Change)
            .body(|_| json!({"title": "Walk visit 2", "starts_at": "2027-02-12T10:30:00+01:00", "appointment_status": "planned", "reason": "walk"}))
            .keep(&[("appointment_id", "/id")]),
        ("POST", "/profiles/{p}/appointments/{appointment_id}/retract") => fx(Remove).body(|_| reason()),
        ("POST", "/profiles/{p}/supplement-plans") => fx(Make)
            .body(|_| json!({"name": "Walk D3", "decision": "planned"}))
            .keep(&[("plan_id", "/id")]),
        ("GET", "/profiles/{p}/supplement-plans" | "/profiles/{p}/supplement-plans/{plan_id}") => fx(Read),
        ("POST", "/profiles/{p}/supplement-plans/{plan_id}/correct") => fx(Change)
            .body(|_| json!({"name": "Walk D3", "decision": "taking", "reason": "walk"}))
            .keep(&[("plan_id", "/id")]),
        ("POST", "/profiles/{p}/supplement-plans/{plan_id}/retract") => fx(Remove).body(|_| reason()),
        ("POST", "/profiles/{p}/notes") => fx(Make)
            .body(|_| json!({"kind": "note", "title": "Walk", "body": "Walk note."}))
            .keep(&[("note_id", "/id")]),
        ("GET", "/profiles/{p}/notes" | "/profiles/{p}/notes/{note_id}") => fx(Read),
        ("POST", "/profiles/{p}/notes/{note_id}/correct") => fx(Change)
            .body(|_| json!({"kind": "note", "title": "Walk", "body": "Walk note 2.", "reason": "walk"}))
            .keep(&[("note_id", "/id")]),
        ("POST", "/profiles/{p}/notes/{note_id}/retract") => fx(Remove).body(|_| reason()),
        ("POST", "/profiles/{p}/directives") => fx(Make)
            .body(|_| json!({"title": "Walk wish", "body": "Walk directive."}))
            .keep(&[("directive_id", "/id")]),
        ("GET", "/profiles/{p}/directives" | "/profiles/{p}/directives/{directive_id}") => fx(Read),
        ("POST", "/profiles/{p}/directives/{directive_id}/correct") => fx(Change)
            .body(|_| json!({"title": "Walk wish", "body": "Walk directive 2.", "reason": "walk"}))
            .keep(&[("directive_id", "/id")]),
        ("POST", "/profiles/{p}/directives/{directive_id}/retract") => fx(Remove).body(|_| reason()),
        ("POST", "/profiles/{p}/cycle") => fx(Make)
            .body(|_| json!({"date": "2026-11-20", "flow": "medium"}))
            .keep(&[("entry_id", "/id")]),
        ("GET", "/profiles/{p}/cycle/{entry_id}") => fx(Read),
        ("POST", "/profiles/{p}/cycle/{entry_id}/correct") => fx(Change)
            .body(|_| json!({"date": "2026-11-20", "flow": "light", "reason": "walk"}))
            .keep(&[("entry_id", "/id")]),
        ("POST", "/profiles/{p}/cycle/{entry_id}/retract") => fx(Remove).body(|_| reason()),
        ("POST", "/profiles/{p}/calendar-feeds") => fx(Make)
            .body(|_| json!({}))
            .keep(&[("calendar-feeds", "/feed/id"), ("file", "/path")]),
        ("GET", "/profiles/{p}/calendar-feeds") => fx(Read),
        ("PATCH", "/profiles/{p}/calendar-feeds/{id}") => fx(Change).body(|_| json!({"detail": "generic"})),
        ("DELETE", "/profiles/{p}/calendar-feeds/{id}") => fx(Remove),
        ("POST", "/profiles/{p}/shl") => fx(Make)
            .body(|_| json!({"categories": ["read:summary"], "days": 1}))
            .keep(&[("shl", "/link/id"), ("shl_public", "/shlink")]),
        ("GET", "/profiles/{p}/shl" | "/profiles/{p}/shl/{id}/access") => fx(Read),
        ("DELETE", "/profiles/{p}/shl/{id}") => fx(Remove),
        ("POST", "/profiles/{p}/ice") => fx(Make).body(|_| json!({"days": 1})).keep(&[("ice", "/id")]),
        ("GET", "/profiles/{p}/ice") => fx(Read),
        ("POST", "/profiles/{p}/export") => fx(Read).body(|_| json!({"fmt": "zip"})),
        ("POST", "/profiles/{p}/summary.pdf") => fx(Read).body(|_| json!({})),
        ("PUT", "/profiles/{p}/locks") => fx(Change).body(|_| json!({"locks": []})),
        ("PUT", "/profiles/{p}/sensitive") => fx(Change).body(|_| json!({"agents": false})),
        ("PUT", "/profiles/{p}/identity") => fx(Change).body(|h| {
            let mut b = json!({"display_name": h.self_name.clone()});
            for k in ["birth_date", "sex_at_birth", "country"] {
                if let Some(v) = h.ids.get(k) {
                    b[k] = json!(v);
                }
            }
            b
        }),
        ("POST", "/profiles/{p}/genome/consent") => fx(Change).body(|_| json!({"ui": true})),
        ("PUT", "/profiles/{p}/break-glass/contacts/{user}") => fx(Change).body(|_| json!({"delay_hours": 24})),
        ("DELETE", "/profiles/{p}/break-glass/contacts/{user}") => fx(Last),
        ("POST", "/profiles/{p}/break-glass/requests/{id}/cancel") => fx(Remove).body(|_| json!({})),
        ("POST", "/profiles/{p}/break-glass/requests/{id}/revoke") => fx(Remove)
            .body(|_| json!({}))
            .own(409, "the cancel before it ended this request; break_glass.rs revokes an open one"),
        ("POST", "/profiles/{p}/imaging/studies/{uid}/open") => fx(Read)
            .own(503, "imaging is off in this walk; the answer comes after the profile check")
            .own_codes(&["host_access"]),
        ("POST", "/profiles/{p}/family") => fx(Make)
            .body(|_| json!({"relationship": "FTH", "display_name": "Walk Father", "deceased": true, "shared": true}))
            .keep(&[("family", "/id"), ("family_rev", "/shared_revision")]),
        ("PUT", "/profiles/{p}/family/{id}") => fx(Change)
            .body(|h| json!({"relationship": "FTH", "display_name": "Walk Father", "shared_revision": h.id("family_rev")}))
            .keep(&[("family", "/id"), ("family_rev", "/shared_revision")]),
        ("DELETE", "/profiles/{p}/family/{id}") => fx(Remove),
        ("POST", "/profiles/{p}/family/{id}/descendants") => fx(Change)
            .params(&[("id", "ancestor")])
            .body(|h| json!({"profile": h.id("contact_profile"), "relationship": "MTH"})),
        ("POST", "/profiles/{p}/family/{id}/documents") => fx(Make)
            .params(&[("id", "ancestor")])
            .form(|_| vec![("file", "walk.pdf".into(), "application/pdf", b"%PDF-1.4 walk".to_vec())])
            .keep(&[("doc", "/id")]),
        ("GET", "/profiles/{p}/family/{id}/documents/{doc}") => fx(Read).params(&[("id", "ancestor")]),
        ("POST", "/profiles/{p}/family/edges") => fx(Make)
            .body(|h| json!({"from_id": h.id("rel_a"), "to_id": h.id("rel_b"), "relationship": "parent_of"}))
            .keep(&[("edges", "/id")]),
        ("PUT", "/profiles/{p}/family/edges/{id}") => fx(Change)
            .body(|h| json!({"from_id": h.id("rel_a"), "to_id": h.id("rel_b"), "relationship": "parent_of"}))
            .keep(&[("edges", "/id")]),
        ("DELETE", "/profiles/{p}/family/edges/{id}") => fx(Remove),
        ("POST", "/profiles/{p}/family/evidence") => fx(Make).form(|_| {
            vec![("file", "register.txt".into(), "text/plain", b"Fictional register page".to_vec())]
        }),
        ("POST", "/profiles/{p}/family/gedcom/preview") => fx(Read)
            .form(|_| vec![("file", "arbol.ged".into(), "application/octet-stream", GED.to_vec())]),
        ("POST", "/profiles/{p}/family/gedcom") => fx(Read).form(|_| {
            vec![
                ("self", "0".into(), "text/plain", Vec::new()),
                ("file", "arbol.ged".into(), "application/octet-stream", GED.to_vec()),
            ]
        }),
        ("GET" | "PUT", "/profiles/{p}/family-shares") => fx(Change)
            .body(|h| json!({"target": h.id("doomed_profile"), "categories": ["labs", "cascade"]})),
        ("DELETE", "/profiles/{p}/family-shares") => fx(Remove).query("target={doomed_profile}"),
        ("GET", _) if r.starts_with("/profiles/{p}/") => fx(Read),
        _ => return None,
    })
}

/// One household as the walk sees it.
struct Home {
    label: &'static str,
    household: Uuid,
    owner: Uuid,
    /// The owner's own profile.
    profile: Uuid,
    self_name: String,
    profiles: Vec<Uuid>,
    users: Vec<Uuid>,
    /// In every name of the household, never sent in a request: a name of it in an answer is a leak.
    sentinel: String,
    cookie: String,
    /// Ids of the household's rows by kind (path parameter name, or the path segment before `{id}`).
    ids: BTreeMap<String, String>,
}

impl Home {
    fn id(&self, kind: &str) -> String {
        self.ids.get(kind).cloned().unwrap_or_else(|| format!("missing-{kind}"))
    }

    async fn load(w: &World, label: &'static str, household: Uuid, marker: &str) -> anyhow::Result<Home> {
        let pool = &w.db.pool;
        let sentinel = format!("{marker}z");
        sqlx::query("update household set name = name || ' ' || $2 where id = $1")
            .bind(household)
            .bind(&sentinel)
            .execute(pool)
            .await?;
        for table in ["profile", "app_user"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "update {table} set display_name = display_name || ' ' || $2 where household_id = $1"
            )))
            .bind(household)
            .bind(&sentinel)
            .execute(pool)
            .await?;
        }
        let profiles: Vec<Uuid> = sqlx::query_scalar("select id from profile where household_id = $1 order by slug")
            .bind(household)
            .fetch_all(pool)
            .await?;
        let users: Vec<Uuid> = sqlx::query_scalar("select id from app_user where household_id = $1 order by id")
            .bind(household)
            .fetch_all(pool)
            .await?;
        // the login that owns the most profiles of the household walks it
        let (owner, profile, self_name): (Uuid, Uuid, String) = sqlx::query_as(
            "select p.user_id, p.id, p.display_name from profile p where p.household_id = $1 and p.user_id is not null \
             and p.slug = 'alex'",
        )
        .bind(household)
        .fetch_one(pool)
        .await?;
        let mut home = Home {
            label,
            household,
            owner,
            profile,
            self_name,
            profiles,
            users: users.clone(),
            sentinel,
            cookie: String::new(),
            ids: BTreeMap::new(),
        };
        home.cookie = w.session(owner).await?;
        // a second login of the household (Sam), as the grantee and emergency contact
        let sam: Uuid = sqlx::query_scalar("select user_id from profile where household_id = $1 and slug = 'sam'")
            .bind(household)
            .fetch_one(pool)
            .await?;
        home.ids.insert("user".into(), sam.to_string());
        home.ids.insert("contact_profile".into(), profile.to_string());
        home.ids.insert("households".into(), household.to_string());
        home.ids.insert("launch_kind".into(), "smart".into());
        // Sam names the owner an emergency contact of Sam's profile, and the owner Sam of theirs; Sam asks
        // for the owner's profile, so the household has an open request
        let sam_cookie = w.session(sam).await?;
        let sam_profile: Uuid = sqlx::query_scalar("select id from profile where household_id = $1 and slug = 'sam'")
            .bind(household)
            .fetch_one(pool)
            .await?;
        home.ids.insert("contact_profile".into(), sam_profile.to_string());
        // a contact is named only on a profile whose owner has a calendar feed: it is how they hear
        for (cookie, p) in [(&sam_cookie, sam_profile), (&home.cookie, profile)] {
            let a = w
                .send(
                    &Method::POST,
                    &format!("/api/profiles/{p}/calendar-feeds"),
                    Some(cookie),
                    &Payload::Json(json!({})),
                )
                .await?;
            anyhow::ensure!(a.status.is_success(), "calendar feed: {}", a.text);
        }
        let put = Method::PUT;
        for (cookie, profile, contact) in [(&sam_cookie, sam_profile, owner), (&home.cookie, profile, sam)] {
            let a = w
                .send(
                    &put,
                    &format!("/api/profiles/{profile}/break-glass/contacts/{contact}"),
                    Some(cookie),
                    &Payload::Json(json!({"delay_hours": 12})),
                )
                .await?;
            anyhow::ensure!(a.status.is_success(), "contact: {}", a.text);
        }
        let a = w
            .send(
                &Method::POST,
                "/api/break-glass/requests",
                Some(&sam_cookie),
                &Payload::Json(json!({"profile": profile, "reason": "walk"})),
            )
            .await?;
        anyhow::ensure!(a.status.is_success(), "break-glass request: {}", a.text);
        if let Some(id) = a.json["id"].as_str() {
            home.ids.insert("break-glass/requests".into(), id.to_string());
        }
        // a push source of each kind, with its token
        for kind in ["shortcut", "health_auto_export", "paperless"] {
            let mut body = json!({"kind": kind, "label": format!("walk {kind}")});
            if kind == "paperless" {
                body["config"] = json!({"base_url": "https://paperless.walk.example", "health_tag": "health"});
                body["secret"] = json!("walk-paperless-token");
            } else {
                body["profile_id"] = json!(profile);
            }
            let a = w
                .send(&Method::POST, "/api/inboxes", Some(&home.cookie), &Payload::Json(body))
                .await?;
            anyhow::ensure!(a.status.is_success(), "inbox {kind}: {}", a.text);
            let id = a.json["id"].as_str().unwrap_or_default().to_string();
            let t = w
                .send(
                    &Method::POST,
                    &format!("/api/inboxes/{id}/token"),
                    Some(&home.cookie),
                    &Payload::Json(json!({})),
                )
                .await?;
            anyhow::ensure!(t.status.is_success(), "token {kind}: {}", t.text);
            home.ids.insert(
                format!("push:{kind}"),
                t.json["token"].as_str().unwrap_or_default().to_string(),
            );
        }
        // two passkeys of the owner, so one can go
        for n in 0..2u8 {
            let credential = [household.as_bytes()[0], household.as_bytes()[1], n, 7, 7, 7];
            sqlx::query("insert into passkey (id, user_id, public_key) values ($1, $2, $3)")
                .bind(&credential[..])
                .bind(owner)
                .bind(&b"walk"[..])
                .execute(pool)
                .await?;
            home.ids.insert("credential".into(), b64url(&credential));
        }
        // an agent's pending authorization request, to approve
        {
            let mut c = pool.acquire().await?;
            let client = format!(
                "https://walk-{}.example/client.json",
                &household.simple().to_string()[..8]
            );
            sqlx::query(
                "insert into oauth_client (client_id, client_name, redirect_uris, document, expires_at) \
                 values ($1, 'Walk agent', $2, '{}', now() + interval '1 hour') on conflict do nothing",
            )
            .bind(&client)
            .bind(vec!["http://127.0.0.1:9/cb"])
            .execute(&mut *c)
            .await?;
            let request = ownhealth_auth::oauth::create_request(
                &mut c,
                &ownhealth_auth::oauth::AuthorizeIn {
                    client_id: client,
                    redirect_uri: "http://127.0.0.1:9/cb".into(),
                    state: Some("st".into()),
                    code_challenge: ownhealth_auth::oauth::pkce_s256(&"v".repeat(43)),
                    resource: "https://testserver/mcp".into(),
                    scopes: vec!["read:summary".into()],
                },
            )
            .await?;
            home.ids.insert("oauth/requests".into(), request.to_string());
        }
        // ids of rows this walk does not make (an imaging upload, a connection, held mail, an agent's
        // transfer): the routes that take them are walked with an explicit reason in their fixture
        for kind in ["import_id", "connectors", "quarantine", "proposal_id"] {
            home.ids.insert(kind.into(), Uuid::new_v4().to_string());
        }
        // a mailbox, which is what sender rules belong to
        let a = w
            .send(
                &Method::POST,
                "/api/inboxes",
                Some(&home.cookie),
                &Payload::Json(json!({
                    "kind": "email", "label": "walk mail", "secret": "walk-imap-pass",
                    "config": {"host": "imap.walk.example", "port": 993, "tls": "implicit", "username": "walk"}
                })),
            )
            .await?;
        anyhow::ensure!(a.status.is_success(), "mailbox: {}", a.text);
        home.ids
            .insert("mailbox".into(), a.json["id"].as_str().unwrap_or_default().to_string());
        // two relatives, for the family edges
        // two relatives to join by an edge, and a shared ancestor for descendants and documents (its own
        // row, so they never change the revision the walk's shared relative is edited at)
        for (kind, rel, name, shared) in [
            ("rel_a", "PGRFTH", "Walk Grandfather", false),
            ("rel_b", "FTH", "Walk Father", false),
            ("ancestor", "PGRMTH", "Walk Grandmother", true),
        ] {
            let body = if shared {
                json!({"relationship": rel, "display_name": name, "deceased": true, "shared": true})
            } else {
                json!({"relationship": rel, "display_name": name})
            };
            let a = w
                .send(
                    &Method::POST,
                    &format!("/api/profiles/{profile}/family"),
                    Some(&home.cookie),
                    &Payload::Json(body),
                )
                .await?;
            anyhow::ensure!(a.status.is_success(), "relative: {}", a.text);
            home.ids
                .insert(kind.into(), a.json["id"].as_str().unwrap_or_default().to_string());
        }
        let one = |sql: &'static str, bind: Uuid| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(sql)
                    .bind(bind)
                    .fetch_optional(&pool)
                    .await
            }
        };
        for (kind, sql, bind) in [
            // a profile nobody has claimed, to invite someone to
            (
                "unclaimed",
                "select id::text from profile where household_id = $1 and user_id is null order by slug limit 1",
                household,
            ),
            // the owner's own profile as it is, so a rename keeps the rest
            (
                "birth_date",
                "select birth_date::text from profile where id = $1",
                profile,
            ),
            (
                "sex_at_birth",
                "select sex_at_birth from profile where id = $1",
                profile,
            ),
            ("country", "select country from profile where id = $1", profile),
            // a document of the owner's own profile with a page, and a source of it
            (
                "document_id",
                "select d.id::text from document d where d.profile_id = $1 \
                 and exists (select 1 from document_page g where g.document_id = d.id) order by d.id limit 1",
                profile,
            ),
            (
                "src_id",
                "select s.id from src s where s.profile_id = $1 and s.document_id is not null order by s.id limit 1",
                profile,
            ),
            // a medicine of the owner's own profile, for its label photo
            (
                "medication",
                "select id::text from medication_statement where profile_id = $1 and status = 'current' \
                 order by id limit 1",
                profile,
            ),
            // an open review item on a document that can be accepted, accepted before the rest of its
            // document is; two more on other documents to reject and dismiss
            (
                "item_id",
                "select r.id::text from review_item r join profile p on p.id = r.profile_id \
                 where p.household_id = $1 and r.status = 'open' and r.document_id is not null \
                 and r.kind <> 'pending_document' order by r.id limit 1",
                household,
            ),
        ] {
            if let Some(v) = one(sql, bind).await? {
                home.ids.insert(kind.into(), v);
            }
        }
        let item = Uuid::parse_str(&home.id("item_id")).unwrap_or_default();
        if let Some(v) = one("select document_id::text from review_item where id = $1", item).await? {
            home.ids.insert("bulk_document".into(), v);
        }
        let others: Vec<String> = sqlx::query_scalar(
            "select r.id::text from review_item r join profile p on p.id = r.profile_id \
             where p.household_id = $1 and r.status = 'open' \
             and r.document_id is distinct from (select document_id from review_item where id = $2) \
             order by r.id limit 2",
        )
        .bind(household)
        .bind(item)
        .fetch_all(pool)
        .await?;
        for (kind, v) in ["item_reject", "item_dismiss"].into_iter().zip(others) {
            home.ids.insert(kind.into(), v);
        }
        Ok(home)
    }

    /// Every id of the household's rows, as text: what must never show in the other's answers.
    async fn canaries(&self, pool: &PgPool) -> anyhow::Result<HashSet<String>> {
        let mut out: HashSet<String> = self
            .profiles
            .iter()
            .chain(self.users.iter())
            .map(Uuid::to_string)
            .collect();
        out.insert(self.household.to_string());
        for (table, column, id_type) in owned_tables(pool).await? {
            if !(id_type == "uuid" || id_type == "text") || UNWATCHED.contains(&table.as_str()) {
                continue;
            }
            let sql = format!("select id::text from {table} where {}", owner_cond(&column));
            let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(&self.profiles)
                .bind(self.household)
                .bind(&self.users)
                .fetch_all(pool)
                .await?;
            out.extend(ids);
        }
        Ok(out)
    }

    /// What the household's rows are now: per table, how many and a digest of them, in one query.
    /// Sorted by table: a `union all` may return its parts in any order.
    async fn fingerprint(&self, pool: &PgPool, sql: &str) -> anyhow::Result<Vec<(String, i64, String)>> {
        let mut rows: Vec<(String, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql.to_string()))
            .bind(&self.profiles)
            .bind(self.household)
            .bind(&self.users)
            .fetch_all(pool)
            .await?;
        rows.sort();
        Ok(rows)
    }
}

/// A 1x1 PNG: a label photo the upload check accepts.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 144, 119, 83,
    222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 255, 255, 63, 0, 5, 254, 2, 254, 13, 239, 70, 184, 0, 0, 0, 0,
    73, 69, 78, 68, 174, 66, 96, 130,
];

/// [`PNG`]'s SHA-256 and base64, for staging it through the agent import tools.
const PNG_SHA256: &str = "e878950f8091ec010cf5cc723bdea027a8539cf7147cfea199c2f666232dcd4e";
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4//8/AAX+Av4N70a4AAAAAElFTkSuQmCC";

/// The public id of a share link: the last segment of the `url` its `shlink:/` payload carries.
fn shl_id(shlink: &str) -> Option<String> {
    let b64 = shlink.split("shlink:/").nth(1)?;
    let mut bits = 0u32;
    let mut n = 0;
    let mut bytes = Vec::new();
    for c in b64.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => continue,
        };
        bits = (bits << 6) | u32::from(v);
        n += 6;
        if n >= 8 {
            n -= 8;
            bytes.push((bits >> n) as u8);
            bits &= (1 << n) - 1;
        }
    }
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v["url"].as_str()?.rsplit('/').next().map(str::to_string)
}

/// Unpadded base64url, as passkey ids travel in paths.
fn b64url(bytes: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// The tables that hold a household's rows: (table, owner column, id column type).
async fn owned_tables(pool: &PgPool) -> anyhow::Result<Vec<(String, String, String)>> {
    Ok(sqlx::query_as(
        "select c.table_name::text, c.column_name::text, coalesce(i.data_type::text, '') \
         from information_schema.columns c \
         join information_schema.tables t on t.table_name = c.table_name and t.table_schema = c.table_schema \
         left join information_schema.columns i on i.table_name = c.table_name and i.table_schema = c.table_schema \
           and i.column_name = 'id' \
         where c.table_schema = 'public' and t.table_type = 'BASE TABLE' \
           and c.column_name in ('profile_id', 'household_id', 'user_id') and c.data_type = 'uuid' \
         order by 1, 2",
    )
    .fetch_all(pool)
    .await?)
}

fn owner_cond(column: &str) -> &'static str {
    match column {
        "profile_id" => "profile_id = any($1)",
        "household_id" => "household_id = $2",
        _ => "user_id = any($3)",
    }
}

async fn fingerprint_sql(pool: &PgPool) -> anyhow::Result<String> {
    let mut parts = vec![
        "select 'household'::text, count(*), coalesce(md5(string_agg(h::text, '|')), '') from household h where id = $2"
            .to_string(),
    ];
    for (table, column, _) in owned_tables(pool).await? {
        if UNWATCHED.contains(&table.as_str()) {
            continue;
        }
        parts.push(format!(
            "select '{table}.{column}'::text, count(*), coalesce(md5(string_agg(t::text, '|' order by t::text)), '') \
             from {table} t where {}",
            owner_cond(&column)
        ));
    }
    Ok(parts.join(" union all "))
}

struct World {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    app: Router,
}

async fn world() -> anyhow::Result<World> {
    ownhealth::register_lanes();
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let mut settings = db.settings(dir.path())?;
    settings.dev_auth = false;
    settings.demo = false;
    settings.base_url = "https://testserver".into();
    settings.share_url = Some("https://share.testserver".into());
    let rt = Runtime::with_pool(settings, db.pool.clone())?;
    let app = build_app(rt.clone());
    Ok(World { db, _dir: dir, rt, app })
}

/// One request's answer: status, the status line and headers and body as text (what a leak is looked
/// for in), and the body as JSON when it is JSON.
struct Answer {
    status: StatusCode,
    text: String,
    json: Value,
}

enum Payload {
    None,
    Json(Value),
    Form(Vec<Part>),
}

impl World {
    async fn session(&self, user: Uuid) -> anyhow::Result<String> {
        let mut c = self.db.pool.acquire().await?;
        let secret =
            sessions::create_session_with(&mut c, user, None, Some("cargo test"), "passkey", Some(true)).await?;
        Ok(format!("{}={secret}", sessions::COOKIE))
    }

    async fn send(
        &self,
        method: &Method,
        uri: &str,
        cookie: Option<&str>,
        payload: &Payload,
    ) -> anyhow::Result<Answer> {
        self.send_as(method, uri, cookie, None, payload).await
    }

    /// A push source's request: its token as a bearer and as the shared-secret header.
    async fn send_bearer(&self, method: &Method, uri: &str, token: &str, payload: &Payload) -> anyhow::Result<Answer> {
        self.send_as(method, uri, None, Some(token), payload).await
    }

    async fn send_as(
        &self,
        method: &Method,
        uri: &str,
        cookie: Option<&str>,
        bearer: Option<&str>,
        payload: &Payload,
    ) -> anyhow::Result<Answer> {
        let mut b = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("host", "testserver")
            .header("origin", "https://testserver");
        if let Some(c) = cookie {
            b = b.header("cookie", c);
        }
        if let Some(t) = bearer {
            b = b
                .header("authorization", format!("Bearer {t}"))
                .header("x-ownhealth-secret", t);
        }
        let req = match payload {
            Payload::None => b.body(Body::empty())?,
            Payload::Json(v) => b
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))?,
            Payload::Form(parts) => {
                let boundary = "walkboundary7MA4YWxkTrZu0gW";
                let mut body = Vec::new();
                for (name, filename, ctype, bytes) in parts {
                    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
                    if bytes.is_empty() && *ctype == "text/plain" {
                        body.extend_from_slice(
                            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{filename}\r\n").as_bytes(),
                        );
                    } else {
                        body.extend_from_slice(
                            format!(
                                "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\n\
                                 Content-Type: {ctype}\r\n\r\n"
                            )
                            .as_bytes(),
                        );
                        body.extend_from_slice(bytes);
                        body.extend_from_slice(b"\r\n");
                    }
                }
                body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
                b.header("content-type", format!("multipart/form-data; boundary={boundary}"))
                    .body(Body::from(body))?
            }
        };
        let res = self.app.clone().oneshot(req).await?;
        let status = res.status();
        let mut text = format!("{status}\n");
        for (k, v) in res.headers() {
            text.push_str(&format!("{k}: {}\n", v.to_str().unwrap_or_default()));
        }
        let bytes = to_bytes(res.into_body(), 64 << 20).await?;
        let body = String::from_utf8_lossy(&bytes).into_owned();
        text.push_str(&body);
        Ok(Answer {
            status,
            json: serde_json::from_str(&body).unwrap_or(Value::Null),
            text,
        })
    }
}

/// `template` with its parameters filled from `h`; the kinds still missing are named in the error.
fn fill(template: &str, h: &Home, params: &[(&str, &str)]) -> Result<String, String> {
    let mut out = template.to_string();
    let segments: Vec<&str> = template.split('/').collect();
    for c in PARAM_RE.captures_iter(template) {
        let name = &c[1];
        let value = if let Some((_, kind)) = params.iter().find(|(n, _)| *n == name) {
            h.ids.get(*kind).cloned().ok_or(*kind)?
        } else if let Some((_, v)) = FIXED.iter().find(|(n, _)| *n == name) {
            (*v).to_string()
        } else if name == "p" {
            if template == "/api/profiles/{p}" {
                h.ids.get("doomed_profile").cloned().ok_or("doomed_profile")?
            } else {
                h.profile.to_string()
            }
        } else {
            let kind = if name == "id" && template.ends_with("/ice") {
                "ice".into()
            } else if name == "id" {
                let at = segments.iter().position(|s| *s == "{id}").unwrap_or(1);
                match segments[at - 1] {
                    "requests" => format!("{}/requests", segments[at.saturating_sub(2)]),
                    seg => seg.to_string(),
                }
            } else if name == "item_key" {
                "due_key".into()
            } else if name == "key" {
                "gap_key".into()
            } else if name == "credential_id" {
                "credential".into()
            } else if name == "code" {
                "invite_code".into()
            } else {
                name.to_string()
            };
            h.ids.get(&kind).cloned().ok_or(kind)?
        };
        out = out.replacen(&c[0], &value, 1);
    }
    Ok(out)
}

/// Whether a route's path names a row of a household (so the other household must be refused).
fn names_a_row(template: &str) -> bool {
    PARAM_RE
        .captures_iter(template)
        .any(|c| !FIXED.iter().any(|(n, _)| *n == &c[1]))
}

/// Ids and names of `victim` in `text`, except those the request itself sent.
fn leaks(text: &str, sent: &str, canaries: &HashSet<String>, victim: &Home) -> Vec<String> {
    let mut hits: BTreeSet<String> = UUID_RE
        .find_iter(text)
        .chain(SRC_RE.find_iter(text))
        .map(|m| m.as_str().to_ascii_lowercase())
        .filter(|id| canaries.contains(id) && !sent.contains(id.as_str()))
        .collect();
    if text.contains(&victim.sentinel) {
        hits.insert(victim.sentinel.clone());
    }
    hits.into_iter().collect()
}

fn keep(h: &mut Home, fx: &Fx, json: &Value) {
    for (kind, pointer) in fx.keep {
        if let Some(v) = json.pointer(pointer) {
            let v = v.as_str().map_or_else(|| v.to_string(), str::to_string);
            let v = v.strip_prefix("/api/ics/").map(str::to_string).unwrap_or(v);
            let v = if *kind == "shl_public" {
                shl_id(&v).unwrap_or(v)
            } else {
                v
            };
            h.ids.insert((*kind).to_string(), v);
        }
    }
}

/// One walk entry: a method and a route.
struct Entry {
    method: Method,
    route: &'static str,
    class: Surface,
    fx: Fx,
}

/// Every method of every route in the access table, with its fixture: the ones without fail the walk.
fn entries() -> (Vec<Entry>, Vec<String>) {
    let mut out = Vec::new();
    let mut missing = Vec::new();
    for (methods, route, class) in surface::ROUTES {
        if *class == Surface::Agent {
            continue; // /mcp: walked tool by tool below
        }
        for m in methods.split(' ') {
            let Some(fx) = fixture(m, route) else {
                missing.push(format!("{m} {route}"));
                continue;
            };
            // a route served for every method runs the same class for each: walked with GET
            let methods: Vec<Method> = if m == "*" {
                vec![Method::GET]
            } else {
                vec![Method::from_bytes(m.as_bytes()).unwrap_or(Method::GET)]
            };
            for method in methods {
                out.push(Entry {
                    method,
                    route,
                    class: *class,
                    fx,
                });
            }
        }
    }
    out.sort_by_key(|e| (e.fx.phase, e.route, e.method.to_string()));
    (out, missing)
}

struct Walk<'w> {
    w: &'w World,
    fp_sql: String,
    failures: Vec<String>,
    calls: usize,
}

impl Walk<'_> {
    fn fail(&mut self, msg: String) {
        self.failures.push(msg);
    }

    fn payload(fx: &Fx, h: &Home) -> Payload {
        if let Some(f) = fx.form {
            Payload::Form(f(h))
        } else if let Some(b) = fx.body {
            Payload::Json(b(h))
        } else if matches!(fx.phase, Make | Change | Remove) {
            Payload::Json(json!({}))
        } else {
            Payload::None
        }
    }

    fn uri(e: &Entry, h: &Home) -> Result<String, String> {
        let path = fill(e.route, h, e.fx.params)?;
        if e.fx.query.is_empty() {
            return Ok(path);
        }
        let mut q = e.fx.query.to_string();
        for c in PARAM_RE.captures_iter(e.fx.query) {
            let v = match &c[1] {
                "p" => h.profile.to_string(),
                k => h.ids.get(k).cloned().ok_or(k.to_string())?,
            };
            q = q.replacen(&c[0], &v, 1);
        }
        Ok(format!("{path}?{q}"))
    }

    /// The own call: `h` on its own rows, which must succeed.
    async fn own(&mut self, e: &Entry, h: &mut Home, cookie: Option<String>) -> anyhow::Result<()> {
        let uri = match Self::uri(e, h) {
            Ok(u) => u,
            Err(kind) => {
                self.fail(format!(
                    "{} {} {}: no {kind} fixture for {}",
                    e.method, e.route, h.label, h.label
                ));
                return Ok(());
            }
        };
        let a = self
            .w
            .send(&e.method, &uri, cookie.as_deref(), &Self::payload(&e.fx, h))
            .await?;
        self.calls += 1;
        let ok = match e.fx.own {
            Some((status, _)) => a.status.as_u16() == status,
            None => a.status.is_success(),
        } || a.json["detail"]["code"]
            .as_str()
            .is_some_and(|c| e.fx.own_codes.contains(&c));
        if !ok {
            self.fail(format!(
                "own {} {} as {}: {} (expected {}): {}",
                e.method,
                uri,
                h.label,
                a.status,
                e.fx.own.map_or("2xx".to_string(), |(s, _)| s.to_string()),
                a.text.chars().take(400).collect::<String>()
            ));
        }
        keep(h, &e.fx, &a.json);
        Ok(())
    }

    /// The foreign call: `attacker`'s session, the request aimed at `victim`'s rows.
    async fn foreign(
        &mut self,
        e: &Entry,
        attacker: &Home,
        victim: &Home,
        cookie: Option<&str>,
        refuse: Option<&[u16]>,
    ) -> anyhow::Result<()> {
        let uri = match Self::uri(e, victim) {
            Ok(u) => u,
            Err(kind) => {
                self.fail(format!(
                    "{} {}: no {kind} fixture for {}",
                    e.method, e.route, victim.label
                ));
                return Ok(());
            }
        };
        let payload = Self::payload(&e.fx, victim);
        let sent = format!(
            "{uri} {}",
            match &payload {
                Payload::Json(v) => v.to_string(),
                Payload::Form(p) => format!("{:?}", p.iter().map(|x| &x.1).collect::<Vec<_>>()),
                Payload::None => String::new(),
            }
        );
        let canaries = victim.canaries(&self.w.db.pool).await?;
        let before = victim.fingerprint(&self.w.db.pool, &self.fp_sql).await?;
        let a = self.w.send(&e.method, &uri, cookie, &payload).await?;
        self.calls += 1;
        let after = victim.fingerprint(&self.w.db.pool, &self.fp_sql).await?;
        let who = format!("{} -> {}: {} {}", attacker.label, victim.label, e.method, uri);
        if let Some(codes) = refuse
            && !codes.contains(&a.status.as_u16())
        {
            self.fail(format!(
                "{who}: answered {} instead of refusing: {}",
                a.status,
                a.text.chars().take(300).collect::<String>()
            ));
        }
        let hits = leaks(&a.text, &sent, &canaries, victim);
        if !hits.is_empty() {
            self.fail(format!(
                "{who}: shows {hits:?}: {}",
                a.text.chars().take(300).collect::<String>()
            ));
        }
        for (b, af) in before.iter().zip(after.iter()) {
            if b != af {
                self.fail(format!("{who}: changed {}'s {}: {b:?} -> {af:?}", victim.label, b.0));
            }
        }
        Ok(())
    }

    /// A made-up secret in place of every row id of the path: refused, and nothing of either household.
    async fn forged(&mut self, e: &Entry, a: &Home, b: &Home) -> anyhow::Result<()> {
        if !names_a_row(e.route) {
            return Ok(());
        }
        let mut uri = e.route.to_string();
        for c in PARAM_RE.captures_iter(e.route) {
            if !FIXED.iter().any(|(n, _)| *n == &c[1]) {
                uri = uri.replacen(&c[0], &format!("walk{}", Uuid::new_v4().simple()), 1);
            }
        }
        let payload = Self::payload(&e.fx, a);
        let ans = self.w.send(&e.method, &uri, None, &payload).await?;
        self.calls += 1;
        if ans.status.is_success() && e.method != Method::OPTIONS {
            self.fail(format!("forged {} {uri}: answered {}", e.method, ans.status));
        }
        for h in [a, b] {
            let canaries = h.canaries(&self.w.db.pool).await?;
            let hits = leaks(&ans.text, "", &canaries, h);
            if !hits.is_empty() {
                self.fail(format!("forged {} {uri}: shows {hits:?} of {}", e.method, h.label));
            }
        }
        Ok(())
    }
}

/// The whole REST walk between `a` (whose owner runs the server) and `b`.
async fn walk_rest(w: &World, a: &mut Home, b: &mut Home) -> anyhow::Result<(Vec<String>, usize)> {
    let (entries, missing) = entries();
    let mut walk = Walk {
        w,
        fp_sql: fingerprint_sql(&w.db.pool).await?,
        failures: missing
            .into_iter()
            .map(|m| format!("{m}: in surface::ROUTES but not walked; give it a fixture"))
            .collect(),
        calls: 0,
    };
    let operator = {
        let mut c = w.db.pool.acquire().await?;
        household::instance_operator(&mut c).await?
    };
    anyhow::ensure!(operator == Some(a.owner), "{} does not run the server", a.label);
    for e in &entries {
        match e.class {
            Surface::Household => {
                let refuse: Option<&[u16]> = (names_a_row(e.route) && e.fx.shared.is_none()).then_some(&[403, 404][..]);
                let (ca, cb) = (a.cookie.clone(), b.cookie.clone());
                walk.foreign(e, a, b, Some(&ca), refuse).await?;
                walk.foreign(e, b, a, Some(&cb), refuse).await?;
                walk.own(e, a, Some(ca)).await?;
                walk.own(e, b, Some(cb)).await?;
            }
            Surface::Operator => {
                // the other household's owner is refused before anything runs, then the operator
                let cb = b.cookie.clone();
                let uri = Walk::uri(e, a).unwrap_or_else(|k| format!("/missing-{k}"));
                let ans = w.send(&e.method, &uri, Some(&cb), &Walk::payload(&e.fx, a)).await?;
                walk.calls += 1;
                let code = ans.json["error"]["code"]
                    .as_str()
                    .or(ans.json["code"].as_str())
                    .unwrap_or_default()
                    .to_string();
                if ans.status != StatusCode::FORBIDDEN || !ans.text.contains("operator_only") {
                    walk.fail(format!(
                        "{} {} as {}: {} {code} instead of operator_only",
                        e.method, uri, b.label, ans.status
                    ));
                }
                walk.foreign(e, b, a, Some(&cb), Some(&[403])).await?;
                let ca = a.cookie.clone();
                walk.own(e, a, Some(ca)).await?;
            }
            Surface::Public | Surface::Link => {
                walk.own(e, a, None).await?;
                walk.forged(e, a, b).await?;
            }
            Surface::Push => {
                // a push token reaches its own source only; the other household is unchanged by it
                let ca = a.cookie.clone();
                walk.foreign(e, a, b, Some(&ca), None).await?;
                let source = match e.route {
                    "/api/ingest/health-auto-export" => "push:health_auto_export",
                    "/api/ingest/paperless" => "push:paperless",
                    _ => "push:shortcut",
                };
                let token = a.id(source);
                let uri = Walk::uri(e, a).unwrap_or_default();
                let mut payload = Walk::payload(&e.fx, a);
                if let Payload::Json(v) = &mut payload
                    && let Some(m) = v.as_object_mut()
                {
                    m.insert("profile_id".into(), json!(b.profile));
                }
                let before = b.fingerprint(&w.db.pool, &walk.fp_sql).await?;
                let req = w.send_bearer(&e.method, &uri, &token, &payload).await?;
                walk.calls += 1;
                let ok = match e.fx.own {
                    Some((s, _)) => req.status.as_u16() == s,
                    None => req.status.is_success(),
                };
                if !ok {
                    walk.fail(format!(
                        "push {} {uri} as {}: {} {}",
                        e.method,
                        a.label,
                        req.status,
                        req.text.chars().take(300).collect::<String>()
                    ));
                }
                if b.fingerprint(&w.db.pool, &walk.fp_sql).await? != before {
                    walk.fail(format!("push {} {uri} from {} changed {}", e.method, a.label, b.label));
                }
            }
            Surface::Agent => {}
        }
    }
    Ok((walk.failures, walk.calls))
}

impl World {
    /// An agent token of `h`'s owner: every scope, every profile it is granted, limits out of the way.
    async fn token(&self, h: &Home) -> anyhow::Result<String> {
        let mut c = self.db.pool.acquire().await?;
        let granted: Vec<Uuid> =
            sqlx::query_scalar("select profile_id from profile_grant where user_id = $1 and not break_glass")
                .bind(h.owner)
                .fetch_all(&mut *c)
                .await?;
        let t = create_token(
            &mut c,
            &TokenIn {
                user_id: h.owner,
                label: "walk",
                profile_ids: granted,
                scopes: all_scopes().into_iter().collect(),
                default_profile: Some(h.profile),
                days: 30,
                identity_mode: "full",
                lang: "en",
                units: "si",
            },
        )
        .await?;
        let limits = ownhealth_auth::tokens::LIMIT_KEYS
            .iter()
            .map(|k| format!("{k} = 1000000"))
            .collect::<Vec<_>>()
            .join(", ");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update api_token set {limits} where id = $1"
        )))
        .bind(t.id)
        .execute(&mut *c)
        .await?;
        Ok(t.plaintext)
    }

    async fn rpc(&self, token: &str, method: &str, params: Value) -> anyhow::Result<(String, Value)> {
        let mut params = params;
        if let Some(m) = params.as_object_mut() {
            m.insert(
                "_meta".into(),
                json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                       "io.modelcontextprotocol/clientCapabilities": {},
                       "io.modelcontextprotocol/clientInfo": {"name": "household-walk", "version": "1"}}),
            );
        }
        let name = params["name"].as_str().or(params["uri"].as_str()).map(str::to_string);
        let mut b = Request::post("/mcp")
            .header("host", "127.0.0.1:8080")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", method)
            .header("authorization", format!("Bearer {token}"));
        if let Some(n) = &name {
            b = b.header("mcp-name", n.as_str());
        }
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let res = self.app.clone().oneshot(b.body(Body::from(body.to_string()))?).await?;
        let bytes = to_bytes(res.into_body(), 64 << 20).await?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let v = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok((text, v))
    }
}

/// A call's outcome: an answer, or refused (a JSON-RPC error or a tool error).
fn refused(v: &Value) -> bool {
    !v["error"].is_null() || v["result"]["isError"] == json!(true)
}

/// Tool arguments aimed at `h`'s rows. `transfer` is an import `h`'s own token staged.
fn tool_args(name: &str, h: &Home, transfer: &str) -> Value {
    let p = h.profile.to_string();
    match name {
        "begin_import" => json!({
            "profile": p, "request_id": Uuid::new_v4(), "purpose": "document", "format": "image",
            "filename": "walk.png", "bytes": PNG.len(), "sha256": PNG_SHA256
        }),
        "append_import_chunk" => json!({
            "profile": p, "transfer_id": transfer, "request_id": Uuid::new_v4(), "offset": 0,
            "bytes_base64": PNG_BASE64
        }),
        "submit_import" => json!({"profile": p, "transfer_id": transfer, "request_id": Uuid::new_v4()}),
        "get_import_status" => json!({"profile": p, "transfer_id": transfer}),
        "list_profiles" => json!({}),
        "get_source" => json!({"src_id": h.id("src_id")}),
        "get_document_page" => json!({"doc_id": h.id("document_id"), "page": 1}),
        "get_wearables" => {
            json!({"profile": p, "view": "series", "metric": "steps", "from": "2026-11-01", "to": "2026-11-20"})
        }
        "check_drug" => json!({"profile": p, "drug": "atorvastatin"}),
        "lookup_variant" => json!({"profile": p, "rsid": "rs4244285"}),
        "get_trend" => json!({"profile": p, "code": "ldl_c"}),
        "search_observations" => json!({"profile": p, "query": "glucose"}),
        "list_records" => json!({"profile": p, "kind": "condition"}),
        "propose" => {
            json!({"profile": p, "kind": "note", "payload": {"text": "Ask about vitamin D.", "attach_to": h.id("src_id")}})
        }
        "propose_change" => json!({
            "profile": p, "request_id": Uuid::new_v4(), "record_kind": "procedure", "op": "add",
            "reason": "walk", "fields": {"text": "Walk procedure"}
        }),
        _ => json!({"profile": p}),
    }
}

/// A resource address for `template` aimed at `h`.
fn resource_uri(template: &str, h: &Home, rules: &str) -> String {
    template
        .replace("{id}", &h.profile.to_string())
        .replace("{src_id}", &h.id("src_id"))
        .replace("{version}", rules)
}

/// Every MCP tool, resource and prompt of `surface::MCP`, own and foreign, both ways.
async fn walk_mcp(w: &World, a: &Home, b: &Home) -> anyhow::Result<(Vec<String>, usize)> {
    let mut failures = Vec::new();
    let mut calls = 0;
    let ta = w.token(a).await?;
    let tb = w.token(b).await?;
    let (ca, cb) = (a.canaries(&w.db.pool).await?, b.canaries(&w.db.pool).await?);
    // a page waiting for extraction is withheld from agents unless the owner lets them read sensitive data
    for h in [a, b] {
        let r = w
            .send(
                &Method::PUT,
                &format!("/api/profiles/{}/sensitive", h.profile),
                Some(&h.cookie),
                &Payload::Json(json!({"agents": true})),
            )
            .await?;
        anyhow::ensure!(r.status.is_success(), "sensitive: {}", r.text);
    }
    // each household's token stages one import, which the chunk, status and submit calls then name
    let mut transfers = BTreeMap::new();
    for (token, h) in [(&ta, a), (&tb, b)] {
        let (text, v) = w
            .rpc(
                token,
                "tools/call",
                json!({"name": "begin_import", "arguments": tool_args("begin_import", h, "")}),
            )
            .await?;
        let id = v["result"]["structuredContent"]["data"]["transfer_id"]
            .as_str()
            .map(str::to_string);
        let id = id.ok_or_else(|| anyhow::anyhow!("begin_import as {}: {}", h.label, text))?;
        transfers.insert(h.profile, id);
    }
    // the listings: answered, and only the caller's own
    for (token, me, other, other_canaries) in [(&ta, a, b, &cb), (&tb, b, a, &ca)] {
        for method in [
            "tools/list",
            "resources/list",
            "resources/templates/list",
            "prompts/list",
        ] {
            let (text, v) = w.rpc(token, method, json!({})).await?;
            calls += 1;
            if refused(&v) || v["result"].is_null() {
                failures.push(format!(
                    "{} {method}: no answer: {}",
                    me.label,
                    text.chars().take(300).collect::<String>()
                ));
            }
            let hits = leaks(&text, "", other_canaries, other);
            if !hits.is_empty() {
                failures.push(format!("{} {method} shows {hits:?} of {}", me.label, other.label));
            }
        }
    }
    let (_, list) = w.rpc(&ta, "resources/list", json!({})).await?;
    let rules = list["result"]["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["uri"].as_str())
        .find_map(|u| u.strip_prefix("ownhealth://rules/"))
        .unwrap_or("missing")
        .to_string();
    for (key, scope) in surface::MCP {
        let (kind, name) = key.split_once(':').unwrap_or_default();
        for (token, me, other, other_canaries, own_canaries) in [(&ta, a, b, &cb, &ca), (&tb, b, a, &ca, &cb)] {
            let call = |h: &Home| match kind {
                "tool" => {
                    let transfer = transfers.get(&h.profile).map_or("", String::as_str);
                    (
                        "tools/call",
                        json!({"name": name, "arguments": tool_args(name, h, transfer)}),
                    )
                }
                "resource" => ("resources/read", json!({"uri": resource_uri(name, h, &rules)})),
                _ => (
                    "prompts/get",
                    json!({"name": name, "arguments": {"profile": h.profile.to_string(), "drug": "metformin"}}),
                ),
            };
            // own
            let (method, params) = call(me);
            let (text, v) = w.rpc(token, method, params.clone()).await?;
            calls += 1;
            if refused(&v) {
                failures.push(format!(
                    "own {key} as {}: refused: {}",
                    me.label,
                    text.chars().take(400).collect::<String>()
                ));
            }
            if *scope == McpScope::Listing
                && !text.contains(&me.sentinel)
                && !own_canaries.iter().any(|c| text.contains(c.as_str()))
            {
                failures.push(format!("own {key} as {}: lists nothing of its own", me.label));
            }
            // foreign: the same call naming the other household's rows
            if matches!(scope, McpScope::Profile | McpScope::Row) {
                let (method, params) = call(other);
                let sent = params.to_string();
                let (text, v) = w.rpc(token, method, params).await?;
                calls += 1;
                if !refused(&v) {
                    failures.push(format!(
                        "{} -> {}: {key} answered: {}",
                        me.label,
                        other.label,
                        text.chars().take(300).collect::<String>()
                    ));
                }
                let hits = leaks(&text, &sent, other_canaries, other);
                if !hits.is_empty() {
                    failures.push(format!("{} -> {}: {key} shows {hits:?}", me.label, other.label));
                }
            } else {
                let hits = leaks(&text, "", other_canaries, other);
                if !hits.is_empty() {
                    failures.push(format!("{} {key} shows {hits:?} of {}", me.label, other.label));
                }
            }
        }
    }
    Ok((failures, calls))
}

/// The route table, the router and the walk's fixtures agree: no route or tool is left out.
#[tokio::test]
async fn every_route_and_tool_is_classified_and_walked() -> R {
    let w = world().await?;
    let problems = surface::verify(&w.app).await;
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let (_, missing) = entries();
    assert!(
        missing.is_empty(),
        "routes without a walk fixture:\n{}",
        missing.join("\n")
    );
    // a route added without a class is refused at the door, and found by the check
    let extra = w
        .app
        .clone()
        .route("/walk-unclassified", axum::routing::get(|| async { "x" }));
    let extra = extra.route_layer(axum::middleware::from_fn_with_state(w.rt.clone(), surface::enforce));
    let problems = surface::verify(&extra).await;
    assert!(
        problems.iter().any(|p| p.contains("/walk-unclassified")),
        "{problems:?}"
    );
    let res = extra
        .oneshot(Request::get("/walk-unclassified").body(Body::empty())?)
        .await?;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    Ok(())
}

async fn walk_both(w: &World, a: &mut Home, b: &mut Home) -> R {
    let (mut failures, mcp_calls) = walk_mcp(w, a, b).await?;
    let (rest, rest_calls) = walk_rest(w, a, b).await?;
    failures.extend(rest);
    println!("walked {rest_calls} REST calls and {mcp_calls} MCP calls");
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    Ok(())
}

/// The operator's demo household and a second, hosted one.
#[tokio::test]
async fn two_households_never_reach_each_other() -> R {
    let w = world().await?;
    seed_demo(&w.db.pool, &w.rt.settings, &w.rt.blobs, false).await?;
    seed_demo(&w.db.pool, &w.rt.settings, &w.rt.blobs, true).await?;
    let ids: Vec<Uuid> = sqlx::query_scalar("select id from household order by created_at, id")
        .fetch_all(&w.db.pool)
        .await?;
    anyhow::ensure!(ids.len() == 2, "{} households", ids.len());
    let mut a = Home::load(&w, "A", ids[0], "Qzwalkmarka").await?;
    let mut b = Home::load(&w, "B", ids[1], "Qzwalkmarkb").await?;
    walk_both(&w, &mut a, &mut b).await
}

/// A household founded through an enrollment link, filled with the demo's records, against the
/// operator's household.
#[tokio::test]
async fn an_enrolled_household_and_the_operators_never_reach_each_other() -> R {
    let w = world().await?;
    seed_demo(&w.db.pool, &w.rt.settings, &w.rt.blobs, false).await?;
    let operator: Uuid = {
        let mut c = w.db.pool.acquire().await?;
        household::instance_operator(&mut c)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no operator"))?
    };
    let friend = {
        let mut c = w.db.pool.acquire().await?;
        let (_, code) = household::issue_household_enrollment(&mut c, operator, "Noa Ferrer", "en").await?;
        let kek = w.rt.blobs.keyring().map(|k| k.kek().clone());
        household::enroll_household(
            &mut c,
            &code,
            &household::OwnerIn {
                display_name: "Noa Ferrer",
                locale: "en",
                ..Default::default()
            },
            kek.as_ref(),
        )
        .await?
    };
    seed_demo_into(&w.db.pool, &w.rt.settings, &w.rt.blobs, friend.household_id).await?;
    let tag: Option<String> = sqlx::query_scalar("select login_tag from household where id = $1")
        .bind(friend.household_id)
        .fetch_one(&w.db.pool)
        .await?;
    anyhow::ensure!(tag.is_some(), "the enrolled household has no sign-in tag");
    let operator_home: Uuid = sqlx::query_scalar("select household_id from app_user where id = $1")
        .bind(operator)
        .fetch_one(&w.db.pool)
        .await?;
    let mut a = Home::load(&w, "operator", operator_home, "Qzwalkmarko").await?;
    let mut f = Home::load(&w, "friend", friend.household_id, "Qzwalkmarkf").await?;
    walk_both(&w, &mut a, &mut f).await
}
