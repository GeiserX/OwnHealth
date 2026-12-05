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
    pub ancestor_id: Option<Uuid>,
    document_id: Option<Uuid>,
    /// The file of the received resource a shared relative's link is compared with, when that
    /// is not the link's own file. Only the family query returns it.
    #[sqlx(default)]
    receipt_document_id: Option<Uuid>,
    sensitive: bool,
    category: Option<String>,
}

pub async fn resource_versions(
    conn: &mut PgConnection,
    profile_id: Uuid,
    document_id: Uuid,
    issuer: Option<&str>,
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
        " and coalesce(received.data->>'name', f.name) = $6
          and (case when received.data->>'name' is not null then received.data->>'code' else f.code end)
              is not distinct from $7"
    } else {
        ""
    };
    let row_lock = if lock { " for update of f" } else { "" };
    // A shared relative's link keeps its first source, so the resources it matches are the ones it
    // received, each stored with its own source and issuer key (v1.0.4 moved the fact's source to the
    // last one instead). A received resource counts for a link only when it is connected to that
    // link: the link its import created, the link an approval corrected or the link a settled
    // document move reused (`received_member_id`), or the link whose own source sent it. Its file
    // must still be active and on the link's profile, so a file that was retracted, or that moved
    // away and was not settled onto this link, counts for no link. Among those resources the v1.0.4
    // rule holds: the last one from the incoming document or issuer makes the version the same
    // issuer's and compares with it (`incoming`). That issuer is the key the file had when the
    // resource arrived (`received_issuer`), because a later card of a card file replaces the
    // document's key. Otherwise the version compares with the last resource the link received
    // (`latest`). A link that received this resource id is a candidate even when a person added it.
    // Only a link that received nothing reads its own file's current key.
    let family = table == crate::family::TABLE;
    let (received_revision, revision_id, ancestor_id, sensitive, family_joins, available) = if family {
        (
            "receipt.incoming, receipt.latest, ",
            "coalesce(receipt.incoming_document, receipt.latest_document) as receipt_document_id, ancestor_revision.id",
            "ancestor.id",
            "family_access.sensitive",
            "join family_member_access family_access on family_access.id = f.id
             left join family_ancestor ancestor on ancestor.id = f.ancestor_id
             left join family_ancestor_revision ancestor_revision on ancestor_revision.id = ancestor.revision_id
             left join lateral (
                select count(*) > 0 as received,
                    (array_agg(rr.received_fhir order by rr.recorded_at desc, rr.id desc)
                        filter (where rs.document_id = $3
                                or (cast($4 as text) is not null and rr.received_issuer = $4)))[1] as incoming,
                    (array_agg(rr.received_fhir order by rr.recorded_at desc, rr.id desc))[1] as latest,
                    (array_agg(rd.id order by rr.recorded_at desc, rr.id desc)
                        filter (where rs.document_id = $3
                                or (cast($4 as text) is not null and rr.received_issuer = $4)))[1] as incoming_document,
                    (array_agg(rd.id order by rr.recorded_at desc, rr.id desc))[1] as latest_document
                from family_ancestor_revision rr
                join src rs on rs.id = rr.received_src_id
                join document rd on rd.id = rs.document_id
                where (rr.received_member_id = f.id or rr.received_src_id = f.src_id) and rr.received_fhir is not null
                  and rs.kind = 'fhir_import' and rs.import_ref like $2
                  and rd.status = 'active' and rd.profile_id = f.profile_id
             ) receipt on true",
            "and not family_access.unavailable",
        )
    } else {
        ("", "null::uuid", "null::uuid", "cardinality(f.sensitivity) > 0", "", "")
    };
    // For every other table these render the v1.0.4 predicates unchanged.
    let (issuer_key, also_same_issuer, fhir_kind, fhir_ref) = if family {
        (
            "(not receipt.received and cast($4 as text) is not null and d.flags->>'fhir_issuer' = $4)",
            " or receipt.incoming is not null",
            "(s.kind = 'fhir_import' or receipt.received)",
            "(s.import_ref like $2 or receipt.received)",
        )
    } else {
        (
            "(cast($4 as text) is not null and d.flags->>'fhir_issuer' = $4)",
            "",
            "s.kind = 'fhir_import'",
            "s.import_ref like $2",
        )
    };
    // An accepted review item already keeps the received version and links it to the
    // fact it created. Use that snapshot even if approval rewrote the projected FHIR.
    // Imports without a review snapshot retain the stored-FHIR comparison.
    let sql = format!(
        "select f.id, coalesce(coalesce({received_revision}nullif(received.data->'fhir', 'null'::jsonb), f.fhir) = $5
                  {same_medicine}, false) as same_json,
         coalesce(s.document_id = $3 or {issuer_key}{also_same_issuer}, false)
            as same_issuer,
         s.document_id, {sensitive} as sensitive, {category} as category, {revision_id} as ancestor_revision,
         {ancestor_id} as ancestor_id
         from {table} f join src s on s.id = f.src_id left join document d on d.id = s.document_id
         {family_joins}
         left join lateral (
            select coalesce(r.payload->'observation', r.payload->'record', r.payload->'member') as data
            from review_item r
            where s.actor_kind = 'user' and r.document_id = s.document_id
              and r.kind in ('candidate_row', 'fhir_unmapped') and r.status = 'accepted'
              and r.payload->'src'->>'import_ref' = s.import_ref and f.id = any(r.result_ids)
            limit 1
         ) received on true
         where f.profile_id = $1 and {fhir_kind} and f.status in ('current', 'provisional')
            and {fhir_ref} {available}
         order by f.recorded_at desc, f.id{row_lock}"
    );
    let mut query = sqlx::query_as(AssertSqlSafe(sql.as_str()))
        .bind(profile_id)
        .bind(reference_pattern(identity.tail))
        .bind(document_id)
        .bind(issuer)
        .bind(identity.resource);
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
    let issuer: Option<Option<String>> = sqlx::query_scalar(
        "select flags->>'fhir_issuer' from document
         where id = $1 and ($2 or flags->'reviewed_ingest' = 'true'::jsonb)",
    )
    .bind(document_id)
    .bind(is_move)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(issuer) = issuer else {
        return Ok(Version::New);
    };
    let permission = lock_own_permission(conn, &Principal::session(user_id, household_id), profile_id).await?;
    let candidates = resource_versions(conn, profile_id, document_id, issuer.as_deref(), identity, true).await?;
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
            }
            // A shared relative's link is compared with a resource another file may have sent.
            && match candidate.receipt_document_id {
                Some(file) if candidate.document_id != Some(file) => {
                    crate::documents::file_opens(conn, &permission, file).await?
                }
                _ => true,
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
