//! One day that two devices counted, each for a different part of it: a watch worn only in the morning
//! and a phone carried all day. One source gives the day whatever order the exports arrive in, the steps
//! of the two are never added up, and the day cites the export of the source it shows.

mod common;

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Write};
use std::ops::{Range, RangeInclusive};

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::{Env, R, ZIP, family, store_doc};
use ownhealth_ingest_structured::apple_health::import_apple_health;
use ownhealth_ingest_structured::partial_days::partial_days;
use ownhealth_ingest_structured::wearables::{self, Point, Reader};
use sqlx::PgConnection;
use uuid::Uuid;
use zip::write::SimpleFileOptions;

fn the_day() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 5, 0, 0, 0).single().unwrap_or_default()
}

/// An export.zip of one device with one step count in each of these local hours of 5 November 2026.
fn export(device: &str, hours: RangeInclusive<u32>, steps: u32) -> anyhow::Result<Vec<u8>> {
    let records: String = hours
        .map(|h| {
            format!(
                " <Record type=\"HKQuantityTypeIdentifierStepCount\" sourceName=\"x\" unit=\"count\" \
                 device=\"&lt;&lt;HKDevice: 0x1&gt;, name:{device}, model:{device}&gt;\" \
                 startDate=\"2026-11-05 {h:02}:00:00 +0100\" endDate=\"2026-11-05 {h:02}:50:00 +0100\" \
                 value=\"{steps}\"/>\n"
            )
        })
        .collect();
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<HealthData locale=\"es_ES\">\n \
         <ExportDate value=\"2026-11-07 08:00:00 +0100\"/>\n \
         <Me HKCharacteristicTypeIdentifierDateOfBirth=\"1979-05-14\"/>\n{records}</HealthData>\n"
    );
    let mut buf = Cursor::new(Vec::new());
    let mut z = zip::ZipWriter::new(&mut buf);
    z.start_file("apple_health_export/export.xml", SimpleFileOptions::default())?;
    z.write_all(xml.as_bytes())?;
    z.finish()?;
    Ok(buf.into_inner())
}

/// The steps of the day as the Wearables page reads them.
async fn steps(conn: &mut PgConnection, p: Uuid) -> anyhow::Result<Vec<Point>> {
    let day = the_day();
    Ok(wearables::points(conn, p, "steps", day, day, "day", Reader::WearablesPage).await?)
}

/// The documents the shown day cites.
async fn cited(conn: &mut PgConnection, p: Uuid, points: &[Point]) -> anyhow::Result<Vec<Uuid>> {
    let all: HashSet<i16> = sqlx::query_scalar::<_, i16>("select id from wearable_source where profile_id = $1")
        .bind(p)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
    let srcs: Vec<String> = wearables::day_sources(&mut *conn, p, "steps", points, &all)
        .await?
        .into_values()
        .flatten()
        .collect();
    Ok(sqlx::query_scalar("select document_id from src where id = any($1)")
        .bind(&srcs)
        .fetch_all(conn)
        .await?)
}

/// The watch counts 5 hours of the morning (1500 steps), the phone 14 hours (2800). Without a preference
/// the watch gives the day, although the phone covers more of it: the default order does not read
/// coverage. A preference moves the value, the source and the citation together.
#[tokio::test]
async fn a_morning_watch_and_a_full_day_phone_agree_in_both_import_orders() -> R {
    for watch_first in [true, false] {
        let env = Env::new().await?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        tx.commit().await?;
        let p = fam.profile("alex");
        let mut exports = vec![
            ("Apple Watch", export("Apple Watch", 7..=11, 300)?),
            ("iPhone", export("iPhone", 8..=21, 200)?),
        ];
        if !watch_first {
            exports.reverse();
        }
        let mut docs: HashMap<&str, Uuid> = HashMap::new();
        for (device, zip) in &exports {
            let mut tx = env.tx().await?;
            let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", zip, "export.zip", ZIP).await?;
            import_apple_health(&mut tx, &env.blobs, doc).await?;
            tx.commit().await?;
            docs.insert(*device, doc);
        }
        let mut conn = env.db.pool.acquire().await?;
        let ids: HashMap<String, i16> =
            sqlx::query_as::<_, (String, i16)>("select device, id from wearable_source where profile_id = $1")
                .bind(p)
                .fetch_all(&mut *conn)
                .await?
                .into_iter()
                .collect();
        let (watch, phone) = (ids["Apple Watch"], ids["iPhone"]);
        for (preference, device, value, hours) in [
            (None, "Apple Watch", 1500.0, 5.0),
            (Some([phone, watch]), "iPhone", 2800.0, 14.0),
            (Some([watch, phone]), "Apple Watch", 1500.0, 5.0),
        ] {
            let case = format!("watch first: {watch_first}, preference: {preference:?}");
            if let Some(order) = preference {
                wearables::set_priority(&mut conn, p, "steps", &order).await?;
            }
            let shown = steps(&mut conn, p).await?;
            assert_eq!(shown.len(), 1, "{case}");
            assert_eq!(shown[0].device.as_deref(), Some(device), "{case}");
            assert_eq!(shown[0].value, Some(value), "{case}");
            assert!(
                (shown[0].coverage - hours / 24.0).abs() < 1e-6,
                "{case}: {:?}",
                shown[0]
            );
            assert_eq!(cited(&mut conn, p, &shown).await?, vec![docs[device]], "{case}");
        }
    }
    Ok(())
}

/// Readings of one device of Alex's on the day: `each` of them, evenly spread, in every hour of `hours`
/// (UTC), written with `offset` minutes from UTC.
struct Feed {
    provider: &'static str,
    device: &'static str,
    hours: Range<i64>,
    each: i64,
    offset: i16,
}

const WATCH: Feed = Feed {
    provider: "apple_health",
    device: "Apple Watch",
    hours: 7..12,
    each: 12,
    offset: 0,
};
const PHONE: Feed = Feed {
    device: "iPhone",
    hours: 7..21,
    ..WATCH
};

async fn seed(conn: &mut PgConnection, p: Uuid, metric: &str, feed: &Feed) -> R {
    let sid: i16 = sqlx::query_scalar(
        "insert into wearable_source (profile_id, provider, device) values ($1, $2, $3) returning id",
    )
    .bind(p)
    .bind(feed.provider)
    .bind(feed.device)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "insert into wearable_sample (profile_id, metric, t, v, tz_offset_min, source_id) \
         select $1, $2, $3::timestamptz + h * interval '1 hour' + r * interval '1 hour' / $6::float8, 60, $7, $8 \
         from generate_series($4::int8, $5::int8 - 1) h, generate_series(0, $6::int8 - 1) r",
    )
    .bind(p)
    .bind(metric)
    .bind(the_day())
    .bind(feed.hours.start)
    .bind(feed.hours.end)
    .bind(feed.each)
    .bind(feed.offset)
    .bind(sid)
    .execute(&mut *conn)
    .await?;
    wearables::recompute_rollups(conn, p, None, None).await?;
    Ok(())
}

/// The day of `metric` as text, when it is partial: the shown source and its hours, then each other source
/// with its hours and the times at which only it has data.
async fn partial(conn: &mut PgConnection, p: Uuid, metric: &str, reader: Reader) -> anyhow::Result<Option<String>> {
    let day = the_day();
    let points = wearables::points(&mut *conn, p, metric, day, day, "day", reader).await?;
    assert_eq!(points.len(), 1, "{metric}");
    let found = partial_days(conn, p, metric, &points, reader).await?;
    assert!(found.iter().all(|d| d.t == day && d.shown.gaps.is_empty()), "{found:?}");
    Ok(found.first().map(|d| {
        let others = d.others.iter().map(|o| {
            let gaps: Vec<String> = o.gaps.iter().map(|g| format!("{}-{}", g.from, g.to)).collect();
            format!("; {} {} h, alone {}", o.name, o.hours, gaps.join(" "))
        });
        format!("{} {} h{}", d.shown.name, d.shown.hours, others.collect::<String>())
    }))
}

/// A name, the metric, the feeds of the day, who reads it and the partial day as text.
type Case = (&'static str, &'static str, Vec<Feed>, Reader, Option<&'static str>);

/// Only a day of a continuous feed is marked, only against another continuous one with at least 3 more
/// hours, and with the hours the shown source really lacks.
#[tokio::test]
async fn only_a_day_of_a_continuous_feed_is_partial_and_it_names_the_hours_it_lacks() -> R {
    let page = Reader::WearablesPage;
    let cases: Vec<Case> = vec![
        (
            "a morning watch and a phone all day",
            "hr",
            vec![WATCH, PHONE],
            page,
            Some("Apple Watch 5 h; iPhone 14 h, alone 12:00-21:00"),
        ),
        (
            "exactly 3 more hours, in two gaps",
            "hr",
            vec![Feed { hours: 8..12, ..WATCH }, Feed { hours: 7..14, ..PHONE }],
            page,
            Some("Apple Watch 4 h; iPhone 7 h, alone 07:00-08:00 12:00-14:00"),
        ),
        (
            "2 more hours",
            "hr",
            vec![WATCH, Feed { hours: 7..14, ..PHONE }],
            page,
            None,
        ),
        ("no other source", "hr", vec![WATCH], page, None),
        (
            "a sensor that reads every 15 minutes",
            "glucose_cgm",
            vec![Feed { each: 4, ..WATCH }, Feed { each: 4, ..PHONE }],
            page,
            Some("Apple Watch 5 h; iPhone 14 h, alone 12:00-21:00"),
        ),
        // steps come only when somebody walks: an hour without them says nothing
        ("steps", "steps", vec![WATCH, PHONE], page, None),
        ("spot checks of oxygen", "spo2", vec![WATCH, PHONE], page, None),
        ("one reading a day", "hr_resting", vec![WATCH, PHONE], page, None),
        // a pulse taken now and then is no continuous feed, on either side
        (
            "the shown source checks once an hour",
            "hr",
            vec![Feed { each: 1, ..WATCH }, PHONE],
            page,
            None,
        ),
        (
            "the other source checks once an hour",
            "hr",
            vec![WATCH, Feed { each: 1, ..PHONE }],
            page,
            None,
        ),
        (
            "local clock hours, five and a half hours ahead",
            "hr",
            vec![
                Feed {
                    hours: 3..8,
                    offset: 330,
                    ..WATCH
                },
                Feed {
                    hours: 3..18,
                    offset: 330,
                    ..PHONE
                },
            ],
            page,
            Some("Apple Watch 6 h; iPhone 16 h, alone 14:00-24:00"),
        ),
        (
            "a whole local day where the clock is half an hour off has 24 hours",
            "hr",
            vec![
                Feed {
                    each: 2,
                    hours: 3..8,
                    offset: 330,
                    ..WATCH
                },
                Feed {
                    each: 2,
                    hours: -6..19,
                    offset: 330,
                    ..PHONE
                },
            ],
            page,
            Some("Apple Watch 6 h; iPhone 24 h, alone 00:00-08:00 14:00-24:00"),
        ),
        (
            "up to the end of the day",
            "hr",
            vec![WATCH, Feed { hours: 7..24, ..PHONE }],
            page,
            Some("Apple Watch 5 h; iPhone 17 h, alone 12:00-24:00"),
        ),
        (
            "a vendor on the page",
            "hr",
            vec![
                WATCH,
                Feed {
                    provider: "oura",
                    device: "Ring",
                    ..PHONE
                },
            ],
            page,
            Some("Apple Watch 5 h; Ring 14 h, alone 12:00-21:00"),
        ),
        (
            "a vendor kept from agents",
            "hr",
            vec![
                WATCH,
                Feed {
                    provider: "oura",
                    device: "Ring",
                    ..PHONE
                },
            ],
            Reader::Shared,
            None,
        ),
    ];
    let env = Env::new().await?;
    for (case, metric, feeds, reader, want) in cases {
        // rolled back, so each case starts without a source
        let mut tx = env.tx().await?;
        let p = family(&mut tx).await?.profile("alex");
        for feed in &feeds {
            seed(&mut tx, p, metric, feed).await?;
        }
        assert_eq!(partial(&mut tx, p, metric, reader).await?.as_deref(), want, "{case}");
        tx.rollback().await?;
    }
    Ok(())
}

/// A source that lacks hours another one has, while it has hours of its own: both are shown as they are.
#[tokio::test]
async fn the_gaps_are_only_the_hours_the_shown_source_lacks() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let p = family(&mut tx).await?.profile("alex");
    seed(&mut tx, p, "hr", &Feed { hours: 0..6, ..WATCH }).await?;
    seed(&mut tx, p, "hr", &Feed { hours: 4..20, ..PHONE }).await?;
    assert_eq!(
        partial(&mut tx, p, "hr", Reader::WearablesPage).await?.as_deref(),
        Some("Apple Watch 6 h; iPhone 16 h, alone 06:00-20:00")
    );
    Ok(())
}

/// The clock is set back at 02:00 UTC, one hour, and both devices read through it: the hour it shows twice
/// counts once, and no gap runs backwards.
#[tokio::test]
async fn an_hour_the_clock_shows_twice_counts_once() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let p = family(&mut tx).await?.profile("alex");
    seed(&mut tx, p, "hr", &Feed { hours: 5..9, ..WATCH }).await?;
    // local time is one hour ahead until 02:00 UTC, then equal to UTC: 25 hours of samples in a day whose clock shows 24
    seed(&mut tx, p, "hr", &Feed { hours: -1..24, ..PHONE }).await?;
    sqlx::query("update wearable_sample set tz_offset_min = 60 where profile_id = $1 and t < $2")
        .bind(p)
        .bind(the_day() + Duration::hours(2))
        .execute(&mut *tx)
        .await?;
    wearables::recompute_rollups(&mut tx, p, None, None).await?;
    assert_eq!(
        partial(&mut tx, p, "hr", Reader::WearablesPage).await?.as_deref(),
        Some("Apple Watch 4 h; iPhone 24 h, alone 00:00-05:00 09:00-24:00")
    );
    Ok(())
}

/// 45 minutes over the turn of an hour, read every 5 minutes, are still a continuous feed.
#[tokio::test]
async fn a_watch_worn_briefly_is_a_continuous_feed() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let p = family(&mut tx).await?.profile("alex");
    seed(&mut tx, p, "hr", &WATCH).await?;
    seed(&mut tx, p, "hr", &PHONE).await?;
    sqlx::query(
        "delete from wearable_sample s using wearable_source w where w.id = s.source_id and w.device = 'Apple Watch' \
         and s.profile_id = $1 and (s.t < $2 or s.t > $3)",
    )
    .bind(p)
    .bind(the_day() + Duration::minutes(7 * 60 + 35))
    .bind(the_day() + Duration::minutes(8 * 60 + 20))
    .execute(&mut *tx)
    .await?;
    wearables::recompute_rollups(&mut tx, p, None, None).await?;
    assert_eq!(
        partial(&mut tx, p, "hr", Reader::WearablesPage).await?.as_deref(),
        Some("Apple Watch 2 h; iPhone 14 h, alone 09:00-21:00")
    );
    Ok(())
}

/// Five and a half hours ahead of UTC: the watch reads from 08:05 to 11:50 and the phone from 07:55 to
/// 13:00. The local clock shows 4 and 7 hours, UTC shows 5 and 6.
#[tokio::test]
async fn three_more_local_hours_count_where_utc_shows_one_more() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let p = family(&mut tx).await?.profile("alex");
    let minute = |h: i64, m: i64| the_day() + Duration::minutes(h * 60 + m);
    for (feed, from, to) in [
        (WATCH, minute(2, 35), minute(6, 20)),
        (PHONE, minute(2, 25), minute(7, 30)),
    ] {
        let feed = Feed {
            hours: 2..8,
            offset: 330,
            ..feed
        };
        seed(&mut tx, p, "hr", &feed).await?;
        sqlx::query(
            "delete from wearable_sample s using wearable_source w where w.id = s.source_id and w.device = $2 \
             and s.profile_id = $1 and (s.t < $3 or s.t > $4)",
        )
        .bind(p)
        .bind(feed.device)
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await?;
    }
    wearables::recompute_rollups(&mut tx, p, None, None).await?;
    let coverage: Vec<f64> = sqlx::query_scalar(
        "select round(r.coverage::numeric * 24)::float8 from wearable_rollup r \
         join wearable_source w on w.id = r.source_id \
         where r.profile_id = $1 and r.metric = 'hr' and r.bucket = 'day' order by w.device",
    )
    .bind(p)
    .fetch_all(&mut *tx)
    .await?;
    assert_eq!(coverage, [5.0, 6.0], "positive control: the hours in UTC");
    assert_eq!(
        partial(&mut tx, p, "hr", Reader::WearablesPage).await?.as_deref(),
        Some("Apple Watch 4 h; iPhone 7 h, alone 07:00-08:00 12:00-14:00")
    );
    Ok(())
}
