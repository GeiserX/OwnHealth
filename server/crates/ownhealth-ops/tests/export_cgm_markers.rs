//! The Low and High marks of a CGM export in the profile archive: each stored mark is a line, with its
//! time and side and no number, and only of the profile exported. Synthetic values only.

use std::io::{Cursor, Read};

use ownhealth_core::blobs::{BlobOwner, BlobStore};
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::testing::TestDb;
use ownhealth_ops::export::export_profile;
use serde_json::{Value, json};

#[tokio::test]
async fn the_archive_holds_the_marks_of_its_profile() -> anyhow::Result<()> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let f = create_rivera_family(&mut c, "Rivera (marks)").await?;
    for (slug, side) in [("alex", "below"), ("lucia", "above")] {
        let pid = f.profile(slug);
        let bytes = format!("synthetic {slug}");
        let sha = blobs.put_bytes(BlobOwner::Profile(pid), bytes.as_bytes())?;
        let doc = create_document(
            &mut c,
            &NewDocument {
                filename: Some("clarity.csv"),
                ..NewDocument::upload(f.household_id, Some(pid), &sha, "text/csv", bytes.len() as i64)
            },
        )
        .await?;
        sqlx::query(
            "with w as (insert into wearable_source (profile_id, provider, device) \
              values ($1, 'dexcom_clarity', 'Dexcom G7') returning id) \
             insert into cgm_marker (document_id, profile_id, source_id, t, side) \
              select $2, $1, id, '2026-03-01T08:05:00Z', $3 from w",
        )
        .bind(pid)
        .bind(doc.id)
        .bind(side)
        .execute(&mut *c)
        .await?;
    }
    let pid = f.profile("alex");
    let mut out = Cursor::new(Vec::new());
    let manifest = export_profile(&mut c, &blobs, pid, &mut out, "zip").await?;
    assert_eq!(manifest["counts"]["ownhealth/cgm_marker"], json!(1), "{manifest}");
    let mut z = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let mut text = String::new();
    z.by_name("ownhealth/cgm_marker.ndjson")?.read_to_string(&mut text)?;
    let lines: Vec<Value> = text.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
    assert_eq!(lines.len(), 1, "{text}");
    assert_eq!(
        (&lines[0]["profile_id"], &lines[0]["side"]),
        (&json!(pid), &json!("below")),
        "{text}"
    );
    assert!(
        lines[0]["t"]
            .as_str()
            .is_some_and(|t| t.starts_with("2026-03-01T08:05:00")),
        "{text}"
    );
    assert!(lines[0].get("v").is_none(), "{text}");
    Ok(())
}
