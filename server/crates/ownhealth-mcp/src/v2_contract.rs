//! Shared schemas, visibility and pagination for MCP v2. The shipped tools keep their contract.

use std::collections::BTreeSet;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, FixedOffset, NaiveDate};
use hmac::{Hmac, KeyInit, Mac};
use ownhealth_core::access::{self, Permission, Principal, ProfileRef};
use ownhealth_core::secrets::SecretBox;
use ownhealth_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::envelope::ToolError;
use crate::tools::{ToolResult, ToolSpec};

pub const DEFAULT_LIMIT: usize = 25;
pub const MAX_LIMIT: usize = 100;

pub const BAD_INPUT: &str = "bad_input";
pub const PROFILE_NOT_GRANTED: &str = "profile_not_granted";
pub const SCOPE_MISSING: &str = "scope_missing";
pub const STALE_VERSION: &str = "stale_version";
pub const IDEMPOTENCY_CONFLICT: &str = "idempotency_conflict";

pub fn id_schema() -> Value {
    json!({"type": "string", "minLength": 1, "maxLength": 128})
}

pub fn src_schema() -> Value {
    json!({"type": "string", "pattern": "^src_[a-z0-9_]+$", "maxLength": 128})
}

pub fn version_schema() -> Value {
    id_schema()
}

pub fn date(value: &str) -> Option<NaiveDate> {
    let parsed = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    (parsed.format("%Y-%m-%d").to_string() == value).then_some(parsed)
}

pub fn instant(value: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(value).ok()
}

pub fn collection_properties() -> Map<String, Value> {
    Map::from_iter([
        (
            "limit".into(),
            json!({"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT}),
        ),
        (
            "cursor".into(),
            json!({"type": "string", "minLength": 1, "maxLength": 4096}),
        ),
    ])
}

pub fn bad_input() -> ToolError {
    ToolError::fix(
        BAD_INPUT,
        "These arguments are invalid.",
        "Check the tool's input schema.",
    )
}

/// A record whose end is before its start: says which two fields, so the agent can fix the one
/// that is wrong instead of guessing from the schema.
pub fn date_range(start: &str, end: &str) -> ToolError {
    ToolError::fix(
        BAD_INPUT,
        format!("{end} is before {start}: a record cannot end before it starts."),
        format!("Give {end} on or after {start}, or leave {end} empty when it is not known."),
    )
    .with("field", json!(end))
    .with("start_field", json!(start))
}

/// A model that failed validation: an end before the start says so ([`date_range`]); anything else
/// is the generic [`bad_input`].
pub fn invalid_model(e: Error) -> ToolError {
    match e {
        Error::DateRange { start, end } => date_range(start, end),
        _ => bad_input(),
    }
}

pub fn bad_cursor() -> ToolError {
    ToolError::fix(
        BAD_INPUT,
        "This cursor is invalid for the current call.",
        "Repeat the call without cursor.",
    )
}

/// What a refused profile reads as.
pub const PROFILE_UNAVAILABLE: &str = "This profile is unavailable.";

pub fn profile_not_granted() -> ToolError {
    ToolError::fix(
        PROFILE_NOT_GRANTED,
        PROFILE_UNAVAILABLE,
        "Call list_profiles for the available profiles.",
    )
}

pub fn scope_missing() -> ToolError {
    ToolError::fix(
        SCOPE_MISSING,
        "This token does not have the required permissions.",
        "Check the token and profile grant.",
    )
}

/// What a profile grant that may not write is called in `needs` and `missing`.
pub const WRITE_GRANT: &str = "write access to the profile";

/// `scope_missing` that names what the call needs and what this token lacks of it, as v1 tools do.
/// `needs` is read as all of them unless `any` is set.
pub fn scope_missing_for(needs: &[&str], missing: &[&str], any: bool) -> ToolError {
    let joiner = if any { " or " } else { " and " };
    let message = if missing.is_empty() {
        "This token does not have the required permissions.".to_string()
    } else {
        format!(
            "This token does not have the required permissions: missing {}.",
            missing.join(", ")
        )
    };
    ToolError::fix(
        SCOPE_MISSING,
        message,
        format!(
            "Needs {}. Ask the profile's owner for a token with that access.",
            needs.join(joiner)
        ),
    )
    .with("needs", json!(needs))
    .with("missing", json!(missing))
}

/// `scope_missing_for` from a permission: each of `needs` the permission does not hold.
/// `read:sensitive` is judged with the category scope beside it in `needs`, as
/// [`Permission::may_read_sensitive`] judges it.
pub fn scope_missing_on(perm: &Permission, needs: &[&str]) -> ToolError {
    const SENSITIVE: &str = "read:sensitive";
    let category = needs
        .iter()
        .copied()
        .find(|scope| *scope != SENSITIVE && *scope != WRITE_GRANT);
    let missing: Vec<&str> = needs
        .iter()
        .copied()
        .filter(|scope| match *scope {
            WRITE_GRANT => !perm.can("write"),
            SENSITIVE => category.is_none_or(|category| !perm.may_read_sensitive(category)),
            other => !perm.has(other),
        })
        .collect();
    scope_missing_for(needs, &missing, false)
}

/// `bad_input` that names the argument at fault (`fields.conditions.0.condition_kind`) and why.
/// `allowed` lists the accepted values of a closed set.
pub fn bad_input_at(path: &str, reason: &str, allowed: Option<&[Value]>) -> ToolError {
    let place = if path.is_empty() { "arguments" } else { path };
    let mut fix = format!("Correct {place} as the message says, then call again.");
    if let Some(values) = allowed {
        let shown: Vec<String> = values
            .iter()
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .collect();
        fix = format!("Use one of: {}.", shown.join(", "));
    }
    let mut error = ToolError::fix(BAD_INPUT, format!("Invalid {place}: {reason}"), fix).with("field", json!(place));
    if let Some(values) = allowed {
        error = error.with("allowed", json!(values));
    }
    error
}

/// A UUID argument, or an error that names the field and shows the form.
pub fn uuid_arg(args: &Map<String, Value>, field: &str) -> ToolResult<Uuid> {
    args.get(field)
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| {
            ToolError::fix(
                BAD_INPUT,
                format!("Invalid {field}: it is a UUID such as 3f2c9a4e-8b1d-4c7a-9e2f-5a6b7c8d9e0f."),
                uuid_fix(field),
            )
            .with("field", json!(field))
            .into()
        })
}

/// How to correct a UUID argument: a request ID is the caller's own, any other ID names something
/// an earlier answer returned, and a new random one would name nothing.
fn uuid_fix(field: &str) -> String {
    match field {
        "request_id" => "Send a new random UUID as request_id.".into(),
        "transfer_id" => "Send the transfer_id that begin_import returned for this file.".into(),
        _ => format!("Send the {field} an earlier answer returned."),
    }
}

/// A YYYY-MM-DD argument, or an error that names the field.
pub fn date_arg(args: &Map<String, Value>, field: &str) -> ToolResult<NaiveDate> {
    args.get(field)
        .and_then(Value::as_str)
        .and_then(date)
        .ok_or_else(|| bad_input_at(field, "is not a date in YYYY-MM-DD form, such as 2026-03-01", None).into())
}

/// `from` and `to` in order, or an error that names `to`.
pub fn date_window(args: &Map<String, Value>) -> ToolResult<(NaiveDate, NaiveDate)> {
    let (from, to) = (date_arg(args, "from")?, date_arg(args, "to")?);
    if from > to {
        return Err(bad_input_at("to", &format!("{to} is before from ({from}); send from <= to"), None).into());
    }
    Ok((from, to))
}

/// A core validation error (`relationship: unknown code "x"`) as `bad_input` under `prefix`
/// (`fields`); any other error stays as it is.
pub fn invalid_field(prefix: &str, error: Error) -> crate::tools::Fail {
    match error {
        Error::Invalid(message) => {
            let (field, reason) = message.split_once(": ").unwrap_or(("", message.as_str()));
            let path = match (prefix.is_empty(), field.is_empty()) {
                (_, true) => prefix.to_string(),
                (true, false) => field.to_string(),
                (false, false) => format!("{prefix}.{field}"),
            };
            bad_input_at(&path, reason, None).into()
        }
        other => other.into(),
    }
}

/// A LOINC code as an agent may write it (`LOINC:8480-6`, `loinc:8480-6`, `8480-6`, with spaces
/// around it) as OwnHealth stores it (`8480-6`); None when it is not a LOINC code. Every tool that
/// takes a LOINC code reads it through this.
pub fn loinc(value: &str) -> Option<String> {
    // the white space `\s` matches in [`LOINC_PATTERN`] (ECMA-262: Unicode White_Space and U+FEFF)
    let space = |c: char| c.is_whitespace() || c == '\u{feff}';
    let v = value.trim_matches(space);
    let bare = match v.get(..6) {
        Some(head) if head.eq_ignore_ascii_case("loinc:") => v[6..].trim_start_matches(space),
        _ => v,
    };
    let (num, check) = bare.split_once('-')?;
    let ok = (1..=7).contains(&num.len())
        && num.bytes().all(|b| b.is_ascii_digit())
        && check.len() == 1
        && check.bytes().all(|b| b.is_ascii_digit());
    ok.then(|| bare.to_string())
}

/// The JSON Schema pattern [`loinc`] accepts, for tool input schemas.
pub const LOINC_PATTERN: &str = r"^\s*([Ll][Oo][Ii][Nn][Cc]:\s*)?[0-9]{1,7}-[0-9]\s*$";

pub fn stale_version() -> ToolError {
    ToolError::fix(
        STALE_VERSION,
        "The record has changed.",
        "Read its current version and submit a new request.",
    )
}

pub fn idempotency_conflict() -> ToolError {
    ToolError::fix(
        IDEMPOTENCY_CONFLICT,
        "This request ID is already in use.",
        "Use a new request ID for a different change.",
    )
}

/// Normalize JSON object ordering without changing array order.
pub fn canonical(value: Value) -> Value {
    let mut value = value;
    value.sort_all_objects();
    value
}

pub fn filter_args(spec: &ToolSpec, args: &Map<String, Value>) -> Value {
    let mut filters = args.clone();
    filters.shift_remove("cursor");
    filters.shift_remove("profile");
    if (spec.input_schema)().pointer("/properties/limit").is_some() {
        filters.entry("limit").or_insert_with(|| json!(DEFAULT_LIMIT));
    }
    canonical(Value::Object(filters))
}

pub fn collection_limit(args: &Map<String, Value>) -> usize {
    args.get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_LIMIT, |n| n as usize)
}

/// One eligible profile must independently satisfy every requirement of a tool: scopes granted on
/// different profiles never add up to a tool no single profile can use.
pub fn can_discover(spec: &ToolSpec, profiles: &[Permission]) -> bool {
    if spec.name == crate::tools::change::SPEC.name {
        return profiles.iter().any(crate::tools::change::available_on);
    }
    if crate::tools::imports::is_transfer(spec.name) {
        return profiles
            .iter()
            .any(ownhealth_core::documents::import_transfer::TransferAccess::can_stage_mcp_import);
    }
    if spec.is_v2() {
        profiles
            .iter()
            .any(|p| p.has_ordinary_grant && spec.visible(&p.own_scopes))
    } else {
        profiles.iter().any(|p| spec.visible(&p.scopes))
    }
}

pub fn profile_handle(secret: &str, principal: &Principal, perm: &Permission) -> String {
    if principal.identity_mode == "full" {
        perm.profile.slug.clone()
    } else {
        handle(secret, principal, "profile", perm.profile.id)
    }
}

/// The profile's handle whatever the token's own mode, for an answer a call made minimal.
pub fn minimal_profile_handle(secret: &str, principal: &Principal, perm: &Permission) -> String {
    handle(secret, principal, "profile", perm.profile.id)
}

pub fn profile_source(secret: &str, principal: &Principal, profile: Uuid) -> String {
    handle(secret, principal, "src_profile", profile)
}

pub fn record_handle(secret: &str, principal: &Principal, kind: &str, id: Uuid) -> String {
    if principal.identity_mode == "full" {
        id.to_string()
    } else {
        handle(secret, principal, &format!("record_{kind}"), id)
    }
}

pub fn record_version(secret: &str, principal: &Principal, kind: &str, revision: Uuid) -> String {
    handle(secret, principal, &format!("version_{kind}"), revision)
}

fn handle(secret: &str, principal: &Principal, kind: &str, id: Uuid) -> String {
    let key = Sha256::digest(secret.as_bytes());
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&key).unwrap_or_else(|_| unreachable!());
    mac.update(b"OwnHealth MCP v2 handle");
    mac.update(kind.as_bytes());
    mac.update(principal.token_id.unwrap_or_default().as_bytes());
    mac.update(id.as_bytes());
    format!("{kind}_{}", hex::encode(&mac.finalize().into_bytes()[..16]))
}

pub(crate) fn is_profile_handle(name: &str) -> bool {
    name.strip_prefix("profile_").is_some_and(|digest| {
        digest.len() == 32
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// minimal mode names a profile by its opaque handle only: a slug is a first name, so a slug
/// that opened a profile would confirm the name and bind it to the handle. An input names the
/// profile by its handle or by `me`; any other name meets [`profile_refusal_by_handle`], without a
/// lookup.
pub fn by_handle_only(principal: &Principal) -> bool {
    crate::redact::stricter(&principal.identity_mode, None) == "minimal"
}

/// `profile_not_granted` in minimal mode for a name that is not a handle: the profiles this token
/// may name, each by its handle, in handle order (slug order would tell the names' order). The
/// answer is the same whatever name was asked, and it is how an agent whose token cannot list
/// profiles learns the handles.
pub async fn profile_refusal_by_handle(
    conn: &mut PgConnection,
    principal: &Principal,
    secret: &str,
    message: &str,
) -> ToolResult<ToolError> {
    let mut allowed: Vec<String> = access::accessible_profiles(conn, principal)
        .await?
        .iter()
        .filter(|p| p.has_ordinary_grant)
        .map(|p| minimal_profile_handle(secret, principal, p))
        .collect();
    allowed.sort();
    let list = if allowed.is_empty() {
        "none".to_string()
    } else {
        allowed.join(", ")
    };
    Ok(ToolError::fix(PROFILE_NOT_GRANTED, message, format!("Use one of: {list}.")).with("allowed", json!(allowed)))
}

/// The profile an input names: its slug (not in minimal mode, [`by_handle_only`]), `me`, or a
/// handle an answer named it by (`profile_<hex>`, the handle of either identity mode), resolved
/// among this token's own grants only. A revoked handle, a missing profile and a foreign one have
/// the same response.
pub async fn named_profile(
    conn: &mut PgConnection,
    principal: &Principal,
    secret: &str,
    name: &str,
) -> ToolResult<Permission> {
    if is_profile_handle(name) {
        return access::accessible_profiles(conn, principal)
            .await?
            .into_iter()
            .find(|p| {
                profile_handle(secret, principal, p) == name || minimal_profile_handle(secret, principal, p) == name
            })
            .ok_or_else(|| profile_not_granted().into());
    }
    if by_handle_only(principal) && name != "me" {
        return Err(profile_refusal_by_handle(conn, principal, secret, PROFILE_UNAVAILABLE)
            .await?
            .into());
    }
    match access::require(conn, principal, ProfileRef::Name(name), None, None).await {
        Ok(p) => Ok(p),
        Err(Error::AccessDenied { .. } | Error::NotFound(_)) => Err(profile_not_granted().into()),
        Err(e) => Err(e.into()),
    }
}

/// [`named_profile`] through an ordinary grant, without emergency access: what a v2 call reads.
pub async fn require_profile(
    conn: &mut PgConnection,
    principal: &Principal,
    secret: &str,
    name: &str,
) -> ToolResult<Permission> {
    match named_profile(conn, principal, secret, name).await? {
        p if p.has_ordinary_grant => Ok(p.own_only()),
        _ => Err(profile_not_granted().into()),
    }
}

/// The visible IDs in a page, selected after the response budget has been applied.
pub fn returned_ids(data: &Value, key: &str, id_field: &str, ids_by_handle: &[(String, Uuid)]) -> Vec<String> {
    let shown: BTreeSet<&str> = data
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row.get(id_field).and_then(Value::as_str))
        .collect();
    ids_by_handle
        .iter()
        .filter(|(handle, _)| shown.contains(handle.as_str()))
        .map(|(_, id)| id.to_string())
        .collect()
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Cursor {
    pub cutoff: DateTime<FixedOffset>,
    pub after: Value,
    /// The household's shared family history captured by the first page, which later pages read
    /// shared relatives at (`docs/design/shared-ancestor-sources.md`, section 5.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family_history: Option<ownhealth_core::family::shared::History>,
}

fn cursor_box(secret: &str) -> Result<SecretBox> {
    let mut digest = Sha256::new();
    digest.update(b"ownhealth.mcp.v2.cursor:");
    digest.update(secret.as_bytes());
    SecretBox::new(&digest.finalize())
}

/// Encrypt the sort key and read cutoff, with the query hash bound as associated data.
pub(crate) fn encode_page(secret: &str, query: &str, cursor: &Cursor) -> Result<String> {
    let value = serde_json::to_vec(cursor)?;
    Ok(URL_SAFE_NO_PAD.encode(cursor_box(secret)?.seal(&value, query.as_bytes())?))
}

pub(crate) fn decode_page(secret: &str, query: &str, cursor: &str) -> ToolResult<Cursor> {
    let packed = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| bad_cursor())?;
    let value = cursor_box(secret)?
        .open(&packed, query.as_bytes())
        .map_err(|_| bad_cursor())?;
    serde_json::from_slice(&value).map_err(|_| bad_cursor().into())
}
