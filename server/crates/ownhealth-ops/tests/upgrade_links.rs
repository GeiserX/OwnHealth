//! The second copies of a report that an old release linked, after an upgrade (issue 614), on a database release
//! 1.0.6 wrote (`fixtures/upgrade/1.0.6-ranges/`).
//!
//! 1.0.6 left the link to a second copy on the version a correction replaced. The test adds such rows to the
//! database before HEAD migrates it: the update gives the links to the later versions, closes a copy only when one
//! of them is sensitive, and gives nothing to a copy of a result nobody corrected.
//!
//! pg_restore 17 comes from PATH or OWNHEALTH_PG_BINDIR, as for the backup tests.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use ownhealth_core::migrate::{embedded, migrate};
use ownhealth_core::testing::TestDb;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

/// (observation, source, document, time of the link)
type Link = (Uuid, String, Option<Uuid>, chrono::DateTime<chrono::Utc>);

async fn links(conn: &mut PgConnection) -> anyhow::Result<BTreeSet<Link>> {
    let rows: Vec<Link> = sqlx::query_as("select observation_id, src_id, document_id, linked_at from observation_link")
        .fetch_all(conn)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Adds a copy of the row `id` of `table` with `changes`, in the columns this release has.
async fn copy_row(conn: &mut PgConnection, table: &str, id: &str, changes: Value) -> anyhow::Result<()> {
    let columns: String = sqlx::query_scalar(
        "select string_agg(quote_ident(column_name), ', ') from information_schema.columns \
         where table_schema = 'public' and table_name = $1 and is_generated = 'NEVER'",
    )
    .bind(table)
    .fetch_one(&mut *conn)
    .await?;
    let added = sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into {table} ({columns}) select {columns} from ( \
             select (jsonb_populate_record(null::{table}, to_jsonb(t) || $2)).* from {table} t where t.id::text = $1) x"
    )))
    .bind(id)
    .bind(changes)
    .execute(&mut *conn)
    .await?;
    anyhow::ensure!(added.rows_affected() == 1, "no row {id} in {table}");
    Ok(())
}

#[tokio::test]
async fn i614_links_release_1_0_6_left_on_a_replaced_version_reach_the_later_ones() -> anyhow::Result<()> {
    let dump = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/upgrade/1.0.6-ranges/db.dump");
    let db = TestDb::empty().await?;
    let tool = std::env::var_os("OWNHEALTH_PG_BINDIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| PathBuf::from("pg_restore"), |d| PathBuf::from(d).join("pg_restore"));
    let out = std::process::Command::new(tool)
        .args(["--no-owner", "--no-privileges", "--exit-on-error", "-d", &db.url])
        .arg(&dump)
        .output()?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let mut tx = db.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    let (result, source): (Uuid, String) = sqlx::query_as(
        "select o.id, o.src_id from observation o join profile p on p.id = o.profile_id \
         where p.slug = 'alex' and o.status = 'current' and cardinality(o.sensitivity) = 0 order by o.id limit 1",
    )
    .fetch_one(&mut *tx)
    .await?;
    let file: Uuid = sqlx::query_scalar(
        "select d.id from document d join profile p on p.id = d.profile_id where p.slug = 'alex' order by d.id limit 1",
    )
    .fetch_one(&mut *tx)
    .await?;
    let (ordinary, sensitive) = (json!([]), json!(["mental_health"]));
    // the labels of each version of a result; the copy is linked to the first version only
    let cases = [
        ("never corrected", vec![&ordinary]),
        (
            "corrected twice, never sensitive",
            vec![&ordinary, &ordinary, &ordinary],
        ),
        ("sensitive since a correction", vec![&ordinary, &ordinary, &sensitive]),
        ("sensitive before a correction", vec![&sensitive, &ordinary]),
        ("sensitive, never corrected", vec![&sensitive]),
    ];
    let mut copies = Vec::new();
    for (n, (name, versions)) in cases.iter().enumerate() {
        let (copy, src) = (Uuid::new_v4(), format!("src_upgrade_{n}"));
        copy_row(
            &mut tx,
            "document",
            &file.to_string(),
            json!({"id": copy, "blob_sha256": format!("\\x{:064x}", 0x614_000 + n), "flags": {},
                   "supersedes_document": null, "near_duplicate_of": null, "status": "active"}),
        )
        .await?;
        copy_row(&mut tx, "src", &source, json!({"id": src, "document_id": copy})).await?;
        let mut ids: Vec<Uuid> = Vec::new();
        for (at, labels) in versions.iter().enumerate() {
            let id = Uuid::new_v4();
            let last = at + 1 == versions.len();
            copy_row(
                &mut tx,
                "observation",
                &result.to_string(),
                json!({"id": id, "supersedes": ids.last(), "sensitivity": labels, "document_id": null,
                       "candidate_row_id": null, "status": if last { "current" } else { "superseded" },
                       "superseded_at": if last { Value::Null } else { json!("2026-12-10T10:00:00Z") }}),
            )
            .await?;
            ids.push(id);
        }
        sqlx::query(
            "insert into observation_link (observation_id, src_id, document_id, linked_at) \
             values ($1, $2, $3, '2026-12-09T10:00:00Z')",
        )
        .bind(ids[0])
        .bind(&src)
        .bind(copy)
        .execute(&mut *tx)
        .await?;
        copies.push((*name, copy, src, ids, versions.contains(&&sensitive)));
    }
    let before = links(&mut tx).await?;
    tx.commit().await?;

    migrate(&db.pool, &embedded()?).await?;
    db.pool.close().await; // no plan from before the migration is reused
    let pool = sqlx::PgPool::connect(&db.url).await?;
    let mut c = pool.acquire().await?;
    let after = links(&mut c).await?;
    assert!(before.is_subset(&after), "the update changed or removed a link");
    let linked_at = chrono::DateTime::parse_from_rfc3339("2026-12-09T10:00:00Z")?.to_utc();
    for (name, copy, src, ids, closes) in &copies {
        let now: BTreeSet<Link> = after.iter().filter(|link| link.1 == *src).cloned().collect();
        let every_version: BTreeSet<Link> = ids
            .iter()
            .map(|id| (*id, src.clone(), Some(*copy), linked_at))
            .collect();
        assert_eq!(
            now, every_version,
            "{name}: each version cites the copy once, as it was linked"
        );
        let closed: bool = sqlx::query_scalar("select oh_document_is_sensitive($1)")
            .bind(copy)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(
            closed, *closes,
            "{name}: the copy is closed only for a sensitive version"
        );
    }
    // nothing else in the database got a link, but to a version that replaced a linked one
    for (observation, src, ..) in after.difference(&before) {
        let from_replaced: bool = sqlx::query_scalar(
            "with recursive earlier(id) as ( \
                 select supersedes from observation where id = $1 \
                 union select o.supersedes from observation o join earlier e on o.id = e.id) \
             select exists (select 1 from observation_link l join earlier e on e.id = l.observation_id \
                            where l.src_id = $2)",
        )
        .bind(observation)
        .bind(src)
        .fetch_one(&mut *c)
        .await?;
        assert!(from_replaced, "{observation} got a link no earlier version had");
    }
    drop(c);
    pool.close().await;
    Ok(())
}
