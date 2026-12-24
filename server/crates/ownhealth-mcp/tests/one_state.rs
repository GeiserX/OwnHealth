//! Issue 610: one answer describes one state of the store. A file that arrives or goes away while a call is
//! being answered is in the whole answer or in none of it.

mod common;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use common::*;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

/// The day the tests count back from, read once: a run that passes midnight keeps its dates.
fn day(ago: i64) -> NaiveDate {
    static REFERENCE: std::sync::OnceLock<NaiveDate> = std::sync::OnceLock::new();
    *REFERENCE.get_or_init(|| Utc::now().date_naive()) - Duration::days(ago)
}

fn at(ago: i64, hour: u32) -> anyhow::Result<DateTime<Utc>> {
    day(ago)
        .and_hms_opt(hour, 0, 0)
        .map(|t| t.and_utc())
        .ok_or_else(|| anyhow::anyhow!("bad time"))
}

const A: &str = "src_one_state_a";
const B: &str = "src_one_state_b";
const HIDDEN: &str = "src_one_state_hidden";
const LATE: &str = "src_one_state_late";
const NIGHT: &str = "src_one_state_night";

/// An import of `metric`, `(days ago, hour, value)` each. A detached one is hidden from every agent.
async fn import(
    c: &mut PgConnection,
    w: &World,
    src: &str,
    detached: bool,
    metric: &str,
    values: &[(i64, u32, f32)],
) -> R {
    let pid = w.pid("alex");
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes) \
         values ($1, $2, decode(md5($3), 'hex'), 'application/zip', 1) returning id",
    )
    .bind(w.family.household_id)
    .bind(pid)
    .bind(src)
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, import_ref, label, actor_kind) \
         values ($1, $2, 'apple_health', $3, 'export.xml', 'Apple Health export', 'system')",
    )
    .bind(src)
    .bind(pid)
    .bind(doc)
    .execute(&mut *c)
    .await?;
    if detached {
        detach(c, src).await?;
    }
    let sid: i16 = sqlx::query_scalar(
        "with s as (insert into wearable_source (profile_id, provider, device) \
         values ($1, 'apple_health', 'Apple Watch') on conflict do nothing returning id) \
         select id from s union all select id from wearable_source \
         where profile_id = $1 and provider = 'apple_health' and device = 'Apple Watch' limit 1",
    )
    .bind(pid)
    .fetch_one(&mut *c)
    .await?;
    for (ago, hour, v) in values {
        let t = at(*ago, *hour)?;
        sqlx::query(
            "insert into wearable_sample (profile_id, metric, t, t_end, v, tz_offset_min, source_id, document_id) \
             values ($1, $2, $3, $4, $5, 0, $6, $7)",
        )
        .bind(pid)
        .bind(metric)
        .bind(t)
        .bind((metric == "sleep_asleep").then_some(t + Duration::hours(1)))
        .bind(v)
        .bind(sid)
        .bind(doc)
        .execute(&mut *c)
        .await?;
    }
    ownhealth_ingest_structured::wearables::recompute_rollups(&mut *c, pid, None, None).await?;
    Ok(())
}

async fn detach(c: &mut PgConnection, src: &str) -> R {
    let done = sqlx::query("update src set document_detached = true where id = $1")
        .bind(src)
        .execute(&mut *c)
        .await?;
    assert_eq!(done.rows_affected(), 1);
    Ok(())
}

enum Change {
    /// File A goes away with its samples.
    FileLeaves,
    /// An import that is hidden from agents brings newer days.
    HiddenDaysArrive,
    /// A newer copy of a hidden night puts it on the next day.
    HiddenNightMoves,
    /// The samples move to a new table of the same name, as the switch to partitions does it.
    SamplesMoveToANewTable,
}

async fn change(c: &mut PgConnection, w: &World, what: &Change) -> R {
    match what {
        Change::FileLeaves => {
            sqlx::query("delete from wearable_sample where document_id = (select document_id from src where id = $1)")
                .bind(A)
                .execute(&mut *c)
                .await?;
            detach(&mut *c, A).await?;
            ownhealth_ingest_structured::wearables::recompute_rollups(&mut *c, w.pid("alex"), None, None).await?;
        }
        Change::HiddenDaysArrive => import(&mut *c, w, LATE, true, "steps", &[(1, 12, 9000.0)]).await?,
        Change::HiddenNightMoves => {
            sqlx::query(
                "update wearable_sample set t = t + interval '1 day', t_end = t_end + interval '1 day' \
                 where document_id = (select document_id from src where id = $1)",
            )
            .bind(NIGHT)
            .execute(&mut *c)
            .await?;
            ownhealth_ingest_structured::wearables::recompute_rollups(&mut *c, w.pid("alex"), None, None).await?;
        }
        Change::SamplesMoveToANewTable => {
            sqlx::raw_sql(
                "alter table wearable_sample rename to wearable_sample_before; \
                 create table wearable_sample (like wearable_sample_before including all); \
                 insert into wearable_sample select * from wearable_sample_before; \
                 drop table wearable_sample_before cascade",
            )
            .execute(&mut *c)
            .await?;
        }
    }
    Ok(())
}

enum Ask {
    Tool(&'static str, Value),
    Read(&'static str),
}

/// The answer as data, without the time it was made.
async fn answer(c: &Client, ask: &Ask) -> anyhow::Result<Value> {
    let mut v = match ask {
        Ask::Tool(name, args) => c.call(name, args.clone()).await?.ok(),
        Ask::Read(uri) => {
            let text = c.read_text(uri).await?;
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        }
    };
    if v.get("generated_at").is_some() {
        v["generated_at"] = Value::Null;
    }
    Ok(v)
}

/// Ask before a change, while it happens and after it. The change holds the samples when the question comes, so
/// the call has read a part of the store when it reaches them, and it goes on only when the change is there.
async fn assert_one_state(ask: Ask, what: Change) -> R {
    let w = world().await?;
    {
        let mut c = w.conn().await?;
        // both files have steps on day 4
        import(&mut c, &w, A, false, "steps", &[(5, 12, 4000.0), (4, 12, 5000.0)]).await?;
        import(&mut c, &w, B, false, "steps", &[(4, 18, 1000.0), (3, 12, 6000.0)]).await?;
        // one hidden import is there from the start, so that every call has to look for hidden days
        import(&mut c, &w, HIDDEN, true, "steps", &[(8, 12, 3000.0)]).await?;
        if matches!(what, Change::HiddenNightMoves) {
            import(&mut c, &w, NIGHT, true, "sleep_asleep", &[(2, 12, 300.0)]).await?;
        }
    }
    let c = w.connect_real(&w.tok().await?).await?;
    let before = answer(&c, &ask).await?;

    let mut tx = w.db.pool.begin().await?;
    sqlx::query("lock table wearable_sample in access exclusive mode")
        .execute(&mut *tx)
        .await?;
    let changing = async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let waits: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_locks where not granted and locktype = 'relation' \
                 and database = (select oid from pg_database where datname = current_database()))",
            )
            .fetch_one(&mut *tx)
            .await?;
            if waits {
                break;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "the call never read the samples"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        change(&mut tx, &w, &what).await?;
        tx.commit().await?;
        anyhow::Ok(())
    };
    let (during, changed) = tokio::join!(answer(&c, &ask), changing);
    changed?;
    let during = during?;
    let after = answer(&c, &ask).await?;
    assert!(
        during == before || during == after,
        "a mix of two states\nbefore: {before}\nduring: {during}\nafter:  {after}"
    );
    Ok(())
}

fn steps(view: &str) -> Value {
    json!({"profile": "alex", "view": view, "metric": "steps", "from": day(10).to_string(), "to": day(0).to_string()})
}

#[tokio::test]
async fn get_wearables_reads_the_days_and_their_files_from_one_state() -> R {
    assert_one_state(Ask::Tool("get_wearables", steps("series")), Change::FileLeaves).await
}

#[tokio::test]
async fn a_wearable_summary_reads_the_days_and_their_files_from_one_state() -> R {
    // the newest day of this window is the one both files have
    let mut args = steps("summary");
    args["to"] = json!(day(4).to_string());
    assert_one_state(Ask::Tool("get_wearables", args), Change::FileLeaves).await
}

#[tokio::test]
async fn search_observations_reads_the_days_and_their_files_from_one_state() -> R {
    let args = json!({"profile": "alex", "query": "steps", "category": "wearable", "detail": "full",
                      "from": day(10).to_string(), "to": day(0).to_string()});
    assert_one_state(Ask::Tool("search_observations", args), Change::FileLeaves).await
}

#[tokio::test]
async fn get_trend_reads_the_days_and_their_files_from_one_state() -> R {
    let args = json!({"profile": "alex", "code": "steps", "window": "P30D", "resolution": "day"});
    assert_one_state(Ask::Tool("get_trend", args), Change::FileLeaves).await
}

#[tokio::test]
async fn list_profiles_shows_no_day_that_arrives_hidden() -> R {
    assert_one_state(Ask::Tool("list_profiles", json!({})), Change::HiddenDaysArrive).await
}

#[tokio::test]
async fn the_health_status_shows_no_day_that_arrives_hidden() -> R {
    let ask = Ask::Tool("get_health_status", json!({"profile": "alex"}));
    assert_one_state(ask, Change::HiddenDaysArrive).await
}

#[tokio::test]
async fn the_health_status_shows_no_hidden_night_that_moves_to_the_next_day() -> R {
    let ask = Ask::Tool("get_health_status", json!({"profile": "alex"}));
    assert_one_state(ask, Change::HiddenNightMoves).await
}

/// The hidden day is found through the samples, so a call must not read the new table in an older state.
#[tokio::test]
async fn a_hidden_day_stays_hidden_while_the_samples_move_to_a_new_table() -> R {
    assert_one_state(
        Ask::Tool("get_wearables", steps("series")),
        Change::SamplesMoveToANewTable,
    )
    .await
}

#[tokio::test]
async fn the_status_resource_shows_no_day_that_arrives_hidden() -> R {
    assert_one_state(Ask::Read("ownhealth://profile/alex/status"), Change::HiddenDaysArrive).await
}

#[tokio::test]
async fn the_status_page_shows_no_day_that_arrives_hidden() -> R {
    assert_one_state(
        Ask::Read("ownhealth://profile/alex/status.md"),
        Change::HiddenDaysArrive,
    )
    .await
}

#[tokio::test]
async fn the_calculators_resource_shows_no_day_that_arrives_hidden() -> R {
    assert_one_state(
        Ask::Read("ownhealth://profile/alex/calculators"),
        Change::HiddenDaysArrive,
    )
    .await
}

#[tokio::test]
async fn the_profiles_resource_shows_no_day_that_arrives_hidden() -> R {
    assert_one_state(Ask::Read("ownhealth://profiles"), Change::HiddenDaysArrive).await
}
