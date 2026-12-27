//! One household story across import, review, correction, replay, move and provenance.
//!
//! A LabNorte report printed for Lucía is uploaded to Alex's profile by mistake. Alex accepts its rows,
//! corrects one by hand and uploads the unchanged file again, then moves the file to Lucía's profile.
//! [`Household`] plays the story one step at a time, so a test starts from the step it needs. Every step
//! a person takes goes through the REST route the page uses, and the import runs as its queued job.
//!
//! Synthetic people and values only. The numbers carry no clinical meaning: they tell the printed value
//! from the corrected one.
//!
//! Each test has a change to the server that must turn it red, and only it:
//!
//! - `an_unchanged_replay_keeps_the_correction`: queue an import for a duplicate PDF too
//!   (`dispatch_classified_uploads` in `ownhealth-core/src/documents.rs`).
//! - `a_move_leaves_no_live_value_behind_and_reads_the_page_again`: withdraw only the facts whose source
//!   names the file, not those whose row does (`retract_locked_document_facts` in
//!   `ownhealth-ingest-structured/src/retract.rs`).
//! - `provenance_follows_the_file_to_the_readers_of_its_new_profile`: open a source whose file is on
//!   another profile (`hidden_reasons_for` in `ownhealth-mcp/src/gate.rs` and `authorize_http_sources` in
//!   `ownhealth-api/src/routes/core.rs`, both).

mod lane_i;

use http::{Request, StatusCode, header};
use lane_i::{App, R, app};
use ownhealth_core::access::all_scopes;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::jobs::drain;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

const PRINTED: &str = "92";
const CORRECTED: &str = "95";
const REASON: &str = "synthetic correction";
const MOVED: &str = "document moved to another profile";

/// `(printed name, printed value, status, why)` of one version of a result.
type Version = (String, String, String, Option<String>);

/// The report on Alex's profile, its two rows accepted and its glucose corrected.
struct Household {
    a: App,
    pdf: Vec<u8>,
    doc: Uuid,
    /// The source of the glucose as printed: a region of the report's first page.
    printed_src: String,
    /// Where that source points, as its reader saw it before the move.
    printed_at: Value,
    /// The source of the corrected glucose: Alex's own entry, which names no file.
    corrected_src: String,
}

/// Lucía's report: one page, two results.
fn report() -> Vec<u8> {
    lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, LUCIA",
        birth: "21/06/2017",
        collected: "14/09/2026",
        report_id: "LN-HOUSEHOLD-1",
        pages: vec![vec![
            LabRow::new("Glucosa", PRINTED, "mg/dL", "70 - 110"),
            LabRow::new("Creatinina", "0,95", "mg/dL", "0,70 - 1,30"),
        ]],
    })
    .0
}

/// Uploads `pdf` to `profile` as `who`, with the import page's route. Returns the file's item.
async fn upload(a: &App, who: &str, profile: &str, pdf: &[u8]) -> anyhow::Result<Value> {
    let (status, body) = a.upload(who, &[("profile", profile)], &[("report.pdf", pdf)]).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().map(Vec::len), Some(1), "{body}");
    Ok(body["items"][0].clone())
}

/// Runs the queued PDF imports. Returns how many ran.
async fn import_queued(a: &App) -> anyhow::Result<usize> {
    Ok(drain(&a.rt.job_context(), "core", 5, Some(&["import.pdf".to_string()])).await?)
}

async fn assert_job_done(a: &App, who: &str, job: &Value) -> R {
    let id = job.as_i64().ok_or_else(|| anyhow::anyhow!("no job id: {job}"))?;
    let (status, body) = a.get(who, &format!("/jobs?ids={id}")).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["jobs"][0]["state"], "done", "{body}");
    Ok(())
}

/// The results `who` sees on `profile`.
async fn results(a: &App, who: &str, profile: &str) -> anyhow::Result<Vec<Value>> {
    let (status, body) = a.get(who, &format!("/profiles/{profile}/observations")).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(body["items"].as_array().cloned().unwrap_or_default())
}

/// `(printed name, printed value)` of each result, by name.
fn printed(items: &[Value]) -> Vec<(&str, &str)> {
    let mut out: Vec<(&str, &str)> = items
        .iter()
        .map(|i| {
            (
                i["printed"]["name"].as_str().unwrap_or_default(),
                i["printed"]["value"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    out.sort_unstable();
    out
}

/// The one result named `name`.
fn named<'a>(items: &'a [Value], name: &str) -> &'a Value {
    let found: Vec<&Value> = items.iter().filter(|i| i["printed"]["name"] == name).collect();
    assert_eq!(found.len(), 1, "results named {name}: {items:?}");
    found[0]
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// The open review items about `doc` that `who` may decide.
async fn open_items(a: &App, who: &str, doc: Uuid) -> anyhow::Result<Vec<Value>> {
    let (status, body) = a.get(who, &format!("/review?document_id={doc}&limit=100")).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(body["items"].as_array().cloned().unwrap_or_default())
}

async fn source(a: &App, who: &str, src: &str) -> anyhow::Result<(StatusCode, Value)> {
    a.get(who, &format!("/sources/{src}?include_text=true")).await
}

/// The bytes of the stored file, as `who` downloads it.
async fn file(a: &App, who: &str, doc: Uuid) -> anyhow::Result<(StatusCode, Vec<u8>)> {
    let req = Request::get(format!("/documents/{doc}/file"))
        .header(header::COOKIE, a.cookie(who).await?)
        .body(axum::body::Body::empty())?;
    let (status, _, bytes) = a.send_raw(req).await?;
    Ok((status, bytes))
}

/// `get_source` of an agent of `who`'s that reaches `profile` only: `(is an error, the answer)`.
async fn agent_source(a: &App, who: &str, profile: &str, src: &str) -> anyhow::Result<(bool, Value)> {
    let mut c = a.conn().await?;
    let token = ownhealth_auth::tokens::create_token(
        &mut c,
        &ownhealth_auth::tokens::TokenIn {
            user_id: a.family.user(who),
            label: "synthetic-household-check",
            profile_ids: vec![a.family.profile(profile)],
            scopes: all_scopes().into_iter().collect(),
            default_profile: None,
            days: 1,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    drop(c);
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "get_source", "arguments": {"src_id": src},
                   "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                             "io.modelcontextprotocol/clientCapabilities": {}}}});
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {}", token.plaintext))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", "get_source")
        .body(axum::body::Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let v: Value = serde_json::from_slice(&bytes)?;
    let answer = v["result"]["structuredContent"].clone();
    anyhow::ensure!(answer.is_object(), "get_source gave no tool result: {v}");
    Ok((v["result"]["isError"].as_bool().unwrap_or(false), answer))
}

impl Household {
    /// Upload to the wrong profile, accept both rows, correct the glucose.
    async fn corrected() -> anyhow::Result<Household> {
        ownhealth_ingest_pdf::register();
        let a = app().await?;
        let pdf = report();
        let item = upload(&a, "alex", "alex", &pdf).await?;
        assert_eq!(item["duplicate"], json!(false), "{item}");
        let doc: Uuid = text(&item["document_id"]).parse()?;
        assert_eq!(import_queued(&a).await?, 1);
        assert_job_done(&a, "alex", &item["job_id"]).await?;

        // the page names somebody else, so nothing is stored before a person decides
        assert_eq!(results(&a, "alex", "alex").await?, Vec::<Value>::new());
        let rows: Vec<Value> = open_items(&a, "alex", doc)
            .await?
            .into_iter()
            .filter(|i| i["kind"] == "candidate_row")
            .collect();
        assert_eq!(rows.len(), 2, "{rows:?}");
        for row in &rows {
            let uri = format!("/review/{}/accept", text(&row["id"]));
            let (status, body) = a.post("alex", &uri, Some(json!({}))).await?;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let accepted = results(&a, "alex", "alex").await?;
        assert_eq!(printed(&accepted), [("Creatinina", "0,95"), ("Glucosa", PRINTED)]);
        let glucose = named(&accepted, "Glucosa");
        let printed_src = text(&glucose["src"]);
        let (status, seen) = source(&a, "alex", &printed_src).await?;
        assert_eq!(status, StatusCode::OK, "{seen}");
        assert_eq!(seen["document"]["id"], json!(doc), "{seen}");
        assert_eq!(seen["location"]["page"], json!(1), "{seen}");
        let printed_at = seen["location"].clone();

        let typed = json!({"name": "Glucosa", "value": CORRECTED, "unit": "mg/dL", "date": "2026-09-14",
                           "corrects": glucose["id"], "reason": REASON});
        let (status, body) = a
            .post("alex", "/profiles/alex/manual-observations", Some(typed))
            .await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["supersedes"], glucose["id"], "{body}");
        let corrected_src = text(&body["src"]);
        assert_ne!(corrected_src, printed_src);
        Ok(Household {
            a,
            pdf,
            doc,
            printed_src,
            printed_at,
            corrected_src,
        })
    }

    /// Alex moves the file to Lucía's profile. The import it queues has not run yet. Returns its job.
    async fn moved(&self) -> anyhow::Result<Value> {
        let (status, body) = self
            .a
            .post(
                "alex",
                &format!("/documents/{}/assign", self.doc),
                Some(json!({"profile": "lucia"})),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["profile"], "lucia", "{body}");
        Ok(body["job_id"].clone())
    }

    /// Every version of the file's results that `profile` holds, withdrawn ones too, read from the table.
    async fn versions(&self, profile: &str) -> anyhow::Result<Vec<Version>> {
        Ok(sqlx::query_as(
            "select printed_name, printed_value, status, status_reason from observation \
             where document_id = $1 and profile_id = $2 order by printed_name, printed_value",
        )
        .bind(self.doc)
        .bind(self.a.family.profile(profile))
        .fetch_all(&self.a.rt.pool)
        .await?)
    }
}

fn version(name: &str, value: &str, status: &str, why: Option<&str>) -> Version {
    (name.into(), value.into(), status.into(), why.map(String::from))
}

/// The same file sent again changes nothing: the correction stays the value shown, and both the page's
/// value and Alex's own entry stay on record.
#[tokio::test]
async fn an_unchanged_replay_keeps_the_correction() -> R {
    let h = Household::corrected().await?;
    let a = &h.a;
    let shown = results(a, "alex", "alex").await?;
    assert_eq!(printed(&shown), [("Creatinina", "0,95"), ("Glucosa", CORRECTED)]);
    assert_eq!(named(&shown, "Glucosa")["src"], json!(h.corrected_src));
    let (_, page) = source(a, "alex", &h.printed_src).await?;
    assert_eq!(page["facts"][0]["status"], "superseded", "{page}");
    assert_eq!(page["facts"][0]["status_reason"], json!(REASON), "{page}");
    let (status, entry) = source(a, "alex", &h.corrected_src).await?;
    assert_eq!(status, StatusCode::OK, "{entry}");
    assert_eq!(
        (&entry["kind"], &entry["status"]),
        (&json!("manual"), &json!("current"))
    );

    let again = upload(a, "alex", "alex", &h.pdf).await?;
    assert_eq!(again["duplicate"], json!(true), "{again}");
    assert_eq!(again["document_id"], json!(h.doc), "{again}");
    assert!(again["job_id"].is_null(), "an unchanged file was queued again: {again}");
    assert_eq!(import_queued(a).await?, 0);
    // a second run of the import finds the file read already
    let mut tx = a.rt.pool.begin().await?;
    let summary = ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, h.doc, false).await?;
    tx.commit().await?;
    assert_eq!((summary.accepted, summary.queued), (0, 0), "{}", summary.to_value());
    assert!(
        summary.reasons.contains_key("already_imported"),
        "{}",
        summary.to_value()
    );

    assert_eq!(results(a, "alex", "alex").await?, shown);
    assert_eq!(source(a, "alex", &h.printed_src).await?, (StatusCode::OK, page));
    assert_eq!(
        h.versions("alex").await?,
        [
            version("Creatinina", "0,95", "current", None),
            version("Glucosa", PRINTED, "superseded", Some(REASON)),
            version("Glucosa", CORRECTED, "current", None),
        ]
    );
    Ok(())
}

/// The move withdraws all Alex had from the file, his correction with it. Lucía gets what her page
/// prints, never the value Alex typed on his own profile, and a replay there adds nothing.
#[tokio::test]
async fn a_move_leaves_no_live_value_behind_and_reads_the_page_again() -> R {
    let h = Household::corrected().await?;
    let a = &h.a;
    let job = h.moved().await?;
    let left = [
        version("Creatinina", "0,95", "retracted", Some(MOVED)),
        version("Glucosa", PRINTED, "superseded", Some(REASON)),
        version("Glucosa", CORRECTED, "retracted", Some(MOVED)),
    ];
    // before the import runs again, the file's values are live on neither profile
    assert_eq!(h.versions("alex").await?, left);
    assert_eq!(results(a, "alex", "alex").await?, Vec::<Value>::new());
    assert_eq!(results(a, "alex", "lucia").await?, Vec::<Value>::new());
    assert_eq!(open_items(a, "alex", h.doc).await?, Vec::<Value>::new());

    assert_eq!(import_queued(a).await?, 1);
    assert_job_done(a, "alex", &job).await?;
    // the page names Lucía, so her rows need no decision
    let hers = results(a, "sam", "lucia").await?;
    assert_eq!(printed(&hers), [("Creatinina", "0,95"), ("Glucosa", PRINTED)]);
    let read_again = [
        version("Creatinina", "0,95", "current", None),
        version("Glucosa", PRINTED, "current", None),
    ];
    assert_eq!(h.versions("lucia").await?, read_again);
    assert_eq!(h.versions("alex").await?, left);
    assert_eq!(results(a, "alex", "alex").await?, Vec::<Value>::new());
    assert_eq!(open_items(a, "alex", h.doc).await?, Vec::<Value>::new());

    let again = upload(a, "sam", "lucia", &h.pdf).await?;
    assert_eq!(again["duplicate"], json!(true), "{again}");
    assert_eq!(again["document_id"], json!(h.doc), "{again}");
    import_queued(a).await?;
    assert_eq!(results(a, "sam", "lucia").await?, hers);
    assert_eq!(h.versions("lucia").await?, read_again);
    Ok(())
}

/// Who may open the evidence follows the file. Sam reads only a summary of Alex and is Lucía's guardian:
/// the page is closed to Sam before the move and open after it. Alex's old source of that page closes, as
/// if it had never been. His own entry stays readable to him: it leads to the page while he opens the file
/// on Lucía's profile, and it names neither the file nor his edit of its value once he does not.
#[tokio::test]
async fn provenance_follows_the_file_to_the_readers_of_its_new_profile() -> R {
    let h = Household::corrected().await?;
    let a = &h.a;
    for (what, uri) in [
        ("the page's source", format!("/sources/{}", h.printed_src)),
        ("the correction's source", format!("/sources/{}", h.corrected_src)),
        ("the document", format!("/documents/{}", h.doc)),
        ("the file", format!("/documents/{}/file", h.doc)),
    ] {
        let (status, body) = a.get("sam", &uri).await?;
        assert!(
            [StatusCode::FORBIDDEN, StatusCode::NOT_FOUND].contains(&status),
            "Sam opened {what} on Alex's profile: {status} {body}"
        );
    }
    let (refused, before) = agent_source(a, "alex", "alex", &h.printed_src).await?;
    assert!(!refused, "{before}");

    h.moved().await?;
    import_queued(a).await?;
    let missing = source(a, "alex", "src_neverexisted").await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(
        source(a, "alex", &h.printed_src).await?,
        missing,
        "Alex's old source tells of a file that left his profile"
    );
    assert_eq!(
        agent_source(a, "alex", "alex", &h.printed_src).await?,
        agent_source(a, "alex", "alex", "src_neverexisted").await?,
        "an agent of Alex's is told of a file that left his profile"
    );
    let own_entry = source(a, "alex", &h.corrected_src).await?;
    assert_eq!(own_entry.0, StatusCode::OK, "{}", own_entry.1);
    assert_eq!(own_entry.1["kind"], "manual", "{}", own_entry.1);
    assert!(own_entry.1["document"].is_null(), "{}", own_entry.1);
    assert!(own_entry.1["location"].is_null(), "{}", own_entry.1);
    // Alex is Lucía's guardian too, so his entry still leads to the page it corrects
    let page = &own_entry.1["printed"];
    assert_eq!(page["document"]["id"], json!(h.doc), "{}", own_entry.1);
    assert_eq!(page["location"], h.printed_at, "{}", own_entry.1);
    let edited_at = &own_entry.1["corrections"][0]["recorded_at"];
    assert!(edited_at.is_string(), "{}", own_entry.1);
    assert_eq!(
        own_entry.1["corrections"],
        json!([{
            "recorded_at": edited_at,
            "reason": REASON,
            "from": {"value": PRINTED, "unit": "mg/dL"},
            "to": {"value": CORRECTED, "unit": "mg/dL"},
        }]),
        "{}",
        own_entry.1
    );

    // both guardians open Lucía's value at the same place on the same page
    let hers = results(a, "sam", "lucia").await?;
    let her_src = text(&named(&hers, "Glucosa")["src"]);
    assert!(her_src != h.printed_src && her_src != h.corrected_src, "{her_src}");
    for who in ["sam", "alex"] {
        let (status, seen) = source(a, who, &her_src).await?;
        assert_eq!(status, StatusCode::OK, "{who}: {seen}");
        assert_eq!(seen["document"]["id"], json!(h.doc), "{who}: {seen}");
        assert_eq!(
            seen["document"]["profile_id"],
            json!(a.family.profile("lucia")),
            "{who}: {seen}"
        );
        assert_eq!(seen["location"], h.printed_at, "{who}: {seen}");
        assert!(text(&seen["text"]["text"]).contains("Glucosa"), "{who}: {seen}");
        assert!(file(a, who, h.doc).await? == (StatusCode::OK, h.pdf.clone()), "{who}");
    }
    let (refused, told) = agent_source(a, "sam", "lucia", &her_src).await?;
    assert!(!refused, "{told}");
    assert_eq!(told["data"]["src_id"], json!(her_src), "{told}");
    // Sam's reach on Alex's profile did not grow with the move
    let (status, body) = source(a, "sam", &h.corrected_src).await?;
    assert!(
        [StatusCode::FORBIDDEN, StatusCode::NOT_FOUND].contains(&status),
        "Sam opened the correction's source after the move: {status} {body}"
    );

    // Alex without a grant on Lucía: his own entry is all that is left to him
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("lucia"))
        .execute(&a.rt.pool)
        .await?;
    for src in [&her_src, &h.printed_src] {
        assert_eq!(source(a, "alex", src).await?, missing, "{src}");
    }
    let unknown = a.get("alex", &format!("/documents/{}", Uuid::nil())).await?;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND);
    assert_eq!(a.get("alex", &format!("/documents/{}", h.doc)).await?, unknown);
    assert_eq!(file(a, "alex", h.doc).await?.0, StatusCode::NOT_FOUND);
    let (status, left) = source(a, "alex", &h.corrected_src).await?;
    assert_eq!(status, StatusCode::OK, "{left}");
    let mut bare = own_entry.1;
    for key in ["printed", "corrections"] {
        assert!(
            bare.as_object_mut().and_then(|entry| entry.shift_remove(key)).is_some(),
            "{key}"
        );
    }
    assert_eq!(left, bare, "the entry changed in more than the way to the page");
    for gone in [h.doc.to_string(), h.printed_src.clone(), REASON.to_string()] {
        assert!(!left.to_string().contains(&gone), "{gone}: {left}");
    }
    Ok(())
}
