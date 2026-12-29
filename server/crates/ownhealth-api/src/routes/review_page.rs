//! What the page of a review decision says of itself, beside what the decision is.
//!
//! `as` is the account the page shows. A person can sign in as somebody else in another tab: the cookie is then that
//! account's, and a page that is still open would store its decisions in the other name.
//!
//! `alone` says that the page takes the row as the only one of its report for that test and time. Two such rows cannot
//! both be right without a look, so the page takes no such row into a shared decision (`sameResult` in
//! `ui/src/lib/logic/decision_groups.ts`). The rule here is the same one, and `fixtures/same-result.json` holds both to
//! it.

use std::sync::LazyLock;

use axum::http::StatusCode;
use chrono::DateTime;
use ownhealth_core::access::Principal;
use regex::Regex;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::error::ApiError;

/// The account the page shows, by its id.
pub(super) const AS: &str = "as";

/// Refuses a decision from a page that shows another account than the one that sends it. Without the field nothing is
/// compared. Any other value than the id of the caller is refused, null included: a page that lost its account must not
/// pass as a caller that does not know the field. Call it after the checks of the caller's rights, so that an item they
/// may not see answers as a missing one, and before anything is stored.
pub(super) fn refuse_another_account(principal: &Principal, body: &Map<String, Value>) -> Result<(), ApiError> {
    refuse_page_of(principal, body.get(AS))
}

/// [`refuse_another_account`] for a body that is read into a type. `shown` is the value of the field, `None` only when
/// the body has no such field.
pub(super) fn refuse_page_of(principal: &Principal, shown: Option<&Value>) -> Result<(), ApiError> {
    let Some(shown) = shown else {
        return Ok(());
    };
    let shown = shown.as_str().and_then(|id| Uuid::parse_str(id).ok());
    if shown.is_some() && shown == principal.user_id {
        return Ok(());
    }
    Err(refused(
        "another_account",
        "This page shows another account than the one that is signed in now, so nothing was stored. Load it again.",
    ))
}

/// Whether the caller takes the row only while no other one of its report is for the same test and time. Null and
/// `false` say no, like a field that is left out. Any other value asks for the check.
pub(super) fn takes_it_alone(body: &Map<String, Value>) -> bool {
    !matches!(body.get("alone"), None | Some(Value::Null | Value::Bool(false)))
}

/// The refusal of a row that is not alone any more. It does not say which row is beside it.
pub(super) fn not_alone() -> ApiError {
    refused(
        "row_not_alone",
        "Another open row of this report is for the same test and time, so nothing was stored. Decide on each of them.",
    )
}

fn refused(code: &str, message: &str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code, message)
}

/// Whether two cards, each as this reader is shown it, are for the same test at the same time in one report. The time is
/// the same instant however it is written, or the same day where one of them has only a day.
pub(super) fn same_result(a: &Value, b: &Value) -> bool {
    a["document_id"] == b["document_id"] && test_of(a) == test_of(b) && same_time(a, b)
}

/// A field of the held result, without the space around it.
fn field<'c>(card: &'c Value, name: &str) -> &'c str {
    card["payload"]["observation"][name].as_str().unwrap_or_default().trim()
}

fn test_of(card: &Value) -> String {
    match field(card, "alias_group") {
        "" => field(card, "printed_name").to_lowercase(),
        group => group.to_string(),
    }
}

/// The day that a card shows: the first ten characters of its time, when they are a date.
fn day(card: &Value) -> Option<&str> {
    let at = card["payload"]["observation"]["effective_at"].as_str()?;
    let day = at.get(..10)?;
    let date = |(i, b): (usize, u8)| {
        if i == 4 || i == 7 {
            b == b'-'
        } else {
            b.is_ascii_digit()
        }
    };
    day.bytes().enumerate().all(date).then_some(day)
}

fn same_time(a: &Value, b: &Value) -> bool {
    if only_day(a) || only_day(b) {
        return day(a) == day(b);
    }
    at(a) == at(b) || instant(a).is_some_and(|a| instant(b) == Some(a))
}

fn at(card: &Value) -> &str {
    field(card, "effective_at")
}

fn only_day(card: &Value) -> bool {
    card["payload"]["effective_precision"] == "date" || (at(card).len() == 10 && day(card).is_some())
}

/// A time as the server writes it: RFC 3339 with `Z` or an offset with a colon, and no second 60. The page has the same
/// pattern (`TIME`). Each side's own parser takes more than that, and not the same.
static TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](\.[0-9]+)?(Z|[+-]([01][0-9]|2[0-3]):[0-5][0-9])$",
    )
    .expect("a valid pattern")
});

/// In milliseconds, as the page compares it. None for a text that is no such time, or for a day that no month has.
fn instant(card: &Value) -> Option<i64> {
    let at = at(card);
    if !TIME.is_match(at) {
        return None;
    }
    Some(DateTime::parse_from_rfc3339(at).ok()?.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table that `ui/tests/decision_groups.test.ts` reads too: the page and the server find the same rows alike.
    #[test]
    fn two_rows_are_the_same_result_as_on_the_page() {
        let table = include_str!("../../../../../fixtures/same-result.json");
        let cases: Vec<Value> = serde_json::from_str(table).expect("the table");
        assert!(cases.len() > 10, "{}", cases.len());
        for case in cases {
            let same = case["same"].as_bool().expect("same");
            for (a, b) in [("a", "b"), ("b", "a")] {
                assert_eq!(same_result(&case[a], &case[b]), same, "{}", case["name"]);
            }
        }
    }
}
