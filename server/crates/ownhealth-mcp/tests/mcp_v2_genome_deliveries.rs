//! MCP: `list_genome_deliveries`, `get_genome_asset` and the reviewed `genome_delivery` and
//! `genome_asset` changes. Files follow read:genome, read:genome_raw, read:sensitive with the agents
//! switch, and the minor rule; no answer carries a path, a root or a storage id. Synthetic data only.

mod common;

use anyhow::Context;
use common::*;
use ownhealth_core::access::Principal;
use ownhealth_genome::delivery as gd;
use ownhealth_mcp::tools::change;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use uuid::Uuid;

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

const BAM: &[u8] = b"synthetic alignment bytes";

struct Lab {
    dir: tempfile::TempDir,
    roots: Vec<(String, PathBuf)>,
}

fn lab() -> anyhow::Result<Lab> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir_all(dir.path().join("run1"))?;
    std::fs::write(dir.path().join("run1/sample.bam"), BAM)?;
    let roots = vec![("lab".to_string(), dir.path().to_path_buf())];
    Ok(Lab { dir, roots })
}

fn manifest(sample: &str) -> Vec<u8> {
    json!({
        "schema": gd::MANIFEST_SCHEMA,
        "subject": {"sample_id": sample},
        "delivery": {"supplier": "LabNorte", "assay": "wgs", "build": "GRCh38", "received_on": "2026-03"},
        "files": [
            {"key": "bam", "role": "alignment", "size": BAM.len(), "sha256": sha_hex(BAM),
             "location": {"root": "lab", "path": "run1/sample.bam"}},
            {"key": "reads", "role": "raw_reads", "label": "Lane 1 reads"},
            {"key": "report", "role": "report", "label": "Carrier report"}
        ]
    })
    .to_string()
    .into_bytes()
}

fn no_path(lab: &Lab, v: &Value) {
    let text = v.to_string();
    for leak in ["run1", "sample.bam", "lab:", "location", "storage_id", "\"gs_"] {
        assert!(!text.contains(leak), "{leak} in {text}");
    }
    assert!(!text.contains(&lab.dir.path().display().to_string()));
}

fn roles(items: &Value) -> Vec<String> {
    items[0]["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["role"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn files_follow_the_genome_scopes_switches_and_minor_rule() -> R {
    let w = world().await?;
    let lab = lab()?;
    let mut c = w.conn().await?;
    gd::import_manifest(&mut c, &lab.roots, w.pid("alex"), &manifest("LN-SAMPLE-7"), &[], None).await?;
    gd::import_manifest(&mut c, &lab.roots, w.pid("lucia"), &manifest("LN-SAMPLE-9"), &[], None).await?;
    drop(c);

    // every scope, agents switch off: the report waits for it
    let mcp = w.connect(&w.tok().await?).await?;
    let ans = mcp
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok();
    let items = &ans["data"]["items"];
    assert_eq!(items.as_array().map(Vec::len), Some(1), "{ans}");
    assert_eq!(roles(items), ["raw_reads", "alignment"]);
    assert_eq!(ans["withheld"]["sensitive"], 1, "{ans}");
    assert_eq!(items[0]["sample_id"]["text"], "LN-SAMPLE-7");
    assert_eq!(items[0]["supplier"]["trust"], "untrusted_text", "{ans}");
    assert_eq!(items[0]["received_on"], "2026-03");
    no_path(&lab, &ans);

    w.set_switch("alex", true).await?;
    let ans = mcp
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok();
    assert_eq!(roles(&ans["data"]["items"]), ["raw_reads", "alignment", "report"]);

    // the full file, by its handle
    let bam = ans["data"]["items"][0]["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["role"] == "alignment")
        .and_then(|a| a["id"].as_str())
        .context("bam id")?
        .to_string();
    let file = mcp
        .call("get_genome_asset", json!({"profile": "alex", "asset_id": bam}))
        .await?
        .ok();
    let asset = &file["data"]["asset"];
    assert_eq!(asset["sha256"], sha_hex(BAM));
    assert_eq!(asset["storage"], "reference");
    assert_eq!(asset["delivery"]["build"], "GRCh38");
    no_path(&lab, &file);

    // without read:genome_raw: raw files are counted, never named, and unknown by handle
    let no_raw = w.connect(&w.tok_scopes(without(&["read:genome_raw"])).await?).await?;
    let ans = no_raw
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok();
    assert_eq!(roles(&ans["data"]["items"]), ["report"]);
    assert!(ans["withheld"]["by_scope"].to_string().contains("genome_raw"), "{ans}");
    let hidden = no_raw
        .call("get_genome_asset", json!({"profile": "alex", "asset_id": bam}))
        .await?
        .err();
    assert_eq!(hidden["code"], "unknown");
    let missing = no_raw
        .call(
            "get_genome_asset",
            json!({"profile": "alex", "asset_id": Uuid::new_v4()}),
        )
        .await?
        .err();
    assert_eq!(hidden, missing);

    // without read:genome the tools are not there at all
    let no_genome = w
        .connect(&w.tok_scopes(without(&["read:genome", "read:genome_raw"])).await?)
        .await?;
    assert!(
        no_genome
            .call("list_genome_deliveries", json!({"profile": "alex"}))
            .await?
            .is_error
    );

    // pseudonymous: opaque ids and no sample id
    let pseudo = w
        .connect(
            &w.token(Tok {
                identity_mode: "pseudonymous",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let ans = pseudo
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok();
    let d = &ans["data"]["items"][0];
    assert!(d.get("sample_id").is_none(), "{d}");
    assert!(d["id"].as_str().is_some_and(|id| Uuid::parse_str(id).is_err()), "{d}");

    // a minor's reports stay with the minor rule, whatever the switches say
    w.set_switch("lucia", true).await?;
    let minor = w
        .connect(
            &w.token(Tok {
                profiles: vec!["lucia"],
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let ans = minor
        .call("list_genome_deliveries", json!({"profile": "lucia"}))
        .await?
        .ok();
    assert_eq!(roles(&ans["data"]["items"]), ["raw_reads", "alignment"]);
    assert_eq!(ans["withheld"]["minor_rule"], 1, "{ans}");
    Ok(())
}

async fn propose(mcp: &Client, args: Value) -> anyhow::Result<Uuid> {
    let ans = mcp.call("propose_change", args).await?.ok();
    assert_eq!(ans["data"]["status"], "queued_for_review", "{ans}");
    Ok(ans["data"]["proposal_id"].as_str().context("proposal id")?.parse()?)
}

async fn accept(w: &World, reviewer: &Principal, id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let mut tx = w.db.pool.begin().await?;
    let ids = change::accept_queued(&mut tx, &w.rt, reviewer, id, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    tx.commit().await?;
    Ok(ids)
}

#[tokio::test]
async fn agents_propose_deliveries_and_files_that_the_owner_reviews() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let dataset = add_dataset(&mut c, w.pid("alex")).await?;
    sqlx::query("update profile set genome_sensitive_ui = true where id = $1")
        .bind(w.pid("alex"))
        .execute(&mut *c)
        .await?;
    drop(c);
    w.set_switch("alex", true).await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let viewer = Principal::session(w.user("sam"), w.family.household_id);
    let mcp = w.connect(&w.tok().await?).await?;

    let add = propose(
        &mcp,
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_delivery", "op": "add",
            "fields": {"sample_id": "LN-SAMPLE-7", "assay": "wgs", "supplier": "LabNorte", "build": "GRCh38",
                       "received_on": "2026-05", "dataset_ids": [dataset]}
        }),
    )
    .await?;
    // nothing is recorded before review, and a viewer cannot accept
    let ans = mcp
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok();
    assert_eq!(ans["data"]["items"], json!([]));
    assert!(accept(&w, &viewer, add).await.is_err());
    let ids = accept(&w, &owner, add).await?;
    assert_eq!(ids.len(), 1);
    let ans = mcp
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok();
    let d = ans["data"]["items"][0].clone();
    assert_eq!(d["datasets"][0]["id"], dataset.to_string());
    let delivery = d["id"].as_str().context("delivery id")?.to_string();
    let src: String =
        sqlx::query_scalar("select s.kind from genome_delivery g join src s on s.id = g.src_id where g.id = $1")
            .bind(ids[0])
            .fetch_one(&w.db.pool)
            .await?;
    assert_eq!(src, "agent_proposal");

    // a file: proposed, reviewed, recorded as listed only
    let file = propose(
        &mcp,
        json!({
            "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_asset", "op": "add",
            "fields": {"delivery_id": delivery, "role": "report", "label": "Carrier report",
                       "byte_size": 2048, "sha256": "ef".repeat(32)}
        }),
    )
    .await?;
    accept(&w, &owner, file).await?;
    let ans = mcp
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok();
    let a = &ans["data"]["items"][0]["assets"][0];
    assert_eq!(
        (a["role"].as_str(), a["storage"].as_str()),
        (Some("report"), Some("unavailable")),
        "{ans}"
    );

    // files never change; a raw file needs read:genome_raw
    let correct = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_asset", "op": "correct",
                   "target": {"id": a["id"], "version": "v"}, "reason": "Wrong size", "fields": {"byte_size": 1}}),
        )
        .await?
        .err();
    assert_eq!(correct["code"], "bad_input", "{correct}");
    let no_raw = w.connect(&w.tok_scopes(without(&["read:genome_raw"])).await?).await?;
    let raw = no_raw
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_asset", "op": "add",
                   "fields": {"delivery_id": delivery, "role": "alignment"}}),
        )
        .await?
        .err();
    assert!(raw.to_string().contains("read:genome_raw"), "{raw}");

    // a correction keeps the delivery's id and its files, and checks the version
    let fix = json!({
        "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_delivery", "op": "correct",
        "target": {"id": delivery, "version": d["version"]}, "reason": "Lab renamed",
        "fields": {"supplier": "LabNorte Genómica"}
    });
    let first = propose(&mcp, fix.clone()).await?;
    let mut second = fix;
    second["request_id"] = json!(Uuid::new_v4());
    let second = propose(&mcp, second).await?;
    accept(&w, &owner, first).await?;
    assert!(
        accept(&w, &owner, second).await.is_err(),
        "a stale correction must fail"
    );
    let ans = mcp
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok();
    let d = &ans["data"]["items"][0];
    assert_eq!(d["id"], delivery.as_str());
    assert_eq!(d["supplier"]["text"], "LabNorte Genómica");
    assert_eq!(d["revisions"], 2);
    assert_eq!(d["assets"].as_array().map(Vec::len), Some(1));

    let retract = propose(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_delivery", "op": "retract",
               "target": {"id": delivery, "version": d["version"]}, "reason": "Entered in error"}),
    )
    .await?;
    accept(&w, &owner, retract).await?;
    let ans = mcp
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok();
    assert_eq!(ans["data"]["items"], json!([]));
    Ok(())
}
