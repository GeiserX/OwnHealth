//! What a poll records as read (`covered` in the cursor): never past what it committed, never past the
//! vendor's own last sync, and never over a period no read reached.

use super::*;

const HR: &str = "select count(*) from wearable_sample where profile_id = $1 and metric = 'hr'";

/// Only Polar, with no rows and no scores, last synced at `synced`.
fn only_polar(env: &Env, synced: Value) {
    let mut fake = env.fake();
    fake.connections = json!([["polar", "active", synced]]);
    fake.rows.clear();
    fake.scores.clear();
}

fn heart_rate(value: f64, t: DateTime<Utc>) -> Value {
    sample("raw", "polar", "heart_rate", value, "bpm", t)
}

/// One end of the period the cursor records as read for Polar.
async fn covered(env: &Env, id: Uuid, end: &str) -> anyhow::Result<Option<DateTime<Utc>>> {
    Ok(cursor_at(env, id, &["covered", "polar", end])
        .await?
        .map(serde_json::from_value)
        .transpose()?)
}

/// The sidecar stops answering between two pages of one day. The day is not stored, the period recorded
/// as read ends where the last stored day ended, and the next poll reads the rest without storing any
/// reading twice.
#[tokio::test]
async fn a_poll_stopped_between_pages_resumes_and_covers_only_what_it_stored() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let now = Utc::now();
    let synced = now - Duration::minutes(1);
    only_polar(&env, json!(synced));
    let interrupted = now - Duration::days(3) + Duration::hours(1);
    {
        let mut fake = env.fake();
        fake.rows.push(heart_rate(60., now - Duration::days(10)));
        // five readings of one day: three pages
        for n in 0..5 {
            fake.rows
                .push(heart_rate(61. + n as f64, interrupted + Duration::minutes(5 * n)));
        }
        fake.rows.push(heart_rate(70., now - Duration::days(1)));
        fake.fail_next_page = true;
    }
    let err = poll(&env.ctx, &env.base, id).await.expect_err("the second page fails");
    assert_eq!(err.text(), "ow_http: Open Wearables HTTP 503");
    assert!(!env.fake().fail_next_page, "the fake never reached a second page");
    assert_eq!(env.count(HR).await?, 1, "a part of the interrupted day was stored");
    let mark = env.mark(id, "polar").await?.expect("the days before it are stored");
    assert!(mark <= interrupted, "{mark} passes the interrupted day");
    let from = covered(&env, id, "from").await?;
    assert!(
        from.is_some_and(|t| (now - Duration::days(BACKFILL_DAYS) - t).num_minutes().abs() < 5),
        "{from:?}"
    );
    assert_eq!(covered(&env, id, "to").await?, Some(mark));

    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(env.count(HR).await?, 7);
    assert_eq!(
        covered(&env, id, "from").await?,
        from,
        "the start of the first pull is kept"
    );
    assert_eq!(covered(&env, id, "to").await?, Some(synced));

    let again = poll(&env.ctx, &env.base, id).await?;
    assert_eq!(again.new, 0, "{again:?}");
    assert_eq!(env.count(HR).await?, 7, "a reading was stored twice");
    Ok(())
}

/// Open Wearables answers for days it has not fetched from the vendor yet, with nothing. Such an answer
/// moves the cursor, but it says nothing about those days.
#[tokio::test]
async fn an_empty_answer_past_the_vendors_own_sync_covers_nothing() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let synced = Utc::now() - Duration::days(3);
    only_polar(&env, json!(synced));
    let out = poll(&env.ctx, &env.base, id).await?;
    assert_eq!((out.new, out.problems.len()), (0, 0), "{out:?}");
    assert!(
        env.mark(id, "polar").await? > Some(synced),
        "positive control: the cursor moved past the vendor's sync"
    );
    assert_eq!(covered(&env, id, "to").await?, Some(synced));

    // a vendor that never said it synced: an empty answer covers nothing at all
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    only_polar(&env, Value::Null);
    poll(&env.ctx, &env.base, id).await?;
    assert!(env.mark(id, "polar").await?.is_some());
    assert_eq!(cursor_at(&env, id, &["covered", "polar"]).await?, None);
    Ok(())
}

/// The vendor's connection stood still in Open Wearables for longer than the days each poll reads again.
/// When it syncs once more, the days in between were never read after that sync: the period recorded as
/// read starts again after them instead of joining over them.
#[tokio::test]
async fn a_period_no_poll_read_after_the_vendor_came_back_is_not_joined_over() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    let stalled = Utc::now() - Duration::days(20);
    only_polar(&env, json!(stalled));
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(covered(&env, id, "to").await?, Some(stalled));
    let mark = env.mark(id, "polar").await?.expect("Polar's cursor");

    let back = Utc::now();
    env.fake().connections = json!([["polar", "active", back]]);
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(
        covered(&env, id, "from").await?,
        Some(mark - Duration::days(OVERLAP_DAYS)),
        "the days before the window were declared read"
    );
    assert_eq!(covered(&env, id, "to").await?, Some(back));
    Ok(())
}

/// The same after a shorter pause, inside the days each poll reads again: the periods meet.
#[tokio::test]
async fn a_period_read_again_after_the_vendor_came_back_is_joined() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    only_polar(&env, json!(Utc::now() - Duration::days(3)));
    poll(&env.ctx, &env.base, id).await?;
    let from = covered(&env, id, "from").await?;
    assert!(from.is_some());
    let back = Utc::now();
    env.fake().connections = json!([["polar", "active", back]]);
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(covered(&env, id, "from").await?, from);
    assert_eq!(covered(&env, id, "to").await?, Some(back));
    Ok(())
}

/// A day whose re-read failed is owed until it reads. A poll that stops before it gets to that day again
/// must still owe it.
#[tokio::test]
async fn a_poll_that_stops_early_still_owes_the_day_it_did_not_reach() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    only_polar(&env, json!(Utc::now()));
    poll(&env.ctx, &env.base, id).await?;
    let day = (Utc::now() - Duration::days(3))
        .date_naive()
        .and_time(chrono::NaiveTime::MIN)
        .and_utc();
    sqlx::query("update source set cursor = jsonb_set(cursor, '{holes}', $2) where id = $1")
        .bind(id)
        .bind(json!({"polar": [day]}))
        .execute(&env.ctx.pool)
        .await?;
    // The first day of the poll is stored, the second is refused.
    sqlx::raw_sql(
        "create sequence cursor_writes; \
         create function one_cursor_write() returns trigger language plpgsql as $$ begin \
         if nextval('cursor_writes') > 1 then raise exception 'store refused'; end if; return new; end $$; \
         create trigger one_cursor_write before update on source for each row execute function one_cursor_write();",
    )
    .execute(&env.ctx.pool)
    .await?;
    assert!(
        poll(&env.ctx, &env.base, id).await.is_err(),
        "the second day was stored"
    );
    let owed: Vec<DateTime<Utc>> = cursor_at(&env, id, &["holes", "polar"])
        .await?
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    assert_eq!(owed, [day], "the unread day is no longer owed");

    sqlx::raw_sql("drop trigger one_cursor_write on source")
        .execute(&env.ctx.pool)
        .await?;
    poll(&env.ctx, &env.base, id).await?;
    assert_eq!(cursor_at(&env, id, &["holes", "polar"]).await?, None, "the day read");
    Ok(())
}

/// The saved mark is ahead of the clock, as after the clock was set back. A day owed there is not read by
/// this poll, so it is still owed after it.
#[tokio::test]
async fn a_day_owed_past_a_clock_set_back_stays_owed() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    only_polar(&env, json!(Utc::now()));
    poll(&env.ctx, &env.base, id).await?;
    let day = (Utc::now() + Duration::days(1))
        .date_naive()
        .and_time(chrono::NaiveTime::MIN)
        .and_utc();
    sqlx::query(
        "update source set cursor = jsonb_set(jsonb_set(cursor, '{holes}', $2), '{providers,polar}', $3) where id = $1",
    )
    .bind(id)
    .bind(json!({"polar": [day]}))
    .bind(json!(day + Duration::hours(1)))
    .execute(&env.ctx.pool)
    .await?;
    poll(&env.ctx, &env.base, id).await?;
    let owed: Vec<DateTime<Utc>> = cursor_at(&env, id, &["holes", "polar"])
        .await?
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    assert_eq!(owed, [day], "the unread day is no longer owed");
    Ok(())
}

/// Polar's sync stood still for longer than its window, then the report names no vendor at all. Polar keeps
/// its health, so its alert stays open, but nothing says that its account is still connected.
#[tokio::test]
async fn an_empty_report_leaves_no_account_connected() -> anyhow::Result<()> {
    let env = Env::new().await?;
    let id = env.seed_source().await?;
    only_polar(&env, json!(Utc::now() - Duration::days(2)));
    let mut said = Vec::new();
    for named in [true, false] {
        if !named {
            env.fake().connections = json!([]);
        }
        poll(&env.ctx, &env.base, id).await?;
        let cursor = cursor_at(&env, id, &[]).await?;
        said.push(feeds(cursor.as_ref(), true, Utc::now()).first().map(|f| f.connected));
    }
    assert_eq!(said, [Some(Some(true)), Some(None)]);
    assert!(
        cursor_at(&env, id, &["connections", "polar"]).await?.is_some(),
        "its health is gone"
    );
    Ok(())
}
