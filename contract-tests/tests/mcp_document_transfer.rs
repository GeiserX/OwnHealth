//! Document discovery and reviewed file transfer through both MCP protocols.

use anyhow::Context;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ownhealth_contract_tests::{Client, Mcp, assert_envelope, psql};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

fn sha256_hex(bytes: &[u8]) -> Result<String, std::fmt::Error> {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}")?;
    }
    Ok(hex)
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn document_transfer_is_reviewed_resumable_and_discoverable() -> anyhow::Result<()> {
    let api = Client::new()?;
    let profile = api.new_relative().await?;
    let scopes = ["read:records", "read:labs", "write:propose"];
    let sender = "Synthetic document sender";
    let (_, token) = api
        .token(json!({"label": sender, "scopes": scopes, "profiles": [&profile], "identity_mode": "full"}))
        .await?;
    let legacy = Mcp::new(&token)?;
    let modern = Mcp::new(&token)?.modern();
    let tools = modern.tool_names().await?;
    for name in [
        "list_documents",
        "begin_import",
        "append_import_chunk",
        "submit_import",
        "get_import_status",
        "cancel_import",
    ] {
        assert!(tools.iter().any(|tool| tool == name), "{name} missing");
    }

    let pdf = include_bytes!("../../fixtures/labslips/injection/inj-metadata.pdf");
    let filename = "Synthetic reviewed document.pdf";
    let declaration = json!({
        "profile": profile, "purpose": "document", "format": "pdf", "filename": filename,
        "bytes": pdf.len(), "sha256": sha256_hex(pdf)?,
        "request_id": "c52c1939-a477-4cd5-a0a8-d449a7a0f771"
    });
    let (first, retry) = tokio::try_join!(
        legacy.ok("begin_import", declaration.clone()),
        modern.ok("begin_import", declaration.clone())
    )?;
    assert_envelope(&first)?;
    assert_eq!(first["data"], retry["data"]);
    let transfer = first["data"]["transfer_id"]
        .as_str()
        .context("transfer id")?;
    let query = json!({"profile": profile, "transfer_id": transfer});
    let mut chunk = query.clone();
    chunk["request_id"] = json!("c52c1939-a477-4cd5-a0a8-d449a7a0f772");
    chunk["offset"] = json!(0);
    let split = pdf.len() / 2;
    chunk["bytes_base64"] = json!(STANDARD.encode(&pdf[..split]));
    let progress = modern.ok("append_import_chunk", chunk.clone()).await?;
    assert_eq!(progress["data"]["next_offset"], split);
    assert_eq!(progress["data"]["complete"], false);
    assert_eq!(
        legacy.ok("append_import_chunk", chunk.clone()).await?["data"],
        progress["data"]
    );
    let status = modern.ok("get_import_status", query.clone()).await?;
    assert_eq!(status["data"]["next_offset"], split);
    let resumed = modern.ok("begin_import", declaration.clone()).await?;
    assert_eq!(resumed["data"]["transfer_id"], transfer);
    assert_eq!(resumed["data"]["status"], "staging");
    assert_eq!(resumed["data"]["next_offset"], split);
    chunk["request_id"] = json!("c52c1939-a477-4cd5-a0a8-d449a7a0f774");
    chunk["offset"] = status["data"]["next_offset"].clone();
    chunk["bytes_base64"] = json!(STANDARD.encode(&pdf[split..]));
    let progress = legacy.ok("append_import_chunk", chunk).await?;
    assert_eq!(progress["data"]["next_offset"], pdf.len());
    assert_eq!(progress["data"]["complete"], true);

    let other = api.mcp(&scopes, &[&profile]).await?;
    let foreign = other.call("get_import_status", query.clone()).await?;
    let mut absent = query.clone();
    absent["transfer_id"] = json!("c52c1939-a477-4cd5-a0a8-d449a7a0ffff");
    assert_eq!(
        foreign.sc,
        other.call("get_import_status", absent).await?.sc
    );
    assert_eq!(foreign.code(), Some("unknown"));
    let refused = other.call("cancel_import", query.clone()).await?;
    assert_eq!(refused.code(), Some("unknown"));

    let mut submit = query.clone();
    submit["request_id"] = json!("c52c1939-a477-4cd5-a0a8-d449a7a0f773");
    let (first, retry) = tokio::try_join!(
        legacy.ok("submit_import", submit.clone()),
        modern.ok("submit_import", submit.clone())
    )?;
    let receipt = &first["data"];
    assert_eq!(*receipt, retry["data"]);
    let proposal = receipt["proposal_id"].as_str().context("proposal id")?;
    // The token can discard staging bytes only until the person owns the decision.
    let refused = modern.call("cancel_import", query.clone()).await?;
    assert_eq!(refused.code(), Some("bad_input"));
    let staged = api
        .get(&format!("/api/imports/review/{proposal}"))
        .await?
        .expect(200)?;
    assert_eq!(staged.json["filename"]["text"], filename);
    assert_eq!(staged.json["token_label"]["text"], sender);
    assert_eq!(staged.json["token_label"]["trust"], "untrusted_text");
    assert_eq!(staged.json["bytes"], pdf.len());
    let submitted = modern.ok("begin_import", declaration.clone()).await?;
    assert_eq!(submitted["data"]["transfer_id"], transfer);
    assert_eq!(submitted["data"]["status"], "queued_for_review");
    assert_eq!(submitted["data"]["next_offset"], pdf.len());
    assert_eq!(
        modern.ok("get_import_status", query.clone()).await?["data"]["status"],
        "queued_for_review"
    );

    let list = json!({"profile": profile, "query": filename});
    assert_eq!(
        legacy.ok("list_documents", list.clone()).await?["data"]["documents"],
        json!([])
    );
    api.post(&format!("/api/review/{proposal}/accept"), &json!({}))
        .await?
        .expect(200)?;
    assert_eq!(
        modern.ok("submit_import", submit.clone()).await?["data"],
        *receipt
    );
    submit["request_id"] = json!("c52c1939-a477-4cd5-a0a8-d449a7a0f775");
    let settled = modern.ok("submit_import", submit.clone()).await?;
    assert_eq!(settled["data"]["status"], "accepted");
    assert_eq!(settled["data"]["proposal_id"], proposal);
    assert_eq!(
        legacy.ok("submit_import", submit).await?["data"],
        settled["data"]
    );
    assert_eq!(
        modern.ok("get_import_status", query).await?["data"]["status"],
        "accepted"
    );
    let doc = legacy.ok("list_documents", list).await?;
    assert_envelope(&doc)?;
    assert_eq!(doc["data"]["documents"][0]["filename"]["text"], filename);
    assert_eq!(doc["data"]["facets"]["by_category"][0]["count"], 1);
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn fresh_submit_reports_rejection() -> anyhow::Result<()> {
    let api = Client::new()?;
    let profile = api.new_relative().await?;
    let mcp = api
        .mcp(&["read:records", "write:propose"], &[&profile])
        .await?;
    let pdf = b"%PDF-1.7 synthetic staged upload";
    let staged = mcp
        .ok(
            "begin_import",
            json!({
                "profile": profile, "purpose": "document", "format": "pdf", "filename": "Synthetic rejected upload.pdf",
                "bytes": pdf.len(), "sha256": sha256_hex(pdf)?, "request_id": "c52c1939-a477-4cd5-a0a8-d449a7a0f780"
            }),
        )
        .await?;
    let transfer = &staged["data"]["transfer_id"];
    mcp.ok(
        "append_import_chunk",
        json!({
            "profile": profile, "transfer_id": transfer, "request_id": "c52c1939-a477-4cd5-a0a8-d449a7a0f781",
            "offset": 0, "bytes_base64": STANDARD.encode(pdf)
        }),
    )
    .await?;
    let mut submit = json!({
        "profile": profile, "transfer_id": transfer, "request_id": "c52c1939-a477-4cd5-a0a8-d449a7a0f782"
    });
    let queued = mcp.ok("submit_import", submit.clone()).await?;
    let proposal = queued["data"]["proposal_id"]
        .as_str()
        .context("queued proposal id")?;
    submit["request_id"] = json!("c52c1939-a477-4cd5-a0a8-d449a7a0f783");
    assert_eq!(
        mcp.ok("submit_import", submit.clone()).await?["data"],
        queued["data"]
    );
    api.post(
        &format!("/api/review/{proposal}/reject"),
        &json!({"reason": "Synthetic wrong file"}),
    )
    .await?
    .expect(200)?;
    submit["request_id"] = json!("c52c1939-a477-4cd5-a0a8-d449a7a0f784");
    let settled = mcp.ok("submit_import", submit.clone()).await?;
    assert_eq!(settled["data"]["status"], "rejected");
    assert_eq!(settled["data"]["proposal_id"], proposal);
    assert_eq!(
        mcp.ok("submit_import", submit).await?["data"],
        settled["data"]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn document_transfer_applies_size_caps() -> anyhow::Result<()> {
    let api = Client::new()?;
    let profile = api.new_relative().await?;
    let mcp = api
        .mcp(&["read:records", "write:propose"], &[&profile])
        .await?;
    for (i, (format, filename, mib)) in [
        ("pdf", "synthetic.pdf", 256),
        ("image", "synthetic.png", 256),
        ("ccda", "synthetic.xml", 256),
        ("fhir_json", "synthetic.json", 64),
        ("fhir_ndjson", "synthetic.ndjson", 64),
    ]
    .into_iter()
    .enumerate()
    {
        let cap = mib * 1024 * 1024;
        let mut args = json!({
            "profile": profile, "purpose": "document", "format": format, "filename": filename,
            "bytes": cap + 1, "sha256": "0".repeat(64),
            "request_id": format!("c52c1939-a477-4cd5-a0a8-d449a7a0f8{:02}", i)
        });
        assert_eq!(
            mcp.call("begin_import", args.clone()).await?.code(),
            Some("bad_input"),
            "{format}"
        );
        if i < 4 {
            // Failed declarations did not reserve any of this token's four staging slots.
            args["bytes"] = json!(cap);
            assert_eq!(
                mcp.ok("begin_import", args).await?["data"]["status"],
                "staging",
                "{format}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn document_transfer_rejects_invalid_declarations_and_bytes() -> anyhow::Result<()> {
    let api = Client::new()?;
    let profile = api.new_relative().await?;
    let (_, plain) = api
        .token(json!({"scopes": ["read:records", "write:propose"], "profiles": [&profile]}))
        .await?;
    let mcp = Mcp::new(&plain)?;
    let bytes = b"Fake image from a synthetic fixture";
    let declare = json!({
        "profile": profile, "purpose": "document", "format": "image", "filename": "synthetic.png",
        "bytes": bytes.len(), "sha256": sha256_hex(bytes)?,
        "request_id": "1cda8b4d-f67c-4ecf-a384-bba5d3fccf72"
    });
    for (field, value) in [
        ("filename", json!("../synthetic.png")),
        ("url", json!("https://example.invalid/synthetic.png")),
        ("purpose", json!("genome")),
    ] {
        let mut bad = declare.clone();
        bad[field] = value;
        let error = mcp.call("begin_import", bad).await?;
        assert_eq!(error.code(), Some("bad_input"));
        assert!(!error.sc.to_string().contains("synthetic.png"));
    }
    let narrow = api
        .mcp(&["read:labs", "write:propose"], &[&profile])
        .await?;
    assert_eq!(
        narrow.call("begin_import", declare.clone()).await?.code(),
        Some("scope_missing")
    );

    let transfer = mcp.ok("begin_import", declare.clone()).await?;
    let transfer = transfer["data"]["transfer_id"]
        .as_str()
        .context("transfer id")?;
    let submit = json!({
        "profile": profile, "transfer_id": transfer, "request_id": "66bd7005-af21-4c3f-9dab-2e4274456cec"
    });
    let incomplete = mcp.call("submit_import", submit.clone()).await?;
    assert_eq!(incomplete.code(), Some("bad_input"));
    assert!(
        incomplete.sc["message"]
            .as_str()
            .is_some_and(|m| m.contains("incomplete"))
    );
    let mut chunk = json!({
        "profile": profile, "transfer_id": transfer, "request_id": "6d6317fa-162e-438d-91ea-c8f0c59474b3",
        "offset": 1, "bytes_base64": STANDARD.encode(bytes)
    });
    let offset = mcp.call("append_import_chunk", chunk.clone()).await?;
    assert_eq!(offset.sc["next_offset"], 0);
    chunk["offset"] = json!(0);
    chunk["bytes_base64"] = json!(STANDARD.encode([bytes.as_slice(), b"!"].concat()));
    let oversized = mcp.call("append_import_chunk", chunk.clone()).await?;
    assert_eq!(oversized.code(), Some("bad_input"));
    assert!(
        oversized.sc["message"]
            .as_str()
            .is_some_and(|m| m.contains("size"))
    );
    chunk["bytes_base64"] = json!(STANDARD.encode(bytes));
    mcp.ok("append_import_chunk", chunk.clone()).await?;
    chunk["bytes_base64"] = json!(STANDARD.encode(b"abc"));
    assert_eq!(
        mcp.call("append_import_chunk", chunk).await?.code(),
        Some("idempotency_conflict")
    );
    let invalid = mcp.call("submit_import", submit).await?;
    assert_eq!(invalid.code(), Some("bad_input"));
    assert!(
        invalid.sc["message"]
            .as_str()
            .is_some_and(|m| m.contains("format"))
    );
    let staged = mcp
        .ok(
            "get_import_status",
            json!({"profile": profile, "transfer_id": transfer}),
        )
        .await?;
    assert_eq!(staged["data"]["status"], "staging");
    assert_eq!(staged["data"]["next_offset"], bytes.len());

    let mut bad_hash = declare.clone();
    bad_hash["request_id"] = json!("1cda8b4d-f67c-4ecf-a384-bba5d3fccf73");
    bad_hash["sha256"] = json!("0".repeat(64));
    let transfer = mcp.ok("begin_import", bad_hash).await?;
    let id = &transfer["data"]["transfer_id"];
    mcp.ok(
        "append_import_chunk",
        json!({
            "profile": profile, "transfer_id": id, "request_id": "6d6317fa-162e-438d-91ea-c8f0c59474b4",
            "offset": 0, "bytes_base64": STANDARD.encode(bytes)
        }),
    )
    .await?;
    let mismatch = mcp
        .call(
            "submit_import",
            json!({
                "profile": profile, "transfer_id": id, "request_id": "66bd7005-af21-4c3f-9dab-2e4274456ced"
            }),
        )
        .await?;
    assert_eq!(mismatch.code(), Some("bad_input"));
    assert!(
        mismatch.sc["message"]
            .as_str()
            .is_some_and(|m| m.contains("checksum"))
    );

    // This test makes more calls than the rate bucket's burst of 20; refill it so the quota checks
    // below never meet rate_limited on a fast machine.
    psql(&format!(
        "update mcp_rate set tokens = 20 from api_token t where mcp_rate.token_id = t.id and t.prefix = '{}'",
        &plain[..15]
    ))?;
    // The two rejected files hold two of the token's four slots. Fill the rest: the next begin is
    // refused, and its remedy names cancel_import.
    let mut fill = declare.clone();
    for request in [
        "1cda8b4d-f67c-4ecf-a384-bba5d3fccf74",
        "1cda8b4d-f67c-4ecf-a384-bba5d3fccf75",
    ] {
        fill["request_id"] = json!(request);
        mcp.ok("begin_import", fill.clone()).await?;
    }
    fill["request_id"] = json!("1cda8b4d-f67c-4ecf-a384-bba5d3fccf76");
    let full = mcp.call("begin_import", fill.clone()).await?;
    assert_eq!(full.code(), Some("staging_quota"));
    assert!(full.sc.to_string().contains("cancel_import"), "{}", full.sc);
    // Cancelling the checksum failure frees its slot at once; cancelling again is the same answer.
    let cancel = json!({"profile": profile, "transfer_id": id});
    for _ in 0..2 {
        let cancelled = mcp.ok("cancel_import", cancel.clone()).await?;
        assert_eq!(cancelled["data"]["status"], "cancelled");
    }
    assert_eq!(
        mcp.call("get_import_status", cancel).await?.code(),
        Some("unknown")
    );
    mcp.ok("begin_import", fill).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn submit_and_approve_fhir_json_with_a_late_resource_type() -> anyhow::Result<()> {
    let api = Client::new()?;
    let profile = api.new_relative().await?;
    let mcp = api
        .mcp(&["read:records", "write:propose"], &[&profile])
        .await?;
    let narrative = format!(
        r#"<div xmlns="http://www.w3.org/1999/xhtml">{}</div>"#,
        "x".repeat(5000)
    );
    let bundle = serde_json::to_vec(&json!({
        "id": "synthetic-late-type",
        "type": "collection",
        "entry": [{"resource": {
            "id": "synthetic-patient",
            "text": {"status": "generated", "div": narrative},
            "resourceType": "Patient"
        }}],
        "resourceType": "Bundle"
    }))?;
    let filename = "Synthetic late resource type.json";
    let staged = mcp
        .ok(
            "begin_import",
            json!({
                "profile": profile, "purpose": "document", "format": "fhir_json",
                "filename": filename, "bytes": bundle.len(),
                "sha256": sha256_hex(&bundle)?, "request_id": "c52c1939-a477-4cd5-a0a8-d449a7a0fd01",
            }),
        )
        .await?;
    let transfer = &staged["data"]["transfer_id"];
    mcp.ok(
        "append_import_chunk",
        json!({
            "profile": profile, "transfer_id": transfer, "request_id": "c52c1939-a477-4cd5-a0a8-d449a7a0fd02",
            "offset": 0, "bytes_base64": STANDARD.encode(&bundle),
        }),
    )
    .await?;
    let queued = mcp
        .ok(
            "submit_import",
            json!({
                "profile": profile, "transfer_id": transfer, "request_id": "c52c1939-a477-4cd5-a0a8-d449a7a0fd03",
            }),
        )
        .await?;
    let proposal = queued["data"]["proposal_id"]
        .as_str()
        .context("proposal id")?;
    api.post(&format!("/api/review/{proposal}/accept"), &json!({}))
        .await?
        .expect(200)?;
    let status = mcp
        .ok(
            "get_import_status",
            json!({"profile": profile, "transfer_id": transfer}),
        )
        .await?;
    assert_eq!(status["data"]["status"], "accepted");
    let jobs = api.get("/api/jobs?limit=200").await?.expect(200)?.json;
    let job_id = jobs["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|job| job["filename"] == filename && job["kind"] == "import.fhir_bundle")
        .and_then(|job| job["id"].as_i64())
        .context("FHIR job for the approved file")?;
    let jobs = api.wait_jobs(&[job_id]).await?;
    assert_eq!(jobs[0]["state"], "done", "{jobs:?}");
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn daily_wearables_need_review_and_correct_one_cited_row() -> anyhow::Result<()> {
    let api = Client::new()?;
    let profile = api.new_relative().await?;
    let mcp = api
        .mcp(&["read:wearables", "write:propose"], &[&profile])
        .await?
        .modern();
    let csv = concat!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
        "2026-03-29,hrv_rmssd,median,38.5,ms,Sample phone,apple_health,rmssd,2,null,Europe/Madrid,night,0.5,8,false\n",
        "2026-03-30,hrv_rmssd,median,null,ms,Sample phone,apple_health,rmssd,2,null,Europe/Madrid,night,null,null,false\n"
    );
    let catalog =
        json!({"profile": profile, "view": "derived", "from": "2026-03-29", "to": "2026-03-30"});
    assert_eq!(
        mcp.ok("get_wearables", catalog.clone()).await?["data"]["series"],
        json!([])
    );
    let declaration = json!({
        "profile": profile, "purpose": "wearable_derived_import", "format": "wearable_daily_csv",
        "filename": "sample.csv", "bytes": csv.len(), "sha256": sha256_hex(csv.as_bytes())?,
        "request_id": "e040d194-3aa0-4a74-948a-7effe301be10"
    });
    let staged = mcp.ok("begin_import", declaration).await?;
    let transfer = &staged["data"]["transfer_id"];
    mcp.ok(
        "append_import_chunk",
        json!({
            "profile": profile, "transfer_id": transfer, "request_id": "e040d194-3aa0-4a74-948a-7effe301be11",
            "offset": 0, "bytes_base64": STANDARD.encode(csv)
        }),
    )
    .await?;
    let queued = mcp
        .ok(
            "submit_import",
            json!({
                "profile": profile, "transfer_id": transfer, "request_id": "e040d194-3aa0-4a74-948a-7effe301be12"
            }),
        )
        .await?;
    let proposal = queued["data"]["proposal_id"].as_str().context("proposal")?;
    let preview = api
        .get(&format!("/api/imports/review/{proposal}"))
        .await?
        .expect(200)?;
    assert_eq!(preview.json["daily"]["missing"], 1);
    assert_eq!(
        mcp.ok("get_wearables", catalog.clone()).await?["data"]["series"],
        json!([])
    );
    api.post(&format!("/api/review/{proposal}/accept"), &json!({}))
        .await?
        .expect(200)?;
    let id = mcp.ok("get_wearables", catalog).await?["data"]["series"][0]["id"].clone();
    assert!(id.is_string());
    let query = json!({
        "profile": profile, "view": "series", "from": "2026-03-29", "to": "2026-03-30",
        "metric": "hrv_rmssd", "statistic": "median", "derived_series": id, "limit": 1
    });
    let first = mcp.ok("get_wearables", query.clone()).await?;
    // The missing day says so: an explicit null, never an absent field.
    assert_eq!(
        first["data"]["items"][0].get("value"),
        Some(&Value::Null),
        "{first}"
    );
    assert_eq!(first["data"]["method"]["boundary"], "night");
    let mut page_two = query.clone();
    page_two["cursor"] = first["next_cursor"].clone();
    assert!(page_two["cursor"].is_string(), "{first}");
    let second = mcp.ok("get_wearables", page_two).await?;
    let item = &second["data"]["items"][0];
    assert_eq!(item["value"], 38.5);
    assert_eq!(item["coverage"], 0.5);
    let citation = mcp.ok("get_source", json!({"src_id": item["src"]})).await?;
    assert_eq!(citation["data"]["location"]["row"], 2);
    assert_eq!(citation["data"]["status"], "current");
    let mut correction = json!({
        "profile": profile, "request_id": "e040d194-3aa0-4a74-948a-7effe301be13", "op": "correct",
        "record_kind": "wearable_derived_day", "target": {"id": item["id"], "version": item["version"]},
        "fields": {"value": 41}, "reason": "Synthetic transcription correction"
    });
    let result = mcp.ok("propose_change", correction.clone()).await?;
    let proposal = result["data"]["proposal_id"]
        .as_str()
        .context("correction proposal")?;
    api.post(&format!("/api/review/{proposal}/accept"), &json!({}))
        .await?
        .expect(200)?;
    correction["request_id"] = json!("e040d194-3aa0-4a74-948a-7effe301be14");
    assert_eq!(
        mcp.call("propose_change", correction).await?.code(),
        Some("stale_version")
    );
    let mut both = query;
    both["limit"] = json!(2);
    let revised = mcp.ok("get_wearables", both).await?;
    assert_eq!(
        revised["data"]["items"][0].get("value"),
        Some(&Value::Null),
        "{revised}"
    );
    assert_eq!(revised["data"]["items"][1]["value"].as_f64(), Some(41.0));
    assert_eq!(revised["data"]["items"][1]["src"], item["src"]);
    assert_ne!(revised["data"]["items"][1]["version"], item["version"]);
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn daily_wearables_apply_provider_terms_and_sensitivity_before_disclosure()
-> anyhow::Result<()> {
    let api = Client::new()?;
    let profile = api.new_relative().await?;
    let root = format!("/api/profiles/{profile}/wearables/derived");
    let mut ids = Vec::new();
    for (label, provider, sensitive) in [
        ("Mixed vendor input", "apple_health|oura", false),
        ("Private phone input", "apple_health", true),
    ] {
        let csv = format!(
            "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n\
             2026-04-01,steps,sum,780,count,{label},{provider},step-sum,1,null,UTC,day,0.55,9,{sensitive}\n"
        );
        let mut body = json!({"filename": "synthetic-steps.csv", "csv": csv});
        let preview = api
            .post(&format!("{root}/preview"), &body)
            .await?
            .expect(200)?;
        body["checksum"] = preview.json["checksum"].clone();
        let saved = api
            .post(&format!("{root}/import"), &body)
            .await?
            .expect(200)?;
        ids.push(saved.json["id"].clone());
    }
    let token = api.mcp(&["read:wearables"], &[&profile]).await?;
    let catalogue =
        json!({"profile": profile, "view": "derived", "from": "2026-04-01", "to": "2026-04-01"});
    assert_eq!(
        token.ok("get_wearables", catalogue.clone()).await?["data"]["series"],
        json!([])
    );
    let mut query = json!({
        "profile": profile, "view": "series", "from": "2026-04-01", "to": "2026-04-01",
        "metric": "steps", "statistic": "sum", "derived_series": ids[0]
    });
    let withheld = token.ok("get_wearables", query.clone()).await?;
    assert_eq!(withheld["withheld"]["vendor_terms"], 1);
    assert_eq!(withheld["data"]["items"], json!([]));
    assert!(withheld["data"].get("method").is_none());
    assert!(!withheld.to_string().contains("Mixed vendor input"));

    query["derived_series"] = ids[1].clone();
    assert_eq!(
        token.call("get_wearables", query.clone()).await?.code(),
        Some("unknown")
    );
    let scoped = api
        .mcp(&["read:wearables", "read:sensitive"], &[&profile])
        .await?;
    let visible = scoped.ok("get_wearables", catalogue).await?;
    assert_eq!(visible["data"]["series"].as_array().map(Vec::len), Some(1));
    assert_eq!(visible["data"]["series"][0]["id"], ids[1]);
    assert_eq!(
        scoped.ok("get_wearables", query).await?["data"]["items"][0]["value"].as_f64(),
        Some(780.0)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn clinical_archive_sidecar_uses_reviewed_transfer() -> anyhow::Result<()> {
    let api = Client::new()?;
    let profile = api.new_relative().await?;
    let ordinary = ["read:records", "write:propose"];
    let restricted = api.mcp(&ordinary, &[&profile]).await?;
    let (_, token) = api
        .token(json!({
            "scopes": ["read:records", "read:sensitive", "write:propose"],
            "profiles": [&profile],
            "identity_mode": "full"
        }))
        .await?;
    let agent = Mcp::new(&token)?;
    let bytes = b"{\"schema\":\"ownhealth.clinical-archive/v1\"}\n{\"kind\":\"condition\",\"source\":{\"sha256\":\"0000000000000000000000000000000000000000000000000000000000000000\",\"page\":1},\"fields\":{\"text\":\"Synthetic diagnosis\"}}\n";
    let filename = "synthetic-archive.jsonl";
    let declare = json!({
        "profile": profile, "purpose": "document", "format": "clinical_archive_jsonl", "filename": filename,
        "bytes": bytes.len(), "sha256": sha256_hex(bytes)?,
        "request_id": "697fa2cd-371b-4656-8c41-4affe1c42221"
    });
    assert_eq!(
        restricted
            .call("begin_import", declare.clone())
            .await?
            .code(),
        Some("scope_missing")
    );
    let transfer = agent.ok("begin_import", declare).await?;
    let id = &transfer["data"]["transfer_id"];
    agent.ok("append_import_chunk", json!({
        "profile":profile, "transfer_id":id, "request_id":"697fa2cd-371b-4656-8c41-4affe1c42222",
        "offset":0, "bytes_base64":STANDARD.encode(bytes)
    })).await?;
    let submit = json!({"profile":profile, "transfer_id":id, "request_id":"697fa2cd-371b-4656-8c41-4affe1c42223"});
    let first = agent.ok("submit_import", submit.clone()).await?;
    let proposal = first["data"]["proposal_id"]
        .as_str()
        .context("proposal id")?;
    assert_eq!(
        first["data"],
        agent.ok("submit_import", submit).await?["data"]
    );
    api.post(&format!("/api/review/{proposal}/accept"), &json!({}))
        .await?
        .expect(200)?;
    let catalog = agent
        .ok(
            "list_documents",
            json!({"profile":profile, "query":filename}),
        )
        .await?;
    assert_eq!(
        catalog["data"]["documents"][0]["filename"]["text"],
        filename
    );
    let browser = api
        .get(&format!("/api/profiles/{profile}/documents"))
        .await?
        .expect(200)?;
    let doc = browser.json["items"][0]["id"]
        .as_str()
        .context("document id")?;
    let preview = api
        .get(&format!("/api/documents/{doc}/archive"))
        .await?
        .expect(200)?;
    assert_eq!(preview.json["rows"][0]["outcome"], "source_unavailable");
    Ok(())
}
