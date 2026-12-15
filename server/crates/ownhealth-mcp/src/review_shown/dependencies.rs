//! Observation dependencies of a review batch. Version IDs are immutable and can be superseded.
//! A diff row needs both versions. A match check needs the observation it names, independently
//! of whether the reviewer can read the proposed value.
use std::collections::{HashMap, HashSet};

use ownhealth_core::Result;
use ownhealth_core::access::Permission;
use ownhealth_core::review::ReviewItem;
use ownhealth_core::visibility::{Audience, Fact};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Coverage {
    Hidden,
    Partial,
    Complete,
}

/// How much of a projected item the caller's own grant, without emergency access, shows. The
/// projection itself records no emergency read: the caller records one only where the own grant
/// shows less of what it returns ([`Permission::read_scopes`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OwnShows {
    Same,
    Less,
    Nothing,
}

fn id(v: &Value) -> Option<Uuid> {
    v.as_str()?.parse().ok()
}

fn versions(row: &Value) -> Option<[Uuid; 2]> {
    Some([id(row.get("old")?)?, id(row.get("new")?)?])
}

fn match_reason(check: &Value) -> Option<&str> {
    [check.get("name"), check.get("reason")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|name| matches!(*name, "duplicate" | "conflict"))
}

fn matched(check: &Value) -> Option<Uuid> {
    // Pre-existing proposals have only the exact messages emitted by normalize::duplicates.
    let detail = check.get("detail")?.as_str()?;
    let legacy: Uuid = match match_reason(check)? {
        "duplicate" => detail.strip_prefix("the same value is already accepted as observation ")?,
        "conflict" => detail
            .strip_prefix("another value for this analyte and day is accepted (")
            .or_else(|| {
                detail.strip_prefix(
                    "another value for this analyte and day is accepted in a unit this one cannot be compared with (",
                )
            })?
            .strip_suffix(')')?,
        _ => return None,
    }
    .parse()
    .ok()?;
    if let Some(reference) = check.get("observation_id") {
        return (id(reference) == Some(legacy)).then_some(legacy);
    }
    Some(legacy)
}

fn observation_proposal(item: &ReviewItem) -> bool {
    item.kind == "agent_proposal" && (item.payload["kind"] == "observations" || item.payload.get("rows").is_some())
}

/// Facts collected once per scan batch (or once for a detail read), on the item's own profile.
pub struct Dependencies(HashMap<(Uuid, Uuid), Fact>);

impl Dependencies {
    pub async fn load(conn: &mut PgConnection, items: &[ReviewItem]) -> Result<Self> {
        let mut required = HashSet::new();
        for item in items {
            let Some(profile) = item.profile_id else { continue };
            let rows = item.payload.get("rows").and_then(Value::as_array).into_iter().flatten();
            if item.kind == "rederive_diff" {
                required.extend(rows.filter_map(versions).flatten().map(|v| (profile, v)));
            } else if observation_proposal(item) {
                let checks = rows.filter_map(|row| row.get("checks")?.as_array()).flatten();
                required.extend(checks.filter_map(matched).map(|v| (profile, v)));
            }
        }
        if required.is_empty() {
            return Ok(Self(HashMap::new()));
        }
        let (profiles, ids): (Vec<_>, Vec<_>) = required.into_iter().unzip();
        let facts: Vec<(Uuid, Uuid, String, bool)> = sqlx::query_as(
            "select o.profile_id, o.id, o.category, cardinality(o.sensitivity) > 0 from observation o \
             join unnest($1::uuid[], $2::uuid[]) as deps(profile_id, id) using (profile_id, id)",
        )
        .bind(profiles)
        .bind(ids)
        .fetch_all(conn)
        .await?;
        Ok(Self(
            facts
                .into_iter()
                .map(|(profile, id, category, sensitive)| ((profile, id), Fact::observation(&category, sensitive)))
                .collect(),
        ))
    }

    /// [`Dependencies::project`] for `perm`, and what the own grant shows of that view.
    pub fn project_own(&self, item: &mut ReviewItem, perm: &Permission) -> (Coverage, OwnShows) {
        let depends = observation_proposal(item) || item.kind == "rederive_diff";
        let own = (depends && perm.emergency.is_some()).then(|| item.clone());
        let coverage = self.project(item, perm);
        let shows = match own {
            None => OwnShows::Same,
            Some(mut own) => match self.project(&mut own, &perm.own_only()) {
                Coverage::Hidden => OwnShows::Nothing,
                _ if own.payload == item.payload && own.reasons == item.reasons => OwnShows::Same,
                _ => OwnShows::Less,
            },
        };
        (coverage, shows)
    }

    /// The stored rows of a change list `perm` sees only part of, as (kept, moved): `moved` holds the
    /// rows whose versions resolve and that `perm` does not see. A row that resolves for nobody stays
    /// kept, so no copy is made that nobody sees. None for any other item, or with nothing to move.
    pub fn split(&self, item: &ReviewItem, perm: &Permission) -> Option<(Vec<Value>, Vec<Value>)> {
        let mut shown = item.clone();
        if item.kind != "rederive_diff" || self.project(&mut shown, perm) != Coverage::Partial {
            return None;
        }
        let profile = perm.profile.id;
        let audience = Audience::peek(perm);
        let fact = |id| self.0.get(&(profile, id)).copied();
        let rows = item.payload.get("rows")?.as_array()?.iter().cloned();
        let (moved, kept): (Vec<Value>, Vec<Value>) = rows.partition(|row| {
            versions(row)
                .and_then(|[old, new]| Some([fact(old)?, fact(new)?]))
                .is_some_and(|facts| !audience.sees_all(facts))
        });
        (!moved.is_empty()).then_some((kept, moved))
    }

    /// Filter a disposable copy only. Approval still uses the original stored item. It records no
    /// emergency read; see [`OwnShows`].
    pub fn project(&self, item: &mut ReviewItem, perm: &Permission) -> Coverage {
        let proposal = observation_proposal(item);
        if !proposal && item.kind != "rederive_diff" {
            return Coverage::Complete;
        }
        let profile = perm.profile.id;
        let Some(rows) = item.payload.get_mut("rows").and_then(Value::as_array_mut) else {
            return Coverage::Hidden;
        };
        if item.profile_id != Some(profile) || rows.is_empty() {
            return Coverage::Hidden;
        }
        let audience = Audience::peek(perm);
        let fact = |id| self.0.get(&(profile, id)).copied();
        if !proposal {
            let before = rows.len();
            *rows = audience
                .shown(std::mem::take(rows), |row| {
                    let [old, new] = versions(row)?;
                    Some([fact(old)?, fact(new)?])
                })
                .into_vec();
            return match rows.len() {
                0 => Coverage::Hidden,
                n if n == before => Coverage::Complete,
                _ => Coverage::Partial,
            };
        }

        let mut reasons = HashSet::new();
        for row in rows {
            // Some early observation proposals predate stored checks.
            let Some(value) = row.get_mut("checks") else { continue };
            let Some(checks) = value.as_array_mut() else {
                return Coverage::Hidden;
            };
            checks.retain_mut(|check| {
                let Some(reason) = match_reason(check) else { return true };
                if !matched(check).and_then(fact).is_some_and(|f| audience.sees(f)) {
                    return false;
                }
                reasons.insert(reason.to_owned());
                // The structured reference is internal. Keep the existing review wire shape.
                if let Some(fields) = check.as_object_mut() {
                    fields.shift_remove("observation_id");
                }
                true
            });
        }
        item.reasons
            .retain(|r| !matches!(r.as_str(), "duplicate" | "conflict") || reasons.contains(r));
        Coverage::Complete
    }
}

/// Project before offset, limit and all open counts. A malformed profile-less diff or proposal
/// cannot fall through to the household notification policy. Returns, for the kept items whose
/// view the own grant shows less of, what it shows ([`Dependencies::project_own`]).
pub async fn project_batch(
    conn: &mut PgConnection,
    items: &mut Vec<ReviewItem>,
    permissions: &HashMap<Uuid, &Permission>,
) -> Result<HashMap<Uuid, OwnShows>> {
    let dependencies = Dependencies::load(conn, items).await?;
    let mut less = HashMap::new();
    items.retain_mut(|item| match item.profile_id {
        Some(profile) => permissions.get(&profile).is_some_and(|perm| {
            let (coverage, own) = dependencies.project_own(item, perm);
            let kept = coverage != Coverage::Hidden;
            if kept && own != OwnShows::Same {
                less.insert(item.id, own);
            }
            kept
        }),
        None => item.kind != "rederive_diff" && !observation_proposal(item),
    });
    Ok(less)
}
