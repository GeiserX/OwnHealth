//! What became of the record behind a citation. Made-up values only.

mod common;

use std::collections::HashMap;

use common::*;
use ownhealth_core::citation_state::{SourceState, source_states};
use ownhealth_core::observations::{
    CommitOptions, Committed, commit_observation, retract_observation, supersede_observation,
};
use ownhealth_core::provenance::create_src;
use ownhealth_core::testing::TestDb;
use sqlx::PgConnection;
use uuid::Uuid;

async fn add(conn: &mut PgConnection, profile: Uuid, value: &str) -> anyhow::Result<Committed> {
    let row = obs_with(profile, value, "glucose", "2345-7", "2026-09-14");
    Ok(commit_observation(conn, &row, &manual_src().into(), CommitOptions::new("person")).await?)
}

async fn correct(conn: &mut PgConnection, profile: Uuid, old: Uuid, value: &str) -> anyhow::Result<Committed> {
    let row = obs_with(profile, value, "glucose", "2345-7", "2026-09-14");
    Ok(supersede_observation(conn, old, &row, &manual_src().into(), "person", "typing error", None).await?)
}

fn corrected(by: &str) -> SourceState {
    SourceState::Corrected { by: vec![by.into()] }
}

#[tokio::test]
async fn a_correction_changes_only_the_citations_of_that_record() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let first = add(&mut c, p, "95").await?;
    let other = add(&mut c, p, "101").await?;
    let withdrawn = add(&mut c, p, "950").await?;
    let page = create_src(&mut c, &manual_src()).await?;
    let ids = [
        first.src_id.as_str(),
        &other.src_id,
        &withdrawn.src_id,
        &page,
        "src_unknown",
        "not an id",
    ];

    let before = source_states(&mut c, &ids).await?;
    assert_eq!(
        before,
        HashMap::from([
            (first.src_id.clone(), SourceState::Unchanged),
            (other.src_id.clone(), SourceState::Unchanged),
            (withdrawn.src_id.clone(), SourceState::Unchanged),
            (page.clone(), SourceState::NoRecord),
        ])
    );

    let second = correct(&mut c, p, first.id, "96").await?;
    retract_observation(&mut c, withdrawn.id, "entered in error").await?;
    let after = source_states(&mut c, &ids).await?;
    assert_eq!(
        after,
        HashMap::from([
            (first.src_id.clone(), corrected(&second.src_id)),
            (other.src_id.clone(), SourceState::Unchanged),
            (withdrawn.src_id.clone(), SourceState::Withdrawn { by: vec![] }),
            (page.clone(), SourceState::NoRecord),
        ])
    );
    assert!(source_states(&mut c, &[]).await?.is_empty());
    Ok(())
}

/// Every older version points to the one in use, not to the next one, and a withdrawal at the end of
/// the chain reaches them all.
#[tokio::test]
async fn a_chain_of_corrections_ends_at_the_version_in_use() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let first = add(&mut c, p, "95").await?;
    let second = correct(&mut c, p, first.id, "96").await?;
    let third = correct(&mut c, p, second.id, "97").await?;
    let ids = [first.src_id.as_str(), &second.src_id, &third.src_id];

    let states = source_states(&mut c, &ids).await?;
    assert_eq!(states[&first.src_id], corrected(&third.src_id));
    assert_eq!(states[&second.src_id], corrected(&third.src_id));
    assert_eq!(states[&third.src_id], SourceState::Unchanged);

    retract_observation(&mut c, third.id, "wrong person").await?;
    let states = source_states(&mut c, &ids).await?;
    let newest = SourceState::Withdrawn {
        by: vec![third.src_id.clone()],
    };
    assert_eq!(states[&first.src_id], newest);
    assert_eq!(states[&second.src_id], newest);
    assert_eq!(states[&third.src_id], SourceState::Withdrawn { by: vec![] });
    Ok(())
}
