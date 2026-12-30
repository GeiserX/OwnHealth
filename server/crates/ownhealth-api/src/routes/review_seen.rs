//! The `seen` of a review card: one token over what the card shows its reader. An accept that sends it back stores only
//! what that reader saw. A waiting row is written again under the same id: an answer about the date order can add a
//! warning or move the time of day, an agent can send its proposal again, and the earlier result of a changed value can
//! be corrected.
//!
//! The token is made from the item as this reader is shown it, after everything hidden is out. So a change they may not
//! see neither changes it nor refuses their accept. It holds stored values only: no language, no unit preference, no
//! clock.
//!
//! It is a plain hash of a few values that can be guessed, so it is health data like the card itself. It travels in the
//! JSON body of the item and of its accept, and never in a URL, a log line, the audit, an error or an export.

use axum::http::StatusCode;
use ownhealth_core::issuer::group_without_issuer;
use ownhealth_ingest_pdf::date_order::REVIEW_ITEM_CHANGED;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::error::ApiError;

/// The field of the item and of its accept.
pub(super) const FIELD: &str = "seen";

const PROPOSAL: &str = "agent_proposal";

/// What the card of a row shows of its payload. The `old_` fields are the earlier result of a changed value.
///
/// The source of that result is left out on purpose. A correction can change only what this reader may not see, a hidden
/// range for example. Their card is still true then, and a refusal would tell them of the correction.
const ROW_FIELDS: [&str; 10] = [
    "observation",
    "checks",
    "why_not",
    "effective_precision",
    "provisional",
    "old_value",
    "old_corrected",
    "old_effective_date",
    "old_printed_unit",
    "old_fields",
];

/// What a proposal's payload holds beside what it proposes: who sent it, and what that agent read.
const NOT_PROPOSED: [&str; 3] = ["token_label", "based_on", "payload_hash"];

/// Fields of a held result that no card shows. A label in `sensitivity` may be one that the reader must not learn of,
/// and the accept keeps the labels by its own rule. The other two are how the server works out what it does show.
const NOT_SHOWN: [&str; 3] = ["sensitivity", "ref_basis", "fhir"];

/// Give `card`, an item as its reader is shown it, its token. Only an open item of the three kinds that hold results
/// has one: the others are not accepted as they are, or send what their page showed in fields of their own.
pub(super) fn add(card: &mut Map<String, Value>) {
    if let Some(token) = token(card) {
        card.insert(FIELD.into(), json!(token));
    }
}

fn token(card: &Map<String, Value>) -> Option<String> {
    let kind = card.get("kind").and_then(Value::as_str)?;
    if card.get("status").and_then(Value::as_str) != Some("open")
        || !["candidate_row", "amended_report", PROPOSAL].contains(&kind)
    {
        return None;
    }
    let shown = |key: &str| {
        if kind == PROPOSAL {
            !NOT_PROPOSED.contains(&key)
        } else {
            ROW_FIELDS.contains(&key)
        }
    };
    let payload = card.get("payload").and_then(Value::as_object);
    let payload = payload.into_iter().flatten().filter(|(key, _)| shown(key));
    let mut payload: Map<String, Value> = payload.map(|(key, value)| (key.clone(), value.clone())).collect();
    settle_result(payload.get_mut("observation"));
    for row in payload
        .get_mut("rows")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        settle_result(row.get_mut("observation"));
    }
    let mut about = json!([kind, card.get("reasons"), payload]);
    // the maps keep the order their keys came in, which says nothing
    about.sort_all_objects();
    let digest = Sha256::digest(about.to_string());
    let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!("v1:{digest}"))
}

/// A held result without the fields no card shows, and its group without the lab. The card shows the lab only while no
/// result of the group comes from a document that the reader may not open, so with it the token would tell of one.
fn settle_result(observation: Option<&mut Value>) {
    let Some(observation) = observation.and_then(Value::as_object_mut) else {
        return;
    };
    for key in NOT_SHOWN {
        observation.shift_remove(key);
    }
    if let Some(Value::String(group)) = observation.get_mut("alias_group") {
        *group = group_without_issuer(group);
    }
}

/// The refusal of an accept whose card shows something else now. It says nothing about what changed.
pub(super) fn refused() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        REVIEW_ITEM_CHANGED,
        "This item is not the one you saw any more, so nothing was stored. Read it again before you accept it.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(kind: &str, payload: Value) -> Map<String, Value> {
        let card = json!({"kind": kind, "status": "open", "reasons": ["range_parse"], "payload": payload,
            "decided_at": null, "created_at": "2026-05-05T08:00:00Z"});
        card.as_object().cloned().unwrap_or_default()
    }

    fn row() -> Value {
        json!({"observation": {"printed_value": "99", "effective_at": "2026-05-05T08:00:00+02:00",
                "alias_group": "glucose@labnorte", "sensitivity": [], "ref_basis": {"source": "typed"}},
            "checks": [{"name": "range", "ok": false}], "why_not": ["a check failed"], "effective_precision": "exact",
            "provisional": false, "src": {"label": "LabNorte"}, "old_value": {"printed_value": "92"},
            "old_corrected": false, "old_effective_date": "2026-05-05", "old_printed_unit": "mg/dL",
            "old_fields": {"printed_ref_range": "70 - 110"}})
    }

    /// Each field the card shows changes the token, and nothing else does.
    #[test]
    fn the_token_covers_what_the_card_shows() {
        let before = token(&card("amended_report", row())).expect("a token");
        assert_eq!(before.len(), "v1:".len() + 64, "{before}");
        let with = |at: &str, value: Value| {
            let mut row = row();
            *row.pointer_mut(at).expect("the field") = value;
            token(&card("amended_report", row)).expect("a token")
        };
        for (at, value) in [
            ("/observation/printed_value", json!("98")),
            ("/observation/effective_at", json!("2026-05-05T09:00:00+02:00")),
            ("/observation/alias_group", json!("glucose_urine@labnorte")),
            ("/checks/0/ok", json!(true)),
            ("/why_not", json!([])),
            ("/effective_precision", json!("date")),
            ("/provisional", json!(true)),
            ("/old_value/printed_value", json!("91")),
            ("/old_corrected", json!(true)),
            ("/old_effective_date", json!("2026-05-06")),
            ("/old_printed_unit", json!("mmol/L")),
            ("/old_fields/printed_ref_range", json!(null)),
        ] {
            assert_ne!(with(at, value), before, "{at}");
        }
        for (at, value) in [
            ("/observation/alias_group", json!("glucose@labsur")),
            ("/observation/sensitivity", json!(["reproductive"])),
            ("/observation/ref_basis", json!(null)),
            ("/src/label", json!("LabSur")),
        ] {
            assert_eq!(with(at, value), before, "{at}");
        }
        let mut warned = card("amended_report", row());
        warned.insert("reasons".into(), json!(["identity_mismatch", "range_parse"]));
        assert_ne!(token(&warned), Some(before.clone()));
        let mut moved = card("amended_report", row());
        moved.insert("kind".into(), json!("candidate_row"));
        assert_ne!(token(&moved), Some(before.clone()));
        let mut later = card("amended_report", row());
        later.insert("created_at".into(), json!("2026-05-05T08:00:00+00:00"));
        assert_eq!(token(&later), Some(before));
    }

    #[test]
    fn the_order_of_the_keys_changes_no_token() {
        let one = json!({"observation": {"printed_value": "99", "printed_unit": "mg/dL"}, "checks": []});
        let two = json!({"checks": [], "observation": {"printed_unit": "mg/dL", "printed_value": "99"}});
        assert_eq!(token(&card("candidate_row", one)), token(&card("candidate_row", two)));
    }

    /// A proposal's token covers what it proposes and the checks of each row, not what its agent read.
    #[test]
    fn a_proposal_is_covered_whole() {
        let proposal = json!({"kind": "observations", "payload": {"rows": [{"name": "Hierro"}]}, "based_on": ["src_a"],
            "token_label": "agent", "payload_hash": "h",
            "rows": [{"observation": {"printed_value": "2.1", "alias_group": "iron@a"}, "checks": []}]});
        let before = token(&card(PROPOSAL, proposal.clone()));
        let with = |at: &str, value: Value| {
            let mut proposal = proposal.clone();
            *proposal.pointer_mut(at).expect("the field") = value;
            token(&card(PROPOSAL, proposal))
        };
        for at in [
            "/payload/rows/0/name",
            "/rows/0/checks",
            "/rows/0/observation/printed_value",
            "/kind",
        ] {
            assert_ne!(with(at, json!("other")), before, "{at}");
        }
        for (at, value) in [
            ("/based_on", json!(["src_a", "src_b"])),
            ("/token_label", json!("renamed")),
            ("/rows/0/observation/alias_group", json!("iron@b")),
        ] {
            assert_eq!(with(at, value), before, "{at}");
        }
    }

    #[test]
    fn only_an_open_item_that_holds_results_has_a_token() {
        for kind in ["mcp_change", "family_link", "document_identity", "imaging_study"] {
            assert_eq!(token(&card(kind, row())), None, "{kind}");
        }
        let mut decided = card("candidate_row", row());
        decided.insert("status".into(), json!("accepted"));
        assert_eq!(token(&decided), None);
        // a payload of another shape still has one, so its page can send it
        assert!(token(&card("candidate_row", Value::Null)).is_some());
    }
}
