//! A version of a record is closed to a reader of no sensitive records when it, or any later version, has a sensitive
//! label. A label that was taken off again leaves the versions after it open. All data is made up.

mod common;

use chrono::{DateTime, Utc};
use common::*;
use ownhealth_core::access::*;
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::observations::*;
use ownhealth_core::provenance::SrcRef;
use ownhealth_core::records::{
    RecordIn, RecordOptions, add_record, get_record_for_profile, list_record_versions, list_records, supersede_record,
};
use ownhealth_core::testing::TestDb;
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

/// Give the versions, oldest first, these labels, the days 1, 2, 3 ... June 2026, and their place in the chain.
async fn stamp(conn: &mut PgConnection, table: &str, chain: &[(Uuid, &[&str])]) -> R {
    let mut sql = format!("alter table {table} disable trigger user;");
    for (i, (id, labels)) in chain.iter().enumerate() {
        let left = if i + 1 < chain.len() {
            format!("'2026-06-{:02}T12:00:00Z'", i + 2)
        } else {
            "null".into()
        };
        sql.push_str(&format!(
            "update {table} set sensitivity = '{{{}}}', recorded_at = '2026-06-{:02}T12:00:00Z', superseded_at = {left} \
             where id = '{id}';",
            labels.join(","),
            i + 1
        ));
    }
    sql.push_str(&format!("alter table {table} enable trigger user;"));
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(conn).await?;
    Ok(())
}

async fn results(conn: &mut PgConnection, profile: Uuid, name: &str, labels: &[&[&str]]) -> anyhow::Result<Vec<Uuid>> {
    let mut ids: Vec<Uuid> = Vec::new();
    for i in 0..labels.len() {
        let mut row = obs(profile, &format!("{}", 60 + i));
        row.printed_name = name.into();
        row.alias_group = name.into();
        row.effective_at = "2026-05-01T10:00:00Z".parse()?;
        let src = SrcRef::New(manual_src());
        ids.push(match ids.last() {
            None => {
                commit_observation(conn, &row, &src, CommitOptions::new("person"))
                    .await?
                    .id
            }
            Some(old) => {
                supersede_observation(conn, *old, &row, &src, "person", "synthetic", None)
                    .await?
                    .id
            }
        });
    }
    let chain: Vec<(Uuid, &[&str])> = ids.iter().copied().zip(labels.iter().copied()).collect();
    stamp(conn, "observation", &chain).await?;
    Ok(ids)
}

async fn conditions(conn: &mut PgConnection, profile: Uuid, labels: &[&[&str]]) -> anyhow::Result<Vec<Uuid>> {
    let mut ids: Vec<Uuid> = Vec::new();
    for i in 0..labels.len() {
        let row = json!({"profile_id": profile, "text": format!("Synthetic condition {i}")});
        let row = RecordIn::from_json("condition", row)?;
        let src = SrcRef::New(manual_src());
        ids.push(match ids.last() {
            None => add_record(conn, &row, &src, RecordOptions::new("person")).await?.id,
            Some(old) => {
                supersede_record(conn, *old, &row, &src, "person", "synthetic")
                    .await?
                    .id
            }
        });
    }
    let chain: Vec<(Uuid, &[&str])> = ids.iter().copied().zip(labels.iter().copied()).collect();
    stamp(conn, "condition", &chain).await?;
    Ok(ids)
}

/// Alex, who reads everything of the own profile, and the same grant without `read:sensitive`.
async fn readers(conn: &mut PgConnection) -> anyhow::Result<(Permission, Permission)> {
    let f = family(conn).await?;
    let alex = Principal::session(f.user("alex"), f.household_id);
    let full = effective_permission(conn, &alex, f.profile("alex")).await?;
    let mut narrow = full.clone();
    narrow.scopes.remove("read:sensitive");
    assert!(full.may_read_sensitive("read:labs") && !narrow.may_read_sensitive("read:labs"));
    Ok((full, narrow))
}

fn day(day: u32) -> anyhow::Result<Option<DateTime<Utc>>> {
    Ok(Some(format!("2026-06-{day:02}T18:00:00Z").parse()?))
}

/// The label came with the third of five versions and was taken off with the fourth.
const TAKEN_OFF: [&[&str]; 5] = [&[], &[], &["mental_health"], &[], &[]];

#[tokio::test]
async fn a_result_labelled_later_is_closed_until_the_label_was_taken_off() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let (full, narrow) = readers(&mut c).await?;
    let ids = results(&mut c, full.profile.id, "synthetic-a", &TAKEN_OFF).await?;
    for (perm, open) in [(&full, &ids[..]), (&narrow, &ids[3..])] {
        let mut newest_first = open.to_vec();
        newest_first.reverse();
        let rows = list_observation_versions(&mut c, perm, None, VersionView::All).await?;
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), newest_first);
    }
    // each earlier day shows the version of that day, or nothing
    for (i, id) in ids.iter().enumerate() {
        let at = day(u32::try_from(i)? + 1)?;
        for (perm, open) in [(&full, true), (&narrow, i >= 3)] {
            let want: Vec<Uuid> = if open { vec![*id] } else { Vec::new() };
            let rows = list_observation_versions(&mut c, perm, at, VersionView::Current).await?;
            assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), want, "version {}", i + 1);
            let query = ObservationQuery {
                as_of: at,
                exclude_sensitive: !perm.may_read_sensitive("read:labs"),
                ..Default::default()
            };
            let rows = list_observations(&mut c, full.profile.id, &query).await?;
            assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), want, "version {}", i + 1);
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_clinical_record_labelled_later_is_closed_until_the_label_was_taken_off() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let (full, _) = readers(&mut c).await?;
    let profile = full.profile.id;
    let ids = conditions(&mut c, profile, &TAKEN_OFF).await?;
    let all = async |c: &mut PgConnection, sensitive: bool| -> anyhow::Result<Vec<String>> {
        let rows = list_record_versions(c, "condition", profile, None, sensitive, VersionView::All).await?;
        Ok(rows
            .iter()
            .filter_map(|r| r["id"].as_str().map(str::to_string))
            .collect())
    };
    let mut newest_first: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    newest_first.reverse();
    assert_eq!(all(&mut c, true).await?, newest_first);
    assert_eq!(all(&mut c, false).await?, newest_first[..2]);
    for (i, id) in ids.iter().enumerate() {
        for (sensitive, open) in [(true, true), (false, i >= 3)] {
            let one = get_record_for_profile(&mut c, "condition", *id, profile, sensitive).await?;
            assert_eq!(one.is_some(), open, "version {}", i + 1);
            let at = day(u32::try_from(i)? + 1)?;
            let then = list_records(&mut c, "condition", profile, at, sensitive).await?;
            assert_eq!(then.len(), usize::from(open), "version {}", i + 1);
        }
    }
    Ok(())
}

/// A row left out for its later version does not make a limited read shorter.
#[tokio::test]
async fn a_limit_counts_the_results_that_are_shown() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let (full, _) = readers(&mut c).await?;
    let profile = full.profile.id;
    for i in 0..6 {
        let labels: [&[&str]; 2] = if i % 2 == 0 {
            [&[], &["mental_health"]]
        } else {
            [&[], &[]]
        };
        results(&mut c, profile, &format!("synthetic-{i}"), &labels).await?;
    }
    let mut query = ObservationQuery {
        as_of: day(1)?,
        limit: Some(3),
        ..Default::default()
    };
    assert_eq!(list_observations(&mut c, profile, &query).await?.len(), 3);
    query.exclude_sensitive = true;
    let mut shown: Vec<String> = list_observations(&mut c, profile, &query)
        .await?
        .into_iter()
        .map(|r| r.alias_group)
        .collect();
    shown.sort();
    assert_eq!(shown, ["synthetic-1", "synthetic-3", "synthetic-5"]);
    Ok(())
}
