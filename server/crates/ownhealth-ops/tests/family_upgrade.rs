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

/// Later migrations the seed's code reads or writes: 1310 the `effective_precision`,
/// `effective_date` and `effective_offset_minutes` that `observations::insert` writes for every
/// seeded observation, 1770 `analyte_alias.profile_id` that `ownhealth_normalize::judge` reads
/// while seeding labs, and 1803 its `ref_basis` and 1804 its `source_fhir`, and 1872 the `schedule`
/// that `records::add_record` names for every medicine.
const SEED_NEEDS: &[i32] = &[1310, 1770, 1803, 1804, 1872];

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
    assert!(row.ancestor_id.is_none());
    let after: serde_json::Value = sqlx::query_scalar("select fhir from family_member where id = $1")
        .bind(id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(after, fhir);
    Ok(())
}

/// The migrations this release adds on top of a database at 1391, the last one 1.0.x shipped.
const RELEASE_MIGRATIONS: [i32; 3] = [1381, 1382, 1384];

/// A database at migration 1391 holding a relative imported from a FHIR file, written as v1.0.4
/// writes it (tagged as shared or not, it is the profile's own relative). After the upgrade, the
/// same file again is a duplicate, a changed copy from the same issuer waits for a person and names
/// that relative, and approving it replaces the relative on the profile. Nothing becomes shared:
/// no shared relative, no revision.
#[tokio::test]
async fn a_relative_imported_before_the_upgrade_stays_local_and_matches_later_copies() -> anyhow::Result<()> {
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::provenance::{SrcIn, create_src};
    use ownhealth_core::review::{self, ItemQuery};
    use ownhealth_ingest_structured::fhir;
    use serde_json::{Value, json};

    ownhealth_ingest_structured::register();
    let db = TestDb::empty().await?;
    let all = embedded()?;
    let released: Vec<_> = all
        .iter()
        .filter(|m| m.version <= 1391 && !RELEASE_MIGRATIONS.contains(&m.version))
        .cloned()
        .collect();
    assert_eq!(released.last().map(|m| m.version), Some(1391));
    migrate(&db.pool, &released).await?;

    let mut tx = db.pool.begin().await?;
    let household = create_rivera_family(&mut tx, "Synthetic upgrade family").await?;
    let alex = household.profile("alex");
    let profile = ownhealth_core::access::get_profile(&mut tx, alex).await?.expect("Alex");
    let relative = |died: &str| {
        json!({
            "resourceType": "FamilyMemberHistory", "id": "synthetic-upgrade-relative", "status": "completed",
            "patient": {"reference": "Patient/alex-rivera"}, "deceasedDate": died,
            "relationship": {"coding": [{"system": ownhealth_core::family::ROLE_CODE, "code": "GGRFTH"}]},
            "meta": {"tag": [{"system": ownhealth_core::family::ancestors::FHIR_TAG, "code": "shared"}]}
        })
    };
    let bundle = |died: &str| {
        json!({"resourceType": "Bundle", "type": "collection", "entry": [
            {"resource": {"resourceType": "Patient", "id": "alex-rivera",
                "name": [{"text": profile.display_name}], "birthDate": profile.birth_date,
                "identifier": [{"system": "urn:synthetic-upgrade-issuer", "value": "synthetic-alex"}]}},
            {"resource": relative(died)}
        ]})
    };
    let read = |died: &str| fhir::read(&serde_json::to_vec(&bundle(died)).expect("json"), false);
    let document = async |tx: &mut sqlx::PgConnection, seed: u8| -> anyhow::Result<Uuid> {
        let sha = format!("{seed:02x}").repeat(32);
        Ok(create_document(
            tx,
            &NewDocument::upload(household.household_id, Some(alex), &sha, "application/fhir+json", 64),
        )
        .await?
        .id)
    };

    // What v1.0.4 stored for the first file: the document's issuer, the source and the relative.
    let legacy = document(&mut tx, 1).await?;
    sqlx::query(
        "update document set flags = flags || jsonb_build_object('fhir_issuer', cast($1 as text)) where id = $2",
    )
    .bind(fhir::issuer_key(&read("1951")?.entries))
    .bind(legacy)
    .execute(&mut *tx)
    .await?;
    let src = create_src(
        &mut tx,
        &SrcIn {
            profile_id: Some(alex),
            document_id: Some(legacy),
            import_ref: Some("legacy-file/FamilyMemberHistory/synthetic-upgrade-relative".into()),
            ..SrcIn::new("fhir_import")
        },
    )
    .await?;
    let row: Uuid = sqlx::query_scalar(
        "insert into family_member (profile_id, relationship, deceased, src_id, fhir)
         values ($1, 'GGRFTH', true, $2, $3) returning id",
    )
    .bind(alex)
    .bind(&src)
    .bind(relative("1951"))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let applied = migrate(&db.pool, &all).await?;
    // A later release may add migrations above 1391; up to 1391, the upgrade applies exactly these.
    let up_to_1391: Vec<_> = applied.iter().copied().filter(|v| *v <= 1391).collect();
    assert_eq!(up_to_1391, RELEASE_MIGRATIONS);

    let mut tx = db.pool.begin().await?;
    let shared = async |tx: &mut sqlx::PgConnection| -> anyhow::Result<(i64, i64, i64)> {
        Ok(sqlx::query_as(
            "select (select count(*) from family_ancestor), (select count(*) from family_ancestor_revision),
                    (select count(*) from family_member where ancestor_id is not null)",
        )
        .fetch_one(tx)
        .await?)
    };
    // Each upload below locks Alex's profile and its import of relatives takes the household's
    // history head in the same transaction: take the head first, as the import's entry points do.
    ownhealth_core::family::shared::lock_history(&mut tx, household.household_id).await?;
    let same = document(&mut tx, 2).await?;
    let (repeat, _) = fhir::import_read(&mut tx, &read("1951")?, &profile, same, "same-file", "FHIR").await?;
    assert_eq!(
        (repeat.accepted, repeat.queued, repeat.reasons.get("duplicate")),
        (0, 0, Some(&1)),
        "{repeat:?}"
    );

    let changed = document(&mut tx, 3).await?;
    let (update, _) = fhir::import_read(&mut tx, &read("1960")?, &profile, changed, "changed-file", "FHIR").await?;
    assert_eq!((update.accepted, update.queued), (0, 1), "{update:?}");
    let items = review::list_items(
        &mut tx,
        &ItemQuery {
            document_id: Some(changed),
            ..ItemQuery::default()
        },
    )
    .await?;
    let [item] = items.as_slice() else {
        anyhow::bail!("expected one held relative, got {items:?}");
    };
    assert_eq!(
        item.payload["supersedes"],
        json!(row),
        "the changed copy names the legacy relative"
    );
    let accepted = review::accept(&mut tx, item.id, household.user("alex"), None).await?;
    let [replacement] = accepted.as_slice() else {
        anyhow::bail!("expected one relative, got {accepted:?}");
    };
    let (status, profile_id, current, ancestor, died): (String, Uuid, String, Option<Uuid>, Value) = sqlx::query_as(
        "select old.status, new.profile_id, new.status, new.ancestor_id, new.fhir->'deceasedDate'
         from family_member old, family_member new where old.id = $1 and new.id = $2",
    )
    .bind(row)
    .bind(replacement)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(
        (status.as_str(), profile_id, current.as_str(), ancestor, died),
        ("superseded", alex, "current", None, json!("1960")),
        "the approved copy replaces the legacy relative on Alex's profile"
    );
    assert_eq!(shared(&mut tx).await?, (0, 0, 0), "nothing became shared");
    Ok(())
}

/// A shared relative written before 1394 with two conditions coded X and a third whose own code is
/// the literal `X#2` keeps all three after the backfill turns its revision into authored values: the
/// second X's unit never takes the third's slot (#305 review, finding 12).
#[tokio::test]
async fn a_shared_relative_keeps_every_condition_through_the_1394_backfill() -> anyhow::Result<()> {
    use ownhealth_core::family::{resolve::Unit, shared};
    use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};
    use serde_json::json;

    let db = TestDb::empty().await?;
    let all = embedded()?;
    let old: Vec<_> = all.iter().filter(|m| m.version < 1394).cloned().collect();
    migrate(&db.pool, &old).await?;
    let mut c = db.pool.acquire().await?;
    let demo = create_rivera_family(&mut c, "Synthetic slot family").await?;
    let alex = demo.profile("alex");
    let src = ensure_src(&mut c, &SrcRef::New(SrcIn::manual(None)), Some(alex)).await?;
    let ancestor: Uuid =
        sqlx::query_scalar("insert into family_ancestor (household_id, created_by) values ($1, $2) returning id")
            .bind(demo.household_id)
            .bind(demo.user("alex"))
            .fetch_one(&mut *c)
            .await?;
    let condition = |text: &str, code: &str| json!({"kind": "cancer", "text": text, "code_system": "synthetic", "code": code, "onset_approx": false});
    let facts = json!({
        "display_name": "Synthetic grandmother",
        "conditions": [condition("first", "X"), condition("second", "X"), condition("third", "X#2")],
        "sensitivity": [],
    });
    let revision: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_revision (ancestor_id, facts, changed_by, src_id) values ($1, $2, $3, $4)
         returning id",
    )
    .bind(ancestor)
    .bind(&facts)
    .bind(demo.user("alex"))
    .bind(&src)
    .fetch_one(&mut *c)
    .await?;
    sqlx::query("update family_ancestor set revision_id = $1 where id = $2")
        .bind(revision)
        .bind(ancestor)
        .execute(&mut *c)
        .await?;
    sqlx::query(
        "insert into family_member (profile_id, relationship, deceased, src_id, ancestor_id, fhir)
         values ($1, 'MGRMTH', true, $2, $3, $4)",
    )
    .bind(alex)
    .bind(&src)
    .bind(ancestor)
    .bind(json!({"resourceType": "FamilyMemberHistory", "status": "completed"}))
    .execute(&mut *c)
    .await?;
    drop(c);

    migrate(&db.pool, &all).await?;
    let mut c = db.pool.acquire().await?;
    let mut resolved = shared::current(&mut c, &[ancestor]).await?;
    let (now, _) = resolved.remove(&ancestor).expect("the shared relative");
    let mut texts: Vec<String> = now
        .facts
        .iter()
        .filter(|(u, _)| matches!(u, Unit::Condition(_)))
        .filter_map(|(_, v)| v.get("text").and_then(serde_json::Value::as_str).map(String::from))
        .collect();
    texts.sort();
    assert_eq!(texts, ["first", "second", "third"], "{:?}", now.facts);
    Ok(())
}

/// The backfill's `oh_condition_slot` and the resolver's `condition_slot` give one string for every
/// condition, and two different (system, code) tuples never share a slot, even when a `|`, `#` or `\`
/// sits inside a part (#305 review round 2, finding 14).
#[tokio::test]
async fn the_backfill_and_the_resolver_give_each_condition_one_slot() -> anyhow::Result<()> {
    use ownhealth_core::family::FamilyCondition;
    use ownhealth_core::family::resolve::condition_slot;

    let db = TestDb::empty().await?;
    migrate(&db.pool, &embedded()?).await?;
    let coded = |system: &str, code: &str| FamilyCondition {
        kind: "cancer".into(),
        code_system: Some(system.into()),
        code: Some(code.into()),
        ..FamilyCondition::default()
    };
    let text = |text: &str| FamilyCondition {
        kind: "other".into(),
        text: Some(text.into()),
        ..FamilyCondition::default()
    };
    let cases = [
        coded("a|b", "c"),
        coded("a", "b|c"),
        coded("x", "X#2"),
        coded("x\\", "|y"),
        coded("x", "\\|y"),
        text("  Breast\u{a0}\u{2003}CANCER\t"),
        text("Cáncer De  Mama"),
        text("a|b#2"),
        text("\u{3000}\u{85}"),
        FamilyCondition {
            kind: "stroke".into(),
            ..FamilyCondition::default()
        },
    ];
    let mut c = db.pool.acquire().await?;
    let mut slots = Vec::new();
    for case in &cases {
        let sql: String = sqlx::query_scalar("select oh_condition_slot($1)")
            .bind(serde_json::to_value(case)?)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(sql, condition_slot(case), "{case:?}");
        slots.push(sql);
    }
    assert_ne!(slots[0], slots[1], "(a|b, c) and (a, b|c) are different conditions");
    assert_ne!(slots[3], slots[4], "(x\\, |y) and (x, \\|y) are different conditions");
    assert_eq!(slots[5], "text:breast cancer");
    assert_eq!(slots[8], "kind:other", "white space alone is no text");
    Ok(())
}
