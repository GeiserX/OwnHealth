//! Issue 632: a lab report moves to another profile or is retracted, and a second report that repeated its
//! results stays. The second report must keep its values. Synthetic reports only.
//!
//! The control uses the same steps and the same checks, but an unrelated report leaves. It must pass where the others
//! fail: then they fail because the first report left, and for no other reason.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::jobs::{EnqueueOptions, drain, enqueue};
use ownhealth_core::pdfwrite::{Font, Writer};
use serde_json::{Value, json};
use uuid::Uuid;

/// How the first report leaves Carmen's profile.
#[derive(Clone, Copy, Debug)]
enum Leaves {
    Moved,
    Retracted,
}

/// Which report leaves.
#[derive(Clone, Copy, Debug)]
enum Report {
    First,
    /// One more report, with a result that no other one has.
    Unrelated,
}

/// The report that leaves: `first`, or an unrelated one that is imported for it.
async fn leaving(a: &App, which: Report, first: Uuid) -> anyhow::Result<Uuid> {
    match which {
        Report::First => Ok(first),
        Report::Unrelated => report(a, "LN-900", vec![row("Ferritina", "150")]).await,
    }
}

fn row(name: &str, value: &str) -> LabRow {
    let (unit, range) = match name {
        "Glucosa" => ("mg/dL", "70 - 110"),
        "Creatinina" => ("mg/dL", "0,70 - 1,30"),
        "Sodio" => ("mmol/L", "136 - 145"),
        _ => ("ng/mL", "10 - 291"),
    };
    LabRow::new(name, value, unit, range)
}

/// Runs the imports that are due.
async fn run_due_imports(a: &App) -> R {
    drain(&a.rt.job_context(), "core", 10, Some(&["import.pdf".into()])).await?;
    Ok(())
}

/// The imports that are queued now run later, or are due again.
async fn imports_wait(a: &App, wait: bool) -> R {
    let changed = sqlx::query(
        "update job set run_after = now() + case when $1 then interval '1 hour' else interval '-1 second' end \
         where kind = 'import.pdf' and state = 'queued'",
    )
    .bind(wait)
    .execute(&a.rt.pool)
    .await?;
    assert_eq!(changed.rows_affected(), 1, "one import is queued");
    Ok(())
}

async fn run_imports(a: &App) -> R {
    run_due_imports(a).await?;
    let undone: i64 = sqlx::query_scalar("select count(*) from job where kind = 'import.pdf' and state <> 'done'")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(undone, 0, "every import ran");
    Ok(())
}

/// Imports a report of 5 May for Carmen as an upload does.
async fn report(a: &App, report_id: &str, rows: Vec<LabRow>) -> anyhow::Result<Uuid> {
    report_as(a, report_id, "Informe", "05/05/2026", rows).await
}

/// The same with another title and another printed collection time.
async fn report_as(a: &App, report_id: &str, title: &str, collected: &str, rows: Vec<LabRow>) -> anyhow::Result<Uuid> {
    sent(a, report_id, title, collected, rows, json!({"filename": "report"})).await
}

/// The same with `more` in the import's job: `force` when the file was retracted before, as an upload sets it.
async fn sent(
    a: &App,
    report_id: &str,
    title: &str,
    collected: &str,
    rows: Vec<LabRow>,
    more: Value,
) -> anyhow::Result<Uuid> {
    let doc = queued(a, report_id, title, collected, rows, more).await?;
    run_imports(a).await?;
    Ok(doc)
}

/// The same, and its import has not run yet.
async fn queued(
    a: &App,
    report_id: &str,
    title: &str,
    collected: &str,
    rows: Vec<LabRow>,
    more: Value,
) -> anyhow::Result<Uuid> {
    queued_file(a, &printed(report_id, title, collected, rows), more).await
}

/// The file of a report for Carmen.
fn printed(report_id: &str, title: &str, collected: &str, rows: Vec<LabRow>) -> Vec<u8> {
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title,
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected,
        report_id,
        pages: vec![rows],
    });
    pdf
}

/// Uploads a file for Carmen, and its import has not run yet.
async fn queued_file(a: &App, pdf: &[u8], more: Value) -> anyhow::Result<Uuid> {
    queued_for(a, "carmen", pdf, more).await
}

async fn queued_for(a: &App, who: &str, pdf: &[u8], more: Value) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let profile = a.family.profile(who);
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(profile), pdf)?;
    let mut tx = a.rt.pool.begin().await?;
    let size = pdf.len() as i64;
    let new = NewDocument::upload(a.family.household_id, Some(profile), &sha, "application/pdf", size);
    let stored = create_document(&mut tx, &new).await?;
    // the same bytes are the same report: a test that means two of them needs two files
    anyhow::ensure!(
        stored.created || more["force"] == json!(true),
        "this file is there already"
    );
    let doc = stored.id;
    let mut payload = json!({"document_id": doc, "profile_id": profile});
    for (key, value) in more.as_object().into_iter().flatten() {
        payload[key.as_str()] = value.clone();
    }
    enqueue(&mut tx, "import.pdf", &payload, EnqueueOptions::default()).await?;
    tx.commit().await?;
    Ok(doc)
}

/// A file and a copy of it with the same pages, each uploaded and imported. Between the two, `decided` is how Alex accepts
/// the one row called `name` that waits.
async fn and_a_copy(a: &App, pdf: &[u8], name: &str, decided: Value) -> anyhow::Result<(Uuid, Uuid)> {
    alex_on_carmen(a).await?;
    let first = queued_file(a, pdf, json!({"filename": "original"})).await?;
    run_imports(a).await?;
    let waiting = cards(a, first).await?;
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].1, name);
    let uri = format!("/review/{}/accept", waiting[0].0);
    let (status, body) = a.post("alex", &uri, Some(decided)).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let copy = [pdf, b"\n% copy\n"].concat();
    let second = queued_file(a, &copy, json!({"filename": "copy"})).await?;
    run_imports(a).await?;
    assert_eq!(cards(a, second).await?, [], "the copy only cites the results");
    Ok((first, second))
}

/// One printed line: each text at its place.
fn line(w: &mut Writer, y: f64, cells: &[(f64, &str)]) {
    for &(x, text) in cells {
        w.text(x, y, text, Font::Regular, 10.0);
    }
}

/// A page in English with one result in mg/dL. It has no sample number.
fn english_page(w: &mut Writer, name: &str, value: &str, range: &str) {
    let title = "Laboratory report and reference ranges for the collected sample";
    line(w, 752.0, &[(56.0, title)]);
    let patient = "Patient: Carmen Ortega   Date of birth: 1955-01-30";
    line(w, 734.0, &[(56.0, patient)]);
    line(w, 716.0, &[(56.0, "Collected: 2026-05-05")]);
    let header = [
        (56.0, "Test"),
        (245.0, "Result"),
        (340.0, "Units"),
        (430.0, "Reference range"),
    ];
    line(w, 666.0, &header);
    let cells = [(56.0, name), (245.0, value), (340.0, "mg/dL"), (430.0, range)];
    line(w, 648.0, &cells);
}

/// A report in English whose last page is Spanish and prints a creatinine of `1,250`, which is 1.25 there. It has no
/// sample number, and the import asks about that row.
fn two_languages() -> Vec<u8> {
    let mut w = Writer::new();
    for (name, value, range) in [("Glucose", "86.5", "70 - 100"), ("Uric acid", "4.2", "3 - 8")] {
        english_page(&mut w, name, value, range);
        w.new_page();
    }
    for (y, text) in [
        (752.0, "Informe de laboratorio y análisis clínicos"),
        (
            734.0,
            "Muestra de control para verificar las unidades y los valores de referencia",
        ),
        (
            714.0,
            "Las determinaciones del análisis se indican en la tabla de resultados",
        ),
    ] {
        line(&mut w, y, &[(56.0, text)]);
    }
    let header = [
        (56.0, "Prueba"),
        (245.0, "Resultado"),
        (340.0, "Unidades"),
        (415.0, "Referencia"),
        (545.0, "Validación"),
    ];
    line(&mut w, 666.0, &header);
    line(
        &mut w,
        648.0,
        &[
            (56.0, "Creatinina"),
            (245.0, "1,250"),
            (340.0, "mg/dL"),
            (430.0, "< 1,4"),
        ],
    );
    line(
        &mut w,
        630.0,
        &[
            (56.0, "Potasio"),
            (245.0, "4,25"),
            (340.0, "mmol/L"),
            (430.0, "3,5 - 5,1"),
        ],
    );
    w.finish().pdf
}

/// A report that left comes back to Carmen, and its import runs again.
async fn comes_back(a: &App, document: Uuid) -> R {
    let mut tx = a.rt.pool.begin().await?;
    let (to, by) = (a.family.profile("carmen"), a.family.user("alex"));
    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &a.rt.blobs, document, to, by, None).await?;
    tx.commit().await?;
    run_imports(a).await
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
    // a rejection needs a reason
    let body = if decision == "reject" {
        json!({"reason": "synthetic"})
    } else {
        json!({})
    };
    a.post("alex", &format!("/review/{item}/{decision}"), Some(body)).await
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

/// The newest import of `document` read the rows `printed`, by name, and each one has a live result or an open card.
async fn assert_no_row_is_lost(a: &App, document: Uuid, printed: &[&str], case: &str) -> R {
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "select c.cells->'name'->>'text', \
           exists (select 1 from observation o where o.id = c.observation_id and o.status in ('current', 'provisional')) \
           or exists (select 1 from review_item i where i.candidate_row_id = c.id and i.status = 'open') \
         from candidate_row c \
         where c.extraction_run_id = (select id from extraction_run where document_id = $1 \
           order by started_at desc, id desc limit 1) order by 1",
    )
    .bind(document)
    .fetch_all(&a.rt.pool)
    .await?;
    let expected: Vec<(String, bool)> = printed.iter().map(|name| (name.to_string(), true)).collect();
    assert_eq!(rows, expected, "{case}: each printed row has a result or a card");
    Ok(())
}

/// The printed names of the open cards of `document`.
async fn waiting(a: &App, document: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(cards(a, document).await?.into_iter().map(|(_, name)| name).collect())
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

/// The rows a second report repeated were only linked to the first one's results.
async fn repeated_rows(how: Leaves, which: Report) -> R {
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

    let gone = leaving(&a, which, first).await?;
    leave(&a, how, gone).await?;
    let expected = [("Creatinina", "0,95"), ("Glucosa", "92"), ("Sodio", "141")];
    let case = format!("{how:?}, {which:?}");
    assert_eq!(cards(&a, second).await?, [], "{case}: nothing to ask");
    if matches!(which, Report::First) {
        assert_eq!(
            owners(&a).await?,
            [second; 3],
            "{case}: the results are those of the report that stays"
        );
    }
    assert_every_row_is_there(&a, second, &expected, &format!("repeated, {how:?}, {which:?}")).await
}

/// What a person decided on the second report stays: a corrected value, a label and a rejected row.
async fn decided_rows(how: Leaves) -> R {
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
    // the repeated glucose has tests of its own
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
    Ok(())
}

#[tokio::test]
async fn i632_a_report_keeps_the_rows_it_repeated_after_a_move() -> R {
    repeated_rows(Leaves::Moved, Report::First).await
}

#[tokio::test]
async fn i632_a_report_keeps_the_rows_it_repeated_after_a_retraction() -> R {
    repeated_rows(Leaves::Retracted, Report::First).await
}

#[tokio::test]
async fn i632_what_a_person_decided_on_the_other_report_stays_after_a_move() -> R {
    decided_rows(Leaves::Moved).await
}

#[tokio::test]
async fn i632_what_a_person_decided_on_the_other_report_stays_after_a_retraction() -> R {
    decided_rows(Leaves::Retracted).await
}

#[tokio::test]
async fn i632_control_an_unrelated_report_leaves_and_every_row_stays() -> R {
    for how in [Leaves::Moved, Leaves::Retracted] {
        repeated_rows(how, Report::Unrelated).await?;
    }
    Ok(())
}

/// The report of each live result of Carmen's.
async fn owners(a: &App) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "select document_id from observation where profile_id = $1 and status in ('current', 'provisional') order by printed_name",
    )
    .bind(a.family.profile("carmen"))
    .fetch_all(&a.rt.pool)
    .await?)
}

/// Two reports with the same glucose, and the live result.
async fn shared(a: &App) -> anyhow::Result<(Uuid, Uuid, Uuid)> {
    alex_on_carmen(a).await?;
    let first = report(a, "LN-632", vec![row("Glucosa", "92"), row("Sodio", "141")]).await?;
    let second = report(a, "LN-632", vec![row("Glucosa", "92")]).await?;
    Ok((first, second, only(a, "Glucosa").await?))
}

/// The one live result of Carmen's with this name.
async fn only(a: &App, name: &str) -> anyhow::Result<Uuid> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from observation where profile_id = $1 and printed_name = $2 and status in ('current', 'provisional')",
    )
    .bind(a.family.profile("carmen"))
    .bind(name)
    .fetch_all(&a.rt.pool)
    .await?;
    anyhow::ensure!(ids.len() == 1, "{name}: {} live results", ids.len());
    Ok(ids[0])
}

/// Change a stored row in place, which the guards allow to no writer.
async fn in_place(a: &App, sql: &'static str, id: Uuid) -> R {
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    assert_eq!(
        sqlx::query(sql).bind(id).execute(&mut *tx).await?.rows_affected(),
        1,
        "{sql}"
    );
    tx.commit().await?;
    Ok(())
}

/// One column of a stored result, as text.
async fn told(a: &App, sql: &'static str, id: Uuid) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar(sql).bind(id).fetch_one(&a.rt.pool).await?)
}

/// A person labelled the result.
const LABEL: &str = "update observation set sensitivity = '{mental_health}' where id = $1";

/// The labels of the one row of `document` that waits.
async fn held_labels(a: &App, document: Uuid) -> anyhow::Result<Value> {
    let waiting = cards(a, document).await?;
    anyhow::ensure!(waiting.len() == 1, "one row waits: {waiting:?}");
    Ok(
        sqlx::query_scalar("select payload->'observation'->'sensitivity' from review_item where id = $1")
            .bind(waiting[0].0)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

/// Alex no longer reads Carmen's sensitive results.
async fn alex_reads_no_sensitive(a: &App) -> R {
    let changed = sqlx::query(
        "update profile_grant set categories = '{read:summary,read:labs}' where user_id = $1 and profile_id = $2",
    )
    .bind(a.family.user("alex"))
    .bind(a.family.profile("carmen"))
    .execute(&a.rt.pool)
    .await?;
    assert_eq!(changed.rows_affected(), 1);
    Ok(())
}

/// The result is derived again, as a new version of the app does it: another version with the same source.
async fn derived_again(a: &App, result: Uuid) -> R {
    use ownhealth_core::observations::{CommitOptions, get_observation, supersede_observation_with_options};
    use ownhealth_core::provenance::SrcRef;
    let mut tx = a.rt.pool.begin().await?;
    let old = get_observation(&mut tx, result).await?;
    let old = old.ok_or_else(|| anyhow::anyhow!("no result {result}"))?;
    let new = old.correction_input(old.preserved_effective_at());
    let options = CommitOptions::new(&old.accepted_by).with_timing(&old.timing());
    let source = SrcRef::Id(old.src_id.clone());
    supersede_observation_with_options(&mut tx, result, &new, &source, "rederive synthetic", &options).await?;
    tx.commit().await?;
    Ok(())
}

/// Alex corrects the value of `result` to 93.
async fn correct(a: &App, result: Uuid) -> R {
    let fix = json!({"name": "Glucosa", "value": "93", "unit": "mg/dL", "date": "2026-05-05",
                     "corrects": result, "reason": "typo"});
    let (status, body) = a
        .post("alex", "/profiles/carmen/manual-observations", Some(fix))
        .await?;
    assert!(status.is_success(), "{status}: {body}");
    Ok(())
}

/// The first report's result was derived again after the second report cited it. It still passes without a person, and the
/// row of the second report names the result that stays, not a version of the withdrawn one.
#[tokio::test]
async fn i632_a_row_that_cited_an_earlier_version_names_the_result_that_stays() -> R {
    let a = app().await?;
    let (first, second, shared) = shared(&a).await?;
    derived_again(&a, shared).await?;
    let cited = "select c.observation_id from candidate_row c join extraction_run r on r.id = c.extraction_run_id \
                 where r.document_id = $1 and c.state = 'confirmed'";
    let before: Uuid = sqlx::query_scalar(cited).bind(second).fetch_one(&a.rt.pool).await?;
    assert_eq!(before, shared, "the row names the version that its import found");
    leave(&a, Leaves::Moved, first).await?;
    let after: Uuid = sqlx::query_scalar(cited).bind(second).fetch_one(&a.rt.pool).await?;
    assert_eq!(after, only(&a, "Glucosa").await?, "the row names the live result");
    Ok(())
}

/// The result joins the draw of the report that stays, whose key names that report's template and not the first one's.
#[tokio::test]
async fn i632_the_result_joins_the_draw_of_the_report_that_stays() -> R {
    let key = "select report_key from observation where id = $1";
    for own_result in [true, false] {
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let first = report(&a, "LN-632", vec![row("Glucosa", "92"), row("Sodio", "141")]).await?;
        let mut rows = vec![row("Glucosa", "92")];
        if own_result {
            rows.push(row("Creatinina", "0,95"));
        }
        let second = report(&a, "LN-632", rows).await?;
        let old = told(&a, key, only(&a, "Glucosa").await?).await?.unwrap_or_default();
        let (_, rest) = old.split_once(':').unwrap_or_default();
        let expected = format!("another_template:{rest}");
        sqlx::query("update document set provider_fingerprint = 'another_template' where id = $1")
            .bind(second)
            .execute(&a.rt.pool)
            .await?;
        if own_result {
            let mut tx = a.rt.pool.begin().await?;
            sqlx::query("set local session_replication_role = replica")
                .execute(&mut *tx)
                .await?;
            sqlx::query("update observation set report_key = $1 where document_id = $2")
                .bind(&expected)
                .bind(second)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        leave(&a, Leaves::Moved, first).await?;
        let new = told(&a, key, only(&a, "Glucosa").await?).await?;
        assert_eq!(new, Some(expected), "a result of its own: {own_result}");
    }
    Ok(())
}

/// The report that stays decides how exact the time is. Two times that are not printed alike are not the same sample
/// time: the row waits with the time that its report prints.
#[tokio::test]
async fn i632_the_time_is_the_one_the_report_prints() -> R {
    for (one, other, precision, at) in [
        ("05/05/2026", "05/05/2026 00:00", "exact", "2026-05-05T00:00"),
        ("05/05/2026 00:00", "05/05/2026", "date", "2026-05-05T00:00"),
        ("05/05/2026 09:00", "05/05/2026 10:30", "exact", "2026-05-05T10:30"),
        (
            "05/05/2026 10:30",
            "05/05/2026 10:30 +02:00",
            "date",
            "2026-05-05T10:30",
        ),
    ] {
        let case = format!("{one}, then {other}");
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let rows = || vec![row("Glucosa", "92")];
        let first = report_as(&a, "LN-632", "Informe", one, rows()).await?;
        let second = report_as(&a, "LN-632", "Informe", other, rows()).await?;
        let cited: i64 = sqlx::query_scalar("select count(*) from observation_link where document_id = $1")
            .bind(second)
            .fetch_one(&a.rt.pool)
            .await?;
        assert_eq!(cited, 1, "{case}: the second report cites the result");
        leave(&a, Leaves::Moved, first).await?;
        assert_eq!(live(&a).await?, [], "{case}: a person decides");
        let waiting = cards(&a, second).await?;
        assert_eq!(waiting.len(), 1, "{case}: {waiting:?}");
        let (_, card) = a.get("alex", &format!("/review/{}", waiting[0].0)).await?;
        let held = &card["payload"];
        assert_eq!(held["effective_precision"], precision, "{case}: {card}");
        let shown = held["observation"]["effective_at"].as_str().unwrap_or_default();
        assert!(shown.starts_with(at), "{case}: {shown}");
        let (status, body) = decide(&a, waiting[0].0, "accept").await?;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let stored = "select effective_precision from observation where id = $1";
        let result = only(&a, "Glucosa").await?;
        assert_eq!(
            told(&a, stored, result).await?.as_deref(),
            Some(precision),
            "{case}: accepted"
        );
    }
    Ok(())
}

/// A preliminary report holds a provisional result, also when the report that left was a final one, and also when a
/// person accepts the row. A final report that repeats the value confirms it.
#[tokio::test]
async fn i632_a_preliminary_report_gives_a_provisional_result() -> R {
    let status = "select status from observation where id = $1";
    for (printed_alike, third, expected) in [
        (true, None, "provisional"),
        (false, None, "provisional"),
        (true, Some("Informe final"), "current"),
    ] {
        let case = format!("printed alike: {printed_alike}, third report: {third:?}");
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let rows = || vec![row("Glucosa", "92")];
        let first = report(&a, "LN-632", rows()).await?;
        let second = report_as(&a, "LN-632", "Informe preliminar", "05/05/2026", rows()).await?;
        if let Some(title) = third {
            let third = report_as(&a, "LN-632", title, "05/05/2026", rows()).await?;
            assert!(third != first && third != second, "{case}: a report of its own");
        }
        let printed = "select report_status from document where id = $1";
        assert_eq!(
            told(&a, printed, second).await?.as_deref(),
            Some("preliminary"),
            "{case}"
        );
        if !printed_alike {
            sqlx::query(
                "update candidate_row c set cells = c.cells || $1::jsonb from extraction_run r \
                 where r.id = c.extraction_run_id and r.document_id = $2",
            )
            .bind(r#"{"ref_range": {"text": "60 - 100"}}"#)
            .bind(second)
            .execute(&a.rt.pool)
            .await?;
        }
        leave(&a, Leaves::Moved, first).await?;
        for (item, _) in cards(&a, second).await? {
            let (code, body) = decide(&a, item, "accept").await?;
            assert_eq!(code, StatusCode::OK, "{case}: {body}");
        }
        let result = only(&a, "Glucosa").await?;
        assert_eq!(told(&a, status, result).await?.as_deref(), Some(expected), "{case}");
    }
    Ok(())
}

/// A report that states no date gives none to the row: a person has to name the day.
#[tokio::test]
async fn i632_a_row_without_a_date_waits_for_its_day() -> R {
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    sqlx::query("update document set collected_at = null, reported_at = null where id = $1")
        .bind(second)
        .execute(&a.rt.pool)
        .await?;
    leave(&a, Leaves::Moved, first).await?;
    assert_eq!(live(&a).await?, []);
    let waiting = cards(&a, second).await?;
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let (status, body) = decide(&a, waiting[0].0, "accept").await?;
    assert!(status.is_client_error(), "no day is named: {status}: {body}");
    let day = json!({"edits": {"effective_at": "2026-05-05T00:00:00Z"}});
    let (status, body) = a
        .post("alex", &format!("/review/{}/accept", waiting[0].0), Some(day))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored = "select (effective_at at time zone 'UTC')::date::text from observation where id = $1";
    let result = only(&a, "Glucosa").await?;
    assert_eq!(told(&a, stored, result).await?.as_deref(), Some("2026-05-05"));
    Ok(())
}

/// A change that began before the result was stored ends it after its start, and the next one starts then.
#[tokio::test]
async fn i632_a_change_that_began_earlier_leaves_no_overlap() -> R {
    let a = app().await?;
    let (first, second, one) = shared(&a).await?;
    report(&a, "LN-632", vec![row("Glucosa", "92"), row("Creatinina", "0,95")]).await?;
    let mut early = a.rt.pool.begin().await?;
    let began: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *early).await?;
    leave(&a, Leaves::Moved, first).await?;
    let two = only(&a, "Glucosa").await?;
    let (to, by) = (a.family.profile("lucia"), a.family.user("alex"));
    ownhealth_ingest_pdf::assign_document_as_system(&mut early, &a.rt.blobs, second, to, by, None).await?;
    early.commit().await?;
    let three = only(&a, "Glucosa").await?;
    let mut spans: Vec<(chrono::DateTime<chrono::Utc>, Option<chrono::DateTime<chrono::Utc>>)> = Vec::new();
    for id in [one, two, three] {
        spans.push(
            sqlx::query_as("select recorded_at, superseded_at from observation where id = $1")
                .bind(id)
                .fetch_one(&a.rt.pool)
                .await?,
        );
    }
    assert!(began < spans[1].0, "the second change began before the result it ends");
    assert!(
        spans[1].1.is_some_and(|end| end > spans[1].0),
        "no result ends before its start: {spans:?}"
    );
    assert_eq!(
        spans[0].1,
        Some(spans[1].0),
        "the second starts when the first ends: {spans:?}"
    );
    assert_eq!(
        spans[1].1,
        Some(spans[2].0),
        "the third starts when the second ends: {spans:?}"
    );
    Ok(())
}

/// The result cites the active reports that repeat it, and no report that was retracted before.
#[tokio::test]
async fn i632_a_retracted_report_does_not_cite_the_new_result() -> R {
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    let third = report(&a, "LN-632", vec![row("Glucosa", "92"), row("Creatinina", "0,95")]).await?;
    let fourth = report(&a, "LN-632", vec![row("Glucosa", "92"), row("Ferritina", "150")]).await?;
    leave(&a, Leaves::Retracted, third).await?;
    leave(&a, Leaves::Moved, first).await?;
    let result = only(&a, "Glucosa").await?;
    let mut cites: Vec<Uuid> =
        sqlx::query_scalar("select distinct document_id from observation_link where observation_id = $1")
            .bind(result)
            .fetch_all(&a.rt.pool)
            .await?;
    cites.sort_unstable();
    let mut expected = [second, fourth];
    expected.sort_unstable();
    assert_eq!(cites, expected, "not {third}");
    Ok(())
}

/// A person had decided on the shared result: they changed its value when they accepted its card, or corrected it later. A
/// person decides again, on what the second report prints. The result itself is withdrawn with the first report.
#[tokio::test]
async fn i632_what_a_person_decided_waits_for_a_person() -> R {
    let pdf = printed("LN-632", "Informe", "05/05/2026", vec![row("Glucosa", "8600")]);
    for (case, decided, printed) in [
        (
            "another value at approval",
            Some(json!({"edits": {"printed_value": "86", "value_num": "86"}})),
            "8600",
        ),
        ("another value later", None, "92"),
    ] {
        let a = app().await?;
        let (first, second) = match decided {
            Some(decided) => and_a_copy(&a, &pdf, "Glucosa", decided).await?,
            None => {
                let (first, second, shared) = shared(&a).await?;
                correct(&a, shared).await?;
                (first, second)
            }
        };
        let result = only(&a, "Glucosa").await?;
        leave(&a, Leaves::Retracted, first).await?;
        assert_eq!(live(&a).await?, [], "{case}");
        let status = "select status from observation where id = $1";
        assert_eq!(told(&a, status, result).await?.as_deref(), Some("retracted"), "{case}");
        let waiting = cards(&a, second).await?;
        assert_eq!(waiting.len(), 1, "{case}: {waiting:?}");
        let (_, card) = a.get("alex", &format!("/review/{}", waiting[0].0)).await?;
        assert_eq!(
            card["payload"]["observation"]["printed_value"],
            json!(printed),
            "{case}: as the second report prints it: {card}"
        );
    }
    Ok(())
}

/// A person had labelled the shared result. The row of the second report waits with the label, and who may not read such
/// results does not get its card. That report has no result of its own until the card is accepted, so a retraction of it
/// names none.
#[tokio::test]
async fn i632_a_labelled_result_waits_with_its_label() -> R {
    for how in [Leaves::Moved, Leaves::Retracted] {
        let a = app().await?;
        let (first, second, shared) = shared(&a).await?;
        in_place(&a, LABEL, shared).await?;
        leave(&a, how, first).await?;
        assert_eq!(live(&a).await?, [], "{how:?}");
        assert_eq!(held_labels(&a, second).await?, json!(["mental_health"]), "{how:?}");
        let uri = format!("/review/{}", cards(&a, second).await?[0].0);
        let (status, card) = a.get("alex", &uri).await?;
        assert_eq!(status, StatusCode::OK, "{how:?}: the control reads it: {card}");
        alex_reads_no_sensitive(&a).await?;
        let (status, body) = a.get("alex", &uri).await?;
        assert!(status.is_client_error(), "{how:?}: {status}: {body}");
        let uri = format!("/documents/{second}/retract");
        let (status, body) = a.post("alex", &uri, Some(json!({"reason": "wrong file"}))).await?;
        assert_eq!(status, StatusCode::OK, "{how:?}: {body}");
        assert_eq!(body["retracted_observations"], json!([]), "{how:?}: {body}");
    }
    Ok(())
}

/// The heading of a report says urine, and it is not kept with a repeated row. The card still shows the urine test, and
/// accepting it stores no blood count.
#[tokio::test]
async fn i632_a_repeated_row_of_urine_sediment_waits_as_a_urine_test() -> R {
    let a = app().await?;
    alex_on_carmen(&a).await?;
    let rows = || {
        vec![
            LabRow::new("ORINA", "", "", ""),
            LabRow::new("Leucocitos", "12", "/campo", "0 - 5"),
        ]
    };
    let mut more = rows();
    more.push(row("Sodio", "141"));
    let first = report(&a, "LN-632", more).await?;
    let second = report(&a, "LN-632", rows()).await?;
    let code = "select concat_ws(' ', loinc, specimen) from observation where id = $1";
    let shared = only(&a, "Leucocitos").await?;
    assert_eq!(told(&a, code, shared).await?.as_deref(), Some("5821-4 Urine sed"));
    in_place(&a, LABEL, shared).await?;
    leave(&a, Leaves::Retracted, first).await?;
    let waiting = cards(&a, second).await?;
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let shown: Option<String> =
        sqlx::query_scalar("select payload #>> '{observation,loinc}' from review_item where id = $1")
            .bind(waiting[0].0)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(shown.as_deref(), Some("5821-4"));
    let (status, body) = decide(&a, waiting[0].0, "accept").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let now = only(&a, "Leucocitos").await?;
    assert_eq!(told(&a, code, now).await?.as_deref(), Some("5821-4 Urine sed"));
    Ok(())
}

/// Two reports with one row each under `heading`, and the result they share.
async fn shared_under(
    a: &App,
    heading: &str,
    [name, value, unit, range]: [&str; 4],
) -> anyhow::Result<(Uuid, Uuid, Uuid)> {
    alex_on_carmen(a).await?;
    let rows = || vec![LabRow::new(heading, "", "", ""), LabRow::new(name, value, unit, range)];
    let mut more = rows();
    more.push(row("Sodio", "141"));
    let first = report(a, "LN-632", more).await?;
    let second = report(a, "LN-632", rows()).await?;
    Ok((first, second, only(a, name).await?))
}

/// The code and the specimen of a stored result.
const CODE: &str = "select concat_ws(' ', loinc, specimen) from observation where id = $1";

/// The code on the one card of `document`.
async fn code_on_card(a: &App, document: Uuid) -> anyhow::Result<Option<String>> {
    let waiting = cards(a, document).await?;
    anyhow::ensure!(waiting.len() == 1, "one row waits: {waiting:?}");
    told(
        a,
        "select payload #>> '{observation,loinc}' from review_item where id = $1",
        waiting[0].0,
    )
    .await
}

/// A creatinine under the heading of urine waits as a urine test too. Its name alone gives the one of serum.
#[tokio::test]
async fn i632_a_repeated_row_of_urine_creatinine_waits_as_a_urine_test() -> R {
    let a = app().await?;
    let (first, second, shared) = shared_under(&a, "ORINA", ["Creatinina", "120", "mg/dL", "40 - 300"]).await?;
    assert_eq!(told(&a, CODE, shared).await?.as_deref(), Some("2161-8 Urine"));
    in_place(&a, LABEL, shared).await?;
    leave(&a, Leaves::Retracted, first).await?;
    assert_eq!(code_on_card(&a, second).await?.as_deref(), Some("2161-8"));
    Ok(())
}

/// A person moved the shared result to whole blood. The card of the second report is read as its own import read the
/// row, not as the person corrected the other one.
#[tokio::test]
async fn i632_a_corrected_specimen_does_not_reach_the_row_of_another_report() -> R {
    let a = app().await?;
    let (first, second, shared) = shared(&a).await?;
    assert_eq!(told(&a, CODE, shared).await?.as_deref(), Some("2345-7 Ser/Plas"));
    let fix = json!({"name": "Glucosa", "value": "92", "unit": "mg/dL", "date": "2026-05-05",
                     "corrects": shared, "loinc": "2339-0", "reason": "whole blood"});
    let (status, body) = a
        .post("alex", "/profiles/carmen/manual-observations", Some(fix))
        .await?;
    assert!(status.is_success(), "{status}: {body}");
    let code = "select loinc from observation where id = $1";
    let corrected = only(&a, "Glucosa").await?;
    assert_eq!(told(&a, code, corrected).await?.as_deref(), Some("2339-0"));
    leave(&a, Leaves::Retracted, first).await?;
    assert_eq!(code_on_card(&a, second).await?.as_deref(), Some("2345-7"));
    Ok(())
}

/// Alex corrects the live result `name` of Carmen's, and the corrected one is given back.
async fn corrected(a: &App, name: &str, mut fix: Value) -> anyhow::Result<Uuid> {
    let read = only(a, name).await?;
    fix["corrects"] = json!(read);
    fix["date"] = json!("2026-05-05");
    fix["reason"] = json!("as on the page");
    let now = fix["name"].as_str().unwrap_or_default().to_string();
    let (status, body) = a
        .post("alex", "/profiles/carmen/manual-observations", Some(fix))
        .await?;
    anyhow::ensure!(status.is_success(), "{status}: {body}");
    only(a, &now).await
}

/// The first report of `rows`, its result `name` corrected by `fix`, and then a second one: a report of `later`, or a
/// copy of the first. The second one cites the corrected result. Then the first one leaves. The code on the card of the
/// second one is given back.
async fn card_after_a_correction(
    rows: Vec<LabRow>,
    (name, read_as): (&str, &str),
    fix: Value,
    later: Option<Vec<LabRow>>,
) -> anyhow::Result<Option<String>> {
    let a = app().await?;
    alex_on_carmen(&a).await?;
    let code = "select loinc from observation where id = $1";
    let pdf = printed("LN-632", "Informe", "05/05/2026", rows);
    let first = queued_file(&a, &pdf, json!({"filename": "original"})).await?;
    run_imports(&a).await?;
    assert_eq!(told(&a, code, only(&a, name).await?).await?.as_deref(), Some(read_as));
    let given = fix["loinc"].as_str().unwrap_or(read_as).to_string();
    let result = corrected(&a, name, fix).await?;
    assert_eq!(told(&a, code, result).await?, Some(given));
    let pdf = match later {
        Some(rows) => printed("LN-632", "Informe", "05/05/2026", rows),
        None => [&pdf[..], b"\n% copy\n"].concat(),
    };
    let second = queued_file(&a, &pdf, json!({"filename": "second"})).await?;
    run_imports(&a).await?;
    let cited = "select c.observation_id::text from candidate_row c join extraction_run r on r.id = c.extraction_run_id \
                 where r.document_id = $1 and c.state = 'confirmed'";
    assert_eq!(told(&a, cited, second).await?, Some(result.to_string()));
    leave(&a, Leaves::Retracted, first).await?;
    code_on_card(&a, second).await
}

/// One row under the heading of urine.
fn under_urine(name: &str, value: &str, unit: &str, range: &str) -> Vec<LabRow> {
    vec![LabRow::new("ORINA", "", "", ""), LabRow::new(name, value, unit, range)]
}

/// The copy of a report is uploaded after a person corrected the value only. Its card is still the urine test.
#[tokio::test]
async fn i632_a_copy_uploaded_after_a_corrected_value_waits_as_a_urine_test() -> R {
    let rows = under_urine("Creatinina", "120", "mg/dL", "40 - 300");
    let fix = json!({"name": "Creatinina", "value": "130", "unit": "mg/dL", "ref_text": "40 - 300"});
    let card = card_after_a_correction(rows, ("Creatinina", "2161-8"), fix, None).await?;
    assert_eq!(card.as_deref(), Some("2161-8"));
    Ok(())
}

/// A person corrected a urine test to another test, of blood, and a later report prints that one.
#[tokio::test]
async fn i632_a_report_that_joins_a_result_corrected_to_glucose_waits_as_glucose() -> R {
    let rows = under_urine("Creatinina", "25", "mg/dL", "20 - 40");
    let fix = json!({"name": "Glucosa", "value": "92", "unit": "mg/dL", "ref_text": "70 - 110", "loinc": "2345-7"});
    let later = vec![LabRow::new("Glucosa", "92", "mg/dL", "70 - 110")];
    let card = card_after_a_correction(rows, ("Creatinina", "2161-8"), fix, Some(later)).await?;
    assert_eq!(card.as_deref(), Some("2345-7"));
    Ok(())
}

/// A person corrected a urine test to the same test of serum, and a later report prints it without a heading.
#[tokio::test]
async fn i632_a_report_that_joins_a_result_corrected_to_serum_waits_as_a_serum_test() -> R {
    let rows = under_urine("Creatinina", "25", "mg/dL", "20 - 40");
    let fix = json!({"name": "Creatinina", "value": "25", "unit": "mg/dL", "ref_text": "20 - 40", "loinc": "2160-0"});
    let later = vec![LabRow::new("Creatinina", "25", "mg/dL", "20 - 40")];
    let card = card_after_a_correction(rows, ("Creatinina", "2161-8"), fix, Some(later)).await?;
    assert_eq!(card.as_deref(), Some("2160-0"));
    Ok(())
}

/// A person corrected a blood test to a urine test. The card of a copy is read by the name that it prints.
#[tokio::test]
async fn i632_a_copy_of_glucose_corrected_to_a_urine_test_waits_as_glucose() -> R {
    let rows = vec![LabRow::new("Glucosa", "92", "mg/dL", "70 - 110")];
    let fix = json!({"name": "Creatinina", "value": "92", "unit": "mg/dL", "ref_text": "40 - 300", "loinc": "2161-8"});
    let card = card_after_a_correction(rows, ("Glucosa", "2345-7"), fix, None).await?;
    assert_eq!(card.as_deref(), Some("2345-7"));
    Ok(())
}

/// The same with a blood count that a person corrected to cells counted in urine sediment.
#[tokio::test]
async fn i632_a_copy_of_a_blood_count_corrected_to_a_urine_sediment_waits_as_a_blood_count() -> R {
    let rows = vec![LabRow::new("Leucocitos", "6,4", "x10^3/µL", "4,0 - 11,0")];
    let fix = json!({"name": "Leucocitos", "value": "4", "unit": "/campo", "ref_text": "0 - 5", "loinc": "5821-4"});
    let card = card_after_a_correction(rows, ("Leucocitos", "6690-2"), fix, None).await?;
    assert_eq!(card.as_deref(), Some("6690-2"));
    Ok(())
}

/// A heading of blood is not kept with the row either. Its card is read by the name alone, as before.
#[tokio::test]
async fn i632_a_repeated_row_under_a_heading_of_blood_is_read_by_its_name() -> R {
    for name in ["Glucosa", "Blood sugar"] {
        let a = app().await?;
        let (first, second, shared) = shared_under(&a, "SANGRE", [name, "92", "mg/dL", "70 - 110"]).await?;
        assert_eq!(told(&a, CODE, shared).await?.as_deref(), Some("2339-0 Bld"), "{name}");
        in_place(&a, LABEL, shared).await?;
        leave(&a, Leaves::Retracted, first).await?;
        assert_eq!(code_on_card(&a, second).await?.as_deref(), Some("2345-7"), "{name}");
    }
    Ok(())
}

/// A name of Carmen's for the test `group` is saved, and its row under the heading of urine is stored as `code`. Then the
/// name is saved for the test `later`. The card keeps `code`.
async fn a_name_saved_later(group: &str, later: &str, [value, unit, range]: [&str; 3], code: &str) -> R {
    use ownhealth_normalize::{AliasIn, add_alias};
    let a = app().await?;
    let name = "Prueba sintetica";
    let saved = AliasIn {
        household_id: a.family.household_id,
        profile_id: Some(a.family.profile("carmen")),
        alias: name,
        alias_group: group,
        lang: Some("es"),
        ..AliasIn::default()
    };
    add_alias(&mut *a.rt.pool.acquire().await?, &saved).await?;
    let (first, second, shared) = shared_under(&a, "ORINA", [name, value, unit, range]).await?;
    let loinc = "select loinc from observation where id = $1";
    assert_eq!(told(&a, loinc, shared).await?.as_deref(), Some(code));
    in_place(&a, LABEL, shared).await?;
    let again = AliasIn {
        alias_group: later,
        ..saved
    };
    add_alias(&mut *a.rt.pool.acquire().await?, &again).await?;
    leave(&a, Leaves::Retracted, first).await?;
    assert_eq!(code_on_card(&a, second).await?.as_deref(), Some(code));
    Ok(())
}

/// A name saved after the import for a blood test puts no blood test on the card.
#[tokio::test]
async fn i632_a_name_saved_later_puts_no_blood_test_on_the_card_of_a_urine_sediment() -> R {
    let row = ["12", "/campo", "0 - 5"];
    a_name_saved_later("urine_wbc_hpf", "neutrophils_abs", row, "5821-4").await
}

/// The same for a creatinine and a glucose of whole blood.
#[tokio::test]
async fn i632_a_name_saved_later_puts_no_blood_test_on_the_card_of_a_urine_creatinine() -> R {
    let row = ["120", "mg/dL", "40 - 300"];
    a_name_saved_later("urine_creatinine", "glucose_blood", row, "2161-8").await
}

/// A name that says blood or serum decides, also where the import read the row under the heading of urine.
#[tokio::test]
async fn i632_a_name_that_says_blood_decides_over_the_heading_of_urine() -> R {
    for (row, read, name, code) in [
        (
            ["Leucocitos", "12", "/campo", "0 - 5"],
            "5821-4 Urine sed",
            "Leucocitos en sangre",
            "6690-2",
        ),
        (
            ["Creatinina", "120", "mg/dL", "40 - 300"],
            "2161-8 Urine",
            "Creatinina en suero",
            "2160-0",
        ),
    ] {
        let a = app().await?;
        let (first, second, shared) = shared_under(&a, "ORINA", row).await?;
        assert_eq!(told(&a, CODE, shared).await?.as_deref(), Some(read));
        let renamed = sqlx::query(
            "update candidate_row c set cells = jsonb_set(c.cells, '{name,text}', to_jsonb($1::text)) \
             from extraction_run r \
             where r.id = c.extraction_run_id and c.cells->'name'->>'text' = $3 and r.document_id = $2",
        )
        .bind(name)
        .bind(second)
        .bind(row[0])
        .execute(&a.rt.pool)
        .await?;
        assert_eq!(renamed.rows_affected(), 1, "{name}");
        leave(&a, Leaves::Retracted, first).await?;
        assert_eq!(code_on_card(&a, second).await?.as_deref(), Some(code), "{name}");
    }
    Ok(())
}

/// A report comes back and repeats a labelled result of a later one. Its card has the label too, and who may not read such
/// results does not get it.
#[tokio::test]
async fn i632_a_report_that_comes_back_keeps_the_label() -> R {
    let a = app().await?;
    alex_on_carmen(&a).await?;
    let rows = || vec![row("Glucosa", "92")];
    let mut more = rows();
    more.push(row("Sodio", "141"));
    let first = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30", more).await?;
    let second = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30", rows()).await?;
    leave(&a, Leaves::Moved, first).await?;
    let result = only(&a, "Glucosa").await?;
    assert_eq!(owners(&a).await?, [second]);
    in_place(&a, LABEL, result).await?;
    comes_back(&a, first).await?;
    assert_eq!(waiting(&a, first).await?, ["Glucosa"]);
    assert_eq!(held_labels(&a, first).await?, json!(["mental_health"]));
    let uri = format!("/review/{}", cards(&a, first).await?[0].0);
    let (status, card) = a.get("alex", &uri).await?;
    assert_eq!(status, StatusCode::OK, "the control reads it: {card}");
    alex_reads_no_sensitive(&a).await?;
    let (status, body) = a.get("alex", &uri).await?;
    assert!(status.is_client_error(), "{status}: {body}");
    Ok(())
}

/// The second report moves, and then the first one is retracted before the import of the second one runs again. The second
/// one gets nothing: no result and no card.
#[tokio::test]
async fn i632_a_report_that_left_before_gets_nothing() -> R {
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    let mut tx = a.rt.pool.begin().await?;
    let (to, by) = (a.family.profile("lucia"), a.family.user("alex"));
    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &a.rt.blobs, second, to, by, None).await?;
    tx.commit().await?;
    imports_wait(&a, true).await?;
    let uri = format!("/documents/{first}/retract");
    let (status, body) = a.post("alex", &uri, Some(json!({"reason": "wrong file"}))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(live(&a).await?, [], "each result left with the first report");
    let results: i64 = sqlx::query_scalar("select count(*) from observation where document_id = $1")
        .bind(second)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!((results, cards(&a, second).await?), (0, vec![]));
    Ok(())
}

/// A later reading of the second report found another sample time, another language and other separators, and did not find
/// these rows. The report keeps those of its last reading only. So each row waits without a date. A person had accepted the
/// result, so its number does not tell how the text is read: the row is read in the language of the report.
#[tokio::test]
async fn i632_a_row_of_an_earlier_reading_waits_without_a_time() -> R {
    for later in [false, true] {
        let case = format!("a later reading: {later}");
        let a = app().await?;
        let (first, second) = and_a_copy(&a, &two_languages(), "Creatinina", json!({})).await?;
        if later {
            let read = sqlx::query(
                "insert into extraction_run (document_id, engine, engine_version, extractor, extractor_version, \
                   config_hash, started_at, status, finished_at) \
                 select document_id, engine, engine_version, extractor, extractor_version, config_hash, \
                   clock_timestamp(), 'done', clock_timestamp() from extraction_run where document_id = $1",
            )
            .bind(second)
            .execute(&a.rt.pool)
            .await?;
            assert_eq!(read.rows_affected(), 1, "it was read once");
            sqlx::query(
                "update document set flags = flags || '{\"number_formats\": {\"1\": \"es\", \"2\": \"es\", \"3\": \"en\"}}', \
                   language = 'es' where id = $1",
            )
            .bind(second)
            .execute(&a.rt.pool)
            .await?;
        }
        leave(&a, Leaves::Moved, first).await?;
        let read: Vec<(String, f64, bool, bool)> = sqlx::query_as(
            "select payload->'observation'->>'printed_name', (payload->'observation'->>'value_num')::float8, \
               'ambiguous_separator' = any(reasons), 'date_invalid' = any(reasons) \
             from review_item where document_id = $1 and status = 'open' order by 1",
        )
        .bind(second)
        .fetch_all(&a.rt.pool)
        .await?;
        let read: Vec<_> = read
            .iter()
            .map(|(name, n, unclear, undated)| (name.as_str(), *n, *unclear, *undated))
            .collect();
        if !later {
            assert_eq!(read, [("Creatinina", 1.25, true, false)], "{case}: the others pass");
            continue;
        }
        assert_eq!(live(&a).await?, [], "{case}");
        assert_eq!(read.len(), 4, "{case}: {read:?}");
        assert_eq!(read[0], ("Creatinina", 1.25, true, true), "{case}");
        assert!(read.iter().all(|row| row.3), "{case}: a person names the day: {read:?}");
        let item = cards(&a, second).await?[0].0;
        let (status, body) = decide(&a, item, "accept").await?;
        assert!(status.is_client_error(), "{case}: no day is named: {status}: {body}");
    }
    Ok(())
}

/// A report that leaves together with the first one gets nothing.
#[tokio::test]
async fn i632_a_report_that_leaves_too_gets_no_result() -> R {
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    sqlx::query("update document set flags = flags || jsonb_build_object('parent_document', $1::text) where id = $2")
        .bind(first.to_string())
        .bind(second)
        .execute(&a.rt.pool)
        .await?;
    leave(&a, Leaves::Retracted, first).await?;
    assert_eq!(live(&a).await?, []);
    assert_eq!(cards(&a, second).await?, []);
    Ok(())
}

/// A report can cite the result while the first one leaves. That report gets the result too.
#[tokio::test]
async fn i632_a_citation_written_meanwhile_counts() -> R {
    let a = app().await?;
    let (first, second, shared) = shared(&a).await?;
    // the citation is taken away, and comes back in a transaction that holds the result
    let source: String = sqlx::query_scalar(
        "delete from observation_link where observation_id = $1 and document_id = $2 returning src_id",
    )
    .bind(shared)
    .bind(second)
    .fetch_one(&a.rt.pool)
    .await?;
    let mut citing = a.rt.pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *citing)
        .await?;
    ownhealth_core::dedup::link_observation(&mut citing, shared, &source, Some(second)).await?;
    let waits = async {
        for _ in 0..200 {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database() and $1 = any(pg_blocking_pids(pid))",
            )
            .bind(holder)
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting > 0 {
                citing.commit().await?;
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        anyhow::bail!("the change never waited for the result")
    };
    let (left, waited) = tokio::join!(leave(&a, Leaves::Moved, first), waits);
    waited?;
    left?;
    assert_eq!(owners(&a).await?, [second]);
    Ok(())
}

/// A result that a person withdrew before stays withdrawn.
#[tokio::test]
async fn i632_a_result_withdrawn_before_stays_withdrawn() -> R {
    let a = app().await?;
    let (first, second, shared) = shared(&a).await?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_core::lifecycle::retract(&mut tx, "observation", shared, "not hers").await?;
    tx.commit().await?;
    leave(&a, Leaves::Moved, first).await?;
    assert_eq!(live(&a).await?, []);
    assert_eq!(cards(&a, second).await?, []);
    Ok(())
}

/// Of three reports with one result the oldest that stays gets it, then the next one.
#[tokio::test]
async fn i632_the_next_report_gets_the_result_each_time() -> R {
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    let third = report(&a, "LN-632", vec![row("Glucosa", "92"), row("Creatinina", "0,95")]).await?;
    for (gone, next) in [(first, second), (second, third)] {
        leave(&a, Leaves::Retracted, gone).await?;
        let result = only(&a, "Glucosa").await?;
        let document: Uuid = sqlx::query_scalar("select document_id from observation where id = $1")
            .bind(result)
            .fetch_one(&a.rt.pool)
            .await?;
        assert_eq!(document, next);
    }
    Ok(())
}

/// Rows that do not say the same are not taken for each other: a person decides on the row as its report prints it.
#[tokio::test]
async fn i632_a_row_that_differs_waits_for_a_person() -> R {
    for (case, both, change, stored) in [
        (
            "another unit",
            false,
            r#"{"value": {"text": "0,92"}, "unit": {"text": "g/L"}}"#,
            ("Glucosa", "0,92", "g/L", "70 - 110"),
        ),
        (
            "another range",
            false,
            r#"{"ref_range": {"text": "60 - 100"}}"#,
            ("Glucosa", "92", "mg/dL", "60 - 100"),
        ),
        // the name of both rows says urine, and the stored code is one of blood
        (
            "a specimen that does not fit",
            true,
            r#"{"name": {"text": "Glucosa en orina"}}"#,
            ("Glucosa en orina", "92", "mg/dL", "70 - 110"),
        ),
    ] {
        let a = app().await?;
        let (first, second, shared) = shared(&a).await?;
        let changed = sqlx::query(
            "update candidate_row c set cells = c.cells || $1::jsonb from extraction_run r \
             where r.id = c.extraction_run_id and c.cells->'name'->>'text' = 'Glucosa' and (r.document_id = $2 or $3)",
        )
        .bind(change)
        .bind(second)
        .bind(both)
        .execute(&a.rt.pool)
        .await?;
        assert_eq!(changed.rows_affected(), if both { 2 } else { 1 }, "{case}");
        leave(&a, Leaves::Moved, first).await?;
        assert_eq!(live(&a).await?, [], "{case}");
        let waiting = cards(&a, second).await?;
        assert_eq!(waiting.len(), 1, "{case}: {waiting:?}");
        let (_, card) = a.get("alex", &format!("/review/{}", waiting[0].0)).await?;
        assert!(!card.to_string().contains(&first.to_string()), "{case}: {card}");
        assert!(!card.to_string().contains(&shared.to_string()), "{case}: {card}");
        let (status, body) = decide(&a, waiting[0].0, "accept").await?;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let printed: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
            "select printed_name, printed_value, printed_unit, printed_ref_range from observation \
             where profile_id = $1 and status in ('current', 'provisional')",
        )
        .bind(a.family.profile("carmen"))
        .fetch_all(&a.rt.pool)
        .await?;
        let as_text = |(name, value, unit, range): &(&str, &str, &str, &str)| {
            (
                name.to_string(),
                value.to_string(),
                Some(unit.to_string()),
                Some(range.to_string()),
            )
        };
        assert_eq!(printed, [as_text(&stored)], "{case}: as the second report prints it");
        assert_eq!(owners(&a).await?, [second], "{case}");
    }
    Ok(())
}

/// A report comes back, or its import runs after the one of a later report. The row that the later report holds too
/// waits, also when the page prints the hour, and its card names that result. So a person sees that the value is there.
#[tokio::test]
async fn i632_a_row_that_a_later_report_holds_waits() -> R {
    for (collected, late) in [
        ("05/05/2026", false),
        ("05/05/2026 10:30", false),
        ("05/05/2026", true),
        ("05/05/2026 10:30", true),
    ] {
        let case = format!("{collected}, its import ran late: {late}");
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let (more, rows) = (json!({}), vec![row("Glucosa", "92"), row("Sodio", "141")]);
        let first = queued(&a, "LN-632", "Informe", collected, rows, more.clone()).await?;
        if late {
            imports_wait(&a, true).await?;
        } else {
            run_imports(&a).await?;
        }
        let second = queued(&a, "LN-632", "Informe", collected, vec![row("Glucosa", "92")], more).await?;
        run_due_imports(&a).await?;
        if late {
            imports_wait(&a, false).await?;
            run_imports(&a).await?;
        } else {
            leave(&a, Leaves::Moved, first).await?;
            comes_back(&a, first).await?;
        }
        let result = only(&a, "Glucosa").await?;
        assert_eq!(owners(&a).await?, [second, first], "{case}: glucose, then sodium");
        assert_eq!(waiting(&a, first).await?, ["Glucosa"], "{case}");
        assert_no_row_is_lost(&a, first, &["Glucosa", "Sodio"], &case).await?;
        let (item, _) = cards(&a, first).await?[0];
        let (status, card) = a.get("alex", &format!("/review/{item}")).await?;
        assert_eq!(status, StatusCode::OK, "{case}: {card}");
        assert!(
            card.to_string().contains(&result.to_string()),
            "{case}: the card names the result: {card}"
        );
        let (status, body) = decide(&a, item, "reject").await?;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        assert_eq!(only(&a, "Glucosa").await?, result, "{case}: the result stays as it is");
    }
    Ok(())
}

/// The same with two files that print the same pages and no sample number.
#[tokio::test]
async fn i632_an_original_that_comes_back_waits_beside_its_copy() -> R {
    let a = app().await?;
    let (first, second) = and_a_copy(&a, &two_languages(), "Creatinina", json!({})).await?;
    leave(&a, Leaves::Moved, first).await?;
    assert_eq!(waiting(&a, second).await?, ["Creatinina"], "a person had accepted it");
    comes_back(&a, first).await?;
    assert_eq!(owners(&a).await?, [second; 3], "no value is stored twice");
    assert_eq!(
        waiting(&a, first).await?,
        ["Creatinina", "Glucose", "Potasio", "Uric acid"]
    );
    assert_no_row_is_lost(
        &a,
        first,
        &["Creatinina", "Glucose", "Potasio", "Uric acid"],
        "the original",
    )
    .await
}

/// An earlier report can point to a result of a later one: it prints another hour, so the later one got the result. A
/// third report comes back. It came in between the two, so it does not cite that result through the earlier one. Its card has
/// the label of that result.
#[tokio::test]
async fn i632_an_earlier_report_gives_no_result_of_a_later_one() -> R {
    let a = app().await?;
    alex_on_carmen(&a).await?;
    let (half_past, nine) = ("05/05/2026 10:30", "05/05/2026 09:00");
    let glucose = || row("Glucosa", "92");
    let first = report_as(&a, "LN-632", "Informe", half_past, vec![glucose(), row("Sodio", "141")]).await?;
    let earlier = vec![glucose(), row("Creatinina", "0,95")];
    let earlier = report_as(&a, "LN-632", "Informe", nine, earlier).await?;
    let between = vec![glucose(), row("Ferritina", "150")];
    let between = report_as(&a, "LN-632", "Informe", half_past, between).await?;
    let later = report_as(&a, "LN-632", "Informe", half_past, vec![glucose()]).await?;
    leave(&a, Leaves::Moved, between).await?;
    leave(&a, Leaves::Moved, first).await?;
    let result = only(&a, "Glucosa").await?;
    assert_eq!(owners(&a).await?, [earlier, later], "creatinine, then glucose");
    citing(&a, result, earlier).await?;
    in_place(&a, LABEL, result).await?;
    comes_back(&a, between).await?;
    assert_eq!(waiting(&a, between).await?, ["Glucosa"]);
    assert_eq!(held_labels(&a, between).await?, json!(["mental_health"]));
    assert_eq!(only(&a, "Glucosa").await?, result);
    assert_no_row_is_lost(&a, between, &["Ferritina", "Glucosa"], "the third report").await
}

/// The answer to a retraction names each result that the report had stored. The one whose value stays is among them: it
/// ended, and the other report has a new one.
#[tokio::test]
async fn i632_a_retraction_names_every_result_that_ended() -> R {
    let a = app().await?;
    let (first, _, shared) = shared(&a).await?;
    let mut expected = [shared.to_string(), only(&a, "Sodio").await?.to_string()];
    expected.sort_unstable();
    let uri = format!("/documents/{first}/retract");
    let (status, body) = a.post("alex", &uri, Some(json!({"reason": "wrong file"}))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut named: Vec<String> = serde_json::from_value(body["retracted_observations"].clone())?;
    named.sort_unstable();
    assert_eq!(named, expected);
    Ok(())
}

/// A person gave the row of the second report another value. The report that comes back prints the old one, so it waits.
#[tokio::test]
async fn i632_a_report_that_comes_back_waits_beside_a_corrected_value() -> R {
    let a = app().await?;
    let (first, second, shared) = shared(&a).await?;
    correct(&a, shared).await?;
    leave(&a, Leaves::Moved, first).await?;
    let held = cards(&a, second).await?;
    assert_eq!(held.len(), 1, "the corrected value waits: {held:?}");
    let uri = format!("/review/{}/accept", held[0].0);
    let edits = json!({"edits": {"printed_value": "93", "value_num": "93"}});
    let (status, body) = a.post("alex", &uri, Some(edits)).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    comes_back(&a, first).await?;
    assert_eq!(waiting(&a, first).await?, ["Glucosa"]);
    let value = "select printed_value from observation where id = $1";
    let stored = told(&a, value, only(&a, "Glucosa").await?).await?;
    assert_eq!(stored.as_deref(), Some("93"));
    Ok(())
}

/// The row that waits has the number that its page prints, with the warning of its import.
#[tokio::test]
async fn i632_a_row_keeps_the_separators_of_its_page() -> R {
    let a = app().await?;
    let decided = json!({"edits": {"printed_value": "1.3", "value_num": "1.3"}});
    let (first, second) = and_a_copy(&a, &two_languages(), "Creatinina", decided).await?;
    // another day, so the row of the copy waits
    let fix = json!({"name": "Creatinina", "value": "1.3", "unit": "mg/dL", "date": "2026-05-04",
                     "corrects": only(&a, "Creatinina").await?, "reason": "another day"});
    let (status, body) = a
        .post("alex", "/profiles/carmen/manual-observations", Some(fix))
        .await?;
    assert!(status.is_success(), "{status}: {body}");
    leave(&a, Leaves::Moved, first).await?;
    assert_eq!(creatinine_card(&a, second).await?, (1.25, true));
    let waiting = cards(&a, second).await?;
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let (status, body) = decide(&a, waiting[0].0, "accept").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let number: f64 = sqlx::query_scalar("select value_num::float8 from observation where id = $1")
        .bind(only(&a, "Creatinina").await?)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(number, 1.25, "as it is stored");
    Ok(())
}

/// The number on the creatinine card of `document`, and whether the card says that its separator is unclear.
async fn creatinine_card(a: &App, document: Uuid) -> anyhow::Result<(f64, bool)> {
    Ok(sqlx::query_as(
        "select (payload->'observation'->>'value_num')::float8, 'ambiguous_separator' = any(reasons) \
         from review_item where document_id = $1 and status = 'open' \
           and payload->'observation'->>'printed_name' = 'Creatinina'",
    )
    .bind(document)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// An import of an earlier version did not keep how the page writes its numbers. `1,250` is 1.25 or 1250 then. The number
/// that the first report's import stored by itself tells which. One that a person corrected to 1250 does not: the row is
/// read in the language of its report. Both cards say that the separator is unclear.
#[tokio::test]
async fn i632_a_corrected_number_does_not_tell_how_a_row_is_read() -> R {
    for (case, corrected, language) in [
        ("the import stored it", false, "en"),
        ("a person corrected it", true, "es"),
    ] {
        let a = app().await?;
        let (first, second) = and_a_copy(&a, &two_languages(), "Creatinina", json!({})).await?;
        let result = only(&a, "Creatinina").await?;
        if corrected {
            let fix = json!({"name": "Creatinina", "value": "1250", "unit": "mg/dL", "date": "2026-05-05",
                             "corrects": result, "reason": "typo"});
            let (status, body) = a
                .post("alex", "/profiles/carmen/manual-observations", Some(fix))
                .await?;
            assert!(status.is_success(), "{case}: {status}: {body}");
        } else {
            in_place(&a, "update observation set accepted_by = 'auto' where id = $1", result).await?;
        }
        // another day, so the row of the copy waits in both cases
        sqlx::query(
            "update document set flags = flags - 'number_formats', language = $2, \
               collected_at = collected_at + interval '1 day' where id = $1",
        )
        .bind(second)
        .bind(language)
        .execute(&a.rt.pool)
        .await?;
        leave(&a, Leaves::Moved, first).await?;
        assert_eq!(creatinine_card(&a, second).await?, (1.25, true), "{case}");
    }
    Ok(())
}

/// A report whose cover page is a scan, and its OCR finds another sample time and no row. The report prints that time from
/// then on, and it is the one of the first report. But the row was read with the time before, so it waits without a date.
/// In the control OCR has not run.
#[tokio::test]
async fn i632_a_later_reading_without_rows_counts() -> R {
    use ownhealth_ingest_pdf::{OcrPages, extract::extract, import_ocr};
    let two_pages = |collected: &str, rows: Vec<LabRow>| {
        lab_report_pdf(&LabReport {
            lab: "LabNorte",
            title: "Informe",
            patient: "ORTEGA, CARMEN",
            birth: "30/01/1955",
            collected,
            report_id: "LN-632",
            pages: vec![Vec::new(), rows],
        })
        .0
    };
    for read in [false, true] {
        let case = format!("OCR read the cover: {read}");
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let glucose = || vec![row("Glucosa", "92")];
        let first = report_as(&a, "LN-632", "Informe", "05/05/2026 09:00", glucose()).await?;
        let file = two_pages("05/05/2026 10:30", glucose());
        let second = queued_file(&a, &file, json!({"filename": "report"})).await?;
        run_imports(&a).await?;
        assert_eq!(owners(&a).await?, [first], "{case}: the second report cites the result");
        if read {
            let mut pages = extract(&two_pages("05/05/2026 09:00", glucose()))?.pdf.pages;
            pages.truncate(1);
            let ocr = OcrPages {
                pages,
                engine: "test".into(),
                engine_version: "1".into(),
                check: Box::new(|_, _| (Vec::new(), 1.0)),
            };
            let mut tx = a.rt.pool.begin().await?;
            import_ocr(&mut tx, &a.rt.blobs, second, &ocr, 0.95).await?;
            tx.commit().await?;
        }
        let printed = "select to_char(collected_at at time zone 'UTC', 'HH24:MI') from document where id = $1";
        let time = if read { "09:00" } else { "10:30" };
        assert_eq!(told(&a, printed, second).await?.as_deref(), Some(time), "{case}");
        leave(&a, Leaves::Moved, first).await?;
        assert_eq!(live(&a).await?, [], "{case}: a person decides");
        let undated: Vec<bool> = sqlx::query_scalar(
            "select 'date_invalid' = any(reasons) from review_item \
             where document_id = $1 and status = 'open' and kind = 'candidate_row'",
        )
        .bind(second)
        .fetch_all(&a.rt.pool)
        .await?;
        assert_eq!(undated, [read], "{case}: whether the row waits without a date");
    }
    Ok(())
}

/// The change holds the report that stays, so that report cannot leave at the same time.
#[tokio::test]
async fn i632_the_report_that_stays_is_held() -> R {
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_core::review_locks::lock_document_for_retraction(&mut tx, first).await?;
    let taken = sqlx::query("select 1 from document where id = $1 for update nowait")
        .bind(second)
        .execute(&a.rt.pool)
        .await;
    let code = taken
        .err()
        .and_then(|e| e.as_database_error().and_then(|e| e.code().map(|c| c.to_string())));
    assert_eq!(code.as_deref(), Some("55P03"));
    Ok(())
}

/// A report that leaves names an earlier one. It holds that one from the start, so two reports of one sample can leave at
/// the same time, one after the other.
#[tokio::test]
async fn i632_a_report_that_leaves_holds_the_one_it_names() -> R {
    use ownhealth_core::review_locks::{lock_document_for_change, lock_document_for_retraction};
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    for (edition, copy) in [(Some(first), None), (None, Some(first)), (None, None)] {
        sqlx::query("update document set supersedes_document = $2, near_duplicate_of = $3 where id = $1")
            .bind(second)
            .bind(edition)
            .bind(copy)
            .execute(&a.rt.pool)
            .await?;
        for moved in [true, false] {
            let mut tx = a.rt.pool.begin().await?;
            if moved {
                lock_document_for_change(&mut tx, second, Some(a.family.profile("lucia"))).await?;
            } else {
                lock_document_for_retraction(&mut tx, second).await?;
            }
            let taken = sqlx::query("select 1 from document where id = $1 for update nowait")
                .bind(first)
                .execute(&a.rt.pool)
                .await;
            let code = taken
                .err()
                .and_then(|e| e.as_database_error().and_then(|e| e.code().map(|c| c.to_string())));
            let expected = edition.or(copy).map(|_| "55P03");
            assert_eq!(code.as_deref(), expected, "moved: {moved}, {edition:?}, {copy:?}");
        }
    }
    Ok(())
}

/// At every moment there is one value: before the report leaves, while it does, and after.
#[tokio::test]
async fn i632_a_past_day_shows_one_value() -> R {
    let a = app().await?;
    let (first, _, old) = shared(&a).await?;
    leave(&a, Leaves::Moved, first).await?;
    let new = only(&a, "Glucosa").await?;
    let (left, stored): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "select o.superseded_at, n.recorded_at from observation o, observation n where o.id = $1 and n.id = $2",
    )
    .bind(old)
    .bind(new)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(left, stored, "one ends when the other starts");
    let tick = chrono::Duration::microseconds(1);
    let day = chrono::Duration::days(1);
    // both rows were read before this test moves the old one's start into the past
    in_place(
        &a,
        "update observation set recorded_at = recorded_at - interval '3 days' where id = $1",
        old,
    )
    .await?;
    let sql = format!(
        "select id from observation o where printed_name = 'Glucosa' and profile_id = $2 and {}",
        ownhealth_core::lifecycle::visible_sql("o", "$1")
    );
    for (at, expected) in [
        (left - day, Some(old)),
        (left - tick, Some(old)),
        (stored, Some(new)),
        (stored + day, Some(new)),
    ] {
        let shown: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(at)
            .bind(a.family.profile("carmen"))
            .fetch_all(&a.rt.pool)
            .await?;
        assert_eq!(
            shown,
            expected.into_iter().collect::<Vec<_>>(),
            "at {at}, left {left}, stored {stored}"
        );
    }
    Ok(())
}

/// When the result of the report that stays cannot be stored, the first report does not leave.
#[tokio::test]
async fn i632_both_steps_happen_or_none() -> R {
    let a = app().await?;
    let (first, _, old) = shared(&a).await?;
    for sql in [
        "create function refuse_row() returns trigger language plpgsql as $$ begin raise exception 'refused'; end $$",
        "create trigger refuse_row before insert on observation for each row execute function refuse_row()",
    ] {
        sqlx::query(sql).execute(&a.rt.pool).await?;
    }
    let uri = format!("/documents/{first}/retract");
    let (status, body) = a.post("alex", &uri, Some(json!({"reason": "wrong file"}))).await?;
    assert!(status.is_server_error(), "{status}: {body}");
    assert_eq!(only(&a, "Glucosa").await?, old);
    let state: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(first)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "active");
    Ok(())
}

/// The source with which `document` cites `result`.
async fn citing(a: &App, result: Uuid, document: Uuid) -> anyhow::Result<String> {
    Ok(
        sqlx::query_scalar("select src_id from observation_link where observation_id = $1 and document_id = $2")
            .bind(result)
            .bind(document)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

/// The source of a file approved from an archive shows each result that cites it. So such a file gets no result and no
/// card, and its source does not come to the result of another report. The control is the same file as an ordinary one.
#[tokio::test]
async fn i632_a_file_from_an_archive_is_left_out() -> R {
    for (archive, another) in [(true, false), (true, true), (false, false)] {
        let case = format!("from an archive: {archive}, another report: {another}");
        let a = app().await?;
        let (first, second, shared) = shared(&a).await?;
        let source = citing(&a, shared, second).await?;
        if archive {
            sqlx::query("update src set import_ref = 'archive:review:' || gen_random_uuid() where id = $1")
                .bind(&source)
                .execute(&a.rt.pool)
                .await?;
        }
        let mut expected = if archive { vec![] } else { vec![second] };
        if another {
            let third = report(&a, "LN-632", vec![row("Glucosa", "92"), row("Creatinina", "0,95")]).await?;
            expected = vec![third; 2];
        }
        leave(&a, Leaves::Moved, first).await?;
        assert_eq!(owners(&a).await?, expected, "{case}");
        assert_eq!(cards(&a, second).await?, [], "{case}");
        if another {
            let new = only(&a, "Glucosa").await?;
            let (status, body) = a.get("alex", &format!("/sources/{source}")).await?;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            assert!(!body.to_string().contains(&new.to_string()), "{case}: {body}");
        }
    }
    Ok(())
}

/// A report that was retracted and uploaded again was read twice, and both readings cite the result. Its row waits
/// once. A row that only the first reading holds, at another place of the page, waits too.
#[tokio::test]
async fn i632_a_report_read_twice_waits_once() -> R {
    for another_row in [false, true] {
        let case = format!("another row: {another_row}");
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let rows = || vec![row("Glucosa", "92")];
        let first = report_as(&a, "LN-632", "Informe", "05/05/2026 09:00", rows()).await?;
        let second = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30", rows()).await?;
        let shared = only(&a, "Glucosa").await?;
        if another_row {
            let mut tx = a.rt.pool.begin().await?;
            let added: Uuid = sqlx::query_scalar(
                "insert into candidate_row (extraction_run_id, page_no, bbox, cells, row_conf, state, observation_id) \
                 select c.extraction_run_id, c.page_no, array[c.bbox[1], c.bbox[2] + 40, c.bbox[3], c.bbox[4] + 40], \
                   c.cells, c.row_conf, c.state, c.observation_id \
                 from candidate_row c join extraction_run r on r.id = c.extraction_run_id where r.document_id = $1 \
                 returning id",
            )
            .bind(second)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                "insert into src (id, profile_id, kind, document_id, page_no, bbox, extraction_run_id, \
                   candidate_row_id, actor_kind) \
                 select 'src_another_row', $2, 'document_region', r.document_id, c.page_no, c.bbox, r.id, c.id, 'system' \
                 from candidate_row c join extraction_run r on r.id = c.extraction_run_id where c.id = $1",
            )
            .bind(added)
            .bind(a.family.profile("carmen"))
            .execute(&mut *tx)
            .await?;
            ownhealth_core::dedup::link_observation(&mut tx, shared, "src_another_row", Some(second)).await?;
            tx.commit().await?;
        }
        leave(&a, Leaves::Retracted, second).await?;
        let force = json!({"force": true});
        let again = sent(&a, "LN-632", "Informe", "05/05/2026 10:30", rows(), force).await?;
        assert_eq!(again, second, "{case}: the same file");
        let cites: i64 = sqlx::query_scalar(
            "select count(*) from observation_link l join src s on s.id = l.src_id \
             join candidate_row c on c.id = s.candidate_row_id \
             where l.observation_id = $1 and l.document_id = $2 and c.state = 'confirmed'",
        )
        .bind(shared)
        .bind(second)
        .fetch_one(&a.rt.pool)
        .await?;
        assert_eq!(
            cites,
            2 + i64::from(another_row),
            "{case}: both readings cite the result"
        );
        leave(&a, Leaves::Moved, first).await?;
        assert_eq!(live(&a).await?, [], "{case}: another clock, so a person decides");
        let waiting = cards(&a, second).await?;
        assert_eq!(waiting.len(), 1 + usize::from(another_row), "{case}: {waiting:?}");
    }
    Ok(())
}

/// An import of an earlier version did not keep whether the printed clock counts. A person decides on such a row. The
/// control is the same report with what an import keeps now.
#[tokio::test]
async fn i632_a_clock_of_an_older_import_waits_for_a_person() -> R {
    for kept in [false, true] {
        let case = format!("the import kept the precision: {kept}");
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let rows = || vec![row("Glucosa", "92")];
        let first = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30", rows()).await?;
        let mut more = rows();
        more.push(row("Sodio", "141"));
        let second = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30", more).await?;
        let flag = "select flags->>'collected_precision' from document where id = $1";
        assert_eq!(told(&a, flag, second).await?.as_deref(), Some("exact"), "{case}");
        if !kept {
            sqlx::query("update document set flags = flags - 'collected_precision' where id = $1")
                .bind(second)
                .execute(&a.rt.pool)
                .await?;
        }
        leave(&a, Leaves::Moved, first).await?;
        let waiting = cards(&a, second).await?;
        assert_eq!(waiting.len(), usize::from(!kept), "{case}: {waiting:?}");
        if let Some((item, _)) = waiting.first() {
            let (_, card) = a.get("alex", &format!("/review/{item}")).await?;
            assert_eq!(
                card["payload"]["effective_precision"],
                Value::Null,
                "{case}: the card does not call the time exact: {card}"
            );
            let (status, body) = decide(&a, *item, "accept").await?;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
        }
        assert_eq!(owners(&a).await?, [second; 2], "{case}");
    }
    Ok(())
}

/// A day that a person chose for the report counts as a date without a clock, although the report keeps the clock of the
/// row that took the day. The row stays when the result has that date alone, and waits when a clock was printed with it.
#[tokio::test]
async fn i632_a_day_that_a_person_chose_has_no_clock() -> R {
    for (one, waits) in [("05/05/2026", false), ("05/05/2026 10:30 +02:00", true)] {
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let first = report_as(&a, "LN-632", "Informe", one, vec![row("Glucosa", "92")]).await?;
        let rows = vec![row("Glucosa", "92"), row("Sodio", "8600")];
        let second = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30", rows).await?;
        assert_eq!(waiting(&a, second).await?, ["Sodio"], "{one}");
        // as a row that waits only because it was hard to read: the accept of a whole report takes no other one
        sqlx::query("update review_item set reasons = '{}' where document_id = $1 and status = 'open'")
            .bind(second)
            .execute(&a.rt.pool)
            .await?;
        let chosen = json!({"document_id": second, "collected_on": "2026-05-05"});
        let (status, body) = a.post("alex", "/review/bulk-accept", Some(chosen)).await?;
        assert_eq!(status, StatusCode::OK, "{one}: {body}");
        let kept = "select concat_ws(' ', collected_at at time zone 'UTC', flags->'dates'->>'chosen') \
                    from document where id = $1";
        let kept = told(&a, kept, second).await?;
        assert_eq!(kept.as_deref(), Some("2026-05-05 10:30:00 2026-05-05"), "{one}");

        leave(&a, Leaves::Moved, first).await?;
        let expected: &[&str] = if waits { &["Glucosa"] } else { &[] };
        assert_eq!(waiting(&a, second).await?, expected, "{one}: what waits");
        assert_every_row_is_there(&a, second, &[("Glucosa", "92"), ("Sodio", "8600")], one).await?;
        let time = "select concat_ws(' ', effective_at at time zone 'UTC', effective_precision, effective_date) \
                    from observation where id = $1";
        let stored = told(&a, time, only(&a, "Glucosa").await?).await?;
        assert_eq!(stored.as_deref(), Some("2026-05-05 00:00:00 date 2026-05-05"), "{one}");
    }
    Ok(())
}

/// What the database answered to a step that must not wait: none when it went through.
async fn at_once<T>(
    step: impl Future<Output = ownhealth_core::Result<T>>,
    case: &str,
) -> anyhow::Result<Option<String>> {
    let limit = std::time::Duration::from_secs(20);
    match tokio::time::timeout(limit, step).await {
        Err(_) => anyhow::bail!("{case}: it waits for a report that another change holds"),
        Ok(Ok(_)) => Ok(None),
        Ok(Err(
            ownhealth_core::Error::Db(sqlx::Error::Database(e))
            | ownhealth_core::Error::DocumentBusy(sqlx::Error::Database(e)),
        )) => Ok(e.code().map(|code| code.to_string())),
        Ok(Err(e)) => Err(e.into()),
    }
}

/// An import holds its own report when it finds the earlier one that it names. The change of that one can wait for the
/// import's report, so the import does not wait for it: it stops, and runs again. That also holds for a report that is
/// named already. The control holds an unrelated report.
#[tokio::test]
async fn i632_an_import_does_not_wait_for_a_report_that_leaves() -> R {
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    let unrelated = leaving(&a, Report::Unrelated, first).await?;
    let names = "select supersedes_document::text from document where id = $1";
    assert_eq!(
        told(&a, names, second).await?,
        Some(first.to_string()),
        "an edition of the first"
    );
    let near = ownhealth_core::dedup::NearDuplicate {
        document_id: first,
        pages: 1,
        max_phash_distance: Some(0),
        max_simhash_distance: None,
    };
    for (case, held, named, expected) in [
        ("named already", first, true, Some("55P03")),
        ("an unrelated report leaves", unrelated, false, None),
        ("the first report leaves", first, false, Some("55P03")),
    ] {
        sqlx::query("update document set near_duplicate_of = $2, supersedes_document = $2 where id = $1")
            .bind(second)
            .bind(named.then_some(first))
            .execute(&a.rt.pool)
            .await?;
        let mut change = a.rt.pool.begin().await?;
        sqlx::query("select 1 from document where id = $1 for update")
            .bind(held)
            .execute(&mut *change)
            .await?;
        let mut import = a.rt.pool.begin().await?;
        let read = ownhealth_ingest_pdf::import_pdf(&mut import, &a.rt.blobs, second, true);
        let answer = at_once(read, &format!("{case}, an edition")).await?;
        assert_eq!(answer.as_deref(), expected, "{case}, an edition");
        import.rollback().await?;
        let mut import = a.rt.pool.begin().await?;
        let flagged = ownhealth_core::dedup::flag_near_duplicate(&mut import, second, &near);
        let answer = at_once(flagged, &format!("{case}, a near copy")).await?;
        assert_eq!(answer.as_deref(), expected, "{case}, a near copy");
        import.rollback().await?;
        change.rollback().await?;
    }
    let mut import = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::import_pdf(&mut import, &a.rt.blobs, second, true).await?;
    import.commit().await?;
    assert_eq!(
        told(&a, names, second).await?,
        Some(first.to_string()),
        "the next run names it"
    );
    Ok(())
}

/// The OCR job holds its report before the import's plan. A report that repeats one of its results can leave then, and wait
/// for it. So a new reading does not ask for that report. The control is a retraction, which does.
#[tokio::test]
async fn i632_a_new_reading_does_not_wait_for_a_report_that_cites_it() -> R {
    use ownhealth_core::review_locks::{lock_document_for_retraction, lock_document_writing};
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    let mut leaves = a.rt.pool.begin().await?;
    sqlx::query("select 1 from document where id = $1 for update")
        .bind(second)
        .execute(&mut *leaves)
        .await?;
    for (case, expected) in [("a new reading", None), ("a retraction", Some("55P03"))] {
        let mut tx = a.rt.pool.begin().await?;
        // a step that waits for the second report ends with the code of a busy row
        sqlx::query("set local lock_timeout = '2s'").execute(&mut *tx).await?;
        let answer = if expected.is_none() {
            let held = lock_document_writing(&mut tx, first, &[]).await?;
            assert!(held.is_some(), "the report is there");
            at_once(
                ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, first, true),
                case,
            )
            .await?
        } else {
            at_once(lock_document_for_retraction(&mut tx, first), case).await?
        };
        assert_eq!(answer.as_deref(), expected, "{case}");
        tx.rollback().await?;
    }
    Ok(())
}

/// A person rejected the row of the newest reading. The earlier reading still cites the result, so its row waits. In the
/// control the newest row counts, and the result stays.
#[tokio::test]
async fn i632_a_rejected_second_reading_does_not_lose_the_row() -> R {
    for rejected in [false, true] {
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let glucose = || row("Glucosa", "92");
        let first = report_as(&a, "LN-632", "Informe", "05/05/2026 09:00", vec![glucose()]).await?;
        let rows = || vec![glucose(), row("Sodio", "141")];
        let second = report_as(&a, "LN-632", "Informe", "05/05/2026 09:00", rows()).await?;
        leave(&a, Leaves::Retracted, second).await?;
        let force = json!({"force": true});
        let again = sent(&a, "LN-632", "Informe", "05/05/2026 09:00", rows(), force).await?;
        assert_eq!(again, second, "rejected: {rejected}: the same file");
        if rejected {
            let n = sqlx::query(
                "update candidate_row set state = 'rejected' where cells->'name'->>'text' = 'Glucosa' \
                 and extraction_run_id = (select id from extraction_run where document_id = $1 \
                   and status = 'done' and extractor <> 'agent' order by started_at desc limit 1)",
            )
            .bind(second)
            .execute(&a.rt.pool)
            .await?
            .rows_affected();
            assert_eq!(n, 1, "the newest row");
        }
        leave(&a, Leaves::Moved, first).await?;
        let (stay, wait) = if rejected { (1, vec!["Glucosa"]) } else { (2, vec![]) };
        assert_eq!(owners(&a).await?, vec![second; stay], "rejected: {rejected}");
        assert_eq!(waiting(&a, second).await?, wait, "rejected: {rejected}");
    }
    Ok(())
}

/// The last attempt of an import meets a change of the report that it names: a move, or a new reading of that report,
/// which withdraws nothing. The import waits a minute each time and keeps its attempt, so nobody has to start it again.
/// It counts as waiting, not as failed or retrying.
#[tokio::test]
async fn i632_a_busy_report_costs_an_import_no_attempt() -> R {
    let limit = std::time::Duration::from_secs(20);
    for moved in [true, false] {
        let case = format!("moved: {moved}");
        let a = app().await?;
        let first = report(&a, "LN-632", vec![row("Glucosa", "92")]).await?;
        // the next job is 15014: of the 15 waits that a busy import can have, it has the longest, 60 s and 14 s
        sqlx::query("select setval(pg_get_serial_sequence('job', 'id'), 15013)")
            .execute(&a.rt.pool)
            .await?;
        let rows = vec![row("Glucosa", "92"), row("Sodio", "141")];
        let second = queued(
            &a,
            "LN-632",
            "Informe",
            "05/05/2026",
            rows,
            json!({"filename": "report"}),
        )
        .await?;
        let of_second = "kind = 'import.pdf' and payload->>'document_id' = $1::text";
        let set = format!("update job set max_attempts = 2, attempts = 1 where {of_second}");
        sqlx::query(sqlx::AssertSqlSafe(set))
            .bind(second)
            .execute(&a.rt.pool)
            .await?;
        let mut change = a.rt.pool.begin().await?;
        if moved {
            let (to, by) = (a.family.profile("lucia"), a.family.user("alex"));
            ownhealth_ingest_pdf::assign_document_as_system(&mut change, &a.rt.blobs, first, to, by, None).await?;
        } else {
            ownhealth_ingest_pdf::import_pdf(&mut change, &a.rt.blobs, first, true).await?;
        }
        let kinds = ["import.pdf".to_string()];
        for run in 1..=3 {
            let now = format!("update job set run_after = now() where {of_second}");
            sqlx::query(sqlx::AssertSqlSafe(now))
                .bind(second)
                .execute(&a.rt.pool)
                .await?;
            let began: String = sqlx::query_scalar("select clock_timestamp()::text")
                .fetch_one(&a.rt.pool)
                .await?;
            let ctx = a.rt.job_context();
            let ran = tokio::time::timeout(limit, drain(&ctx, "core", 1, Some(&kinds))).await;
            assert_eq!(
                ran.map_err(|_| anyhow::anyhow!("{case}: it waits for the first report"))??,
                1
            );
            let read = format!(
                "select state, attempts, coalesce(last_error, ''), \
                   id = 15014 and run_after - interval '74 seconds' between $2::timestamptz and clock_timestamp() \
                 from job where {of_second}"
            );
            let (state, attempts, error, soon): (String, i32, String, bool) = sqlx::query_as(sqlx::AssertSqlSafe(read))
                .bind(second)
                .bind(&began)
                .fetch_one(&a.rt.pool)
                .await?;
            assert_eq!((state.as_str(), attempts), ("queued", 1), "{case}, run {run}: {error}");
            assert!(error.starts_with("BusyError: "), "{case}, run {run}: {error}");
            assert!(soon, "{case}, run {run}: it waits 74 seconds");
            let mut conn = a.rt.pool.acquire().await?;
            let health = ownhealth_core::queue_health::check(&mut conn).await?;
            let imports: Vec<(i64, i64, i64)> = health
                .kinds
                .iter()
                .filter(|k| k.kind == "import.pdf")
                .map(|k| (k.waiting, k.retrying, k.dead))
                .collect();
            assert_eq!(imports, [(1, 0, 0)], "{case}, run {run}");
        }
        change.rollback().await?;
        let now = format!("update job set run_after = now() where {of_second}");
        sqlx::query(sqlx::AssertSqlSafe(now))
            .bind(second)
            .execute(&a.rt.pool)
            .await?;
        run_imports(&a).await?;
        let names = "select supersedes_document::text from document where id = $1";
        assert_eq!(told(&a, names, second).await?, Some(first.to_string()), "{case}");
    }
    Ok(())
}

/// The state, the attempts and the error of the import of `document` after its next run.
async fn next_run(a: &App, document: Uuid) -> anyhow::Result<(String, i32, String)> {
    let import = "kind = 'import.pdf' and payload->>'document_id' = $1::text";
    let now = format!("update job set run_after = now() where {import}");
    sqlx::query(sqlx::AssertSqlSafe(now))
        .bind(document)
        .execute(&a.rt.pool)
        .await?;
    let limit = std::time::Duration::from_secs(20);
    let (ctx, kinds) = (a.rt.job_context(), ["import.pdf".to_string()]);
    let ran = tokio::time::timeout(limit, drain(&ctx, "core", 1, Some(&kinds))).await;
    assert_eq!(ran.map_err(|_| anyhow::anyhow!("the import waits for a lock"))??, 1);
    let read = format!("select state, attempts, coalesce(last_error, '') from job where {import}");
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(read))
        .bind(document)
        .fetch_one(&a.rt.pool)
        .await?)
}

/// An import that did not get another lock than that of a document it names fails as it always did: the run is a failed
/// attempt, and its error does not speak of a report.
#[tokio::test]
async fn i632_another_busy_lock_costs_an_import_an_attempt() -> R {
    let a = app().await?;
    for sql in [
        "create function not_this_lock() returns trigger language plpgsql as $$ begin \
           raise exception 'canceling statement due to lock timeout' using errcode = '55P03'; end $$",
        "create trigger not_this_lock before insert on extraction_run for each row execute function not_this_lock()",
    ] {
        sqlx::raw_sql(sql).execute(&a.rt.pool).await?;
    }
    let rows = vec![row("Glucosa", "92")];
    let file = json!({"filename": "report"});
    let document = queued(&a, "LN-632", "Informe", "05/05/2026", rows, file).await?;
    let (state, attempts, error) = next_run(&a, document).await?;
    assert_eq!((state.as_str(), attempts), ("queued", 1), "{error}");
    assert!(error.starts_with("DBAPIError: "), "{error}");
    Ok(())
}

/// A report stays held for more than a day after the import was added. From then on each run is a failed attempt, and the
/// last one files the card of a failed import. The control is the run before the day is over.
#[tokio::test]
async fn i632_an_import_does_not_wait_for_a_busy_report_for_ever() -> R {
    let a = app().await?;
    let first = report(&a, "LN-632", vec![row("Glucosa", "92")]).await?;
    let rows = vec![row("Glucosa", "92"), row("Sodio", "141")];
    let file = json!({"filename": "report"});
    let second = queued(&a, "LN-632", "Informe", "05/05/2026", rows, file).await?;
    let mut change = a.rt.pool.begin().await?;
    sqlx::query("select 1 from document where id = $1 for update")
        .bind(first)
        .execute(&mut *change)
        .await?;
    for (hours, expected, name, cards) in [
        (23, ("queued", 0), "BusyError: ", 0),
        (25, ("queued", 1), "BusyWaitError: ", 0),
        (25, ("dead", 2), "BusyWaitError: ", 1),
    ] {
        sqlx::query(
            "update job set max_attempts = 2, created_at = now() - make_interval(hours => $2) \
             where kind = 'import.pdf' and payload->>'document_id' = $1::text",
        )
        .bind(second)
        .bind(hours)
        .execute(&a.rt.pool)
        .await?;
        let (state, attempts, error) = next_run(&a, second).await?;
        assert_eq!((state.as_str(), attempts), expected, "after {hours} hours: {error}");
        assert!(error.starts_with(name), "after {hours} hours: {error}");
        let filed: i64 =
            sqlx::query_scalar("select count(*) from review_item where kind = 'job_failed' and document_id = $1")
                .bind(second)
                .fetch_one(&a.rt.pool)
                .await?;
        assert_eq!(filed, cards, "after {hours} hours: {error}");
    }
    change.rollback().await?;
    Ok(())
}

/// Waits until `imports` of them hold their report and ask to store their reading, which `gate` stops.
async fn all_hold_their_report(a: &App, gate: sqlx::Transaction<'static, sqlx::Postgres>, imports: i64) -> R {
    let limit = std::time::Duration::from_secs(20);
    let waiting = async {
        loop {
            let n: i64 = sqlx::query_scalar(
                "select count(*) from pg_locks where relation = 'extraction_run'::regclass \
                 and mode = 'RowExclusiveLock' and not granted \
                 and database = (select oid from pg_database where datname = current_database())",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            if n == imports {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    match tokio::time::timeout(limit, waiting).await {
        Ok(done) => done?,
        Err(_) => anyhow::bail!("{imports} imports never held their reports at the same time"),
    }
    gate.commit().await?;
    Ok(())
}

/// Two new reports of one sample are imported at the same time, and nothing leaves. Neither one stops for the other, and
/// each one has its rows. They share no test, so it does not matter which one is stored first.
#[tokio::test]
async fn i632_two_new_reports_are_imported_side_by_side() -> R {
    let a = app().await?;
    let file = || json!({"filename": "report"});
    let one = vec![row("Glucosa", "92")];
    let one = queued(&a, "LN-632", "Informe", "05/05/2026", one, file()).await?;
    let two = vec![row("Creatinina", "0,95"), row("Sodio", "141")];
    let two = queued(&a, "LN-632", "Informe", "05/05/2026", two, file()).await?;
    // an import stores its reading after it has locked its report: the gate stops both there
    let mut gate = a.rt.pool.begin().await?;
    sqlx::query("lock table extraction_run in share mode")
        .execute(&mut *gate)
        .await?;
    let ctx = a.rt.job_context();
    let kinds = ["import.pdf".to_string()];
    let imports = async {
        anyhow::Ok(tokio::try_join!(
            drain(&ctx, "core", 1, Some(&kinds)),
            drain(&ctx, "core", 1, Some(&kinds))
        )?)
    };
    let both = async { tokio::try_join!(imports, all_hold_their_report(&a, gate, 2)) };
    let limit = std::time::Duration::from_secs(60);
    let Ok(done) = tokio::time::timeout(limit, both).await else {
        anyhow::bail!("the imports did not end after they held their reports");
    };
    let (ran, ()) = done?;
    assert_eq!(ran, (1, 1));
    let jobs: Vec<(String, i32, Option<String>)> =
        sqlx::query_as("select state, attempts, last_error from job where kind = 'import.pdf' order by id")
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(jobs, vec![("done".to_string(), 1, None); 2]);
    for (document, expected) in [(one, vec!["Glucosa"]), (two, vec!["Creatinina", "Sodio"])] {
        let rows: Vec<String> = sqlx::query_scalar(
            "select distinct o.printed_name from observation o left join observation_link l on l.observation_id = o.id \
             where o.status in ('current', 'provisional') and (o.document_id = $1 or l.document_id = $1) order by 1",
        )
        .bind(document)
        .fetch_all(&a.rt.pool)
        .await?;
        assert_eq!(rows, expected, "its own results or the ones it cites");
        assert_eq!(cards(&a, document).await?, []);
    }
    Ok(())
}

/// A person approves the upload of a report that was retracted. The approval holds the earlier report that this one names
/// from the start, so that one can leave at the same time, one after the other. The control names none.
#[tokio::test]
async fn i632_an_approved_upload_holds_the_report_that_its_file_names() -> R {
    use ownhealth_core::lock_set::{RowMode, lock_profile};
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    leave(&a, Leaves::Retracted, second).await?;
    let carmen = a.family.profile("carmen");
    let (digest, sha): (Vec<u8>, String) =
        sqlx::query_as("select blob_sha256, encode(blob_sha256, 'hex') from document where id = $1")
            .bind(second)
            .fetch_one(&a.rt.pool)
            .await?;
    for (edition, copy) in [(Some(first), None), (None, Some(first)), (None, None)] {
        sqlx::query("update document set supersedes_document = $2, near_duplicate_of = $3 where id = $1")
            .bind(second)
            .bind(edition)
            .bind(copy)
            .execute(&a.rt.pool)
            .await?;
        let mut tx = a.rt.pool.begin().await?;
        lock_profile(&mut tx, carmen, RowMode::Share).await?;
        let (existing, _claim) =
            ownhealth_core::review_locks::lock_upload_duplicate(&mut tx, carmen, &digest, &sha).await?;
        assert_eq!(existing, Some(second), "the file comes back");
        let taken = sqlx::query("select 1 from document where id = $1 for update nowait")
            .bind(first)
            .execute(&a.rt.pool)
            .await;
        let code = taken
            .err()
            .and_then(|e| e.as_database_error().and_then(|e| e.code().map(|c| c.to_string())));
        let expected = edition.or(copy).map(|_| "55P03");
        assert_eq!(code.as_deref(), expected, "{edition:?}, {copy:?}");
        tx.rollback().await?;
    }
    Ok(())
}

/// A result of a very old version and the clock of an older import: of neither one is it known how much of the time was
/// printed. That does not make the two times equal, so a person decides.
#[tokio::test]
async fn i632_two_times_of_unknown_precision_do_not_match() -> R {
    let a = app().await?;
    alex_on_carmen(&a).await?;
    let rows = || vec![row("Glucosa", "92")];
    let first = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30", rows()).await?;
    let mut more = rows();
    more.push(row("Sodio", "141"));
    let second = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30", more).await?;
    let old = "update observation set effective_precision = 'unspecified', effective_date = null, \
               effective_offset_minutes = null where id = $1";
    in_place(&a, old, only(&a, "Glucosa").await?).await?;
    sqlx::query("update document set flags = flags - 'collected_precision' where id = $1")
        .bind(second)
        .execute(&a.rt.pool)
        .await?;
    leave(&a, Leaves::Moved, first).await?;
    assert_eq!(live(&a).await?, [("Sodio".to_string(), "141".to_string(), vec![])]);
    let waiting = cards(&a, second).await?;
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    Ok(())
}

/// The newest reading of a report is the one that held the report last, also when two readings share a transaction, and
/// when the last one is of a transaction that began first. Readings of one moment have an order too.
#[tokio::test]
async fn i632_the_newest_reading_is_the_one_that_held_the_report_last() -> R {
    for case in ["the last one began first", "one transaction", "one moment"] {
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let rows = || vec![row("Glucosa", "92")];
        let first = report_as(&a, "LN-632", "Informe", "05/05/2026 09:00", rows()).await?;
        let second = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30", rows()).await?;
        let mut tx = a.rt.pool.begin().await?;
        // the time of the transaction is set here
        sqlx::query("select now()").execute(&mut *tx).await?;
        if case == "the last one began first" {
            let mut other = a.rt.pool.begin().await?;
            ownhealth_ingest_pdf::import_pdf(&mut other, &a.rt.blobs, second, true).await?;
            other.commit().await?;
        } else if case == "one transaction" {
            ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, second, true).await?;
        }
        let last = ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, second, true)
            .await?
            .run;
        tx.commit().await?;
        if case == "one moment" {
            sqlx::query("update extraction_run set started_at = '2026-05-06' where document_id = $1")
                .bind(second)
                .execute(&a.rt.pool)
                .await?;
        }
        leave(&a, Leaves::Moved, first).await?;
        let waiting = cards(&a, second).await?;
        assert_eq!(waiting.len(), 1, "{case}: {waiting:?}");
        if case != "one moment" {
            let of: Option<Uuid> = sqlx::query_scalar(
                "select c.extraction_run_id from review_item i join candidate_row c on c.id = i.candidate_row_id \
                 where i.id = $1",
            )
            .bind(waiting[0].0)
            .fetch_one(&a.rt.pool)
            .await?;
            assert_eq!(of, last, "{case}: the card is of the last reading");
        }
    }
    Ok(())
}

/// Two reports print one clock for two zones. Only the date of such a clock counts, so they are alike. The result that
/// stays has the time that the second report's own import stores when it is alone.
#[tokio::test]
async fn i632_the_time_that_stays_is_the_one_its_own_import_stores() -> R {
    let time = "select concat_ws(' ', effective_at at time zone 'UTC', effective_precision, effective_date, \
                  effective_offset_minutes, printed_value) from observation where id = $1";
    let rows = || vec![row("Glucosa", "92")];
    let mut stored = Vec::new();
    for alone in [true, false] {
        let a = app().await?;
        alex_on_carmen(&a).await?;
        let first = if alone {
            None
        } else {
            Some(report_as(&a, "LN-632", "Informe", "05/05/2026 10:30 +02:00", rows()).await?)
        };
        let second = report_as(&a, "LN-632", "Informe", "05/05/2026 10:30 +03:00", rows()).await?;
        if let Some(first) = first {
            assert_eq!(owners(&a).await?, [first], "the second report cites the result");
            leave(&a, Leaves::Moved, first).await?;
        }
        assert_eq!(owners(&a).await?, [second], "alone: {alone}");
        assert_eq!(cards(&a, second).await?, [], "alone: {alone}");
        stored.push(told(&a, time, only(&a, "Glucosa").await?).await?);
    }
    assert_eq!(stored[0], stored[1]);
    Ok(())
}

/// The report that stays cited the result since its import. It cites the new one since that day too.
#[tokio::test]
async fn i632_the_report_cites_the_result_since_the_same_day() -> R {
    let a = app().await?;
    let (first, second, shared) = shared(&a).await?;
    sqlx::query("update observation_link set linked_at = '2026-06-01T08:00:00Z' where observation_id = $1")
        .bind(shared)
        .execute(&a.rt.pool)
        .await?;
    leave(&a, Leaves::Moved, first).await?;
    let new = only(&a, "Glucosa").await?;
    let links: Vec<(Uuid, String)> = sqlx::query_as(
        "select document_id, (linked_at at time zone 'UTC')::text from observation_link where observation_id = $1",
    )
    .bind(new)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(links, [(second, "2026-06-01 08:00:00".to_string())]);
    Ok(())
}

/// When one of the other reports prints the result alike, it gets the result. A report that prints it otherwise is not
/// asked about then.
#[tokio::test]
async fn i632_a_row_that_differs_is_not_asked_about_when_another_fits() -> R {
    let a = app().await?;
    let (first, second, _) = shared(&a).await?;
    let third = report(&a, "LN-632", vec![row("Glucosa", "92"), row("Creatinina", "0,95")]).await?;
    let changed = sqlx::query(
        "update candidate_row c set cells = c.cells || $1::jsonb from extraction_run r \
         where r.id = c.extraction_run_id and r.document_id = $2",
    )
    .bind(r#"{"ref_range": {"text": "60 - 100"}}"#)
    .bind(second)
    .execute(&a.rt.pool)
    .await?;
    assert_eq!(changed.rows_affected(), 1);
    leave(&a, Leaves::Moved, first).await?;
    assert_eq!(owners(&a).await?, [third; 2], "creatinine, then glucose");
    assert_eq!(cards(&a, second).await?, []);
    Ok(())
}
