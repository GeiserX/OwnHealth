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
            "alleles": ["HLA-B*58:01", "HLA-B*44:02"],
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
    assert!(
        out["not_assessed"]
            .to_string()
            .contains("HLA-B*58:01: no genome finding on record"),
        "{}",
        out["not_assessed"]
    );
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
    let (out, own) = allopurinol(&[low_pos.clone()]).await?;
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
        assert!(out["guidance"].as_array().is_some_and(|g| !g.is_empty()));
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
            out["not_assessed"]
                .to_string()
                .contains("HLA-B*58:01: no genome finding on record"),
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
    let alex = fam.profile("alex");

    let mut hla_a_neg = hla("HLA-A*31:01", false);
    hla_a_neg["id"] = json!(fact_id("hla", "HLA-A", "HLA-A*31:01"));
    hla_a_neg["gene"] = json!("HLA-A");
    let mut hla_b_low_neg = hla("HLA-B*15:02", false);
    hla_b_low_neg["confidence"]["level"] = json!("low");
    let cyp2c9_nm = json!({
        "id": fact_id("pgx", "CYP2C9", "CYP2C9"),
        "category": "pgx",
        "gene": "CYP2C9",
        "value": {"diplotype": "*1/*1", "phenotype": "Normal Metabolizer", "activity_score": 2.0, "call_state": "ref"},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    });
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("REV2-1");
    doc["facts"] = json!([hla_a_neg, hla_b_low_neg, cyp2c9_nm]);
    synthetic::seed_genome(
        &mut c,
        &blobs,
        fam.household_id,
        alex,
        &doc,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;

    let pht = check_drug(&mut c, alex, "phenytoin", &all_scopes(), "en", None).await?;
    assert_eq!(
        pht["guidance"],
        json!([]),
        "phenytoin normal CYP2C9: {}",
        pht["guidance"]
    );
    assert!(pht["not_assessed"].to_string().contains("HLA-B*15:02: this result"));

    let cbz = check_drug(&mut c, alex, "carbamazepine", &all_scopes(), "en", None).await?;
    assert_eq!(
        cbz["guidance"],
        json!([]),
        "carbamazepine negative HLA-A: {}",
        cbz["guidance"]
    );
    assert!(cbz["not_assessed"].to_string().contains("HLA-B*15:02: this result"));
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

    let (baseline, _) = allopurinol(&[visible_pos.clone()]).await?;
    let (f_vis, f_sens) = ([visible_pos], [sensitive_neg]);
    for files in [[&f_vis[..], &f_sens[..]], [&f_sens[..], &f_vis[..]]] {
        let (out, own) = allopurinol_of(&files).await?;
        assert_eq!(answer(&out), (Some("HLA-B*58:01 positive"), own.as_deref()));
        assert_eq!(
            out["guidance"].as_array().map(Vec::len),
            baseline["guidance"].as_array().map(Vec::len)
        );
        assert!(
            !out["guidance"].to_string().contains("Withheld DPWG"),
            "{}",
            out["guidance"]
        );
        assert!(!says_disagree(&out), "{}", out["limitations"]);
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
    let (f_pos, f_unread) = ([low_pos], [med_unread]);
    for files in [[&f_pos[..], &f_unread[..]], [&f_unread[..], &f_pos[..]]] {
        let (out, own) = allopurinol_of(&files).await?;
        assert_eq!(answer(&out), (Some("HLA-B*58:01 positive"), own.as_deref()));
        assert!(out["guidance"].as_array().is_some_and(|g| !g.is_empty()));
        assert!(!says_disagree(&out), "{}", out["limitations"]);
    }
    Ok(())
}

/// Review 5: an unrecognized call state (`"unknown"`) is not known, never negative, both when
/// imported in `value.call_state` and when already stored in the database column.
#[tokio::test]
async fn review_5_unrecognized_call_state_is_never_negative() -> R {
    let mut bad = hla(OWN, false);
    bad["value"]["call_state"] = json!("unknown");
    let (out, _) = allopurinol(&[bad]).await?;
    assert_eq!(answer(&out), (None, None), "{}", out["pgx"]);
    assert_eq!(out["guidance"], json!([]), "{}", out["guidance"]);
    assert!(
        out["not_assessed"]
            .to_string()
            .contains("HLA-B*58:01: no genome finding on record"),
        "{}",
        out["not_assessed"]
    );
    // already stored row whose DB call_state column holds an unrecognized value
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("REV5-DB");
    doc["facts"] = json!([hla(OWN, false)]);
    synthetic::seed_genome(
        &mut c,
        &blobs,
        fam.household_id,
        alex,
        &doc,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    // already stored row whose JSON value.call_state holds an unrecognized value with call_state NULL
    sqlx::query(
        "update genome_finding set call_state = null, fact = jsonb_set(fact, '{value,call_state}', '\"unknown\"') \
         where profile_id = $1",
    )
    .bind(alex)
    .execute(&mut *c)
    .await?;
    let out = check_drug(&mut c, alex, "allopurinol", &all_scopes(), "en", None).await?;
    assert_eq!(answer(&out), (None, None), "{}", out["pgx"]);
    assert_eq!(out["guidance"], json!([]), "{}", out["guidance"]);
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
            .oneshot(Request::get(format!("/api/profiles/alex/drug-check?drug={drug}")).body(Body::empty())?)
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
                "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}},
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
        let text = mcp_raw["result"]["content"][0]["text"].as_str().unwrap_or_default();
        let env: Value = serde_json::from_str(text)?;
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
