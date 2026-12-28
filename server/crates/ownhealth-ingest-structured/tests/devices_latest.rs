//! The newest sample of each source in the wearables summary (`wearables::devices`): the statement
//! gives the rows it gave when it looked each source up on its own, and it reads the samples once.
//!
//! The ignored test measures both statements over a year of synthetic samples. It prints a table and a
//! PASS or FAIL line, and its database goes at the end:
//!
//! ```sh
//! cargo test -p ownhealth-ingest-structured --test devices_latest --locked -- --ignored --nocapture
//! ```
//!
//! `OWNHEALTH_MEASURE_ROWS=100000` measures one size instead of 100,000 and 1,000,000 samples.

mod common;

use std::time::Instant;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::{Env, R, family};
use ownhealth_ingest_structured::wearables as w;
use serde_json::Value;
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use uuid::Uuid;

/// The statement as it was: one lookup in the samples for each source, by source alone.
const PER_SOURCE: &str = "select ws.id, ws.provider, ws.device, ws.external_id, \
     (select max(coalesce(t_end, t)) from wearable_sample where source_id = ws.id \
       and t + make_interval(mins => coalesce(tz_offset_min, 0)) < $3 + interval '1 day') as last_sample, \
     (select coalesce(sum(c), 0) from (select max(coverage) as c from wearable_rollup where source_id = ws.id \
       and bucket = 'day' and t >= $2 and t <= $3 group by t) d) as cov \
     from wearable_source ws where ws.profile_id = $1 order by ws.id";

type Row = (i16, String, Option<String>, Option<String>, Option<DateTime<Utc>>, f32);
type Window = (DateTime<Utc>, DateTime<Utc>);

/// 2026, `mo`-`d` at `h`:`mi` UTC.
fn at(mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, mo, d, h, mi, 0).single().unwrap_or_default()
}

async fn rows(
    c: &mut PgConnection,
    sql: &'static str,
    profile: Uuid,
    (since, until): Window,
) -> anyhow::Result<Vec<Row>> {
    Ok(sqlx::query_as(sql)
        .bind(profile)
        .bind(since)
        .bind(until)
        .fetch_all(c)
        .await?)
}

async fn explain(c: &mut PgConnection, sql: &str, profile: Uuid, (since, until): Window) -> anyhow::Result<Value> {
    Ok(
        sqlx::query_scalar(AssertSqlSafe(format!("explain (analyze, buffers, format json) {sql}")))
            .bind(profile)
            .bind(since)
            .bind(until)
            .fetch_one(c)
            .await?,
    )
}

/// The scans of `wearable_sample` in a plan: (node type, times it ran).
fn sample_scans(node: &Value, out: &mut Vec<(String, u64)>) {
    if node["Relation Name"] == "wearable_sample" {
        out.push((
            node["Node Type"].as_str().unwrap_or_default().to_string(),
            node["Actual Loops"].as_u64().unwrap_or_default(),
        ));
    }
    for child in node["Plans"].as_array().into_iter().flatten() {
        sample_scans(child, out);
    }
}

async fn band(c: &mut PgConnection, profile: Uuid, device: &str) -> anyhow::Result<i16> {
    Ok(w::source_id(c, profile, "gadgetbridge", Some(device), None).await?)
}

type Reading = (&'static str, DateTime<Utc>, Option<DateTime<Utc>>, Option<i16>);

async fn store(c: &mut PgConnection, profile: Uuid, source: i16, readings: &[Reading]) -> R {
    for (metric, t, t_end, tz) in readings {
        sqlx::query(
            "insert into wearable_sample (profile_id, metric, t, t_end, v, tz_offset_min, source_id) \
             values ($1, $2, $3, $4, 60, $5, $6)",
        )
        .bind(profile)
        .bind(metric)
        .bind(t)
        .bind(t_end)
        .bind(tz)
        .bind(source)
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

/// A device, its samples and the newest one a summary shows.
type Case = (&'static str, Vec<Reading>, Option<DateTime<Utc>>);

/// Sources that differ in what makes a sample the newest one, around the end of 3 November. Returns
/// each device of Alex with the newest sample a summary as of that day shows, None when it has none.
async fn edge_cases(
    c: &mut PgConnection,
    alex: Uuid,
    sam: Uuid,
) -> anyhow::Result<Vec<(&'static str, Option<DateTime<Utc>>)>> {
    let cases: Vec<Case> = vec![
        (
            "Two that end together",
            vec![
                ("hr", at(11, 3, 10, 0), None, Some(60)),
                ("sleep_asleep", at(11, 3, 2, 0), Some(at(11, 3, 10, 0)), Some(60)),
            ],
            Some(at(11, 3, 10, 0)),
        ),
        (
            "A night that ends after a later start",
            vec![
                ("sleep_in_bed", at(11, 2, 22, 0), Some(at(11, 3, 7, 0)), None),
                ("hr", at(11, 3, 6, 0), None, None),
            ],
            Some(at(11, 3, 7, 0)),
        ),
        (
            "West of UTC",
            vec![
                ("hr", at(11, 3, 9, 0), None, Some(-300)),
                ("hr", at(11, 4, 4, 30), None, Some(-300)),
                // midnight there is the next day
                ("hr", at(11, 4, 5, 0), None, Some(-300)),
            ],
            Some(at(11, 4, 4, 30)),
        ),
        (
            "No offset",
            vec![
                ("hr", at(11, 3, 9, 0), None, None),
                ("hr", at(11, 4, 4, 30), None, None),
            ],
            Some(at(11, 3, 9, 0)),
        ),
        (
            "Offsets that change",
            vec![
                ("hr", at(11, 3, 8, 0), None, None),
                ("steps", at(11, 3, 21, 59), Some(at(11, 3, 22, 10)), Some(120)),
                ("hr", at(11, 3, 22, 30), None, Some(120)),
            ],
            Some(at(11, 3, 22, 10)),
        ),
        (
            "Only later samples",
            vec![("hr", at(11, 20, 8, 0), None, Some(60))],
            None,
        ),
        ("No samples", vec![], None),
    ];
    let mut out = Vec::new();
    for (device, readings, newest) in cases {
        let source = band(&mut *c, alex, device).await?;
        store(&mut *c, alex, source, &readings).await?;
        out.push((device, newest));
    }
    // another person's band of the same name, with a newer sample
    let other = band(&mut *c, sam, "No offset").await?;
    store(&mut *c, sam, other, &[("hr", at(11, 3, 23, 0), None, None)]).await?;
    w::recompute_rollups(&mut *c, alex, None, None).await?;
    w::recompute_rollups(&mut *c, sam, None, None).await?;
    Ok(out)
}

/// Every device shows its newest sample up to the end of its own last day, and the statement returns
/// the rows of [`PER_SOURCE`] for every window and session time zone, a source without samples too.
#[tokio::test]
async fn the_newest_sample_of_each_source_is_the_one_a_lookup_per_source_finds() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, sam) = (fam.profile("alex"), fam.profile("sam"));
    let expected = edge_cases(&mut c, alex, sam).await?;

    let shown: Vec<(String, DateTime<Utc>)> = w::devices(&mut c, alex, at(10, 5, 0, 0), at(11, 3, 0, 0))
        .await?
        .iter()
        .map(|d| {
            let last = DateTime::parse_from_rfc3339(d["last_sample"].as_str().unwrap_or_default())?;
            Ok((
                d["device"].as_str().unwrap_or_default().to_string(),
                last.with_timezone(&Utc),
            ))
        })
        .collect::<anyhow::Result<_>>()?;
    let expected: Vec<(String, DateTime<Utc>)> = expected
        .into_iter()
        .filter_map(|(device, newest)| Some((device.to_string(), newest?)))
        .collect();
    assert_eq!(shown, expected);

    for zone in ["UTC", "Europe/Madrid", "America/New_York"] {
        sqlx::query("select set_config('TimeZone', $1, false)")
            .bind(zone)
            .execute(&mut *c)
            .await?;
        for day in 0..45 {
            let until = at(10, 20, 0, 0) + Duration::days(day);
            let window = (until - Duration::days(29), until);
            for profile in [alex, sam, fam.profile("lucia")] {
                assert_eq!(
                    rows(&mut c, w::DEVICES_SQL, profile, window).await?,
                    rows(&mut c, PER_SOURCE, profile, window).await?,
                    "as of {until} in {zone}"
                );
            }
        }
    }
    Ok(())
}

/// One read of the samples answers for every source: it does not start again for each of them.
#[tokio::test]
async fn the_samples_are_read_once_for_all_sources() -> R {
    let env = Env::new().await?;
    let mut tx = env.db.pool.begin().await?;
    let fam = family(&mut tx).await?;
    let alex = fam.profile("alex");
    edge_cases(&mut tx, alex, fam.profile("sam")).await?;
    // a few rows fit any join; without nested loops and workers, a scan's loops count its reads
    for off in [
        "set local enable_nestloop = off",
        "set local max_parallel_workers_per_gather = 0",
    ] {
        sqlx::query(off).execute(&mut *tx).await?;
    }
    let window = (at(10, 5, 0, 0), at(11, 3, 0, 0));
    let mut before = Vec::new();
    sample_scans(
        &explain(&mut tx, PER_SOURCE, alex, window).await?[0]["Plan"],
        &mut before,
    );
    assert_eq!(
        before.iter().map(|s| s.1).sum::<u64>(),
        7,
        "one read per source: {before:?}"
    );
    let mut now = Vec::new();
    sample_scans(
        &explain(&mut tx, w::DEVICES_SQL, alex, window).await?[0]["Plan"],
        &mut now,
    );
    assert_eq!(now.iter().map(|s| s.1).sum::<u64>(), 1, "{now:?}");
    Ok(())
}

// ----------------------------------------------------------------- measurement ----

const RUNS: usize = 40;
/// The new p95 is at most this share of the old one.
const TARGET: f64 = 0.75;

/// A year of `n` samples: half of them the measured profile's, the rest of two others, four sources
/// each, five metrics, every fourth sample without an offset and every third with an end. The rows lie
/// in time order, so the profiles share every page. The rollups hold the hours and days of all of them.
async fn year(c: &mut PgConnection, profiles: &[Uuid; 3], n: i64) -> R {
    let mut sources = Vec::new();
    for profile in profiles {
        for i in 1..=4 {
            sources.push(band(&mut *c, *profile, &format!("Band {i}")).await?);
        }
    }
    // the rows are right by construction: no foreign key lookup for each of them
    sqlx::query("set session_replication_role = replica")
        .execute(&mut *c)
        .await?;
    sqlx::query(
        "insert into wearable_sample (profile_id, metric, t, t_end, v, tz_offset_min, source_id) \
         select ($1::uuid[])[x.p], (array['hr', 'steps', 'spo2', 'hrv_rmssd', 'sleep_asleep'])[1 + (x.n / 40) % 5], \
         x.t, case when x.n % 3 = 0 then x.t + interval '5 minutes' end, 60, \
         case x.n % 4 when 0 then null when 1 then 120 else 60 end, \
         ($2::smallint[])[(x.p - 1) * 4 + 1 + (x.n / 10) % 4] \
         from (select n, case when n % 10 < 5 then 1 when n % 10 < 8 then 2 else 3 end as p, \
           $3::timestamptz - ($4::int8 - n) * (interval '365 days' / $4::float8) as t \
           from generate_series(1, $4::int8) n) x",
    )
    .bind(profiles.as_slice())
    .bind(&sources)
    .bind(at(11, 3, 20, 0))
    .bind(n)
    .execute(&mut *c)
    .await?;
    for bucket in ["hour", "day"] {
        sqlx::query(
            "insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_avg, coverage) \
             select profile_id, metric, source_id, $1, date_trunc($1, t, 'UTC'), count(*), avg(v), 0.5 \
             from wearable_sample group by 1, 2, 3, 5",
        )
        .bind(bucket)
        .execute(&mut *c)
        .await?;
    }
    sqlx::query("set session_replication_role = origin")
        .execute(&mut *c)
        .await?;
    for table in ["wearable_sample", "wearable_rollup"] {
        sqlx::query(AssertSqlSafe(format!("vacuum (analyze) {table}")))
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

/// Nearest-rank p95 and the median, in ms.
fn p95_and_median(times: &mut [f64]) -> (f64, f64) {
    times.sort_by(f64::total_cmp);
    (times[(times.len() * 95).div_ceil(100) - 1], times[times.len() / 2])
}

async fn measure(n: i64) -> anyhow::Result<bool> {
    let env = Env::new().await?;
    let mut c = PgConnection::connect(&env.db.url).await?;
    let fam = family(&mut c).await?;
    let profiles = [fam.profile("alex"), fam.profile("sam"), fam.profile("lucia")];
    year(&mut c, &profiles, n).await?;
    let until = at(11, 3, 0, 0);
    let window = (until - Duration::days(29), until);

    let mut same = true;
    for profile in profiles {
        let new = rows(&mut c, w::DEVICES_SQL, profile, window).await?;
        same &= new.len() == 4 && new.iter().all(|r| r.4.is_some());
        same &= new == rows(&mut c, PER_SOURCE, profile, window).await?;
    }

    let statements = [("per source", PER_SOURCE), ("now", w::DEVICES_SQL)];
    let mut times = [Vec::new(), Vec::new()];
    // the first runs warm the cache and settle the prepared plans
    for run in 0..RUNS + 6 {
        for (i, (_, sql)) in statements.into_iter().enumerate() {
            let t = Instant::now();
            rows(&mut c, sql, profiles[0], window).await?;
            if run >= 6 {
                times[i].push(t.elapsed().as_secs_f64() * 1000.0);
            }
        }
    }
    let jit: String = sqlx::query_scalar("show jit").fetch_one(&mut c).await?;
    println!(
        "| samples | statement | p95 ms | median ms | buffers | cost | JIT functions (jit = {jit}) | sample scans |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    let mut p95 = [0.0; 2];
    for (i, (name, sql)) in statements.into_iter().enumerate() {
        let (p, median) = p95_and_median(&mut times[i]);
        p95[i] = p;
        let plan = explain(&mut c, sql, profiles[0], window).await?;
        let root = &plan[0]["Plan"];
        let blocks = |k: &str| root[k].as_u64().unwrap_or_default();
        let mut scans = Vec::new();
        sample_scans(root, &mut scans);
        println!(
            "| {n} | {name} | {p:.1} | {median:.1} | {} | {} | {} | {scans:?} |",
            blocks("Shared Hit Blocks") + blocks("Shared Read Blocks"),
            root["Total Cost"],
            plan[0]["JIT"]["Functions"].as_u64().unwrap_or_default(),
        );
    }
    c.close().await?;
    let pass = same && p95[1] <= TARGET * p95[0];
    println!(
        "{}: {n} samples, p95 {:+.1} % (needs -25 % or lower), same rows: {same}\n",
        if pass { "PASS" } else { "FAIL" },
        100.0 * (p95[1] / p95[0] - 1.0)
    );
    Ok(pass)
}

#[tokio::test]
#[ignore = "measurement: runs alone, about a minute per size"]
async fn measure_the_newest_sample_lookup() -> R {
    let sizes: Vec<i64> = match std::env::var("OWNHEALTH_MEASURE_ROWS") {
        Ok(n) => vec![n.parse()?],
        Err(_) => vec![100_000, 1_000_000],
    };
    let mut pass = true;
    for n in sizes {
        pass &= measure(n).await?;
    }
    anyhow::ensure!(pass, "a size did not pass: see the table");
    Ok(())
}
