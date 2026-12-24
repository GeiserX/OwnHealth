//! An HLA gene has a row per tested marker, and a drug is tied to one marker of the gene. The drug check answers
//! with that one, whatever other markers the file holds. All data is made up.

use ownhealth_core::access::all_scopes;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic};
use ownhealth_rules::check_drug;
use serde_json::{Value, json};

type R = anyhow::Result<()>;

/// The marker CPIC ties to allopurinol.
const OWN: &str = "HLA-B*58:01";
/// Two markers of other drugs. The ids sort one before the row of `OWN` and one after it.
const OTHERS: [&str; 2] = ["HLA-B*57:01", "HLA-B*15:02"];

fn id(marker: &str) -> String {
    fact_id("hla", "HLA-B", marker)
}

fn hla(marker: &str, present: bool) -> Value {
    json!({
        "id": id(marker),
        "category": "hla",
        "gene": "HLA-B",
        "value": {
            "alleles": [],
            "marker": marker,
            "present": present,
            "call_state": if present { "alt" } else { "ref" },
        },
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "medium", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

/// The answer for allopurinol of an adult whose file holds `facts`, and the source of the row of `OWN`.
async fn allopurinol(facts: &[Value]) -> anyhow::Result<(Value, Option<String>)> {
    allopurinol_of(&[facts]).await
}

/// The same with one file for each list, imported in that order. The source is the one of a positive row.
async fn allopurinol_of(files: &[&[Value]]) -> anyhow::Result<(Value, Option<String>)> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    for (n, facts) in files.iter().enumerate() {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("HL-{n}"));
        doc["facts"] = json!(facts);
        let name = "genome-facts.json";
        synthetic::seed_genome(&mut c, &blobs, fam.household_id, alex, &doc, &[], name, None).await?;
    }
    let own = sqlx::query_scalar(
        "select src_id from genome_finding where fact_id = $1 and fact #>> '{value,present}' = 'true'",
    )
    .bind(id(OWN))
    .fetch_optional(&mut *c)
    .await?;
    let out = check_drug(&mut c, alex, "allopurinol", &all_scopes(), "en", None).await?;
    Ok((out, own))
}

/// The phenotype and the source of the HLA-B row in the answer.
fn answer(out: &Value) -> (Option<&str>, Option<&str>) {
    let row = out["pgx"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["gene"] == "HLA-B");
    (
        row.and_then(|r| r["phenotype"].as_str()),
        row.and_then(|r| r["src"].as_str()),
    )
}

#[tokio::test]
async fn a_normal_marker_of_another_drug_does_not_hide_a_positive_one() -> R {
    assert!(
        id(OTHERS[0]) < id(OWN) && id(OWN) < id(OTHERS[1]),
        "one row on each side"
    );
    let mut wrong = Vec::new();
    for other in OTHERS {
        let (out, own) = allopurinol(&[hla(OWN, true), hla(other, false)]).await?;
        assert!(own.is_some());
        if answer(&out).1 != own.as_deref() {
            wrong.push(format!("next to a normal {other}: {}", out["pgx"]));
        }
    }
    assert!(wrong.is_empty(), "the positive {OWN} does not answer: {wrong:#?}");
    Ok(())
}

#[tokio::test]
async fn a_positive_marker_brings_the_recommendation_for_it() -> R {
    let (out, own) = allopurinol(&[hla(OWN, true)]).await?;
    assert!(own.is_some());
    assert_eq!(answer(&out).1, own.as_deref(), "{}", out["pgx"]);
    let quotes: Vec<&str> = out["guidance"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| g["quote"].as_str())
        .collect();
    let snapshot = ownhealth_rules::cpic_snapshot()?;
    let positive: Vec<&str> = snapshot["recommendations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["lookupkey"]["HLA-B"] == "*58:01 positive")
        .filter_map(|r| r["drugrecommendation"].as_str())
        .collect();
    assert_eq!(positive.len(), 1, "CPIC has one text for a positive marker");
    assert_eq!(quotes, positive, "{out}");
    Ok(())
}

/// Two files read the same marker and disagree. The positive one answers, whatever its confidence and whichever
/// file came first, and the answer says that the files disagree.
#[tokio::test]
async fn two_files_that_disagree_on_a_marker_show_the_positive_and_say_so() -> R {
    let mut positive = hla(OWN, true);
    positive["confidence"]["level"] = json!("low");
    let mut normal = hla(OWN, false);
    normal["confidence"]["level"] = json!("high");
    let (positive, normal) = ([positive], [normal]);
    for files in [[&positive[..], &normal[..]], [&normal[..], &positive[..]]] {
        let (out, own) = allopurinol_of(&files).await?;
        assert!(own.is_some());
        assert_eq!(
            answer(&out),
            (Some("HLA-B*58:01 positive"), own.as_deref()),
            "{}",
            out["pgx"]
        );
        assert!(says_disagree(&out), "{}", out["limitations"]);
    }
    let (out, _) = allopurinol_of(&[&positive, &positive]).await?;
    assert!(!says_disagree(&out), "two files that agree: {}", out["limitations"]);
    let mut unread = hla(OWN, false);
    unread["value"]["call_state"] = json!("no_call");
    let (out, _) = allopurinol_of(&[&positive, &[unread]]).await?;
    assert_eq!(answer(&out).0, Some("HLA-B*58:01 positive"));
    assert!(
        !says_disagree(&out),
        "a marker that was not read: {}",
        out["limitations"]
    );
    Ok(())
}

fn says_disagree(out: &Value) -> bool {
    out["limitations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|l| l.contains("disagree on HLA-B*58:01"))
}

/// A marker that was not read is not known, never a negative.
#[tokio::test]
async fn a_marker_that_was_not_read_is_not_known() -> R {
    let mut unread = hla(OWN, false);
    unread["value"]["call_state"] = json!("no_call");
    let (out, _) = allopurinol(&[unread, hla(OTHERS[0], false)]).await?;
    assert_eq!(answer(&out), (None, None), "{}", out["pgx"]);
    assert_eq!(out["guidance"], json!([]));
    assert!(out["not_assessed"].to_string().contains(OWN), "{}", out["not_assessed"]);
    Ok(())
}

/// A low-confidence or unconfirmed negative HLA call quotes no CPIC text, a low-confidence positive still shows
/// with its text, a higher-confidence negative answers beside a low one, and any positive beside a low negative
/// keeps the disagreement note.
#[tokio::test]
async fn a_low_confidence_negative_does_not_reassure_and_a_positive_still_shows() -> R {
    let want = "HLA-B*58:01: this result comes from a low-confidence source and does not count as a negative result";
    for level in ["low", "unconfirmed"] {
        let mut neg = hla(OWN, false);
        neg["confidence"]["level"] = json!(level);
        let (out, _) = allopurinol(&[neg]).await?;
        assert_eq!(answer(&out), (None, None), "{level}: {}", out["pgx"]);
        assert_eq!(out["guidance"], json!([]), "{level}: {}", out["guidance"]);
        assert!(
            out["not_assessed"].to_string().contains(want),
            "{level}: {}",
            out["not_assessed"]
        );
    }
    let mut low_pos = hla(OWN, true);
    low_pos["confidence"]["level"] = json!("low");
    let (out, own) = allopurinol(std::slice::from_ref(&low_pos)).await?;
    assert_eq!(answer(&out), (Some("HLA-B*58:01 positive"), own.as_deref()));
    assert_eq!(out["pgx"][0]["confidence"], json!("low"));
    assert!(out["guidance"].as_array().is_some_and(|g| !g.is_empty()));

    let mut low_neg = hla(OWN, false);
    low_neg["confidence"]["level"] = json!("low");
    let med_neg = hla(OWN, false);
    let (low_neg_file, med_neg_file) = ([low_neg.clone()], [med_neg]);
    for files in [
        [&low_neg_file[..], &med_neg_file[..]],
        [&med_neg_file[..], &low_neg_file[..]],
    ] {
        let (out, _) = allopurinol_of(&files).await?;
        assert_eq!(answer(&out).0, Some("HLA-B*58:01 negative"), "{}", out["pgx"]);
        assert_eq!(out["pgx"][0]["confidence"], json!("medium"));
        assert_eq!(out["guidance"][0]["recommendation_id"], 8608485);
        assert!(!says_disagree(&out));
    }

    let (low_pos_file, low_neg_file) = ([low_pos], [low_neg]);
    for files in [
        [&low_pos_file[..], &low_neg_file[..]],
        [&low_neg_file[..], &low_pos_file[..]],
    ] {
        let (out, own) = allopurinol_of(&files).await?;
        assert_eq!(answer(&out), (Some("HLA-B*58:01 positive"), own.as_deref()));
        assert_eq!(out["pgx"][0]["confidence"], json!("low"));
        assert!(out["guidance"].as_array().is_some_and(|g| !g.is_empty()));
        assert!(says_disagree(&out), "{}", out["limitations"]);
    }
    Ok(())
}

/// Review 1: equivalent marker spellings (`B*58:01`, `hla-b*58:01`, `HLA-B*58:01:01`) normalize to
/// two fields before conflict detection and selection; a higher-resolution negative or one-field
/// marker (`B*58`) is not known, never negative.
#[tokio::test]
async fn review_1_marker_spelling_and_resolution() -> R {
    let neg = hla(OWN, false);
    for alt_spelling in ["HLA-B*58:01:01", "B*58:01", "hla-b*58:01"] {
        let pos = hla(alt_spelling, true);
        // same file, both row orders
        for facts in [vec![neg.clone(), pos.clone()], vec![pos.clone(), neg.clone()]] {
            let (out, _) = allopurinol(&facts).await?;
            assert_eq!(
                answer(&out).0,
                Some("HLA-B*58:01 positive"),
                "{alt_spelling}: {}",
                out["pgx"]
            );
            assert!(
                out["guidance"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|g| g["recommendation_id"] == 8608486),
                "{alt_spelling}: {}",
                out["guidance"]
            );
            assert!(says_disagree(&out), "{alt_spelling}: {}", out["limitations"]);
        }
        // two files, both import orders
        let (f_neg, f_pos) = ([neg.clone()], [pos]);
        for files in [[&f_neg[..], &f_pos[..]], [&f_pos[..], &f_neg[..]]] {
            let (out, _) = allopurinol_of(&files).await?;
            assert_eq!(
                answer(&out).0,
                Some("HLA-B*58:01 positive"),
                "{alt_spelling}: {}",
                out["pgx"]
            );
            assert!(
                out["guidance"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|g| g["recommendation_id"] == 8608486),
                "{alt_spelling}: {}",
                out["guidance"]
            );
            assert!(says_disagree(&out), "{alt_spelling}: {}", out["limitations"]);
        }
    }
    // higher-resolution negative does not exclude the two-field group; one-field or unparseable is not known
    for (marker, present) in [
        ("HLA-B*58:01:01", false),
        ("B*58", false),
        ("B*58", true),
        ("HLA-B*58:", false),
    ] {
        let (out, _) = allopurinol(&[hla(marker, present)]).await?;
        assert_eq!(answer(&out), (None, None), "{marker} {present}: {}", out["pgx"]);
        assert_eq!(out["guidance"], json!([]), "{marker} {present}: {}", out["guidance"]);
        assert!(
            out["not_assessed"].to_string().contains(OWN),
            "{marker} {present}: {}",
            out["not_assessed"]
        );
    }
    Ok(())
}

/// Review 2: CPIC rows chosen through `No Result` for an unknown HLA marker show only when another
/// gene is actionable, never when everything else is normal or negative.
#[tokio::test]
async fn review_2_no_result_rows_only_when_other_gene_is_actionable() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let mut a = hla("HLA-A*31:01", false);
    a["id"] = json!(fact_id("hla", "HLA-A", "HLA-A*31:01"));
    a["gene"] = json!("HLA-A");
    let mut b = hla("HLA-B*15:02", false);
    b["confidence"]["level"] = json!("low");
    let mut normal = cyp("ref");
    normal["value"] =
        json!({"diplotype":"*1/*1","phenotype":"Normal Metabolizer","activity_score":2.0,"call_state":"ref"});
    normal["confidence"]["level"] = json!("high");
    for (slug, facts) in [("alex", [&a, &b, &normal]), ("sam", [&normal, &b, &a])] {
        let pid = fam.profile(slug);
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("REV2-{slug}"));
        doc["facts"] = json!(facts);
        synthetic::seed_genome(
            &mut c,
            &blobs,
            fam.household_id,
            pid,
            &doc,
            &[],
            "genome-facts.json",
            None,
        )
        .await?;
        for drug in ["phenytoin", "carbamazepine"] {
            let out = check_drug(&mut c, pid, drug, &all_scopes(), "en", None).await?;
            assert_eq!(out["guidance"], json!([]), "{out}");
            assert!(out["not_assessed"].to_string().contains("HLA-B*15:02: this result"));
        }
    }
    Ok(())
}

/// Review 3: withheld rows (sensitive) are filtered out before dedupe, conflict detection and
/// guidance selection, so the answer is identical with and without the withheld row.
#[tokio::test]
async fn review_3_withheld_rows_do_not_suppress_or_leak_into_visible_answer() -> R {
    let mut visible_pos = hla(OWN, true);
    visible_pos["confidence"]["level"] = json!("low");
    let mut sensitive_neg = hla(OWN, false);
    sensitive_neg["confidence"]["level"] = json!("high");
    sensitive_neg["sensitivity"] = json!({"level": "sensitive"});
    sensitive_neg["drug_guidance"] = json!([{
        "drug": "allopurinol",
        "source": "DPWG",
        "level": "A",
        "recommendation": "Withheld DPWG text must never leak.",
    }]);

    let (baseline, _) = allopurinol(std::slice::from_ref(&visible_pos)).await?;
    let (f_vis, f_sens) = ([visible_pos], [sensitive_neg]);
    for files in [[&f_vis[..], &f_sens[..]], [&f_sens[..], &f_vis[..]]] {
        let (out, own) = allopurinol_of(&files).await?;
        assert_eq!(answer(&out), (Some("HLA-B*58:01 positive"), own.as_deref()));
        // Each import has its own source id. Verify it against the stored
        // positive above, then compare every field using that id.
        let mut expected = baseline.clone();
        expected["pgx"][0]["src"] = json!(own);
        expected["guidance"][0]["based_on"] = json!([own]);
        assert_eq!(out, expected);
    }
    Ok(())
}

/// Review 4: an unread row (`no_call`) with higher confidence ranks behind a real call in both
/// import orders.
#[tokio::test]
async fn review_4_unread_row_ranks_behind_real_call() -> R {
    let mut low_pos = hla(OWN, true);
    low_pos["confidence"]["level"] = json!("low");
    let mut med_unread = hla(OWN, false);
    med_unread["confidence"]["level"] = json!("medium");
    med_unread["value"]["call_state"] = json!("no_call");
    med_unread["drug_guidance"] =
        json!([{"drug":"allopurinol","source":"DPWG","level":"A","recommendation":"Unread text"}]);
    let (f_pos, f_unread) = ([low_pos], [med_unread]);
    for files in [[&f_pos[..], &f_unread[..]], [&f_unread[..], &f_pos[..]]] {
        let (out, own) = allopurinol_of(&files).await?;
        assert_eq!(answer(&out), (Some("HLA-B*58:01 positive"), own.as_deref()));
        assert_eq!(out["guidance"][0]["recommendation_id"], 8608486);
        assert!(!out.to_string().contains("Unread text"));
        assert!(!says_disagree(&out), "{}", out["limitations"]);
    }
    Ok(())
}

/// Import the invalid JSON as received. With no cited variants or diplotype
/// the column is NULL. Neither the import nor the reader can use that as ref.
#[tokio::test]
async fn review_5_unrecognized_call_state_is_never_negative() -> R {
    for state in [json!("unknown"), json!(42), Value::Null] {
        let mut bad = hla(OWN, false);
        bad["value"]["call_state"] = state;
        assert_eq!(ownhealth_genome::ingest::finding_call_state(&bad), None);
        let (out, _) = allopurinol(&[bad]).await?;
        assert_eq!(answer(&out), (None, None), "{out}");
        assert_eq!(out["guidance"], json!([]), "{out}");
        assert!(out["not_assessed"].to_string().contains(OWN));
    }
    Ok(())
}

/// Review 6: a `category: pgx` row for an HLA gene takes part in selection and conflict detection
/// like `category: hla` and cannot hide a positive HLA row in either row or import order.
#[tokio::test]
async fn review_6_pgx_category_hla_row_cannot_hide_positive_hla_row() -> R {
    let mut pgx_neg = hla(OWN, false);
    pgx_neg["id"] = json!(fact_id("pgx", "HLA-B", "HLA-B"));
    pgx_neg["category"] = json!("pgx");
    let hla_pos = hla(OWN, true);
    for facts in [
        vec![pgx_neg.clone(), hla_pos.clone()],
        vec![hla_pos.clone(), pgx_neg.clone()],
    ] {
        let (out, _) = allopurinol(&facts).await?;
        assert_eq!(answer(&out).0, Some("HLA-B*58:01 positive"), "{}", out["pgx"]);
        assert!(
            out["guidance"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|g| g["recommendation_id"] == 8608486),
            "{}",
            out["guidance"]
        );
        assert!(says_disagree(&out), "{}", out["limitations"]);
    }
    let (f_pgx, f_hla) = ([pgx_neg], [hla_pos]);
    for files in [[&f_pgx[..], &f_hla[..]], [&f_hla[..], &f_pgx[..]]] {
        let (out, _) = allopurinol_of(&files).await?;
        assert_eq!(answer(&out).0, Some("HLA-B*58:01 positive"), "{}", out["pgx"]);
        assert!(says_disagree(&out), "{}", out["limitations"]);
    }
    Ok(())
}

/// Real HTTP route (`GET /api/profiles/alex/drug-check`) compared directly with the MCP agent tool
/// (`POST /mcp` `tools/call` `check_drug`).
#[tokio::test]
async fn http_route_and_agent_tool_agree_on_hla_drug_check() -> R {
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use ownhealth_auth::tokens::{TokenIn, create_token};
    use ownhealth_core::Runtime;
    use tower::ServiceExt;

    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let mut settings = db.settings(dir.path())?;
    settings.dev_auth = true;
    let rt = Runtime::with_pool(settings, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    let mut low_neg = hla(OWN, false);
    low_neg["confidence"]["level"] = json!("low");
    let mut low_pos = hla("HLA-B*57:01", true);
    low_pos["confidence"]["level"] = json!("low");
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("HTTP-MCP");
    doc["facts"] = json!([low_neg, low_pos]);
    synthetic::seed_genome(
        &mut c,
        &rt.blobs,
        fam.household_id,
        alex,
        &doc,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    let tok = create_token(
        &mut c,
        &TokenIn {
            user_id: fam.user("alex"),
            label: "hla-parity",
            profile_ids: vec![alex],
            scopes: all_scopes().into_iter().collect(),
            default_profile: None,
            days: 90,
            identity_mode: "full",
            lang: "en",
            units: "as_reported",
        },
    )
    .await?
    .plaintext;
    drop(c);

    let api = Router::new()
        .nest("/api", ownhealth_api::router())
        .with_state(rt.clone());
    for drug in ["allopurinol", "abacavir"] {
        let http_res = api
            .clone()
            .oneshot(Request::get(format!("/api/profiles/alex/drug-check?drug={drug}&lang=en")).body(Body::empty())?)
            .await?;
        assert_eq!(http_res.status(), StatusCode::OK);
        let http_body: Value = serde_json::from_slice(&to_bytes(http_res.into_body(), 1 << 24).await?)?;

        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "check_drug",
                "arguments": {"profile": "alex", "drug": drug},
                "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {},
                          "io.modelcontextprotocol/clientInfo": {"name": "ownhealth-tests", "version": "1"}},
            }
        });
        let mcp_req = Request::post("/mcp")
            .header("host", "127.0.0.1:8080")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", "check_drug")
            .body(Body::from(call.to_string()))?;
        let mcp_res = ownhealth_mcp::router(rt.clone()).oneshot(mcp_req).await?;
        assert_eq!(mcp_res.status(), StatusCode::OK);
        let mcp_raw: Value = serde_json::from_slice(&to_bytes(mcp_res.into_body(), 1 << 24).await?)?;
        let env = &mcp_raw["result"]["structuredContent"];
        assert!(env["data"].is_object(), "{mcp_raw}");
        assert_eq!(env["data"]["pgx"], http_body["pgx"], "{drug}");
        assert_eq!(env["data"]["guidance"], http_body["guidance"], "{drug}");
        for part in ["not_assessed", "limitations"] {
            let told = env[part].as_array().cloned().unwrap_or_default();
            for line in http_body[part].as_array().into_iter().flatten() {
                assert!(told.contains(line), "{drug} {part}: {line} not in {told:?}");
            }
        }
    }
    Ok(())
}

fn pgx(marker: &str, present: bool) -> Value {
    let mut row = hla(marker, present);
    row["id"] = json!(fact_id("pgx", "HLA-B", "HLA-B"));
    row["category"] = json!("pgx");
    row
}

fn cyp(state: &str) -> Value {
    json!({
        "id": fact_id("pgx", "CYP2C9", "CYP2C9"), "category":"pgx", "gene":"CYP2C9",
        "value":{"phenotype":"Poor Metabolizer", "activity_score":0.5, "call_state":state},
        "summary":"Synthetic.", "evidence":{"level":"E1","native":"synthetic"},
        "confidence":{"level":"medium","basis":"synthetic"}, "sensitivity":{"level":"normal"}
    })
}

async fn seed(
    c: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    fam: &ownhealth_core::demo::Family,
    slug: &str,
    sample: &str,
    fact: &Value,
) -> R {
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!(format!("{slug}-{sample}"));
    doc["facts"] = json!([fact]);
    synthetic::seed_genome(
        c,
        blobs,
        fam.household_id,
        fam.profile(slug),
        &doc,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn bare_positive_with_a_stored_call_in_both_import_orders() -> R {
    let negative = hla(OWN, false);
    let mut failures = Vec::new();
    for state in ["ref", "alt"] {
        let mut other = hla(OTHERS[0], true);
        other["value"] = json!({"marker":OTHERS[0],"phenotype":"POSITIVE"});
        if state == "ref" {
            other["value"]["present"] = json!(true);
        }
        other["variants"] =
            json!([{"chrom":"chr6","pos":31000001,"ref":"A","alt":"C","genotype":{"call_state":state}}]);
        assert_eq!(ownhealth_genome::ingest::finding_call_state(&other), Some(state));
        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let blobs = BlobStore::new(dir.path())?;
        let mut c = db.pool.acquire().await?;
        let fam = create_rivera_family(&mut c, "Rivera").await?;
        for (slug, files) in [("alex", [&negative, &other]), ("sam", [&other, &negative])] {
            for (sample, fact) in ["BARE-1", "BARE-2"].into_iter().zip(files) {
                seed(&mut c, &blobs, &fam, slug, sample, fact).await?;
            }
            let out = check_drug(&mut c, fam.profile(slug), "allopurinol", &all_scopes(), "en", None).await?;
            let ok = if state == "ref" {
                out["pgx"] == json!([]) && out["guidance"] == json!([]) && out["not_assessed"].to_string().contains(OWN)
            } else {
                let own = check_drug(&mut c, fam.profile(slug), "abacavir", &all_scopes(), "en", None).await?;
                assert_eq!(own["guidance"][0]["recommendation_id"], 8608484, "{own}");
                out["guidance"][0]["recommendation_id"] == 8608485
            };
            if !ok {
                failures.push(format!(
                    "{slug} {state} got {}",
                    out["guidance"][0]["recommendation_id"]
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
    Ok(())
}

#[tokio::test]
async fn review_different_markers_with_the_same_pgx_id_both_answer() -> R {
    let mut low = pgx(OWN, true);
    low["confidence"]["level"] = json!("low");
    let mut high = pgx("HLA-B*57:01", true);
    high["confidence"]["level"] = json!("high");
    high["drug_guidance"] =
        json!([{"drug":"allopurinol","source":"DPWG","level":"A","recommendation":"Different marker"}]);
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    for (slug, files) in [("alex", [&low, &high]), ("sam", [&high, &low])] {
        for (sample, fact) in ["PG-1", "PG-2"].into_iter().zip(files) {
            seed(&mut c, &blobs, &fam, slug, sample, fact).await?;
        }
        for (drug, level, id) in [("allopurinol", "low", 8608486), ("abacavir", "high", 8608484)] {
            let out = check_drug(&mut c, fam.profile(slug), drug, &all_scopes(), "en", None).await?;
            assert_eq!(out["guidance"][0]["recommendation_id"], id, "{out}");
            assert_eq!(out["pgx"][0]["confidence"], level);
            assert!(!out.to_string().contains("Different marker"));
            assert_eq!(out["guidance"][0]["based_on"], json!([out["pgx"][0]["src"]]));
        }
    }
    Ok(())
}

#[tokio::test]
async fn review_unusable_high_confidence_calls_never_replace_a_positive() -> R {
    for name in ["HLA-B*58:01:01", OWN] {
        let mut low = hla(name, true);
        low["confidence"]["level"] = json!("low");
        let mut high = hla(name, false);
        high["confidence"]["level"] = json!("high");
        if name == OWN {
            high["variants"] =
                json!([{"chrom":"chr6","pos":31000001,"ref":"A","alt":"C","genotype":{"call_state":"ref"}}]);
            high["value"]["call_state"] = json!("unknown");
            assert_eq!(ownhealth_genome::ingest::finding_call_state(&high), Some("ref"));
        }
        for (first, second) in [(&low, &high), (&high, &low)] {
            let (out, _) = allopurinol_of(&[std::slice::from_ref(first), std::slice::from_ref(second)]).await?;
            assert_eq!(out["guidance"][0]["recommendation_id"], 8608486, "{out}");
            assert_eq!(out["pgx"][0]["confidence"], "low");
            assert!(!says_disagree(&out));
        }
    }
    Ok(())
}

#[tokio::test]
async fn review_unread_and_missing_cyp2c9_are_no_result() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    for (slug, first, second) in [
        ("alex", cyp("no_call"), hla("HLA-B*15:02", false)),
        ("sam", hla("HLA-B*15:02", false), cyp("no_call")),
    ] {
        for (sample, fact) in [("CP-1", first), ("CP-2", second)] {
            seed(&mut c, &blobs, &fam, slug, sample, &fact).await?;
            let out = check_drug(&mut c, fam.profile(slug), "phenytoin", &all_scopes(), "en", None).await?;
            assert!(out["not_assessed"].to_string().contains("CYP2C9: no genome finding"));
            if slug == "alex" && sample == "CP-1" {
                assert_eq!(out["guidance"], json!([]));
            } else {
                assert_eq!(out["guidance"][0]["recommendation_id"], 8610074, "{out}");
                assert_eq!(out["guidance"][1]["recommendation_id"], 8610094);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn review_only_visible_read_results_supply_guidance() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    for (slug, drug, call) in [
        ("alex", "allopurinol", hla(OWN, true)),
        ("lucia", "phenytoin", cyp("alt")),
    ] {
        let pid = fam.profile(slug);
        let mut unread = call.clone();
        unread["confidence"]["level"] = json!("low");
        unread["value"]["call_state"] = json!("no_call");
        unread["drug_guidance"] = json!([{"drug":drug,"source":"DPWG","level":"A","recommendation":"Excluded text"}]);
        let mut sensitive = call.clone();
        sensitive["confidence"]["level"] = json!("low");
        sensitive["sensitivity"]["level"] = json!(if slug == "lucia" { "adult_onset" } else { "sensitive" });
        sensitive["drug_guidance"] = unread["drug_guidance"].clone();
        seed(&mut c, &blobs, &fam, slug, "VIS", &call).await?;
        let baseline = check_drug(&mut c, pid, drug, &all_scopes(), "en", None).await?;
        assert!(baseline["guidance"][0]["recommendation_id"].is_number());
        for (sample, fact) in [("UNREAD", unread), ("LOCKED", sensitive)] {
            seed(&mut c, &blobs, &fam, slug, sample, &fact).await?;
            let out = check_drug(&mut c, pid, drug, &all_scopes(), "en", None).await?;
            assert_eq!(out, baseline);
            let listing = ownhealth_genome::list_findings(
                &mut c,
                pid,
                &ownhealth_genome::Gate::new(false, slug == "lucia"),
                &Default::default(),
            )
            .await?;
            assert_eq!(listing["findings"][0]["drug_guidance"], json!([]), "{listing}");
            assert!(!listing.to_string().contains("Excluded text"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn review_withdrawn_spelling_leaves_no_trace() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let pid = fam.profile("alex");
    seed(&mut c, &blobs, &fam, "alex", "VIS", &hla(OWN, true)).await?;
    let before = check_drug(&mut c, pid, "allopurinol", &all_scopes(), "en", None).await?;
    seed(&mut c, &blobs, &fam, "alex", "OTHER", &hla("B*58:01", false)).await?;
    assert!(says_disagree(
        &check_drug(&mut c, pid, "allopurinol", &all_scopes(), "en", None).await?
    ));
    ownhealth_genome::withdrawal::withdraw(&mut c, pid, &id("B*58:01"), "Synthetic correction", None).await?;
    assert_eq!(
        check_drug(&mut c, pid, "allopurinol", &all_scopes(), "en", None).await?,
        before
    );
    Ok(())
}

#[tokio::test]
async fn scope_stored_cyp2c9_call_survives_embedded_null() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let mut poor = cyp("alt");
    poor["value"]["diplotype"] = json!("*3/*3");
    poor["value"]["call_state"] = Value::Null;
    assert_eq!(ownhealth_genome::ingest::finding_call_state(&poor), Some("alt"));
    let b = hla("HLA-B*15:02", false);
    for (slug, facts) in [("alex", [&poor, &b]), ("sam", [&b, &poor])] {
        for (sample, fact) in ["CY-1", "CY-2"].into_iter().zip(facts) {
            seed(&mut c, &blobs, &fam, slug, sample, fact).await?;
        }
        let out = check_drug(&mut c, fam.profile(slug), "phenytoin", &all_scopes(), "en", None).await?;
        assert_eq!(out["guidance"][0]["recommendation_id"], 8610059, "{out}");
        assert_eq!(out["guidance"][1]["recommendation_id"], 8610079);
    }
    Ok(())
}

#[tokio::test]
async fn scope_non_hla_hidden_winner_stays_hidden_in_the_drug_check() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let normal = cyp("alt");
    let mut hidden = normal.clone();
    hidden["confidence"]["level"] = json!("high");
    hidden["sensitivity"]["level"] = json!("sensitive");
    for (slug, facts) in [("alex", [&normal, &hidden]), ("sam", [&hidden, &normal])] {
        for (sample, fact) in ["PGX-1", "PGX-2"].into_iter().zip(facts) {
            seed(&mut c, &blobs, &fam, slug, sample, fact).await?;
        }
        let out = check_drug(&mut c, fam.profile(slug), "phenytoin", &all_scopes(), "en", None).await?;
        assert_eq!(out["pgx"], json!([]));
        assert_eq!(out["guidance"], json!([]));
    }
    Ok(())
}

#[tokio::test]
async fn scope_diplotype_alt_does_not_turn_present_false_into_a_positive() -> R {
    let mut negative = hla(OWN, false);
    negative["value"] = json!({"marker": OWN, "present":false, "diplotype":"B*07:02/B*08:01"});
    assert_eq!(ownhealth_genome::ingest::finding_call_state(&negative), Some("alt"));
    let (out, _) = allopurinol(&[negative]).await?;
    assert_eq!(out["pgx"], json!([]));
    assert_eq!(out["guidance"], json!([]));
    assert!(out["not_assessed"].to_string().contains(OWN));
    Ok(())
}

#[tokio::test]
async fn scope_stored_cyp2d6_call_survives_embedded_null() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let mut poor = cyp("alt");
    poor["id"] = json!(fact_id("pgx", "CYP2D6", "CYP2D6"));
    poor["gene"] = json!("CYP2D6");
    poor["value"] = json!({"diplotype":"*4/*4","phenotype":"Poor Metabolizer","activity_score":0.0,"call_state":null});
    assert_eq!(ownhealth_genome::ingest::finding_call_state(&poor), Some("alt"));
    seed(&mut c, &blobs, &fam, "alex", "D6", &poor).await?;
    let out = check_drug(&mut c, fam.profile("alex"), "codeine", &all_scopes(), "en", None).await?;
    assert_eq!(out["guidance"][0]["recommendation_id"], 8609199, "{out}");
    Ok(())
}

#[tokio::test]
async fn a_hidden_positive_does_not_change_a_visible_negative_or_its_warning() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let mut hidden = hla(OWN, true);
    hidden["sensitivity"]["level"] = json!("sensitive");
    let pid = fam.profile("alex");
    seed(&mut c, &blobs, &fam, "alex", "NEG", &hla(OWN, false)).await?;
    let before = check_drug(&mut c, pid, "allopurinol", &all_scopes(), "en", None).await?;
    assert!(
        before["limitations"]
            .to_string()
            .contains("marked as sensitive, even when they are shown elsewhere")
    );
    assert_eq!(before["guidance"][0]["recommendation_id"], 8608485);
    seed(&mut c, &blobs, &fam, "alex", "HIDDEN", &hidden).await?;
    let after = check_drug(&mut c, pid, "allopurinol", &all_scopes(), "en", None).await?;
    assert_eq!(before, after);
    Ok(())
}

/// The texts that the answer quotes from the genome files.
fn file_texts(out: &Value) -> Vec<&str> {
    out["guidance"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| g["source"] == "DPWG")
        .filter_map(|g| g["quote"]["text"].as_str())
        .collect()
}

fn with_text(mut fact: Value, confidence: &str, phenotype: Option<&str>, text: &str) -> Value {
    fact["confidence"]["level"] = json!(confidence);
    let mut entry = json!({"drug":"allopurinol","source":"DPWG","level":"A","recommendation":text});
    if let Some(p) = phenotype {
        entry["phenotype"] = json!(p);
    }
    fact["drug_guidance"] = json!([entry]);
    fact
}

/// Two files agree on the marker: the higher confidence answers, and the text comes from the file with the newest
/// CPIC version. A hidden row, another result, a file without a text for the drug and a text for another result
/// change nothing.
#[tokio::test]
async fn the_newest_matching_text_is_quoted_whichever_file_answers() -> R {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let old = (with_text(hla(OWN, true), "high", None, "Older text"), "2026-09");
    let new = (with_text(hla(OWN, true), "medium", None, "Newer text"), "2026-12");
    let mut hidden = with_text(hla(OWN, true), "medium", None, "Hidden text");
    hidden["sensitivity"]["level"] = json!("sensitive");
    let later = [
        (hidden, "2027-01"),
        (with_text(hla(OWN, false), "medium", None, "Negative text"), "2027-02"),
        (hla(OWN, true), "2027-03"),
        (
            with_text(hla(OWN, true), "medium", Some("HLA-B*58:01 negative"), "Misplaced text"),
            "2027-04",
        ),
    ];
    for (slug, first) in [("alex", [&old, &new]), ("sam", [&new, &old])] {
        for (n, (fact, version)) in first.into_iter().chain(&later).enumerate() {
            let mut doc = synthetic::sam_facts();
            doc["subject"]["sample_id"] = json!(format!("{slug}-NEWEST-{n}"));
            doc["provenance"]["db_versions"]["cpic"] = json!(version);
            doc["facts"] = json!([fact]);
            let name = "genome-facts.json";
            let pid = fam.profile(slug);
            synthetic::seed_genome(&mut c, &blobs, fam.household_id, pid, &doc, &[], name, None).await?;
            if n == 0 {
                continue;
            }
            let out = check_drug(&mut c, pid, "allopurinol", &all_scopes(), "en", None).await?;
            assert_eq!(out["pgx"][0]["confidence"], "high", "{slug} {version}: {}", out["pgx"]);
            assert_eq!(
                file_texts(&out),
                ["Newer text"],
                "{slug} {version}: {}",
                out["guidance"]
            );
        }
    }
    Ok(())
}

/// A bare "Positive" or "Negative" in an entry speaks of the marker of its own fact. An entry for the opposite
/// result or for another marker is not quoted.
#[tokio::test]
async fn a_bare_result_in_the_files_text_counts_for_its_own_marker() -> R {
    for (present, own, opposite) in [(true, "Positive", "Negative"), (false, "Negative", "Positive")] {
        let mut fact = with_text(hla(OWN, present), "medium", Some(own), "Own text");
        fact["value"]["phenotype"] = json!(own);
        let mut others = Vec::new();
        for phenotype in [opposite.to_string(), format!("HLA-B*57:01 {}", own.to_lowercase())] {
            let mut entry = fact["drug_guidance"][0].clone();
            entry["phenotype"] = json!(phenotype);
            entry["recommendation"] = json!("Other text");
            others.push(entry);
        }
        let mut wrong = fact.clone();
        wrong["drug_guidance"] = json!(others);
        if let Some(all) = fact["drug_guidance"].as_array_mut() {
            all.extend(others);
        }
        let (out, _) = allopurinol(&[fact]).await?;
        assert_eq!(file_texts(&out), ["Own text"], "{own}: {}", out["guidance"]);
        assert!(
            !out["not_assessed"].to_string().contains("DPWG"),
            "{own}: {}",
            out["not_assessed"]
        );
        let (out, _) = allopurinol(&[wrong]).await?;
        assert!(file_texts(&out).is_empty(), "{own}: {}", out["guidance"]);
    }
    Ok(())
}

/// The CYP2D6 result of a file. Unlike an HLA row, it is merged with the same finding of another file.
fn cyp2d6() -> Value {
    json!({
        "id": fact_id("pgx", "CYP2D6", "CYP2D6"), "category":"pgx", "gene":"CYP2D6",
        "value":{"diplotype":"*4/*4", "phenotype":"Poor Metabolizer", "activity_score":0.0, "call_state":"alt"},
        "summary":"Synthetic.", "evidence":{"level":"E1","native":"synthetic"},
        "confidence":{"level":"medium","basis":"synthetic"}, "sensitivity":{"level":"normal"}
    })
}

/// One file of a test: its only finding, and the version of its guideline data.
fn text_file(fact: &Value, drug: &str, confidence: &str, text: &str, version: &str) -> Value {
    let mut doc = synthetic::sam_facts();
    let mut fact = with_text(fact.clone(), confidence, None, text);
    fact["drug_guidance"][0]["drug"] = json!(drug);
    doc["subject"]["sample_id"] = json!(format!("TEXT-{version}"));
    doc["provenance"]["db_versions"]["cpic"] = json!(version);
    doc["facts"] = json!([fact]);
    doc
}

/// A household with a server, to ask for a drug over HTTP and with the agent tool.
struct Asked {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: ownhealth_core::Runtime,
    fam: ownhealth_core::demo::Family,
    token: String,
}

impl Asked {
    async fn new() -> anyhow::Result<Self> {
        use ownhealth_auth::tokens::{TokenIn, create_token};
        let db = TestDb::new().await?;
        let dir = tempfile::tempdir()?;
        let mut settings = db.settings(dir.path())?;
        settings.dev_auth = true;
        let rt = ownhealth_core::Runtime::with_pool(settings, db.pool.clone())?;
        let mut c = db.pool.acquire().await?;
        let fam = create_rivera_family(&mut c, "Rivera").await?;
        let token = TokenIn {
            user_id: fam.user("alex"),
            label: "text-source",
            profile_ids: vec![fam.profile("alex")],
            scopes: all_scopes().into_iter().collect(),
            default_profile: None,
            days: 90,
            identity_mode: "full",
            lang: "en",
            units: "as_reported",
        };
        let token = create_token(&mut c, &token).await?.plaintext;
        Ok(Self {
            db,
            _dir: dir,
            rt,
            fam,
            token,
        })
    }

    /// Import a file and give the source of its only finding, which is the one that an answer names.
    async fn seed(&self, doc: &Value) -> anyhow::Result<String> {
        let mut c = self.db.pool.acquire().await?;
        let (home, pid) = (self.fam.household_id, self.fam.profile("alex"));
        let name = "genome-facts.json";
        let (id, _) = synthetic::seed_genome(&mut c, &self.rt.blobs, home, pid, doc, &[], name, None).await?;
        let src = "select f.src_id from genome_finding f join genome_dataset d on d.id = f.dataset_id \
                   where d.document_id = $1";
        Ok(sqlx::query_scalar(src).bind(id).fetch_one(&mut *c).await?)
    }

    /// The answer of a page's request.
    async fn page(&self, uri: &str) -> anyhow::Result<Value> {
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        let api = axum::Router::new()
            .nest("/api", ownhealth_api::router())
            .with_state(self.rt.clone());
        let res = api.oneshot(Request::get(uri).body(Body::empty())?).await?;
        assert_eq!(res.status(), StatusCode::OK);
        Ok(serde_json::from_slice(&to_bytes(res.into_body(), 1 << 24).await?)?)
    }

    /// The answer of an agent tool.
    async fn agent(&self, tool: &str, args: Value) -> anyhow::Result<Value> {
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode, header};
        use tower::ServiceExt;
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": args,
                "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {},
                          "io.modelcontextprotocol/clientInfo": {"name": "ownhealth-tests", "version": "1"}},
            }
        });
        let req = Request::post("/mcp")
            .header("host", "127.0.0.1:8080")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", tool)
            .body(Body::from(call.to_string()))?;
        let res = ownhealth_mcp::router(self.rt.clone()).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK);
        let raw: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 24).await?)?;
        let env = raw["result"]["structuredContent"].clone();
        assert!(env["data"].is_object(), "{raw}");
        Ok(env)
    }

    /// The sources that the newest audit entry of a request or a tool names.
    async fn audited(&self, tool: &str) -> anyhow::Result<Vec<String>> {
        let last = "select coalesce(src_ids, '{}') from audit_event where tool = $1 order by id desc limit 1";
        Ok(sqlx::query_scalar(last).bind(tool).fetch_one(&self.db.pool).await?)
    }

    /// The answer over HTTP, after a check that the agent tool gives the same results and texts, and the sources
    /// that the audit entry of each names.
    async fn ask(&self, drug: &str) -> anyhow::Result<(Value, [Vec<String>; 2])> {
        let page = self
            .page(&format!("/api/profiles/alex/drug-check?drug={drug}&lang=en"))
            .await?;
        let env = self
            .agent("check_drug", json!({"profile": "alex", "drug": drug}))
            .await?;
        assert_eq!(env["data"]["pgx"], page["pgx"]);
        assert_eq!(env["data"]["guidance"], page["guidance"]);
        let audits = [
            self.audited("GET /api/profiles/{p}/drug-check").await?,
            self.audited("check_drug").await?,
        ];
        Ok((page, audits))
    }

    /// The one finding of the list over HTTP, after a check that the agent tool names the same sources and gives
    /// the same guidance, in both of its views. With it come the full answers, and the sources that the audit
    /// entry of each names.
    async fn listed(&self) -> anyhow::Result<(Value, Vec<(String, Vec<String>)>)> {
        let page = self.page("/api/profiles/alex/genome").await?;
        assert_eq!(page["findings"].as_array().map(Vec::len), Some(1), "{page}");
        let found = page["findings"][0].clone();
        let mut told = vec![(page.to_string(), self.audited("GET /api/profiles/{p}/genome").await?)];
        for detail in ["summary", "full"] {
            let env = self
                .agent("get_genome_findings", json!({"profile": "alex", "detail": detail}))
                .await?;
            let agent = &env["data"]["findings"][0];
            for key in ["src", "guidance_src", "drugs"] {
                assert_eq!(agent.get(key), found.get(key), "{detail} {key}: {env}");
            }
            if detail == "full" {
                assert_eq!(agent["drug_guidance"], found["drug_guidance"], "{env}");
            }
            told.push((env.to_string(), self.audited("get_genome_findings").await?));
        }
        Ok((found, told))
    }
}

/// What the answer quotes from the files: each text and the sources it names.
fn file_quotes(out: &Value) -> Vec<(&str, Value)> {
    out["guidance"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| g["source"] == "DPWG")
        .filter_map(|g| Some((g["quote"]["text"].as_str()?, g["based_on"].clone())))
        .collect()
}

/// One file gives the result and another the text. The result keeps its source, the text names both, and both
/// audit entries list them. A text of the result's own file names that file only.
#[tokio::test]
async fn a_text_from_another_file_names_that_file() -> R {
    let cases = [
        ("allopurinol", "HLA-B", hla(OWN, true), hla(OWN, true)),
        ("allopurinol", "HLA-B", hla(OWN, true), pgx(OWN, true)),
        ("codeine", "CYP2D6", cyp2d6(), cyp2d6()),
    ];
    for (drug, gene, one, two) in cases {
        for own_is_newer in [false, true] {
            let version = if own_is_newer { "2027-06" } else { "2026-09" };
            let result = text_file(&one, drug, "high", "Text of the result", version);
            let other = text_file(&two, drug, "medium", "Text of the other", "2026-12");
            for result_first in [true, false] {
                let e = Asked::new().await?;
                let (a, b) = if result_first {
                    let a = e.seed(&result).await?;
                    (a, e.seed(&other).await?)
                } else {
                    let b = e.seed(&other).await?;
                    (e.seed(&result).await?, b)
                };
                assert_ne!(a, b);
                let (out, audits) = e.ask(drug).await?;
                let what = format!("{drug} {} {own_is_newer} {result_first}: {out}", two["category"]);
                let row = out["pgx"].as_array().into_iter().flatten().find(|p| p["gene"] == gene);
                assert_eq!(row.map(|r| &r["src"]), Some(&json!(a)), "{what}");
                let want = if own_is_newer {
                    ("Text of the result", json!([a]))
                } else {
                    ("Text of the other", json!([a, b]))
                };
                assert_eq!(file_quotes(&out), [want], "{what}");
                for srcs in &audits {
                    assert!(srcs.contains(&a), "{srcs:?} {what}");
                    assert_eq!(srcs.contains(&b), !own_is_newer, "{srcs:?} {what}");
                }
            }
        }
    }
    Ok(())
}

/// A file that the reader may not see lends no text and is named nowhere.
#[tokio::test]
async fn a_hidden_file_lends_no_text_and_is_not_named() -> R {
    for (drug, fact) in [("allopurinol", hla(OWN, true)), ("codeine", cyp2d6())] {
        let mut hidden = text_file(&fact, drug, "medium", "Hidden text", "2026-12");
        hidden["facts"][0]["sensitivity"]["level"] = json!("sensitive");
        let shown = text_file(&fact, drug, "high", "Shown text", "2026-09");
        for hidden_first in [true, false] {
            let e = Asked::new().await?;
            let (a, b) = if hidden_first {
                let b = e.seed(&hidden).await?;
                (e.seed(&shown).await?, b)
            } else {
                let a = e.seed(&shown).await?;
                (a, e.seed(&hidden).await?)
            };
            let (out, audits) = e.ask(drug).await?;
            assert_eq!(file_quotes(&out), [("Shown text", json!([a]))], "{drug}: {out}");
            assert!(!out.to_string().contains(&b), "{drug}: {out}");
            for srcs in &audits {
                assert!(srcs.contains(&a) && !srcs.contains(&b), "{drug}: {srcs:?}");
            }
        }
    }
    Ok(())
}

/// Store the text of the one entry of a file as the object form, which the importer does not write.
async fn store_text(e: &Asked, src: &str, text: &Value) -> R {
    let mut tx = e.db.pool.begin().await?;
    sqlx::query("alter table genome_finding disable trigger genome_finding_lifecycle")
        .execute(&mut *tx)
        .await?;
    let set = "update genome_finding set fact = jsonb_set(fact, '{drug_guidance,0,recommendation}', $2) \
               where src_id = $1";
    let done = sqlx::query(set).bind(src).bind(text).execute(&mut *tx).await?;
    assert_eq!(done.rows_affected(), 1);
    sqlx::query("alter table genome_finding enable trigger genome_finding_lifecycle")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// A newer file whose entry has no usable text does not hide the text of an older one, and the quoted version is
/// the one of the file that gave the text. A newer usable text still wins.
#[tokio::test]
async fn a_newer_file_without_a_usable_text_hides_no_older_text() -> R {
    use ownhealth_genome::pgx_for_drug;
    let newer = [
        (Value::Null, false),
        (json!(""), false),
        (json!(" \n "), false),
        (json!({"text": Value::Null}), false),
        (json!({"text": ""}), false),
        (json!({"text": " \n "}), false),
        (json!("Newer text"), true),
        (json!({"text": "Newer text"}), true),
    ];
    for (drug, code, gene, fact) in [
        ("allopurinol", "RxNorm:519", "HLA-B", hla(OWN, true)),
        ("codeine", "RxNorm:2670", "CYP2D6", cyp2d6()),
    ] {
        // the newer file has another usable text: of another guideline, or for another drug
        for beside in [None, Some((drug, "CPIC")), Some(("another-drug", "DPWG"))] {
            for (text, usable) in &newer {
                if beside.is_some() && *text != "" && *text != "Newer text" {
                    continue;
                }
                let e = Asked::new().await?;
                let old = e.seed(&text_file(&fact, drug, "high", "Older text", "2026-09")).await?;
                let mut doc = text_file(&fact, drug, "medium", "", "2026-12");
                let entries = &mut doc["facts"][0]["drug_guidance"];
                match text {
                    Value::Null => entries[0] = json!({"drug":drug,"source":"DPWG","level":"A"}),
                    Value::String(_) => entries[0]["recommendation"] = text.clone(),
                    _ => {}
                }
                if let (Some((drug, source)), Some(all)) = (beside, entries.as_array_mut()) {
                    all.push(json!({"drug":drug,"source":source,"level":"A","recommendation":"Beside text"}));
                }
                let new = e.seed(&doc).await?;
                if text.is_object() {
                    store_text(&e, &new, text).await?;
                }
                let (out, _) = e.ask(drug).await?;
                let what = format!("{drug} {beside:?} {text}: {out}");
                let (want, version) = if *usable {
                    (("Newer text", json!([old, new])), "2026-12")
                } else {
                    (("Older text", json!([old])), "2026-09")
                };
                assert_eq!(file_quotes(&out), [want], "{what}");
                assert!(!out["not_assessed"].to_string().contains("DPWG"), "{what}");
                let mut c = e.db.pool.acquire().await?;
                let rows = pgx_for_drug(&mut c, e.fam.profile("alex"), code, None).await?;
                let versions: Vec<_> = rows
                    .iter()
                    .filter(|r| r["gene"] == gene)
                    .map(|r| &r["guidance_cpic_version"])
                    .collect();
                assert!(
                    !versions.is_empty() && versions.iter().all(|v| **v == version),
                    "{what} {versions:?}"
                );
            }
        }
    }
    Ok(())
}

/// When no file has a usable text, the answer still says that it is missing.
#[tokio::test]
async fn no_usable_text_in_any_file_is_said_to_be_missing() -> R {
    for (drug, fact) in [("allopurinol", hla(OWN, true)), ("codeine", cyp2d6())] {
        let e = Asked::new().await?;
        let a = e.seed(&text_file(&fact, drug, "high", " ", "2026-09")).await?;
        let b = e.seed(&text_file(&fact, drug, "medium", "", "2026-12")).await?;
        let (out, audits) = e.ask(drug).await?;
        assert!(file_quotes(&out).is_empty(), "{drug}: {out}");
        assert!(out["not_assessed"].to_string().contains("DPWG"), "{drug}: {out}");
        for srcs in &audits {
            assert!(srcs.contains(&a) && !srcs.contains(&b), "{drug}: {srcs:?}");
        }
    }
    Ok(())
}

/// A newer file with the same result but no entry for the drug leaves the older text, with the older version.
#[tokio::test]
async fn a_newer_file_without_an_entry_for_the_drug_hides_no_older_text() -> R {
    use ownhealth_genome::pgx_for_drug;
    for (drug, code, gene, fact) in [
        ("allopurinol", "RxNorm:519", "HLA-B", hla(OWN, true)),
        ("codeine", "RxNorm:2670", "CYP2D6", cyp2d6()),
    ] {
        for empty in [false, true] {
            let old = text_file(&fact, drug, "high", "Older text", "2026-09");
            let mut new = text_file(&fact, "another-drug", "medium", "Other text", "2026-12");
            if empty {
                new["facts"][0]["drug_guidance"] = json!([]);
            }
            for old_first in [true, false] {
                let e = Asked::new().await?;
                let (first, second) = if old_first { (&old, &new) } else { (&new, &old) };
                let srcs = [e.seed(first).await?, e.seed(second).await?];
                let own = &srcs[usize::from(!old_first)];
                let (out, _) = e.ask(drug).await?;
                let what = format!("{drug} {empty} {old_first}: {out}");
                assert_eq!(file_quotes(&out), [("Older text", json!([own]))], "{what}");
                let mut c = e.db.pool.acquire().await?;
                let rows = pgx_for_drug(&mut c, e.fam.profile("alex"), code, None).await?;
                let row = rows.iter().find(|r| r["gene"] == gene && r["src"] == **own);
                assert_eq!(
                    row.map(|r| &r["guidance_cpic_version"]),
                    Some(&json!("2026-09")),
                    "{what}"
                );
            }
        }
    }
    Ok(())
}

/// The findings list names the source of the guidance beside the source of the result, for the page and the agent,
/// and every audit entry lists both. When one file gives both, only that file is named.
#[tokio::test]
async fn the_list_names_the_source_of_the_guidance() -> R {
    for (drug, fact) in [("allopurinol", hla(OWN, true)), ("codeine", cyp2d6())] {
        for own_is_newer in [false, true] {
            let version = if own_is_newer { "2027-06" } else { "2026-09" };
            let result = text_file(&fact, drug, "high", "Text of the result", version);
            let other = text_file(&fact, drug, "medium", "Text of the other", "2026-12");
            for result_first in [true, false] {
                let e = Asked::new().await?;
                let (a, b) = if result_first {
                    let a = e.seed(&result).await?;
                    (a, e.seed(&other).await?)
                } else {
                    let b = e.seed(&other).await?;
                    (e.seed(&result).await?, b)
                };
                let (found, told) = e.listed().await?;
                let what = format!("{drug} {own_is_newer} {result_first}: {found}");
                let (text, from) = if own_is_newer {
                    ("Text of the result", &a)
                } else {
                    ("Text of the other", &b)
                };
                assert_eq!(found["src"], json!(a), "{what}");
                assert_eq!(found["drug_guidance"][0]["recommendation"]["text"], text, "{what}");
                assert_eq!(found["guidance_src"], json!(from), "{what}");
                for (answer, srcs) in &told {
                    assert!(srcs.contains(&a), "{srcs:?} {what}");
                    assert_eq!(srcs.contains(&b), !own_is_newer, "{srcs:?} {what}");
                    assert_eq!(answer.contains(&b), !own_is_newer, "{answer}");
                }
            }
        }
    }
    Ok(())
}

/// A hidden file lends the list no text, and neither an answer nor an audit entry names it.
#[tokio::test]
async fn the_list_never_names_a_hidden_source() -> R {
    for (drug, fact) in [("allopurinol", hla(OWN, true)), ("codeine", cyp2d6())] {
        let mut hidden = text_file(&fact, drug, "medium", "Hidden text", "2026-12");
        hidden["facts"][0]["sensitivity"]["level"] = json!("sensitive");
        let shown = text_file(&fact, drug, "high", "Shown text", "2026-09");
        for hidden_first in [true, false] {
            let e = Asked::new().await?;
            let (a, b) = if hidden_first {
                let b = e.seed(&hidden).await?;
                (e.seed(&shown).await?, b)
            } else {
                let a = e.seed(&shown).await?;
                (a, e.seed(&hidden).await?)
            };
            let (found, told) = e.listed().await?;
            assert_eq!(
                (&found["src"], &found["guidance_src"]),
                (&json!(a), &json!(a)),
                "{found}"
            );
            assert_eq!(
                found["drug_guidance"][0]["recommendation"]["text"], "Shown text",
                "{found}"
            );
            for (answer, srcs) in &told {
                assert!(!answer.contains(&b) && !answer.contains("Hidden text"), "{answer}");
                assert!(srcs.contains(&a) && !srcs.contains(&b), "{drug}: {srcs:?}");
            }
        }
    }
    Ok(())
}

/// A finding without guidance names no source for it, also when the only guidance is in a hidden file.
#[tokio::test]
async fn the_list_names_no_guidance_source_without_guidance() -> R {
    let mut hidden = text_file(&cyp2d6(), "codeine", "medium", "Hidden text", "2026-12");
    hidden["facts"][0]["sensitivity"]["level"] = json!("sensitive");
    let mut bare = text_file(&cyp2d6(), "codeine", "high", "", "2026-09");
    bare["facts"][0]["drug_guidance"] = json!([]);
    let e = Asked::new().await?;
    let a = e.seed(&bare).await?;
    let b = e.seed(&hidden).await?;
    let (found, told) = e.listed().await?;
    assert_eq!(found["src"], json!(a), "{found}");
    assert_eq!(found["drug_guidance"], json!([]), "{found}");
    assert_eq!(found.get("guidance_src"), Some(&Value::Null), "{found}");
    for (answer, srcs) in &told {
        assert!(!answer.contains(&b), "{answer}");
        assert!(srcs.contains(&a) && !srcs.contains(&b), "{srcs:?}");
    }
    Ok(())
}

/// The gene boxes read findings that the table leaves out at the level asked for. The audit entry names the source of
/// their guidance too, and never a hidden one.
#[tokio::test]
async fn the_gene_boxes_name_the_source_of_the_guidance() -> R {
    let mut fact = cyp2d6();
    fact["evidence"]["level"] = json!("E2");
    let result = text_file(&fact, "codeine", "high", "Text of the result", "2026-09");
    for (hidden, score) in [(false, 0.0), (true, 0.0), (false, 0.25)] {
        let mut other = text_file(&fact, "codeine", "medium", "Text of the other", "2026-12");
        if hidden {
            other["facts"][0]["sensitivity"]["level"] = json!("sensitive");
        }
        // a file with another score gives no guidance to this result
        other["facts"][0]["value"]["activity_score"] = json!(score);
        let hidden = hidden || score != 0.0;
        for result_first in [true, false] {
            let e = Asked::new().await?;
            let (a, b) = if result_first {
                let a = e.seed(&result).await?;
                (a, e.seed(&other).await?)
            } else {
                let b = e.seed(&other).await?;
                (e.seed(&result).await?, b)
            };
            let page = e.page("/api/profiles/alex/genome?min_evidence=E1").await?;
            assert_eq!(page["findings"], json!([]), "{page}");
            let boxed = page["pgx_grid"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["gene"] == "CYP2D6");
            assert_eq!(boxed.map(|r| &r["fact_ids"]), Some(&json!([fact["id"]])), "{page}");
            let srcs = e.audited("GET /api/profiles/{p}/genome").await?;
            for (src, named) in [(&a, 1), (&b, usize::from(!hidden))] {
                assert_eq!(
                    srcs.iter().filter(|s| *s == src).count(),
                    named,
                    "{hidden} {result_first}: {srcs:?}"
                );
            }
        }
    }
    Ok(())
}

/// A finding outside the gene boxes can carry guidance too. The list alone brings its source to the audit entry, and
/// never a hidden one.
#[tokio::test]
async fn a_finding_outside_the_gene_boxes_names_the_source_of_its_guidance() -> R {
    let mut marker = cyp2d6();
    marker["id"] = json!(fact_id("risk_marker", "CYP2D6", "CYP2D6"));
    marker["category"] = json!("risk_marker");
    let result = text_file(&marker, "codeine", "high", "Text of the result", "2026-09");
    for hidden in [false, true] {
        let mut other = text_file(&marker, "codeine", "medium", "Text of the other", "2026-12");
        if hidden {
            other["facts"][0]["sensitivity"]["level"] = json!("sensitive");
        }
        for result_first in [true, false] {
            let e = Asked::new().await?;
            let (a, b) = if result_first {
                let a = e.seed(&result).await?;
                (a, e.seed(&other).await?)
            } else {
                let b = e.seed(&other).await?;
                (e.seed(&result).await?, b)
            };
            let (found, told) = e.listed().await?;
            let what = format!("hidden {hidden}, result first {result_first}: {found}");
            assert_eq!(found["src"], json!(a), "{what}");
            assert_eq!(found["guidance_src"], json!(if hidden { &a } else { &b }), "{what}");
            for (answer, srcs) in &told {
                assert_eq!(answer.contains(&b), !hidden, "{answer}");
                for (src, named) in [(&a, 1), (&b, usize::from(!hidden))] {
                    assert_eq!(srcs.iter().filter(|s| *s == src).count(), named, "{srcs:?} {what}");
                }
            }
        }
    }
    Ok(())
}

/// A file as [`text_file`] makes it, whose text is written for `label`.
fn labelled_file(fact: &Value, drug: &str, confidence: &str, text: &str, version: &str, label: Option<&str>) -> Value {
    let mut doc = text_file(fact, drug, confidence, text, version);
    if let Some(label) = label {
        doc["facts"][0]["drug_guidance"][0]["phenotype"] = json!(label);
    }
    doc
}

/// Two files with the same result, imported in both orders: the sources come back in the order of `docs`.
async fn seed_two(e: &Asked, docs: [&Value; 2], in_order: bool) -> anyhow::Result<[String; 2]> {
    if in_order {
        let first = e.seed(docs[0]).await?;
        return Ok([first, e.seed(docs[1]).await?]);
    }
    let second = e.seed(docs[1]).await?;
    Ok([e.seed(docs[0]).await?, second])
}

/// (drug, finding, a label for another result, the label of the result, another spelling of it)
fn labels() -> [(&'static str, Value, &'static str, [&'static str; 2]); 2] {
    let marker = ["HLA-B*58:01 positive", "*58:01 positive"];
    let cyp = ["Poor Metabolizer", "CYP2D6 poor metabolizer"];
    [
        ("allopurinol", hla(OWN, true), "HLA-B*58:01 negative", marker),
        ("codeine", cyp2d6(), "Normal Metabolizer", cyp),
    ]
}

/// A newer text written for another result does not hide an older one that fits. A newer text that fits, or that
/// names no result, still wins. The drug check, the findings list and the summary name the same file, and so do
/// their audit entries, whichever file came first and whichever gives the result.
#[tokio::test]
async fn a_newer_text_for_another_result_hides_no_older_text() -> R {
    for (drug, fact, wrong, [own, spelled]) in labels() {
        for label in [Some(wrong), Some(own), Some(spelled), None] {
            for newer_answers in [false, true] {
                let (old_level, new_level) = if newer_answers {
                    ("medium", "high")
                } else {
                    ("high", "medium")
                };
                let mut old = labelled_file(&fact, drug, old_level, "Older text", "2026-09", Some(own));
                let mut new = labelled_file(&fact, drug, new_level, "Newer text", "2026-12", label);
                if drug == "allopurinol" {
                    // the guideline goes by the marker, so another allele beside it makes no other result
                    old["facts"][0]["value"]["diplotype"] = json!("B*58:01/B*07:02");
                    new["facts"][0]["value"]["diplotype"] = json!("B*58:01/B*08:01");
                }
                for in_order in [true, false] {
                    let e = Asked::new().await?;
                    let srcs = seed_two(&e, [&old, &new], in_order).await?;
                    let answers = &srcs[usize::from(newer_answers)];
                    let newer_wins = label != Some(wrong);
                    let (text, version) = if newer_wins {
                        ("Newer text", "2026-12")
                    } else {
                        ("Older text", "2026-09")
                    };
                    let from = &srcs[usize::from(newer_wins)];
                    let named = if from == answers {
                        vec![answers]
                    } else {
                        vec![answers, from]
                    };

                    let (out, audits) = e.ask(drug).await?;
                    let what = format!("{drug} {label:?}, newer answers {newer_answers}, in order {in_order}: {out}");
                    assert_eq!(file_quotes(&out), [(text, json!(named))], "{what}");
                    let (found, told) = e.listed().await?;
                    assert_eq!(found["src"], json!(answers), "{what} {found}");
                    assert_eq!(found["guidance_src"], json!(from), "{what} {found}");
                    assert_eq!(found["guidance_cpic_version"], version, "{what} {found}");
                    let quoted = &found["drug_guidance"][0]["recommendation"]["text"];
                    assert_eq!(quoted, text, "{what} {found}");
                    for audit in audits.iter().chain(told.iter().map(|(_, srcs)| srcs)) {
                        for src in &srcs {
                            assert_eq!(audit.contains(src), named.contains(&src), "{audit:?} {what}");
                        }
                    }
                    if drug == "codeine" {
                        let opts = ownhealth_rules::summary::Options {
                            lang: "en".into(),
                            specialty: "gp".into(),
                            sensitive_open: false,
                            as_of: chrono::Utc::now().date_naive(),
                        };
                        let mut c = e.db.pool.acquire().await?;
                        let pid = e.fam.profile("alex");
                        let sheet = ownhealth_rules::summary::build(&mut c, pid, &all_scopes(), &opts).await?;
                        assert_eq!(sheet["genome"][0]["src"], json!(named), "{what}");
                    }
                }
            }
        }
    }
    Ok(())
}

/// When no visible file has a text for the result, the text is missing: none for another result is quoted, and a
/// hidden file that has one is not named.
#[tokio::test]
async fn no_text_for_the_result_is_said_to_be_missing() -> R {
    for (drug, fact, wrong, [own, _]) in labels() {
        for hidden in [false, true] {
            for other_version in ["2026-06", "2026-12"] {
                let shown = labelled_file(&fact, drug, "high", "Shown text", "2026-09", Some(wrong));
                let label = if hidden { own } else { wrong };
                let mut other = labelled_file(&fact, drug, "medium", "Other text", other_version, Some(label));
                if hidden {
                    other["facts"][0]["sensitivity"]["level"] = json!("sensitive");
                }
                for in_order in [true, false] {
                    let e = Asked::new().await?;
                    let [a, b] = seed_two(&e, [&shown, &other], in_order).await?;
                    let (out, audits) = e.ask(drug).await?;
                    let what = format!("{drug}, hidden {hidden}, {other_version}, in order {in_order}: {out}");
                    assert!(file_quotes(&out).is_empty(), "{what}");
                    assert!(out["not_assessed"].to_string().contains("DPWG"), "{what}");
                    for audit in &audits {
                        assert!(audit.contains(&a) && !audit.contains(&b), "{audit:?} {what}");
                    }
                    // the list shows each text with its label, so without a fitting one it keeps the newest visible
                    let (found, told) = e.listed().await?;
                    let newest = if hidden || other_version == "2026-06" { &a } else { &b };
                    assert_eq!(found["guidance_src"], json!(newest), "{what} {found}");
                    for (answer, audit) in &told {
                        assert_eq!(answer.contains(&b), newest == &b, "{what} {answer}");
                        assert_eq!(audit.contains(&b), newest == &b, "{audit:?} {what}");
                    }
                }
            }
        }
    }
    Ok(())
}

/// For phenytoin the CYP2C9 score decides, so the text written for the score is the one that fits, also when the file
/// gives another phenotype beside it.
#[tokio::test]
async fn a_phenytoin_text_fits_the_score() -> R {
    let mut fact = cyp("alt");
    fact["value"]["phenotype"] = json!("Normal Metabolizer");
    for (old_label, new_label, want) in [
        ("Poor Metabolizer", "Normal Metabolizer", "Older text"),
        ("Normal Metabolizer", "Poor Metabolizer", "Newer text"),
    ] {
        let old = labelled_file(&fact, "phenytoin", "high", "Older text", "2026-09", Some(old_label));
        let new = labelled_file(&fact, "phenytoin", "medium", "Newer text", "2026-12", Some(new_label));
        for in_order in [true, false] {
            let e = Asked::new().await?;
            let [a, b] = seed_two(&e, [&old, &new], in_order).await?;
            let (out, _) = e.ask("phenytoin").await?;
            let based_on = if want == "Older text" {
                json!([a])
            } else {
                json!([a, b])
            };
            assert_eq!(file_quotes(&out), [(want, based_on)], "{in_order}: {out}");
        }
    }
    Ok(())
}

/// Two files can give the same phenotype with another score, and so another dose. The text of one is never quoted for
/// the result of the other, also when the other has no text that fits.
#[tokio::test]
async fn a_text_stays_with_the_result_of_its_own_file() -> R {
    for (drug, fact, scores) in [("codeine", cyp2d6(), [1.0, 0.5]), ("phenytoin", cyp("alt"), [1.0, 1.5])] {
        let scored = |score: f64| {
            let mut fact = fact.clone();
            fact["value"]["phenotype"] = json!("Intermediate Metabolizer");
            fact["value"]["activity_score"] = json!(score);
            fact
        };
        for (version, label) in [
            ("2026-12", "Normal Metabolizer"),
            ("2026-06", "Normal Metabolizer"),
            ("2026-06", "Intermediate Metabolizer"),
        ] {
            let one = labelled_file(&scored(scores[0]), drug, "high", "Text one", version, Some(label));
            let other_label = Some("Intermediate Metabolizer");
            let two = labelled_file(&scored(scores[1]), drug, "medium", "Text two", "2026-09", other_label);
            for in_order in [true, false] {
                let e = Asked::new().await?;
                // phenytoin also reads this marker
                e.seed(&text_file(
                    &hla("HLA-B*15:02", false),
                    "another-drug",
                    "high",
                    "Other text",
                    "2026-03",
                ))
                .await?;
                let [a, b] = seed_two(&e, [&one, &two], in_order).await?;
                let (out, _) = e.ask(drug).await?;
                let what = format!("{drug} {version} {label}, in order {in_order}: {out}");
                let results = out["pgx"].as_array().into_iter().flatten();
                let results: Vec<_> = results.filter(|r| r["src"] == *a || r["src"] == *b).collect();
                assert_eq!(results.len(), 2, "{what}");
                for (text, based_on) in file_quotes(&out) {
                    let own = if text == "Text one" { &a } else { &b };
                    assert_eq!(based_on, json!([own]), "{text}: {what}");
                }
                // the text for the usual dose of phenytoin waits while the files disagree
                let mut want = Vec::new();
                if label == "Intermediate Metabolizer" {
                    want.push("Text one");
                }
                if drug == "codeine" {
                    want.push("Text two");
                }
                let mut texts: Vec<_> = file_quotes(&out).into_iter().map(|(text, _)| text).collect();
                texts.sort_unstable();
                assert_eq!(texts, want, "{what}");
            }
        }
    }
    Ok(())
}

/// A result without a score agrees with two files whose scores differ. It takes the text of neither.
#[tokio::test]
async fn a_result_without_a_score_takes_no_text_written_for_one() -> R {
    let label = Some("Intermediate Metabolizer");
    let file = |score: Option<f64>, confidence: &str, text: &str, version: &str| {
        let mut fact = cyp("alt");
        fact["value"] = json!({"phenotype": "Intermediate Metabolizer", "call_state": "alt"});
        if let Some(score) = score {
            fact["value"]["activity_score"] = json!(score);
        }
        labelled_file(&fact, "phenytoin", confidence, text, version, label)
    };
    let docs = [
        file(None, "high", "Text without a score", "2026-09"),
        file(Some(1.5), "medium", "Text for 1.5", "2026-12"),
        file(Some(1.0), "medium", "Text for 1.0", "2026-06"),
        text_file(
            &hla("HLA-B*15:02", false),
            "another-drug",
            "high",
            "Other text",
            "2026-03",
        ),
    ];
    for order in [[0, 1, 2, 3], [3, 2, 1, 0], [1, 0, 3, 2]] {
        let e = Asked::new().await?;
        let mut srcs = vec![String::new(); docs.len()];
        for at in order {
            srcs[at] = e.seed(&docs[at]).await?;
        }
        let (out, _) = e.ask("phenytoin").await?;
        let own = [
            ("Text without a score", &srcs[0]),
            ("Text for 1.5", &srcs[1]),
            ("Text for 1.0", &srcs[2]),
        ];
        for (text, based_on) in file_quotes(&out) {
            let from = own.iter().find(|(own, _)| *own == text).map(|(_, src)| json!([src]));
            assert_eq!(Some(based_on), from, "{order:?} {text}: {out}");
        }
        // the text for the usual dose waits while the files disagree
        let texts: Vec<_> = file_quotes(&out).into_iter().map(|(text, _)| text).collect();
        assert!(
            texts.contains(&"Text for 1.0") && !texts.contains(&"Text for 1.5"),
            "{order:?} {out}"
        );
    }
    Ok(())
}

/// The findings list and the drug check show a text of another file only when both files give the same score, or
/// neither gives one. The summary and the audit entries name no other file. Without such a text the finding has
/// none, and names no source for one.
#[tokio::test]
async fn a_text_of_another_file_needs_the_same_score() -> R {
    let label = Some("Intermediate Metabolizer");
    let file = |score: Option<f64>, confidence: &str, text: &str, version: &str| {
        let mut fact = cyp2d6();
        fact["value"] = json!({"phenotype": "Intermediate Metabolizer", "call_state": "alt"});
        if let Some(score) = score {
            fact["value"]["activity_score"] = json!(score);
        }
        labelled_file(&fact, "codeine", confidence, text, version, label)
    };
    let bare = |mut doc: Value| {
        doc["facts"][0]["drug_guidance"] = json!([]);
        doc
    };
    let hidden = |mut doc: Value| {
        doc["facts"][0]["sensitivity"]["level"] = json!("sensitive");
        doc
    };
    let with = |mut doc: Value, diplotype: &str| {
        doc["facts"][0]["value"]["diplotype"] = json!(diplotype);
        doc
    };
    let own = |score| file(score, "high", "Own text", "2026-09");
    let other = |score| file(score, "medium", "Other text", "2026-12");
    let (high, low) = (Some(1.0), Some(0.5));
    // (case, the file with the result, the other file, the text shown)
    let cases = [
        ("another score", own(high), other(low), Some("Own text")),
        (
            "another score, the other way round",
            own(low),
            other(high),
            Some("Own text"),
        ),
        ("another score, no own text", bare(own(high)), other(low), None),
        ("the other gives no score", own(high), other(None), Some("Own text")),
        (
            "the other gives no score, no own text",
            bare(own(high)),
            other(None),
            None,
        ),
        ("only the other gives a score", own(None), other(low), Some("Own text")),
        (
            "only the other gives a score, no own text",
            bare(own(None)),
            other(low),
            None,
        ),
        ("no score", own(None), other(None), Some("Other text")),
        (
            "the same score, another genotype",
            with(own(high), "*1/*4"),
            with(other(high), "*1/*5"),
            Some("Own text"),
        ),
        (
            "the same score, one genotype",
            with(own(high), "*1/*4"),
            other(high),
            Some("Other text"),
        ),
        ("the same score", own(high), other(high), Some("Other text")),
        (
            "the same score, no own text",
            bare(own(high)),
            other(high),
            Some("Other text"),
        ),
        (
            "the same score, hidden",
            own(high),
            hidden(other(high)),
            Some("Own text"),
        ),
        (
            "the same score, hidden, no own text",
            bare(own(high)),
            hidden(other(high)),
            None,
        ),
    ];
    for (case, result, other, text) in &cases {
        for in_order in [true, false] {
            let e = Asked::new().await?;
            let [a, b] = seed_two(&e, [result, other], in_order).await?;
            let (found, told) = e.listed().await?;
            let what = format!("{case}, in order {in_order}: {found}");
            let (from, version) = match *text {
                Some("Own text") => (json!(a), json!("2026-09")),
                Some(_) => (json!(b), json!("2026-12")),
                None => (Value::Null, Value::Null),
            };
            assert_eq!(found["src"], json!(a), "{what}");
            assert_eq!(found.get("guidance_src"), Some(&from), "{what}");
            assert_eq!(found["guidance_cpic_version"], version, "{what}");
            let shown = found["drug_guidance"].as_array().into_iter().flatten();
            let shown: Vec<_> = shown.filter_map(|g| g["recommendation"]["text"].as_str()).collect();
            assert_eq!(shown, text.iter().copied().collect::<Vec<_>>(), "{what}");
            let lent = from == json!(b);
            for (answer, audit) in &told {
                assert_eq!(answer.contains(&b), lent, "{what} {answer}");
                assert!(audit.contains(&a), "{audit:?} {what}");
                assert_eq!(audit.contains(&b), lent, "{audit:?} {what}");
            }
            let opts = ownhealth_rules::summary::Options {
                lang: "en".into(),
                specialty: "gp".into(),
                sensitive_open: false,
                as_of: chrono::Utc::now().date_naive(),
            };
            let mut c = e.db.pool.acquire().await?;
            let pid = e.fam.profile("alex");
            let sheet = ownhealth_rules::summary::build(&mut c, pid, &all_scopes(), &opts).await?;
            let named = if lent { json!([a, b]) } else { json!([a]) };
            assert_eq!(sheet["genome"][0]["src"], named, "{what}");
            drop(c);

            let (out, audits) = e.ask("codeine").await?;
            let what = format!("{case}, in order {in_order}: {out}");
            let quotes = file_quotes(&out);
            // the quotes for the result that the list shows, which is the first source of each
            let for_result: Vec<_> = quotes.iter().filter(|(_, srcs)| srcs[0] == *a).collect();
            let wanted: Vec<_> = text.iter().map(|t| (*t, named.clone())).collect();
            assert_eq!(for_result, wanted.iter().collect::<Vec<_>>(), "{what}");
            let others = quotes.iter().filter(|(_, srcs)| srcs[0] != *a);
            assert!(others.into_iter().all(|q| *q == ("Other text", json!([b]))), "{what}");
            let answers = |src: &String| out["pgx"].as_array().into_iter().flatten().any(|r| r["src"] == **src);
            for audit in &audits {
                assert!(audit.contains(&a), "{audit:?} {what}");
                assert_eq!(audit.contains(&b), lent || answers(&b), "{audit:?} {what}");
            }
            assert!(!case.contains("hidden") || !out.to_string().contains(&b), "{what}");
        }
    }
    Ok(())
}

/// Whether the answer says that no file has a DPWG text for the CYP2C9 result.
fn says_no_cyp2c9_text(out: &Value) -> bool {
    out["not_assessed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|l| l.contains("DPWG") && l.contains("CYP2C9"))
}

/// The CPIC version of the text that the genome crate hands to the phenytoin check from the file `src`.
async fn phenytoin_version(e: &Asked, src: &str) -> anyhow::Result<Option<String>> {
    let mut c = e.db.pool.acquire().await?;
    let rows = ownhealth_genome::pgx_for_drug(&mut c, e.fam.profile("alex"), "RxNorm:8183", None).await?;
    let version = rows
        .iter()
        .flat_map(|r| std::iter::once(r).chain(r["other_guidance"].as_array().into_iter().flatten()))
        .find(|g| g["guidance_src"] == src && g["guidance"] != json!([]))
        .and_then(|g| g["guidance_cpic_version"].as_str().map(str::to_string));
    Ok(version)
}

/// A negative result for the marker that phenytoin also reads.
fn negative_marker() -> Value {
    text_file(
        &hla("HLA-B*15:02", false),
        "another-drug",
        "high",
        "Other text",
        "2026-03",
    )
}

fn cyp2c9(phenotype: Option<&str>) -> Value {
    let mut fact = cyp("alt");
    fact["value"] = json!({"activity_score": 0.5, "call_state": "alt"});
    if let Some(phenotype) = phenotype {
        fact["value"]["phenotype"] = json!(phenotype);
    }
    fact
}

/// Two files with one CYP2C9 result: the score of a poor metabolizer, and `phenotype` beside it. The older text has the
/// first label and the newer one the second. The drug check quotes the one that `newer_wins` says, with its source and
/// version, whichever file came first and whichever gives the result.
async fn quotes_for_phenytoin(
    phenotype: Option<&str>,
    marker_known: bool,
    [old_label, new_label]: [Option<&str>; 2],
    newer_wins: bool,
) -> R {
    let fact = cyp2c9(phenotype);
    for newer_answers in [false, true] {
        let (old_level, new_level) = if newer_answers {
            ("medium", "high")
        } else {
            ("high", "medium")
        };
        let old = labelled_file(&fact, "phenytoin", old_level, "Older text", "2026-09", old_label);
        let new = labelled_file(&fact, "phenytoin", new_level, "Newer text", "2026-12", new_label);
        for in_order in [true, false] {
            let e = Asked::new().await?;
            if marker_known {
                e.seed(&negative_marker()).await?;
            }
            let srcs = seed_two(&e, [&old, &new], in_order).await?;
            let answers = &srcs[usize::from(newer_answers)];
            let from = &srcs[usize::from(newer_wins)];
            let (text, version) = if newer_wins {
                ("Newer text", "2026-12")
            } else {
                ("Older text", "2026-09")
            };
            let named = if from == answers {
                vec![answers]
            } else {
                vec![answers, from]
            };
            let (out, audits) = e.ask("phenytoin").await?;
            let what = format!(
                "{phenotype:?}, marker {marker_known}, newer answers {newer_answers}, in order {in_order}: {out}"
            );
            assert_eq!(file_quotes(&out), [(text, json!(named))], "{what}");
            assert!(!says_no_cyp2c9_text(&out), "{what}");
            assert_eq!(phenytoin_version(&e, from).await?.as_deref(), Some(version), "{what}");
            for audit in &audits {
                for src in &srcs {
                    assert_eq!(audit.contains(src), named.contains(&src), "{audit:?} {what}");
                }
            }
        }
    }
    Ok(())
}

const POOR: Option<&str> = Some("Poor Metabolizer");

/// While the marker is not known, the check quotes only a text with a label. A newer text without one hides no older
/// text with a fitting one (#595).
#[tokio::test]
async fn without_the_marker_a_newer_unlabelled_phenytoin_text_hides_no_labelled_one() -> R {
    quotes_for_phenytoin(POOR, false, [POOR, None], false).await?;
    quotes_for_phenytoin(None, false, [POOR, None], false).await
}

/// A file that gives a score and no phenotype has no phenotype that a label could fit. A newer text with a label hides
/// no older text without one (#595).
#[tokio::test]
async fn for_a_score_alone_a_newer_labelled_phenytoin_text_hides_no_unlabelled_one() -> R {
    quotes_for_phenytoin(None, true, [None, POOR], false).await
}

/// When the score and the phenotype contradict each other, the check quotes only a text labelled for the score, with
/// the marker known or not (#595).
#[tokio::test]
async fn for_a_contradiction_a_newer_unlabelled_phenytoin_text_hides_no_labelled_one() -> R {
    let normal = Some("Normal Metabolizer");
    quotes_for_phenytoin(normal, true, [POOR, None], false).await?;
    quotes_for_phenytoin(normal, false, [POOR, None], false).await
}

/// With the marker known and a phenotype in the file, a newer text without a label is quoted, and only that one.
#[tokio::test]
async fn with_the_marker_and_a_phenotype_a_newer_unlabelled_phenytoin_text_is_quoted() -> R {
    quotes_for_phenytoin(POOR, true, [POOR, None], true).await
}

/// The same for the text of the marker: when the CYP2C9 score and phenotype contradict each other, the check quotes
/// only a text that names the positive marker (#595).
#[tokio::test]
async fn a_newer_marker_text_that_the_phenytoin_check_refuses_hides_no_accepted_one() -> R {
    let mut contradiction = cyp2c9(Some("Poor Metabolizer"));
    contradiction["value"]["activity_score"] = json!(2.0);
    let contradiction = text_file(&contradiction, "another-drug", "high", "Other text", "2026-03");
    let fact = hla("HLA-B*15:02", true);
    let label = Some("HLA-B*15:02 positive");
    let old = labelled_file(&fact, "phenytoin", "high", "Older text", "2026-09", label);
    let new = labelled_file(&fact, "phenytoin", "medium", "Newer text", "2026-12", None);
    for in_order in [true, false] {
        let e = Asked::new().await?;
        e.seed(&contradiction).await?;
        let [a, _] = seed_two(&e, [&old, &new], in_order).await?;
        let (out, _) = e.ask("phenytoin").await?;
        assert_eq!(
            file_quotes(&out),
            [("Older text", json!([a]))],
            "in order {in_order}: {out}"
        );
        assert_eq!(phenytoin_version(&e, &a).await?.as_deref(), Some("2026-09"));
    }
    Ok(())
}

/// When no visible file has a text that the phenytoin check accepts, none is quoted. The answer says that the text is
/// missing or, without the marker, that the marker is not known. A hidden file with a fitting text is not named.
#[tokio::test]
async fn no_text_that_the_phenytoin_check_accepts_is_quoted_from_no_file() -> R {
    // (the phenotype beside the score, the marker is known, a label that is refused, a label that is accepted)
    for (phenotype, marker_known, refused, accepted) in [(None, true, POOR, None), (POOR, false, None, POOR)] {
        let fact = cyp2c9(phenotype);
        for hidden in [false, true] {
            let shown = labelled_file(&fact, "phenytoin", "high", "Shown text", "2026-09", refused);
            let label = if hidden { accepted } else { refused };
            let mut other = labelled_file(&fact, "phenytoin", "medium", "Other file", "2026-12", label);
            if hidden {
                other["facts"][0]["sensitivity"]["level"] = json!("sensitive");
            }
            for in_order in [true, false] {
                let e = Asked::new().await?;
                if marker_known {
                    e.seed(&negative_marker()).await?;
                }
                let [a, b] = seed_two(&e, [&shown, &other], in_order).await?;
                let (out, audits) = e.ask("phenytoin").await?;
                let what = format!("marker {marker_known}, hidden {hidden}, in order {in_order}: {out}");
                assert!(file_quotes(&out).is_empty(), "{what}");
                assert_eq!(says_no_cyp2c9_text(&out), marker_known, "{what}");
                let no_marker = out["not_assessed"].to_string().contains("HLA-B*15:02");
                assert_eq!(no_marker, !marker_known, "{what}");
                assert!(!out.to_string().contains(&b), "{what}");
                for audit in &audits {
                    assert!(audit.contains(&a) && !audit.contains(&b), "{audit:?} {what}");
                }
                if hidden {
                    assert_eq!(phenytoin_version(&e, &b).await?, None, "{what}");
                }
            }
        }
    }
    Ok(())
}

/// A positive result for `OWN` that only its phenotype names. Only a PGx row can come without a marker.
fn by_phenotype() -> Value {
    let mut fact = pgx(OWN, true);
    fact["value"] = json!({"phenotype": "*58:01 positive", "call_state": "alt"});
    fact
}

/// `doc` as the file of another sample, so that two files with one version stay beside each other.
fn of_sample(mut doc: Value, sample: &str) -> Value {
    doc["subject"]["sample_id"] = json!(sample);
    doc
}

/// A result without a marker takes the text of another file with the same result, and lends its own. The answer and
/// the audit entries name both files, and the version is the one of the text.
#[tokio::test]
async fn a_result_without_a_marker_shares_the_text_for_its_marker() -> R {
    use ownhealth_genome::pgx_for_drug;
    for (case, one, two) in [
        ("borrows from a marker", by_phenotype(), pgx(OWN, true)),
        ("borrows from another finding", by_phenotype(), hla(OWN, true)),
        ("both without a marker", by_phenotype(), by_phenotype()),
        ("lends to a marker", pgx(OWN, true), by_phenotype()),
    ] {
        let (wrong, right) = (Some("HLA-B*58:01 negative"), Some("HLA-B*58:01 positive"));
        let result = labelled_file(&one, "allopurinol", "high", "Misplaced text", "2026-12", wrong);
        let other = labelled_file(&two, "allopurinol", "medium", "Fitting text", "2026-09", right);
        for in_order in [true, false] {
            let e = Asked::new().await?;
            let [a, b] = seed_two(&e, [&result, &other], in_order).await?;
            let (out, audits) = e.ask("allopurinol").await?;
            let what = format!("{case}, in order {in_order}: {out}");
            assert_eq!(answer(&out), (Some("HLA-B*58:01 positive"), Some(a.as_str())), "{what}");
            assert_eq!(file_quotes(&out), [("Fitting text", json!([a, b]))], "{what}");
            assert!(!out["not_assessed"].to_string().contains("DPWG"), "{what}");
            for audit in &audits {
                assert!(audit.contains(&a) && audit.contains(&b), "{audit:?} {what}");
            }
            let mut c = e.db.pool.acquire().await?;
            let rows = pgx_for_drug(&mut c, e.fam.profile("alex"), "RxNorm:519", None).await?;
            drop(c);
            let row = rows.iter().find(|r| r["src"] == *a);
            assert_eq!(
                row.map(|r| &r["guidance_cpic_version"]),
                Some(&json!("2026-09")),
                "{what}"
            );
            // the list merges the rows of one finding only
            if one["id"] != two["id"] {
                continue;
            }
            let (found, told) = e.listed().await?;
            assert_eq!(found["src"], json!(a), "{what} {found}");
            assert_eq!(found["guidance_src"], json!(b), "{what} {found}");
            assert_eq!(found["guidance_cpic_version"], "2026-09", "{what} {found}");
            let quoted = &found["drug_guidance"][0]["recommendation"]["text"];
            assert_eq!(quoted, "Fitting text", "{what} {found}");
            for (_, audit) in &told {
                assert!(audit.contains(&a) && audit.contains(&b), "{audit:?} {what}");
            }
        }
    }
    Ok(())
}

/// Without a text that certainly fits, a result without a marker has none and the answer says so. A text for another
/// marker or for the opposite result, one of a file whose result is not certain, and one of a hidden file are never
/// used, and their files are not named.
#[tokio::test]
async fn a_result_without_a_marker_takes_no_text_for_another_result() -> R {
    let mut bare = by_phenotype();
    bare["value"]["phenotype"] = json!("Positive");
    let (positive, negative) = ("HLA-B*58:01 positive", "HLA-B*58:01 negative");
    for (case, fact, label) in [
        ("labelled negative", pgx(OWN, true), Some(negative)),
        (
            "labelled for another marker",
            pgx(OWN, true),
            Some("HLA-B*57:01 positive"),
        ),
        ("the opposite result", pgx(OWN, false), None),
        ("another marker", pgx(OTHERS[0], true), None),
        ("a positive that names no marker", bare, None),
        ("hidden", pgx(OWN, true), Some(positive)),
    ] {
        let result = labelled_file(
            &by_phenotype(),
            "allopurinol",
            "high",
            "Misplaced text",
            "2026-09",
            Some(negative),
        );
        let mut other = labelled_file(&fact, "allopurinol", "medium", "Other text", "2026-12", label);
        if case == "hidden" {
            other["facts"][0]["sensitivity"]["level"] = json!("sensitive");
        }
        for in_order in [true, false] {
            let e = Asked::new().await?;
            let [a, b] = seed_two(&e, [&result, &other], in_order).await?;
            let (out, audits) = e.ask("allopurinol").await?;
            let what = format!("{case}, in order {in_order}: {out}");
            assert_eq!(answer(&out), (Some(positive), Some(a.as_str())), "{what}");
            assert!(file_quotes(&out).is_empty(), "{what}");
            assert!(out["not_assessed"].to_string().contains("DPWG"), "{what}");
            assert_eq!(says_disagree(&out), case == "the opposite result", "{what}");
            assert!(!out.to_string().contains(&b), "{what}");
            // the list keeps the file's own text, which it shows with its label
            let (found, told) = e.listed().await?;
            assert_eq!(found["guidance_src"], json!(a), "{what} {found}");
            // the box of the gene on the page shows every positive marker, and says when the files disagree on one
            let (page, page_audit) = &told[0];
            let in_box = case == "another marker";
            let behind_box = in_box || case == "the opposite result";
            assert_eq!(page.contains(&b), in_box, "{what} {page}");
            assert!(page_audit.contains(&a), "{page_audit:?} {what}");
            assert_eq!(page_audit.contains(&b), behind_box, "{page_audit:?} {what}");
            assert!(!page.contains("Other text"), "{what} {page}");
            for (answer, _) in &told[1..] {
                assert!(
                    !answer.contains(&b) && !answer.contains("Other text"),
                    "{what} {answer}"
                );
            }
            for audit in audits.iter().chain(told[1..].iter().map(|(_, srcs)| srcs)) {
                assert!(audit.contains(&a) && !audit.contains(&b), "{audit:?} {what}");
            }
        }
    }
    Ok(())
}

/// Two files give the same result with the same confidence and the same version, each with its own fitting text. The
/// drug check, the findings list and the audit entries name the first sample id, whichever file came first.
#[tokio::test]
async fn two_equal_files_name_one_file_everywhere() -> R {
    for (case, one, two) in [
        ("two markers", hla(OWN, true), hla(OWN, true)),
        ("two negatives", hla(OWN, false), hla(OWN, false)),
        ("without a marker", by_phenotype(), pgx(OWN, true)),
    ] {
        let first = text_file(&one, "allopurinol", "medium", "Text A", "2026-09");
        let first = of_sample(first, "TIE-A");
        let second = text_file(&two, "allopurinol", "medium", "Text B", "2026-09");
        let second = of_sample(second, "TIE-B");
        for in_order in [true, false] {
            let e = Asked::new().await?;
            let [a, b] = seed_two(&e, [&first, &second], in_order).await?;
            let (found, told) = e.listed().await?;
            let what = format!("{case}, in order {in_order}: {found}");
            assert_eq!(found["src"], json!(a), "{what}");
            assert_eq!(found["guidance_src"], json!(a), "{what}");
            assert_eq!(found["drug_guidance"][0]["recommendation"]["text"], "Text A", "{what}");
            let (out, audits) = e.ask("allopurinol").await?;
            assert_eq!(answer(&out).1, Some(a.as_str()), "{what} {out}");
            assert_eq!(file_quotes(&out), [("Text A", json!([a]))], "{what} {out}");
            for audit in audits.iter().chain(told.iter().map(|(_, srcs)| srcs)) {
                assert!(audit.contains(&a) && !audit.contains(&b), "{audit:?} {what}");
            }
        }
    }
    Ok(())
}

/// Two files give the same marker with the same confidence, and the phenotype of the first sample id contradicts it.
/// The drug check does not take that file's answer, so the list does not name it either.
#[tokio::test]
async fn a_file_that_contradicts_itself_wins_no_tie() -> R {
    let mut first = text_file(&hla(OWN, true), "allopurinol", "medium", "Text A", "2026-09");
    first["facts"][0]["value"]["phenotype"] = json!("HLA-B*58:01 negative");
    let first = of_sample(first, "TIE-A");
    let second = text_file(&hla(OWN, true), "allopurinol", "medium", "Text B", "2026-09");
    let second = of_sample(second, "TIE-B");
    for in_order in [true, false] {
        let e = Asked::new().await?;
        let [_, b] = seed_two(&e, [&first, &second], in_order).await?;
        let (found, _) = e.listed().await?;
        assert_eq!(found["src"], json!(b), "in order {in_order}: {found}");
        let (out, _) = e.ask("allopurinol").await?;
        assert_eq!(answer(&out).1, Some(b.as_str()), "in order {in_order}: {out}");
    }

    // it does not give way to a negative: the list would then hide a doubt that the drug check tells
    let negative = text_file(&hla(OWN, false), "allopurinol", "medium", "Text B", "2026-09");
    let negative = of_sample(negative, "TIE-B");
    let e = Asked::new().await?;
    let [a, _] = seed_two(&e, [&first, &negative], false).await?;
    let (found, _) = e.listed().await?;
    assert_eq!(found["src"], json!(a), "{found}");
    let (out, _) = e.ask("allopurinol").await?;
    assert_eq!(answer(&out), (None, None), "{out}");
    Ok(())
}

/// The file with the result has no text, and two others have one of the same version. Both answers take it from the
/// first sample id. A hidden file that sorts before them lends nothing and is not named.
#[tokio::test]
async fn two_equal_texts_come_from_one_file_everywhere() -> R {
    let file = |sample: &str, confidence: &str, text: &str| {
        let doc = text_file(&hla(OWN, true), "allopurinol", confidence, text, "2026-09");
        of_sample(doc, sample)
    };
    let mut result = file("TIE-R", "high", "");
    result["facts"][0]["drug_guidance"] = json!([]);
    let mut hidden = file("TIE-0", "medium", "Hidden text");
    hidden["facts"][0]["sensitivity"]["level"] = json!("sensitive");
    let docs = [
        result,
        file("TIE-A", "medium", "Text A"),
        file("TIE-B", "medium", "Text B"),
        hidden,
    ];
    for order in [[0, 1, 2, 3], [3, 2, 1, 0]] {
        let e = Asked::new().await?;
        let mut srcs = vec![String::new(); docs.len()];
        for at in order {
            srcs[at] = e.seed(&docs[at]).await?;
        }
        let (found, told) = e.listed().await?;
        assert_eq!(found["src"], json!(srcs[0]), "{order:?} {found}");
        assert_eq!(found["guidance_src"], json!(srcs[1]), "{order:?} {found}");
        let (out, audits) = e.ask("allopurinol").await?;
        assert_eq!(
            file_quotes(&out),
            [("Text A", json!([srcs[0], srcs[1]]))],
            "{order:?} {out}"
        );
        for audit in audits.iter().chain(told.iter().map(|(_, srcs)| srcs)) {
            for (src, named) in srcs.iter().zip([true, true, false, false]) {
                assert_eq!(audit.contains(src), named, "{audit:?} {order:?}");
            }
        }
    }
    Ok(())
}
