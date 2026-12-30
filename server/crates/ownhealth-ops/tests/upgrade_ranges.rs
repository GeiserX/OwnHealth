//! Lab limits an old release stored, after an upgrade (issue 532), on a database release 1.0.6 wrote.
//!
//! `fixtures/upgrade/1.0.6-ranges/` is that release's own backup of a demo install that imported and
//! reviewed made-up glucose results with several reference ranges (`scripts/upgrade-fixture-ranges.sh`).
//! 1.0.6 stored the first range a source sent, whoever it was for and in whatever units, and not where a
//! row's limits came from. HEAD migrates it and re-derives it, as the first start after an upgrade does.
//!
//! pg_restore 17 comes from PATH or OWNHEALTH_PG_BINDIR, as for the backup tests.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ownhealth_core::migrate::{embedded, migrate};
use ownhealth_core::testing::TestDb;
use sqlx::PgConnection;

/// The flag, the low and the high limit of a result.
type Judged = (Option<String>, Option<f64>, Option<f64>);

/// [`Judged`] with the id its resource had.
type Named = (String, Option<String>, Option<f64>, Option<f64>);

/// Every result of the fixture's two files as it is now, by the id its resource had.
async fn results(conn: &mut PgConnection) -> anyhow::Result<BTreeMap<String, Judged>> {
    let rows: Vec<Named> = sqlx::query_as(
        "select substring(s.import_ref from '(?:imported|reviewed)-(?:two|only|first|every|range)[a-z-]*'), \
         o.interpretation, o.ref_low::float8, o.ref_high::float8 from observation o join src s on s.id = o.src_id \
         where o.status = 'current' and s.import_ref ~ '(imported|reviewed)-(two|only|first|every|range)'",
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, flag, low, high)| (id, (flag, low, high)))
        .collect())
}

fn judged(flag: &str, low: Option<f64>, high: Option<f64>) -> Judged {
    ((!flag.is_empty()).then(|| flag.to_string()), low, high)
}

#[tokio::test]
async fn limits_release_1_0_6_stored_judge_only_the_person_they_fit() -> anyhow::Result<()> {
    ownhealth_ingest_structured::register_judge();
    let dump = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/upgrade/1.0.6-ranges/db.dump");
    let mut db = TestDb::empty().await?;
    let tool = std::env::var_os("OWNHEALTH_PG_BINDIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| PathBuf::from("pg_restore"), |d| PathBuf::from(d).join("pg_restore"));
    let out = std::process::Command::new(tool)
        .args(["--no-owner", "--no-privileges", "--exit-on-error", "-d", &db.url])
        .arg(&dump)
        .output()?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    for table in ["profile_key", "secret", "user_session", "api_token"] {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table}")))
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(n, 0, "the fixture holds rows in {table}");
    }

    // what 1.0.6 left: Alex is a man, and the women's limits came first
    let before = results(&mut *db.pool.acquire().await?).await?;
    let mut expected = BTreeMap::new();
    for file in ["imported", "reviewed"] {
        expected.insert(format!("{file}-two-scales"), judged("H", Some(3.9), Some(100.0)));
        expected.insert(format!("{file}-only-women"), judged("H", None, Some(40.0)));
        expected.insert(format!("{file}-first-of-two"), judged("H", None, Some(40.0)));
        expected.insert(format!("{file}-everyone"), judged("H", Some(70.0), Some(100.0)));
    }
    expected.insert("reviewed-range-removed".into(), judged("", None, None));
    assert_eq!(before, expected, "as 1.0.6 stored them");

    migrate(&db.pool, &embedded()?).await?;
    db.pool.close().await; // no plan from before the migration is reused
    db.pool = sqlx::PgPool::connect(&db.url).await?;
    for file in ["imported", "reviewed"] {
        // kept, and judging nothing
        expected.insert(format!("{file}-two-scales"), judged("", Some(3.9), Some(100.0)));
        expected.insert(format!("{file}-only-women"), judged("", None, Some(40.0)));
        // the men's range was sent too
        expected.insert(format!("{file}-first-of-two"), judged("N", None, Some(80.0)));
    }
    // the first start after the upgrade queues the re-derivation that puts them right
    {
        let mut tx = db.pool.begin().await?;
        ownhealth_normalize::enqueue_outdated(&mut tx).await?;
        let queued: bool = sqlx::query_scalar(
            "select exists (select 1 from job j join profile p on j.payload->>'profile_id' = p.id::text \
             where p.slug = 'alex' and j.kind = 'normalize.rederive' and j.state = 'queued')",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert!(queued, "a start after the upgrade queued no re-derivation");
        tx.rollback().await?;
    }
    for pass in ["first", "second", "third"] {
        let mut tx = db.pool.begin().await?;
        ownhealth_normalize::rederive(&mut tx, None, None).await?;
        tx.commit().await?;
        let now = results(&mut *db.pool.acquire().await?).await?;
        assert_eq!(now, expected, "after the {pass} pass");
    }

    // the profile was wrong: the women's limits judge again
    let mut tx = db.pool.begin().await?;
    sqlx::query("update profile set sex_at_birth = 'female' where slug = 'alex'")
        .execute(&mut *tx)
        .await?;
    ownhealth_normalize::rederive(&mut tx, None, None).await?;
    let now = results(&mut tx).await?;
    for file in ["imported", "reviewed"] {
        for case in ["only-women", "first-of-two"] {
            let id = format!("{file}-{case}");
            assert_eq!(now.get(&id), Some(&judged("H", None, Some(40.0))), "{id} as a woman's");
        }
    }
    assert_eq!(now["reviewed-range-removed"], judged("", None, None));

    tx.commit().await?;

    let mut tx = db.pool.begin().await?;
    // a result 1.0.6 queued with the women's limits and a person accepts now is judged as a man's (issue 573)
    sqlx::query("update profile set sex_at_birth = 'male' where slug = 'alex'")
        .execute(&mut *tx)
        .await?;
    let item: uuid::Uuid = sqlx::query_scalar(
        "select id from review_item where status = 'open' and payload->'src'->>'import_ref' ~ 'reviewed-waiting'",
    )
    .fetch_one(&mut *tx)
    .await?;
    let queued: Option<String> =
        sqlx::query_scalar("select payload->'observation'->>'interpretation' from review_item where id = $1")
            .bind(item)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(queued.as_deref(), Some("H"), "as 1.0.6 queued it");
    let reviewer: uuid::Uuid = sqlx::query_scalar(
        "select u.id from app_user u join profile p on p.household_id = u.household_id where p.slug = 'alex' limit 1",
    )
    .fetch_one(&mut *tx)
    .await?;
    let row = ownhealth_core::review::accept(&mut tx, item, reviewer, None).await?[0];
    let now: Judged =
        sqlx::query_as("select interpretation, ref_low::float8, ref_high::float8 from observation where id = $1")
            .bind(row)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(now, judged("N", None, Some(80.0)));
    Ok(())
}
