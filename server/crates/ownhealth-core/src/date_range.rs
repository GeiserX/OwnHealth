//! One rule for every record kind with a start and an end: the end is never before the start. A
//! diagnosis that ends before it began, a medicine stopped before it started, or an appointment that
//! ends before it starts is refused with [`Error::DateRange`], which names both fields. An end on the
//! same day as the start is fine, and either date may stay unknown.
//!
//! Every writer (REST, MCP, review, imports) reaches it through the record models' `validate`. The UI
//! keeps the same table in `ui/src/lib/logic/date_range.ts`; a UI test reads this file to keep the
//! two in step.

use crate::error::{Error, Result};

/// `(record kind, start field, end field)` for every kind with a range.
pub const RANGES: [(&str, &str, &str); 5] = [
    ("condition", "onset", "abatement"),
    ("medication", "started", "stopped"),
    ("visit", "period_start", "period_end"),
    ("appointment", "starts_at", "ends_at"),
    ("supplement_plan", "starts_on", "ends_on"),
];

/// The start and end fields of a record kind, or None when it has no range.
pub fn fields(kind: &str) -> Option<(&'static str, &'static str)> {
    RANGES.iter().find(|(k, _, _)| *k == kind).map(|(_, s, e)| (*s, *e))
}

/// Refuse an end before the start. Dates compare as days, times as instants.
pub fn check<T: PartialOrd>(kind: &str, start: Option<T>, end: Option<T>) -> Result<()> {
    let Some((start_field, end_field)) = fields(kind) else {
        return Ok(());
    };
    match (start, end) {
        (Some(s), Some(e)) if e < s => Err(Error::DateRange {
            start: start_field,
            end: end_field,
        }),
        _ => Ok(()),
    }
}

/// Whether `start .. end` is a range [`check`] refuses, for a reader that drops the end instead of
/// refusing the record (an import holds it for review).
pub fn reversed<T: PartialOrd>(start: Option<T>, end: Option<T>) -> bool {
    matches!((start, end), (Some(s), Some(e)) if e < s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, NaiveDate};

    fn day(s: &str) -> Option<NaiveDate> {
        Some(NaiveDate::parse_from_str(s, "%Y-%m-%d").expect("a date"))
    }

    #[test]
    fn an_end_before_the_start_names_both_fields() {
        let err = check("condition", day("2020-02-01"), day("2019-01-01")).expect_err("refused");
        assert!(matches!(
            err,
            Error::DateRange {
                start: "onset",
                end: "abatement"
            }
        ));
        assert_eq!(
            err.to_string(),
            "abatement: the end date is before the start date (onset)"
        );
    }

    #[test]
    fn the_same_day_or_an_unknown_date_is_fine() {
        assert!(check("medication", day("2020-02-01"), day("2020-02-01")).is_ok());
        assert!(check("medication", None, day("2020-02-01")).is_ok());
        assert!(check("medication", day("2020-02-01"), None).is_ok());
        assert!(check::<NaiveDate>("allergy", None, None).is_ok());
    }

    #[test]
    fn times_compare_as_instants() {
        let at = |s: &str| Some(DateTime::parse_from_rfc3339(s).expect("a time"));
        // 10:00 in Madrid is 09:00 UTC: an end at 09:30 UTC is after it
        assert!(
            check(
                "appointment",
                at("2026-05-12T10:00:00+01:00"),
                at("2026-05-12T09:30:00+00:00")
            )
            .is_ok()
        );
        assert!(
            check(
                "appointment",
                at("2026-05-12T10:00:00+01:00"),
                at("2026-05-12T08:30:00+00:00")
            )
            .is_err()
        );
    }

    #[test]
    fn every_kind_with_a_range_is_listed_once() {
        let mut kinds: Vec<_> = RANGES.iter().map(|(k, _, _)| *k).collect();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds.len(), RANGES.len());
    }
}
