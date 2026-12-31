//! Profile enumeration and the resolver for its token-bound identity citations.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, Utc};
use ownhealth_core::Error;
use ownhealth_core::access::{self, Permission};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::wearables::newest_day;
use super::{Answer, Call, ToolResult, ToolSpec, source};
use crate::gate;
use crate::redact;
use crate::v2_contract;

fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": v2_contract::collection_properties(),
        "additionalProperties": false,
    })
}

pub fn data_schema() -> Value {
    json!({
        "type": "object",
        "required": ["profiles"],
        "properties": {
            "profiles": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["profile", "relationship", "src"],
                    "properties": {
                        "profile": v2_contract::id_schema(),
                        "relationship": {"enum": ["self", "partner", "child", "parent", "other"]},
                        "label": {
                            "type": "object",
                            "required": ["trust", "origin", "text"],
                            "properties": {
                                "trust": {"const": "untrusted_text"},
                                "origin": {"const": "person_note"},
                                "text": {"type": "string"},
                            },
                        },
                        "age_band": {"type": "string"},
                        "deceased": {"type": "boolean"},
                        "freshness": {
                            "type": "object",
                            "properties": {
                                "labs": {"type": "string"},
                                "vitals": {"type": "string"},
                                "wearables": {"type": "string"},
                            },
                            "additionalProperties": false,
                        },
                        "src": v2_contract::src_schema(),
                    },
                    "additionalProperties": false,
                },
            },
        },
        "additionalProperties": false,
    })
}

pub static SPEC: ToolSpec = ToolSpec {
    name: "list_profiles",
    title: "Available profiles",
    description: "List the profiles this token may read with read:summary. Each profile has a source citation.",
    input_schema,
    any_scope: &["read:summary"],
    all_scopes: &[],
    profile_bound: false,
    read_only: true,
};

fn identity(call: &Call<'_>, perm: &Permission) -> ToolResult<Map<String, Value>> {
    let profile = &perm.profile;
    let mut row = Map::new();
    row.insert(
        "profile".into(),
        json!(v2_contract::profile_handle(
            &call.rt.settings.secret_key,
            call.principal,
            perm
        )),
    );
    let relationship = match profile.relationship.as_deref() {
        Some(value @ ("self" | "partner" | "child" | "parent" | "other")) => value,
        _ if profile.user_id == call.principal.user_id => "self",
        _ => "other",
    };
    row.insert("relationship".into(), json!(relationship));
    if call.mode == "full" {
        row.insert("label".into(), untrusted(Some(&profile.display_name), "person_note")?);
    }
    if let Some(band) = redact::age_band(profile.age_on(call.as_of.day)) {
        row.insert("age_band".into(), json!(band));
    }
    row.insert("deceased".into(), json!(profile.deceased));
    Ok(row)
}

/// How many results are read at a time to find the newest one the caller may see.
const RESULT_BATCH: usize = 100;

/// Where the date goes, the category, its scope, and the results read: their date and source.
type ResultBatch = (usize, &'static str, &'static str, Vec<(NaiveDate, String)>);

/// The date of the newest lab and vital result the caller may see, up to `until`, for each of the two
/// whose scope the caller has. A result with a sensitive label the caller may not read never counts, and
/// neither does one whose source is hidden from the caller (issue 627).
pub(crate) async fn newest_results(
    conn: &mut PgConnection,
    perm: &Permission,
    until: Option<DateTime<Utc>>,
) -> Result<Vec<(&'static str, Option<NaiveDate>)>, Error> {
    let kinds = [
        ("labs", "laboratory", "read:labs"),
        ("vitals", "vital-signs", "read:vitals"),
    ];
    let mut found: Vec<(&'static str, Option<NaiveDate>)> = Vec::new();
    let mut open = Vec::new();
    for (key, category, scope) in kinds {
        if perm.has(scope) {
            open.push((found.len(), category, scope));
            found.push((key, None));
        }
    }
    if open.is_empty() {
        return Ok(found);
    }
    // the majority of the profile's own household: a call that lists profiles has none of its own
    let majority = access::majority(&mut *conn, perm.profile.household_id).await?;
    let policy = gate::genome_gate(perm, access::today(), majority);
    let mut offset = 0usize;
    while !open.is_empty() {
        let mut batches: Vec<ResultBatch> = Vec::new();
        for (at, category, scope) in open {
            let rows = sqlx::query_as(
                "select effective_at::date, src_id from observation \
                 where profile_id = $1 and category = $2 and status = 'current' \
                   and ($3::timestamptz is null or (recorded_at <= $3 and effective_at <= $3)) \
                   and ($4 or cardinality(sensitivity) = 0) \
                 order by effective_at desc, id limit $5 offset $6",
            )
            .bind(perm.profile.id)
            .bind(category)
            .bind(until)
            .bind(perm.may_read_sensitive(scope))
            .bind(RESULT_BATCH as i64)
            .bind(offset as i64)
            .fetch_all(&mut *conn)
            .await?;
            batches.push((at, category, scope, rows));
        }
        // both kinds in one check: the gate reads many tables, whatever the number of sources
        let sources: BTreeSet<&String> = batches.iter().flat_map(|b| b.3.iter().map(|(_, src)| src)).collect();
        let sources: Vec<String> = sources.into_iter().cloned().collect();
        let hidden = gate::hidden_reasons_for(&mut *conn, perm, policy, &sources, true, until).await?;
        open = Vec::new();
        for (at, category, scope, rows) in batches {
            let newest = rows.iter().find(|(_, src)| !hidden.contains_key(src));
            if let Some((date, _)) = newest {
                found[at].1 = Some(*date);
            } else if rows.len() == RESULT_BATCH {
                open.push((at, category, scope));
            }
        }
        offset += RESULT_BATCH;
    }
    Ok(found)
}

async fn freshness(call: &mut Call<'_>, perm: &Permission) -> ToolResult<Map<String, Value>> {
    let mut result = Map::new();
    let cutoff = call.as_of.at_utc();
    for (key, date) in newest_results(&mut *call.conn, perm, cutoff).await? {
        if let Some(date) = date {
            result.insert(key.into(), date_value(call, date));
        }
    }
    if perm.has("read:wearables") {
        let date = newest_day(&mut *call.conn, perm, cutoff).await?;
        if let Some(date) = date {
            result.insert("wearables".into(), date_value(call, date));
        }
    }
    Ok(result)
}

fn date_value(call: &Call<'_>, date: NaiveDate) -> Value {
    let date = date.to_string();
    if call.mode == "minimal" {
        json!(redact::relative(&date, call.as_of.day))
    } else {
        json!(date)
    }
}

pub async fn list_profiles(call: &mut Call<'_>) -> ToolResult<Answer> {
    let secret = call.rt.settings.secret_key.clone();
    let after = match call.inner_cursor.as_ref() {
        Some(Value::String(key)) => Some(key.as_str()),
        None => None,
        Some(_) => return Err(v2_contract::bad_cursor().into()),
    };
    let mut profiles: Vec<_> = access::accessible_profiles(&mut *call.conn, call.principal)
        .await?
        .into_iter()
        .filter(|p| p.has_ordinary_grant && p.own_scopes.contains("read:summary"))
        .map(|p| (v2_contract::profile_handle(&secret, call.principal, &p), p.own_only()))
        .filter(|(handle, _)| after.is_none_or(|key| handle.as_str() > key))
        .collect();
    profiles.sort_unstable_by(|(one, _), (two, _)| one.cmp(two));

    let cutoff = call.as_of.at_utc();
    let known: Vec<uuid::Uuid> = sqlx::query_scalar(
        "select profile_id from profile_grant \
         where user_id = $1 and profile_id = any($2) and granted_at <= $3",
    )
    .bind(call.principal.user_id)
    .bind(profiles.iter().map(|(_, p)| p.profile.id).collect::<Vec<_>>())
    .bind(cutoff)
    .fetch_all(&mut *call.conn)
    .await?;
    profiles.retain(|(_, p)| known.contains(&p.profile.id));

    let limit = v2_contract::collection_limit(&call.args);
    let more = profiles.len() > limit;
    profiles.truncate(limit);
    let mut rows = Vec::with_capacity(profiles.len());
    for (_, perm) in &profiles {
        let mut row = identity(call, perm)?;
        row.insert(
            "src".into(),
            json!(v2_contract::profile_source(&secret, call.principal, perm.profile.id)),
        );
        let fresh = freshness(call, perm).await?;
        if !fresh.is_empty() {
            row.insert("freshness".into(), Value::Object(fresh));
        }
        rows.push(Value::Object(row));
    }

    let mut answer = Answer::new(Map::from_iter([("profiles".into(), json!(rows))]));
    answer.pageable = Some("profiles");
    answer.keyset = Some(super::Keyset {
        more,
        key: |row| row["profile"].clone(),
    });
    answer.audit_profile_handles = profiles.into_iter().map(|(handle, p)| (handle, p.profile.id)).collect();
    answer.prune = false;
    Ok(answer)
}

pub async fn resolve_source(call: &mut Call<'_>, id: &str) -> ToolResult<Answer> {
    let secret = &call.rt.settings.secret_key;
    let perm = access::accessible_profiles(&mut *call.conn, call.principal)
        .await?
        .into_iter()
        .filter(|p| p.has_ordinary_grant && p.own_scopes.contains("read:summary"))
        .find(|p| v2_contract::profile_source(secret, call.principal, p.profile.id) == id)
        .ok_or_else(source::unknown)?;

    let printed = identity(call, &perm)?;
    // the call has no profile of its own, so the one of the source says whether the minor rule applies
    let majority = access::majority(&mut *call.conn, perm.profile.household_id).await?;
    let minor = gate::genome_gate(&perm, access::today(), majority).minor && perm.has("read:genome");
    let data = Map::from_iter([
        ("src_id".into(), json!(id)),
        ("status".into(), json!("current")),
        ("kind".into(), json!("profile_identity")),
        ("printed".into(), Value::Object(printed)),
    ]);
    let mut answer = Answer::new(data);
    answer.profile_slug = Some(v2_contract::profile_handle(secret, call.principal, &perm));
    answer.withheld = Some(json!({"sensitive": 0, "by_scope": [], "minor_rule": i64::from(minor)}));
    answer.audit_profile_id = Some(perm.profile.id);
    answer.audit_resources = Some(("profile", vec![perm.profile.id.to_string()]));
    answer.prune = false;
    Ok(answer)
}
