//! Genome deliveries: a manifest records the delivery and its files in their three states, files
//! never change, integrity checks read the bytes where they live, and the catalogue applies the gate.

mod common;

use common::{R, count, env};
use ownhealth_core::Error;
use ownhealth_core::blobs::BlobOwner;
use ownhealth_genome::Gate;
use ownhealth_genome::delivery::{self as gd, catalogue};
use ownhealth_genome::delivery_verify::verify_asset;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use uuid::Uuid;

const BAM: &[u8] = b"synthetic alignment bytes for a made-up sample";

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn full_gate() -> Gate {
    Gate {
        surface: "ui".into(),
        genome: true,
        raw: true,
        sensitive: true,
        minor: false,
    }
}

/// Alex's calls VCF: (dataset id, sample id, sha256, size).
async fn alex_vcf(e: &common::Env, conn: &mut sqlx::PgConnection) -> anyhow::Result<(Uuid, String, String, i64)> {
    let (id, sample, blob): (Uuid, String, Vec<u8>) = sqlx::query_as(
        "select id, sample_id, vcf_blob from genome_dataset where profile_id = $1 and status <> 'retracted'",
    )
    .bind(e.profile("alex"))
    .fetch_one(&mut *conn)
    .await?;
    let sha = hex::encode(blob);
    let size = e.blobs.size(BlobOwner::Profile(e.profile("alex")), &sha)? as i64;
    Ok((id, sample, sha, size))
}

fn manifest(sample: &str, vcf_sha: &str, vcf_size: i64) -> Value {
    json!({
        "schema": gd::MANIFEST_SCHEMA,
        "subject": {"sample_id": sample},
        "delivery": {
            "supplier": "LabNorte",
            "assay": "wgs",
            "build": "GRCh38",
            "received_on": "2026-03",
            "revision": "first run",
            "source_ref": "LN-ORDER-0001"
        },
        "files": [
            {"key": "calls", "role": "variant_calls", "size": vcf_size, "sha256": vcf_sha},
            {"key": "bam", "role": "alignment", "size": BAM.len(), "sha256": sha(BAM),
             "location": {"root": "lab", "path": "run1/sample.bam"}, "pipeline_version": "aligner 9.1"},
            {"key": "bai", "role": "alignment_index", "parent": "bam"},
            {"key": "reads", "role": "raw_reads", "label": "Lane 1 reads"},
            {"key": "report", "role": "report", "label": "Carrier report", "size": 12, "sha256": "ab".repeat(32)}
        ]
    })
}

struct Lab {
    _dir: tempfile::TempDir,
    roots: Vec<(String, PathBuf)>,
}

fn lab() -> anyhow::Result<Lab> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir_all(dir.path().join("run1"))?;
    std::fs::write(dir.path().join("run1/sample.bam"), BAM)?;
    let roots = vec![("lab".to_string(), dir.path().to_path_buf())];
    Ok(Lab { _dir: dir, roots })
}

async fn asset_id(conn: &mut sqlx::PgConnection, role: &str) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar("select id from genome_asset where role = $1")
        .bind(role)
        .fetch_one(conn)
        .await?)
}

#[tokio::test]
async fn a_manifest_records_files_in_their_three_states() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let (dataset, sample, vcf_sha, vcf_size) = alex_vcf(&e, &mut c).await?;
    let lab = lab()?;
    let alex = e.profile("alex");
    let bytes = serde_json::to_vec(&manifest(&sample, &vcf_sha, vcf_size))?;

    let review = gd::review_manifest(&mut c, &lab.roots, alex, &bytes).await?;
    let storage: Vec<(&str, &str)> = review.files.iter().map(|f| (f.key.as_str(), f.storage)).collect();
    assert_eq!(
        storage,
        [
            ("calls", "managed"),
            ("bam", "reference"),
            ("bai", "unavailable"),
            ("reads", "unavailable"),
            ("report", "unavailable")
        ]
    );
    assert_eq!(review.files[0].managed_by, Some("dataset"));
    assert_eq!(
        (review.files[1].found, review.files[1].size_matches),
        (Some(true), Some(true))
    );
    assert!(review.problems.is_empty(), "{:?}", review.problems);
    assert!(review.datasets.iter().any(|d| d.id == dataset && d.suggested));
    // the review screen never sees a path
    let shown = serde_json::to_string(&review)?;
    assert!(!shown.contains("run1/sample.bam"), "{shown}");
    assert!(!shown.contains(&lab.roots[0].1.display().to_string()));

    let lineage = gd::import_manifest(&mut c, &lab.roots, alex, &bytes, &[dataset], None).await?;
    assert_eq!(count(&mut c, "genome_asset", alex).await?, 5);
    let bam = asset_id(&mut c, "alignment").await?;
    let (storage_id, location, parent): (Option<String>, Option<String>, Option<Uuid>) =
        sqlx::query_as("select a.storage_id, a.location_ref, i.parent_asset_id from genome_asset a, genome_asset i where a.id = $1 and i.role = 'alignment_index'")
            .bind(bam)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(
        storage_id.as_deref(),
        Some(gd::storage_id("lab", "run1/sample.bam").as_str())
    );
    assert_eq!(location.as_deref(), Some("lab:run1/sample.bam"));
    assert_eq!(parent, Some(bam));
    // a check is queued for the two files OwnHealth can reach
    let queued: i64 = sqlx::query_scalar("select count(*) from job where kind = 'genome.verify_asset'")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(queued, 2);

    let cat = catalogue(&mut c, alex, &full_gate(), None).await?;
    assert_eq!(cat.deliveries.len(), 1);
    let d = &cat.deliveries[0];
    assert_eq!(d.row.lineage_id, lineage);
    assert_eq!(d.row.received_precision.as_deref(), Some("month"));
    assert_eq!(d.datasets.iter().map(|l| l.id).collect::<Vec<_>>(), [dataset]);
    assert_eq!(d.integrity()["unavailable"], 3);
    assert_eq!(d.integrity()["unchecked"], 2);

    // the same manifest twice is refused while its delivery is current
    let again = gd::import_manifest(&mut c, &lab.roots, alex, &bytes, &[], None).await;
    assert!(matches!(again, Err(Error::Invalid(m)) if m.contains("already imported")));
    let review = gd::review_manifest(&mut c, &lab.roots, alex, &bytes).await?;
    assert!(review.problems.iter().any(|p| p.code == "already_imported"));
    Ok(())
}

#[tokio::test]
async fn checks_read_the_bytes_where_they_live() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let (_, sample, vcf_sha, vcf_size) = alex_vcf(&e, &mut c).await?;
    let lab = lab()?;
    let alex = e.profile("alex");
    let bytes = serde_json::to_vec(&manifest(&sample, &vcf_sha, vcf_size))?;
    gd::import_manifest(&mut c, &lab.roots, alex, &bytes, &[], None).await?;
    let calls = asset_id(&mut c, "variant_calls").await?;
    let bam = asset_id(&mut c, "alignment").await?;
    let reads = asset_id(&mut c, "raw_reads").await?;
    drop(c);
    let pool = &e.db.pool;

    assert_eq!(verify_asset(pool, &e.blobs, &lab.roots, calls).await?, "verified");
    assert_eq!(verify_asset(pool, &e.blobs, &lab.roots, bam).await?, "verified");
    assert_eq!(verify_asset(pool, &e.blobs, &lab.roots, reads).await?, "unchecked");

    let file = lab.roots[0].1.join("run1/sample.bam");
    let mut changed = BAM.to_vec();
    changed[0] ^= 1;
    std::fs::write(&file, &changed)?;
    assert_eq!(
        verify_asset(pool, &e.blobs, &lab.roots, bam).await?,
        "checksum_mismatch"
    );
    std::fs::write(&file, &BAM[1..])?;
    assert_eq!(verify_asset(pool, &e.blobs, &lab.roots, bam).await?, "size_mismatch");
    std::fs::remove_file(&file)?;
    assert_eq!(verify_asset(pool, &e.blobs, &lab.roots, bam).await?, "missing");
    assert_eq!(verify_asset(pool, &e.blobs, &[], bam).await?, "unreachable");

    let mut c = e.conn().await?;
    let state: String = sqlx::query_scalar("select verification_state from genome_asset where id = $1")
        .bind(bam)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(state, "unreachable");
    Ok(())
}

#[tokio::test]
async fn files_never_change_and_only_retract() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lab = lab()?;
    let alex = e.profile("alex");
    let bytes = serde_json::to_vec(&manifest("LN-SAMPLE-7", &"cd".repeat(32), 10))?;
    gd::import_manifest(&mut c, &lab.roots, alex, &bytes, &[], None).await?;
    let bam = asset_id(&mut c, "alignment").await?;

    for change in [
        "update genome_asset set sha256 = repeat('0', 64) where id = $1",
        "update genome_asset set byte_size = 1 where id = $1",
        "update genome_asset set role = 'other' where id = $1",
        "update genome_asset set location_ref = 'lab:run2/x.bam' where id = $1",
    ] {
        let mut tx = sqlx::Connection::begin(&mut *c).await?;
        let r = sqlx::query(change).bind(bam).execute(&mut *tx).await;
        assert!(r.is_err(), "{change} must be refused");
        tx.rollback().await?;
    }
    gd::retract_asset(&mut c, alex, bam, "wrong file").await?;
    let back = sqlx::query("update genome_asset set status = 'current', status_reason = null where id = $1")
        .bind(bam)
        .execute(&mut *c)
        .await;
    assert!(back.is_err(), "a retracted file stays retracted");
    Ok(())
}

#[tokio::test]
async fn bad_manifests_name_what_is_wrong() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lab = lab()?;
    let alex = e.profile("alex");
    let mut m = manifest("LN-SAMPLE-7", &"cd".repeat(32), 10);
    m["files"][1]["location"]["path"] = json!("../outside.bam");
    let r = gd::review_manifest(&mut c, &lab.roots, alex, &serde_json::to_vec(&m)?).await;
    assert!(matches!(r, Err(Error::Invalid(msg)) if msg.contains("location.path")));

    let mut m = manifest("LN-SAMPLE-7", &"cd".repeat(32), 10);
    m["files"][1]["location"]["root"] = json!("elsewhere");
    let bytes = serde_json::to_vec(&m)?;
    let review = gd::review_manifest(&mut c, &lab.roots, alex, &bytes).await?;
    assert!(review.problems.iter().any(|p| p.code == "unknown_root"));
    let r = gd::import_manifest(&mut c, &lab.roots, alex, &bytes, &[], None).await;
    assert!(matches!(r, Err(Error::Invalid(msg)) if msg.contains("not a configured genome root")));
    assert_eq!(count(&mut c, "genome_delivery", alex).await?, 0);

    let mut m = manifest("LN-SAMPLE-7", &"cd".repeat(32), 10);
    m["files"][2]["parent"] = json!("bai");
    let r = gd::review_manifest(&mut c, &lab.roots, alex, &serde_json::to_vec(&m)?).await;
    assert!(matches!(r, Err(Error::Invalid(_))));
    Ok(())
}

#[tokio::test]
async fn the_catalogue_holds_back_what_the_gate_does_not_allow() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lab = lab()?;
    let alex = e.profile("alex");
    let bytes = serde_json::to_vec(&manifest("LN-SAMPLE-7", &"cd".repeat(32), 10))?;
    gd::import_manifest(&mut c, &lab.roots, alex, &bytes, &[], None).await?;

    let no_raw = Gate {
        raw: false,
        ..full_gate()
    };
    let cat = catalogue(&mut c, alex, &no_raw, None).await?;
    let roles: Vec<&str> = cat.deliveries[0].assets.iter().map(|a| a.role.as_str()).collect();
    assert_eq!(roles, ["report"]);
    assert_eq!(
        (cat.withheld.raw, cat.withheld.sensitive, cat.withheld.minor_rule),
        (4, 0, 0)
    );

    let no_sensitive = Gate {
        sensitive: false,
        ..full_gate()
    };
    let cat = catalogue(&mut c, alex, &no_sensitive, None).await?;
    assert_eq!(cat.deliveries[0].assets.len(), 4);
    assert_eq!(cat.withheld.sensitive, 1);

    let minor = Gate {
        minor: true,
        ..full_gate()
    };
    let cat = catalogue(&mut c, alex, &minor, None).await?;
    assert_eq!(cat.withheld.minor_rule, 1);

    let no_genome = Gate {
        genome: false,
        ..full_gate()
    };
    let cat = catalogue(&mut c, alex, &no_genome, None).await?;
    assert!(cat.deliveries[0].assets.is_empty());
    assert_eq!(cat.withheld.raw, 5);
    Ok(())
}

async fn clock(conn: &mut sqlx::PgConnection) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    Ok(sqlx::query_scalar("select clock_timestamp()").fetch_one(conn).await?)
}

/// The fields of the current revision of `lineage`, with a new supplier.
async fn renamed(
    conn: &mut sqlx::PgConnection,
    alex: Uuid,
    lineage: Uuid,
) -> anyhow::Result<(Uuid, gd::DeliveryFields)> {
    let row = gd::lock_current(conn, alex, lineage).await?;
    let mut fields = row.fields();
    fields.supplier = "LabNorte Genómica".into();
    Ok((row.id, fields))
}

#[tokio::test]
async fn reads_as_of_a_time_see_the_revision_files_and_links_valid_then() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let (dataset, sample, vcf_sha, vcf_size) = alex_vcf(&e, &mut c).await?;
    let lab = lab()?;
    let alex = e.profile("alex");
    let gate = full_gate();
    let bytes = serde_json::to_vec(&manifest(&sample, &vcf_sha, vcf_size))?;
    let before = clock(&mut c).await?;
    let lineage = gd::import_manifest(&mut c, &lab.roots, alex, &bytes, &[dataset], None).await?;
    let bam = asset_id(&mut c, "alignment").await?;
    let imported = clock(&mut c).await?;

    // a correction renames the lab and drops the dataset link
    let (rev1, fields) = renamed(&mut c, alex, lineage).await?;
    let writer = gd::Writer::person(None, "test".into());
    gd::correct_delivery(&mut c, alex, rev1, fields, Some(&[][..]), "Lab renamed", &writer).await?;
    let corrected = clock(&mut c).await?;
    gd::retract_asset(&mut c, alex, bam, "wrong file").await?;
    let file_retracted = clock(&mut c).await?;
    let rev2 = gd::lock_current(&mut c, alex, lineage).await?.id;
    gd::retract_delivery(&mut c, alex, rev2, "entered in error").await?;

    // before the import: nothing
    assert!(
        catalogue(&mut c, alex, &gate, Some(before))
            .await?
            .deliveries
            .is_empty()
    );
    assert!(gd::get_asset(&mut c, alex, bam, Some(before)).await?.is_none());

    // between the import and the correction: the first revision, its link and every file
    let cat = catalogue(&mut c, alex, &gate, Some(imported)).await?;
    assert_eq!(
        cat.deliveries.len(),
        1,
        "the corrected delivery is still there as it stood"
    );
    let d = &cat.deliveries[0];
    assert_eq!((d.row.id, d.row.supplier.as_str(), d.revisions), (rev1, "LabNorte", 1));
    assert_eq!(d.datasets.iter().map(|l| l.id).collect::<Vec<_>>(), [dataset]);
    assert_eq!(d.assets.len(), 5);
    let (asset, delivery) = gd::get_asset(&mut c, alex, bam, Some(imported))
        .await?
        .ok_or_else(|| anyhow::anyhow!("bam as of the import"))?;
    assert_eq!(
        (asset.id, delivery.id, delivery.supplier.as_str()),
        (bam, rev1, "LabNorte")
    );

    // after the correction: the second revision, no link, the files unmoved
    let cat = catalogue(&mut c, alex, &gate, Some(corrected)).await?;
    let d = &cat.deliveries[0];
    assert_eq!(
        (d.row.id, d.row.supplier.as_str(), d.revisions),
        (rev2, "LabNorte Genómica", 2)
    );
    assert!(d.datasets.is_empty(), "{:?}", d.datasets);
    assert_eq!(d.assets.len(), 5);
    let (_, delivery) = gd::get_asset(&mut c, alex, bam, Some(corrected))
        .await?
        .ok_or_else(|| anyhow::anyhow!("bam as of the correction"))?;
    assert_eq!(delivery.id, rev2);

    // after the file's retraction: four files; it is gone from that time on
    let cat = catalogue(&mut c, alex, &gate, Some(file_retracted)).await?;
    assert_eq!(cat.deliveries[0].assets.len(), 4);
    assert!(gd::get_asset(&mut c, alex, bam, Some(file_retracted)).await?.is_none());

    // now: the delivery is retracted, yet every earlier time still reads as it stood
    assert!(catalogue(&mut c, alex, &gate, None).await?.deliveries.is_empty());
    assert!(gd::get_asset(&mut c, alex, bam, None).await?.is_none());
    assert_eq!(
        catalogue(&mut c, alex, &gate, Some(corrected)).await?.deliveries.len(),
        1
    );

    // every row that left the current view says when
    let open: i64 = sqlx::query_scalar(
        "select (select count(*) from genome_delivery where status <> 'current' and superseded_at is null) \
         + (select count(*) from genome_asset where status <> 'current' and superseded_at is null) \
         + (select count(*) from genome_delivery_dataset where status <> 'current' and superseded_at is null)",
    )
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(open, 0);
    Ok(())
}

#[tokio::test]
async fn a_location_longer_than_the_database_keeps_is_refused_before_any_write() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lab = lab()?;
    let alex = e.profile("alex");
    let root = "r".repeat(32);
    let roots = vec![(root.clone(), lab.roots[0].1.clone())];
    let mut m = manifest("LN-SAMPLE-7", &"cd".repeat(32), 10);
    m["files"][1]["location"] = json!({"root": root, "path": format!("run1/{}", "x".repeat(990))});
    let bytes = serde_json::to_vec(&m)?;
    let r = gd::import_manifest(&mut c, &roots, alex, &bytes, &[], None).await;
    assert!(
        matches!(&r, Err(Error::Invalid(msg)) if msg.contains("at most 1023 characters")),
        "{r:?}"
    );
    assert_eq!(count(&mut c, "genome_delivery", alex).await?, 0);
    // the longest location the database keeps still goes in
    m["files"][1]["location"]["path"] = json!(format!("run1/{}", "x".repeat(1024 - 33 - 5)));
    gd::import_manifest(&mut c, &roots, alex, &serde_json::to_vec(&m)?, &[], None).await?;
    Ok(())
}

#[tokio::test]
async fn a_new_file_is_checked_against_what_it_names_before_any_write() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let (dataset, sample, vcf_sha, vcf_size) = alex_vcf(&e, &mut c).await?;
    let lab = lab()?;
    let alex = e.profile("alex");
    let bytes = serde_json::to_vec(&manifest(&sample, &vcf_sha, vcf_size))?;
    let lineage = gd::import_manifest(&mut c, &lab.roots, alex, &bytes, &[], None).await?;
    let src: String = sqlx::query_scalar("select src_id from genome_delivery where id = $1")
        .bind(lineage)
        .fetch_one(&mut *c)
        .await?;
    let held = gd::NewAsset {
        role: "variant_calls".into(),
        byte_size: Some(vcf_size),
        sha256: Some(vcf_sha.clone()),
        dataset: Some((dataset, "vcf".into())),
        ..gd::NewAsset::default()
    };
    let bad = [
        (
            "a dataset of no one",
            gd::NewAsset {
                dataset: Some((Uuid::new_v4(), "vcf".into())),
                ..held.clone()
            },
        ),
        (
            "another file's bytes",
            gd::NewAsset {
                sha256: Some("ef".repeat(32)),
                ..held.clone()
            },
        ),
        (
            "an unknown dataset file",
            gd::NewAsset {
                dataset: Some((dataset, "bam".into())),
                ..held.clone()
            },
        ),
        (
            "a NUL in the label",
            gd::NewAsset {
                label: Some("Calls\u{0}A".into()),
                ..held.clone()
            },
        ),
        (
            "a control character in the pipeline",
            gd::NewAsset {
                pipeline_version: Some("v1\u{7}".into()),
                ..held.clone()
            },
        ),
    ];
    for (what, asset) in bad {
        let r = gd::add_asset(&mut c, alex, lineage, &asset, &src).await;
        assert!(matches!(&r, Err(Error::Invalid(_))), "{what}: {r:?}");
    }
    gd::add_asset(&mut c, alex, lineage, &held, &src).await?;
    Ok(())
}

#[tokio::test]
async fn a_file_held_as_a_document_is_checked_while_the_document_is_active() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (doc, _, _) = e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let doc_sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *c)
        .await?;
    let size = e.blobs.size(BlobOwner::Profile(alex), &doc_sha)? as i64;
    let lab = lab()?;
    let m = json!({
        "schema": gd::MANIFEST_SCHEMA,
        "subject": {"sample_id": "LN-SAMPLE-7"},
        "delivery": {"supplier": "LabNorte", "assay": "wgs", "build": "GRCh38"},
        "files": [{"key": "facts", "role": "interpretation", "size": size, "sha256": doc_sha}]
    });
    gd::import_manifest(&mut c, &lab.roots, alex, &serde_json::to_vec(&m)?, &[], None).await?;
    let (asset, held_by): (Uuid, Option<Uuid>) =
        sqlx::query_as("select id, document_id from genome_asset where role = 'interpretation'")
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(held_by, Some(doc));
    let pool = &e.db.pool;
    assert_eq!(verify_asset(pool, &e.blobs, &lab.roots, asset).await?, "verified");
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    assert_eq!(verify_asset(pool, &e.blobs, &lab.roots, asset).await?, "missing");
    Ok(())
}
