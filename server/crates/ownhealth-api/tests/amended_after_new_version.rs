//! An amended lab value waits for review and names the result it will replace. When that result gets a new version
//! first, by a correction or by a re-derivation, the item still names the old version and can never be accepted.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::observations::retract_observation;
use serde_json::{Value, json};
use uuid::Uuid;

/// Two editions of one lab report of Carmen's, ferritin 150 and then 160, and Alex as her guardian.
struct Amended {
    app: App,
    /// The result of the first edition.
    first: Uuid,
    /// The item that asks to replace it with the value of the second edition.
    item: Uuid,
}

async fn edition(a: &App, value: &str) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id: "LN-AMENDED",
        pages: vec![vec![LabRow::new("Ferritina", value, "ng/mL", "10 - 291")]],
    });
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(carmen), &pdf)?;
    let mut tx = a.rt.pool.begin().await?;
    let new = NewDocument::upload(
        a.family.household_id,
        Some(carmen),
        &sha,
        "application/pdf",
        pdf.len() as i64,
    );
    let doc = create_document(&mut tx, &new).await?.id;
    ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, doc, false).await?;
    tx.commit().await?;
    Ok(doc)
}

async fn amended() -> anyhow::Result<Amended> {
    let app = app().await?;
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(app.family.user("alex"))
        .bind(app.family.profile("carmen"))
        .bind(["read:summary", "read:labs", "read:sensitive"])
        .execute(&app.rt.pool)
        .await?;
    let first = edition(&app, "150").await?;
    let first = sqlx::query_scalar("select id from observation where document_id = $1 and status = 'current'")
        .bind(first)
        .fetch_one(&app.rt.pool)
        .await?;
    let second = edition(&app, "160").await?;
    let item = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'amended_report' and status = 'open'",
    )
    .bind(second)
    .fetch_one(&app.rt.pool)
    .await?;
    Ok(Amended { app, first, item })
}

impl Amended {
    async fn accept(&self) -> anyhow::Result<(StatusCode, Value)> {
        let uri = format!("/review/{}/accept", self.item);
        self.app.post("alex", &uri, Some(json!({}))).await
    }

    /// The id and the value of each current result of Carmen's.
    async fn current(&self) -> anyhow::Result<Vec<(Uuid, String)>> {
        Ok(sqlx::query_as(
            "select id, printed_value from observation where profile_id = $1 and status = 'current' order by 2",
        )
        .bind(self.app.family.profile("carmen"))
        .fetch_all(&self.app.rt.pool)
        .await?)
    }

    /// The new version that took the place of the first result, while the item waits.
    async fn new_version(&self, value: &str) -> anyhow::Result<Uuid> {
        let current = self.current().await?;
        anyhow::ensure!(
            matches!(&current[..], [(id, v)] if *id != self.first && v == value),
            "one new version with {value}: {current:?}"
        );
        let open: String = sqlx::query_scalar("select status from review_item where id = $1")
            .bind(self.item)
            .fetch_one(&self.app.rt.pool)
            .await?;
        anyhow::ensure!(open == "open", "the item still waits: {open}");
        Ok(current[0].0)
    }

    /// The amended value is the one current result, and it replaced `old`.
    async fn assert_replaced(&self, old: Uuid) -> R {
        let current = self.current().await?;
        assert!(
            matches!(&current[..], [(_, value)] if value == "160"),
            "one current result with the amended value: {current:?}"
        );
        let replaced: Option<Uuid> = sqlx::query_scalar("select supersedes from observation where id = $1")
            .bind(current[0].0)
            .fetch_one(&self.app.rt.pool)
            .await?;
        assert_eq!(replaced, Some(old));
        Ok(())
    }
}

/// Without a new version in between, the amended value replaces the first one.
#[tokio::test]
async fn control_an_amended_value_is_accepted() -> R {
    let a = amended().await?;
    let (status, body) = a.accept().await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    a.assert_replaced(a.first).await
}

/// A result that was withdrawn is not brought back by its amendment.
#[tokio::test]
async fn control_the_amendment_of_a_withdrawn_result_is_refused() -> R {
    let a = amended().await?;
    let mut c = a.app.conn().await?;
    retract_observation(&mut c, a.first, "synthetic retraction").await?;
    drop(c);
    let (status, body) = a.accept().await?;
    assert!(status.is_client_error(), "{status}: {body}");
    assert!(a.current().await?.is_empty());
    Ok(())
}

/// A person corrected the first value by hand while the amended one waited.
#[tokio::test]
async fn fault_an_amended_value_is_accepted_after_a_correction() -> R {
    let a = amended().await?;
    let body = json!({"name": "Ferritina", "value": "155", "unit": "ng/mL", "date": "2026-05-05",
                      "corrects": a.first, "reason": "typo"});
    let (status, body) = a
        .app
        .post("alex", "/profiles/carmen/manual-observations", Some(body))
        .await?;
    assert!(status.is_success(), "{status}: {body}");
    let corrected = a.new_version("155").await?;

    let (status, body) = a.accept().await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "FAULT: the amended value cannot be accepted after a correction: {body}"
    );
    a.assert_replaced(corrected).await
}

/// The first value was derived again while the amended one waited. Its number did not change.
#[tokio::test]
async fn fault_an_amended_value_is_accepted_after_a_rederivation() -> R {
    let a = amended().await?;
    // an older version of the app filed the result in another group; stored rows are immutable, so the test
    // bypasses the trigger
    let mut tx = a.app.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set alias_group = 'ferritin_legacy' where id = $1")
        .bind(a.first)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut tx = a.app.rt.pool.begin().await?;
    let changed = ownhealth_normalize::rederive(&mut tx, Some(a.app.family.profile("carmen")), None).await?;
    tx.commit().await?;
    assert_eq!(changed, 1);
    let derived = a.new_version("150").await?;

    let (status, body) = a.accept().await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "FAULT: the amended value cannot be accepted after a re-derivation: {body}"
    );
    a.assert_replaced(derived).await
}
