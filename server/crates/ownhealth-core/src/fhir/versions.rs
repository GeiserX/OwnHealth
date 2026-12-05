//! Identity and version resolution for FHIR imports and review decisions.

use serde_json::Value;
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::access::{Principal, lock_own_permission};
use crate::error::{Error, Result};
use crate::review::ReviewItem;

pub struct ResourceIdentity<'a> {
    pub table: &'static str,
    pub tail: &'a str,
    pub resource: &'a Value,
    /// The name and code resolved through a Medication reference.
    pub medicine: Option<(&'a str, Option<&'a str>)>,
}

/// The tail of a received Observation's row reference, `Observation/<id>` plus the `#componentN` of a
/// panel's component: what follows the bundle key in `import_ref` (`<bundle>/<tail>`). The id is read
/// from the resource, because an id may itself hold `/Observation/`. A resource with no string id is
/// keyed by its content hash, which holds no `/`.
pub fn observation_tail(import_ref: &str, resource: &Value) -> Option<String> {
    match resource.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
        Some(id) => {
            let base = format!("Observation/{id}");
            if import_ref.ends_with(&format!("/{base}")) {
                return Some(base);
            }
            let (head, component) = import_ref.rsplit_once("#component")?;
            (!component.is_empty()
                && component.bytes().all(|b| b.is_ascii_digit())
                && head.ends_with(&format!("/{base}")))
            .then(|| format!("{base}#component{component}"))
        }
        None => import_ref
            .rsplit_once("/Observation/")
            .map(|(_, tail)| format!("Observation/{tail}")),
    }
}

pub fn reference_pattern(tail: &str) -> String {
    format!(
        "%/{}",
        tail.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
    )
}

#[derive(sqlx::FromRow)]
pub struct ResourceVersion {
    pub id: Uuid,
    pub same_json: bool,
    pub same_issuer: bool,
    pub ancestor_revision: Option<Uuid>,
    /// Nothing records who sent this version: its bundle names no issuer, it came from a SMART
    /// Health Card file imported before migration 1393 (`fhir_source_issuer`), or (a shared
    /// relative) it holds a received resource from before sources were recorded.
    pub issuer_unknown: bool,
    /// The issuer key a release before migration 1393 matched this version by, when it came from a
    /// SMART Health Card file imported then (`fhir_legacy_card_issuer`): that release took a later
    /// bundle with this unsigned key for the same issuer.
    pub legacy_issuer: Option<String>,
    ancestor_id: Option<Uuid>,
    document_id: Option<Uuid>,
    sensitive: bool,
    category: Option<String>,
}

/// The stored versions of `identity` on the profile. `same_issuer` holds for a version from the same
/// bundle of the same document, or from a bundle whose issuer is `issuer` (each bundle of a file
/// keeps its own issuer: a SMART Health Card file holds one bundle per card; a key imported before
/// migration 1393 has the issuer its document recorded, see `fhir_source_issuer`). Only a SMART Health
/// Card file holds several bundles: every key of any other document names its one bundle
/// (`fhir_same_bundle`). `bundle` is the key of the bundle being imported or reviewed
/// (`<bundle>/<type>/<id>` is its `import_ref`).
pub async fn resource_versions(
    conn: &mut PgConnection,
    profile_id: Uuid,
    document_id: Uuid,
    issuer: Option<&str>,
    bundle: Option<&str>,
    identity: &ResourceIdentity<'_>,
    lock: bool,
) -> Result<Vec<ResourceVersion>> {
    let table = identity.table;
    let category = if table == "observation" {
        "f.category"
    } else if table == crate::family::TABLE || crate::records::KINDS.iter().any(|(_, t)| *t == table) {
        "null::text"
    } else {
        return Err(Error::Invalid(format!("unknown FHIR projection table {table}")));
    };
    let same_medicine = if identity.medicine.is_some() {
        " and coalesce(received.data->>'name', f.name) = $8
          and (case when received.data->>'name' is not null then received.data->>'code' else f.code end)
              is not distinct from $9"
    } else {
        ""
    };
    let row_lock = if lock { " for update of f" } else { "" };
    // A shared relative compares with the resource it last received from this version's issuer and
    // resource id (or from this version's bundle, when the bundle names no issuer). A correction
    // that received nothing, or another issuer's resource, never stands in for it.
    let (received_revision, revision_id, ancestor_id, sensitive, family_joins, available, unattributed) =
        if table == crate::family::TABLE {
            (
                "received_revision.received_fhir, ",
                "ancestor_revision.id",
                "ancestor.id",
                "family_access.sensitive",
                "join family_member_access family_access on family_access.id = f.id
             left join family_ancestor ancestor on ancestor.id = f.ancestor_id
             left join family_ancestor_revision ancestor_revision on ancestor_revision.id = ancestor.revision_id
             left join lateral (
                select rr.received_fhir from family_ancestor_revision rr
                join src rs on rs.id = rr.received_src_id
                where rr.ancestor_id = ancestor.id and rr.received_fhir is not null and rs.import_ref like $2
                  and ((rs.document_id = s.document_id
                        and fhir_same_bundle(s.document_id,
                                left(rs.import_ref, length(rs.import_ref) - length($6) - 1),
                                left(s.import_ref, length(s.import_ref) - length($6) - 1)))
                       or (bi.issuer is not null and fhir_source_issuer(rs.document_id,
                               left(rs.import_ref, length(rs.import_ref) - length($6) - 1)) = bi.issuer))
                order by rr.recorded_at desc, rr.id desc limit 1
             ) received_revision on true",
                "and not family_access.unavailable",
                " or exists (select 1 from family_ancestor_revision ur where ur.ancestor_id = ancestor.id
                    and ur.received_fhir is not null and ur.received_src_id is null)",
            )
        } else {
            (
                "",
                "null::uuid",
                "null::uuid",
                "cardinality(f.sensitivity) > 0",
                "",
                "",
                "",
            )
        };
    // An accepted review item already keeps the received version and links it to the
    // fact it created. Use that snapshot even if approval rewrote the projected FHIR.
    // Imports without a review snapshot retain the stored-FHIR comparison.
    let sql = format!(
        "select f.id, coalesce(coalesce({received_revision}nullif(received.data->'fhir', 'null'::jsonb), f.fhir) = $5
                  {same_medicine}, false) as same_json,
         coalesce((s.document_id = $3
                   and fhir_same_bundle($3, left(s.import_ref, length(s.import_ref) - length($6) - 1), $7))
                  or (cast($4 as text) is not null and bi.issuer = $4), false)
            as same_issuer,
         (bi.issuer is null{unattributed}) as issuer_unknown,
         fhir_legacy_card_issuer(s.document_id, left(s.import_ref, length(s.import_ref) - length($6) - 1))
            as legacy_issuer,
         s.document_id, {sensitive} as sensitive, {category} as category, {revision_id} as ancestor_revision,
         {ancestor_id} as ancestor_id
         from {table} f join src s on s.id = f.src_id
         cross join lateral (
            select fhir_source_issuer(s.document_id, left(s.import_ref, length(s.import_ref) - length($6) - 1))
                as issuer
         ) bi
         {family_joins}
         left join lateral (
            select coalesce(r.payload->'observation', r.payload->'record', r.payload->'member') as data
            from review_item r
            where s.actor_kind = 'user' and r.document_id = s.document_id
              and r.kind in ('candidate_row', 'fhir_unmapped') and r.status = 'accepted'
              and r.payload->'src'->>'import_ref' = s.import_ref and f.id = any(r.result_ids)
            limit 1
         ) received on true
         where f.profile_id = $1 and s.kind = 'fhir_import' and f.status in ('current', 'provisional')
            and s.import_ref like $2 {available}
         order by f.recorded_at desc, f.id{row_lock}"
    );
    let mut query = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(reference_pattern(identity.tail))
        .bind(document_id)
        .bind(issuer)
        .bind(identity.resource)
        .bind(identity.tail)
        .bind(bundle);
    if let Some((name, code)) = identity.medicine {
        query = query.bind(name).bind(code);
    }
    Ok(query.fetch_all(conn).await?)
}

/// Callers must already hold the `profile` row lock in the strongest mode the transaction will need
/// (`lock_profile_for_update` or `lock_profile_for_share`) before calling `lock_versions`.
pub async fn lock_versions(conn: &mut PgConnection, profile_id: Uuid) -> Result<()> {
    // Concurrent imports and approvals must see each other's committed versions, including
    // when both start with no current row. One lock per profile covers the whole bundle.
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("ownhealth.fhir_versions:{profile_id}"))
        .execute(conn)
        .await?;
    Ok(())
}

pub enum Version {
    Unchanged {
        id: Uuid,
        ancestor_id: Option<Uuid>,
        same_issuer: bool,
    },
    Changed(Uuid),
    New,
}

/// Resolve identity only at review time and only against versions the reviewer can read.
/// The caller holds the profile version lock so concurrent decisions also see newly added facts.
pub async fn reviewed_version(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    identity: &ResourceIdentity<'_>,
    edited: bool,
) -> Result<Version> {
    review_version(conn, item, user_id, identity, edited, false).await
}

/// A move held for review also rechecks versions committed since the item was queued.
pub async fn reviewed_move_version(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    identity: &ResourceIdentity<'_>,
    edited: bool,
) -> Result<Version> {
    review_version(conn, item, user_id, identity, edited, true).await
}

async fn review_version(
    conn: &mut PgConnection,
    item: &ReviewItem,
    user_id: Uuid,
    identity: &ResourceIdentity<'_>,
    edited: bool,
    is_move: bool,
) -> Result<Version> {
    let (Some(document_id), Some(household_id), Some(profile_id)) =
        (item.document_id, item.household_id, item.profile_id)
    else {
        return Ok(Version::New);
    };
    // The issuer of the item's own bundle: another card of the same file may come from another one.
    let bundle = item.payload["src"]["import_ref"]
        .as_str()
        .and_then(|reference| reference.strip_suffix(identity.tail))
        .and_then(|reference| reference.strip_suffix('/'));
    let issuer: Option<Option<String>> = sqlx::query_scalar(
        "select fhir_source_issuer(d.id, $3) from document d
         where d.id = $1 and ($2 or d.flags->'reviewed_ingest' = 'true'::jsonb)",
    )
    .bind(document_id)
    .bind(is_move)
    .bind(bundle)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(issuer) = issuer else {
        return Ok(Version::New);
    };
    let permission = lock_own_permission(conn, &Principal::session(user_id, household_id), profile_id).await?;
    let candidates =
        resource_versions(conn, profile_id, document_id, issuer.as_deref(), bundle, identity, true).await?;
    let mut seen = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let unchanged = candidate.same_json && !edited;
        if !(candidate.same_issuer || is_move && unchanged) {
            continue;
        }
        let scope = candidate
            .category
            .as_deref()
            .map_or("read:records", crate::observations::category_scope);
        let readable = permission.has(scope)
            && (!candidate.sensitive || permission.may_read_sensitive(scope))
            && match candidate.document_id {
                Some(source) => crate::documents::file_opens(conn, &permission, source).await?,
                None => true,
            };
        seen.push(Seen {
            id: candidate.id,
            ancestor_id: candidate.ancestor_id,
            same_issuer: candidate.same_issuer,
            unchanged,
            readable,
        });
    }
    resolve(seen, is_move)
}

/// A candidate version after its readability check.
#[derive(Clone, Copy)]
struct Seen {
    id: Uuid,
    ancestor_id: Option<Uuid>,
    same_issuer: bool,
    unchanged: bool,
    readable: bool,
}

fn resolve(seen: Vec<Seen>, is_move: bool) -> Result<Version> {
    let mut version = Version::New;
    let mut unchanged_elsewhere = None;
    // An unchanged copy the reviewer cannot read blocks a move only when no readable same-issuer
    // copy settles it, whatever order the rows come in.
    let mut blocked = false;
    for candidate in seen {
        let unchanged = candidate.unchanged;
        if !candidate.readable {
            blocked |= is_move && unchanged;
            continue;
        }
        let duplicate = Version::Unchanged {
            id: candidate.id,
            ancestor_id: candidate.ancestor_id,
            same_issuer: candidate.same_issuer,
        };
        if candidate.same_issuer {
            if unchanged {
                return Ok(duplicate);
            }
            if matches!(version, Version::New) {
                version = Version::Changed(candidate.id);
            }
        } else {
            unchanged_elsewhere.get_or_insert(duplicate);
        }
    }
    if blocked {
        return Err(Error::Review("This document move still needs reconciliation.".into()));
    }
    if matches!(version, Version::New)
        && let Some(duplicate) = unchanged_elsewhere
    {
        version = duplicate;
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(id: u128, same_issuer: bool, readable: bool) -> Seen {
        Seen {
            id: Uuid::from_u128(id),
            ancestor_id: None,
            same_issuer,
            unchanged: true,
            readable,
        }
    }

    /// A readable, unchanged copy from the same issuer settles the move whatever order the rows
    /// come in, even when an unchanged copy elsewhere sits in a file the reviewer cannot open.
    #[test]
    fn a_readable_same_issuer_duplicate_wins_in_either_order() {
        let same = seen(1, true, true);
        let hidden = seen(2, false, false);
        for order in [vec![same, hidden], vec![hidden, same]] {
            let got = resolve(order, true);
            assert!(
                matches!(got, Ok(Version::Unchanged { id, same_issuer: true, .. }) if id == same.id),
                "{:?}",
                got.map(|_| ()).err()
            );
        }
    }

    /// The bundle key ends where the resource's own id begins, even when the id holds
    /// `/Observation/`, and a component row keeps its `#componentN`.
    #[test]
    fn an_observation_tail_is_read_from_the_resource_id() {
        let resource = serde_json::json!({"resourceType": "Observation", "id": "section/Observation/bp"});
        assert_eq!(
            observation_tail("reviewed/Observation/section/Observation/bp", &resource).as_deref(),
            Some("Observation/section/Observation/bp")
        );
        assert_eq!(
            observation_tail("reviewed/Observation/section/Observation/bp#component1", &resource).as_deref(),
            Some("Observation/section/Observation/bp#component1")
        );
        let odd = serde_json::json!({"resourceType": "Observation", "id": "bp#component3"});
        assert_eq!(
            observation_tail("b/Observation/bp#component3", &odd).as_deref(),
            Some("Observation/bp#component3")
        );
        assert_eq!(
            observation_tail("b/Observation/bp#component3#component0", &odd).as_deref(),
            Some("Observation/bp#component3#component0")
        );
        let keyless = serde_json::json!({"resourceType": "Observation"});
        assert_eq!(
            observation_tail("b/Observation/0a1b#component2", &keyless).as_deref(),
            Some("Observation/0a1b#component2")
        );
        assert_eq!(observation_tail("b/Observation/other", &resource), None);
    }

    /// With no such copy, an unchanged copy the reviewer cannot read still blocks the move, in
    /// either order with a readable copy from another issuer.
    #[test]
    fn an_unreadable_unchanged_copy_blocks_the_move_in_either_order() {
        let elsewhere = seen(1, false, true);
        let hidden = seen(2, false, false);
        for order in [vec![elsewhere, hidden], vec![hidden, elsewhere]] {
            assert!(matches!(resolve(order, true), Err(Error::Review(_))));
        }
    }
}
