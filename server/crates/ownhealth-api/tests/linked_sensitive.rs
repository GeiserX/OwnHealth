//! Issue 614: a second copy of a report stores no result of its own. The result of the first copy gets the
//! second as one more source, so a sensitive one must close the second file as it closes the first.
//! Issue 619: a later version of a record can be the sensitive one. It closes the files of the versions before it.

mod lane_i;

use http::{Request, StatusCode, header};
use lane_i::{App, R, app};
use ownhealth_core::access::{Principal, all_scopes, effective_permission};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::dedup::link_observation;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document, document_is_sensitive};
use ownhealth_core::family::{self, MemberIn};
use ownhealth_core::migrate::migrate_embedded;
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

/// A report of Carmen's and its second copy, on a database the update has not reached yet.
struct Copied {
    first: Uuid,
    copy: Uuid,
    /// The versions of the LDL result both print, oldest first.
    versions: Vec<Uuid>,
}

/// The LDL result was corrected once if `corrected`, and the copy is linked to its first version only.
async fn before_the_update(a: &App, corrected: Option<&[&str]>) -> anyhow::Result<Copied> {
    let ldl = || LabRow::new("Colesterol LDL", "97", "mg/dL", "< 130");
    let first = report(a, vec![ldl()]).await?;
    let copy = report(a, vec![ldl(), LabRow::new("Sodio", "141", "mmol/L", "136 - 145")]).await?;
    let linked: Vec<Uuid> = sqlx::query_scalar("select observation_id from observation_link where document_id = $1")
        .bind(copy)
        .fetch_all(&a.rt.pool)
        .await?;
    anyhow::ensure!(linked.len() == 1, "the copy is linked to {linked:?}");
    let mut stored = Copied {
        first,
        copy,
        versions: linked,
    };
    if let Some(labels) = corrected {
        let mut tx = a.rt.pool.begin().await?;
        older_correction(a, &mut tx, &mut stored, labels).await?;
        tx.commit().await?;
    }
    sqlx::raw_sql(
        "delete from schema_migrations where version = 1910; \
         create or replace function oh_document_is_sensitive(doc uuid) returns boolean language sql stable \
         as 'select false';",
    )
    .execute(&a.rt.pool)
    .await?;
    Ok(stored)
}

/// A correction as release 1.0.6 makes it: the new version does not take over the links.
async fn older_correction(a: &App, conn: &mut sqlx::PgConnection, stored: &mut Copied, labels: &[&str]) -> R {
    let new = lane_i::obs(
        a.family.profile("carmen"),
        "98",
        json!({"document_id": stored.first, "sensitivity": labels, "day": "2026-05-05"}),
    );
    let cited = SrcRef::New(cites(a, stored.first));
    let last = stored.versions[stored.versions.len() - 1];
    let next = supersede_observation(conn, last, &new, &cited, "person", "synthetic correction", None)
        .await?
        .id;
    sqlx::query("delete from observation_link where observation_id = $1")
        .bind(next)
        .execute(conn)
        .await?;
    stored.versions.push(next);
    Ok(())
}

type Update = tokio::task::JoinHandle<ownhealth_core::Result<Vec<i32>>>;

fn start_the_update(a: &App) -> Update {
    let pool = a.rt.pool.clone();
    tokio::spawn(async move { migrate_embedded(&pool).await })
}

/// The session of the update, once it waits for a lock that the session `writer` holds.
async fn waits_for(a: &App, writer: i32, update: &Update) -> anyhow::Result<i32> {
    for _ in 0..200 {
        let waiting: Option<i32> = sqlx::query_scalar(
            "select pid from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid))",
        )
        .bind(writer)
        .fetch_optional(&a.rt.pool)
        .await?;
        if let Some(pid) = waiting {
            return Ok(pid);
        }
        anyhow::ensure!(!update.is_finished(), "the update did not wait for the writer");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::bail!("the update never waited for the writer")
}

async fn pid(conn: &mut sqlx::PgConnection) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()").fetch_one(conn).await?)
}

/// How many of the result's versions the copy is linked to.
async fn linked_versions(a: &App, stored: &Copied) -> anyhow::Result<usize> {
    let linked: Vec<Uuid> = sqlx::query_scalar(
        "select distinct observation_id from observation_link where document_id = $1 and observation_id = any($2)",
    )
    .bind(stored.copy)
    .bind(&stored.versions)
    .fetch_all(&a.rt.pool)
    .await?;
    Ok(linked.len())
}

async fn in_export(a: &App, doc: Uuid) -> anyhow::Result<bool> {
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    Ok(export(a).await?.0.iter().any(|name| name.contains(&sha)))
}

/// An older server corrects the result while the update starts. `stored_already`: it has stored the new version and
/// not committed. Otherwise it has only locked the old one, and stores the new one while the update waits. The copy
/// is linked to the version it corrects, or only to an earlier one. The update waits, and the new version gets the
/// link: a sensitive one closes the copy, an ordinary one does not.
async fn update_during_a_correction(stored_already: bool) -> R {
    for link_on_earlier in [true, false] {
        for labels in [&["mental_health"][..], &[][..]] {
            let case = format!("link on an earlier version {link_on_earlier}, new labels {labels:?}");
            let a = app().await?;
            alex_on_carmen(&a, &PLAIN).await?;
            let mut stored = before_the_update(&a, link_on_earlier.then_some(&[][..])).await?;
            assert_eq!(linked_versions(&a, &stored).await?, 1, "{case}");

            let mut writer = a.rt.pool.begin().await?;
            let writer_pid = pid(&mut writer).await?;
            if stored_already {
                older_correction(&a, &mut writer, &mut stored, labels).await?;
            } else {
                sqlx::query("select 1 from observation where id = $1 for update")
                    .bind(stored.versions[stored.versions.len() - 1])
                    .execute(&mut *writer)
                    .await?;
            }
            let update = start_the_update(&a);
            waits_for(&a, writer_pid, &update).await?;
            if !stored_already {
                older_correction(&a, &mut writer, &mut stored, labels).await?;
            }
            assert!(!update.is_finished(), "{case}: the update did not wait for the commit");
            writer.commit().await?;
            assert_eq!(update.await??, [1910], "{case}");

            assert_eq!(
                linked_versions(&a, &stored).await?,
                stored.versions.len(),
                "{case}: every version cites the copy"
            );
            let sensitive = !labels.is_empty();
            assert_eq!(closed(&a, stored.first, stored.copy, &case).await?, sensitive, "{case}");
            assert_eq!(in_export(&a, stored.copy).await?, !sensitive, "{case}: the export");
        }
    }
    Ok(())
}

#[tokio::test]
async fn i614_the_update_links_a_version_that_is_stored_but_not_committed() -> R {
    update_during_a_correction(true).await
}

#[tokio::test]
async fn i614_the_update_links_a_version_that_is_about_to_be_stored() -> R {
    update_during_a_correction(false).await
}

/// The connection of the update is lost after it stored the links and before it committed. Nothing of it stays: not
/// the record, not the links, not the new rule. The next start does all of it.
#[tokio::test]
async fn i614_an_update_that_is_cut_off_leaves_nothing_and_runs_again() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &PLAIN).await?;
    let stored = before_the_update(&a, Some(&["mental_health"])).await?;

    // the check of the new link's document waits for this lock, when the insert has run
    let mut other = a.rt.pool.begin().await?;
    let other_pid = pid(&mut other).await?;
    sqlx::query("select 1 from document where id = $1 for update")
        .bind(stored.copy)
        .execute(&mut *other)
        .await?;
    let update = start_the_update(&a);
    let waiting = waits_for(&a, other_pid, &update).await?;
    let holds_results: bool = sqlx::query_scalar(
        "select exists (select 1 from pg_locks where pid = $1 and relation = 'observation'::regclass \
         and mode = 'ExclusiveLock' and granted)",
    )
    .bind(waiting)
    .fetch_one(&a.rt.pool)
    .await?;
    assert!(holds_results, "the update is past its table lock");
    let cut: bool = sqlx::query_scalar("select pg_terminate_backend($1)")
        .bind(waiting)
        .fetch_one(&a.rt.pool)
        .await?;
    assert!(cut);
    assert!(update.await?.is_err(), "the start fails");
    other.rollback().await?;

    let recorded = "select count(*) from schema_migrations where version = 1910";
    assert_eq!(a.count(recorded).await?, 0);
    assert_eq!(linked_versions(&a, &stored).await?, 1);
    assert!(!closed(&a, stored.first, stored.copy, "cut off").await?, "the old rule");

    assert_eq!(start_the_update(&a).await??, [1910]);
    assert_eq!(a.count(recorded).await?, 1);
    assert_eq!(linked_versions(&a, &stored).await?, 2);
    assert!(closed(&a, stored.first, stored.copy, "the next start").await?);
    assert!(!in_export(&a, stored.copy).await?);
    Ok(())
}

/// A page of `doc` as an archive cites it.
fn cites_page(a: &App, doc: Uuid) -> SrcIn {
    SrcIn {
        page_no: Some(1),
        ..cites(a, doc)
    }
}

/// A person corrects each kind of record through the web form, so the new version has no file at all. An ordinary
/// correction closes nothing. One that adds a label closes the file the first version was read from, and the file an
/// archive cited for it while it was ordinary. A later withdrawal opens neither.
#[tokio::test]
async fn i619_a_label_added_by_hand_closes_the_files_of_the_first_version() -> R {
    use ownhealth_core::archive::{self, RecordKind};
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    for (kind, cited_as, body) in [
        (
            "condition",
            RecordKind::Condition,
            json!({"text": "Synthetic condition"}),
        ),
        (
            "medication",
            RecordKind::MedicationStatement,
            json!({"name": "Synthetic medicine"}),
        ),
        (
            "allergy",
            RecordKind::Allergy,
            json!({"substance": "Synthetic substance"}),
        ),
        (
            "immunization",
            RecordKind::Immunization,
            json!({"vaccine": "Synthetic vaccine"}),
        ),
        (
            "procedure",
            RecordKind::Procedure,
            json!({"text": "Synthetic procedure"}),
        ),
        (
            "visit",
            RecordKind::Encounter,
            json!({"reason_text": "Synthetic visit", "period_start": "2026-05-05T10:00:00Z"}),
        ),
    ] {
        let (first, cited) = (letter(&a, "first").await?, letter(&a, "cited").await?);
        let mut fields = body.clone();
        fields["profile_id"] = json!(carmen);
        let record = RecordIn::from_json(kind, fields)?;
        let mut tx = a.rt.pool.begin().await?;
        let mut id = add_record(
            &mut tx,
            &record,
            &SrcRef::New(cites(&a, first)),
            RecordOptions::new("person"),
        )
        .await?
        .id;
        archive::link(&mut tx, cited_as, id, cites_page(&a, cited)).await?;
        tx.commit().await?;
        for labels in [&[][..], &["mental_health"][..]] {
            let case = format!("{kind}, corrected with {labels:?}");
            alex_on_carmen(&a, &SENSITIVE).await?;
            let mut correction = body.clone();
            correction["sensitivity"] = json!(labels);
            correction["reason"] = json!("synthetic correction");
            let uri = format!("/profiles/carmen/records/{kind}/{id}/correct");
            let (status, corrected) = a.post("alex", &uri, Some(correction)).await?;
            assert_eq!(status, StatusCode::CREATED, "{case}: {corrected}");
            id = corrected["id"].as_str().unwrap_or_default().parse()?;
            alex_on_carmen(&a, &PLAIN).await?;
            assert_eq!(closed(&a, first, cited, &case).await?, !labels.is_empty(), "{case}");
            for doc in [first, cited] {
                assert_eq!(in_export(&a, doc).await?, labels.is_empty(), "{case}");
            }
        }
        alex_on_carmen(&a, &SENSITIVE).await?;
        let uri = format!("/profiles/carmen/records/{kind}/{id}/retract");
        let (status, retracted) = a
            .post("alex", &uri, Some(json!({"reason": "synthetic withdrawal"})))
            .await?;
        assert_eq!(status, StatusCode::OK, "{kind}: {retracted}");
        alex_on_carmen(&a, &PLAIN).await?;
        assert!(closed(&a, first, cited, kind).await?, "{kind}, withdrawn");
    }
    Ok(())
}

/// The same for a living relative that a file gave the profile. The labels the file gave stay as they were read, so
/// only the relative's own versions tell of a label that a person adds.
#[tokio::test]
async fn i619_a_label_added_to_a_relative_closes_the_file_that_gave_it() -> R {
    let a = app().await?;
    let first = letter(&a, "relative").await?;
    let member = MemberIn {
        display_name: Some("Synthetic brother".into()),
        ..MemberIn::new(a.family.profile("carmen"), "BRO")
    };
    let mut c = a.conn().await?;
    let mut id = family::add(&mut c, &member, &SrcRef::New(cites(&a, first)), "import", None, None)
        .await?
        .id
        .to_string();
    drop(c);
    for labels in [&[][..], &["mental_health"][..]] {
        let case = format!("a relative corrected with {labels:?}");
        alex_on_carmen(&a, &SENSITIVE).await?;
        let body = json!({"relationship": "BRO", "display_name": "Synthetic brother", "sensitivity": labels,
            "conditions": [{"kind": "other", "text": "a synthetic note"}]});
        let req = Request::put(format!("/profiles/carmen/family/{id}"))
            .header(header::COOKIE, a.cookie("alex").await?)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))?;
        let (status, corrected) = a.send(req).await?;
        assert_eq!(status, StatusCode::OK, "{case}: {corrected}");
        id = corrected["id"].as_str().unwrap_or_default().to_string();
        alex_on_carmen(&a, &PLAIN).await?;
        assert_eq!(closed(&a, first, first, &case).await?, !labels.is_empty(), "{case}");
        assert_eq!(in_export(&a, first).await?, labels.is_empty(), "{case}");
    }
    Ok(())
}

/// Every table whose rows have a label and can come from a file is in the rule, with its later versions, or stands
/// here with the reason. The tables come from the database, so a new one fails until somebody decides.
#[tokio::test]
async fn i619_every_labelled_table_that_a_file_can_fill_is_in_the_rule() -> R {
    const LEFT_OUT: [(&str, &str); 3] = [
        ("family_authored_change", "a shared relative's label, not one of a file"),
        (
            "genome_finding",
            "a genome file needs its own permission, whatever was read from it",
        ),
        (
            "wearable_derivation",
            "has no later version; the import marks the file itself (flags.sensitive)",
        ),
    ];
    let a = app().await?;
    let tables: Vec<(String, bool)> = sqlx::query_as(
        "select t.table_name::text, bool_or(c.column_name = 'supersedes') \
         from information_schema.tables t \
         join information_schema.columns c on c.table_schema = t.table_schema and c.table_name = t.table_name \
         where t.table_schema = current_schema() and t.table_type = 'BASE TABLE' \
         group by 1 \
         having bool_or(c.column_name = 'src_id' or c.column_name ~ '(^|_)document_id$') \
            and bool_or(c.column_name in ('sensitivity', 'sensitive', 'restricted')) \
         order by 1",
    )
    .fetch_all(&a.rt.pool)
    .await?;
    let rule: String =
        sqlx::query_scalar("select prosrc from pg_proc where oid = 'oh_document_is_sensitive(uuid)'::regprocedure")
            .fetch_one(&a.rt.pool)
            .await?;
    let mut missing = Vec::new();
    for (table, versioned) in &tables {
        let first = rule.contains(&format!(
            "from {table} f join src s on s.id = f.src_id where s.document_id = doc"
        ));
        let later = rule.contains(&format!("from {table} n where n.supersedes = v.id"));
        if !first || (*versioned && !later) {
            missing.push(table.as_str());
        }
    }
    assert_eq!(
        missing,
        LEFT_OUT.map(|(table, _)| table),
        "add the table to oh_document_is_sensitive, or to the list with the reason"
    );
    Ok(())
}

async fn settings_of_the_rule(a: &App) -> anyhow::Result<Option<String>> {
    let sql = "select proconfig::text from pg_proc where oid = 'oh_document_is_sensitive(uuid)'::regprocedure";
    Ok(sqlx::query_scalar(sql).fetch_one(&a.rt.pool).await?)
}

/// Postgres would compile the rule on every call, which takes seconds for each file. The function turns that off for
/// itself, and a migration that replaces it without the setting would drop the setting in silence.
#[tokio::test]
async fn i619_the_rule_is_never_compiled() -> R {
    let a = app().await?;
    assert_eq!(settings_of_the_rule(&a).await?.as_deref(), Some("{jit=off}"));
    Ok(())
}

/// A source sends a new version of a result in a new file. When that version is sensitive, every file before it
/// closes too, also two versions back. Ordinary versions close nothing.
#[tokio::test]
async fn i619_a_sensitive_version_in_a_new_file_closes_the_first_file() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &PLAIN).await?;
    let carmen = a.family.profile("carmen");
    for labels in [
        &[&[][..], &[][..], &[][..]][..],
        &[&[][..], &["mental_health"][..]][..],
        &[&[][..], &[][..], &["mental_health"][..]][..],
    ] {
        let sensitive = labels.iter().any(|labels| !labels.is_empty());
        let case = format!("labels {labels:?}");
        let mut files = Vec::new();
        let mut last: Option<Uuid> = None;
        for (value, labels) in ["97", "98", "99"].into_iter().zip(labels) {
            let file = letter(&a, "version").await?;
            let result = lane_i::obs(carmen, value, json!({"document_id": file, "sensitivity": labels}));
            let source = SrcRef::New(cites(&a, file));
            let mut c = a.conn().await?;
            let stored = match last {
                None => commit_observation(&mut c, &result, &source, CommitOptions::new("person")).await?,
                Some(old) => {
                    supersede_observation(&mut c, old, &result, &source, "person", "updated at the source", None)
                        .await?
                }
            };
            last = Some(stored.id);
            files.push(file);
        }
        for (n, file) in files.into_iter().enumerate() {
            assert_eq!(closed(&a, file, file, &case).await?, sensitive, "{case}: file {n}");
            assert_eq!(in_export(&a, file).await?, !sensitive, "{case}: file {n}");
        }
    }
    Ok(())
}

/// The kinds of record without a web form of that name follow the same rule, and so does what is already on file: the
/// update closes a file that the rule before it left open.
#[tokio::test]
async fn i619_the_update_closes_files_of_records_already_on_file() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &PLAIN).await?;
    let carmen = a.family.profile("carmen");
    let before = include_str!("../../../../migrations/1910_document_sensitive_linked.sql");
    let rule = before.find("$$;").map(|end| &before[..end + 3]).unwrap_or_default();
    sqlx::raw_sql(rule).execute(&a.rt.pool).await?;
    sqlx::query("drop index note_supersedes, observation_document")
        .execute(&a.rt.pool)
        .await?;
    let mut files = Vec::new();
    for (table, cited, fields) in [
        (
            "appointment",
            true,
            json!({"title": "Synthetic appointment", "starts_at": "2026-05-05T10:00:00Z"}),
        ),
        (
            "supplement_plan",
            true,
            json!({"name": "Synthetic supplement", "decision": "planned"}),
        ),
        (
            "note",
            false,
            json!({"kind": "journal", "author_kind": "person", "body": "Synthetic note"}),
        ),
        (
            "dose_event",
            false,
            json!({"medicine": "Synthetic medicine", "dose_state": "unknown", "scheduled_at": "2026-05-05T10:00:00Z"}),
        ),
        (
            "care_directive",
            false,
            json!({"title": "Synthetic directive", "body": "Synthetic text"}),
        ),
        (
            "family_member",
            false,
            json!({"relationship": "BRO", "fhir": {"resourceType": "FamilyMemberHistory"}}),
        ),
    ] {
        for labels in [&[][..], &["mental_health"][..]] {
            let (first, copy) = (letter(&a, "first").await?, letter(&a, "cited").await?);
            let mut c = a.conn().await?;
            let mut last: Option<Uuid> = None;
            for (source, labels) in [(cites(&a, first), &[][..]), (cites_nothing(&a), labels)] {
                let src = create_src(&mut c, &source).await?;
                if let Some(old) = last {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "update {table} set status = 'superseded', superseded_at = now() where id = $1"
                    )))
                    .bind(old)
                    .execute(&mut *c)
                    .await?;
                }
                let mut row = fields.clone();
                row["profile_id"] = json!(carmen);
                row["src_id"] = json!(src);
                row["sensitivity"] = json!(labels);
                if last.is_some() {
                    row["supersedes"] = json!(last);
                }
                let columns = row
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(column, _)| column.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let id: Uuid = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "insert into {table} ({columns}) \
                     select {columns} from jsonb_populate_record(null::{table}, $1) returning id"
                )))
                .bind(&row)
                .fetch_one(&mut *c)
                .await?;
                if last.is_none() && cited {
                    let src = create_src(&mut c, &cites_page(&a, copy)).await?;
                    sqlx::query(
                        "insert into archive_record_source (src_id, profile_id, record_kind, record_id) \
                         values ($1, $2, $3, $4)",
                    )
                    .bind(&src)
                    .bind(carmen)
                    .bind(table)
                    .bind(id)
                    .execute(&mut *c)
                    .await?;
                }
                last = Some(id);
            }
            drop(c);
            // a kind that no archive can cite has the first file only
            let copy = if cited { copy } else { first };
            let case = format!("{table}, a later version with {labels:?}");
            assert!(
                !closed(&a, first, copy, &case).await?,
                "{case}: the rule before the update"
            );
            files.push((first, copy, !labels.is_empty(), case));
        }
    }
    sqlx::raw_sql(include_str!(
        "../../../../migrations/1914_document_sensitive_later_version.sql"
    ))
    .execute(&a.rt.pool)
    .await?;
    assert_eq!(settings_of_the_rule(&a).await?.as_deref(), Some("{jit=off}"));
    for (first, copy, expected, case) in files {
        assert_eq!(
            closed(&a, first, copy, &case).await?,
            expected,
            "{case}: after the update"
        );
    }
    Ok(())
}

/// A source without a file.
fn cites_nothing(a: &App) -> SrcIn {
    SrcIn {
        document_id: None,
        ..cites(a, Uuid::nil())
    }
}
