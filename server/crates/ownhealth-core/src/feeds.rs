//! Push feeds that go silent. A phone app that sends on a schedule can stop without any error: nothing
//! fails, nothing arrives, and a push without readings still counts as a successful run. So a feed's
//! silence is measured from the last run that brought new readings, never from its last success.
//!
//! The silence says when readings last came in, and nothing about why, about the person, or about the
//! days without readings: a missing day has no value, it is not zero.

use std::ops::RangeInclusive;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::Result;

/// The kinds that send by themselves on a schedule, with the name a person knows them by. A Shortcut or a
/// shared file is sent by hand, so its silence says nothing.
pub const FEED_KINDS: [(&str, &str); 1] = [("health_auto_export", "Health Auto Export")];

/// The `source.config` key of a feed's expected interval, in hours. A person sets it on each feed they want
/// to be told about. Without it nothing is said of the feed's silence, so an upgrade opens no notice.
pub const EXPECTED_HOURS_KEY: &str = "expected_hours";
/// iOS runs the app when it wants to, so an interval under six hours would only report the phone's sleep.
pub const EXPECTED_HOURS: RangeInclusive<i64> = 6..=720;

/// The name of a push feed's kind; None for any other kind.
pub fn feed_name(kind: &str) -> Option<&'static str> {
    FEED_KINDS.iter().find(|(k, _)| *k == kind).map(|(_, name)| *name)
}

/// Refuse an expected interval that is not a whole number of hours within [`EXPECTED_HOURS`]. Absent or
/// null: nobody asked to be told.
pub fn check_config(config: &Value) -> std::result::Result<(), String> {
    match config.get(EXPECTED_HOURS_KEY) {
        None | Some(Value::Null) => Ok(()),
        Some(v) if v.as_i64().is_some_and(|h| EXPECTED_HOURS.contains(&h)) => Ok(()),
        Some(_) => Err(format!(
            "{EXPECTED_HOURS_KEY} must be a whole number from {} to {}",
            EXPECTED_HOURS.start(),
            EXPECTED_HOURS.end()
        )),
    }
}

/// How many hours may pass without new readings; None when nobody set it. A stored value the API would
/// refuse reads as not set.
fn expected_hours(config: &Value) -> Option<i64> {
    config
        .get(EXPECTED_HOURS_KEY)
        .and_then(Value::as_i64)
        .filter(|h| EXPECTED_HOURS.contains(h))
}

/// Whether a person set an interval on the feed.
pub(crate) fn watched(config: &Value) -> bool {
    expected_hours(config).is_some()
}

/// A switched-on feed that brought no new readings for longer than the interval a person set on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Silence {
    pub kind: String,
    pub name: &'static str,
    /// The last run that brought new readings, or the moment the feed was added or switched back on when
    /// that is later. No new readings arrived after it.
    pub since: DateTime<Utc>,
}

/// The silent feeds at `now` among one source (`id`) or a profile's sources (`profile`).
async fn silences(
    conn: &mut PgConnection,
    id: Option<Uuid>,
    profile: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Vec<Silence>> {
    let kinds: Vec<&str> = FEED_KINDS.iter().map(|(kind, _)| *kind).collect();
    // The latest end of a run that stored a new reading and had ended at `now`. The run that started last
    // ends the scan of source_run (source_id, started_at desc). One that started up to a day before it may
    // have ended later; a push takes seconds, so a day is ample and keeps the read bounded.
    let feeds: Vec<(String, Value, DateTime<Utc>)> = sqlx::query_as(
        "select s.kind, s.config, greatest(s.created_at, s.resumed_at, r.finished_at) from source s \
         left join lateral (select max(e.finished_at) as finished_at \
           from (select started_at from source_run where source_id = s.id and items_new > 0 \
             and finished_at <= $4 and started_at <= $4 order by started_at desc limit 1) n \
           join source_run e on e.source_id = s.id and e.items_new > 0 and e.finished_at <= $4 \
             and e.started_at between n.started_at - interval '1 day' and n.started_at) r on true \
         where s.enabled and s.profile_id is not null and s.kind = any($1) \
         and ($2::uuid is null or s.id = $2) and ($3::uuid is null or s.profile_id = $3) order by s.kind, s.id",
    )
    .bind(&kinds)
    .bind(id)
    .bind(profile)
    .bind(now)
    .fetch_all(conn)
    .await?;
    Ok(feeds
        .into_iter()
        .filter(|(_, config, since)| expected_hours(config).is_some_and(|h| now - *since > Duration::hours(h)))
        .filter_map(|(kind, _, since)| {
            let name = feed_name(&kind)?;
            Some(Silence { kind, name, since })
        })
        .collect())
}

/// The silence of one feed at `now`, for its sync-gap notice.
pub(crate) async fn silence_of(conn: &mut PgConnection, id: Uuid, now: DateTime<Utc>) -> Result<Option<Silence>> {
    Ok(silences(conn, Some(id), None, now).await?.pop())
}

/// The silent feeds of a profile at `now`, for an answer about the days up to `until`: a silence that began
/// after those days is left out (a day of slack covers the zones where `until` ends later than in UTC).
/// Only for a reader with `read:wearables` on the profile: a feed's silence says that the profile has one.
pub async fn silent_feeds(
    conn: &mut PgConnection,
    profile: Uuid,
    until: NaiveDate,
    now: DateTime<Utc>,
) -> Result<Vec<Silence>> {
    let mut found = silences(conn, None, Some(profile), now).await?;
    found.retain(|s| s.since.date_naive().signed_duration_since(until) <= Duration::days(1));
    Ok(found)
}

/// What an agent is told of a silent feed.
pub fn limitation(name: &str, since: DateTime<Utc>) -> String {
    format!(
        "No new readings have arrived from {name} since {}. The reason is not known. \
         A day without readings has no value; it is not zero.",
        since.format("%Y-%m-%dT%H:%MZ")
    )
}

/// The texts of this module, for the wording gate.
pub fn phrases() -> Value {
    json!(FEED_KINDS.map(|(_, name)| limitation(name, DateTime::<Utc>::UNIX_EPOCH)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interval_is_a_whole_number_of_hours_within_the_bounds() {
        for good in [
            json!({}),
            json!({"expected_hours": null}),
            json!({"expected_hours": 6}),
            json!({"expected_hours": 720}),
        ] {
            assert_eq!(check_config(&good), Ok(()), "{good}");
        }
        for bad in [
            json!(5),
            json!(721),
            json!(-36),
            json!(12.5),
            json!("12"),
            json!(true),
            json!([12]),
        ] {
            let config = json!({"expected_hours": bad});
            let err = check_config(&config).err().unwrap_or_default();
            assert!(err.contains("from 6 to 720"), "{config}: {err}");
            assert_eq!(expected_hours(&config), None, "{config}");
        }
        assert_eq!(expected_hours(&json!({"expected_hours": 12})), Some(12));
        for unset in [json!({}), json!({"expected_hours": null})] {
            assert_eq!(expected_hours(&unset), None, "{unset}");
        }
    }

    /// The text gives the time and never a reason, a zero value or a guess about the person.
    #[test]
    fn the_limitation_says_when_and_never_why() {
        let since = DateTime::<Utc>::UNIX_EPOCH + Duration::hours(21);
        let text = limitation("Health Auto Export", since);
        assert!(text.contains("Health Auto Export since 1970-01-01T21:00Z"), "{text}");
        for guess in ["wear", "worn", "used", "phone", "you"] {
            assert!(!text.to_lowercase().contains(guess), "{guess}: {text}");
        }
    }
}
