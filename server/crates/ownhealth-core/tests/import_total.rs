//! Who may read the breakdown of an import (issue 631): a reader who manages a profile and may open every file of the
//! household with their own rights. All data is made up.

mod common;

use common::*;
use ownhealth_core::access::*;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::import_total::opens_every_file;
use ownhealth_core::observations::{CATEGORIES, category_scope};
use ownhealth_core::testing::TestDb;
use sqlx::PgConnection;
use uuid::Uuid;

/// Every scope but these.
fn without(left_out: &[&str]) -> Scopes {
    all_scopes()
        .into_iter()
        .filter(|scope| !left_out.contains(&scope.as_str()))
        .collect()
}

async fn breakdown(conn: &mut PgConnection, principal: &Principal) -> anyhow::Result<bool> {
    let perms = accessible_profiles(&mut *conn, principal).await?;
    Ok(opens_every_file(conn, &perms).await?)
}

/// The family with every right on every profile for Alex, and Alex in the app.
async fn alex_opens_everything(conn: &mut PgConnection) -> anyhow::Result<(Family, Principal)> {
    let family = create_rivera_family(&mut *conn, "Rivera (import total)").await?;
    let alex = Principal::session(family.user("alex"), family.household_id);
    assert!(
        !breakdown(&mut *conn, &alex).await?,
        "the family's own grants do not open every file"
    );
    for (slug, role) in [("sam", "viewer"), ("carmen", "caregiver")] {
        grant(&mut *conn, &family, slug, role, &all_scopes()).await?;
    }
    assert!(breakdown(&mut *conn, &alex).await?);
    Ok((family, alex))
}

async fn grant(conn: &mut PgConnection, family: &Family, slug: &str, role: &str, scopes: &Scopes) -> R {
    let (alex, profile) = (family.user("alex"), family.profile(slug));
    Ok(set_grant(conn, alex, profile, role, Some(scopes), None, None).await?)
}

#[tokio::test]
async fn every_file_of_every_profile_must_open() -> R {
    let db = TestDb::new().await?;
    let mut conn = db.pool.acquire().await?;
    let (family, alex) = alex_opens_everything(&mut conn).await?;
    for (left_out, expected) in [
        ("read:records", false),
        ("read:labs", false),
        ("read:vitals", false),
        ("read:wearables", false),
        ("read:sensitive", false),
        // these imports compare nothing with a genome file, and no file needs the last one
        ("read:genome", true),
        ("write:propose", true),
    ] {
        grant(&mut conn, &family, "carmen", "caregiver", &without(&[left_out])).await?;
        assert_eq!(breakdown(&mut conn, &alex).await?, expected, "without {left_out}");
    }
    let locked = scope_set(["read:wearables"]);
    set_locks(&mut conn, family.profile("carmen"), &locked).await?;
    assert!(!breakdown(&mut conn, &alex).await?, "a category that the profile locks");
    set_locks(&mut conn, family.profile("carmen"), &Scopes::new()).await?;
    assert!(breakdown(&mut conn, &alex).await?);
    // a profile that Alex does not reach at all, and another household, which plays no part
    create_rivera_family(&mut conn, "Strangers").await?;
    assert!(breakdown(&mut conn, &alex).await?);
    revoke_grant(&mut conn, family.user("alex"), family.profile("lucia")).await?;
    assert!(!breakdown(&mut conn, &alex).await?, "a profile without a grant");
    Ok(())
}

/// Every category a result can have, also one that is added later: without the right to it on one profile, a reader
/// gets the total alone.
#[tokio::test]
async fn every_category_of_a_result_must_be_open() -> R {
    let db = TestDb::new().await?;
    let mut conn = db.pool.acquire().await?;
    let (family, alex) = alex_opens_everything(&mut conn).await?;
    let mut told = Vec::new();
    for category in CATEGORIES {
        let rest = without(&[category_scope(category)]);
        grant(&mut conn, &family, "carmen", "caregiver", &rest).await?;
        if breakdown(&mut conn, &alex).await? {
            told.push(category);
        }
    }
    assert!(told.is_empty(), "the breakdown shows without the right to {told:?}");
    Ok(())
}

#[tokio::test]
async fn a_reader_who_manages_no_profile_reads_the_total() -> R {
    let db = TestDb::new().await?;
    let mut conn = db.pool.acquire().await?;
    let (family, alex) = alex_opens_everything(&mut conn).await?;
    for slug in ["alex", "lucia"] {
        assert!(breakdown(&mut conn, &alex).await?);
        grant(&mut conn, &family, slug, "viewer", &all_scopes()).await?;
    }
    assert!(!breakdown(&mut conn, &alex).await?);
    Ok(())
}

#[tokio::test]
async fn emergency_access_does_not_count() -> R {
    let db = TestDb::new().await?;
    let mut conn = db.pool.acquire().await?;
    let (family, alex) = alex_opens_everything(&mut conn).await?;
    sqlx::query(
        "update profile_grant set break_glass = true, expires_at = now() + interval '14 days' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(family.user("alex"))
    .bind(family.profile("carmen"))
    .execute(&mut *conn)
    .await?;
    assert!(!breakdown(&mut conn, &alex).await?);
    Ok(())
}

/// A token counts by what it may open, whatever its person may.
#[tokio::test]
async fn a_token_counts_by_its_own_profiles_and_scopes() -> R {
    let db = TestDb::new().await?;
    let mut conn = db.pool.acquire().await?;
    let (family, alex) = alex_opens_everything(&mut conn).await?;
    let every: std::collections::BTreeSet<Uuid> = family.profiles.values().copied().collect();
    let token = |scopes: Scopes, profiles: std::collections::BTreeSet<Uuid>| Principal {
        kind: PrincipalKind::Token,
        token_id: Some(Uuid::new_v4()),
        scopes,
        profile_ids: Some(profiles),
        ..alex.clone()
    };
    assert!(breakdown(&mut conn, &token(all_scopes(), every.clone())).await?);
    for scope in [
        "read:records",
        "read:labs",
        "read:vitals",
        "read:wearables",
        "read:sensitive",
    ] {
        let narrow = token(without(&[scope]), every.clone());
        assert!(!breakdown(&mut conn, &narrow).await?, "a token without {scope}");
    }
    let mut some = every;
    some.remove(&family.profile("carmen"));
    assert!(
        !breakdown(&mut conn, &token(all_scopes(), some)).await?,
        "a token without a profile"
    );
    Ok(())
}
