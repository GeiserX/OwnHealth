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

async fn list_page(mcp: &Client, cursor: Option<&str>) -> anyhow::Result<Value> {
    let mut args = json!({"profile": "alex", "limit": 1});
    if let Some(c) = cursor {
        args["cursor"] = json!(c);
    }
    Ok(mcp.call("list_genome_deliveries", args).await?.ok())
}

async fn first_delivery(mcp: &Client) -> anyhow::Result<Value> {
    Ok(mcp
        .call("list_genome_deliveries", json!({"profile": "alex"}))
        .await?
        .ok()["data"]["items"][0]
        .clone())
}

/// A paged list keeps the time of its first page: a delivery corrected, and a file retracted, between
/// two pages still show on the next page as they stood, with the dataset link they had then.
#[tokio::test]
async fn later_pages_show_each_delivery_as_it_stood_at_the_first_page() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let dataset = add_dataset(&mut c, w.pid("alex")).await?;
    drop(c);
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mcp = w.connect(&w.tok().await?).await?;

    let add = |sample: &str, supplier: &str, datasets: Value| {
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_delivery", "op": "add",
               "fields": {"sample_id": sample, "assay": "wgs", "supplier": supplier, "build": "GRCh38",
                          "dataset_ids": datasets}})
    };
    let older = propose(&mcp, add("LN-SAMPLE-7", "LabNorte", json!([dataset]))).await?;
    accept(&w, &owner, older).await?;
    let d = first_delivery(&mcp).await?;
    let delivery = d["id"].as_str().context("delivery id")?.to_string();
    let file = propose(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_asset", "op": "add",
               "fields": {"delivery_id": delivery, "role": "alignment", "byte_size": 10, "sha256": "ab".repeat(32)}}),
    )
    .await?;
    let file = accept(&w, &owner, file).await?[0].to_string();
    let newer = propose(&mcp, add("LS-SAMPLE-1", "LabSur", json!([]))).await?;
    accept(&w, &owner, newer).await?;

    let page1 = list_page(&mcp, None).await?;
    assert_eq!(page1["data"]["items"][0]["supplier"]["text"], "LabSur", "{page1}");
    let cursor = page1["next_cursor"].as_str().context("next_cursor")?.to_string();

    // between the pages: the older delivery is corrected (renamed, link dropped) and its file retracted
    let version = mcp
        .call("get_genome_asset", json!({"profile": "alex", "asset_id": file}))
        .await?
        .ok()["data"]["asset"]["version"]
        .clone();
    let fix = propose(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_delivery", "op": "correct",
               "target": {"id": delivery, "version": d["version"]}, "reason": "Lab renamed",
               "fields": {"supplier": "LabNorte Genómica", "dataset_ids": []}}),
    )
    .await?;
    accept(&w, &owner, fix).await?;
    let gone = propose(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_asset", "op": "retract",
               "target": {"id": file, "version": version}, "reason": "Wrong file"}),
    )
    .await?;
    accept(&w, &owner, gone).await?;

    let page2 = list_page(&mcp, Some(&cursor)).await?;
    let items = page2["data"]["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        items.len(),
        1,
        "the corrected delivery must not vanish from the next page: {page2}"
    );
    let d = &items[0];
    assert_eq!(d["id"], delivery.as_str());
    assert_eq!(d["supplier"]["text"], "LabNorte", "{page2}");
    assert_eq!(d["revisions"], 1);
    assert_eq!(d["datasets"][0]["id"], dataset.to_string());
    assert_eq!(d["assets"][0]["id"], file.as_str());

    // a fresh list reads now: the second revision, no link, no file
    let now = first_delivery(&mcp).await?;
    let now = if now["id"] == delivery.as_str() {
        now
    } else {
        mcp.call("list_genome_deliveries", json!({"profile": "alex"}))
            .await?
            .ok()["data"]["items"][1]
            .clone()
    };
    assert_eq!(now["supplier"]["text"], "LabNorte Genómica", "{now}");
    assert_eq!(now["revisions"], 2);
    assert_eq!(now["datasets"], json!([]));
    assert_eq!(now["assets"], json!([]));
    Ok(())
}

#[tokio::test]
async fn proposed_text_is_plain_and_errors_name_the_field() -> R {
    let w = world().await?;
    let lab = lab()?;
    let mut c = w.conn().await?;
    gd::import_manifest(&mut c, &lab.roots, w.pid("alex"), &manifest("LN-SAMPLE-7"), &[], None).await?;
    drop(c);
    let mcp = w.connect(&w.tok().await?).await?;
    let delivery = first_delivery(&mcp).await?["id"]
        .as_str()
        .context("delivery id")?
        .to_string();
    let base = json!({"sample_id": "LN-SAMPLE-8", "assay": "wgs", "supplier": "LabNorte", "build": "GRCh38"});
    let file = json!({"delivery_id": delivery, "role": "other"});
    let cases = [
        ("genome_asset", &file, "label", "Report\u{7}A"),
        ("genome_asset", &file, "pipeline_version", "aligner\u{7}9"),
        ("genome_asset", &file, "reference_version", "\u{1b}[31mGRCh38"),
        ("genome_delivery", &base, "revision", "v1\nline2"),
        ("genome_delivery", &base, "source_ref", "LN\u{b}1"),
        ("genome_delivery", &base, "sample_id", "LN\u{1}7"),
        ("genome_delivery", &base, "supplier", "Lab\tNorte"),
    ];
    for (kind, fields, field, bad) in cases {
        let mut fields = fields.clone();
        fields[field] = json!(bad);
        let err = mcp
            .call(
                "propose_change",
                json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": kind, "op": "add",
                       "fields": fields}),
            )
            .await?
            .err();
        assert_eq!(err["code"], "bad_input", "{kind}.{field}: {err}");
        let text = err.to_string();
        assert!(
            text.contains(&format!("fields.{field} is invalid")),
            "{kind}.{field}: {text}"
        );
    }
    // a NUL anywhere in a proposal is refused before the domain looks at it
    let mut fields = file.clone();
    fields["label"] = json!("Report\u{0}A");
    let err = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_asset", "op": "add",
                   "fields": fields}),
        )
        .await?
        .err();
    assert_eq!(err["code"], "bad_input", "{err}");
    // nothing was queued
    let queued: i64 =
        sqlx::query_scalar("select count(*) from review_item where profile_id = $1 and kind = 'agent_proposal'")
            .bind(w.pid("alex"))
            .fetch_one(&w.db.pool)
            .await?;
    assert_eq!(queued, 0);
    Ok(())
}

async fn asset_now(mcp: &Client, asset: &str) -> anyhow::Result<ToolRes> {
    mcp.call("get_genome_asset", json!({"profile": "alex", "asset_id": asset}))
        .await
}

#[tokio::test]
async fn a_proposed_file_with_held_bytes_becomes_managed_and_retracts_through_review() -> R {
    let w = world().await?;
    let lab = lab()?;
    let mut c = w.conn().await?;
    let dataset = add_dataset(&mut c, w.pid("alex")).await?;
    gd::import_manifest(&mut c, &lab.roots, w.pid("alex"), &manifest("LN-SAMPLE-7"), &[], None).await?;
    let held: String = sqlx::query_scalar("select encode(facts_blob, 'hex') from genome_dataset where id = $1")
        .bind(dataset)
        .fetch_one(&mut *c)
        .await?;
    drop(c);
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mcp = w.connect(&w.tok().await?).await?;
    let delivery = first_delivery(&mcp).await?["id"]
        .as_str()
        .context("delivery id")?
        .to_string();

    let add = propose(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_asset", "op": "add",
               "fields": {"delivery_id": delivery, "role": "other", "label": "Facts copy", "byte_size": 100,
                          "sha256": held}}),
    )
    .await?;
    let ids = accept(&w, &owner, add).await?;
    let asset = ids[0].to_string();
    let f = asset_now(&mcp, &asset).await?.ok();
    assert_eq!(f["data"]["asset"]["storage"], "managed", "{f}");
    assert_eq!(f["data"]["asset"]["managed_by"], "dataset", "{f}");
    no_path(&lab, &f);

    // a stale version is refused; the right one queues, and only approval retracts
    let stale = mcp
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_asset", "op": "retract",
                   "target": {"id": asset, "version": "v0"}, "reason": "Duplicate"}),
        )
        .await?
        .err();
    assert_eq!(stale["code"], "stale_version", "{stale}");
    let retract = propose(
        &mcp,
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "genome_asset", "op": "retract",
               "target": {"id": asset, "version": f["data"]["asset"]["version"]}, "reason": "Duplicate"}),
    )
    .await?;
    assert_eq!(
        asset_now(&mcp, &asset).await?.ok()["data"]["asset"]["storage"],
        "managed"
    );
    accept(&w, &owner, retract).await?;
    assert_eq!(asset_now(&mcp, &asset).await?.err()["code"], "unknown");
    let status: String = sqlx::query_scalar("select status from genome_asset where id = $1")
        .bind(ids[0])
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(status, "retracted");
    Ok(())
}

#[tokio::test]
async fn deliveries_page_newest_first_by_cursor() -> R {
    let w = world().await?;
    let lab = lab()?;
    let mut c = w.conn().await?;
    let old = gd::import_manifest(&mut c, &lab.roots, w.pid("alex"), &manifest("LN-SAMPLE-7"), &[], None).await?;
    let new = gd::import_manifest(&mut c, &lab.roots, w.pid("alex"), &manifest("LN-SAMPLE-8"), &[], None).await?;
    drop(c);
    let mcp = w.connect(&w.tok().await?).await?;
    let first = mcp
        .call("list_genome_deliveries", json!({"profile": "alex", "limit": 1}))
        .await?
        .ok();
    assert_eq!(first["data"]["items"].as_array().map(Vec::len), Some(1), "{first}");
    assert_eq!(first["data"]["items"][0]["id"], new.to_string());
    let cursor = first["next_cursor"].as_str().context("next_cursor")?.to_string();
    let second = mcp
        .call(
            "list_genome_deliveries",
            json!({"profile": "alex", "limit": 1, "cursor": cursor}),
        )
        .await?
        .ok();
    assert_eq!(second["data"]["items"].as_array().map(Vec::len), Some(1), "{second}");
    assert_eq!(second["data"]["items"][0]["id"], old.to_string());
    assert!(second["next_cursor"].is_null(), "{second}");
    Ok(())
}

/// The source of a profile's delivery, or of its file with `role`.
async fn src_of(w: &World, profile: &str, role: Option<&str>) -> anyhow::Result<String> {
    let sql = match role {
        None => "select src_id from genome_delivery where profile_id = $1 and $2::text is null",
        Some(_) => "select src_id from genome_asset where profile_id = $1 and role = $2",
    };
    Ok(sqlx::query_scalar(sql)
        .bind(w.pid(profile))
        .bind(role)
        .fetch_one(&w.db.pool)
        .await?)
}

/// Whether `get_source` answers for `sid`.
async fn get(mcp: &Client, sid: &str) -> anyhow::Result<bool> {
    Ok(!mcp.call("get_source", json!({"src_id": sid})).await?.is_error)
}

#[tokio::test]
async fn sources_of_deliveries_and_files_follow_the_file_rule() -> R {
    let w = world().await?;
    let lab = lab()?;
    let mut c = w.conn().await?;
    gd::import_manifest(&mut c, &lab.roots, w.pid("alex"), &manifest("LN-SAMPLE-7"), &[], None).await?;
    gd::import_manifest(&mut c, &lab.roots, w.pid("lucia"), &manifest("LN-SAMPLE-9"), &[], None).await?;
    drop(c);
    let delivery = src_of(&w, "alex", None).await?;
    let bam = src_of(&w, "alex", Some("alignment")).await?;
    let report = src_of(&w, "alex", Some("report")).await?;
    let lucia_bam = src_of(&w, "lucia", Some("alignment")).await?;
    let lucia_report = src_of(&w, "lucia", Some("report")).await?;

    // every scope, agents switch off: the report waits for it
    let full = w.connect(&w.tok().await?).await?;
    assert!(get(&full, &delivery).await?);
    assert!(get(&full, &bam).await?);
    assert!(!get(&full, &report).await?);
    w.set_switch("alex", true).await?;
    assert!(get(&full, &report).await?);

    // without read:genome_raw: raw files answer unknown, the report and delivery stay
    let no_raw = w.connect(&w.tok_scopes(without(&["read:genome_raw"])).await?).await?;
    assert!(get(&no_raw, &delivery).await?);
    assert!(!get(&no_raw, &bam).await?);
    assert!(get(&no_raw, &report).await?);

    // without read:genome: nothing of a delivery
    let no_genome = w
        .connect(&w.tok_scopes(without(&["read:genome", "read:genome_raw"])).await?)
        .await?;
    for sid in [&delivery, &bam, &report] {
        assert!(!get(&no_genome, sid).await?, "{sid}");
    }

    // a minor's report stays with the minor rule, whatever the switch says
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
    assert!(get(&minor, &lucia_bam).await?);
    assert!(!get(&minor, &lucia_report).await?);
    Ok(())
}
