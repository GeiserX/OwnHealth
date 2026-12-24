//! Issue 617: a report prints a result that is on file with a sensitive label, but the import is not sure that
//! both are the same. The row waits for a person and the report gets no link, so nothing closed its file.

mod lane_i;

use http::{Request, StatusCode, header};
use lane_i::{App, R, app};
use ownhealth_core::access::{Principal, all_scopes, effective_permission};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document, document_is_sensitive};
use ownhealth_core::observations::{
    CommitOptions, EffectiveTiming, ObservationIn, commit_observation, supersede_observation,
};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::review::{ReviewItemIn, create_item, may_be_sensitive};
use ownhealth_ops::export::{ExportReach, export_profile_for};
use serde_json::{Value, json};
use std::io::{Cursor, Read};
use tower::ServiceExt as _;
use uuid::Uuid;

/// Everything about a report but its sensitive results. An agent proposes with `write:propose`.
const PLAIN: [&str; 5] = [
    "read:summary",
    "read:labs",
    "read:records",
    "read:documents_text",
    "write:propose",
];
const SENSITIVE: [&str; 6] = [
    "read:summary",
    "read:labs",
    "read:records",
    "read:documents_text",
    "write:propose",
    "read:sensitive",
];

/// Alex's categories on Carmen's profile, as her guardian (a review and an export need that).
async fn alex_on_carmen(a: &App, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// A ferritin of Carmen's of 5 May at 08:30, with its exact time.
async fn ferritin(a: &App, value: &str, labels: &[&str]) -> anyhow::Result<ObservationIn> {
    ferritin_on(a, "2026-05-05", value, labels).await
}

/// The same of another day.
async fn ferritin_on(a: &App, day: &str, value: &str, labels: &[&str]) -> anyhow::Result<ObservationIn> {
    let at = chrono::DateTime::parse_from_rfc3339(&format!("{day}T08:30:00Z"))?;
    let mut c = a.conn().await?;
    let row = ownhealth_normalize::RowIn {
        profile_id: a.family.profile("carmen"),
        printed_name: "Ferritina",
        printed_value: value,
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
    Ok(result)
}

async fn stored_ferritin(a: &App, labels: &[&str]) -> anyhow::Result<Uuid> {
    store(a, &ferritin(a, "150", labels).await?).await
}

async fn store(a: &App, result: &ObservationIn) -> anyhow::Result<Uuid> {
    let src = SrcRef::New(SrcIn::manual(None));
    Ok(
        commit_observation(&mut *a.conn().await?, result, &src, CommitOptions::new("person"))
            .await?
            .id,
    )
}

/// A stored ferritin and the correction of it, each with its labels.
async fn corrected_ferritin(a: &App, first: &[&str], second: &[&str]) -> anyhow::Result<[Uuid; 2]> {
    let old = stored_ferritin(a, first).await?;
    let next = ferritin(a, "151", second).await?;
    let src = SrcRef::New(SrcIn::manual(None));
    let mut c = a.conn().await?;
    let new = supersede_observation(&mut c, old, &next, &src, "person", "synthetic correction", None).await?;
    Ok([old, new.id])
}

/// The file names and the text of everything in the export Alex may make of Carmen's profile.
async fn export(a: &App) -> anyhow::Result<(String, String)> {
    let mut c = a.conn().await?;
    let alex = Principal::session(a.family.user("alex"), a.family.household_id);
    let reach = ExportReach::of(&effective_permission(&mut c, &alex, a.family.profile("carmen")).await?);
    let mut out = Cursor::new(Vec::new());
    export_profile_for(&mut c, &a.rt.blobs, a.family.profile("carmen"), &mut out, "zip", reach).await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let (mut names, mut text) = (String::new(), String::new());
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        names.push_str(file.name()?.as_ref());
        names.push('\n');
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        text.push_str(&String::from_utf8_lossy(&bytes));
    }
    Ok((names, text))
}

/// Which places give Alex the report or the card of its row: the file, a page, its words, the card, the review
/// list and its counts, the count on the document, and an export.
async fn open_places(a: &App, doc: Uuid, item: Uuid, waits: bool) -> anyhow::Result<Vec<(&'static str, bool)>> {
    let mut out = Vec::new();
    for (place, uri, closed) in [
        ("file", format!("/documents/{doc}/file"), StatusCode::FORBIDDEN),
        ("page", format!("/documents/{doc}/pages/1.png"), StatusCode::FORBIDDEN),
        (
            "words",
            format!("/documents/{doc}/pages/1/words"),
            StatusCode::FORBIDDEN,
        ),
        ("card", format!("/review/{item}"), StatusCode::NOT_FOUND),
    ] {
        let (status, body) = a.get("alex", &uri).await?;
        assert!([StatusCode::OK, closed].contains(&status), "{place}: {status} {body}");
        out.push((place, status == StatusCode::OK));
    }
    let of_status = if waits { "open" } else { "rejected" };
    let (status, list) = a
        .get("alex", &format!("/review?profile=carmen&status={of_status}"))
        .await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    out.push(("list", list.to_string().contains(&item.to_string())));
    if waits {
        out.push(("list count", list["open"] != json!(0)));
        let (status, shown) = a.get("alex", &format!("/documents/{doc}")).await?;
        assert_eq!(status, StatusCode::OK, "{shown}");
        out.push(("document count", shown["open_review"] != json!(0)));
    }
    let (names, archive) = export(a).await?;
    out.push(("exported card", archive.contains(&item.to_string())));
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    out.push(("exported file", names.contains(&sha)));
    Ok(out)
}

/// Imports a report of Carmen's of 5 May with one row and the day only.
async fn report(a: &App, row: LabRow) -> anyhow::Result<Uuid> {
    report_of(a, "05/05/2026", row).await
}

/// The same with another printed day.
async fn report_of(a: &App, collected: &str, row: LabRow) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected,
        report_id: "LN-617",
        pages: vec![vec![row]],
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

/// The row that prints the stored ferritin again.
fn same_ferritin() -> LabRow {
    LabRow::new("Ferritina", "150", "ng/mL", "10 - 291")
}

/// The one row of the report that waits.
async fn held_row(a: &App, doc: Uuid) -> anyhow::Result<(Uuid, Value)> {
    Ok(sqlx::query_as(
        "select id, payload from review_item where document_id = $1 and kind = 'candidate_row' and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?)
}

fn wrong(places: &[(&'static str, bool)], open: bool) -> Vec<&'static str> {
    places.iter().filter(|(_, o)| *o != open).map(|(p, _)| *p).collect()
}

/// While the row waits as a possible copy of a sensitive result, the report and the card are closed to a reader
/// without read:sensitive, who cannot settle the row either. A rejection leaves both closed. Once a person who may
/// read it accepts the row as a result of its own, both open. When the stored result is ordinary, all is open.
#[tokio::test]
async fn i617_a_report_is_closed_while_its_row_may_be_a_sensitive_result() -> R {
    let none = Vec::<&str>::new();
    for sensitive in [false, true] {
        let a = app().await?;
        let labels: &[&str] = if sensitive { &["mental_health"] } else { &[] };
        let stored = stored_ferritin(&a, labels).await?;
        let doc = report(&a, same_ferritin()).await?;
        let (item, payload) = held_row(&a, doc).await?;
        assert!(
            payload["stored_matches"].to_string().contains(&stored.to_string()),
            "it waits as a possible copy of the stored result: {payload}"
        );
        assert_eq!(a.count("select count(*) from observation_link").await?, 0);

        alex_on_carmen(&a, &PLAIN).await?;
        assert_eq!(
            wrong(&open_places(&a, doc, item, true).await?, !sensitive),
            none,
            "waiting, stored result sensitive {sensitive}"
        );
        if sensitive {
            for decision in ["accept", "reject", "dismiss"] {
                let (status, body) = a
                    .post("alex", &format!("/review/{item}/{decision}"), Some(json!({})))
                    .await?;
                assert_eq!(status, StatusCode::NOT_FOUND, "{decision}: {body}");
            }
        }
        alex_on_carmen(&a, &SENSITIVE).await?;
        assert_eq!(wrong(&open_places(&a, doc, item, true).await?, true), none);
        let (status, body) = a
            .post("alex", &format!("/review/{item}/reject"), Some(json!({})))
            .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        alex_on_carmen(&a, &PLAIN).await?;
        assert_eq!(
            wrong(&open_places(&a, doc, item, false).await?, !sensitive),
            none,
            "rejected, stored result sensitive {sensitive}"
        );

        if sensitive {
            for action in ["reopen", "recheck"] {
                let (status, body) = a.post("alex", &format!("/review/{item}/{action}"), None).await?;
                assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {body}");
            }
        }

        alex_on_carmen(&a, &SENSITIVE).await?;
        for decision in ["reopen", "accept"] {
            let (status, body) = a
                .post("alex", &format!("/review/{item}/{decision}"), Some(json!({})))
                .await?;
            assert_eq!(status, StatusCode::OK, "{decision}: {body}");
        }
        alex_on_carmen(&a, &PLAIN).await?;
        for uri in [format!("/documents/{doc}/file"), format!("/review/{item}")] {
            let (status, body) = a.get("alex", &uri).await?;
            assert_eq!(status, StatusCode::OK, "accepted, {uri}: {body}");
        }
    }
    Ok(())
}

/// The day a report was taken can read two ways (05/06/2026), and a reviewer may choose which. The choice of one
/// without read:sensitive neither names a row that may be a sensitive result nor opens it or its report, whether that
/// result is on the old day or on the new one, and also when an older import did not name the result.
#[tokio::test]
async fn i617_a_choice_of_the_date_order_opens_and_names_no_closed_row() -> R {
    let none = Vec::<&str>::new();
    let label = &["mental_health"][..];
    let choose = async |a: &App, doc: Uuid, order: &str| -> anyhow::Result<Value> {
        let body = json!({"document_id": doc, "order": order});
        let (status, body) = a.post("alex", "/review/date-order", Some(body)).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        Ok(body)
    };

    // the import reads 5 June, where the sensitive result is; on 6 May there is only an ordinary one
    for named in [true, false] {
        let a = app().await?;
        store(&a, &ferritin_on(&a, "2026-06-05", "150", label).await?).await?;
        store(&a, &ferritin_on(&a, "2026-05-06", "150", &[]).await?).await?;
        let doc = report_of(&a, "05/06/2026", same_ferritin()).await?;
        let (item, _) = held_row(&a, doc).await?;
        if !named {
            // what an import wrote before issue 551
            let old = json!([{"name": "dates", "ok": true, "reason": null, "detail": null},
                             {"name": "duplicate", "ok": false, "reason": "collection_time_unknown",
                              "detail": "maybe the same result as one already stored"}]);
            sqlx::query(
                "update review_item set payload = (payload - 'stored_matches') || jsonb_build_object('checks', $2::jsonb) \
                 where id = $1",
            )
            .bind(item)
            .bind(old)
            .execute(&a.rt.pool)
            .await?;
        }
        alex_on_carmen(&a, &PLAIN).await?;
        assert_eq!(wrong(&open_places(&a, doc, item, true).await?, false), none, "before");
        for order in ["month_first", "month_first", "day_first", "month_first"] {
            let answer = choose(&a, doc, order).await?;
            assert!(
                !answer.to_string().contains(&item.to_string()),
                "named {named}, {order}: the answer names a closed row: {answer}"
            );
            assert_eq!(
                wrong(&open_places(&a, doc, item, true).await?, false),
                none,
                "named {named}, {order}"
            );
        }
        // who may read the sensitive result chooses the same order: only the ordinary result counts now
        alex_on_carmen(&a, &SENSITIVE).await?;
        choose(&a, doc, "day_first").await?;
        let answer = choose(&a, doc, "month_first").await?;
        assert_eq!(answer["held"], json!([item]), "named {named}: {answer}");
        alex_on_carmen(&a, &PLAIN).await?;
        assert_eq!(
            wrong(&open_places(&a, doc, item, true).await?, true),
            none,
            "named {named}, settled"
        );
    }

    // the other way round: the choice moves an open row to the day of the sensitive result
    let a = app().await?;
    store(&a, &ferritin_on(&a, "2026-06-05", "150", &[]).await?).await?;
    store(&a, &ferritin_on(&a, "2026-05-06", "150", label).await?).await?;
    let doc = report_of(&a, "05/06/2026", same_ferritin()).await?;
    let (item, _) = held_row(&a, doc).await?;
    alex_on_carmen(&a, &PLAIN).await?;
    assert_eq!(wrong(&open_places(&a, doc, item, true).await?, true), none, "before");
    let answer = choose(&a, doc, "month_first").await?;
    assert_eq!(
        (&answer["held"], &answer["released"]),
        (&json!([]), &json!([])),
        "{answer}"
    );
    assert_eq!(wrong(&open_places(&a, doc, item, true).await?, false), none, "after");
    Ok(())
}

/// A row with no failed check of its own, but with an earlier edition that holds a sensitive result, is left out of a
/// bulk accept by a reviewer without read:sensitive. Who may read the result accepts it.
#[tokio::test]
async fn i617_a_bulk_accept_leaves_a_closed_row_to_who_may_read_the_result() -> R {
    let a = app().await?;
    let stored = stored_ferritin(&a, &["mental_health"]).await?;
    let doc = report(&a, same_ferritin()).await?;
    let (item, _) = held_row(&a, doc).await?;
    let matches =
        json!([{"name": "edition", "ok": false, "reason": "duplicate", "detail": format!("synthetic ({stored})")}]);
    sqlx::query(
        "update review_item set reasons = '{}', row_conf = 0.99, \
         payload = payload || jsonb_build_object('checks', '[]'::jsonb, 'stored_matches', $2::jsonb) where id = $1",
    )
    .bind(item)
    .bind(matches)
    .execute(&a.rt.pool)
    .await?;
    for (categories, accepted) in [(&PLAIN[..], json!([])), (&SENSITIVE[..], json!([item]))] {
        alex_on_carmen(&a, categories).await?;
        let body = json!({"document_id": doc});
        let (status, body) = a.post("alex", "/review/bulk-accept", Some(body)).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["accepted"], accepted, "{categories:?}");
    }
    Ok(())
}

/// The result a row was said to repeat is not on file any more. Nothing says that it was not sensitive, so the report
/// and the card stay closed.
#[tokio::test]
async fn i617_a_match_that_is_gone_keeps_the_report_closed() -> R {
    let a = app().await?;
    let stored = stored_ferritin(&a, &[]).await?;
    let doc = report(&a, same_ferritin()).await?;
    let (item, _) = held_row(&a, doc).await?;
    alex_on_carmen(&a, &PLAIN).await?;
    let none = Vec::<&str>::new();
    assert_eq!(wrong(&open_places(&a, doc, item, true).await?, true), none, "on file");
    sqlx::query("update review_item set payload = replace(payload::text, $2, $3)::jsonb where id = $1")
        .bind(item)
        .bind(stored.to_string())
        .bind(Uuid::new_v4().to_string())
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(wrong(&open_places(&a, doc, item, true).await?, false), none, "gone");
    Ok(())
}

/// Which items close their report: one rule for the file and the card, whatever import wrote the item.
#[tokio::test]
async fn i617_only_a_row_that_may_be_a_sensitive_result_closes_its_report() -> R {
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let label = &["mental_health"][..];
    let ordinary = stored_ferritin(&a, &[]).await?;
    let [was_sensitive, now_ordinary] = corrected_ferritin(&a, label, &[]).await?;
    let [was_ordinary, now_sensitive] = corrected_ferritin(&a, &[], label).await?;
    let mut plain = ferritin(&a, "150", &[]).await?;
    plain.alias_group = "synthetic-ordinary".into();
    store(&a, &plain).await?;
    let row = serde_json::to_value(ferritin(&a, "150", &[]).await?)?;
    let doc = report(&a, same_ferritin()).await?;
    let mut c = a.conn().await?;
    sqlx::query("delete from review_item where document_id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    assert!(!document_is_sensitive(&mut c, doc).await?);

    let check = |name: &str, ok: bool, id: Option<Uuid>| {
        let id = id.map(|id| format!(" ({id})")).unwrap_or_default();
        json!([{"name": name, "ok": ok, "reason": name, "detail": format!("synthetic detail{id}")}])
    };
    let failed = |name: &str, id: Uuid| check(name, false, Some(id));
    let of = |field: &str, checks: Value| json!({"observation": row, field: checks});
    let mut elsewhere = row.clone();
    elsewhere["effective_at"] = json!("2026-05-08T08:30:00Z");
    let mut other = row.clone();
    other["alias_group"] = json!("synthetic-other");
    let mut undated = row.clone();
    undated["effective_at"] = json!("synthetic");
    let on = |at: &str| {
        let mut row = row.clone();
        row["effective_at"] = json!(at);
        row
    };
    let copy_unmatched = |observation: &Value| {
        json!({"observation": observation, "checks": [{"name": "edition", "ok": false, "reason": "duplicate",
               "detail": "the original report has no stored result for this row"}]})
    };
    let mut ordinary_only = row.clone();
    ordinary_only["alias_group"] = json!("synthetic-ordinary");
    let unnamed = |observation: &Value| json!({"observation": observation, "checks": check("duplicate", false, None)});
    let replaces = |field: &str, id: String| json!({"observation": row, field: id});
    let cases: Vec<(&str, &str, Value, bool)> = vec![
        ("no check", "candidate_row", of("checks", json!([])), false),
        (
            "a copy of an ordinary result",
            "candidate_row",
            of("checks", failed("duplicate", ordinary)),
            false,
        ),
        (
            "a copy of a sensitive one",
            "candidate_row",
            of("checks", failed("duplicate", now_sensitive)),
            true,
        ),
        (
            "among the kept matches",
            "candidate_row",
            of("stored_matches", failed("duplicate", now_sensitive)),
            true,
        ),
        (
            "an earlier edition",
            "candidate_row",
            of("stored_matches", failed("edition", now_sensitive)),
            true,
        ),
        (
            "another value of the day",
            "candidate_row",
            of("stored_matches", failed("conflict", now_sensitive)),
            false,
        ),
        (
            "a check that passed",
            "candidate_row",
            of("checks", check("duplicate", true, Some(now_sensitive))),
            false,
        ),
        (
            "sensitive since",
            "candidate_row",
            of("checks", failed("duplicate", was_ordinary)),
            true,
        ),
        (
            "sensitive before",
            "candidate_row",
            of("checks", failed("duplicate", now_ordinary)),
            true,
        ),
        (
            "the sensitive version",
            "candidate_row",
            of("checks", failed("duplicate", was_sensitive)),
            true,
        ),
        (
            "not on file any more",
            "candidate_row",
            of("checks", failed("duplicate", Uuid::new_v4())),
            true,
        ),
        ("an old check, same day", "candidate_row", unnamed(&row), true),
        (
            "an old check, only an ordinary result near",
            "candidate_row",
            unnamed(&ordinary_only),
            false,
        ),
        (
            "an old check, nothing left near",
            "candidate_row",
            unnamed(&elsewhere),
            true,
        ),
        (
            "an old check, two days on",
            "candidate_row",
            unnamed(&on("2026-05-07T23:30:00Z")),
            true,
        ),
        (
            "an old check, no last day",
            "candidate_row",
            unnamed(&on("infinity")),
            true,
        ),
        (
            "an old check, the last day there is",
            "candidate_row",
            unnamed(&on("294276-12-31T23:59:59Z")),
            true,
        ),
        (
            "a copy row without a result, nothing near",
            "candidate_row",
            copy_unmatched(&elsewhere),
            false,
        ),
        (
            "a copy row without a result, a sensitive one near",
            "candidate_row",
            copy_unmatched(&row),
            true,
        ),
        (
            "checks that are no list",
            "candidate_row",
            json!({"observation": row, "checks": "synthetic", "stored_matches": null}),
            false,
        ),
        ("an old check, other analyte", "candidate_row", unnamed(&other), true),
        ("an old check, no date", "candidate_row", unnamed(&undated), true),
        (
            "amends a sensitive result",
            "amended_report",
            replaces("old_observation_id", now_sensitive.to_string()),
            true,
        ),
        (
            "amends an ordinary one",
            "amended_report",
            replaces("old_observation_id", ordinary.to_string()),
            false,
        ),
        (
            "amends nothing it names",
            "amended_report",
            replaces("old_observation_id", "synthetic".into()),
            false,
        ),
        (
            "updates a sensitive result",
            "candidate_row",
            replaces("supersedes", now_sensitive.to_string()),
            true,
        ),
        (
            "updates an ordinary one",
            "candidate_row",
            replaces("supersedes", ordinary.to_string()),
            false,
        ),
        (
            "an agent's row",
            "agent_proposal",
            json!({"rows": [{"observation": row, "checks": failed("duplicate", now_sensitive),
                             "hidden_checks": failed("duplicate", now_sensitive)}]}),
            false,
        ),
    ];
    for (name, kind, payload, closes) in cases {
        let item = ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(carmen),
            kind: kind.into(),
            payload,
            document_id: Some(doc),
            ..ReviewItemIn::default()
        };
        let id = create_item(&mut c, &item).await?;
        for (status, closes) in [
            ("open", closes),
            ("rejected", closes),
            ("dismissed", closes),
            ("accepted", false),
        ] {
            sqlx::query("update review_item set status = $2 where id = $1")
                .bind(id)
                .bind(status)
                .execute(&mut *c)
                .await?;
            assert_eq!(
                may_be_sensitive(&mut c, id).await?,
                closes,
                "{name}, {status}: the card"
            );
            assert_eq!(
                document_is_sensitive(&mut c, doc).await?,
                closes,
                "{name}, {status}: the file"
            );
        }
        sqlx::query("delete from review_item where id = $1")
            .bind(id)
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

/// The answer to one `propose` call of the agent with `token`.
async fn propose(a: &App, token: &str, args: &Value) -> anyhow::Result<Value> {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "propose", "arguments": args,
                   "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                             "io.modelcontextprotocol/clientCapabilities": {}}}});
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", "propose")
        .body(axum::body::Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let v: Value = serde_json::from_slice(&bytes)?;
    let mut data = v["result"]["structuredContent"]["data"].clone();
    let Some(fields) = data.as_object_mut().filter(|data| data.contains_key("proposal_id")) else {
        anyhow::bail!("no proposal: {v}");
    };
    // which proposal it is
    fields.shift_remove("proposal_id");
    fields.shift_remove("review_url");
    Ok(data)
}

/// An agent without read:sensitive proposes a row of an open report. Whether an equal sensitive result is on file
/// changes nothing it can see: not the answer, not the status while the proposal waits or after a decision, not the
/// report. A reviewer without the right sees the same card too. Only who may read the result is told of the match.
#[tokio::test]
async fn i617_a_proposed_row_tells_nobody_without_the_right_of_a_match() -> R {
    let a = app().await?;
    let doc = report(&a, LabRow::new("Sodio", "141", "mmol/L", "136 - 145")).await?;
    alex_on_carmen(&a, &PLAIN).await?;
    let token = ownhealth_auth::tokens::create_token(
        &mut *a.conn().await?,
        &ownhealth_auth::tokens::TokenIn {
            user_id: a.family.user("alex"),
            label: "synthetic-proposal-check",
            profile_ids: vec![a.family.profile("carmen")],
            scopes: all_scopes()
                .into_iter()
                .filter(|scope| scope != "read:sensitive")
                .collect(),
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .plaintext;
    let row = json!({"name": "Ferritina", "value": "150", "unit": "ng/mL", "date": "2026-05-05", "page": 1});
    let args = |id: Uuid| {
        json!({"profile": "carmen", "kind": "observations", "request_id": id,
               "payload": {"doc_id": doc, "rows": [row]}})
    };
    let mut seen = Vec::new();
    let mut last = None;
    for matched in [false, true] {
        let stored_id = if matched {
            Some(stored_ferritin(&a, &["mental_health"]).await?)
        } else {
            None
        };
        let request = Uuid::new_v4();
        let first = propose(&a, &token, &args(request)).await?;
        let (item, stored): (Uuid, Value) = sqlx::query_as(
            "select id, payload from review_item where kind = 'agent_proposal' order by created_at desc, id limit 1",
        )
        .fetch_one(&a.rt.pool)
        .await?;
        assert_eq!(
            stored["rows"][0].get("hidden_checks").is_some(),
            matched,
            "the stored row keeps the match: {stored}"
        );
        let waiting = propose(&a, &token, &args(request)).await?;
        let card = async |scopes: &[&str]| -> anyhow::Result<String> {
            alex_on_carmen(&a, scopes).await?;
            let (status, card) = a.get("alex", &format!("/review/{item}")).await?;
            assert_eq!(status, StatusCode::OK, "matched {matched}: {card}");
            Ok(json!([card["status"], card["reasons"], card["payload"]["rows"]]).to_string())
        };
        let told = card(&SENSITIVE).await?;
        assert_eq!(
            told.contains("\"duplicate\""),
            matched,
            "who may read it is told: {told}"
        );
        let plain = card(&PLAIN).await?;
        let (status, body) = a.get("alex", &format!("/documents/{doc}/file")).await?;
        assert_eq!(status, StatusCode::OK, "matched {matched}: {body}");

        let (status, body) = a
            .post("alex", &format!("/review/{item}/reject"), Some(json!({})))
            .await?;
        assert_eq!(status, StatusCode::OK, "matched {matched}: {body}");
        let decided = propose(&a, &token, &args(request)).await?;
        assert_eq!(decided["review_status"], json!("rejected"), "{decided}");
        let rejected = card(&PLAIN).await?;
        let (status, body) = a.get("alex", &format!("/documents/{doc}/file")).await?;
        assert_eq!(status, StatusCode::OK, "matched {matched}, rejected: {body}");
        let answers = [first, waiting, decided].map(|answer| answer.to_string());
        seen.push((answers, [plain, rejected]));
        if let Some(id) = stored_id {
            let (_, archive) = export(&a).await?;
            assert!(!archive.contains(&id.to_string()), "the export names the match");
            last = Some((item, request, id));
        }
    }
    assert_eq!(seen[0], seen[1], "the agent or the card tells of the match");

    // accepting it as a result of its own tells nothing of the match either
    let (item, request, id) = last.ok_or_else(|| anyhow::anyhow!("a matched proposal"))?;
    for decision in ["reopen", "accept"] {
        let (status, body) = a
            .post("alex", &format!("/review/{item}/{decision}"), Some(json!({})))
            .await?;
        assert_eq!(status, StatusCode::OK, "{decision}: {body}");
        assert!(!body.to_string().contains(&id.to_string()), "{decision}: {body}");
    }
    let accepted = propose(&a, &token, &args(request)).await?;
    assert_eq!(accepted["review_status"], json!("accepted"), "{accepted}");
    assert!(!accepted.to_string().contains(&id.to_string()), "{accepted}");
    Ok(())
}
