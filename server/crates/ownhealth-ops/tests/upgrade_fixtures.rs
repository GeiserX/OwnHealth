//! The upgrade exit: databases that the released images actually wrote, migrated with HEAD.
//!
//! `fixtures/upgrade/<version>/` is that release's own `ownhealth backup` of a fresh demo install
//! (`scripts/upgrade-fixtures.sh`): the synthetic Rivera family, nothing else. 0.1.1 also covers
//! 0.1.0, which ships the same migrations. Each fixture is restored into an empty database with the
//! old schema, migrated with every HEAD migration, and checked against itself only, because each demo
//! seed draws random src ids and two fixtures never share a hash:
//!
//! - every profile's HEAD hash for a backup (`ownhealth_rules::backup_hash`), at the manifest's
//!   `as_of`, equals the fixture's `golden.json` (recorded with 1.0's rule pack; a mismatch prints the hashes HEAD gave);
//! - for 0.4.0, the state_hash its own backup recorded equals the HEAD hash too (no pack bump in 1.0).
//!   0.1.1, 0.2.0 and 0.3.0 recorded their hashes with rule pack 0.1.0 (`rules_version` in their
//!   manifests), and pack 0.2.0 in 0.4.0 moved every hash once, on purpose
//!   (docs/v0.3-exit-criteria.md, "Upgrade from 0.3.0"). So those three are pinned to a golden
//!   recorded at HEAD, and `ownhealth verify-restore` of those backups with HEAD reports the pack
//!   change as `"ok": false` while its tables and blobs match;
//! - the truth rows (every lifecycle-guarded clinical table, `src` and `document`) are the same before
//!   and after the migration, on the columns the old release had;
//! - every blob a row references is in the fixture and still hashes to its name, and the migration
//!   adds or drops no reference;
//! - the fixture holds no install secret: the token, session, OAuth and secret tables are empty.
//!
//! pg_restore 17 comes from PATH or OWNHEALTH_PG_BINDIR, as for the backup tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ownhealth_core::migrate::{embedded, migrate};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

/// Tables that hold a credential, a session or a token of the install that wrote the fixture.
const SECRET_TABLES: &[&str] = &[
    "api_token",
    "auth_challenge",
    "calendar_feed",
    "oauth_client",
    "oauth_code",
    "oauth_consent",
    "oauth_refresh_token",
    "oauth_request",
    "passkey",
    "pending_key",
    "profile_key",
    "recovery_code",
    "secret",
    "user_session",
];

fn fixture(version: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/upgrade")
        .join(version)
}

fn read_json(path: &Path) -> anyhow::Result<Value> {
    let bytes = fs::read(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn pg_restore(url: &str, dump: &Path) -> anyhow::Result<()> {
    let tool = std::env::var_os("OWNHEALTH_PG_BINDIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| PathBuf::from("pg_restore"), |d| PathBuf::from(d).join("pg_restore"));
    let out = std::process::Command::new(tool)
        .args([
            "--no-owner",
            "--no-privileges",
            "--exit-on-error",
            "--single-transaction",
            "--dbname",
            url,
        ])
        .stdin(fs::File::open(dump)?)
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "pg_restore failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

async fn table_exists(conn: &mut PgConnection, table: &str) -> anyhow::Result<bool> {
    Ok(
        sqlx::query_scalar("select exists (select 1 from pg_tables where schemaname = 'public' and tablename = $1)")
            .bind(table)
            .fetch_one(&mut *conn)
            .await?,
    )
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// (columns, row count, md5 of the sorted row texts) per truth table, on the columns given, or on
/// every column the table has now when `columns` is None.
type Truth = BTreeMap<String, (Vec<String>, i64, String)>;

async fn truth(conn: &mut PgConnection, columns: Option<&Truth>) -> anyhow::Result<Truth> {
    // After the migration, read the tables the fixture's release guarded: a later release may guard
    // one of them with its own function (1394 does for `family_member`).
    let tables: Vec<String> = match columns {
        Some(before) => before.keys().cloned().collect(),
        None => {
            sqlx::query_scalar(
                "select c.relname::text from pg_trigger t join pg_proc p on p.oid = t.tgfoid \
                 join pg_class c on c.oid = t.tgrelid where p.proname = 'oh_clinical_lifecycle_guard' \
                 union select 'src' union select 'document' order by 1",
            )
            .fetch_all(&mut *conn)
            .await?
        }
    };
    let mut out = Truth::new();
    for table in tables {
        let cols: Vec<String> = match columns.and_then(|c| c.get(&table)) {
            Some((cols, _, _)) => cols.clone(),
            None => {
                sqlx::query_scalar(
                    "select column_name::text from information_schema.columns \
                     where table_schema = 'public' and table_name = $1 order by ordinal_position",
                )
                .bind(&table)
                .fetch_all(&mut *conn)
                .await?
            }
        };
        let list: Vec<String> = cols.iter().map(|c| quoted(c)).collect();
        let q = format!(
            "select count(*), coalesce(md5(string_agg(r::text, E'\\n' order by r::text)), '') \
             from (select {} from {}) r",
            list.join(", "),
            quoted(&table)
        );
        let (n, md5): (i64, String) = sqlx::query_as(AssertSqlSafe(q)).fetch_one(&mut *conn).await?;
        out.insert(table, (cols, n, md5));
    }
    Ok(out)
}

/// Every blob hash a row points at: each bytea column named `blob_sha256` or `*_blob`.
async fn referenced_blobs(conn: &mut PgConnection) -> anyhow::Result<BTreeSet<String>> {
    let cols: Vec<(String, String)> = sqlx::query_as(
        "select table_name::text, column_name::text from information_schema.columns \
         where table_schema = 'public' and data_type = 'bytea' \
         and (column_name = 'blob_sha256' or column_name like '%\\_blob') order by 1, 2",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut out = BTreeSet::new();
    for (table, col) in cols {
        let q = format!(
            "select distinct encode({c}, 'hex') from {t} where {c} is not null",
            c = quoted(&col),
            t = quoted(&table)
        );
        let found: Vec<String> = sqlx::query_scalar(AssertSqlSafe(q)).fetch_all(&mut *conn).await?;
        out.extend(found);
    }
    Ok(out)
}

/// The fixture's blob files by name, each checked to hash to its own name.
fn fixture_blobs(dir: &Path) -> anyhow::Result<BTreeSet<String>> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
        for e in fs::read_dir(dir)? {
            let p = e?.path();
            if p.is_dir() {
                walk(&p, out)?;
            } else {
                out.push(p);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(&dir.join("blobs").join("sha256"), &mut files)?;
    let mut out = BTreeSet::new();
    for p in files {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let actual = hex::encode(Sha256::digest(fs::read(&p)?));
        anyhow::ensure!(actual == name, "blob {} hashes to {actual}", p.display());
        out.insert(name);
    }
    Ok(out)
}

async fn state_hashes(conn: &mut PgConnection, as_of: chrono::NaiveDate) -> anyhow::Result<BTreeMap<String, Value>> {
    let ids: Vec<Uuid> = sqlx::query_scalar("select id from profile order by id")
        .fetch_all(&mut *conn)
        .await?;
    let mut out = BTreeMap::new();
    for id in ids {
        let hash = ownhealth_rules::backup_hash(&mut *conn, id, as_of).await?;
        // The state a person or an agent sees has the same hash, except for a minor: it does not cover how
        // many findings the minor rule keeps back (#561).
        let shown = ownhealth_rules::build_state(&mut *conn, id, as_of, None).await?;
        if shown["withheld"]["minor_rule"].as_i64().unwrap_or(0) == 0 {
            assert_eq!(shown["state_hash"], json!(hash), "{id}");
        } else {
            assert_eq!(shown["withheld"]["minor_rule"], 1, "{id}");
            assert_ne!(
                shown["state_hash"],
                json!(hash),
                "{id}: the fixture's child has several"
            );
        }
        out.insert(id.to_string(), json!(hash));
    }
    Ok(out)
}

async fn upgrade(version: &str) -> anyhow::Result<()> {
    let dir = fixture(version);
    let manifest = read_json(&dir.join("manifest.json"))?;
    assert_eq!(manifest["app_version"], json!(version), "{}", dir.display());
    let as_of = chrono::NaiveDate::parse_from_str(manifest["as_of"].as_str().unwrap_or_default(), "%Y-%m-%d")?;

    let mut db = TestDb::empty().await?;
    pg_restore(&db.url, &dir.join("db.dump"))?;
    let mut c = db.pool.acquire().await?;
    for table in SECRET_TABLES {
        if table_exists(&mut c, table).await? {
            let q = format!("select count(*) from {}", quoted(table));
            let n: i64 = sqlx::query_scalar(AssertSqlSafe(q)).fetch_one(&mut *c).await?;
            assert_eq!(n, 0, "{version}: the fixture holds rows in {table}");
        }
    }
    let truth_before = truth(&mut c, None).await?;
    assert!(
        truth_before.get("observation").is_some_and(|t| t.1 > 0),
        "{version}: the fixture has no observations: {truth_before:?}"
    );
    let refs_before = referenced_blobs(&mut c).await?;
    // audit rows in the shape every old release wrote (the fixtures hold none), so the upgrade
    // links real values: addresses, arrays, a withheld object and odd text. Synthetic only.
    sqlx::raw_sql(
        r#"insert into audit_event (actor_kind, actor_id, token_id, client, via, action, tool, profile_id,
           resource_type, resource_ids, src_ids, args_summary, result_kind, rows_out, bytes_out, withheld,
           protocol_version, ip, user_agent) values
           ('token', gen_random_uuid(), gen_random_uuid(), 'Claude Code', 'mcp', 'read', 'get_health_status',
            gen_random_uuid(), 'observation', array['obs-1', 'obs-2'], array['src_a12'], 'h:0123456789ab', 'ok', 2,
            512, '{"minor": 1, "sensitive": ["genome"]}', '2025-11-25', '2001:db8::7', 'agente "ñ" \ ¿'),
           ('user', gen_random_uuid(), null, null, 'export', 'export', 'POST /api/profiles/export', gen_random_uuid(),
            null, null, null, null, 'ok', 40, 81920, null, null, '10.0.0.7', 'Navegador'),
           ('system', null, null, null, 'job', 'purge', null, null, null, null, null, null, 'error', null, null,
            null, null, null, null)"#,
    )
    .execute(&mut *c)
    .await?;
    drop(c);

    let all = embedded()?;
    migrate(&db.pool, &all).await?;
    // A connection from before the migration may hold plans for the old row types, which Postgres
    // refuses to reuse ("cached plan must not change result type"): the server restarts after a
    // migration, so the checks use new connections.
    db.pool.close().await;
    db.pool = sqlx::PgPool::connect(&db.url).await?;
    let mut c = db.pool.acquire().await?;
    let applied: Vec<i32> = sqlx::query_scalar("select version from schema_migrations order by 1")
        .fetch_all(&mut *c)
        .await?;
    let head: Vec<i32> = all.iter().map(|m| m.version).collect();
    assert_eq!(applied, head, "{version}: not every HEAD migration is applied");

    // every audit row the old release wrote is linked, and the chain holds
    let (events, links): (i64, i64) =
        sqlx::query_as("select (select count(*) from audit_event), (select count(*) from audit_chain)")
            .fetch_one(&mut *c)
            .await?;
    assert_eq!((events, links), (3, 3), "{version}: audit rows and chain links");
    let chain = ownhealth_core::audit::verify_chain(&mut c).await?;
    assert!(chain.ok() && chain.verified == 3, "{version}: {chain:?}");

    let truth_after = truth(&mut c, Some(&truth_before)).await?;
    for (table, before) in &truth_before {
        assert_eq!(
            truth_after.get(table),
            Some(before),
            "{version}: the migration changed the truth rows of {table}"
        );
    }

    let refs_after = referenced_blobs(&mut c).await?;
    assert_eq!(
        refs_after, refs_before,
        "{version}: the migration changed the blob references"
    );
    let files = fixture_blobs(&dir)?;
    let missing: Vec<&String> = refs_after.difference(&files).collect();
    assert!(
        missing.is_empty(),
        "{version}: referenced blobs missing from the fixture: {missing:?}"
    );

    let head_hashes = state_hashes(&mut c, as_of).await?;
    assert_eq!(head_hashes.len(), 4, "{version}: {head_hashes:?}");
    let actual = json!({ "state_hash": head_hashes });
    let golden = read_json(&dir.join("golden.json")).unwrap_or(Value::Null);
    assert_eq!(
        golden,
        actual,
        "{version}: HEAD state_hash differs from {}; HEAD gave:\n{}",
        dir.join("golden.json").display(),
        serde_json::to_string_pretty(&actual)?
    );
    if version == "0.4.0" {
        assert_eq!(
            manifest["state_hash"], actual["state_hash"],
            "0.4.0: the hash its own backup recorded differs from HEAD"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_database_written_by_0_1_1_migrates_to_its_golden_state() -> anyhow::Result<()> {
    upgrade("0.1.1").await
}

#[tokio::test]
async fn a_database_written_by_0_2_0_migrates_to_its_golden_state() -> anyhow::Result<()> {
    upgrade("0.2.0").await
}

#[tokio::test]
async fn a_database_written_by_0_3_0_migrates_to_its_golden_state() -> anyhow::Result<()> {
    upgrade("0.3.0").await
}

#[tokio::test]
async fn a_database_written_by_0_4_0_migrates_with_the_hash_its_backup_recorded() -> anyhow::Result<()> {
    upgrade("0.4.0").await
}

#[tokio::test]
async fn legacy_deceased_relatives_keep_editable_links_and_received_birth_dates() -> anyhow::Result<()> {
    use ownhealth_core::blobs::BlobStore;
    use ownhealth_core::demo::create_rivera_family;
    use ownhealth_core::provenance::{SrcIn, create_src};
    use std::io::{Cursor, Read};

    let db = TestDb::empty().await?;
    let all = embedded()?;
    let split = all.partition_point(|migration| migration.version < 1381);
    migrate(&db.pool, &all[..split]).await?;
    let mut tx = db.pool.begin().await?;
    let household = create_rivera_family(&mut tx, "Synthetic legacy family").await?;
    let alex = household.profile("alex");
    let lucia = household.profile("lucia");
    sqlx::query("delete from profile_grant where profile_id = $1")
        .bind(lucia)
        .execute(&mut *tx)
        .await?;
    let mut rows = Vec::new();
    for (profile, kind) in [(alex, "owner"), (lucia, "no-editor")] {
        let src = create_src(
            &mut tx,
            &SrcIn {
                profile_id: Some(profile),
                import_ref: Some(format!("synthetic/FamilyMemberHistory/{kind}")),
                ..SrcIn::new("fhir_import")
            },
        )
        .await?;
        let received = json!({
            "resourceType":"FamilyMemberHistory", "status":"completed", "bornDate":"1847-05-12",
            "deceasedBoolean":true, "name": format!("Synthetic {kind}"),
        });
        let id: Uuid = sqlx::query_scalar(
            "insert into family_member (profile_id, relationship, born_year, deceased, src_id, fhir)
             values ($1, 'PGRFTH', 1847, true, $2, $3) returning id",
        )
        .bind(profile)
        .bind(src)
        .bind(received)
        .fetch_one(&mut *tx)
        .await?;
        rows.push((profile, id, kind));
    }
    tx.commit().await?;
    migrate(&db.pool, &all).await?;

    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut conn = db.pool.acquire().await?;
    let mut outcomes = Vec::new();
    for (profile, id, kind) in rows {
        let mut bytes = Cursor::new(Vec::new());
        ownhealth_ops::export::export_profile(&mut conn, &blobs, profile, &mut bytes, "zip").await?;
        let mut archive = zip::ZipArchive::new(bytes)?;
        let mut resources = String::new();
        archive
            .by_name("fhir/FamilyMemberHistory.ndjson")?
            .read_to_string(&mut resources)?;
        let exported: Value = serde_json::from_str(resources.trim())?;
        let (ancestor, born, precision): (Option<Uuid>, String, String) =
            sqlx::query_as("select ancestor_id, born_date, born_precision from family_member where id = $1")
                .bind(id)
                .fetch_one(&mut *conn)
                .await?;
        let correction = ownhealth_core::family::MemberIn::new(profile, "MGRFTH");
        let amended = ownhealth_core::family::supersede(
            &mut conn,
            id,
            &correction,
            &ownhealth_core::provenance::SrcRef::New(SrcIn::manual(None)),
            "person",
            "corrected relationship and living status",
            ownhealth_core::family::LinkChange::Keep,
        )
        .await;
        outcomes.push((kind, ancestor.is_none(), exported["bornDate"].clone(), amended.is_ok()));
        assert_eq!((born.as_str(), precision.as_str()), ("1847-05-12", "day"));
    }
    assert_eq!(
        outcomes,
        [
            ("owner", true, json!("1847-05-12"), true),
            ("no-editor", true, json!("1847-05-12"), true),
        ],
        "existing relatives stay editable and preserve the original precision",
    );
    Ok(())
}
