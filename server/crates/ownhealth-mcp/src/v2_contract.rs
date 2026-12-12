//! Shared schemas, visibility and pagination for MCP v2. The shipped tools keep their contract.

use std::collections::BTreeSet;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, FixedOffset, NaiveDate};
use hmac::{Hmac, KeyInit, Mac};
use ownhealth_core::access::{self, Permission, Principal, ProfileRef, Scopes};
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

pub fn profile_not_granted() -> ToolError {
    ToolError::fix(
        PROFILE_NOT_GRANTED,
        "This profile is unavailable.",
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

/// One eligible profile must independently satisfy every requirement of a v2 tool.
pub fn can_discover(spec: &ToolSpec, profiles: &[Permission], legacy_scopes: &Scopes) -> bool {
    if spec.name == crate::tools::change::SPEC.name {
        return profiles.iter().any(crate::tools::change::available_on);
    }
    if crate::tools::imports::is_transfer(spec.name) {
        return profiles
            .iter()
            .any(ownhealth_core::documents::import_transfer::TransferAccess::can_stage_document);
    }
    if spec.is_v2() {
        profiles
            .iter()
            .any(|p| p.has_ordinary_grant && spec.visible(&p.own_scopes))
    } else {
        spec.visible(legacy_scopes)
    }
}

pub fn profile_handle(secret: &str, principal: &Principal, perm: &Permission) -> String {
    if principal.identity_mode == "full" {
        perm.profile.slug.clone()
    } else {
        handle(secret, principal, "profile", perm.profile.id)
    }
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

/// A revoked handle, missing profile, and foreign profile have the same response.
pub async fn require_profile(
    conn: &mut PgConnection,
    principal: &Principal,
    secret: &str,
    name: &str,
) -> ToolResult<Permission> {
    if is_profile_handle(name) {
        return access::accessible_profiles(conn, principal)
            .await?
            .into_iter()
            .find(|p| p.has_ordinary_grant && profile_handle(secret, principal, p) == name)
            .map(|p| p.own_only())
            .ok_or_else(|| profile_not_granted().into());
    }
    match access::require(conn, principal, ProfileRef::Name(name), None, None).await {
        Ok(p) if p.has_ordinary_grant => Ok(p.own_only()),
        Ok(_) | Err(Error::AccessDenied { .. } | Error::NotFound(_)) => Err(profile_not_granted().into()),
        Err(e) => Err(e.into()),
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
