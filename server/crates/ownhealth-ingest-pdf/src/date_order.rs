//! #438: the order of a document's printed numeric dates, chosen by a person.
//!
//! `11/03/2026` is 3 November on a US report and 11 March on a Spanish one. The import settles the
//! order from the page, the profile's birth date and its country (`Classification::settle_date_order`).
//! When a printed date reads as two different dates, the import keeps the printed values with the
//! document in `flags.date_order`, so a person can choose the order later. The choice reads the stored
//! values again (no new extraction), dates the document's held rows again and releases the ones that
//! waited only for their dates. Every later import of the document keeps the choice.

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use ownhealth_core::acceptance::{Check, auto_accept, failed_reasons};
use ownhealth_core::dedup::{ObservationMatch, match_observation, match_observations};
use ownhealth_core::observations::{EffectivePrecision, ObservationIn};
use ownhealth_core::provenance::region_label;
use ownhealth_core::review::{
    DATE_CLEAR, DATE_READ_IN, PRECISION_KEY, ReviewItem, STORED_MATCHES, date_read_in, payload_precision, put_precision,
};
use ownhealth_core::{Error, Result};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Row as _};
use uuid::Uuid;

use crate::classify::{Classification, DateOrder, PrintedDates, order_matters};
use crate::import::{
    ALREADY_STORED, MAYBE_SAME, OldObs, date_check, day_results, latest_conflict, match_check, printed_timing,
    same_fact_checks, stored_matches,
};

/// The key under `document.flags`.
pub const FLAG: &str = "date_order";

/// The review payload key of a date-only fact's own calendar date (`core::review`'s `DATE_KEY`).
const DATE_KEY: &str = "effective_date";

/// The answer when a document has no printed dates kept to read again.
pub const NO_PRINTED_DATES: &str = "This document has no printed dates whose order can be chosen.";

/// The values printed under the birth, collection and report labels, read in `order`.
pub fn reading(printed: &PrintedDates, short_year: bool, order: DateOrder) -> Classification {
    let mut c = Classification {
        printed_dates: printed.clone(),
        short_year_date: short_year,
        ..Classification::default()
    };
    c.read_dates_in(order);
    c
}

fn day(d: Option<NaiveDate>) -> Value {
    json!(d.map(|d| d.to_string()))
}

fn day_of(d: Option<NaiveDateTime>) -> Value {
    day(d.map(|d| d.date()))
}

/// The three dates in one order, as `YYYY-MM-DD` (null when the value does not read in it).
fn readings(printed: &PrintedDates, order: DateOrder) -> Value {
    let c = reading(printed, false, order);
    json!({
        "birth": day(c.birth_date),
        "collected": day_of(c.collected_at),
        "reported": day_of(c.reported_at),
    })
}

/// How the date of the rows of a classified page was read, for [`DATE_READ_IN`] (#655). The date is the collection
/// date, or the report date when no collection date reads in an order. It is clear when no order gives another day:
/// the printed value has one reading (`2025-03-11`, a month in words, `25/03/2025`) or two that agree
/// (`03/03/2025`). `25/03/2025` is not clear beside a report date that gives another day month first. None when the
/// order used gives no day.
pub(crate) fn read_in(cls: &Classification) -> Option<&'static str> {
    let day = |order| {
        let c = reading(&cls.printed_dates, false, order);
        c.collected_at.or(c.reported_at).map(|d| d.date())
    };
    let used = day(cls.date_order)?;
    let clear = day(other_order(cls.date_order)).is_none_or(|d| d == used);
    Some(if clear { DATE_CLEAR } else { cls.date_order.as_str() })
}

fn other_order(order: DateOrder) -> DateOrder {
    match order {
        DateOrder::DayFirst => DateOrder::MonthFirst,
        DateOrder::MonthFirst => DateOrder::DayFirst,
    }
}

/// `flags.date_order` for a classified page: the printed values, the order the import read them in,
/// whether the page left the order unclear (`unclear`), the person's choice, and both readings for
/// the page that offers the choice. None when no printed value reads as two different dates and
/// nobody chose an order: then the order cannot change anything.
pub(crate) fn flag(cls: &Classification, unclear: bool, chosen: Option<DateOrder>) -> Option<Value> {
    let p = &cls.printed_dates;
    let two_ways = [&p.birth, &p.collected, &p.reported]
        .iter()
        .any(|v| v.as_deref().is_some_and(order_matters));
    if !two_ways && chosen.is_none() {
        return None;
    }
    Some(json!({
        "printed": {"birth": p.birth, "collected": p.collected, "reported": p.reported},
        "short_year": cls.short_year_date,
        "read_as": cls.date_order.as_str(),
        "unclear": unclear,
        "chosen": chosen.map(DateOrder::as_str),
        "readings": {
            "day_first": readings(p, DateOrder::DayFirst),
            "month_first": readings(p, DateOrder::MonthFirst),
        },
    }))
}

/// What `flags.date_order` keeps of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub printed: PrintedDates,
    pub short_year: bool,
    pub chosen: Option<DateOrder>,
}

impl Stored {
    /// The stored values of a document's `flags`; None when it keeps none.
    pub fn from_flags(flags: &Value) -> Option<Stored> {
        let f = flags.get(FLAG)?.as_object()?;
        let printed = f.get("printed")?.as_object()?;
        let text = |k: &str| printed.get(k).and_then(Value::as_str).map(String::from);
        Some(Stored {
            printed: PrintedDates {
                birth: text("birth"),
                collected: text("collected"),
                reported: text("reported"),
            },
            short_year: f.get("short_year").and_then(Value::as_bool).unwrap_or(false),
            chosen: f.get("chosen").and_then(Value::as_str).and_then(DateOrder::parse),
        })
    }
}

/// What a choice did.
#[derive(Debug, Clone, PartialEq)]
pub struct DateOrderChange {
    pub order: DateOrder,
    /// False when the document already had this order chosen and every row its day: nothing was written.
    pub changed: bool,
    /// The collection instant in the chosen order (the report date when no collection date reads).
    pub collected_at: Option<DateTime<Utc>>,
    /// The `dates` check of every held row that the choice dated.
    pub dates: Check,
    /// Rows that waited only for their dates and are now accepted.
    pub released: Vec<Uuid>,
    /// Rows the caller may see that still wait for a person, with their new dates and reasons.
    pub held: Vec<Uuid>,
}

/// Choose the order of the printed dates of `document_id`, under the document's change lock, by a
/// caller who may review it. Stores the choice, dates the document's open candidate rows again in it,
/// and accepts in `user_id`'s name each row that `may_see` admits and that the import's own rule
/// would now auto-accept, unless the same or a different value is already stored for its new date.
/// Accepted and rejected rows stay as they are. A row whose clear date passed its check keeps its day, and is left
/// alone when another page printed it (#655).
/// A second call with the same order dates only the open rows that `may_see` admits and that have another day than
/// this order gives, when their date check failed or their date was read in the other order. A row that does not say
/// how it was read counts as read in the other order when it has the day of that order. An example is a row that was
/// rejected before the answer and reopened after it (#647). With no such row the call changes nothing.
/// Only rows `may_see` admits are named in the answer: a row the caller cannot see is dated again,
/// never accepted, and never listed.
pub async fn set_date_order(
    conn: &mut PgConnection,
    document_id: Uuid,
    order: DateOrder,
    user_id: Uuid,
    threshold: f64,
    may_see: &(dyn Fn(&ReviewItem) -> bool + Sync),
) -> Result<DateOrderChange> {
    let row = sqlx::query("select profile_id, flags, provider_name from document where id = $1")
        .bind(document_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| Error::NotFound(format!("document {document_id} not found")))?;
    let profile_id: Option<Uuid> = row.try_get("profile_id")?;
    let profile_id = profile_id.ok_or_else(|| Error::NotFound(format!("document {document_id} not found")))?;
    let flags: Value = row.try_get("flags")?;
    let provider: Option<String> = row.try_get("provider_name")?;
    let stored = Stored::from_flags(&flags).ok_or_else(|| Error::Review(NO_PRINTED_DATES.into()))?;
    let birth: Option<NaiveDate> = sqlx::query_scalar("select birth_date from profile where id = $1")
        .bind(profile_id)
        .fetch_one(&mut *conn)
        .await?;
    let c = reading(&stored.printed, stored.short_year, order);
    let (when, dates, date_flags) = date_check(&c, birth);
    // the import matched the person on the birth date as it read it then: a birth date the chosen
    // order reads as another day than the profile's is not this person's until a person says so
    let birth_mismatch = matches!((c.birth_date, birth), (Some(read), Some(own)) if read != own);
    let open: Vec<ReviewItem> = sqlx::query_as(
        "select * from review_item where document_id = $1 and kind = 'candidate_row' and status = 'open' \
         order by created_at, id",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    let other = reading(&stored.printed, stored.short_year, other_order(order));
    let days = [when, other.collected_at.or(other.reported_at)].map(|d| d.map(|d| d.date()));
    // what the document prints clearly now, as the import stores it. The orders can agree on the day and not on the
    // time: `25/03/2025 10:00` does not read month first, and the report date of that day counts then
    let clear_times: Vec<_> = [&c, &other]
        .into_iter()
        .filter(|r| read_in(r) == Some(DATE_CLEAR))
        .filter_map(|r| Some((r.collected_at.or(r.reported_at)?, printed_timing(r).0)))
        .collect();
    let again = stored.chosen == Some(order);
    // the same answer again: a row the caller cannot see waits for somebody who can
    let repairs = |item: &ReviewItem| may_see(item) && dated_by(item, order, days) && row_day(item) != days[0];
    let mut out = DateOrderChange {
        order,
        changed: !again || (when.is_some() && open.iter().any(&repairs)),
        collected_at: when.map(|w| w.and_utc()),
        dates: dates.clone(),
        released: Vec::new(),
        held: Vec::new(),
    };
    if !out.changed {
        out.held = open.iter().filter(|i| may_see(i)).map(|i| i.id).collect();
        return Ok(out);
    }
    if !again {
        // `flags.dates` (#453) follows the dates check in the chosen order, as the import writes it: the
        // problems left, or no `flags.dates` once the dates pass (an unclear order is settled now)
        sqlx::query(
            "update document set flags = (jsonb_set(jsonb_set(flags, '{date_order,chosen}', to_jsonb($2::text)), \
             '{date_order,read_as}', to_jsonb($2::text)) - 'dates') || $5, collected_at = $3, reported_at = $4 \
             where id = $1",
        )
        .bind(document_id)
        .bind(order.as_str())
        .bind(c.collected_at.map(|d| d.and_utc()))
        .bind(c.reported_at.map(|d| d.and_utc()))
        .bind(date_flags.map_or_else(|| json!({}), |d| json!({"dates": d})))
        .execute(&mut *conn)
        .await?;
    }
    let (precision, timing) = printed_timing(&c);
    let time_known = timing == ownhealth_core::archive::PrintedTiming::Exact;
    for item in open {
        if keeps_its_day(&item, &clear_times) || (again && !repairs(&item)) {
            if may_see(&item) {
                out.held.push(item.id);
            }
            continue;
        }
        let mut payload = item.payload.as_object().cloned().unwrap_or_default();
        // an older item's checks may say a recorded pregnancy left it unjudged, which holds nothing now
        ownhealth_core::review::settle_legacy_checks(&mut payload);
        let mut checks: Vec<Check> =
            serde_json::from_value(payload.get("checks").cloned().unwrap_or(Value::Null)).unwrap_or_default();
        // only rows the PDF import dated carry its `dates` check; any other row is not this choice's
        let Some(slot) = checks.iter_mut().find(|ch| ch.name == "dates") else {
            if may_see(&item) {
                out.held.push(item.id);
            }
            continue;
        };
        *slot = dates.clone();
        // a stored result the import found on the old date says nothing about the new one: the
        // duplicate and conflict checks are made again below, on the new date
        checks.retain(|ch| !matches!(ch.name.as_str(), "duplicate" | "conflict"));
        let mut obs = ObservationIn::from_json(payload.get("observation").cloned().unwrap_or(Value::Null))?;
        if let Some(w) = when {
            obs.effective_at = w.and_utc().fixed_offset();
            obs.report_key = obs.report_key.as_deref().map(|k| report_key_on(k, w.date()));
            payload.shift_remove(PRECISION_KEY);
            payload.shift_remove(DATE_KEY);
            put_precision(&mut payload, precision);
            if let Some(read) = read_in(&c) {
                payload.insert(DATE_READ_IN.into(), json!(read));
            }
            if let Some(page_no) = payload
                .get("page_no")
                .and_then(Value::as_i64)
                .and_then(|p| i32::try_from(p).ok())
                && let Some(src) = payload.get_mut("src").and_then(Value::as_object_mut)
            {
                let label = region_label(&mut *conn, document_id, page_no, Some(&obs.effective_at)).await?;
                src.insert("label".into(), json!(label));
            }
        }
        let text = |p: &Map<String, Value>, k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let allowance = text(&payload, "allowance");
        let identity = if birth_mismatch {
            "mismatch".to_string()
        } else {
            text(&payload, "identity")
        };
        let row_conf = payload
            .get("row_conf")
            .and_then(Value::as_f64)
            .or(item.row_conf.map(f64::from))
            .unwrap_or(0.0);
        // the import's dedup at the new date: a result already stored for it waits for a person
        let day = day_results(&mut *conn, &obs, document_id).await?;
        checks.extend(stored_for_date(&mut *conn, &obs, provider.as_deref(), time_known, &day).await?);
        // what an earlier edition holds does not change with the date
        let editions: Vec<Check> = payload
            .shift_remove(STORED_MATCHES)
            .and_then(|matches| serde_json::from_value::<Vec<Check>>(matches).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|check| check.name == "edition")
            .collect();
        let facts = match_observations(&mut *conn, &obs, provider.as_deref(), time_known).await?;
        let same = same_fact_checks(&mut *conn, facts, None).await?;
        let matches = stored_matches(same, &day, &obs, Vec::new(), editions, &checks);
        if !matches.is_empty() {
            payload.insert(STORED_MATCHES.into(), serde_json::to_value(&matches)?);
        }
        let decision = auto_accept(row_conf, &checks, &allowance, &identity, threshold);
        let visible = may_see(&item);
        let release = decision.auto && visible && !ownhealth_core::review::archive_pdf(&item);
        payload.insert("observation".into(), serde_json::to_value(&obs)?);
        payload.insert("checks".into(), serde_json::to_value(&checks)?);
        payload.insert("why_not".into(), json!(decision.why_not));
        sqlx::query("update review_item set payload = $2, reasons = $3 where id = $1")
            .bind(item.id)
            .bind(Value::Object(payload))
            .bind(&decision.reasons)
            .execute(&mut *conn)
            .await?;
        if let Some(row_id) = item.candidate_row_id {
            sqlx::query("update candidate_row set reasons = $2 where id = $1")
                .bind(row_id)
                .bind(failed_reasons(&checks))
                .execute(&mut *conn)
                .await?;
        }
        if release {
            ownhealth_core::review::accept(&mut *conn, item.id, user_id, None).await?;
            out.released.push(item.id);
        } else if visible {
            out.held.push(item.id);
        }
    }
    Ok(out)
}

/// The day a held row is dated, as its payload keeps it.
fn row_day(item: &ReviewItem) -> Option<NaiveDate> {
    let at = item.payload["observation"]["effective_at"].as_str()?;
    at.get(..10)?.parse().ok()
}

/// Whether the date check of the row passed. None for a row without one: only the PDF import writes it.
fn date_passed(item: &ReviewItem) -> Option<bool> {
    let checks = item.payload["checks"].as_array()?;
    let check = checks.iter().find(|c| c["name"] == "dates")?;
    Some(check["ok"] != false)
}

/// The time a held row is stored with, and its precision, as its payload keeps them.
fn row_time(item: &ReviewItem) -> Option<(NaiveDateTime, EffectivePrecision)> {
    let at = item.payload["observation"]["effective_at"].as_str()?;
    let at = DateTime::parse_from_rfc3339(at).ok()?.naive_utc();
    Some((at, payload_precision(&item.payload).ok()?))
}

/// Whether the choice leaves the row alone (#655): its date passed, its page printed it clearly, and it is none of
/// `clear_times`, what the document prints clearly now in either order. Another page printed it then, so the dates of
/// the document say nothing about it. A row with one of these times is checked again, as the birth or the report date
/// beside it can still read two ways.
fn keeps_its_day(item: &ReviewItem, clear_times: &[(NaiveDateTime, EffectivePrecision)]) -> bool {
    let clear = date_passed(item) == Some(true) && date_read_in(&item.payload) == Some(DATE_CLEAR);
    clear && row_time(item).is_none_or(|time| !clear_times.contains(&time))
}

/// Whether the printed dates of the document gave the row its day, for the choice of `order`. `days` are the days of
/// this order and of the other one. A failed check waits for this choice. A date that passed was settled by an
/// earlier choice when it was read in the other order. A row that does not say how it was read is judged by its day:
/// one of `days` came from an earlier choice, and any other one from another page.
fn dated_by(item: &ReviewItem, order: DateOrder, days: [Option<NaiveDate>; 2]) -> bool {
    match (date_passed(item), date_read_in(&item.payload)) {
        (None, _) | (Some(true), Some(DATE_CLEAR)) => false,
        (Some(false), _) => true,
        (Some(true), Some(used)) => used != order.as_str(),
        (Some(true), None) => row_day(item).is_some_and(|day| days.contains(&Some(day))),
    }
}

/// The import's `report_key` (`provider:YYYY-MM-DD:tail`) with the draw's new day.
fn report_key_on(key: &str, date: NaiveDate) -> String {
    let parts: Vec<&str> = key.rsplitn(3, ':').collect();
    match parts.as_slice() {
        [tail, _, provider] => format!("{provider}:{date}:{tail}"),
        _ => key.to_string(),
    }
}

/// The failing check the import would add for a result already stored on the row's new date: the
/// same or maybe the same reading, or a different value for the same analyte and day.
async fn stored_for_date(
    conn: &mut PgConnection,
    obs: &ObservationIn,
    provider: Option<&str>,
    time_known: bool,
    day: &[OldObs],
) -> Result<Option<Check>> {
    Ok(match match_observation(&mut *conn, obs, provider, time_known).await? {
        ObservationMatch::Same { observation_id } => {
            Some(match_check("duplicate", "duplicate", ALREADY_STORED, observation_id))
        }
        ObservationMatch::Review { observation_id, reason } => {
            Some(match_check("duplicate", &reason, MAYBE_SAME, observation_id))
        }
        ObservationMatch::New => latest_conflict(day, obs),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, dd: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, dd).expect("date")
    }

    fn printed(birth: &str, collected: &str) -> PrintedDates {
        PrintedDates {
            birth: Some(birth.into()),
            collected: Some(collected.into()),
            reported: None,
        }
    }

    /// #655: a date is clear when no order gives another day, and else it keeps the order it was read in.
    #[test]
    fn a_printed_date_is_clear_when_no_order_gives_another_day() {
        use DateOrder::{DayFirst, MonthFirst};
        let read = |collected: Option<&str>, reported: Option<&str>, order| {
            let printed = PrintedDates {
                birth: Some("04/05/1979".into()),
                collected: collected.map(String::from),
                reported: reported.map(String::from),
            };
            read_in(&reading(&printed, false, order))
        };
        for order in [DayFirst, MonthFirst] {
            for clear in ["2025-03-11", "11 March 2025", "03/03/2025", "03/03/2025 08:15"] {
                assert_eq!(read(Some(clear), None, order), Some("clear"), "{clear}");
                assert_eq!(read(Some(clear), Some("11/04/2025"), order), Some("clear"), "{clear}");
                assert_eq!(read(None, Some(clear), order), Some("clear"), "{clear}");
            }
            assert_eq!(read(Some("11/03/2025"), None, order), Some(order.as_str()));
            assert_eq!(read(None, Some("11/03/2025"), order), Some(order.as_str()));
            assert_eq!(read(None, None, order), None);
        }
        // `25/03/2025` reads day first only
        assert_eq!(read(Some("25/03/2025"), None, DayFirst), Some("clear"));
        assert_eq!(read(Some("25/03/2025"), None, MonthFirst), None);
        assert_eq!(read(Some("25/03/2025"), Some("2025-03-25"), MonthFirst), Some("clear"));
        // the report date gives another day where the collection date does not read
        for reported in ["04/05/2025", "2025-03-26"] {
            assert_eq!(read(Some("25/03/2025"), Some(reported), DayFirst), Some("day_first"));
            assert_eq!(
                read(Some("25/03/2025"), Some(reported), MonthFirst),
                Some("month_first")
            );
        }
    }

    /// #438: the stored printed values read again in the chosen order, with no page to extract.
    #[test]
    fn test_the_stored_values_read_again_in_either_order() {
        let p = printed("05/05/1979", "11/03/2025 08:15");
        let month = reading(&p, false, DateOrder::MonthFirst);
        assert_eq!(month.collected_at.map(|t| t.date()), Some(d(2025, 11, 3)));
        assert_eq!(month.birth_date, Some(d(1979, 5, 5)));
        let dayf = reading(&p, false, DateOrder::DayFirst);
        assert_eq!(dayf.collected_at.map(|t| t.date()), Some(d(2025, 3, 11)));
        assert!(!dayf.date_order_unclear && !month.date_order_unclear);
        let now = d(2026, 12, 20).and_hms_opt(9, 0, 0).expect("time");
        assert!(month.date_problems(Some(d(1979, 5, 5)), now).is_empty());
        // a two-digit year stays flagged whatever the order
        let short = reading(&p, true, DateOrder::MonthFirst);
        assert!(short.date_problems(None, now).contains(&"short_year_date"));
    }

    /// #438: the flag keeps the printed values and both readings when a value reads two ways, and
    /// round-trips through `Stored`; a page whose dates read one way only keeps nothing.
    #[test]
    fn test_the_flag_keeps_the_printed_values_and_both_readings() {
        let c = reading(&printed("05/05/1979", "11/03/2025 08:15"), false, DateOrder::DayFirst);
        let f = flag(&c, true, None).expect("a date that reads two ways is kept");
        assert_eq!(f["readings"]["month_first"]["collected"], "2025-11-03");
        assert_eq!(f["readings"]["day_first"]["collected"], "2025-03-11");
        assert_eq!(f["readings"]["day_first"]["birth"], "1979-05-05");
        assert_eq!(
            (f["unclear"].clone(), f["read_as"].clone()),
            (json!(true), json!("day_first"))
        );
        let stored = Stored::from_flags(&json!({"date_order": f})).expect("stored");
        assert_eq!(stored.printed, c.printed_dates);
        assert_eq!(stored.chosen, None);

        let chosen = flag(&c, true, Some(DateOrder::MonthFirst)).expect("flag");
        let stored = Stored::from_flags(&json!({"date_order": chosen})).expect("stored");
        assert_eq!(stored.chosen, Some(DateOrder::MonthFirst));

        let clear = reading(&printed("14/05/1979", "25/03/2025"), false, DateOrder::DayFirst);
        assert_eq!(flag(&clear, false, None), None);
        assert!(flag(&clear, false, Some(DateOrder::DayFirst)).is_some());
        assert_eq!(Stored::from_flags(&json!({})), None);
    }

    #[test]
    fn test_the_report_key_takes_the_new_day() {
        assert_eq!(
            report_key_on("labnorte:2025-03-11:ab12cd34", d(2025, 11, 3)),
            "labnorte:2025-11-03:ab12cd34"
        );
        assert_eq!(
            report_key_on("generic:nodate:ab12cd34", d(2025, 11, 3)),
            "generic:2025-11-03:ab12cd34"
        );
        assert_eq!(report_key_on("odd", d(2025, 11, 3)), "odd");
        assert_eq!(DateOrder::parse("month_first"), Some(DateOrder::MonthFirst));
        assert_eq!(DateOrder::parse("MONTH_FIRST"), None);
        assert_eq!(DateOrder::DayFirst.as_str(), "day_first");
    }
}
