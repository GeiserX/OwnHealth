//! Ported from tests/test_access.py, test_audit.py, test_migrations.py, test_observations.py,
//! test_records.py and test_review.py. Each test runs in a throwaway database.

mod common;

use std::collections::BTreeSet;

use chrono::NaiveDate;
use common::*;
use ownhealth_core::acceptance::{Check, DEFAULT_THRESHOLD};
use ownhealth_core::access::*;
use ownhealth_core::audit::{AuditEvent, list_audit, write_audit};
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::migrate::{self, Migration};
use ownhealth_core::observations::*;
use ownhealth_core::provenance::{SrcIn, SrcRef, resolve_src};
use ownhealth_core::records::{
    RecordIn, RecordOptions, active_medications, add_record, get_record, list_record_versions, list_records,
    prepare_record_patch, record_history, retract_record, supersede_record,
};
use ownhealth_core::review::{self, CandidateIn, ReviewItemIn, RouteFact};
use ownhealth_core::testing::TestDb;
use ownhealth_core::{Error, demo::Family};
use serde_json::{Value, json};
use sqlx::{Acquire, PgConnection};
use uuid::Uuid;

fn session(f: &Family, who: &str) -> Principal {
    Principal::session(f.user(who), f.household_id)
}

fn code(e: Error) -> String {
    match e {
        Error::AccessDenied { code, .. } => code,
        other => format!("{other:?}"),
    }
}

fn set<const N: usize>(items: [&str; N]) -> Scopes {
    scope_set(items)
}

/// Run `sql` in a savepoint and return its error text (the statement must fail).
async fn fails(conn: &mut PgConnection, sql: &str, id: Uuid) -> String {
    let Ok(mut sp) = conn.begin().await else {
        return "no savepoint".into();
    };
    let r = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(id).execute(&mut *sp).await;
    let _ = sp.rollback().await;
    r.err().map(|e| e.to_string()).unwrap_or_default()
}

// ------------------------------------------------------------------ access ----

#[tokio::test]
async fn family_grants() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let perms: std::collections::HashMap<String, Permission> = accessible_profiles(&mut c, &session(&f, "alex"))
        .await?
        .into_iter()
        .map(|p| (p.profile.slug.clone(), p))
        .collect();
    assert_eq!(
        perms.keys().cloned().collect::<BTreeSet<_>>(),
        ["alex", "carmen", "lucia", "sam"].map(String::from).into()
    );
    assert!(perms["alex"].role == "owner" && perms["alex"].scopes == all_scopes());
    assert_eq!(perms["sam"].scopes, set(["read:summary"]));
    assert_eq!(
        perms["carmen"].scopes,
        set([
            "read:summary",
            "read:labs",
            "read:vitals",
            "read:records",
            "write:propose"
        ])
    );
    assert!(
        perms["lucia"]
            .profile
            .is_minor(NaiveDate::from_ymd_opt(2026, 11, 7).unwrap_or_default(), 18)
    );
    let sam = session(&f, "sam");
    let slugs: BTreeSet<String> = accessible_profiles(&mut c, &sam)
        .await?
        .into_iter()
        .map(|p| p.profile.slug)
        .collect();
    assert_eq!(slugs, ["alex", "lucia", "sam"].map(String::from).into());
    let e = effective_permission(&mut c, &sam, f.profile("carmen")).await.err();
    assert_eq!(e.map(code).as_deref(), Some("profile_not_granted"));
    Ok(())
}

#[tokio::test]
async fn locks_bind_everyone_but_the_owner_and_tokens_limit() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    set_grant(
        &mut c,
        f.user("sam"),
        f.profile("alex"),
        "viewer",
        Some(&set(["read:summary", "read:sensitive"])),
        None,
        None,
    )
    .await?;
    set_locks(&mut c, f.profile("alex"), &set(["read:sensitive"])).await?;
    assert_eq!(
        effective_permission(&mut c, &session(&f, "sam"), f.profile("alex"))
            .await?
            .scopes,
        set(["read:summary"])
    );
    assert!(
        effective_permission(&mut c, &session(&f, "alex"), f.profile("alex"))
            .await?
            .may_read_sensitive("read:summary")
    );

    let token = Principal {
        kind: PrincipalKind::Token,
        scopes: set(["read:summary", "read:labs"]),
        profile_ids: Some([f.profile("alex")].into()),
        default_profile: Some(f.profile("alex")),
        ..Principal::session(f.user("alex"), f.household_id)
    };
    assert_eq!(
        resolve_profile_ref(&mut c, &token, ProfileRef::Default).await?,
        f.profile("alex")
    );
    let perm = require(&mut c, &token, "alex".into(), Some("read:labs"), None).await?;
    assert_eq!(perm.scopes, set(["read:summary", "read:labs"]));
    let e = require(&mut c, &token, "alex".into(), Some("read:genome"), None)
        .await
        .err();
    assert_eq!(e.map(code).as_deref(), Some("insufficient_scope"));
    match require(&mut c, &token, "carmen".into(), None, None).await {
        Err(Error::AccessDenied { code, allowed, .. }) => {
            assert_eq!(code, "profile_not_granted");
            assert_eq!(allowed, vec!["alex".to_string()]);
        }
        other => panic!("want profile_not_granted, got {other:?}"),
    }
    let alex = session(&f, "alex");
    assert_eq!(
        resolve_profile_ref(&mut c, &alex, "me".into()).await?,
        f.profile("alex")
    );
    assert!(
        require(&mut c, &alex, "sam".into(), None, Some("import"))
            .await
            .is_err()
    );
    assert_eq!(
        require(&mut c, &alex, "carmen".into(), None, Some("import"))
            .await?
            .role,
        "caregiver"
    );
    Ok(())
}

#[tokio::test]
async fn an_ungranted_uuid_reads_like_an_unknown_one() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let sam = session(&f, "sam");
    let token = Principal {
        kind: PrincipalKind::Token,
        scopes: all_scopes(),
        profile_ids: Some([f.profile("alex")].into()),
        ..Principal::session(f.user("alex"), f.household_id)
    };
    let mut messages = BTreeSet::new();
    for (who, pid) in [
        (&sam, f.profile("carmen")),
        (&token, f.profile("sam")),
        (&sam, Uuid::new_v4()),
    ] {
        match effective_permission(&mut c, who, pid).await {
            Err(e @ Error::AccessDenied { .. }) => {
                messages.insert(e.to_string());
                assert_eq!(code(e), "profile_not_granted");
            }
            other => panic!("want AccessDenied, got {other:?}"),
        }
    }
    assert_eq!(messages.len(), 1);
    assert!(messages.iter().all(|m| !m.contains("carmen")));
    Ok(())
}

// ------------------------------------------------------------------- audit ----

#[tokio::test]
async fn audit_is_append_only_and_bad_ips_are_null() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let mut e = AuditEvent::new("user", "ui", "read");
    e.actor_id = Some(f.user("alex"));
    e.profile_id = Some(f.profile("alex"));
    e.src_ids = Some(vec!["src_a12".into()]);
    e.rows_out = Some(1);
    let id = write_audit(&mut c, &e).await?;
    let rows = list_audit(&mut c, Some(&[f.profile("alex")]), None, 100, None).await?;
    assert_eq!(rows[0]["id"], json!(id));
    assert_eq!(rows[0]["src_ids"], json!(["src_a12"]));
    for stmt in [
        "update audit_event set action = 'x' where id = $1",
        "delete from audit_event where id = $1",
    ] {
        let mut sp = c.begin().await?;
        let r = sqlx::query(stmt).bind(id).execute(&mut *sp).await;
        sp.rollback().await?;
        assert!(r.err().is_some_and(|e| e.to_string().contains("append-only")), "{stmt}");
    }
    let mut sp = c.begin().await?;
    let r = sqlx::query("truncate audit_event").execute(&mut *sp).await;
    sp.rollback().await?;
    assert!(r.err().is_some_and(|e| e.to_string().contains("append-only")));
    for (raw, stored) in [
        ("testclient", None),
        ("1.2.3.4, 5.6.7.8", None),
        (" 10.0.0.1 ", Some("10.0.0.1")),
        ("::1", Some("::1")),
    ] {
        let mut e = AuditEvent::new("user", "api", "read");
        e.ip = Some(raw.into());
        let id = write_audit(&mut c, &e).await?;
        let got: Option<String> = sqlx::query_scalar("select host(ip) from audit_event where id = $1")
            .bind(id)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(got.as_deref(), stored, "{raw}");
    }
    Ok(())
}

// -------------------------------------------------------------- migrations ----

#[tokio::test]
async fn migrations_are_idempotent_and_refuse_newer_or_edited_schemas() -> R {
    let db = TestDb::new().await?;
    let shipped = migrate::embedded()?;
    let mut c = db.pool.acquire().await?;
    assert!(migrate::pending(&mut c, &shipped).await?.is_empty());
    let versions: Vec<i32> = sqlx::query_scalar("select version from schema_migrations order by version")
        .fetch_all(&mut *c)
        .await?;
    assert_eq!(versions[0], 1);
    drop(c);
    assert!(migrate::migrate(&db.pool, &shipped).await?.is_empty());

    let future = |sql: &str| Migration {
        version: 9999,
        name: "future".into(),
        sql: sql.into(),
        checksum: hex::encode(<sha2::Sha256 as sha2::Digest>::digest(sql.as_bytes())),
    };
    let mut newer = shipped.clone();
    newer.push(future("create table future_thing (id int);"));
    assert!(migrate::migrate(&db.pool, &newer).await?.contains(&9999));
    let e = migrate::migrate(&db.pool, &shipped)
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(e.contains("newer than the code"), "{e}");
    let mut edited = shipped.clone();
    edited.push(future("create table future_thing (id bigint);"));
    let e = migrate::migrate(&db.pool, &edited)
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(e.contains("forward-only"), "{e}");
    Ok(())
}

#[tokio::test]
async fn migration_1801_updates_the_rule_after_1800_was_applied() -> R {
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::provenance::create_src;
    use sha2::{Digest, Sha256};

    let db = TestDb::empty().await?;
    let all = migrate::embedded()?;
    let before: Vec<_> = all.iter().filter(|m| m.version <= 1800).cloned().collect();
    migrate::migrate(&db.pool, &before).await?;

    let mut c = db.pool.acquire().await?;
    let checksum: String = sqlx::query_scalar("select checksum from schema_migrations where version = 1800")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(checksum, before.last().expect("1800 is shipped").checksum);

    let f = family(&mut c).await?;
    let profile = f.profile("alex");
    let sha = "ab".repeat(32);
    let document = create_document(
        &mut c,
        &NewDocument::upload(f.household_id, Some(profile), &sha, "application/fhir+json", 10),
    )
    .await?
    .id;
    let source = create_src(
        &mut c,
        &SrcIn {
            profile_id: Some(profile),
            document_id: Some(document),
            import_ref: Some("EpisodeOfCare/preg-1".into()),
            ..SrcIn::new("fhir_import")
        },
    )
    .await?;
    sqlx::query(
        "insert into pregnancy_episode (profile_id, estimated_due_on, src_id, sensitivity) \
         values ($1, '2026-12-05', $2, '{reproductive}')",
    )
    .bind(profile)
    .bind(&source)
    .execute(&mut *c)
    .await?;
    let before_sensitive: bool = sqlx::query_scalar("select oh_document_is_sensitive($1)")
        .bind(document)
        .fetch_one(&mut *c)
        .await?;
    assert!(!before_sensitive, "1800 has no pregnancy branch yet");
    drop(c);

    // This is the checksum failure caused by editing 1799 in cdbb1c5e.
    let mut edited = all.clone();
    let old = edited.iter_mut().find(|m| m.version == 1799).expect("1799");
    old.sql.push_str("\n-- edited after release\n");
    old.checksum = hex::encode(Sha256::digest(old.sql.as_bytes()));
    let error = migrate::migrate(&db.pool, &edited)
        .await
        .expect_err("edited 1799 must be rejected");
    assert!(error.to_string().contains("forward-only"), "{error}");

    assert!(migrate::migrate(&db.pool, &all).await?.contains(&1801));
    let mut c = db.pool.acquire().await?;
    let after_sensitive: bool = sqlx::query_scalar("select oh_document_is_sensitive($1)")
        .bind(document)
        .fetch_one(&mut *c)
        .await?;
    assert!(after_sensitive, "1801 must cover pregnancy episodes");
    Ok(())
}

#[tokio::test]
async fn migration_1850_seeds_and_closes_the_stamp_floor() -> R {
    let db = TestDb::empty().await?;
    let all = migrate::embedded()?;
    let before: Vec<_> = all.iter().filter(|m| m.version <= 1830).cloned().collect();
    migrate::migrate(&db.pool, &before).await?;
    sqlx::query("create table stamp_seed_probe (id integer primary key, recorded_at timestamptz not null)")
        .execute(&db.pool)
        .await?;
    let to_1840: Vec<_> = all.iter().filter(|m| m.version <= 1840).cloned().collect();
    migrate::migrate(&db.pool, &to_1840).await?;
    sqlx::raw_sql(
        "alter table stamp_seed_probe disable trigger user;
         insert into stamp_seed_probe values (1, '2099-02-03T04:05:06Z');
         alter table stamp_seed_probe enable trigger user;",
    )
    .execute(&db.pool)
    .await?;
    assert!(migrate::migrate(&db.pool, &all).await?.contains(&1850));
    let seeded: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select max(newest) from stamp_floor")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(seeded.to_rfc3339(), "2099-02-03T04:05:06+00:00");
    let (security_definer, config): (bool, Option<Vec<String>>) = sqlx::query_as(
        "select prosecdef, proconfig from pg_proc where oid = 'public.oh_note_stamp_floor()'::regprocedure",
    )
    .fetch_one(&db.pool)
    .await?;
    assert!(security_definer);
    assert_eq!(config, Some(vec!["search_path=pg_catalog, pg_temp".into()]));
    Ok(())
}

// ------------------------------------------------------------ observations ----

#[tokio::test]
async fn a_document_value_keeps_its_page_and_bbox() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (doc, boxes) = lab_document(&mut c, &blobs, &f, "alex").await?;
    let partial = SrcIn {
        document_id: Some(doc),
        page_no: Some(1),
        ..SrcIn::new("document_region")
    };
    assert!(
        partial
            .validate()
            .err()
            .is_some_and(|e| { e.to_string().contains("needs document_id, page_no and bbox") })
    );
    assert!(
        SrcIn::new("fhir_import")
            .validate()
            .err()
            .is_some_and(|e| e.to_string().contains("needs import_ref"))
    );
    let unknown = commit_observation(
        &mut c,
        &obs(f.profile("alex"), "97"),
        &"src_unknown".into(),
        CommitOptions::new("auto"),
    )
    .await;
    assert!(matches!(unknown, Err(Error::Provenance(_))));
    let src = SrcIn {
        document_id: Some(doc),
        page_no: Some(1),
        bbox: Some(boxes[0]),
        ..SrcIn::new("document_region")
    };
    let o = ObservationIn {
        document_id: Some(doc),
        ..obs(f.profile("alex"), "97")
    };
    let committed = commit_observation(&mut c, &o, &src.into(), CommitOptions::new("auto")).await?;
    let row = get_observation(&mut c, committed.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing"))?;
    assert!(row.src_id == committed.src_id && row.status == "current");
    assert_eq!(row.fhir["resourceType"], "Observation");
    assert_eq!(row.fhir["code"]["coding"][0]["code"], "13457-7");
    let resolved = resolve_src(&mut c, &committed.src_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no src"))?;
    assert_eq!(resolved.profile_id, Some(f.profile("alex")));
    assert_eq!(
        resolved.document.as_ref().map(|d| d["id"].clone()),
        Some(json!(doc.to_string()))
    );
    let bbox: Vec<f64> = serde_json::from_value(resolved.src["bbox"].clone())?;
    assert_eq!(bbox, boxes[0].to_vec());
    Ok(())
}

/// A successor keeps the pages cited for the version it replaces (#424): every path that supersedes
/// a value (a correction, an amended report, re-derivation) goes through one writer, so a cited
/// page stays evidence for the current row, and a page with another sample still marks it as one.
#[tokio::test]
async fn a_superseded_value_passes_its_cited_pages_to_its_successor() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let glucose = |v: &str| obs_with(p, v, "glucose", "2345-7", "2026-09-14");
    let first = commit_observation(
        &mut c,
        &glucose("95"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    // a page of another sample, cited for the first version
    let (doc, _) = lab_document(&mut c, &blobs, &f, "alex").await?;
    sqlx::query("update document set flags = flags || '{\"sample_hash\": \"sample-b\"}' where id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    let cited = ownhealth_core::provenance::create_src(
        &mut c,
        &SrcIn {
            profile_id: Some(p),
            document_id: Some(doc),
            page_no: Some(1),
            bbox: Some([0.1, 0.1, 0.4, 0.2]),
            ..SrcIn::new("document_region")
        },
    )
    .await?;
    ownhealth_core::dedup::link_observation(&mut c, first.id, &cited, Some(doc)).await?;
    let linked_at: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("select linked_at from observation_link where observation_id = $1")
            .bind(first.id)
            .fetch_one(&mut *c)
            .await?;

    let next = supersede_observation(
        &mut c,
        first.id,
        &glucose("95.0"),
        &manual_src().into(),
        "auto",
        "rederive",
        None,
    )
    .await?;
    let links: Vec<(String, Option<Uuid>, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("select src_id, document_id, linked_at from observation_link where observation_id = $1")
            .bind(next.id)
            .fetch_all(&mut *c)
            .await?;
    assert_eq!(links, vec![(cited.clone(), Some(doc), linked_at)]);
    // the sample check a PDF import runs (ingest-pdf `has_different_sample`) still sees sample-b
    let other_sample: bool = sqlx::query_scalar(
        "select exists (select 1 from document d join ( \
             select document_id from observation where id = $1 \
             union select document_id from observation_link where observation_id = $1 \
         ) s on s.document_id = d.id where d.flags->>'sample_hash' <> $2)",
    )
    .bind(next.id)
    .bind("sample-a")
    .fetch_one(&mut *c)
    .await?;
    assert!(other_sample, "the successor lost the cited page of another sample");
    // and a chain keeps them: the next version gets them from this one
    let third = supersede_observation(
        &mut c,
        next.id,
        &glucose("96"),
        &manual_src().into(),
        "person",
        "typo",
        None,
    )
    .await?;
    let n: i64 = sqlx::query_scalar("select count(*) from observation_link where observation_id = $1")
        .bind(third.id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(n, 1);
    Ok(())
}

/// A citation lands only on a live value (#469). One written while a supersession runs either holds the
/// row until it commits, and the successor then gets it, or finds the row already replaced and is
/// refused, so a page confirmed by a PDF import is never left on a superseded version alone.
#[tokio::test]
async fn a_citation_lands_on_a_live_value_and_reaches_its_successor() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let glucose = move |v: &str| obs_with(p, v, "glucose", "2345-7", "2026-09-14");
    let first = commit_observation(
        &mut c,
        &glucose("95"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    let next = supersede_observation(
        &mut c,
        first.id,
        &glucose("96"),
        &manual_src().into(),
        "person",
        "typo",
        None,
    )
    .await?;

    // already replaced: not live, and a citation on it is refused
    assert!(!ownhealth_core::dedup::lock_live_observation(&mut c, first.id).await?);
    let late = ownhealth_core::provenance::create_src(&mut c, &manual_src()).await?;
    let refused = ownhealth_core::dedup::link_observation(&mut c, first.id, &late, None).await;
    assert!(matches!(refused, Err(Error::Lifecycle(_))), "{refused:?}");

    // cited first, inside an open transaction: the supersession waits for it, then carries the page
    let mut a = db.pool.acquire().await?;
    let mut tx = a.begin().await?;
    let cited = ownhealth_core::provenance::create_src(&mut tx, &manual_src()).await?;
    ownhealth_core::dedup::link_observation(&mut tx, next.id, &cited, None).await?;
    let pool = db.pool.clone();
    let replace = tokio::spawn(async move {
        let mut b = pool.acquire().await.map_err(ownhealth_core::Error::from)?;
        supersede_observation(
            &mut b,
            next.id,
            &glucose("97"),
            &manual_src().into(),
            "person",
            "typo",
            None,
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !replace.is_finished(),
        "the supersession did not wait for the citation's transaction"
    );
    tx.commit().await?;
    let third = replace.await??;
    let carried: Vec<String> = sqlx::query_scalar("select src_id from observation_link where observation_id = $1")
        .bind(third.id)
        .fetch_all(&mut *c)
        .await?;
    assert_eq!(
        carried,
        vec![cited],
        "the successor lost the page cited while it was being replaced"
    );
    Ok(())
}

#[tokio::test]
async fn rows_are_immutable_and_corrections_supersede() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let glucose = |v: &str| obs_with(p, v, "glucose", "2345-7", "2026-09-14");
    let first = commit_observation(
        &mut c,
        &glucose("410"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    let e = fails(
        &mut c,
        "update observation set printed_value = '140' where id = $1",
        first.id,
    )
    .await;
    assert!(e.contains("immutable"), "{e}");
    let fixed = supersede_observation(
        &mut c,
        first.id,
        &glucose("140"),
        &manual_src().into(),
        "person",
        "OCR misread, confirmed 140",
        None,
    )
    .await?;
    let old = get_observation(&mut c, first.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing"))?;
    assert!(old.status == "superseded" && old.status_reason.as_deref() == Some("OCR misread, confirmed 140"));
    assert_eq!(
        get_observation(&mut c, fixed.id).await?.and_then(|o| o.supersedes),
        Some(first.id)
    );
    let hist: Vec<Value> = observation_history(&mut c, fixed.id)
        .await?
        .into_iter()
        .map(|r| r["id"].clone())
        .collect();
    assert_eq!(hist, vec![json!(first.id.to_string()), json!(fixed.id.to_string())]);
    let q = ObservationQuery {
        alias_group: Some("glucose".into()),
        ..Default::default()
    };
    let current: Vec<String> = list_observations(&mut c, p, &q)
        .await?
        .into_iter()
        .map(|o| o.printed_value)
        .collect();
    assert_eq!(current, vec!["140"]);
    let again = supersede_observation(
        &mut c,
        first.id,
        &glucose("150"),
        &manual_src().into(),
        "person",
        "again",
        None,
    )
    .await;
    assert!(matches!(again, Err(Error::Lifecycle(_))));
    let e = fails(
        &mut c,
        "update observation set status = 'current' where id = $1",
        first.id,
    )
    .await;
    assert!(e.contains("not allowed"), "{e}");
    Ok(())
}

#[tokio::test]
async fn as_of_sees_what_the_store_knew_and_provisional_confirms() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let a = commit_observation(
        &mut c,
        &obs(p, "101"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    let between: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *c)
        .await?;
    retract_observation(&mut c, a.id, "entered in error").await?;
    let after: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *c)
        .await?;
    let ldl = |as_of| ObservationQuery {
        alias_group: Some("ldl_c".into()),
        as_of,
        ..Default::default()
    };
    assert!(list_observations(&mut c, p, &ldl(None)).await?.is_empty());
    assert_eq!(
        list_observations(&mut c, p, &ldl(Some(between)))
            .await?
            .iter()
            .map(|o| o.id)
            .collect::<Vec<_>>(),
        vec![a.id]
    );
    assert!(list_observations(&mut c, p, &ldl(Some(after))).await?.is_empty());
    assert!(matches!(
        retract_observation(&mut c, a.id, "twice").await,
        Err(Error::Lifecycle(_))
    ));

    let prov = commit_observation(
        &mut c,
        &obs(p, "97"),
        &manual_src().into(),
        CommitOptions {
            status: "provisional",
            ..CommitOptions::new("person")
        },
    )
    .await?;
    assert!(
        list_observations(&mut c, p, &ObservationQuery::default())
            .await?
            .is_empty()
    );
    assert!(matches!(
        retract_observation(&mut c, prov.id, "  ").await,
        Err(Error::Lifecycle(_))
    ));
    confirm_observation(&mut c, prov.id).await?;
    assert_eq!(
        latest_per_group(&mut c, p, None, None)
            .await?
            .iter()
            .map(|o| o.id)
            .collect::<Vec<_>>(),
        vec![prov.id]
    );
    assert!(matches!(
        confirm_observation(&mut c, prov.id).await,
        Err(Error::Lifecycle(_))
    ));
    Ok(())
}

#[tokio::test]
async fn effective_at_must_be_aware_and_srcs_stay_on_their_profile() -> R {
    let mut naive = json!({"profile_id": Uuid::nil(), "printed_name": "x", "printed_value": "1", "alias_group": "g", "derivation_version": "t"});
    naive["effective_at"] = json!("2026-01-01T00:00:00");
    assert!(ObservationIn::from_json(naive).is_err());

    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (alex, sam) = (f.profile("alex"), f.profile("sam"));
    let first = commit_observation(
        &mut c,
        &obs(alex, "97"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    let mut sp = c.begin().await?;
    let cross = commit_observation(
        &mut sp,
        &obs(sam, "98"),
        &SrcRef::Id(first.src_id.clone()),
        CommitOptions::new("person"),
    )
    .await;
    sp.rollback().await?;
    assert!(
        matches!(&cross, Err(Error::Provenance(m)) if m.contains("another profile")),
        "{cross:?}"
    );
    let again = commit_observation(
        &mut c,
        &obs_with(alex, "99", "ldl_c", "13457-7", "2026-10-01"),
        &SrcRef::Id(first.src_id.clone()),
        CommitOptions::new("person"),
    )
    .await?;
    assert_eq!(again.src_id, first.src_id);
    let foreign = SrcIn {
        profile_id: Some(alex),
        ..manual_src()
    };
    let mut sp = c.begin().await?;
    let minted = commit_observation(&mut sp, &obs(sam, "98"), &foreign.into(), CommitOptions::new("person")).await;
    sp.rollback().await?;
    assert!(
        matches!(&minted, Err(Error::Provenance(m)) if m.contains("belongs to the profile")),
        "{minted:?}"
    );
    Ok(())
}

// ----------------------------------------------------------------- records ----

fn record(kind: &str, v: Value) -> RecordIn {
    RecordIn::from_json(kind, v).unwrap_or_else(|e| panic!("bad test record: {e}"))
}

#[tokio::test]
async fn medications_lifecycle_and_active_on_date() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let src: SrcRef = manual_src().into();
    let old = add_record(&mut c, &record("medication", json!({"profile_id": p, "name": "Atorvastatin", "strength": "20 mg", "started": "2022-06-20", "stopped": "2025-12-01", "med_status": "stopped"})), &src, RecordOptions::new("person")).await?;
    let new = add_record(
        &mut c,
        &record(
            "medication",
            json!({"profile_id": p, "name": "Atorvastatin", "strength": "20 mg", "started": "2026-03-10"}),
        ),
        &src,
        RecordOptions::new("person"),
    )
    .await?;
    add_record(
        &mut c,
        &record(
            "medication",
            json!({"profile_id": p, "name": "Omeprazole", "strength": "20 mg", "started": "2026-04-01"}),
        ),
        &src,
        RecordOptions::new("person"),
    )
    .await?;
    let on = |y, m, d| NaiveDate::from_ymd_opt(y, m, d);
    let names = |rows: Vec<serde_json::Map<String, Value>>| -> Vec<(String, String)> {
        rows.iter()
            .map(|r| {
                (
                    r["name"].as_str().unwrap_or_default().into(),
                    r["started"].as_str().unwrap_or_default().into(),
                )
            })
            .collect()
    };
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
    assert_eq!(
        names(active_medications(&mut c, p, on(2026, 11, 7), None, None, true).await?),
        vec![pair("Atorvastatin", "2026-03-10"), pair("Omeprazole", "2026-04-01")]
    );
    assert_eq!(
        names(active_medications(&mut c, p, on(2024, 1, 1), None, None, true).await?),
        vec![pair("Atorvastatin", "2022-06-20")]
    );
    assert!(
        active_medications(&mut c, p, on(2026, 1, 15), None, None, true)
            .await?
            .is_empty()
    );
    let row = get_record(&mut c, "medication", new.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing"))?;
    assert_eq!(row["fhir"]["resourceType"], "MedicationStatement");
    assert_eq!(row["src_id"], json!(new.src_id));
    assert_ne!(old.id, new.id);
    Ok(())
}

#[tokio::test]
async fn condition_correction_and_retraction() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let src: SrcRef = manual_src().into();
    let c1 = add_record(
        &mut c,
        &record(
            "condition",
            json!({"profile_id": p, "text": "Hypercholesterolemia", "verification_status": "provisional"}),
        ),
        &src,
        RecordOptions::new("person"),
    )
    .await?;
    let fixed = record(
        "condition",
        json!({"profile_id": p, "text": "Hypercholesterolaemia", "code_system": "icd10", "code": "E78.0", "verification_status": "confirmed"}),
    );
    let c2 = supersede_record(&mut c, c1.id, &fixed, &src, "person", "confirmed by lipid clinic").await?;
    let ids = |rows: Vec<serde_json::Map<String, Value>>| rows.into_iter().map(|r| r["id"].clone()).collect::<Vec<_>>();
    assert_eq!(
        ids(record_history(&mut c, "condition", c2.id).await?),
        vec![json!(c1.id.to_string()), json!(c2.id.to_string())]
    );
    assert_eq!(
        ids(list_records(&mut c, "condition", p, None, true).await?),
        vec![json!(c2.id.to_string())]
    );
    retract_record(&mut c, "condition", c2.id, "entered on the wrong profile").await?;
    assert!(list_records(&mut c, "condition", p, None, true).await?.is_empty());
    assert!(matches!(
        retract_record(&mut c, "condition", c2.id, "again").await,
        Err(Error::Lifecycle(_))
    ));
    let moved = record("condition", json!({"profile_id": f.profile("sam"), "text": "x"}));
    assert!(matches!(
        supersede_record(&mut c, c1.id, &moved, &src, "person", "move").await,
        Err(Error::Lifecycle(_))
    ));
    Ok(())
}

/// The checks read a medicine's code and ingredient before its name (#525), so neither may stay under a new
/// name unseen.
#[test]
fn a_patch_that_renames_a_medicine_drops_the_identity_it_does_not_repeat() -> R {
    let p = Uuid::new_v4();
    let object = |value: Value| match value {
        Value::Object(fields) => fields,
        _ => panic!("fixture must be an object"),
    };
    let codes = json!([{"system": "http://www.whocc.no/atc", "code": "C10AA01"}]);
    let old = object(json!({
        "name": "Zocor", "ingredient": "simvastatin", "code_system": "rxnorm", "code": "36567", "codes": codes,
    }));
    // the answer: ingredient, code system, code, number of other codes
    type Identity = (Option<String>, Option<String>, Option<String>, usize);
    let patched = |patch: Value| -> anyhow::Result<Identity> {
        let RecordIn::Medication(m) = prepare_record_patch("medication", p, Some(&old), &object(patch))? else {
            panic!("expected medication");
        };
        Ok((m.ingredient, m.code_system, m.code, m.codes.map_or(0, |c| c.len())))
    };
    let some = |text: &str| Some(text.to_string());
    let kept = (some("simvastatin"), some("rxnorm"), some("36567"), 1);
    assert_eq!(patched(json!({"name": "Enalapril"}))?, (None, None, None, 0));
    assert_eq!(
        patched(json!({"ingredient": "enalapril"}))?,
        (some("enalapril"), None, None, 0)
    );
    // a code system alone does not keep the code
    assert_eq!(
        patched(json!({"name": "Enalapril", "code_system": "rxnorm"}))?,
        (None, some("rxnorm"), None, 0)
    );
    // a new code keeps the system of the old one
    assert_eq!(
        patched(json!({"name": "Warfarin", "code": "11289"}))?,
        (None, some("rxnorm"), some("11289"), 0)
    );
    // the same name, or another field: everything stays
    for patch in [json!({"name": " zocor "}), json!({"dose_text": "1 tablet"})] {
        assert_eq!(patched(patch)?, kept);
    }
    // an ingredient taken away is no new drug: the codes stay
    assert_eq!(
        patched(json!({"ingredient": null}))?,
        (None, some("rxnorm"), some("36567"), 1)
    );
    // what the patch repeats with the new name is saved
    let given = json!({"name": "Simvastatin", "ingredient": "simvastatin", "code_system": "rxnorm",
                       "code": "36567", "codes": codes});
    assert_eq!(patched(given)?, kept);
    Ok(())
}

#[test]
fn a_reviewed_patch_validates_the_merge_and_preserves_legacy_fields() -> R {
    let p = Uuid::new_v4();
    let object = |value: Value| match value {
        Value::Object(fields) => fields,
        _ => panic!("fixture must be an object"),
    };
    let old = object(json!({
        "profile_id": p, "vaccine": "Synthetic vaccine", "dose_number": 0,
        "lot": "sample-A", "sensitivity": ["reproductive"],
    }));
    // A corrected version cannot carry the invalid legacy number, even by omission.
    for patch in [json!({"lot": null}), json!({"dose_number": 0})] {
        assert!(prepare_record_patch("immunization", p, Some(&old), &object(patch)).is_err());
    }
    let patch = object(json!({"lot": null, "occurred": "2024-02-29", "dose_number": null}));
    let RecordIn::Immunization(corrected) = prepare_record_patch("immunization", p, Some(&old), &patch)? else {
        panic!("expected immunization");
    };
    assert_eq!(corrected.vaccine, "Synthetic vaccine");
    assert_eq!(corrected.dose_number, None);
    assert_eq!(corrected.lot, None);
    assert_eq!(corrected.common.sensitivity, ["reproductive"]);
    let mut old = old;
    old.insert("dose_number".into(), json!(1));
    for patch in [
        json!({"dose_number": 100}),
        json!({"status": "current"}),
        json!({"occurred": "2024-2-29"}),
        json!({"vaccine": "  "}),
        json!({"vaccine": null}),
    ] {
        assert!(prepare_record_patch("immunization", p, Some(&old), &object(patch)).is_err());
    }
    let visit = object(json!({"period_start": "2024-01-01T01:00:00+01:00"}));
    let backwards = object(json!({"period_end": "2024-01-01T00:30:00+01:00"}));
    assert!(prepare_record_patch("visit", p, Some(&visit), &backwards).is_err());
    Ok(())
}

#[tokio::test]
async fn record_and_observation_history_follow_scope_and_cutoff() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("carmen");
    let source = SrcRef::New(manual_src());
    let mut source_data = manual_src();
    source_data.profile_id = Some(p);
    let source_id = ownhealth_core::provenance::create_src(&mut c, &source_data).await?;
    sqlx::query(
        "insert into procedure (profile_id, text, src_id, recorded_at, status, superseded_at, status_reason, fhir) \
         values ($1, 'Synthetic procedure', $2, '2024-01-01T00:00:00Z', 'retracted', '2024-01-03T00:00:00Z', 'example', '{}')",
    )
    .bind(p)
    .bind(&source_id)
    .execute(&mut *c)
    .await?;
    let first: Uuid = sqlx::query_scalar(
        "insert into observation (profile_id, src_id, category, source_kind, printed_name, printed_value, \
         alias_group, derivation_version, effective_at, recorded_at, status, superseded_at, status_reason, accepted_by, fhir) \
         values ($1, $2, 'laboratory', 'clinical', 'Synthetic result', '65', 'test', 'test', \
         '2024-01-01T00:00:00Z', '2024-01-01T00:00:00Z', 'retracted', '2024-01-03T00:00:00Z', 'example', 'import', '{}') returning id",
    )
    .bind(p)
    .bind(source_id)
    .fetch_one(&mut *c)
    .await?;
    let mut observation = obs(p, "65");
    observation.sensitivity.push("reproductive".into());
    commit_observation(&mut c, &observation, &source, CommitOptions::new("import")).await?;
    observation.sensitivity.clear();
    observation.category = "activity".into();
    commit_observation(&mut c, &observation, &source, CommitOptions::new("import")).await?;
    let cutoff = Some("2024-01-02T00:00:00Z".parse()?);
    let perm = effective_permission(&mut c, &session(&f, "alex"), p).await?;
    let rows = list_record_versions(&mut c, "procedure", p, cutoff, false, VersionView::Current).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["status"], "current");
    assert_eq!(rows[0]["status_reason"], Value::Null);
    let rows = list_record_versions(&mut c, "procedure", p, None, false, VersionView::History).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["status"], "retracted");
    let rows = list_observation_versions(&mut c, &perm, cutoff, VersionView::Current).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, first);
    assert_eq!(rows[0].status, "current");
    assert!(rows[0].status_reason.is_none());
    let rows = list_observation_versions(&mut c, &perm, None, VersionView::All).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "retracted");
    Ok(())
}

// ------------------------------------------------------------------ review ----

async fn run(c: &mut PgConnection, doc: Uuid) -> anyhow::Result<Uuid> {
    Ok(review::create_extraction_run(c, doc, "rules:test", "1", b"t", None, None).await?)
}

fn cand(f: &Family, bbox: [f64; 4], conf: f64, checks: Vec<Check>, value: &str) -> CandidateIn {
    CandidateIn {
        page_no: 1,
        bbox,
        cells: json!({"value": {"text": value}}),
        row_conf: conf,
        checks,
        observation: obs(f.profile("alex"), value),
        effective_precision: ownhealth_core::observations::EffectivePrecision::Unspecified,
    }
}

async fn submit(
    c: &mut PgConnection,
    run: Uuid,
    cand: &CandidateIn,
    allowance: &str,
    identity: &str,
) -> anyhow::Result<review::RouteResult> {
    Ok(review::submit_candidate(c, run, cand, allowance, identity, DEFAULT_THRESHOLD, false).await?)
}

#[tokio::test]
async fn review_routes_accepts_rejects_and_reopens() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (doc, boxes) = lab_document(&mut c, &blobs, &f, "alex").await?;
    let r = run(&mut c, doc).await?;

    let res = submit(
        &mut c,
        r,
        &cand(&f, boxes[0], 0.99, vec![], "97"),
        "template_text",
        "matched",
    )
    .await?;
    assert!(res.state == "auto_accepted" && res.review_item_id.is_none());
    let row = get_observation(&mut c, res.observation_id.unwrap_or_default())
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing"))?;
    assert!(row.accepted_by == "auto" && row.document_id == Some(doc) && row.candidate_row_id.is_some());
    let (page, bbox, kind): (i32, Vec<f32>, String) =
        sqlx::query_as("select page_no, bbox, kind from src where id = $1")
            .bind(&res.src_id)
            .fetch_one(&mut *c)
            .await?;
    assert!(page == 1 && kind == "document_region");
    assert_eq!(
        bbox.iter().map(|v| *v as f64).collect::<Vec<_>>(),
        boxes[0].iter().map(|v| *v as f32 as f64).collect::<Vec<_>>()
    );

    let bad = vec![Check::fail("units", "unit_dimension_mismatch")];
    let held = submit(
        &mut c,
        r,
        &cand(&f, boxes[0], 0.99, bad, "97"),
        "template_text",
        "matched",
    )
    .await?;
    assert!(held.state == "in_review" && held.reasons == vec!["unit_dimension_mismatch"]);
    let item_id = held.review_item_id.unwrap_or_default();
    let item = review::get_item(&mut c, item_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no item"))?;
    assert!(item.status == "open" && item.payload["checks"][0]["reason"] == "unit_dimension_mismatch");
    // the canonical layer is derived, never a reviewer's edit: refused, and the item stays open
    let derived = json!({"value_canonical": "2.51", "unit_canonical": "mmol/L"});
    assert!(matches!(
        review::accept(&mut c, item_id, f.user("alex"), Some(&derived)).await,
        Err(Error::BadRequest(_))
    ));
    let edits = json!({"value_num": "98", "printed_value": "98"});
    let created = review::accept(&mut c, item_id, f.user("alex"), Some(&edits)).await?;
    let row = get_observation(&mut c, created[0])
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing"))?;
    assert!(row.accepted_by == "person" && row.reviewed_by == Some(f.user("alex")));
    assert_eq!(row.value_num.map(|d| d.to_string()).as_deref(), Some("98"));
    assert_eq!(row.printed_value, "98");
    assert!(matches!(
        review::accept(&mut c, item_id, f.user("alex"), None).await,
        Err(Error::Review(_))
    ));

    let low = submit(
        &mut c,
        r,
        &cand(&f, boxes[0], 0.5, vec![], "97"),
        "rules_text",
        "matched",
    )
    .await?;
    let low_id = low.review_item_id.unwrap_or_default();
    assert!(matches!(
        review::reject(&mut c, low_id, f.user("alex"), " ").await,
        Err(Error::Review(_))
    ));
    review::reject(&mut c, low_id, f.user("alex"), "not my result").await?;
    assert_eq!(
        review::get_item(&mut c, low_id)
            .await?
            .and_then(|i| i.decision_reason)
            .as_deref(),
        Some("not my result")
    );
    review::reopen(&mut c, low_id, f.user("alex")).await?;
    assert_eq!(
        review::get_item(&mut c, low_id).await?.map(|i| i.status).as_deref(),
        Some("open")
    );
    Ok(())
}

#[tokio::test]
async fn bulk_accept_only_clean_rows_above_threshold() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (doc, boxes) = lab_document(&mut c, &blobs, &f, "alex").await?;
    let r = run(&mut c, doc).await?;
    let low = submit(
        &mut c,
        r,
        &cand(&f, boxes[0], 0.91, vec![], "97"),
        "rules_text",
        "matched",
    )
    .await?;
    let lower = submit(
        &mut c,
        r,
        &cand(&f, boxes[1], 0.80, vec![], "24"),
        "rules_text",
        "matched",
    )
    .await?;
    let failed = submit(
        &mut c,
        r,
        &cand(&f, boxes[1], 0.99, vec![Check::fail("g", "not_grounded")], "25"),
        "rules_text",
        "matched",
    )
    .await?;
    let accepted = review::bulk_accept(&mut c, doc, f.user("alex"), 0.90).await?;
    assert_eq!(accepted, vec![low.review_item_id.unwrap_or_default()]);
    for held in [lower, failed] {
        assert_eq!(
            review::get_item(&mut c, held.review_item_id.unwrap_or_default())
                .await?
                .map(|i| i.status)
                .as_deref(),
            Some("open")
        );
    }
    assert_eq!(review::count_open(&mut c, f.household_id, None).await?, 2);
    Ok(())
}

#[tokio::test]
async fn identity_hints_are_not_enough_and_kinds_without_a_handler_are_dismissed() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (doc, boxes) = lab_document(&mut c, &blobs, &f, "alex").await?;
    let r = run(&mut c, doc).await?;
    assert_eq!(
        submit(
            &mut c,
            r,
            &cand(&f, boxes[0], 0.99, vec![], "97"),
            "template_text",
            "hinted"
        )
        .await?
        .state,
        "in_review"
    );
    let item = review::create_item(
        &mut c,
        &ReviewItemIn {
            kind: "restore_check_failed".into(),
            household_id: Some(f.household_id),
            payload: json!({}),
            ..Default::default()
        },
    )
    .await?;
    let e = review::accept(&mut c, item, f.user("alex"), None)
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(e.contains("dismiss"), "{e}");
    review::dismiss(&mut c, item, f.user("alex"), Some("seen")).await?;
    assert_eq!(
        review::get_item(&mut c, item).await?.map(|i| i.status).as_deref(),
        Some("dismissed")
    );
    Ok(())
}

#[tokio::test]
async fn an_edit_keeps_the_received_resource_in_step_with_the_columns() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let received = json!({
        "resourceType": "Observation", "id": "upstream-1", "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "13457-7"}], "text": "LDL"},
        "valueQuantity": {"value": 97, "unit": "mg/dL"}, "meta": {"source": "synthetic"},
    });
    let o = ObservationIn {
        fhir: Some(ownhealth_core::fhir::Received::new(received.clone())),
        ..obs(f.profile("alex"), "97")
    };
    let src = manual_src();
    let checks = [Check::fail("units", "unit_dimension_mismatch")];
    let res = review::route_fact(
        &mut c,
        RouteFact::new(
            &o,
            ownhealth_core::observations::EffectivePrecision::Unspecified,
            &src,
            &checks,
            0.99,
            "structured_valid",
            "matched",
        ),
    )
    .await?;
    // the resource is never a reviewer's edit: refused, and the item stays open
    let item = res.review_item_id.unwrap_or_default();
    let resource_edit =
        json!({"value_num": "79", "printed_value": "79", "fhir": {"resourceType": "Observation", "valueString": "x"}});
    assert!(matches!(
        review::accept(&mut c, item, f.user("alex"), Some(&resource_edit)).await,
        Err(Error::BadRequest(_))
    ));
    let edits = json!({"value_num": "79", "printed_value": "79"});
    let created = review::accept(&mut c, item, f.user("alex"), Some(&edits)).await?;
    let resource: Value = sqlx::query_scalar("select fhir from observation where id = $1")
        .bind(created[0])
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(resource["valueQuantity"]["value"], json!(79));
    assert!(resource.get("valueString").is_none());
    assert_eq!(resource["id"], "upstream-1");
    assert_eq!(resource["meta"], json!({"source": "synthetic"}));
    assert_eq!(resource["code"], received["code"]);
    Ok(())
}

#[tokio::test]
async fn edits_cannot_move_a_fact() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let o = obs(f.profile("alex"), "97");
    let src = manual_src();
    let checks = [Check::fail("g", "not_grounded")];
    let res = review::route_fact(
        &mut c,
        RouteFact::new(
            &o,
            ownhealth_core::observations::EffectivePrecision::Unspecified,
            &src,
            &checks,
            0.99,
            "rules_text",
            "matched",
        ),
    )
    .await?;
    let edits = json!({"profile_id": f.profile("sam")});
    let e = review::accept(
        &mut c,
        res.review_item_id.unwrap_or_default(),
        f.user("alex"),
        Some(&edits),
    )
    .await;
    assert!(matches!(&e, Err(Error::Review(m)) if m.contains("profile_id")), "{e:?}");
    Ok(())
}

#[tokio::test]
async fn a_failed_supersede_leaves_the_old_row_current() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let first = commit_observation(
        &mut c,
        &obs(p, "97"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    // The replacement cites a src that does not exist, so its insert fails after the old row was
    // marked superseded; on an autocommit connection that must roll back too.
    let bad = SrcRef::Id("src_missing".into());
    let e = supersede_observation(&mut c, first.id, &obs(p, "98"), &bad, "person", "fix", None).await;
    assert!(matches!(e, Err(Error::Provenance(_))), "{e:?}");
    let old = get_observation(&mut c, first.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing"))?;
    assert_eq!(old.status, "current");
    Ok(())
}

/// An item correcting `old`: a candidate held for review whose payload names the row it replaces.
async fn correction_item(c: &mut PgConnection, f: &Family, old: Uuid, value: &str) -> anyhow::Result<Uuid> {
    let o = obs(f.profile("alex"), value);
    let src = manual_src();
    let checks = [Check::fail("g", "not_grounded")];
    let mut extra = serde_json::Map::new();
    extra.insert("supersedes".into(), json!(old.to_string()));
    let res = review::route_fact(
        c,
        RouteFact {
            extra_payload: Some(extra),
            ..RouteFact::new(
                &o,
                ownhealth_core::observations::EffectivePrecision::Unspecified,
                &src,
                &checks,
                0.99,
                "rules_text",
                "matched",
            )
        },
    )
    .await?;
    res.review_item_id.ok_or_else(|| anyhow::anyhow!("not held"))
}

#[tokio::test]
async fn a_correction_falls_back_to_a_new_fact_only_when_the_old_one_was_retracted() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let current = |s: &str| {
        format!(
            "select count(*) from observation where profile_id = '{p}' and status = 'current' and printed_value = '{s}'"
        )
    };
    // Retracted meanwhile: the correction becomes a new current fact.
    let gone = commit_observation(
        &mut c,
        &obs(p, "97"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    let item = correction_item(&mut c, &f, gone.id, "99").await?;
    retract_observation(&mut c, gone.id, "entered in error").await?;
    let created = review::accept(&mut c, item, f.user("alex"), None).await?;
    let row = get_observation(&mut c, created[0])
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing"))?;
    assert!(row.status == "current" && row.supersedes.is_none());
    // Superseded by another correction meanwhile: accepting must not add a second current version.
    let old = commit_observation(
        &mut c,
        &obs(p, "120"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    let item = correction_item(&mut c, &f, old.id, "121").await?;
    supersede_observation(
        &mut c,
        old.id,
        &obs(p, "122"),
        &manual_src().into(),
        "person",
        "first",
        None,
    )
    .await?;
    let e = review::accept(&mut c, item, f.user("alex"), None).await;
    assert!(matches!(e, Err(Error::Lifecycle(_))), "{e:?}");
    let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(current("121")))
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(n, 0);
    Ok(())
}

#[tokio::test]
async fn observation_timing_distinguishes_date_only_exact_and_unspecified() -> R {
    use chrono::{DateTime, NaiveDate};
    use ownhealth_core::observations::{EffectivePrecision, supersede_observation_with_precision};

    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");

    // 1. Exact time crossing UTC midnight retains local date and UTC offset.
    let mut exact = obs(p, "92");
    exact.effective_at = DateTime::parse_from_rfc3339("2026-11-10T00:30:00+02:00")?;
    let exact_id = commit_observation(
        &mut c,
        &exact,
        &manual_src().into(),
        CommitOptions {
            effective_precision: EffectivePrecision::Exact,
            ..CommitOptions::new("person")
        },
    )
    .await?
    .id;
    let exact_row = get_observation(&mut c, exact_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing exact row"))?;
    assert_eq!(exact_row.precision(), EffectivePrecision::Exact);
    assert_eq!(exact_row.effective_date, NaiveDate::from_ymd_opt(2026, 11, 10));
    assert_eq!(Some(exact_row.local_date()), NaiveDate::from_ymd_opt(2026, 11, 10));
    assert_eq!(exact_row.effective_offset_minutes, Some(120));
    assert_eq!(exact_row.effective_at_with_offset(), Some(exact.effective_at));

    // 2. Date-only observation keeps its calendar date and has no offset.
    let mut dated = obs(p, "92");
    dated.effective_at = DateTime::parse_from_rfc3339("2026-11-10T12:00:00Z")?;
    let dated_id = commit_observation(
        &mut c,
        &dated,
        &manual_src().into(),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?
    .id;
    let dated_row = get_observation(&mut c, dated_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing dated row"))?;
    assert_eq!(dated_row.precision(), EffectivePrecision::Date);
    assert_eq!(dated_row.effective_date, NaiveDate::from_ymd_opt(2026, 11, 10));
    assert_eq!(dated_row.effective_offset_minutes, None);
    assert_eq!(dated_row.effective_at_with_offset(), None);
    assert_eq!(dated_row.dedup_key(), "date:2026-11-10");

    // 3. Exact observation at 12:00:00Z on the same day has a distinct deduplication key.
    let mut noon_exact = obs(p, "92");
    noon_exact.effective_at = DateTime::parse_from_rfc3339("2026-11-10T12:00:00Z")?;
    let noon_id = commit_observation(
        &mut c,
        &noon_exact,
        &manual_src().into(),
        CommitOptions {
            effective_precision: EffectivePrecision::Exact,
            ..CommitOptions::new("person")
        },
    )
    .await?
    .id;
    let noon_row = get_observation(&mut c, noon_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing noon row"))?;
    assert_ne!(dated_row.dedup_key(), noon_row.dedup_key());
    assert!(noon_row.dedup_key().starts_with("exact:"));

    // 4. Legacy midnight observation of unknown precision keeps its date and stays unspecified until corrected.
    let mut legacy = obs(p, "92");
    legacy.effective_at = DateTime::parse_from_rfc3339("2026-11-10T00:00:00Z")?;
    let legacy_id = commit_observation(&mut c, &legacy, &manual_src().into(), CommitOptions::new("person"))
        .await?
        .id;
    let legacy_row = get_observation(&mut c, legacy_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing legacy row"))?;
    assert_eq!(legacy_row.precision(), EffectivePrecision::Unspecified);
    assert_eq!(legacy_row.effective_date, None);
    assert_eq!(Some(legacy_row.local_date()), NaiveDate::from_ymd_opt(2026, 11, 10));
    assert_ne!(legacy_row.dedup_key(), dated_row.dedup_key());
    assert_ne!(legacy_row.dedup_key(), noon_row.dedup_key());

    // Correcting the legacy row with an exact time produces an exact current row and leaves the old row unspecified.
    let mut corrected = obs(p, "92");
    corrected.effective_at = DateTime::parse_from_rfc3339("2026-11-10T08:15:00+01:00")?;
    let fixed_id = supersede_observation_with_precision(
        &mut c,
        legacy_id,
        &corrected,
        &manual_src().into(),
        "person",
        "added exact time",
        None,
        EffectivePrecision::Exact,
    )
    .await?
    .id;
    let old_after = get_observation(&mut c, legacy_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing superseded row"))?;
    let fixed_row = get_observation(&mut c, fixed_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing fixed row"))?;
    assert_eq!(old_after.status, "superseded");
    assert_eq!(old_after.precision(), EffectivePrecision::Unspecified);
    assert_eq!(fixed_row.precision(), EffectivePrecision::Exact);
    assert_eq!(fixed_row.effective_offset_minutes, Some(60));
    assert_eq!(fixed_row.effective_at_with_offset(), Some(corrected.effective_at));
    Ok(())
}

#[tokio::test]
async fn cr287_upgrade_scrubs_non_region_sources_with_detached_quote_evidence() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::provenance::create_src;

    let db = TestDb::empty().await?;
    let migrations = migrate::embedded()?;
    // Today's note code reads document sensitivity through `oh_document_is_sensitive` (1394, which
    // needs the family tables of 1381 and 1384), so those apply first.
    let before: Vec<_> = migrations
        .iter()
        .filter(|m| m.version <= 1380 || [1381, 1384, 1394].contains(&m.version))
        .cloned()
        .collect();
    migrate::migrate(&db.pool, &before).await?;
    let temp = tempfile::tempdir()?;
    let blobs = BlobStore::new(temp.path())?;
    let mut tx = db.pool.begin().await?;
    let f = ownhealth_core::demo::create_rivera_family(&mut tx, "Synthetic pre-1390 provenance").await?;
    let profile = f.profile("alex");
    let user = f.user("alex");
    let bytes = include_bytes!("fixtures/demo-report.pdf");
    let sha = blobs.put_bytes(BlobOwner::Profile(profile), bytes)?;
    let mut doc = NewDocument::upload(
        f.household_id,
        Some(profile),
        &sha,
        "application/pdf",
        bytes.len() as i64,
    );
    doc.pages = Some(1);
    let doc = create_document(&mut tx, &doc).await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content) \
         values ($1, 1, 595, 842, true, 'Synthetic excerpt')",
    )
    .bind(doc.id)
    .execute(&mut *tx)
    .await?;
    let unlinked = SrcIn {
        profile_id: Some(profile),
        label: Some("Synthetic label".into()),
        page_no: Some(1),
        bbox: Some([10.0, 20.0, 30.0, 40.0]),
        import_ref: Some("Synthetic reference".into()),
        ..SrcIn::manual(Some(user))
    };
    let linked_id = create_src(
        &mut tx,
        &SrcIn {
            document_id: Some(doc.id),
            ..unlinked.clone()
        },
    )
    .await?;
    let unlinked_id = create_src(&mut tx, &unlinked).await?;
    // The note is written as the 1380 schema stores it: today's note code writes later columns.
    let note_src = create_src(
        &mut tx,
        &SrcIn {
            profile_id: Some(profile),
            ..SrcIn::manual(Some(user))
        },
    )
    .await?;
    let note_id: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, author_kind, author_id, body, src_id) \
         values ($1, 'note', 'person', $2, 'Synthetic note', $3) returning id",
    )
    .bind(profile)
    .bind(user)
    .bind(&note_src)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "insert into note_quote (note_id, position, src_id, document_id, page_no, quoted_text) \
         values ($1, 0, $2, $3, 1, 'Synthetic excerpt')",
    )
    .bind(note_id)
    .bind(&linked_id)
    .bind(doc.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("delete from document where id = $1")
        .bind(doc.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    migrate::migrate(&db.pool, &migrations).await?;
    let source = |id| sqlx::query_scalar::<_, Value>("select to_jsonb(s) from src s where id = $1").bind(id);
    let scrubbed = source(linked_id).fetch_one(&db.pool).await?;
    assert_eq!(scrubbed["document_detached"], true, "{scrubbed}");
    for key in [
        "document_id",
        "label",
        "page_no",
        "bbox",
        "import_ref",
        "extraction_run_id",
        "candidate_row_id",
    ] {
        assert!(scrubbed[key].is_null(), "{key}: {scrubbed}");
    }
    let preserved = source(unlinked_id).fetch_one(&db.pool).await?;
    assert_eq!(preserved["document_detached"], false);
    assert_eq!(preserved["label"], "Synthetic label");
    assert_eq!(preserved["import_ref"], "Synthetic reference");
    assert_eq!(preserved["page_no"], 1);
    Ok(())
}

#[tokio::test]
async fn shared_family_foreign_keys_and_blob_lookup_are_indexed() -> R {
    let db = TestDb::new().await?;
    let missing: Vec<String> = sqlx::query_scalar(
        "with required as (
            select conrelid as tab, conkey as cols, conname::text as label
            from pg_constraint
            where contype = 'f' and (conrelid in (
                'family_member_document'::regclass, 'family_ancestor'::regclass,
                'family_ancestor_editor'::regclass, 'family_ancestor_revision'::regclass,
                'family_ancestor_document'::regclass
            ) or conname = 'family_member_ancestor_id_fkey')
            union all
            select attrelid, array[attnum], attname::text from pg_attribute
            where attrelid = 'family_ancestor_document'::regclass and attname = 'blob_sha256'
         )
         select r.label from required r where not exists (
             select 1 from pg_index i
             where i.indrelid = r.tab and i.indisvalid and i.indpred is null
               and (i.indkey[0:cardinality(r.cols)-1]::smallint[] @> r.cols
                    or (i.indisunique and i.indnkeyatts < cardinality(r.cols)
                        and r.cols @> i.indkey[0:i.indnkeyatts-1]::smallint[]))
         ) order by r.label",
    )
    .fetch_all(&db.pool)
    .await?;
    assert!(missing.is_empty(), "missing non-partial indexes: {missing:?}");
    Ok(())
}

#[tokio::test]
async fn supersedable_fact_tables_match_schema() -> R {
    use ownhealth_core::provenance::{FACT_TABLES, SUPERSEDABLE_FACT_TABLES};
    use std::collections::BTreeSet;

    let db = TestDb::new().await?;
    let with_supersedes: Vec<String> = sqlx::query_scalar(
        "select table_name from information_schema.columns
         where table_schema = 'public' and column_name = 'supersedes' and table_name = any($1)
         order by table_name",
    )
    .bind(FACT_TABLES.as_slice())
    .fetch_all(&db.pool)
    .await?;
    let expected: BTreeSet<&str> = with_supersedes.iter().map(String::as_str).collect();
    let actual: BTreeSet<&str> = SUPERSEDABLE_FACT_TABLES.into_iter().collect();
    assert_eq!(
        actual, expected,
        "SUPERSEDABLE_FACT_TABLES must equal the FACT_TABLES that have a supersedes column"
    );
    Ok(())
}

/// A note that quotes two documents locks their rows in id order, whatever order it quotes them in: an
/// upload of the same two files locks them in that order too, so a note that quoted B and then A would
/// hold B while it waits for A, and close a cycle with the upload that holds A and waits for B.
#[tokio::test]
async fn a_note_locks_the_documents_it_quotes_in_id_order() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::notes::{NoteIn, add_note};
    use ownhealth_core::provenance::create_src;
    use std::time::Duration;

    let db = TestDb::new().await?;
    let temp = tempfile::tempdir()?;
    let blobs = BlobStore::new(temp.path())?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let (profile, user) = (f.profile("alex"), f.user("alex"));
    let bytes = include_bytes!("fixtures/demo-report.pdf");
    let mut quoted = Vec::new();
    for n in 0..2u8 {
        // two different files: the same report with a different last byte
        let mut file = bytes.to_vec();
        file.push(n);
        let sha = blobs.put_bytes(BlobOwner::Profile(profile), &file)?;
        let mut doc = NewDocument::upload(
            f.household_id,
            Some(profile),
            &sha,
            "application/pdf",
            file.len() as i64,
        );
        doc.pages = Some(1);
        let doc = create_document(&mut tx, &doc).await?;
        sqlx::query(
            "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, text_content) \
             values ($1, 1, 595, 842, true, 'Synthetic excerpt')",
        )
        .bind(doc.id)
        .execute(&mut *tx)
        .await?;
        let src = create_src(
            &mut tx,
            &SrcIn {
                profile_id: Some(profile),
                document_id: Some(doc.id),
                page_no: Some(1),
                ..SrcIn::manual(Some(user))
            },
        )
        .await?;
        quoted.push((doc.id, src));
    }
    tx.commit().await?;
    quoted.sort();
    let [(first, first_src), (second, second_src)] = &quoted[..] else {
        anyhow::bail!("two documents");
    };
    // another write holds the first document in id order; the note quotes the second one first
    let mut holder = db.pool.begin().await?;
    sqlx::query("select 1 from document where id = $1 for no key update")
        .bind(*first)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let mut note = db.pool.begin().await?;
    let perm = effective_permission(&mut note, &session(&f, "alex"), profile).await?;
    let input: NoteIn = serde_json::from_value(json!({
        "profile_id": profile, "kind": "note", "body": "Synthetic note",
        "quotes": [
            {"src_id": second_src, "page_no": 1, "quoted_text": "Synthetic excerpt"},
            {"src_id": first_src, "page_no": 1, "quoted_text": "Synthetic excerpt"}
        ]
    }))?;
    let src = SrcRef::New(SrcIn::manual(Some(user)));
    let adding = add_note(
        &mut note,
        &blobs,
        &perm,
        &ownhealth_core::testing::OpensEverySource,
        &input,
        &src,
        None,
        false,
    );
    let probe = async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let waiting: Option<i32> = sqlx::query_scalar(
                    "select pid from pg_stat_activity where wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid))",
                )
                .bind(holder_pid)
                .fetch_optional(&db.pool)
                .await?;
                if waiting.is_some() {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the note never waited for the first document"))??;
        // while the note waits for the first document, it holds no lock on the second
        let mut writer = db.pool.begin().await?;
        let second_free = sqlx::query("select 1 from document where id = $1 for no key update nowait")
            .bind(*second)
            .execute(&mut *writer)
            .await
            .map(|_| ());
        writer.rollback().await?;
        holder.commit().await?;
        Ok::<_, anyhow::Error>(second_free)
    };
    let (added, probed) = tokio::join!(adding, probe);
    let second_free = probed?;
    added?;
    // once the note holds the first document, it takes the second too, before it commits
    let mut writer = db.pool.begin().await?;
    let second_held = sqlx::query("select 1 from document where id = $1 for no key update nowait")
        .bind(*second)
        .execute(&mut *writer)
        .await;
    writer.rollback().await?;
    note.rollback().await?;
    second_free.map_err(|e| anyhow::anyhow!("the note held the second document while it waited for the first: {e}"))?;
    let error = second_held
        .err()
        .ok_or_else(|| anyhow::anyhow!("the note did not lock the second document"))?;
    let code = error.as_database_error().and_then(|e| e.code()).map(|c| c.into_owned());
    assert_eq!(code.as_deref(), Some("55P03"), "{error:?}");
    Ok(())
}

#[tokio::test]
async fn recording_ocr_locks_the_document_and_its_owner_only() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use ownhealth_core::review_locks::lock_files_owner;

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let profile = f.profile("alex");
    let mut ids = Vec::new();
    for sha in ["aa", "bb"] {
        let sha = sha.repeat(32);
        let doc = NewDocument::upload(f.household_id, Some(profile), &sha, "application/pdf", 10);
        ids.push(create_document(&mut tx, &doc).await?.id);
    }
    let (report, child) = (ids[0], ids[1]);
    // the second document was brought in by the first, as an export brings in its ECGs
    sqlx::query(
        "update document set status = 'active', flags = flags || jsonb_build_object('parent_document', $1::text) \
         where id = $2",
    )
    .bind(report.to_string())
    .bind(child)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    // another change holds the child; recording the report's OCR never needs it
    let mut holder = db.pool.begin().await?;
    sqlx::query("select 1 from document where id = $1 for update")
        .bind(child)
        .execute(&mut *holder)
        .await?;
    let mut ocr = db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '2s'").execute(&mut *ocr).await?;
    let owner = lock_files_owner(&mut ocr, report).await;
    ocr.rollback().await?;
    holder.rollback().await?;
    let owner = owner.map_err(|e| anyhow::anyhow!("recording OCR waited for a document the report brought in: {e}"))?;
    assert_eq!(owner, Some(BlobOwner::of_document(Some(profile), report)));
    Ok(())
}

/// A caller with no grant on a profile is refused before it waits on the profile row.
#[tokio::test]
async fn a_caller_without_a_grant_is_refused_before_it_waits_on_the_profile() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    tx.commit().await?;
    let profile = f.profile("alex");
    let mut holder = db.pool.begin().await?;
    sqlx::query("select id from profile where id = $1 for update")
        .bind(profile)
        .execute(&mut *holder)
        .await?;
    let stranger = Principal::session(Uuid::new_v4(), f.household_id);
    let mut asking = db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '2s'")
        .execute(&mut *asking)
        .await?;
    let asked = lock_own_permission(&mut asking, &stranger, profile).await;
    asking.rollback().await?;
    holder.rollback().await?;
    match asked {
        Err(error) => assert_eq!(code(error), "profile_not_granted"),
        Ok(_) => anyhow::bail!("a caller with no grant got a permission"),
    }
    Ok(())
}

/// The imaging report filing takes its file lock after the study row, so it never waits for it: a
/// file another write holds sends the import to run again instead of closing a cycle.
#[tokio::test]
async fn a_report_filed_after_its_study_row_never_waits_for_its_file() -> R {
    use ownhealth_core::documents::{NewDocument, create_document_on_locked_profile};
    use ownhealth_core::lock_set::{BlobMode, LockSet};
    use std::time::Duration;

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    tx.commit().await?;
    let profile = f.profile("alex");
    let sha = "ab".repeat(32);
    let mut upload = db.pool.begin().await?;
    LockSet::new()
        .blob(profile, &sha, BlobMode::Exclusive)
        .acquire_unplanned(&mut upload)
        .await?;
    let mut filing = db.pool.begin().await?;
    let doc = NewDocument::upload(f.household_id, Some(profile), &sha, "application/pdf", 10);
    let filed = tokio::time::timeout(
        Duration::from_secs(5),
        create_document_on_locked_profile(&mut filing, &doc),
    )
    .await;
    let filed = match filed {
        Ok(filed) => filed,
        Err(_) => {
            upload.rollback().await?;
            anyhow::bail!("the report filing waited for a file another write holds");
        }
    };
    filing.rollback().await?;
    match filed {
        Err(Error::Lifecycle(message)) => assert!(message.contains("runs again"), "{message}"),
        other => anyhow::bail!("the report filing did not step back: {other:?}"),
    }
    // once the file is free, the filing goes through
    upload.rollback().await?;
    let mut filing = db.pool.begin().await?;
    create_document_on_locked_profile(&mut filing, &doc).await?;
    filing.rollback().await?;
    Ok(())
}

// ------------------------------------------------ notes follow their value (#526) ----

/// Wait until some backend waits for a lock that backend `holder` holds.
async fn until_blocked_by(pool: &sqlx::PgPool, holder: i32) -> R {
    for _ in 0..600 {
        let waiting: bool =
            sqlx::query_scalar("select exists (select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))")
                .bind(holder)
                .fetch_one(pool)
                .await?;
        if waiting {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    anyhow::bail!("no backend waited for backend {holder}")
}

async fn backend_pid(conn: &mut PgConnection) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()").fetch_one(conn).await?)
}

/// The current notes with `body`, by the source they are attached to.
async fn notes_on(conn: &mut PgConnection, body: &str) -> anyhow::Result<Vec<Option<String>>> {
    Ok(
        sqlx::query_scalar("select attach_to from note where body = $1 and status = 'current' order by attach_to")
            .bind(body)
            .fetch_all(conn)
            .await?,
    )
}

/// Versions of a note can share a source. It answers for the live one, and when that one is withdrawn for
/// the withdrawal, never for the version it replaced.
#[tokio::test]
async fn a_shared_source_answers_for_the_live_note_then_for_the_withdrawn_one() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let p = family(&mut c).await?.profile("alex");
    let src = ownhealth_core::provenance::create_src(&mut c, &manual_src()).await?;
    let mut answers = Vec::new();
    for status in ["superseded", "retracted", "current"] {
        sqlx::query(
            "insert into note (profile_id, kind, author_kind, body, src_id, status) \
             values ($1, 'note', 'person', 'Synthetic version', $2, $3)",
        )
        .bind(p)
        .bind(&src)
        .bind(status)
        .execute(&mut *c)
        .await?;
        let resolved = resolve_src(&mut c, &src).await?.expect("the source");
        answers.push(resolved.facts[0]["status"].clone());
    }
    assert_eq!(answers, ["superseded", "retracted", "current"]);
    Ok(())
}

/// Every path that replaces a value goes through one writer, so its notes move whichever path it was.
#[tokio::test]
async fn a_replaced_value_takes_every_current_note_with_it() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let first = commit_observation(
        &mut c,
        &obs(p, "97"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    for (kind, status) in [("journal", "current"), ("note", "current"), ("journal", "retracted")] {
        sqlx::query(
            "insert into note (profile_id, kind, author_kind, attach_to, body, src_id, status) \
             values ($1, $2, 'person', $3, 'Synthetic moving note', $3, $4)",
        )
        .bind(p)
        .bind(kind)
        .bind(&first.src_id)
        .bind(status)
        .execute(&mut *c)
        .await?;
    }
    let second = supersede_observation(
        &mut c,
        first.id,
        &obs(p, "79"),
        &manual_src().into(),
        "person",
        "amended report",
        None,
    )
    .await?;
    let on_second = Some(second.src_id.clone());
    assert_eq!(
        notes_on(&mut c, "Synthetic moving note").await?,
        [on_second.clone(), on_second]
    );
    let linked: i64 = sqlx::query_scalar(
        "select count(*) from note n join note old on old.id = n.supersedes \
         where n.status = 'current' and old.status = 'superseded' and old.superseded_at is not null \
         and old.attach_to = $1 and n.recorded_at = old.recorded_at",
    )
    .bind(&first.src_id)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(linked, 2, "each moved note replaces the one on the old value");
    Ok(())
}

/// A note saved while a correction of its value is open waits for it and goes to the corrected value.
#[tokio::test]
async fn a_note_added_during_a_correction_reaches_the_corrected_value() -> R {
    use ownhealth_core::notes::{NoteIn, add_note};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut setup = db.pool.begin().await?;
    let f = family(&mut setup).await?;
    let p = f.profile("alex");
    let first = commit_observation(
        &mut setup,
        &obs(p, "97"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    setup.commit().await?;

    let mut correction = db.pool.begin().await?;
    let holder = backend_pid(&mut correction).await?;
    let second = supersede_observation(
        &mut correction,
        first.id,
        &obs(p, "79"),
        &manual_src().into(),
        "person",
        "typo",
        None,
    )
    .await?;

    let mut writer = db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '30s'")
        .execute(&mut *writer)
        .await?;
    let perm = effective_permission(&mut writer, &session(&f, "alex"), p).await?;
    let input: NoteIn = serde_json::from_value(json!({
        "profile_id": p, "kind": "note", "body": "Synthetic late note", "attach_to": first.src_id
    }))?;
    let src: SrcRef = manual_src().into();
    let adding = add_note(
        &mut writer,
        &blobs,
        &perm,
        &ownhealth_core::testing::OpensEverySource,
        &input,
        &src,
        None,
        false,
    );
    let release = async {
        let waited = until_blocked_by(&db.pool, holder).await;
        correction.commit().await?;
        waited
    };
    let (added, waited) = tokio::join!(adding, release);
    let added = added?;
    waited?;
    writer.commit().await?;
    assert_eq!(added.note.attach_to.as_deref(), Some(second.src_id.as_str()));
    let mut c = db.pool.acquire().await?;
    assert_eq!(notes_on(&mut c, "Synthetic late note").await?, [Some(second.src_id)]);
    Ok(())
}

/// The other order: a correction that starts while a note is being saved waits for it and moves it.
#[tokio::test]
async fn a_correction_waits_for_a_note_being_saved_and_moves_it() -> R {
    use ownhealth_core::notes::{NoteIn, add_note};

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut setup = db.pool.begin().await?;
    let f = family(&mut setup).await?;
    let p = f.profile("alex");
    let first = commit_observation(
        &mut setup,
        &obs(p, "97"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    setup.commit().await?;

    let mut writer = db.pool.begin().await?;
    let holder = backend_pid(&mut writer).await?;
    let perm = effective_permission(&mut writer, &session(&f, "alex"), p).await?;
    let input: NoteIn = serde_json::from_value(json!({
        "profile_id": p, "kind": "note", "body": "Synthetic early note", "attach_to": first.src_id
    }))?;
    add_note(
        &mut writer,
        &blobs,
        &perm,
        &ownhealth_core::testing::OpensEverySource,
        &input,
        &manual_src().into(),
        None,
        false,
    )
    .await?;

    let mut correction = db.pool.begin().await?;
    sqlx::query("set local lock_timeout = '30s'")
        .execute(&mut *correction)
        .await?;
    let (value, src): (ObservationIn, SrcRef) = (obs(p, "79"), manual_src().into());
    let correcting = supersede_observation(&mut correction, first.id, &value, &src, "person", "typo", None);
    let release = async {
        let waited = until_blocked_by(&db.pool, holder).await;
        writer.commit().await?;
        waited
    };
    let (second, waited) = tokio::join!(correcting, release);
    let second = second?;
    waited?;
    correction.commit().await?;
    let mut c = db.pool.acquire().await?;
    assert_eq!(notes_on(&mut c, "Synthetic early note").await?, [Some(second.src_id)]);
    Ok(())
}

/// A note saved while a correction waits for its value can quote a document the correction did not know of.
/// The correction takes that document before the value too, so a retraction that holds the document gets the
/// value. In the other order each waits for the other.
#[tokio::test]
async fn a_note_saved_while_a_correction_waits_brings_its_document_before_the_value() -> R {
    let db = TestDb::new().await?;
    let mut setup = db.pool.begin().await?;
    let f = family(&mut setup).await?;
    let p = f.profile("alex");
    let manual: SrcRef = manual_src().into();
    let first = commit_observation(&mut setup, &obs(p, "97"), &manual, CommitOptions::new("person")).await?;
    let previous = get_observation(&mut setup, first.id).await?.expect("the value");
    let quoted: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, flags) \
         values ($1, $2, decode(repeat('ab', 32), 'hex'), 'synthetic.pdf', 'application/pdf', 3, '{}') returning id",
    )
    .bind(f.household_id)
    .bind(p)
    .fetch_one(&mut *setup)
    .await?;
    sqlx::query(
        "insert into src (id, profile_id, kind, document_id, page_no, actor_kind) \
         values ('src_synthetic_page', $1, 'document_region', $2, 1, 'system')",
    )
    .bind(p)
    .bind(quoted)
    .execute(&mut *setup)
    .await?;
    setup.commit().await?;

    // the note writer holds the value, as every note writer does, and its note is not saved yet
    let hold = "select id from observation where id = $1 for share";
    let mut writer = db.pool.begin().await?;
    let writer_pid = backend_pid(&mut writer).await?;
    sqlx::query(hold).bind(first.id).execute(&mut *writer).await?;
    let note: Uuid = sqlx::query_scalar(
        "insert into note (profile_id, kind, author_kind, attach_to, body, src_id) \
         values ($1, 'note', 'person', $2, 'Synthetic quoting note', $2) returning id",
    )
    .bind(p)
    .bind(&first.src_id)
    .fetch_one(&mut *writer)
    .await?;
    sqlx::query(
        "insert into note_quote (note_id, position, src_id, document_id, page_no, quoted_text) \
         values ($1, 0, 'src_synthetic_page', $2, 1, 'Synthetic')",
    )
    .bind(note)
    .bind(quoted)
    .execute(&mut *writer)
    .await?;
    // a second holder of the value keeps the correction waiting until the retraction has the document
    let mut reader = db.pool.begin().await?;
    let reader_pid = backend_pid(&mut reader).await?;
    sqlx::query(hold).bind(first.id).execute(&mut *reader).await?;

    let mut correction = db.pool.begin().await?;
    // what the caller wrote before stays when the correction lets its own locks go and starts over
    sqlx::query("insert into note (profile_id, kind, author_kind, body) values ($1, 'note', 'person', 'Synthetic earlier write')")
        .bind(p)
        .execute(&mut *correction)
        .await?;
    let timing = previous.timing();
    let correcting = correct_observation(
        &mut correction,
        &previous,
        obs(p, "79"),
        &manual,
        "typo",
        f.user("alex"),
        &timing,
    );
    let pool = &db.pool;
    let retraction = async move {
        until_blocked_by(pool, writer_pid).await?;
        writer.commit().await?;
        until_blocked_by(pool, reader_pid).await?;
        let mut retraction = pool.begin().await?;
        let holder = backend_pid(&mut retraction).await?;
        sqlx::query("select id from document where id = $1 for update")
            .bind(quoted)
            .execute(&mut *retraction)
            .await?;
        reader.commit().await?;
        until_blocked_by(pool, holder).await?;
        // what a retraction takes after its document: the waiting correction has let the value go
        sqlx::query("select id from observation where id = $1 for update")
            .bind(first.id)
            .execute(&mut *retraction)
            .await?;
        retraction.commit().await?;
        anyhow::Ok(())
    };
    let (second, retracted) = tokio::join!(correcting, retraction);
    let second = second.expect("the correction holds the quoted document before the value");
    retracted?;
    correction.commit().await?;
    let mut c = db.pool.acquire().await?;
    assert_eq!(notes_on(&mut c, "Synthetic quoting note").await?, [Some(second.src_id)]);
    let quotes: Vec<Uuid> = sqlx::query_scalar(
        "select q.document_id from note_quote q join note n on n.id = q.note_id where n.status = 'current'",
    )
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(quotes, [quoted], "the moved note keeps its quote");
    assert_eq!(notes_on(&mut c, "Synthetic earlier write").await?, [None]);
    Ok(())
}

/// 1909 retires the originals that corrections before it left current, and nothing it is not sure of.
#[tokio::test]
async fn migration_1909_keeps_one_note_of_each_copied_pair() -> R {
    let db = TestDb::empty().await?;
    let all = migrate::embedded()?;
    let before: Vec<_> = all.iter().filter(|m| m.version < 1909).cloned().collect();
    migrate::migrate(&db.pool, &before).await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let p = f.profile("alex");
    let mut values = vec![
        commit_observation(
            &mut c,
            &obs(p, "97"),
            &manual_src().into(),
            CommitOptions::new("person"),
        )
        .await?,
    ];
    for value in ["98", "99"] {
        let old = values[values.len() - 1].id;
        let next = supersede_observation(
            &mut c,
            old,
            &obs(p, value),
            &manual_src().into(),
            "person",
            "typo",
            None,
        )
        .await?;
        values.push(next);
    }
    let unrelated = commit_observation(
        &mut c,
        &obs_with(p, "5", "glucose", "2345-7", "2026-09-14"),
        &manual_src().into(),
        CommitOptions::new("person"),
    )
    .await?;
    // (attached to, body, recorded, retired by 1909)
    let on = |n: usize| values[n].src_id.as_str();
    let rows = [
        (on(0), "Synthetic copied twice", "2026-10-01T08:00:00Z", true),
        (on(1), "Synthetic copied twice", "2026-10-01T08:00:00Z", true),
        (on(2), "Synthetic copied twice", "2026-10-01T08:00:00Z", false),
        (on(1), "Synthetic pair", "2026-10-02T08:00:00Z", false),
        (on(2), "Synthetic pair, edited", "2026-10-02T08:00:00Z", false),
        (on(1), "Synthetic written again", "2026-10-03T08:00:00Z", false),
        (on(2), "Synthetic written again", "2026-10-04T08:00:00Z", false),
        (on(0), "Synthetic elsewhere", "2026-10-05T08:00:00Z", false),
        (
            unrelated.src_id.as_str(),
            "Synthetic elsewhere",
            "2026-10-05T08:00:00Z",
            false,
        ),
    ];
    let mut expected = Vec::new();
    for (src, body, recorded, retired) in rows {
        let id: Uuid = sqlx::query_scalar(
            "insert into note (profile_id, kind, author_kind, attach_to, body, recorded_at, src_id) \
             values ($1, 'journal', 'person', $2, $3, $4::text::timestamptz, $2) returning id",
        )
        .bind(p)
        .bind(src)
        .bind(body)
        .bind(recorded)
        .fetch_one(&mut *c)
        .await?;
        expected.push((id, retired));
    }
    drop(c);

    assert!(migrate::migrate(&db.pool, &all).await?.contains(&1909));
    for (n, (id, retired)) in expected.into_iter().enumerate() {
        let (status, reason, stamped, linked): (String, Option<String>, bool, bool) = sqlx::query_as(
            "select status, status_reason, superseded_at is not null, supersedes is not null from note where id = $1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        let want = if retired { "superseded" } else { "current" };
        assert_eq!((status.as_str(), stamped, linked), (want, retired, false), "note {n}");
        let moved = retired.then_some("superseded");
        assert_eq!(reason.as_deref(), moved, "note {n}");
    }
    Ok(())
}
