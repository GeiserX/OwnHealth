//! The review items of an archive, each as the review card shows it to the caller (issue 559).
//!
//! An item is stored for every reader at once: its checks can quote a result the caller may not read, and some
//! of its fields are only for the code that decides who sees it. So each item goes through the rules of the card
//! before anything else reads it. [`Items`] holds the outcome, and [`without_internal_fields`] takes out, last,
//! the fields nobody is shown: until then they still say what the item is about.

use std::collections::{HashMap, HashSet};

use ownhealth_core::Result;
use ownhealth_core::access::get_profile;
use ownhealth_core::documents::{import_transfer, without_digest_names};
use ownhealth_core::family::intake;
use ownhealth_core::review::{
    DATE_READ_IN, HIDDEN_CHECKS, MCP_CHANGE_KIND, MOVED_FROM, RECORD_SOURCE_ACCESS, STORED_MATCHES, get_item,
};
use ownhealth_genome::clinvar::{ALERT_KIND, alert_shown};
use ownhealth_genome::ingest::{JOB as GENOME_JOB, error_for_a_minor, error_without_digest};
use ownhealth_normalize::{RefBasis, ResultReader};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use sqlx::types::Json;
use uuid::Uuid;

use super::ExportReach;

/// Who the archive is for. An archive holds the ordinary data of every scope, so only a sensitive result can be
/// one the caller may not read. Its reach never includes emergency access ([`ExportReach::of`]).
pub(super) struct Caller<'a> {
    pub profile: Uuid,
    pub sex_at_birth: Option<&'a str>,
    pub reach: ExportReach,
}

impl ResultReader for Caller<'_> {
    fn profile_id(&self) -> Uuid {
        self.profile
    }

    fn sex_at_birth(&self) -> Option<&str> {
        self.sex_at_birth
    }

    fn reads(&self, _scope: &str) -> bool {
        true
    }

    fn reads_sensitive(&self, scope: &str) -> bool {
        self.reach.reads_sensitive(scope)
    }
}

/// The review items the caller gets in another form than the stored one, by id. None for one that has nothing
/// to show them.
#[derive(Debug, Default)]
pub(super) struct Items(HashMap<Uuid, Option<Value>>);

impl Items {
    pub(super) async fn load(conn: &mut PgConnection, caller: &Caller<'_>) -> Result<Items> {
        let mut changed = HashMap::new();
        let mut after = Uuid::nil();
        loop {
            let page: Vec<(Uuid, Value)> = sqlx::query_as(
                "select r.id, to_jsonb(r.*) from review_item r where r.profile_id = $1 and r.id > $2 \
                 order by r.id limit 200",
            )
            .bind(caller.profile)
            .bind(after)
            .fetch_all(&mut *conn)
            .await?;
            let Some((last, _)) = page.last() else {
                return Ok(Items(changed));
            };
            after = *last;
            for (id, item) in page {
                let shown = shown(&mut *conn, caller, item.clone()).await?;
                if shown.as_ref() != Some(&item) {
                    changed.insert(id, shown);
                }
            }
        }
    }

    /// The stored `row` of an item as the caller gets it.
    pub(super) fn shown(&self, row: Value) -> Option<Value> {
        let id = row["id"].as_str().and_then(|id| id.parse::<Uuid>().ok());
        match id.and_then(|id| self.0.get(&id)) {
            Some(shown) => shown.clone(),
            None => Some(row),
        }
    }
}

async fn shown(conn: &mut PgConnection, caller: &Caller<'_>, mut item: Value) -> Result<Option<Value>> {
    let kind = item["kind"].as_str().unwrap_or_default().to_string();
    let Some(fields) = item.as_object_mut() else {
        return Ok(Some(item));
    };
    if kind == MCP_CHANGE_KIND {
        if let Some(payload) = fields.get_mut("payload").and_then(Value::as_object_mut) {
            ownhealth_normalize::settle_change_checks(conn, Some(caller), payload).await?;
        }
        let status = fields.get("status").and_then(Value::as_str).unwrap_or_default();
        if import_transfer::is_accepted_upload(status, fields.get("ref_table").and_then(Value::as_str))
            && let Some(payload) = fields.get_mut("payload")
        {
            import_transfer::without_size(payload);
        }
        return Ok(Some(item));
    }
    if kind == ALERT_KIND {
        return show_alert(conn, caller, item).await;
    }
    // the error of a failed genome import quotes no digest (#599), and that of a minor names no single fact (#561),
    // as on the review card
    if kind == "job_failed"
        && let Some(payload) = fields.get_mut("payload")
        && payload["kind"] == GENOME_JOB
        && let Some(error) = payload["error"].as_str().map(error_without_digest)
    {
        payload["error"] = json!(if caller.reach.minor {
            error_for_a_minor(&error)
        } else {
            error
        });
    }
    ownhealth_normalize::show_held_judgement(&mut *conn, Some(caller), fields).await?;
    let shows = match fields.get_mut("payload").and_then(Value::as_object_mut) {
        Some(payload) if kind == "rederive_diff" => show_rederived(conn, caller, payload).await?,
        Some(payload) if kind == intake::CONFLICT => relative_shows(conn, caller, payload.get("ancestor_id")).await?,
        // it is only there because the shared relative it suggests is
        Some(payload) if kind == intake::ADOPT => {
            relative_shows(conn, caller, payload.get("suggested_ancestor_id")).await?
        }
        // it asks to replace a result, and shows to who may read that one, as the review list does
        Some(payload) if kind == "amended_report" => {
            result_shows(conn, caller, payload.get("old_observation_id")).await?
        }
        Some(payload) if kind == "candidate_row" => {
            result_shows(&mut *conn, caller, payload.get("supersedes")).await?
                && result_shows(conn, caller, payload.get(MOVED_FROM)).await?
        }
        _ => true,
    };
    if let Some(payload) = fields.get_mut("payload") {
        without_digest_names(payload);
    }
    Ok(shows.then_some(item))
}

/// Whether the caller reads the result an item would replace, when it names one.
async fn result_shows(conn: &mut PgConnection, caller: &Caller<'_>, old: Option<&Value>) -> Result<bool> {
    let Some(old) = old.and_then(Value::as_str).and_then(|id| id.parse::<Uuid>().ok()) else {
        return Ok(true);
    };
    ownhealth_normalize::observations_readable(conn, caller, &[old]).await
}

/// A ClinVar alert as the review card shows it, or None when it is the one of the other reader or does not show now.
async fn show_alert(conn: &mut PgConnection, caller: &Caller<'_>, mut item: Value) -> Result<Option<Value>> {
    let id = item["id"].as_str().and_then(|id| id.parse::<Uuid>().ok());
    let stored = match id {
        Some(id) => get_item(&mut *conn, id).await?,
        None => None,
    };
    let (Some(stored), Some(profile)) = (stored, get_profile(&mut *conn, caller.profile).await?) else {
        return Ok(Some(item));
    };
    let Some(payload) = alert_shown(&mut *conn, &stored, &profile).await? else {
        return Ok(None);
    };
    item["payload"] = payload;
    Ok(Some(item))
}

/// The entries of a re-derivation that name only results this caller reads as the re-derivation did
/// ([`ownhealth_normalize::rederive_row_withheld`]). False when it had entries and none is left.
async fn show_rederived(
    conn: &mut PgConnection,
    caller: &Caller<'_>,
    payload: &mut Map<String, Value>,
) -> Result<bool> {
    if caller.reads_sensitive("read:labs") {
        return Ok(true);
    }
    let named = |entry: &Value| -> Vec<Uuid> {
        let ids = ["new", "old"].into_iter().filter_map(|key| entry[key].as_str());
        ids.filter_map(|id| id.parse().ok()).collect()
    };
    let entries = || ["rows", "held"].into_iter();
    let ids: Vec<Uuid> = entries()
        .filter_map(|key| payload.get(key).and_then(Value::as_array))
        .flatten()
        .flat_map(named)
        .collect();
    let mut withheld: HashSet<Uuid> = ownhealth_normalize::unreadable_observations(&mut *conn, caller, &ids).await?;
    type Judged = (Uuid, Option<String>, Option<Json<Option<RefBasis>>>);
    let judged: Vec<Judged> = sqlx::query_as(
        "select id, printed_ref_range, ref_basis from observation where profile_id = $1 and id = any($2)",
    )
    .bind(caller.profile)
    .bind(&ids)
    .fetch_all(conn)
    .await?;
    withheld.extend(judged.into_iter().filter_map(|(id, range, basis)| {
        let basis = basis.and_then(|Json(basis)| basis);
        ownhealth_normalize::rederive_row_withheld(caller, false, range.as_deref(), basis.as_ref()).then_some(id)
    }));
    let (mut had, mut left) = (false, false);
    for key in entries() {
        let Some(list) = payload.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        had |= !list.is_empty();
        list.retain_mut(|entry| {
            let ids = named(entry);
            if ids.is_empty() {
                // nothing says whose values it holds
                if let Some(entry) = entry.as_object_mut() {
                    entry.shift_remove("changed");
                }
                return key == "rows";
            }
            !ids.iter().any(|id| withheld.contains(id))
        });
        left |= !list.is_empty();
        // a re-derivation that held nothing has no such list
        if key == "held" && list.is_empty() {
            payload.shift_remove(key);
        }
    }
    Ok(left || !had)
}

/// Whether the shared relative an item is about shows to this caller: a sensitive one, or one that is gone, only
/// to a reader of sensitive records.
async fn relative_shows(conn: &mut PgConnection, caller: &Caller<'_>, ancestor: Option<&Value>) -> Result<bool> {
    if caller.reach.sensitive_records {
        return Ok(true);
    }
    let Some(ancestor) = ancestor.and_then(Value::as_str).and_then(|id| id.parse::<Uuid>().ok()) else {
        return Ok(false);
    };
    let sensitive: Option<bool> =
        sqlx::query_scalar("select sensitive from family_ancestor_sensitive where ancestor_id = $1")
            .bind(ancestor)
            .fetch_optional(conn)
            .await?;
    Ok(sensitive == Some(false))
}

/// The lists of checks an item keeps for the card's rules, which have been read by now ([`Items`]), and how the date
/// of a held row was read, which only the question about the date order uses.
const KEPT_CHECKS: [&str; 5] = [
    HIDDEN_CHECKS,
    STORED_MATCHES,
    "routing_checks",
    "unassessed_checks",
    DATE_READ_IN,
];

/// Take out of an item what the review card shows nobody: the relatives and fields only the family preview
/// lists, which sources an agent could read, the lists its checks were chosen from, and how its date was read.
pub(super) fn without_internal_fields(item: &mut Value) {
    let kind = item["kind"].as_str().unwrap_or_default().to_string();
    if intake::is_family_kind(&kind) {
        intake::public_payload(&kind, &mut item["payload"]);
        item["result_ids"] = Value::Null;
    }
    let Some(payload) = item["payload"].as_object_mut() else {
        return;
    };
    if kind == MCP_CHANGE_KIND {
        payload.shift_remove(RECORD_SOURCE_ACCESS);
    }
    payload.shift_remove(MOVED_FROM);
    for key in KEPT_CHECKS {
        payload.shift_remove(key);
    }
    let rows = payload.get_mut("rows").and_then(Value::as_array_mut);
    for row in rows.into_iter().flatten().filter_map(Value::as_object_mut) {
        for key in KEPT_CHECKS {
            row.shift_remove(key);
        }
    }
}
