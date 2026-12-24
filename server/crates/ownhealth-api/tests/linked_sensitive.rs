//! Issue 614: a second copy of a report stores no result of its own. The result of the first copy gets the
//! second as one more source, so a sensitive one must close the second file as it closes the first.

mod lane_i;

use http::{Request, StatusCode, header};
use lane_i::{App, R, app};
use ownhealth_core::access::{Principal, all_scopes, effective_permission};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::dedup::link_observation;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document, document_is_sensitive};
use ownhealth_core::observations::{CommitOptions, commit_observation, retract_observation, supersede_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef, create_src};
use ownhealth_ops::export::{ExportReach, export_profile_for};
use serde_json::{Value, json};
use std::io::{Cursor, Read};
use tower::ServiceExt as _;
use uuid::Uuid;

/// Everything about a report but its sensitive results. An agent reads a page with `write:propose`.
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

/// Alex's categories on Carmen's profile, as her guardian (an export needs that).
async fn alex_on_carmen(a: &App, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// Imports a report of 5 May for Carmen with the sample id `LN-614`.
async fn report(a: &App, rows: Vec<LabRow>) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id: "LN-614",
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

/// How many results of its own `doc` holds that are sensitive, and how many it is linked to.
async fn own_and_linked_sensitive(a: &App, doc: Uuid) -> anyhow::Result<(i64, i64)> {
    Ok(sqlx::query_as(
        "select (select count(*) from observation o join src s on s.id = o.src_id \
                 where (o.document_id = $1 or s.document_id = $1) and cardinality(o.sensitivity) > 0), \
                (select count(*) from observation_link l join observation o on o.id = l.observation_id \
                 where l.document_id = $1 and cardinality(o.sensitivity) > 0)",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// One call of an agent of Alex's that may do everything but read sensitive data, unless `sensitive`.
async fn agent(a: &App, sensitive: bool, tool: &str, args: Value) -> anyhow::Result<Value> {
    let mut c = a.conn().await?;
    let token = ownhealth_auth::tokens::create_token(
        &mut c,
        &ownhealth_auth::tokens::TokenIn {
            user_id: a.family.user("alex"),
            label: "synthetic-linked-check",
            profile_ids: vec![a.family.profile("carmen")],
            scopes: all_scopes()
                .into_iter()
                .filter(|scope| sensitive || scope != "read:sensitive")
                .collect(),
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    drop(c);
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": args,
                   "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                             "io.modelcontextprotocol/clientCapabilities": {}}}});
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {}", token.plaintext))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", tool)
        .body(axum::body::Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let v: Value = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(
        v["result"]["structuredContent"].is_object(),
        "{tool} gave no tool result: {v}"
    );
    Ok(v["result"].clone())
}

/// The names and the text of everything in the export Alex may make of Carmen's profile.
async fn export(a: &App) -> anyhow::Result<(Vec<String>, String)> {
    let mut c = a.conn().await?;
    let alex = Principal::session(a.family.user("alex"), a.family.household_id);
    let reach = ExportReach::of(&effective_permission(&mut c, &alex, a.family.profile("carmen")).await?);
    let mut out = Cursor::new(Vec::new());
    export_profile_for(&mut c, &a.rt.blobs, a.family.profile("carmen"), &mut out, "zip", reach).await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
    let (mut names, mut text) = (Vec::new(), String::new());
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        names.push(file.name()?.into_owned());
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        text.push_str(&String::from_utf8_lossy(&bytes));
        text.push('\n');
    }
    Ok((names, text))
}

/// Which places give Alex what `doc` prints: the file, a page, its words, a search of its text, an agent's
/// page and source, and an export. `src` is a source that cites the first page of `doc`.
async fn open_places(
    a: &App,
    doc: Uuid,
    src: &str,
    word: &str,
    sensitive: bool,
) -> anyhow::Result<Vec<(&'static str, bool)>> {
    let mut out = Vec::new();
    for (place, uri) in [
        ("file", format!("/documents/{doc}/file")),
        ("page", format!("/documents/{doc}/pages/1.png")),
        ("words", format!("/documents/{doc}/pages/1/words")),
    ] {
        let (status, body) = a.get("alex", &uri).await?;
        assert!(
            [StatusCode::OK, StatusCode::FORBIDDEN].contains(&status),
            "{place}: {status} {body}"
        );
        out.push((place, status == StatusCode::OK));
    }
    let (status, found) = a.get("alex", &format!("/profiles/carmen/documents?q={word}")).await?;
    assert_eq!(status, StatusCode::OK, "{found}");
    out.push(("search", found.to_string().contains(&doc.to_string())));

    let page = agent(
        a,
        sensitive,
        "get_document_page",
        json!({"doc_id": doc.to_string(), "page": 1}),
    )
    .await?;
    out.push(("agent page", page.to_string().contains(word)));
    let source = agent(a, sensitive, "get_source", json!({"src_id": src, "include_text": true})).await?;
    out.push((
        "agent source text",
        source["structuredContent"]["data"]["text"].to_string().contains(word),
    ));

    let (names, _) = export(a).await?;
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    out.push(("export", names.iter().any(|name| name.contains(&sha))));
    Ok(out)
}

fn all(places: &[(&'static str, bool)], open: bool) -> Vec<&'static str> {
    places
        .iter()
        .filter(|(_, o)| *o == open)
        .map(|(place, _)| *place)
        .collect()
}

/// A second copy of a report, imported the ordinary way, with one more result than the first. It is linked to
/// the results both print. When one of those is sensitive, every place that gives what the copy prints is
/// closed to a reader without read:sensitive, and open to one who has it. When none is, nothing closes.
#[tokio::test]
async fn i614_a_second_copy_closes_with_the_sensitive_result_it_is_linked_to() -> R {
    let ferritin = || LabRow::new("Ferritina", "150", "ng/mL", "10 - 291");
    let creatinine = || LabRow::new("Creatinina", "0,95", "mg/dL", "0,70 - 1,30");
    let sodium = || LabRow::new("Sodio", "141", "mmol/L", "136 - 145");
    for sensitive in [false, true] {
        let a = app().await?;
        let first = report(&a, vec![ferritin(), creatinine()]).await?;
        if sensitive {
            let mut tx = editing_stored(&a).await?;
            let labelled = sqlx::query(
                "update observation set sensitivity = '{mental_health}' \
                 where document_id = $1 and printed_name = 'Ferritina'",
            )
            .bind(first)
            .execute(&mut *tx)
            .await?;
            assert_eq!(labelled.rows_affected(), 1);
            tx.commit().await?;
        }
        let second = report(&a, vec![ferritin(), creatinine(), sodium()]).await?;
        assert_eq!(
            own_and_linked_sensitive(&a, second).await?,
            (0, i64::from(sensitive)),
            "the copy is only linked to the sensitive result"
        );
        let linked = a
            .count("select count(distinct observation_id) from observation_link")
            .await?;
        assert_eq!(linked, 2, "both shared results cite the copy");
        let src: String =
            sqlx::query_scalar("select src_id from observation where document_id = $1 and printed_name = 'Sodio'")
                .bind(second)
                .fetch_one(&a.rt.pool)
                .await?;

        alex_on_carmen(&a, &PLAIN).await?;
        let places = open_places(&a, second, &src, "Sodio", false).await?;
        assert_eq!(
            all(&places, sensitive),
            Vec::<&str>::new(),
            "sensitive {sensitive}: these places are wrong for a reader without read:sensitive"
        );
        alex_on_carmen(&a, &SENSITIVE).await?;
        let places = open_places(&a, second, &src, "Sodio", true).await?;
        assert_eq!(
            all(&places, false),
            Vec::<&str>::new(),
            "sensitive {sensitive}: these places are closed to a reader with read:sensitive"
        );
    }
    Ok(())
}

/// The first report holds an ordinary glucose of 94 and a sensitive one of 95.3. Its second copy prints 95.3,
/// which is the sensitive result again, so no card says that 94 was amended. A reader without read:sensitive
/// could tell from the missing card that 95.3 is on file, had they the copy to read. They have not.
#[tokio::test]
async fn i614_a_card_that_is_missing_tells_nothing_when_the_copy_is_closed() -> R {
    let a = app().await?;
    let first = report(&a, vec![LabRow::new("Glucosa", "94", "mg/dL", "70 - 110")]).await?;
    let hidden = Uuid::new_v4();
    let mut tx = editing_stored(&a).await?;
    let columns: String = sqlx::query_scalar(
        "select string_agg(quote_ident(column_name), ', ') from information_schema.columns \
         where table_schema = 'public' and table_name = 'observation' and is_generated = 'NEVER'",
    )
    .fetch_one(&mut *tx)
    .await?;
    let added = sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into observation ({columns}) select {columns} from ( \
             select (jsonb_populate_record(null::observation, to_jsonb(o) || jsonb_build_object( \
                 'id', $2, 'value_num', 95.3, 'value_canonical', 95.3, 'printed_value', '95,3', \
                 'candidate_row_id', null, 'sensitivity', array['mental_health']))).* \
             from observation o where o.document_id = $1) copied"
    )))
    .bind(first)
    .bind(hidden)
    .execute(&mut *tx)
    .await?;
    assert_eq!(added.rows_affected(), 1);
    tx.commit().await?;
    let second = report(&a, vec![LabRow::new("Glucosa", "95,3", "mg/dL", "70 - 110")]).await?;
    assert_eq!(own_and_linked_sensitive(&a, second).await?, (0, 1));
    let cards = a
        .count("select count(*) from review_item where kind = 'amended_report'")
        .await?;
    assert_eq!(cards, 0, "the copy prints the sensitive result, not an amendment");

    alex_on_carmen(&a, &PLAIN).await?;
    for uri in ["file", "pages/1.png", "pages/1/words"] {
        let (status, body) = a.get("alex", &format!("/documents/{second}/{uri}")).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
    }
    let mut shown = Vec::new();
    for uri in [
        format!("/documents/{second}"),
        "/profiles/carmen/documents".into(),
        "/profiles/carmen/documents?q=95,3".into(),
        "/profiles/carmen/observations".into(),
        "/profiles/carmen/timeline".into(),
        "/review?profile=carmen".into(),
    ] {
        let (status, body) = a.get("alex", &uri).await?;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        shown.push((uri, body.to_string()));
    }
    shown.push(("export".into(), export(&a).await?.1));
    let page = json!({"doc_id": second.to_string(), "page": 1});
    shown.push((
        "agent page".into(),
        agent(&a, false, "get_document_page", page).await?.to_string(),
    ));
    let documents = json!({"profile": "carmen"});
    shown.push((
        "agent documents".into(),
        agent(&a, false, "list_documents", documents).await?.to_string(),
    ));
    for (place, text) in shown {
        for trace in ["95.3", "95,3", &hidden.to_string()] {
            assert!(!text.contains(trace), "{place} tells of the sensitive result: {trace}");
        }
    }
    Ok(())
}

/// A file of Carmen's with made-up text.
async fn letter(a: &App, name: &str) -> anyhow::Result<Uuid> {
    let body = format!("Synthetic letter {name} {}", Uuid::new_v4());
    let sha = a.rt.blobs.put_bytes(BlobOwner::Reference, body.as_bytes())?;
    let new = NewDocument {
        filename: Some(name),
        ..NewDocument::upload(
            a.family.household_id,
            Some(a.family.profile("carmen")),
            &sha,
            "text/plain",
            body.len() as i64,
        )
    };
    let mut c = a.conn().await?;
    Ok(create_document(&mut c, &new).await?.id)
}

fn cites(a: &App, doc: Uuid) -> SrcIn {
    SrcIn {
        profile_id: Some(a.family.profile("carmen")),
        document_id: Some(doc),
        import_ref: Some(format!("line/{}", Uuid::new_v4())),
        ..SrcIn::new("fhir_import")
    }
}

/// Whether the original and its copy are closed to Alex, who may not read sensitive data. Both must answer the
/// same, by the rule and by the file's own route.
async fn closed(a: &App, original: Uuid, copy: Uuid, when: &str) -> anyhow::Result<bool> {
    let mut answers = Vec::new();
    for doc in [original, copy] {
        let mut c = a.conn().await?;
        let rule = document_is_sensitive(&mut c, doc).await?;
        drop(c);
        let (status, body) = a.get("alex", &format!("/documents/{doc}/file")).await?;
        let expected = if rule { StatusCode::FORBIDDEN } else { StatusCode::OK };
        assert_eq!(status, expected, "{when}: {body}");
        answers.push(rule);
    }
    assert_eq!(answers[0], answers[1], "{when}: the copy does not follow the original");
    Ok(answers[0])
}

/// The copy opens and closes with the original in every state of the linked result: ordinary, corrected to a
/// sensitive one, corrected back (the file still prints the value the earlier version labelled), replaced and
/// retracted. A third file, linked to an ordinary result only, stays open all along.
#[tokio::test]
async fn i614_a_copy_follows_its_linked_result_through_corrections_and_retraction() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &PLAIN).await?;
    let carmen = a.family.profile("carmen");
    let result = |doc: Uuid, value: &str, labels: &[&str]| {
        lane_i::obs(carmen, value, json!({"document_id": doc, "sensitivity": labels}))
    };

    let unrelated = letter(&a, "unrelated").await?;
    let other = letter(&a, "other").await?;
    let mut c = a.conn().await?;
    let ordinary = commit_observation(
        &mut c,
        &result(other, "101", &[]),
        &SrcRef::New(cites(&a, other)),
        CommitOptions::new("person"),
    )
    .await?
    .id;
    let src = create_src(&mut c, &cites(&a, unrelated)).await?;
    link_observation(&mut c, ordinary, &src, Some(unrelated)).await?;
    drop(c);

    // a link names its document itself, through its source, or both
    for (starts, by_link, by_source) in [
        (false, true, true),
        (true, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let case = format!("sensitive at first {starts}, copy named by the link {by_link}, by its source {by_source}");
        let labels: &[&str] = if starts { &["mental_health"] } else { &[] };
        let (original, copy) = (letter(&a, "original").await?, letter(&a, "copy").await?);
        let mut c = a.conn().await?;
        let id = commit_observation(
            &mut c,
            &result(original, "97", labels),
            &SrcRef::New(cites(&a, original)),
            CommitOptions::new("person"),
        )
        .await?
        .id;
        let cited = SrcIn {
            document_id: by_source.then_some(copy),
            ..cites(&a, copy)
        };
        let src = create_src(&mut c, &cited).await?;
        link_observation(&mut c, id, &src, by_link.then_some(copy)).await?;
        drop(c);
        assert_eq!(closed(&a, original, copy, &case).await?, starts, "{case}");

        // the correction turns the label: an ordinary result becomes sensitive, a sensitive one ordinary
        let turned: &[&str] = if starts { &[] } else { &["mental_health"] };
        let mut c = a.conn().await?;
        let next = supersede_observation(
            &mut c,
            id,
            &result(original, "98", turned),
            &SrcRef::New(cites(&a, original)),
            "person",
            "synthetic correction",
            None,
        )
        .await?
        .id;
        let carried: i64 = sqlx::query_scalar("select count(*) from observation_link where observation_id = $1")
            .bind(next)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(carried, 1, "{case}: the link goes to the corrected result");
        drop(c);
        assert!(
            closed(&a, original, copy, &format!("{case}, corrected")).await?,
            "{case}: a version the file prints is sensitive"
        );

        let mut c = a.conn().await?;
        retract_observation(&mut c, next, "synthetic retraction").await?;
        drop(c);
        assert!(
            closed(&a, original, copy, &format!("{case}, retracted")).await?,
            "{case}: the file still prints the value"
        );
    }
    assert!(!closed(&a, other, unrelated, "an ordinary linked result").await?);
    Ok(())
}

/// Up to 1.0.6 a correction left the links of a result on the version it replaced. The migration gives them to
/// every later version, so a copy linked before an ordinary result was corrected to a sensitive one closes with
/// the update, two corrections later too, and a second run of the migration adds nothing.
#[tokio::test]
async fn i614_the_update_closes_a_copy_whose_link_an_older_version_did_not_carry() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &PLAIN).await?;
    let carmen = a.family.profile("carmen");
    let (original, copy) = (letter(&a, "original").await?, letter(&a, "copy").await?);
    let result = |value: &str, labels: &[&str]| {
        lane_i::obs(carmen, value, json!({"document_id": original, "sensitivity": labels}))
    };
    let mut c = a.conn().await?;
    let cited = SrcRef::New(cites(&a, original));
    let first = commit_observation(&mut c, &result("97", &[]), &cited, CommitOptions::new("person"))
        .await?
        .id;
    let src = create_src(&mut c, &cites(&a, copy)).await?;
    link_observation(&mut c, first, &src, Some(copy)).await?;
    let mut last = first;
    for (value, labels) in [("98", &[][..]), ("99", &["mental_health"][..])] {
        let cited = SrcRef::New(cites(&a, original));
        let next = result(value, labels);
        last = supersede_observation(&mut c, last, &next, &cited, "person", "synthetic correction", None)
            .await?
            .id;
    }
    // what an older version left: the link on the first version only
    sqlx::query("delete from observation_link where observation_id <> $1")
        .bind(first)
        .execute(&mut *c)
        .await?;
    assert!(document_is_sensitive(&mut c, original).await?);
    assert!(
        !document_is_sensitive(&mut c, copy).await?,
        "without the carried link nothing tells that the copy cites a sensitive result"
    );
    for run in 1..=2 {
        sqlx::raw_sql(include_str!(
            "../../../../migrations/1910_document_sensitive_linked.sql"
        ))
        .execute(&mut *c)
        .await?;
        let links: i64 = sqlx::query_scalar("select count(*) from observation_link where src_id = $1")
            .bind(&src)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(links, 3, "run {run}: every version cites the copy once");
    }
    let carried: bool = sqlx::query_scalar(
        "select exists (select 1 from observation_link where observation_id = $1 and document_id = $2)",
    )
    .bind(last)
    .bind(copy)
    .fetch_one(&mut *c)
    .await?;
    assert!(carried);
    drop(c);
    assert!(closed(&a, original, copy, "after the update").await?);
    Ok(())
}
