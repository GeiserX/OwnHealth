//! Issue 618: a new version of a sensitive result came without its label when a person accepted an amendment of the
//! report or an update from the source, so the result and the file that prints it opened to everybody.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::observations::{CommitOptions, commit_observation, retract_observation};
use ownhealth_core::provenance::SrcRef;
use serde_json::json;
use uuid::Uuid;

const LAB_READER: [&str; 2] = ["read:summary", "read:labs"];
const SENSITIVE_READER: [&str; 3] = ["read:summary", "read:labs", "read:sensitive"];

/// Alex's categories on Carmen's profile, as her guardian.
async fn alex_on_carmen(a: &App, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// Imports a report of 5 May for Carmen with the sample id `LN-618`.
async fn report(a: &App, rows: Vec<LabRow>) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id: "LN-618",
        pages: vec![rows],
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

/// A transaction that may edit stored results in place, to set up what a person left there.
async fn editing_stored(a: &App) -> anyhow::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Two editions of one report: ferritin 150, which a person labelled, then 160. Returns the second edition and
/// the item that asks for the amendment.
async fn amended(a: &App) -> anyhow::Result<(Uuid, Uuid)> {
    let row = |value: &str| vec![LabRow::new("Ferritina", value, "ng/mL", "10 - 291")];
    let first = report(a, row("150")).await?;
    let mut tx = editing_stored(a).await?;
    let labelled = sqlx::query("update observation set sensitivity = '{mental_health}' where document_id = $1")
        .bind(first)
        .execute(&mut *tx)
        .await?;
    assert_eq!(labelled.rows_affected(), 1);
    tx.commit().await?;
    let second = report(a, row("160")).await?;
    let item = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'amended_report' and status = 'open'",
    )
    .bind(second)
    .fetch_one(&a.rt.pool)
    .await?;
    Ok((second, item))
}

/// The value and the labels of each current result of Carmen's.
async fn current(a: &App) -> anyhow::Result<Vec<(String, Vec<String>)>> {
    Ok(sqlx::query_as(
        "select printed_value, sensitivity from observation where profile_id = $1 and status = 'current' order by 1",
    )
    .bind(a.family.profile("carmen"))
    .fetch_all(&a.rt.pool)
    .await?)
}

/// While the amendment waits, the second edition is closed as the first is: it prints the same sensitive test.
#[tokio::test]
async fn i618_a_report_is_closed_while_its_amendment_of_a_sensitive_result_waits() -> R {
    let a = app().await?;
    let (second, _) = amended(&a).await?;
    alex_on_carmen(&a, &LAB_READER).await?;
    let (status, body) = a.get("alex", &format!("/documents/{second}/file")).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    alex_on_carmen(&a, &SENSITIVE_READER).await?;
    let (status, body) = a.get("alex", &format!("/documents/{second}/file")).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

/// The accepted amendment keeps the label of the version it replaces.
#[tokio::test]
async fn i618_an_accepted_amendment_keeps_the_label() -> R {
    let a = app().await?;
    let (second, item) = amended(&a).await?;
    alex_on_carmen(&a, &SENSITIVE_READER).await?;
    let (status, body) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        current(&a).await?,
        [("160".to_string(), vec!["mental_health".to_string()])]
    );

    alex_on_carmen(&a, &LAB_READER).await?;
    let (status, body) = a.get("alex", &format!("/documents/{second}/file")).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (_, results) = a.get("alex", "/profiles/carmen/observations").await?;
    assert!(!results.to_string().contains("\"160\""), "{results}");
    Ok(())
}

/// An update from the source that comes without the label keeps it too, also when the version it replaces was
/// withdrawn meanwhile. A label the update brings joins the old one, and an ordinary result stays ordinary.
#[tokio::test]
async fn i618_an_accepted_update_from_the_source_keeps_the_label() -> R {
    let (mental, sexual) = ("mental_health", "sexual_health");
    for (old, new, withdrawn, expected) in [
        (&[mental][..], &[][..], false, vec![mental]),
        (&[mental][..], &[][..], true, vec![mental]),
        (&[mental][..], &[sexual][..], false, vec![mental, sexual]),
        (&[][..], &[][..], false, vec![]),
    ] {
        let case = format!("{old:?}, then {new:?}, withdrawn {withdrawn}");
        let a = app().await?;
        let carmen = a.family.profile("carmen");
        let mut c = a.conn().await?;
        let stored = lane_i::obs(carmen, "97", json!({"sensitivity": old}));
        let stored = commit_observation(
            &mut c,
            &stored,
            &SrcRef::New(lane_i::manual_src()),
            CommitOptions::new("person"),
        )
        .await?
        .id;
        let update = serde_json::to_value(lane_i::obs(carmen, "98", json!({"sensitivity": new})))?;
        let payload = json!({"observation": update, "supersedes": stored,
                             "src": {"kind": "manual", "profile_id": carmen}});
        let item = lane_i::item(&a, "carmen", "candidate_row", Some(payload), json!({})).await?;
        if withdrawn {
            retract_observation(&mut c, stored, "synthetic retraction").await?;
        }
        drop(c);
        alex_on_carmen(&a, &SENSITIVE_READER).await?;
        let (status, body) = a
            .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
            .await?;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let expected: Vec<String> = expected.iter().map(|label| label.to_string()).collect();
        assert_eq!(current(&a).await?, [("98".to_string(), expected)], "{case}");
    }
    Ok(())
}
