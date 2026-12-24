//! Issue 632: when a lab report moves to another profile or is retracted, a second report that repeated or amended
//! its results lost those values, although that report stayed.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::jobs::{EnqueueOptions, drain, enqueue};
use serde_json::{Value, json};
use uuid::Uuid;

/// How the first report leaves Carmen's profile.
#[derive(Clone, Copy, Debug)]
enum Leaves {
    Moved,
    Retracted,
}

const BOTH: [Leaves; 2] = [Leaves::Moved, Leaves::Retracted];

fn row(name: &str, value: &str) -> LabRow {
    let (unit, range) = match name {
        "Glucosa" => ("mg/dL", "70 - 110"),
        "Creatinina" => ("mg/dL", "0,70 - 1,30"),
        "Sodio" => ("mmol/L", "136 - 145"),
        _ => ("ng/mL", "10 - 291"),
    };
    LabRow::new(name, value, unit, range)
}

async fn run_imports(a: &App) -> R {
    drain(&a.rt.job_context(), "core", 10, Some(&["import.pdf".into()])).await?;
    let undone: i64 = sqlx::query_scalar("select count(*) from job where kind = 'import.pdf' and state <> 'done'")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(undone, 0, "every import ran");
    Ok(())
}

/// Imports a report of 5 May for Carmen as an upload does.
async fn report(a: &App, report_id: &str, rows: Vec<LabRow>) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id,
        pages: vec![rows],
    });
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(carmen), &pdf)?;
    let mut tx = a.rt.pool.begin().await?;
    let size = pdf.len() as i64;
    let new = NewDocument::upload(a.family.household_id, Some(carmen), &sha, "application/pdf", size);
    let doc = create_document(&mut tx, &new).await?.id;
    let payload = json!({"document_id": doc, "profile_id": carmen, "filename": "report"});
    enqueue(&mut tx, "import.pdf", &payload, EnqueueOptions::default()).await?;
    tx.commit().await?;
    run_imports(a).await?;
    Ok(doc)
}

/// The first report leaves, and every job this queued runs.
async fn leave(a: &App, how: Leaves, document: Uuid) -> R {
    match how {
        Leaves::Moved => {
            let mut tx = a.rt.pool.begin().await?;
            let (to, by) = (a.family.profile("lucia"), a.family.user("alex"));
            ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &a.rt.blobs, document, to, by, None).await?;
            tx.commit().await?;
        }
        Leaves::Retracted => {
            let uri = format!("/documents/{document}/retract");
            let (status, body) = a.post("alex", &uri, Some(json!({"reason": "wrong file"}))).await?;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }
    run_imports(a).await
}

/// Alex decides for Carmen, and reads her sensitive results.
async fn alex_on_carmen(a: &App) -> R {
    sqlx::query(
        "update profile_grant set role = 'guardian', categories = '{read:summary,read:labs,read:sensitive}' \
         where user_id = $1 and profile_id = $2",
    )
    .bind(a.family.user("alex"))
    .bind(a.family.profile("carmen"))
    .execute(&a.rt.pool)
    .await?;
    Ok(())
}

/// The open cards of `document` that hold a printed row: the id and the printed name.
async fn cards(a: &App, document: Uuid) -> anyhow::Result<Vec<(Uuid, String)>> {
    Ok(sqlx::query_as(
        "select id, payload->'observation'->>'printed_name' from review_item where document_id = $1 \
         and status = 'open' and kind in ('candidate_row', 'amended_report') order by 2",
    )
    .bind(document)
    .fetch_all(&a.rt.pool)
    .await?)
}

async fn decide(a: &App, item: Uuid, decision: &str) -> anyhow::Result<(StatusCode, Value)> {
    a.post("alex", &format!("/review/{item}/{decision}"), Some(json!({})))
        .await
}

/// The live results of Carmen's: printed name, value and labels.
async fn live(a: &App) -> anyhow::Result<Vec<(String, String, Vec<String>)>> {
    Ok(sqlx::query_as(
        "select printed_name, printed_value, sensitivity from observation \
         where profile_id = $1 and status in ('current', 'provisional') order by 1, 2",
    )
    .bind(a.family.profile("carmen"))
    .fetch_all(&a.rt.pool)
    .await?)
}

/// Accepts every open card of `document`, then compares Carmen's live results with `expected`.
async fn assert_every_row_is_there(a: &App, document: Uuid, expected: &[(&str, &str)], case: &str) -> R {
    for (item, name) in cards(a, document).await? {
        let (status, body) = decide(a, item, "accept").await?;
        assert_eq!(status, StatusCode::OK, "{case}: the card of {name}: {body}");
    }
    let results = live(a).await?;
    let results: Vec<(&str, &str)> = results.iter().map(|(n, v, _)| (n.as_str(), v.as_str())).collect();
    assert_eq!(results, expected, "{case}");
    Ok(())
}

/// The rows a second report repeated were only linked to the first one's results. They are its own once that leaves.
#[tokio::test]
async fn i632_a_report_keeps_the_rows_it_repeated() -> R {
    for how in BOTH {
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let rows = || vec![row("Creatinina", "0,95"), row("Glucosa", "92"), row("Sodio", "141")];
        let first = report(&a, "LN-632", rows()).await?;
        let mut other_order = rows();
        other_order.reverse();
        let second = report(&a, "LN-632", other_order).await?;
        let linked: i64 = sqlx::query_scalar("select count(*) from observation_link where document_id = $1")
            .bind(second)
            .fetch_one(&a.rt.pool)
            .await?;
        assert_eq!(
            (linked, live(&a).await?.len()),
            (3, 3),
            "the second report is only linked"
        );

        leave(&a, how, first).await?;
        let expected = [("Creatinina", "0,95"), ("Glucosa", "92"), ("Sodio", "141")];
        assert_every_row_is_there(&a, second, &expected, &format!("{how:?}")).await?;
    }
    Ok(())
}

/// The rows of a second report that amend the first one wait for a person. They can still be accepted once that leaves.
#[tokio::test]
async fn i632_a_report_keeps_the_rows_that_amended() -> R {
    for how in BOTH {
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let first = report(&a, "LN-632", vec![row("Creatinina", "0,95"), row("Glucosa", "92")]).await?;
        let second = report(&a, "LN-632", vec![row("Creatinina", "0,85"), row("Glucosa", "95")]).await?;
        assert_eq!(cards(&a, second).await?.len(), 2, "both rows wait");

        leave(&a, how, first).await?;
        let expected = [("Creatinina", "0,85"), ("Glucosa", "95")];
        assert_every_row_is_there(&a, second, &expected, &format!("{how:?}")).await?;
    }
    Ok(())
}

/// What a person decided on the second report stays: a corrected value, a label and a rejected row.
#[tokio::test]
async fn i632_what_a_person_decided_on_the_other_report_stays() -> R {
    for how in BOTH {
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let first = report(&a, "LN-632", vec![row("Creatinina", "0,95"), row("Glucosa", "92")]).await?;
        let rows = vec![
            row("Creatinina", "0,85"),
            row("Ferritina", "150"),
            row("Glucosa", "92"),
            row("Sodio", "141"),
        ];
        let second = report(&a, "LN-632", rows).await?;
        let waiting = cards(&a, second).await?;
        assert_eq!(waiting.len(), 1, "only the changed row waits: {waiting:?}");
        let (status, body) = decide(&a, waiting[0].0, "reject").await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let sodium: Uuid =
            sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Sodio'")
                .bind(second)
                .fetch_one(&a.rt.pool)
                .await?;
        let fix = json!({"name": "Sodio", "value": "140", "unit": "mmol/L", "date": "2026-05-05",
                         "corrects": sodium, "reason": "typo"});
        let (status, body) = a
            .post("alex", "/profiles/carmen/manual-observations", Some(fix))
            .await?;
        assert!(status.is_success(), "{status}: {body}");
        // a label a person set, as an edit in place
        let mut tx = a.rt.pool.begin().await?;
        sqlx::query("set local session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        let labelled = sqlx::query(
            "update observation set sensitivity = '{mental_health}' where document_id = $1 and printed_name = 'Ferritina'",
        )
        .bind(second)
        .execute(&mut *tx)
        .await?;
        assert_eq!(labelled.rows_affected(), 1);
        tx.commit().await?;

        leave(&a, how, first).await?;
        // the repeated glucose is the other test's matter
        let kept: Vec<_> = live(&a)
            .await?
            .into_iter()
            .filter(|(name, ..)| name != "Glucosa")
            .collect();
        let expected = [
            (
                "Ferritina".to_string(),
                "150".to_string(),
                vec!["mental_health".to_string()],
            ),
            ("Sodio".to_string(), "140".to_string(), vec![]),
        ];
        assert_eq!(kept, expected, "{how:?}");
        let again: Vec<_> = cards(&a, second)
            .await?
            .into_iter()
            .filter(|(_, name)| name != "Glucosa")
            .collect();
        assert_eq!(again, [], "{how:?}: no decided row waits again");
    }
    Ok(())
}
