//! The upload dispatcher and the sensitive-document rule (`core/documents.py`).

mod common;

use common::*;
use ownhealth_core::Error;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::documents::{StoredFile, dispatch_upload, document_is_sensitive};
use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
use ownhealth_core::testing::TestDb;
use serde_json::json;

fn stored(blobs: &BlobStore, name: &str, bytes: &[u8]) -> anyhow::Result<StoredFile> {
    Ok(StoredFile {
        filename: name.into(),
        sha256: blobs.put_bytes(
            &ownhealth_core::blobs::Claim::unclaimed("test"),
            ownhealth_core::blobs::BlobOwner::Reference,
            bytes,
        )?,
        size: bytes.len() as i64,
    })
}

#[tokio::test]
async fn uploads_become_documents_and_jobs_once() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, p) = (f.household_id, f.profile("alex"));
    let pdf = stored(&blobs, "labnorte.pdf", b"%PDF-1.4 synthetic")?;
    let out = dispatch_upload(&mut c, &blobs, hh, p, std::slice::from_ref(&pdf), None).await?;
    let item = &out["items"][0];
    let keys: Vec<&String> = item.as_object().map(|m| m.keys().collect()).unwrap_or_default();
    assert_eq!(
        keys,
        ["filename", "kind", "sha256", "document_id", "duplicate", "job_id"]
    );
    assert!(item["kind"] == "pdf" && item["duplicate"] == false && item["job_id"].is_i64());
    let again = dispatch_upload(&mut c, &blobs, hh, p, &[pdf], None).await?;
    assert_eq!(again["items"][0]["duplicate"], true);
    assert_eq!(again["items"][0]["document_id"], item["document_id"]);
    assert!(again["items"][0].get("job_id").is_none());
    let sources: i64 = sqlx::query_scalar("select count(*) from document_source")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(sources, 2);

    let vcf = stored(&blobs, "x.vcf.gz", b"\x1f\x8bsynthetic")?;
    let e = dispatch_upload(&mut c, &blobs, hh, p, std::slice::from_ref(&vcf), None).await;
    assert!(
        matches!(&e, Err(Error::Upload(m)) if m.contains("genome-facts.json")),
        "{e:?}"
    );
    let facts = stored(
        &blobs,
        "genome-facts.json",
        br#"{"schema": "ownhealth.genome-facts/1"}"#,
    )?;
    let out = dispatch_upload(&mut c, &blobs, hh, p, &[facts, vcf.clone()], None).await?;
    assert_eq!(out["items"][1]["attached_to"], "genome_facts");
    let payload: serde_json::Value = sqlx::query_scalar("select payload from job where kind = 'import.genome_facts'")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(payload["files"], json!({"x.vcf.gz": vcf.sha256}));
    let txt = stored(&blobs, "notes.txt", b"hello")?;
    assert!(matches!(
        dispatch_upload(&mut c, &blobs, hh, p, &[txt], None).await,
        Err(Error::Upload(_))
    ));
    Ok(())
}

/// An upload whose bytes sit in the plain layout of an install from before the keys: the dispatcher
/// reads its head for the profile, which hashes such a file once. That runs off the async runtime, so
/// a large legacy file never holds up the requests the runtime serves.
#[tokio::test]
async fn the_upload_sniff_checks_a_legacy_plain_file_off_the_runtime() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    assert!(blobs.seals());
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    // bytes of its own, so no other test hashes the same file
    let text = format!("%PDF-1.4 LabNorte report {}", uuid::Uuid::new_v4());
    let pdf = stored(&blobs, "labnorte.pdf", text.as_bytes())?;
    let p = f.profile("alex");
    let out = dispatch_upload(&mut c, &blobs, f.household_id, p, std::slice::from_ref(&pdf), None).await?;
    assert_eq!(out["items"][0]["kind"], "pdf");
    let on = ownhealth_core::blobs::plain_hashed_on(&pdf.sha256);
    assert!(!on.is_empty(), "the legacy file was never checked");
    let here = std::thread::current().name().map(str::to_string);
    assert!(
        on.iter().all(|t| Some(t) != here.as_ref()),
        "hashed on the runtime's own thread: {on:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_document_with_a_sensitive_value_is_sensitive() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (doc, _) = lab_document(&mut c, &blobs, &f, "alex").await?;
    assert!(!document_is_sensitive(&mut c, doc).await?);
    let o = ObservationIn {
        document_id: Some(doc),
        sensitivity: vec!["sexual_health".into()],
        ..obs(f.profile("alex"), "1")
    };
    commit_observation(&mut c, &o, &manual_src().into(), CommitOptions::new("person")).await?;
    assert!(document_is_sensitive(&mut c, doc).await?);
    Ok(())
}

#[tokio::test]
async fn concurrent_uploads_of_the_same_bytes_return_one_document() -> R {
    use ownhealth_core::documents::{NewDocument, create_document};
    use sqlx::Connection;
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, p) = (f.household_id, f.profile("alex"));
    let sha = "ab".repeat(32);
    let mut a = db.pool.acquire().await?;
    let mut tx = a.begin().await?;
    let first = create_document(&mut tx, &NewDocument::upload(hh, Some(p), &sha, "application/pdf", 3)).await?;
    // The second upload selects before the first commits, then meets its row on insert.
    let pool = db.pool.clone();
    let second = tokio::spawn(async move {
        let mut b = pool.acquire().await?;
        let sha = "ab".repeat(32);
        anyhow::Ok(create_document(&mut b, &NewDocument::upload(hh, Some(p), &sha, "application/pdf", 3)).await?)
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    tx.commit().await?;
    let second = second.await??;
    assert!(first.created && !second.created && !second.reactivated);
    assert_eq!(second.id, first.id);
    let sources: i64 = sqlx::query_scalar("select count(*) from document_source where document_id = $1")
        .bind(first.id)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(sources, 2);
    Ok(())
}

/// Removes `profile`'s upload of `sha` in a transaction of its own, as an importer does once it released it.
async fn remove_released_upload(c: &mut sqlx::PgConnection, blobs: &BlobStore, profile: uuid::Uuid, sha: &str) -> R {
    use sqlx::Connection;
    let mut tx = c.begin().await?;
    ownhealth_core::blobs::remove_unheld_upload(&mut tx, blobs, profile, sha).await?;
    tx.commit().await?;
    Ok(())
}

/// Removing a released upload waits for an upload of the same bytes that holds the profile's blob
/// lock, and then sees the document it committed: the file stays.
#[tokio::test]
async fn removing_a_released_upload_waits_for_an_upload_of_the_same_bytes() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use sqlx::Connection;
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, alex) = (f.household_id, f.profile("alex"));
    let sha = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        b"%PDF synthetic LabNorte report",
    )?;
    // A second upload of the bytes files its document; filing holds the blob lock until it commits.
    let mut u = db.pool.acquire().await?;
    let mut upload = u.begin().await?;
    create_document(
        &mut upload,
        &NewDocument::upload(hh, Some(alex), &sha, "application/pdf", 30),
    )
    .await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *upload)
        .await?;
    let removal = remove_released_upload(&mut c, &blobs, alex, &sha);
    let commit = async {
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "select exists (select 1 from pg_stat_activity where datname = current_database() \
                     and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
                )
                .bind(holder)
                .fetch_one(&db.pool)
                .await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the removal did not wait for the upload"))??;
        upload.commit().await?;
        anyhow::Ok(())
    };
    let (removed, committed) = tokio::join!(removal, commit);
    committed?;
    removed?;
    assert!(
        blobs.exists(BlobOwner::Profile(alex), &sha),
        "the removal deleted the file an upload had just filed"
    );
    Ok(())
}

/// The backend pid of `conn`'s session.
async fn backend(conn: &mut sqlx::PgConnection) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()").fetch_one(conn).await?)
}

/// Whether a session waits for a lock `holder` holds, within three seconds.
async fn waits_for(pool: &sqlx::PgPool, holder: i32) -> anyhow::Result<bool> {
    for _ in 0..200 {
        let waiting: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(holder)
        .fetch_one(pool)
        .await?;
        if waiting {
            return Ok(true);
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    Ok(false)
}

const BUNDLE: &[u8] = br#"{"resourceType": "Bundle", "type": "collection", "entry": []}"#;

/// An arrival of a structured file claims its bytes before it reads them and holds the claim until it
/// commits, as a PDF's arrival does: a removal of a released upload of the same bytes waits for it,
/// then sees its import job, and the file stays.
#[tokio::test]
async fn a_removal_waits_for_the_arrival_of_a_structured_file() -> R {
    use ownhealth_core::arrive::{Arrival, arrive};
    use ownhealth_core::blobs::BlobOwner;
    use sqlx::Connection;
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, alex) = (f.household_id, f.profile("alex"));
    let sha = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        BUNDLE,
    )?;
    let mut a = db.pool.acquire().await?;
    let mut arriving = a.begin().await?;
    let arrival = Arrival {
        filename: Some("bundle.json"),
        ..Arrival::new(hh, alex, "folder", &sha, BUNDLE.len() as i64)
    };
    let arrived = arrive(&mut arriving, &blobs, &arrival).await?;
    let holder = backend(&mut arriving).await?;
    let removal = remove_released_upload(&mut c, &blobs, alex, &sha);
    let commit = async {
        let waited = waits_for(&db.pool, holder).await?;
        arriving.commit().await?;
        anyhow::Ok(waited)
    };
    let (removed, waited) = tokio::join!(removal, commit);
    let waited = waited?;
    removed?;
    assert!(
        blobs.exists(BlobOwner::Profile(alex), &sha),
        "the removal deleted the file of an arrival it did not wait for ({arrived:?}, waited: {waited})"
    );
    Ok(())
}

/// An inbox writes the bytes under their claim, in the transaction that then files the arrival: a
/// removal that runs between the write and the arrival waits for that transaction, so the arrival
/// finds its file and the file stays.
#[tokio::test]
async fn a_removal_waits_between_an_inbox_write_and_its_arrival() -> R {
    use ownhealth_core::arrive::{Arrival, arrive, store_bytes};
    use ownhealth_core::blobs::BlobOwner;
    use sqlx::Connection;
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, alex) = (f.household_id, f.profile("alex"));
    let mut a = db.pool.acquire().await?;
    let mut inbound = a.begin().await?;
    let (sha, size) = store_bytes(&mut inbound, &blobs, BlobOwner::Profile(alex), BUNDLE.to_vec()).await?;
    let holder = backend(&mut inbound).await?;
    let removal = remove_released_upload(&mut c, &blobs, alex, &sha);
    let filing = async {
        let waited = waits_for(&db.pool, holder).await?;
        let arrival = Arrival {
            filename: Some("bundle.json"),
            ..Arrival::new(hh, alex, "email", &sha, size as i64)
        };
        let arrived = arrive(&mut inbound, &blobs, &arrival).await;
        inbound.commit().await?;
        anyhow::Ok((waited, arrived))
    };
    let (removed, filed) = tokio::join!(removal, filing);
    let (waited, arrived) = filed?;
    removed?;
    let arrived = arrived.map_err(|e| anyhow::anyhow!("the arrival lost its file (waited: {waited}): {e}"))?;
    assert!(
        blobs.exists(BlobOwner::Profile(alex), &sha),
        "the removal deleted the file an inbox had written ({arrived:?}, waited: {waited})"
    );
    Ok(())
}

/// In a store that does not seal, every profile reads one plain copy of the bytes. A removal of one
/// profile's released upload leaves that copy while a writer of another profile claims the same bytes,
/// and never waits for that writer.
#[tokio::test]
async fn a_removal_leaves_the_plain_copy_another_profile_s_writer_claims() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    use sqlx::Connection;
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, alex, lucia) = (f.household_id, f.profile("alex"), f.profile("lucia"));
    let bytes = b"%PDF synthetic plain report";
    let sha = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        bytes,
    )?;
    // Lucía's upload of the same bytes files its document and holds its claim until it commits.
    let mut u = db.pool.acquire().await?;
    let mut upload = u.begin().await?;
    blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(lucia),
        bytes,
    )?;
    create_document(
        &mut upload,
        &NewDocument::upload(hh, Some(lucia), &sha, "application/pdf", bytes.len() as i64),
    )
    .await?;
    let removed = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        remove_released_upload(&mut c, &blobs, alex, &sha),
    )
    .await;
    upload.commit().await?;
    removed
        .map_err(|_| anyhow::anyhow!("the removal waited for a writer of another profile"))?
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    assert!(
        blobs.exists(BlobOwner::Profile(lucia), &sha),
        "the removal of Alex's upload deleted the plain copy Lucía's upload had just filed"
    );
    Ok(())
}

/// A document row of `profile` naming bytes of its own, for a page to hang from.
async fn bare_document(
    c: &mut sqlx::PgConnection,
    household: uuid::Uuid,
    profile: uuid::Uuid,
) -> anyhow::Result<uuid::Uuid> {
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
         values ($1, $2, decode($3, 'hex'), 'informe.pdf', 'application/pdf', 3, 'other') returning id",
    )
    .bind(household)
    .bind(profile)
    .bind(ownhealth_core::ids::token_hex(32))
    .fetch_one(c)
    .await?)
}

#[tokio::test]
async fn file_permissions_are_batched_and_keep_profile_scope_and_sensitivity_rules() -> R {
    use ownhealth_core::access::{Principal, effective_permission, scope_set};
    use ownhealth_core::documents::{file_opens, files_open};

    let db = TestDb::new().await?;
    let mut conn = db.pool.acquire().await?;
    let f = family(&mut conn).await?;
    let alex = f.profile("alex");
    let other = bare_document(&mut conn, f.household_id, alex).await?;
    let lab = bare_document(&mut conn, f.household_id, alex).await?;
    let sensitive = bare_document(&mut conn, f.household_id, alex).await?;
    let cgm = bare_document(&mut conn, f.household_id, alex).await?;
    let foreign = bare_document(&mut conn, f.household_id, f.profile("lucia")).await?;
    let missing = uuid::Uuid::new_v4();
    for (id, doc_type, flags) in [
        (lab, "lab_report", json!({})),
        (sensitive, "other", json!({"sensitive": true})),
        (cgm, "other", json!({"cgm_csv": true})),
    ] {
        sqlx::query("update document set doc_type = $1, flags = $2 where id = $3")
            .bind(doc_type)
            .bind(flags)
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }

    let principal = Principal::session(f.user("alex"), f.household_id);
    let owner = effective_permission(&mut conn, &principal, alex).await?;
    let docs = [other, lab, sensitive, cgm, foreign, missing, other];
    let mut tx = db.pool.begin().await?;
    // PostgreSQL counts each primitive index scan of an array lookup separately.
    // Force sequential scans and count document table scans inside this transaction only.
    sqlx::raw_sql("set local enable_indexscan = off; set local enable_bitmapscan = off;")
        .execute(&mut *tx)
        .await?;
    let scans = "select seq_scan from pg_stat_xact_user_tables where relid = 'document'::regclass";
    let before: i64 = sqlx::query_scalar(scans).fetch_one(&mut *tx).await?;
    let open = files_open(&mut tx, &owner, &docs).await?;
    assert_eq!(open, [other, lab, sensitive, cgm].into_iter().collect());
    let after: i64 = sqlx::query_scalar(scans).fetch_one(&mut *tx).await?;
    assert_eq!(after - before, 1, "all document metadata should use one scan");

    let mut limited = owner;
    limited.scopes = scope_set(["read:records"]);
    let open = files_open(&mut tx, &limited, &docs).await?;
    assert_eq!(open, std::collections::BTreeSet::from([other]));
    for id in docs {
        assert_eq!(file_opens(&mut tx, &limited, id).await?, open.contains(&id));
    }
    Ok(())
}

/// The bytes of a released upload that another row also names (an imaging zip, a rendered page, any
/// blob column the backup and the seal job count) stay after the upload is removed: a row of the same
/// profile keeps the profile's copy, a row of another profile keeps the plain copy. With no other row
/// left, the upload's file goes.
#[tokio::test]
async fn removing_a_released_upload_keeps_the_bytes_any_blob_column_names() -> R {
    use ownhealth_core::blobs::BlobOwner;
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    assert!(blobs.seals());
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, alex, lucia) = (f.household_id, f.profile("alex"), f.profile("lucia"));

    // the same profile's imaging zip
    let zip = format!("PK imaging LabNorte {}", uuid::Uuid::new_v4());
    let sha = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        zip.as_bytes(),
    )?;
    sqlx::query(
        "insert into imaging_import (profile_id, zip_blob, size_bytes, files) values ($1, decode($2, 'hex'), $3, 1)",
    )
    .bind(alex)
    .bind(&sha)
    .bind(zip.len() as i64)
    .execute(&mut *c)
    .await?;
    remove_released_upload(&mut c, &blobs, alex, &sha).await?;
    assert!(
        blobs.exists(BlobOwner::Profile(alex), &sha),
        "the imaging zip lost its file"
    );
    // nothing else names it: the file goes
    sqlx::query("delete from imaging_import where zip_blob = decode($1, 'hex')")
        .bind(&sha)
        .execute(&mut *c)
        .await?;
    remove_released_upload(&mut c, &blobs, alex, &sha).await?;
    assert!(
        !blobs.exists(BlobOwner::Profile(alex), &sha),
        "an unheld upload kept its file"
    );

    // a rendered page of the same profile's document
    let png = format!("PNG page LabNorte {}", uuid::Uuid::new_v4());
    let sha = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        png.as_bytes(),
    )?;
    let doc = bare_document(&mut c, hh, alex).await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, image_blob) \
         values ($1, 1, 595, 842, true, decode($2, 'hex'))",
    )
    .bind(doc)
    .bind(&sha)
    .execute(&mut *c)
    .await?;
    remove_released_upload(&mut c, &blobs, alex, &sha).await?;
    assert!(
        blobs.exists(BlobOwner::Profile(alex), &sha),
        "the page image lost its file"
    );

    // a rendered page of another profile's document, over a plain copy from before the keys
    let png = format!("PNG page LabNorte {}", uuid::Uuid::new_v4());
    let sha = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        png.as_bytes(),
    )?;
    assert_eq!(
        blobs.put_bytes(
            &ownhealth_core::blobs::Claim::unclaimed("test"),
            BlobOwner::Reference,
            png.as_bytes()
        )?,
        sha
    );
    let doc = bare_document(&mut c, hh, lucia).await?;
    sqlx::query(
        "insert into document_page (document_id, page_no, width_pt, height_pt, text_layer_ok, words_blob) \
         values ($1, 1, 595, 842, true, decode($2, 'hex'))",
    )
    .bind(doc)
    .bind(&sha)
    .execute(&mut *c)
    .await?;
    remove_released_upload(&mut c, &blobs, alex, &sha).await?;
    assert!(
        blobs.exists(BlobOwner::Reference, &sha),
        "another profile's page lost the plain copy"
    );
    assert!(
        !blobs.is_sealed(BlobOwner::Profile(alex), &sha)?,
        "the upload kept a copy no row of its profile names"
    );
    Ok(())
}

async fn a_legacy_inbox_item_keeps_its_upload(linked_document: bool) -> R {
    use ownhealth_core::blobs::BlobOwner;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let alex = f.profile("alex");
    let inbox_profile = if linked_document { f.profile("sam") } else { alex };
    let source: uuid::Uuid = sqlx::query_scalar(
        "insert into source (household_id, profile_id, kind, label)          values ($1, $2, 'folder', 'LabNorte inbox') returning id",
    )
    .bind(f.household_id)
    .bind(inbox_profile)
    .fetch_one(&mut *c)
    .await?;
    let document = if linked_document {
        Some(bare_document(&mut c, f.household_id, alex).await?)
    } else {
        None
    };
    // The inbox item holds the raw file. The document, if linked, holds a different file.
    let sha = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        b"LabNorte inbox arrival",
    )?;
    sqlx::query(
        "insert into source_item (source_id, external_id, blob_sha256, document_id)          values ($1, 'legacy-arrival', decode($2, 'hex'), $3)",
    )
    .bind(source)
    .bind(&sha)
    .bind(document)
    .execute(&mut *c)
    .await?;

    remove_released_upload(&mut c, &blobs, alex, &sha).await?;
    assert!(
        blobs.exists(BlobOwner::Profile(alex), &sha),
        "the legacy inbox item lost its sealed upload"
    );
    if linked_document {
        let other_sha = blobs.put_bytes(
            &ownhealth_core::blobs::Claim::unclaimed("test"),
            BlobOwner::Profile(inbox_profile),
            b"LabNorte inbox arrival",
        )?;
        assert_eq!(sha, other_sha);
        remove_released_upload(&mut c, &blobs, inbox_profile, &sha).await?;
        assert!(!blobs.exists(BlobOwner::Profile(inbox_profile), &sha));
    }

    sqlx::query("update source_item set raw_released_at = now() where source_id = $1")
        .bind(source)
        .execute(&mut *c)
        .await?;
    remove_released_upload(&mut c, &blobs, alex, &sha).await?;
    assert!(!blobs.exists(BlobOwner::Profile(alex), &sha));
    Ok(())
}

#[tokio::test]
async fn a_legacy_inbox_item_keeps_the_upload_for_its_document_profile() -> R {
    a_legacy_inbox_item_keeps_its_upload(true).await
}

#[tokio::test]
async fn a_legacy_inbox_item_keeps_the_upload_for_its_inbox_profile() -> R {
    a_legacy_inbox_item_keeps_its_upload(false).await
}

async fn a_legacy_mail_upload_keeps_only_its_released_profile_copy(released: bool) -> R {
    use ownhealth_core::blobs::BlobOwner;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, alex, sam) = (f.household_id, f.profile("alex"), f.profile("sam"));
    let source: uuid::Uuid = sqlx::query_scalar(
        "insert into source (household_id, profile_id, kind, label) \
         values ($1, $2, 'email', 'LabNorte mail') returning id",
    )
    .bind(hh)
    .bind(sam)
    .fetch_one(&mut *c)
    .await?;
    let documents = if released {
        vec![
            bare_document(&mut c, hh, alex).await?,
            bare_document(&mut c, hh, alex).await?,
        ]
    } else {
        Vec::new()
    };
    let raw = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Reference,
        b"LabNorte original email",
    )?;
    let quarantine: uuid::Uuid = sqlx::query_scalar(
        "insert into quarantine_item (household_id, source_id, raw_blob, reason, status, released_document_ids) \
         values ($1, $2, decode($3, 'hex'), 'sender_not_allowed', $4, $5) returning id",
    )
    .bind(hh)
    .bind(source)
    .bind(raw)
    .bind(if released { "released" } else { "held" })
    .bind(released.then_some(documents))
    .fetch_one(&mut *c)
    .await?;
    let bytes = b"LabNorte mail attachment";
    let sha = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(sam),
        bytes,
    )?;
    assert_eq!(
        blobs.put_bytes(
            &ownhealth_core::blobs::Claim::unclaimed("test"),
            BlobOwner::Profile(alex),
            bytes
        )?,
        sha
    );
    sqlx::query(
        "insert into source_item (source_id, external_id, blob_sha256, quarantine_id) \
         values ($1, 'legacy-mail', decode($2, 'hex'), $3)",
    )
    .bind(source)
    .bind(&sha)
    .bind(quarantine)
    .execute(&mut *c)
    .await?;

    remove_released_upload(&mut c, &blobs, sam, &sha).await?;
    assert!(
        !blobs.exists(BlobOwner::Profile(sam), &sha),
        "the inbox profile has no claim to this copy"
    );
    remove_released_upload(&mut c, &blobs, alex, &sha).await?;
    assert_eq!(blobs.exists(BlobOwner::Profile(alex), &sha), released);
    Ok(())
}

#[tokio::test]
async fn held_legacy_mail_does_not_hold_a_profile_copy_of_the_upload() -> R {
    a_legacy_mail_upload_keeps_only_its_released_profile_copy(false).await
}

#[tokio::test]
async fn released_legacy_mail_holds_the_upload_for_its_documents_profile() -> R {
    a_legacy_mail_upload_keeps_only_its_released_profile_copy(true).await
}

/// Lock a document for a move as `assign_document` does, and return the locks and the owner it had: the
/// owner a move passes to `rekey_document`, `None` for a document that was never filed.
async fn lock_for_move(
    tx: &mut sqlx::PgConnection,
    document: uuid::Uuid,
    to: uuid::Uuid,
) -> anyhow::Result<(ownhealth_core::review_locks::DocumentState, Option<uuid::Uuid>)> {
    let locked = ownhealth_core::review_locks::lock_document_for_change(&mut *tx, document, Some(to)).await?;
    let owner = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(document)
        .fetch_one(&mut *tx)
        .await?;
    Ok((locked, owner))
}

/// How a legacy inbox item reaches the document that moves.
#[derive(Clone, Copy, PartialEq)]
enum LegacyLink {
    /// The item links the document, which has a profile.
    Linked,
    /// The item links no document; its released mail released only this document.
    ReleasedMail,
    /// The item links the document, which has no profile yet: the item reads as its inbox's profile.
    UnfiledDocument,
}

/// A legacy inbox item reads its raw file as the profile `blobs::BLOB_COLUMNS` resolves for it. When the
/// document it resolves through moves, the profile it resolves to after the move gets that file too,
/// read from the profile it resolved to before. A later duplicate arrival for the profile it left
/// releases that profile's copy, and the inbox item can still read its file.
async fn a_moved_document_keeps_its_legacy_inbox_file(link: LegacyLink) -> R {
    use ownhealth_core::blobs::BlobOwner;
    use sqlx::Connection;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, alex, sam) = (f.household_id, f.profile("alex"), f.profile("sam"));
    let source: uuid::Uuid = sqlx::query_scalar(
        "insert into source (household_id, profile_id, kind, label) \
         values ($1, $2, 'folder', 'LabNorte inbox') returning id",
    )
    .bind(hh)
    .bind((link != LegacyLink::ReleasedMail).then_some(alex))
    .fetch_one(&mut *c)
    .await?;
    let document = bare_document(&mut c, hh, alex).await?;
    if link == LegacyLink::UnfiledDocument {
        sqlx::query("update document set profile_id = null where id = $1")
            .bind(document)
            .execute(&mut *c)
            .await?;
    }
    // The inbox item holds the raw file, sealed for alex. The document holds a different file.
    let bytes = b"LabNorte inbox arrival before the move";
    let raw = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        bytes,
    )?;
    let mail: Option<uuid::Uuid> = if link == LegacyLink::ReleasedMail {
        let original = blobs.put_bytes(
            &ownhealth_core::blobs::Claim::unclaimed("test"),
            BlobOwner::Reference,
            b"LabNorte released original",
        )?;
        Some(
            sqlx::query_scalar(
                "insert into quarantine_item (household_id, source_id, raw_blob, reason, status, \
                 released_document_ids) values ($1, $2, decode($3, 'hex'), 'sender_not_allowed', 'released', \
                 array[$4]::uuid[]) returning id",
            )
            .bind(hh)
            .bind(source)
            .bind(original)
            .bind(document)
            .fetch_one(&mut *c)
            .await?,
        )
    } else {
        None
    };
    sqlx::query(
        "insert into source_item (source_id, external_id, blob_sha256, document_id, quarantine_id) \
         values ($1, 'legacy-arrival', decode($2, 'hex'), $3, $4)",
    )
    .bind(source)
    .bind(&raw)
    .bind((link != LegacyLink::ReleasedMail).then_some(document))
    .bind(mail)
    .execute(&mut *c)
    .await?;
    // Rows that no profile reads through the document: mail still held, a row filed to its own
    // profile, and a released raw file. Older rows keep their raw file in the plain layout.
    let held_raw = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Reference,
        b"LabNorte held original",
    )?;
    let quarantine: uuid::Uuid = sqlx::query_scalar(
        "insert into quarantine_item (household_id, source_id, raw_blob, reason, status) \
         values ($1, $2, decode($3, 'hex'), 'sender_not_allowed', 'held') returning id",
    )
    .bind(hh)
    .bind(source)
    .bind(held_raw)
    .fetch_one(&mut *c)
    .await?;
    let held = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Reference,
        b"LabNorte mail still held",
    )?;
    let filed = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Reference,
        b"LabNorte arrival filed to its profile",
    )?;
    let released = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        b"LabNorte arrival already released",
    )?;
    sqlx::query(
        "insert into source_item (source_id, external_id, blob_sha256, document_id, quarantine_id, profile_id, \
         raw_released_at) \
         values ($1, 'legacy-held', decode($2, 'hex'), $5, $6, null, null), \
                ($1, 'filed', decode($3, 'hex'), $5, null, $7, null), \
                ($1, 'legacy-released', decode($4, 'hex'), $5, null, null, now())",
    )
    .bind(source)
    .bind(&held)
    .bind(&filed)
    .bind(&released)
    .bind(document)
    .bind(quarantine)
    .bind(alex)
    .execute(&mut *c)
    .await?;

    // the move, as assign_document runs it
    let mut tx = c.begin().await?;
    let (locked, from) = lock_for_move(&mut tx, document, sam).await?;
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(sam)
        .bind(document)
        .execute(&mut *tx)
        .await?;
    ownhealth_core::documents::rekey_document(&mut tx, &blobs, &locked, document, from, Some(sam)).await?;
    tx.commit().await?;
    // the removal the move queues lists the raw file too, so its copy under the old owner goes once no
    // row of that owner names it
    let listed: Vec<serde_json::Value> = sqlx::query_scalar("select payload -> 'blobs' from job where kind = $1")
        .bind(ownhealth_core::documents::DROP_MOVED_JOB)
        .fetch_all(&mut *c)
        .await?;
    assert!(
        listed
            .iter()
            .any(|blobs| blobs.as_array().is_some_and(|b| b.contains(&json!(raw)))),
        "the drop job does not list the moved inbox raw file: {listed:?}"
    );

    // a duplicate arrival of the same bytes for the profile the item resolved to before the move
    assert_eq!(
        blobs.put_bytes(
            &ownhealth_core::blobs::Claim::unclaimed("test"),
            BlobOwner::Profile(alex),
            bytes
        )?,
        raw
    );
    remove_released_upload(&mut c, &blobs, alex, &raw).await?;
    assert_eq!(
        blobs.get_bytes(BlobOwner::Profile(sam), &raw)?,
        bytes,
        "the moved document's legacy inbox item lost its raw file"
    );
    for (sha, what) in [
        (&held, "held mail"),
        (&filed, "a row filed to its own profile"),
        (&released, "a released raw file"),
    ] {
        assert!(
            !blobs.is_sealed(BlobOwner::Profile(sam), sha)?,
            "the move copied {what} to the new profile"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_moved_document_keeps_its_legacy_inbox_file_readable() -> R {
    a_moved_document_keeps_its_legacy_inbox_file(LegacyLink::Linked).await
}

#[tokio::test]
async fn a_moved_document_keeps_its_released_mail_inbox_file_readable() -> R {
    a_moved_document_keeps_its_legacy_inbox_file(LegacyLink::ReleasedMail).await
}

#[tokio::test]
async fn a_filed_document_keeps_its_legacy_inbox_file_readable() -> R {
    a_moved_document_keeps_its_legacy_inbox_file(LegacyLink::UnfiledDocument).await
}

/// Two documents released from one legacy mail move to the same profile at the same time. The mail's
/// inbox row resolves to that profile only once both moves commit, and that profile can still read
/// its raw file after a duplicate arrival for the profile they left.
#[tokio::test]
async fn concurrent_moves_of_one_released_mail_keep_its_raw_file_readable() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::rekey_document;
    use sqlx::Connection;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    let (hh, alex, sam) = (f.household_id, f.profile("alex"), f.profile("sam"));
    let source: uuid::Uuid = sqlx::query_scalar(
        "insert into source (household_id, kind, label) values ($1, 'folder', 'LabNorte inbox') returning id",
    )
    .bind(hh)
    .fetch_one(&mut *c)
    .await?;
    let documents = [
        bare_document(&mut c, hh, alex).await?,
        bare_document(&mut c, hh, alex).await?,
    ];
    let original = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Reference,
        b"LabNorte mail with two reports",
    )?;
    let mail: uuid::Uuid = sqlx::query_scalar(
        "insert into quarantine_item (household_id, source_id, raw_blob, reason, status, released_document_ids) \
         values ($1, $2, decode($3, 'hex'), 'sender_not_allowed', 'released', $4) returning id",
    )
    .bind(hh)
    .bind(source)
    .bind(original)
    .bind(documents.to_vec())
    .fetch_one(&mut *c)
    .await?;
    let bytes = b"LabNorte mail attachment before the moves";
    let raw = blobs.put_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test"),
        BlobOwner::Profile(alex),
        bytes,
    )?;
    sqlx::query(
        "insert into source_item (source_id, external_id, blob_sha256, quarantine_id) \
         values ($1, 'legacy-mail', decode($2, 'hex'), $3)",
    )
    .bind(source)
    .bind(&raw)
    .bind(mail)
    .execute(&mut *c)
    .await?;

    // the first move re-keys and stays open
    let mut first = db.pool.acquire().await?;
    let mut tx = first.begin().await?;
    let (locked, from) = lock_for_move(&mut tx, documents[0], sam).await?;
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(sam)
        .bind(documents[0])
        .execute(&mut *tx)
        .await?;
    rekey_document(&mut tx, &blobs, &locked, documents[0], from, Some(sam)).await?;
    // the second move of the other document runs meanwhile
    let (pool, store, other) = (db.pool.clone(), blobs.clone(), documents[1]);
    let (send_pid, second_pid) = tokio::sync::oneshot::channel::<i32>();
    let second = tokio::spawn(async move {
        let mut c = pool.acquire().await?;
        let mut tx = c.begin().await?;
        let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await?;
        let _ = send_pid.send(pid);
        let (locked, from) = lock_for_move(&mut tx, other, sam).await?;
        sqlx::query("update document set profile_id = $1 where id = $2")
            .bind(sam)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        rekey_document(&mut tx, &store, &locked, other, from, Some(sam)).await?;
        tx.commit().await?;
        anyhow::Ok(())
    });
    // commit the first move only once the second waits for it
    let pid = second_pid.await?;
    let mut waiting = false;
    for _ in 0..100 {
        anyhow::ensure!(
            !second.is_finished(),
            "the second move finished without waiting for the first"
        );
        waiting = sqlx::query_scalar(
            "select exists (select 1 from pg_locks where pid = $1 and locktype = 'advisory' and not granted)",
        )
        .bind(pid)
        .fetch_one(&mut *c)
        .await?;
        if waiting {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::ensure!(waiting, "the second move never waited for the first");
    tx.commit().await?;
    second.await??;

    // a duplicate arrival of the same bytes for the profile the documents left
    assert_eq!(
        blobs.put_bytes(
            &ownhealth_core::blobs::Claim::unclaimed("test"),
            BlobOwner::Profile(alex),
            bytes
        )?,
        raw
    );
    remove_released_upload(&mut c, &blobs, alex, &raw).await?;
    assert_eq!(
        blobs.get_bytes(BlobOwner::Profile(sam), &raw)?,
        bytes,
        "the released mail's inbox item lost its raw file"
    );
    Ok(())
}
