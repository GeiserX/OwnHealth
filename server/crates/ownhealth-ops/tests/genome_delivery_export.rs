//! The protected native export of genome deliveries: the manifest rows, the managed originals with
//! the gVCF and the chip sites files and their indexes, a `genome_assets` map of where each file's
//! bytes are, and FHIR `DocumentReference` plus `Provenance` for every delivery and file. Synthetic data.

use std::io::{Cursor, Read};

use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{delivery as gd, synthetic};
use ownhealth_ops::export::export_profile;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

type R = anyhow::Result<()>;

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn read(z: &mut zip::ZipArchive<Cursor<Vec<u8>>>, name: &str) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    z.by_name(name)?.read_to_end(&mut out)?;
    Ok(out)
}

fn ndjson(bytes: &[u8]) -> anyhow::Result<Vec<Value>> {
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(serde_json::from_slice)
        .collect::<Result<_, _>>()?)
}

#[tokio::test]
async fn deliveries_travel_in_the_native_export() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = create_rivera_family(&mut c, "Rivera (genome export)").await?;
    let alex = f.profile("alex");
    let owner = BlobOwner::Profile(alex);
    let raw = synthetic::alex_raw_files()?;
    let (facts, att) = synthetic::with_files(&synthetic::alex_facts(), &blobs, owner, &raw)?;
    let (_, _) = synthetic::seed_genome(&mut c, &blobs, f.household_id, alex, &facts, &att, "g.json", None).await?;
    let (dataset, gvcf): (Uuid, Vec<u8>) =
        sqlx::query_as("select id, gvcf_blob from genome_dataset where profile_id = $1")
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;
    let gvcf = hex::encode(gvcf);
    let gvcf_size = blobs.size(owner, &gvcf)? as i64;
    // a chip's probed positions and their index, as their own blobs
    let sites = blobs.put_bytes(owner, b"synthetic sites vcf")?;
    let sites_tbi = blobs.put_bytes(owner, b"synthetic sites index")?;
    let gvcf_tbi = blobs.put_bytes(owner, b"synthetic gvcf index")?;
    sqlx::query(
        "update genome_dataset set sites_blob = decode($2, 'hex'), sites_tbi_blob = decode($3, 'hex'), \
         gvcf_tbi_blob = decode($4, 'hex') where id = $1",
    )
    .bind(dataset)
    .bind(&sites)
    .bind(&sites_tbi)
    .bind(&gvcf_tbi)
    .execute(&mut *c)
    .await?;

    let lab = tempfile::tempdir()?;
    std::fs::create_dir_all(lab.path().join("run1"))?;
    std::fs::write(lab.path().join("run1/sample.bam"), b"synthetic bam")?;
    let roots = vec![("lab".to_string(), lab.path().to_path_buf())];
    let manifest = json!({
        "schema": gd::MANIFEST_SCHEMA,
        "subject": {"sample_id": "AR-01"},
        "delivery": {"supplier": "LabNorte", "assay": "wgs", "build": "GRCh38", "received_on": "2026-03", "revision": "first run"},
        "files": [
            {"key": "gvcf", "role": "gvcf", "size": gvcf_size, "sha256": gvcf},
            {"key": "bam", "role": "alignment", "size": 13, "sha256": sha_hex(b"synthetic bam"),
             "location": {"root": "lab", "path": "run1/sample.bam"}},
            {"key": "bai", "role": "alignment_index", "parent": "bam"}
        ]
    });
    let delivery = gd::import_manifest(&mut c, &roots, alex, manifest.to_string().as_bytes(), &[dataset], None).await?;

    let mut out = Cursor::new(Vec::new());
    let m = export_profile(&mut c, &blobs, alex, &mut out, "zip").await?;
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;

    // the managed originals, gVCF and sites with their indexes included
    for name in [
        "genome.g.vcf.gz",
        "genome.g.vcf.gz.tbi",
        "sites.vcf.gz",
        "sites.vcf.gz.tbi",
    ] {
        let path = format!("genome/{dataset}/{name}");
        assert!(!read(&mut z, &path)?.is_empty(), "{path}");
    }
    assert_eq!(
        read(&mut z, &format!("genome/{dataset}/sites.vcf.gz"))?,
        b"synthetic sites vcf"
    );

    // where each file's bytes are: in the archive, or the owner's own storage reference
    let assets = m["genome_assets"].as_array().cloned().unwrap_or_default();
    assert_eq!(assets.len(), 3, "{m}");
    let by_role = |role: &str| assets.iter().find(|a| a["role"] == role).cloned().unwrap_or_default();
    assert_eq!(by_role("gvcf")["storage"], "managed");
    assert_eq!(by_role("gvcf")["path"], format!("genome/{dataset}/genome.g.vcf.gz"));
    assert_eq!(by_role("alignment")["storage"], "reference");
    assert_eq!(by_role("alignment")["location_ref"], "lab:run1/sample.bam");
    assert_eq!(
        by_role("alignment")["storage_id"],
        gd::storage_id("lab", "run1/sample.bam")
    );
    assert!(by_role("alignment")["path"].is_null());
    assert_eq!(by_role("alignment_index")["storage"], "unavailable");
    // the root's own path never enters the archive
    let whole = String::from_utf8_lossy(&read(&mut z, "export-manifest.json")?).into_owned();
    assert!(!whole.contains(&lab.path().display().to_string()));

    // the rows as stored
    for (table, n) in [
        ("genome_delivery", 1),
        ("genome_asset", 3),
        ("genome_delivery_dataset", 1),
    ] {
        let rows = ndjson(&read(&mut z, &format!("ownhealth/{table}.ndjson"))?)?;
        assert_eq!(rows.len(), n, "{table}");
    }

    // FHIR: the delivery and each file as DocumentReference, each cited by its Provenance
    let docs = ndjson(&read(&mut z, "fhir/DocumentReference.ndjson")?)?;
    let d = docs
        .iter()
        .find(|d| d["type"]["text"] == "genome-delivery")
        .cloned()
        .unwrap_or_default();
    assert_eq!(d["id"], delivery.to_string());
    assert_eq!(d["identifier"][1]["value"], "AR-01");
    assert!(d["extension"].to_string().contains("2026-03"));
    let files: Vec<&Value> = docs
        .iter()
        .filter(|d| {
            d["type"]["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("genome-asset:"))
        })
        .collect();
    assert_eq!(files.len(), 3);
    let bai = files
        .iter()
        .find(|d| d["type"]["text"] == "genome-asset:alignment_index")
        .copied()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        bai["context"]["related"][0]["reference"],
        format!("DocumentReference/{delivery}")
    );
    assert_eq!(bai["context"]["related"][1]["identifier"]["value"], dataset.to_string());
    assert!(
        bai["relatesTo"][0]["target"]["reference"]
            .as_str()
            .is_some_and(|r| r.starts_with("DocumentReference/"))
    );
    for doc in docs
        .iter()
        .filter(|d| d["type"]["text"].as_str().is_some_and(|t| t.starts_with("genome-")))
    {
        assert!(!doc.to_string().contains("run1"), "{doc}");
    }
    let prov = ndjson(&read(&mut z, "fhir/Provenance.ndjson")?)?;
    let target = format!("DocumentReference/{delivery}");
    assert!(
        prov.iter().any(|p| p["target"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["reference"] == target.as_str())),
        "no Provenance cites the delivery"
    );
    Ok(())
}
