//! A file that moves to another profile while a reading that an agent proposed, and a person accepted, is saved
//! from it. The import on the new profile reads the page again and does not bring that reading back, so the file
//! stays until the reading is removed. What the import reads itself does not hold a file, also when a person or an
//! agent corrected it.
//!
//! Lucía's report is on Alex's profile by mistake, with its two printed rows accepted there. Synthetic values only.

mod lane_i;

use axum::body::Body;
use http::{Request, StatusCode, header};
use lane_i::{App, R, app, obs};
use ownhealth_core::access::{Principal, lock_own_permission};
use ownhealth_core::cycle_history::{CycleIntervalIn, add_interval};
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::jobs::drain;
use ownhealth_core::observations::{CommitOptions, commit_observation, supersede_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_core::review::{ReviewItemIn, create_item};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

/// The two rows that the page prints.
const PRINTED: [(&str, &str); 2] = [("Creatinina", "0,95"), ("Glucosa", "92")];

async fn posted(a: &App, uri: &str, body: Value) -> anyhow::Result<Value> {
    let (status, answer) = a.post("alex", uri, Some(body)).await?;
    anyhow::ensure!(status.is_success(), "{uri}: {status} {answer}");
    Ok(answer)
}

async fn import_queued(a: &App) -> anyhow::Result<usize> {
    Ok(drain(&a.rt.job_context(), "core", 5, Some(&["import.pdf".to_string()])).await?)
}

/// The report on Alex's profile, its rows accepted.
async fn filed() -> anyhow::Result<(App, Uuid)> {
    ownhealth_ingest_pdf::register();
    ownhealth_mcp::register();
    let a = app().await?;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, LUCIA",
        birth: "21/06/2017",
        collected: "14/09/2026",
        report_id: "LN-AGENT-1",
        pages: vec![vec![
            LabRow::new("Glucosa", "92", "mg/dL", "70 - 110"),
            LabRow::new("Creatinina", "0,95", "mg/dL", "0,70 - 1,30"),
        ]],
    });
    let (status, body) = a
        .upload("alex", &[("profile", "alex")], &[("report.pdf", &pdf)])
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let doc: Uuid = serde_json::from_value(body["items"][0]["document_id"].clone())?;
    assert_eq!(import_queued(&a).await?, 1);
    let rows: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'candidate_row' and status = 'open'",
    )
    .bind(doc)
    .fetch_all(&a.rt.pool)
    .await?;
    for row in rows {
        posted(&a, &format!("/review/{row}/accept"), json!({})).await?;
    }
    assert_eq!(live(&a, "alex", doc).await?, printed());
    Ok((a, doc))
}

fn printed() -> Vec<(String, String)> {
    PRINTED.map(|(name, value)| (name.into(), value.into())).to_vec()
}

/// The name and value of each live reading of `doc` on `slug`.
async fn live(a: &App, slug: &str, doc: Uuid) -> anyhow::Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "select printed_name, printed_value from observation where document_id = $1 and profile_id = $2 \
         and status in ('current', 'provisional') order by printed_name, printed_value",
    )
    .bind(doc)
    .bind(a.family.profile(slug))
    .fetch_all(&a.rt.pool)
    .await?)
}

/// An agent reads an LDL value in the file, and Alex accepts it: the saved reading. `grounded` says whether the value
/// was found on the page: it then has a place there, else its source is the proposal.
async fn agent_reading(a: &App, doc: Uuid, grounded: bool) -> anyhow::Result<Uuid> {
    let alex = a.family.profile("alex");
    let mut row = json!({"input": {"page": 1}, "observation": obs(alex, "97", json!({"document_id": doc}))});
    if grounded {
        row["bbox"] = json!([70.0, 120.0, 105.0, 134.0]);
    }
    Ok(accepted_proposal(a, doc, vec![row]).await?[0])
}

/// Alex accepts one proposal of the file with the readings `rows`: the saved ones, in that order.
async fn accepted_proposal(a: &App, doc: Uuid, rows: Vec<Value>) -> anyhow::Result<Vec<Uuid>> {
    let mut c = a.conn().await?;
    let proposal = create_item(
        &mut c,
        &ReviewItemIn {
            kind: "agent_proposal".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(a.family.profile("alex")),
            document_id: Some(doc),
            payload: json!({"kind": "observations", "rows": rows}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    drop(c);
    let accepted = posted(a, &format!("/review/{proposal}/accept"), json!({})).await?;
    Ok(serde_json::from_value(accepted["result_ids"].clone())?)
}

async fn assign(a: &App, doc: Uuid) -> anyhow::Result<(StatusCode, Value)> {
    let to = json!({"profile": "lucia"});
    a.post("alex", &format!("/documents/{doc}/assign"), Some(to)).await
}

/// Whose the file is, every version of its readings, its review items, and how many jobs there are.
async fn state(a: &App, doc: Uuid) -> anyhow::Result<Value> {
    Ok(sqlx::query_scalar(
        "select jsonb_build_object( \
           'owner', (select profile_id from document where id = $1), \
           'readings', (select jsonb_agg(jsonb_build_array(id, status) order by id) \
                        from observation where document_id = $1), \
           'items', (select jsonb_agg(jsonb_build_array(id, status) order by id) \
                     from review_item where document_id = $1), \
           'jobs', (select count(*) from job))",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// The move is refused and changes nothing. Once `reading` is removed, the file moves and is read again for Lucía.
async fn assert_held_by(a: &App, doc: Uuid, reading: Uuid, case: &str) -> R {
    let before = state(a, doc).await?;
    let (status, body) = assign(a, doc).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
    assert!(body.to_string().contains("saved from this file"), "{case}: {body}");
    assert_eq!(state(a, doc).await?, before, "{case}");

    let uri = format!("/profiles/alex/observations/{reading}/retract");
    posted(a, &uri, json!({"reason": "read for another person"})).await?;
    assert_moves(a, doc, case).await
}

/// The file moves, Lucía gets what the page prints and nothing else, and Alex keeps no live reading of it.
async fn assert_moves(a: &App, doc: Uuid, case: &str) -> R {
    let (status, body) = assign(a, doc).await?;
    assert_eq!(status, StatusCode::OK, "{case}: {body}");
    assert_eq!(import_queued(a).await?, 1, "{case}");
    assert_eq!(live(a, "lucia", doc).await?, printed(), "{case}");
    assert!(live(a, "alex", doc).await?.is_empty(), "{case}");
    Ok(())
}

#[tokio::test]
async fn a_file_stays_while_a_reading_an_agent_proposed_is_saved_from_it() -> R {
    for grounded in [true, false] {
        let (a, doc) = filed().await?;
        let reading = agent_reading(&a, doc, grounded).await?;
        assert_held_by(&a, doc, reading, &format!("grounded: {grounded}")).await?;
    }
    Ok(())
}

/// A period was saved from the file too. Sam may move the file and has no Cycle access: the answer is the one about
/// access, and nothing says that something was saved from the file. Alex, who sees the period, is told so.
#[tokio::test]
async fn a_person_without_cycle_access_is_told_only_that_the_file_cannot_move() -> R {
    let (a, doc) = filed().await?;
    agent_reading(&a, doc, true).await?;
    let (alex, user) = (a.family.profile("alex"), a.family.user("alex"));
    let mut tx = a.rt.pool.begin().await?;
    let perm = lock_own_permission(&mut tx, &Principal::session(user, a.family.household_id), alex).await?;
    let source = SrcIn {
        profile_id: Some(alex),
        document_id: Some(doc),
        ..SrcIn::manual(Some(user))
    };
    let period = CycleIntervalIn {
        profile_id: alex,
        start_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 19).expect("start"),
        end_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 22),
        start_precision: Some("day".into()),
        end_precision: Some("day".into()),
        classification: Some("recorded".into()),
        sensitivity: vec![],
    };
    add_interval(&mut tx, &perm, &period, &SrcRef::New(source), "person").await?;
    for slug in ["alex", "lucia"] {
        sqlx::query(
            "insert into profile_grant (profile_id, user_id, role, categories) values ($1, $2, 'caregiver', $3) \
             on conflict (user_id, profile_id) do update set role = excluded.role, categories = excluded.categories",
        )
        .bind(a.family.profile(slug))
        .bind(a.family.user("sam"))
        .bind(["read:labs", "read:records"].as_slice())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let before = state(&a, doc).await?;
    let uri = format!("/documents/{doc}/assign");
    let (status, body) = a.post("sam", &uri, Some(json!({"profile": "lucia"}))).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["detail"]["code"], "insufficient_scope", "{body}");
    assert_eq!(
        body["detail"]["message"], "This document cannot be moved with your current access.",
        "{body}"
    );
    let (status, body) = assign(&a, doc).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("saved from this file"), "{body}");
    assert_eq!(state(&a, doc).await?, before);
    Ok(())
}

/// The corrected reading has a source of its own, typed by Alex, which names no file.
#[tokio::test]
async fn a_corrected_agent_reading_still_holds_its_file() -> R {
    let (a, doc) = filed().await?;
    let reading = agent_reading(&a, doc, false).await?;
    let typed = json!({"name": "Colesterol LDL", "value": "79", "unit": "mg/dL", "date": "2026-09-14",
                       "corrects": reading, "reason": "typo"});
    let saved = posted(&a, "/profiles/alex/manual-observations", typed).await?;
    let corrected: Uuid = serde_json::from_value(saved["id"].clone())?;
    assert_held_by(&a, doc, corrected, "corrected").await
}

/// What a tool answers to the agent of Alex's that holds `token`, over the MCP endpoint.
async fn agent_call(a: &App, token: &str, tool: &str, arguments: Value) -> anyhow::Result<Value> {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments,
                   "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                             "io.modelcontextprotocol/clientCapabilities": {}}}});
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", tool)
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let answer: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 24).await?)?;
    anyhow::ensure!(answer["result"]["isError"] == json!(false), "{tool}: {answer}");
    Ok(answer["result"]["structuredContent"].clone())
}

/// An agent corrects a value that the import read, and Alex accepts it. As with a correction that Alex types, the file
/// moves, and Lucía gets the value that the page prints.
#[tokio::test]
async fn an_imported_reading_that_an_agent_corrected_does_not_hold_its_file() -> R {
    let (a, doc) = filed().await?;
    let glucose: Uuid =
        sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Glucosa'")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    let token = a.pat().await?;
    let wanted = json!({"profile": "alex", "kind": "observation", "id": glucose});
    let listed = agent_call(&a, &token, "list_records", wanted).await?;
    let correction = json!({
        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
        "target": {"id": glucose, "version": listed["data"]["records"][0]["version"]},
        "reason": "Synthetic correction", "fields": {"value": "95"},
    });
    let queued = agent_call(&a, &token, "propose_change", correction).await?;
    let proposal: Uuid = serde_json::from_value(queued["data"]["proposal_id"].clone())?;
    let accepted = posted(&a, &format!("/review/{proposal}/accept"), json!({})).await?;

    // the accepted correction is a live reading of the file; its item saved it and names no file
    let corrected: Uuid = serde_json::from_value(accepted["result_ids"][0].clone())?;
    let saved: (Option<Uuid>, String, String) =
        sqlx::query_as("select document_id, printed_value, status from observation where id = $1")
            .bind(corrected)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(saved, (Some(doc), "95".into(), "current".into()));
    assert_moves(&a, doc, "corrected by an agent").await
}

/// One proposal holds a reading of the file and one that cites no file. Once the first is removed, the file moves, and
/// the other stays saved for Alex.
#[tokio::test]
async fn an_agent_reading_that_cites_no_file_does_not_hold_the_file_of_its_proposal() -> R {
    let (a, doc) = filed().await?;
    let alex = a.family.profile("alex");
    let rows = vec![
        json!({"input": {"page": 1}, "observation": obs(alex, "97", json!({"document_id": doc}))}),
        json!({"input": {}, "observation": obs(alex, "88", json!({"day": "2026-09-20"}))}),
    ];
    let saved = accepted_proposal(&a, doc, rows).await?;
    assert_eq!(saved.len(), 2);
    assert_held_by(&a, doc, saved[0], "cites no file").await?;

    let other: (Uuid, Option<Uuid>, String) =
        sqlx::query_as("select profile_id, document_id, status from observation where id = $1")
            .bind(saved[1])
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(other, (alex, None, "current".into()));
    Ok(())
}

/// Readings of the file that no agent proposed: the rows its import read, one of them with a citation of an archive,
/// one saved with no row of an import, and one that an import put in the place of an agent's.
#[tokio::test]
async fn readings_that_no_agent_proposed_do_not_hold_a_file() -> R {
    for case in [
        "imported",
        "cited by an archive",
        "no import row",
        "imported over an agent's",
    ] {
        let (a, doc) = filed().await?;
        let alex = a.family.profile("alex");
        let (glucose, src, row): (Uuid, String, Uuid) = sqlx::query_as(
            "select id, src_id, candidate_row_id from observation where document_id = $1 and printed_name = 'Glucosa'",
        )
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
        let mut c = a.conn().await?;
        match case {
            "cited by an archive" => {
                let citation = SrcIn {
                    profile_id: Some(alex),
                    document_id: Some(doc),
                    page_no: Some(1),
                    import_ref: Some(format!("archive:{}#L1", "a1".repeat(32))),
                    ..SrcIn::new("document_region")
                };
                let citation = create_src(&mut c, &citation).await?;
                ownhealth_core::dedup::link_observation(&mut c, glucose, &citation, Some(doc)).await?;
            }
            "no import row" => {
                let source = SrcIn {
                    profile_id: Some(alex),
                    document_id: Some(doc),
                    ..SrcIn::manual(Some(a.family.user("alex")))
                };
                let reading = obs(alex, "97", json!({"document_id": doc}));
                commit_observation(&mut c, &reading, &SrcRef::New(source), CommitOptions::new("person")).await?;
            }
            "imported over an agent's" => {
                let old = agent_reading(&a, doc, true).await?;
                let new = obs(alex, "98", json!({"document_id": doc, "candidate_row_id": row}));
                supersede_observation(&mut c, old, &new, &SrcRef::Id(src), "import", "amended", None).await?;
            }
            _ => {}
        }
        drop(c);
        assert_moves(&a, doc, case).await?;
    }
    Ok(())
}

/// Alex's Apple Health export with one ECG, imported: the export, and the ECG file that it brought in.
async fn export_with_ecg() -> anyhow::Result<(App, Uuid, Uuid)> {
    use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
    ownhealth_ingest_structured::register();
    ownhealth_ingest_pdf::register();
    ownhealth_mcp::register();
    let a = app().await?;
    let spec = ExportSpec {
        days: 2,
        ecg_count: 1,
        ..ExportSpec::default()
    };
    let mut zip = std::io::Cursor::new(Vec::new());
    write_export_to(&mut zip, &spec)?;
    let (status, body) = a
        .upload("alex", &[("profile", "alex")], &[("export.zip", zip.get_ref())])
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    drain(
        &a.rt.job_context(),
        "core",
        5,
        Some(&["import.apple_health".to_string()]),
    )
    .await?;
    let (export, ecg): (Uuid, Uuid) = sqlx::query_as(
        "select d.id, e.id from document d join document e on e.flags->>'parent_document' = d.id::text \
         where d.status = 'active' and e.status = 'active'",
    )
    .fetch_one(&a.rt.pool)
    .await?;
    Ok((a, export, ecg))
}

/// Whose the export is, and the status of the ECG and of the period.
async fn export_ecg_period(a: &App, ids: [Uuid; 3]) -> anyhow::Result<(Option<Uuid>, String, String)> {
    Ok(sqlx::query_as(
        "select (select profile_id from document where id = $1), (select status from document where id = $2), \
         (select status from cycle_interval where id = $3)",
    )
    .bind(ids[0])
    .bind(ids[1])
    .bind(ids[2])
    .fetch_one(&a.rt.pool)
    .await?)
}

/// An export and the ECG that it brought in both support a period, and no other file does. They leave together, so the
/// move takes the period along, whichever of the two is its source and which one a link. The question before the move
/// says the same: Sam, who has no Cycle access, is refused for that, with and without an agent's reading of the export.
#[tokio::test]
async fn a_period_of_an_export_and_of_the_file_it_brought_in_leaves_with_both() -> R {
    for from_export in [true, false] {
        let case = format!("source is the export: {from_export}");
        let (a, export, ecg) = export_with_ecg().await?;
        let (alex, user) = (a.family.profile("alex"), a.family.user("alex"));
        let (source, link) = if from_export { (export, ecg) } else { (ecg, export) };
        let of = |doc: Uuid| SrcIn {
            profile_id: Some(alex),
            document_id: Some(doc),
            ..SrcIn::manual(Some(user))
        };
        let mut tx = a.rt.pool.begin().await?;
        let perm = lock_own_permission(&mut tx, &Principal::session(user, a.family.household_id), alex).await?;
        let period = CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 19).expect("start"),
            end_on: chrono::NaiveDate::from_ymd_opt(2026, 8, 22),
            start_precision: Some("day".into()),
            end_precision: Some("day".into()),
            classification: Some("recorded".into()),
            sensitivity: vec![],
        };
        let period = add_interval(&mut tx, &perm, &period, &SrcRef::New(of(source)), "person")
            .await?
            .id;
        let link = create_src(&mut tx, &of(link)).await?;
        sqlx::query("insert into cycle_source_link (profile_id, interval_id, src_id) values ($1, $2, $3)")
            .bind(alex)
            .bind(period)
            .bind(&link)
            .execute(&mut *tx)
            .await?;
        for slug in ["alex", "lucia"] {
            sqlx::query(
                "insert into profile_grant (profile_id, user_id, role, categories) values ($1, $2, 'caregiver', $3) \
                 on conflict (user_id, profile_id) do update set role = excluded.role, categories = excluded.categories",
            )
            .bind(a.family.profile(slug))
            .bind(a.family.user("sam"))
            .bind(["read:labs", "read:records", "read:wearables"].as_slice())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;

        let ids = [export, ecg, period];
        let kept = (Some(alex), "active".to_string(), "current".to_string());
        let uri = format!("/documents/{export}/assign");
        let mut reading = None;
        for read in [false, true] {
            if read {
                reading = Some(agent_reading(&a, export, false).await?);
            }
            let (status, body) = a.post("sam", &uri, Some(json!({"profile": "lucia"}))).await?;
            assert_eq!(status, StatusCode::FORBIDDEN, "{case}, read: {read}: {body}");
            assert_eq!(body["detail"]["code"], "insufficient_scope", "{case}: {body}");
            assert_eq!(
                body["detail"]["message"], "This document cannot be moved with your current access.",
                "{case}: {body}"
            );
            assert_eq!(export_ecg_period(&a, ids).await?, kept, "{case}, read: {read}");
        }
        let (status, body) = assign(&a, export).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
        assert!(body.to_string().contains("saved from this file"), "{case}: {body}");
        assert_eq!(export_ecg_period(&a, ids).await?, kept, "{case}");

        let reading = reading.expect("a saved reading");
        let retract = format!("/profiles/alex/observations/{reading}/retract");
        posted(&a, &retract, json!({"reason": "read for another person"})).await?;
        let (status, body) = assign(&a, export).await?;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let left = (
            Some(a.family.profile("lucia")),
            "retracted".to_string(),
            "retracted".to_string(),
        );
        assert_eq!(export_ecg_period(&a, ids).await?, left, "{case}");
    }
    Ok(())
}
