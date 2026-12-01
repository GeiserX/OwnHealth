//! Migration 1110 (family history) on a 0.3.0 database: the 0.3.0 schema with the 0.3.0 demo seed,
//! then the v0.3 migrations, then the family demo rows. Every profile's state_hash stays the same at
//! each step: nothing of the family history enters the hashed state body.

use std::collections::{BTreeMap, HashMap};

use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{DemoContext, as_of, create_rivera_family};
use ownhealth_core::migrate::{embedded, migrate};
use ownhealth_core::testing::TestDb;
use sqlx::PgConnection;
use uuid::Uuid;

/// The last migration 0.3.0 shipped.
const V030: i32 = 1052;

/// Later migrations the seed's code writes to: 1310 the `effective_precision`, `effective_date` and
/// `effective_offset_minutes` that `observations::insert` writes for every seeded observation.
const SEED_NEEDS: &[i32] = &[1310];

async fn hashes(
    conn: &mut PgConnection,
    profiles: &BTreeMap<String, Uuid>,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (slug, id) in profiles {
        let body = ownhealth_rules::build_state(&mut *conn, *id, as_of(), None).await?;
        out.insert(
            slug.clone(),
            body["state_hash"].as_str().unwrap_or_default().to_string(),
        );
    }
    Ok(out)
}

#[tokio::test]
async fn a_030_database_migrates_and_gains_relatives_with_every_state_hash_kept() -> anyhow::Result<()> {
    let mut db = TestDb::empty().await?;
    let all = embedded()?;
    let old: Vec<_> = all
        .iter()
        .filter(|m| m.version <= V030 || SEED_NEEDS.contains(&m.version))
        .cloned()
        .collect();
    assert!(old.len() < all.len(), "1110 is not among the 0.3.0 files");
    migrate(&db.pool, &old).await?;
    let dir = tempfile::tempdir()?;
    let settings = db.settings(dir.path())?;
    // 0.3.0 had no profile keys: its files are in the plain layout
    let blobs = BlobStore::new(settings.blobs_path())?;
    let mut tx = db.pool.begin().await?;
    let family = create_rivera_family(&mut tx, "Rivera (0.3.0)").await?;
    let mut ctx = DemoContext {
        settings,
        blobs,
        family,
        as_of: as_of(),
        documents: HashMap::new(),
        src_ids: HashMap::new(),
    };
    ownhealth_ops::seed_base(&mut tx, &mut ctx).await?;
    tx.commit().await?;
    let profiles: BTreeMap<String, Uuid> = ctx.family.profiles.clone().into_iter().collect();
    let mut c = db.pool.acquire().await?;
    let before = hashes(&mut c, &profiles).await?;
    assert_eq!(before.len(), 4);
    assert!(before.values().all(|h| h.starts_with("sha256:")), "{before:?}");
    drop(c);

    let applied = migrate(&db.pool, &all).await?;
    assert!(applied.contains(&1110), "{applied:?}");
    // The server restarts after a migration. A connection from before it holds plans for the old
    // medication_statement row type (1100 adds columns), and Postgres refuses to reuse them ("cached
    // plan must not change result type"), so everything after the upgrade uses new connections.
    db.pool.close().await;
    db.pool = sqlx::PgPool::connect(&db.url).await?;
    let mut c = db.pool.acquire().await?;
    assert_eq!(
        hashes(&mut c, &profiles).await?,
        before,
        "the migration moved a state_hash"
    );

    let mut tx = db.pool.begin().await?;
    ownhealth_ops::seed_family(&mut tx, &mut ctx).await?;
    tx.commit().await?;
    let n: i64 = sqlx::query_scalar("select count(*) from family_member")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(n, 7);
    assert_eq!(
        hashes(&mut c, &profiles).await?,
        before,
        "family rows moved a state_hash"
    );
    Ok(())
}

#[tokio::test]
async fn family_medical_history_migration_keeps_existing_versions_and_years() -> anyhow::Result<()> {
    use ownhealth_core::family::{self, DatePrecision};
    use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};

    let db = TestDb::empty().await?;
    let all = embedded()?;
    let old: Vec<_> = all.iter().filter(|m| m.version < 1381).cloned().collect();
    migrate(&db.pool, &old).await?;
    let mut c = db.pool.acquire().await?;
    let demo = create_rivera_family(&mut c, "Valegrove migration").await?;
    let pid = demo.profile("alex");
    let src = ensure_src(&mut c, &SrcRef::New(SrcIn::manual(None)), Some(pid)).await?;
    let fhir = serde_json::json!({
        "resourceType": "FamilyMemberHistory",
        "status": "completed",
        "bornDate": "1847",
        "deceasedAge": {"value": 61, "unit": "a", "code": "a", "system": "http://unitsofmeasure.org"}
    });
    let id: Uuid = sqlx::query_scalar(
        "insert into family_member (profile_id, relationship, born_year, deceased, death_age, src_id, fhir)
         values ($1, 'PGRFTH', 1847, true, 61, $2, $3) returning id",
    )
    .bind(pid)
    .bind(&src)
    .bind(&fhir)
    .fetch_one(&mut *c)
    .await?;
    drop(c);
    migrate(&db.pool, &all).await?;
    let mut c = db.pool.acquire().await?;
    let row = family::get(&mut c, id).await?.expect("same version after migration");
    assert_eq!(row.born_year, Some(1847));
    assert_eq!(row.born_date.as_deref(), Some("1847"));
    assert_eq!(row.born_precision, Some(DatePrecision::Year));
    assert_eq!(row.death_age, Some(61));
    assert_eq!(row.src_id, src);
    assert_eq!(row.status, "current");
    assert!(row.ancestor_id.is_some());
    let after: serde_json::Value = sqlx::query_scalar(
        "select r.received_fhir from family_member m join family_ancestor a on a.id = m.ancestor_id
         join family_ancestor_revision r on r.id = a.revision_id where m.id = $1",
    )
    .bind(id)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(after, fhir);
    Ok(())
}
