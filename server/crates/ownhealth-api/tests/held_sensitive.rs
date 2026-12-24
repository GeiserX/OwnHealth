//! Issue 617: a report prints a result that is on file with a sensitive label, but the import is not sure that
//! both are the same. The row waits for a person and the report gets no link, so nothing closed its file.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde_json::Value;
use uuid::Uuid;

/// Carmen's ferritin of 5 May at 08:30, stored with its exact time.
async fn stored_ferritin(a: &App, labels: &[&str]) -> anyhow::Result<Uuid> {
    let at = chrono::DateTime::parse_from_rfc3339("2026-05-05T08:30:00Z")?;
    let mut c = a.conn().await?;
    let row = ownhealth_normalize::RowIn {
        profile_id: a.family.profile("carmen"),
        printed_name: "Ferritina",
        printed_value: "150",
        printed_unit: Some("ng/mL"),
        printed_range: None,
        printed_flag: None,
        timing: EffectiveTiming::unspecified(at),
        lang: "es",
        specimen: None,
        provider: None,
        loinc: None,
        method: None,
        document_id: None,
    };
    let mut result = ownhealth_normalize::normalize_row(&mut c, &row).await?.observation;
    result.sensitivity = labels.iter().map(|label| label.to_string()).collect();
    let src = SrcRef::New(SrcIn::manual(None));
    Ok(commit_observation(&mut c, &result, &src, CommitOptions::new("person"))
        .await?
        .id)
}

/// Imports Carmen's report of 5 May, which prints the same ferritin with the day only.
async fn report(a: &App) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id: "LN-617",
        pages: vec![vec![LabRow::new("Ferritina", "150", "ng/mL", "10 - 291")]],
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

/// While the row waits as a possible copy of a sensitive result, the report is closed to a reader without
/// read:sensitive. When the stored result is ordinary, it is open.
#[tokio::test]
async fn i617_a_report_is_closed_while_its_row_may_be_a_sensitive_result() -> R {
    for sensitive in [false, true] {
        let a = app().await?;
        let labels: &[&str] = if sensitive { &["mental_health"] } else { &[] };
        let stored = stored_ferritin(&a, labels).await?;
        let doc = report(&a).await?;
        let held: Vec<Value> = sqlx::query_scalar(
            "select payload->'stored_matches' from review_item \
             where document_id = $1 and kind = 'candidate_row' and status = 'open'",
        )
        .bind(doc)
        .fetch_all(&a.rt.pool)
        .await?;
        assert_eq!(held.len(), 1, "the row waits");
        assert!(
            held[0].to_string().contains(&stored.to_string()),
            "it waits as a possible copy of the stored result: {held:?}"
        );
        assert_eq!(a.count("select count(*) from observation_link").await?, 0);
        sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
            .bind(a.family.user("alex"))
            .bind(a.family.profile("carmen"))
            .bind(["read:summary", "read:labs"])
            .execute(&a.rt.pool)
            .await?;
        let (status, body) = a.get("alex", &format!("/documents/{doc}/file")).await?;
        let expected = if sensitive {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::OK
        };
        assert_eq!(status, expected, "stored result sensitive {sensitive}: {body}");
    }
    Ok(())
}
