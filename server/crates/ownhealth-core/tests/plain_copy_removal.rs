//! Two removals of one plain copy, by two profiles, never leave it behind: the second one, which finds
//! nobody holding the bytes while the first still holds the plain copy's claim, answers `PlainBusy` and
//! its job runs again, instead of finishing with the file on disk. Synthetic bytes only.

mod common;

use anyhow::Result;
use common::family;
use ownhealth_core::blobs::{BlobOwner, BlobStore, Removed, remove_unheld_upload};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::testing::TestDb;

#[tokio::test]
async fn a_removal_that_finds_the_plain_copy_claimed_runs_again_until_it_goes() -> Result<()> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    // a store that does not seal: both profiles read one plain copy
    let blobs = BlobStore::new(dir.path())?;
    let mut conn = db.pool.acquire().await?;
    let fam = family(&mut conn).await?;
    let (alex, lucia) = (fam.profile("alex"), fam.profile("lucia"));
    let data = b"%PDF-1.4 LabNorte lipid panel, filed for Alex and for Lucia Rivera";
    let sha = blobs.put_bytes(BlobOwner::Profile(lucia), data)?;
    let document = create_document(
        &mut conn,
        &NewDocument::upload(
            fam.household_id,
            Some(lucia),
            &sha,
            "application/pdf",
            data.len() as i64,
        ),
    )
    .await?
    .id;

    // Alex's removal holds the plain copy's claim and sees Lucía's document: the plain copy stays.
    let mut alex_removal = db.pool.begin().await?;
    let removed = remove_unheld_upload(&mut alex_removal, &blobs, alex, &sha).await?;
    assert!(matches!(removed, Removed::Done(_)), "{removed:?}");
    // Before it commits, Lucía's document goes, and her removal runs.
    sqlx::query("delete from document where id = $1")
        .bind(document)
        .execute(&mut *conn)
        .await?;
    let mut lucia_removal = db.pool.begin().await?;
    let first = remove_unheld_upload(&mut lucia_removal, &blobs, lucia, &sha).await?;
    lucia_removal.commit().await?;
    alex_removal.commit().await?;
    assert_eq!(
        first,
        Removed::PlainBusy,
        "the removal finished while another held the plain copy, and left it on disk"
    );
    assert!(blobs.has_plain(&sha)?, "nothing went while the claim was held");

    // Its job runs again: now the plain copy goes.
    let mut again = db.pool.begin().await?;
    let removed = remove_unheld_upload(&mut again, &blobs, lucia, &sha).await?;
    assert!(matches!(removed, Removed::Done(_)), "{removed:?}");
    again.commit().await?;
    assert!(!blobs.has_plain(&sha)?, "the plain copy nobody holds was left behind");
    Ok(())
}
