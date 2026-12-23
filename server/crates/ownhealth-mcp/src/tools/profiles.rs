//! Profile enumeration and the resolver for its token-bound identity citations.

use chrono::NaiveDate;
use ownhealth_core::access::{self, Permission};
use ownhealth_core::text::untrusted;
use serde_json::{Map, Value, json};

use super::{Answer, Call, ToolResult, ToolSpec, source};
use crate::gate::genome_gate;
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

async fn freshness(call: &mut Call<'_>, perm: &Permission) -> ToolResult<Map<String, Value>> {
    let mut result = Map::new();
    let cutoff = call.as_of.at_utc();
    for (key, category, scope) in [
        ("labs", "laboratory", "read:labs"),
        ("vitals", "vital-signs", "read:vitals"),
    ] {
        if perm.has(scope) {
            let date: Option<NaiveDate> = sqlx::query_scalar(
                "select max(effective_at)::date from observation \
                 where profile_id = $1 and category = $2 and status = 'current' \
                   and recorded_at <= $3 and effective_at <= $3 \
                   and ($4 or cardinality(sensitivity) = 0)",
            )
            .bind(perm.profile.id)
            .bind(category)
            .bind(cutoff)
            .bind(perm.may_read_sensitive(scope))
            .fetch_one(&mut *call.conn)
            .await?;
            if let Some(date) = date {
                result.insert(key.into(), date_value(call, date));
            }
        }
    }
    if perm.has("read:wearables") {
        let date: Option<NaiveDate> = sqlx::query_scalar(
            "select max(r.t)::date from wearable_rollup r join wearable_source s on s.id = r.source_id \
             where r.profile_id = $1 and s.provider = any($2) and r.t <= $3",
        )
        .bind(perm.profile.id)
        .bind(ownhealth_core::providers::served_providers())
        .bind(cutoff)
        .fetch_one(&mut *call.conn)
        .await?;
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

    // whether the minor rule applies to this person, as in every other answer about them. The call itself gets no
    // profile, because the answer names the person by an opaque handle.
    let majority = access::majority(&mut *call.conn, perm.profile.household_id).await?;
    let minor = genome_gate(&perm, access::today(), majority).minor && perm.has("read:genome");

    let printed = identity(call, &perm)?;
    let data = Map::from_iter([
        ("src_id".into(), json!(id)),
        ("status".into(), json!("current")),
        ("kind".into(), json!("profile_identity")),
        ("printed".into(), Value::Object(printed)),
    ]);
    let mut answer = Answer::new(data);
    answer.profile_slug = Some(v2_contract::profile_handle(secret, call.principal, &perm));
    answer.audit_profile_id = Some(perm.profile.id);
    answer.audit_resources = Some(("profile", vec![perm.profile.id.to_string()]));
    answer.withheld = Some(json!({"minor_rule": i64::from(minor)}));
    answer.prune = false;
    Ok(answer)
}
