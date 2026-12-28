//! The period each Open Wearables vendor is known to be read for, and what the next sync reads.
//!
//! A vendor's mark in the cursor says how far OwnHealth asked, not what it knows. Open Wearables answers
//! for days it has not fetched from the vendor yet, with nothing, and the mark moves over them. So the
//! cursor also keeps `covered`: one unbroken period per vendor, moved in the commit that stores a day,
//! never past the vendor's own last sync. When a poll starts after the end of that period, the days in
//! between were not read since the vendor synced them: the period starts again and the days before it are
//! not known. A day that failed (`holes`) ends the period until it reads.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::gaps::{self, Status};
use super::{BACKFILL_DAYS, OVERLAP_DAYS, PROVIDERS, READS_PER_POLL, holes, mark};

const KEY: &str = "covered";
/// The cursor key that holds when a connection report last read, also one that names no vendor.
pub(super) const REPORTED_AT_KEY: &str = "reported_at";

/// The period of one vendor in the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
struct Covered {
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    /// `from` is where the vendor's first pull began: OwnHealth never asked for anything older.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    first_pull: bool,
}

/// The days one poll reads of a vendor, in order and without a break, from `from` on. A day of it that
/// fails is owed as a hole.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stretch {
    pub from: DateTime<Utc>,
    /// The vendor's last sync as the report before these reads gave it. None: it never said.
    pub synced: Option<DateTime<Utc>>,
    pub first_pull: bool,
}

fn covered(cursor: Option<&Value>, provider: &str) -> Option<Covered> {
    serde_json::from_value(cursor?.get(KEY)?.get(provider)?.clone()).ok()
}

/// `known` after a stretch was read up to `to`.
fn extend(known: Option<Covered>, read: Stretch, to: DateTime<Utc>) -> Option<Covered> {
    let Some(end) = read.synced.map(|t| t.min(to)).filter(|end| *end > read.from) else {
        return known;
    };
    let fresh = Covered {
        from: read.from,
        to: end,
        first_pull: read.first_pull,
    };
    Some(match known {
        // read wholly before the period, as after the clock was set back: the days between are not known
        Some(c) if end < c.from => c,
        Some(c) if read.from <= c.to => Covered {
            to: c.to.max(end),
            ..if read.from < c.from { fresh } else { c }
        },
        _ => fresh,
    })
}

/// Record in `cursor` that a day was stored: the vendor's stretch is read up to `to`. `forgotten` is the
/// newest day the vendor still owed and that the cursor has no room for: nothing up to its end is known.
pub(super) fn advance(
    cursor: &mut Value,
    provider: &str,
    read: Option<Stretch>,
    to: DateTime<Utc>,
    forgotten: Option<DateTime<Utc>>,
) {
    let known = covered(Some(&*cursor), provider);
    let mut next = read.map_or(known, |read| extend(known, read, to));
    if let Some(end) = forgotten.map(|day| day + Duration::days(1)) {
        next = next.filter(|c| c.to > end).map(|c| {
            if c.from >= end {
                c
            } else {
                Covered {
                    from: end,
                    to: c.to,
                    first_pull: false,
                }
            }
        });
    }
    if next == known {
        return;
    }
    if let Some(next) = next {
        cursor[KEY][provider] = json!(next);
    } else if let Some(all) = cursor.get_mut(KEY).and_then(Value::as_object_mut) {
        all.shift_remove(provider);
    }
}

/// What is known about the time before the covered period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Earlier {
    /// Nothing says whether it was read.
    Unknown,
    /// The first sync asked only from `covered_from` on.
    NotRequested,
    /// The server was asked for its whole record.
    WholeRecord,
}

/// What the next sync asks for, where the provider takes an interval.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Preview {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    /// One sync reads at most this many days; the next one goes on from there.
    pub days_per_sync: usize,
}

/// One account behind a connection: whether it is connected and the period known to be read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Feed {
    /// The Open Wearables vendor; none for a connection that is one account.
    pub provider: Option<&'static str>,
    /// None when the last report did not say.
    pub connected: Option<bool>,
    /// Days are left for the next sync: the last one stopped before it reached them, or they failed.
    pub catching_up: bool,
    /// None with no `covered_to`, or for a whole record, which has no start.
    pub covered_from: Option<DateTime<Utc>>,
    /// None when no period is known to be read.
    pub covered_to: Option<DateTime<Utc>>,
    pub earlier: Earlier,
    /// The sign-in left out some kinds of record, so those are not covered.
    pub scope_limited: bool,
    pub preview: Option<Preview>,
}

/// The vendors an Open Wearables cursor knows. `enabled` is the source's: a source that is off has no
/// next sync.
pub fn feeds(cursor: Option<&Value>, enabled: bool, now: DateTime<Utc>) -> Vec<Feed> {
    let connections = gaps::observed_connections(cursor);
    // a vendor in a gap keeps its health when a report leaves it out, so the report says its own time; a
    // cursor from before it did has only the times of its vendors
    let last_report = cursor
        .and_then(|c| serde_json::from_value(c.get(REPORTED_AT_KEY)?.clone()).ok())
        .or_else(|| connections.values().filter_map(|c| c.observed_at).max());
    PROVIDERS
        .into_iter()
        .filter_map(|provider| {
            let health = connections.get(provider);
            let read_to = mark(cursor, provider);
            if health.is_none() && read_to.is_none() {
                return None;
            }
            // a vendor the last report left out keeps an older report's status: not known now
            let connected = match health.filter(|h| h.observed_at == last_report).map(|h| h.status) {
                _ if !enabled => Some(false),
                Some(Status::Active) => Some(true),
                Some(Status::Expired | Status::Revoked) => Some(false),
                Some(Status::Unknown) | None => None,
            };
            let owed = holes(cursor, provider);
            let behind = read_to.is_none_or(|t| last_report.is_some_and(|report| t < report));
            let catching_up = connected == Some(true) && (behind || !owed.is_empty());
            let period = covered(cursor, provider).and_then(|c| {
                let unread = owed.iter().find(|day| **day + Duration::days(1) > c.from);
                let to = unread.map_or(c.to, |day| c.to.min(*day));
                (to > c.from).then_some(Covered { to, ..c })
            });
            let preview = (enabled && (catching_up || connected == Some(false))).then(|| {
                let window = read_to.map_or(now - Duration::days(BACKFILL_DAYS), |t| {
                    t.min(now) - Duration::days(OVERLAP_DAYS)
                });
                Preview {
                    from: owed.first().map_or(window, |day| window.min(*day)),
                    to: now,
                    days_per_sync: READS_PER_POLL,
                }
            });
            Some(Feed {
                provider: Some(provider),
                connected,
                catching_up,
                covered_from: period.map(|c| c.from),
                covered_to: period.map(|c| c.to),
                earlier: if period.is_some_and(|c| c.first_pull) {
                    Earlier::NotRequested
                } else {
                    Earlier::Unknown
                },
                scope_limited: false,
                preview,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn day(d: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, d, 0, 0, 0).single().expect("a day")
    }

    fn polar(cursor: &Value, now: DateTime<Utc>) -> Feed {
        feeds(Some(cursor), true, now).into_iter().next().expect("Polar")
    }

    /// A cursor whose last poll, at `at`, saw Polar with this status.
    fn cursor(status: &str, mark: u32, at: u32) -> Value {
        json!({
            "providers": {"polar": day(mark)},
            "covered": {"polar": {"from": day(1), "to": day(mark), "first_pull": true}},
            "connections": {"polar": {"status": status, "last_synced_at": day(mark), "observed_at": day(at)}},
        })
    }

    #[test]
    fn a_cursor_from_before_this_record_covers_nothing() {
        let mut old = cursor("active", 20, 20);
        old.as_object_mut().expect("a cursor").shift_remove(KEY);
        let feed = polar(&old, day(20));
        assert_eq!(
            (feed.connected, feed.covered_from, feed.covered_to, feed.earlier),
            (Some(true), None, None, Earlier::Unknown)
        );
        assert!(feeds(None, true, day(20)).is_empty());
    }

    #[test]
    fn a_vendor_whose_last_sync_stopped_early_is_catching_up_with_a_bounded_preview() {
        let feed = polar(&cursor("active", 10, 20), day(21));
        assert!(feed.catching_up);
        assert_eq!(feed.covered_to, Some(day(10)));
        assert_eq!(
            feed.preview,
            Some(Preview {
                from: day(3),
                to: day(21),
                days_per_sync: READS_PER_POLL
            })
        );
        let done = polar(&cursor("active", 20, 20), day(21));
        assert_eq!((done.catching_up, done.preview), (false, None));
    }

    #[test]
    fn a_day_that_did_not_read_ends_the_period_and_the_next_sync_reads_it_first() {
        let mut c = cursor("active", 20, 20);
        c["holes"]["polar"] = json!([day(9), day(12)]);
        let feed = polar(&c, day(20));
        assert_eq!(feed.covered_to, Some(day(9)));
        assert!(feed.catching_up);
        assert_eq!(feed.preview.map(|p| p.from), Some(day(9)));
        // the first day of the period itself: nothing is known
        c["holes"]["polar"] = json!([day(1)]);
        assert_eq!(polar(&c, day(20)).covered_to, None);
    }

    #[test]
    fn an_ended_account_previews_the_sync_after_it_is_back_and_one_the_report_left_out_is_not_known() {
        let ended = polar(&cursor("revoked", 10, 20), day(20));
        assert_eq!((ended.connected, ended.catching_up), (Some(false), false));
        assert_eq!(ended.preview.map(|p| (p.from, p.to)), Some((day(3), day(20))));

        let mut c = cursor("active", 10, 10);
        c["connections"]["oura"] = json!({"status": "active", "last_synced_at": day(20), "observed_at": day(20)});
        let both = feeds(Some(&c), true, day(20));
        let left_out = both.iter().find(|f| f.provider == Some("polar")).expect("Polar");
        assert_eq!((left_out.connected, left_out.preview), (None, None));

        // switched off: no account is read and there is no next sync
        let off = feeds(Some(&cursor("active", 10, 20)), false, day(20)).remove(0);
        assert_eq!(
            (off.connected, off.catching_up, off.preview),
            (Some(false), false, None)
        );
        assert_eq!(off.covered_to, Some(day(10)));
    }

    #[test]
    fn a_vendor_an_empty_report_left_out_is_not_known() {
        let mut c = cursor("active", 10, 10);
        assert_eq!(polar(&c, day(20)).connected, Some(true));
        c[REPORTED_AT_KEY] = json!(day(20));
        let left_out = polar(&c, day(20));
        assert_eq!((left_out.connected, left_out.catching_up), (None, false));
        assert_eq!(left_out.covered_to, Some(day(10)));
    }

    #[test]
    fn a_stretch_read_before_the_period_does_not_join_over_the_days_between() {
        let known = Covered {
            from: day(15),
            to: day(20),
            first_pull: false,
        };
        let read = |to: u32| {
            let stretch = Stretch {
                from: day(3),
                synced: Some(day(25)),
                first_pull: true,
            };
            extend(Some(known), stretch, day(to))
        };
        assert_eq!(read(4), Some(known));
        let joined = Covered {
            from: day(3),
            to: day(20),
            first_pull: true,
        };
        assert_eq!(read(15), Some(joined), "the periods meet");
    }

    #[test]
    fn a_stretch_joins_the_period_it_meets_and_starts_again_after_a_break() {
        let known = Covered {
            from: day(1),
            to: day(10),
            first_pull: true,
        };
        let read = |from: u32, synced: Option<u32>| Stretch {
            from: day(from),
            synced: synced.map(day),
            first_pull: false,
        };
        let joined = extend(Some(known), read(10, Some(20)), day(15));
        assert_eq!(joined, Some(Covered { to: day(15), ..known }));
        assert_eq!(
            extend(Some(known), read(11, None), day(15)),
            Some(known),
            "never synced"
        );
        assert_eq!(
            extend(Some(known), read(11, Some(10)), day(15)),
            Some(known),
            "not synced since"
        );
        assert_eq!(
            extend(Some(known), read(11, Some(20)), day(15)),
            Some(Covered {
                from: day(11),
                to: day(15),
                first_pull: false
            })
        );
        // a shorter read never takes back what was read
        assert_eq!(extend(Some(known), read(3, Some(20)), day(4)), Some(known));
    }

    #[test]
    fn a_day_the_cursor_has_no_room_to_owe_is_no_longer_covered() {
        let mut c = cursor("active", 20, 20);
        advance(&mut c, "polar", None, day(20), Some(day(4)));
        let feed = polar(&c, day(20));
        assert_eq!((feed.covered_from, feed.covered_to), (Some(day(5)), Some(day(20))));
        assert_eq!(feed.earlier, Earlier::Unknown);
        advance(&mut c, "polar", None, day(20), Some(day(19)));
        assert_eq!(polar(&c, day(20)).covered_to, None);
    }
}
