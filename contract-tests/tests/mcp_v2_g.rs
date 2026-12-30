//! MCP v2 lane G: `list_genome_comparisons` over both HTTP protocol versions.
//! All data is synthetic.

use std::path::PathBuf;

use anyhow::Context;
use ownhealth_contract_tests::shape::assert_shape;
use ownhealth_contract_tests::{ALL_SCOPES, Client, Mcp, assert_envelope, fixture, psql, uniq};
use reqwest::Method;
use serde_json::{Value, json};

const VCF_HEAD: &str = "##fileformat=VCFv4.1\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> anyhow::Result<Self> {
        let dir = std::env::temp_dir().join(format!("oh-mcp-v2-g-{}", uniq()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn write(&self, name: &str, body: &str) -> anyhow::Result<PathBuf> {
        let path = self.0.join(name);
        std::fs::write(&path, body)?;
        Ok(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn clinvar_row(gene: &str, sig: &str, rev: &str) -> String {
    let (chrom, pos, vid, r, a) = match gene {
        "APOE" => ("19", 44908690, 9917864, "T", "C"),
        _ => ("7", 117559595, 9907105, "A", "G"),
    };
    format!(
        "{chrom}\t{pos}\t{vid}\t{r}\t{a}\t.\t.\tCLNREVSTAT={rev};CLNSIG={sig};GENEINFO={gene}:1\n"
    )
}

async fn import_facts(
    c: &Client,
    profile: &str,
    sample_id: &str,
    clinvar_ver: Option<&str>,
) -> anyhow::Result<()> {
    let mut g: Value = serde_json::from_slice(&fixture("genome/alex-rivera.genome-facts.json")?)?;
    g["subject"]["sample_id"] = json!(sample_id);
    if let Some(ver) = clinvar_ver {
        g["provenance"]["db_versions"]["clinvar"] = json!(ver);
    }
    if let Some(facts) = g["facts"].as_array_mut() {
        for fact in facts {
            match fact["gene"].as_str() {
                Some("CFTR") => {
                    if let Some(v) = fact["variants"].as_array_mut().and_then(|a| a.first_mut()) {
                        v["pos"] = json!(117559595);
                        v["ref"] = json!("A");
                        v["alt"] = json!("G");
                        v["clinvar_variation_id"] = json!(9907105);
                    }
                }
                Some("APOE") => {
                    if let Some(v) = fact["variants"].as_array_mut().and_then(|a| a.first_mut()) {
                        v["pos"] = json!(44908690);
                        v["ref"] = json!("T");
                        v["alt"] = json!("C");
                        v["clinvar_variation_id"] = json!(9917864);
                    }
                }
                _ => {}
            }
        }
    }
    let (_, jobs) = c
        .import(
            profile,
            &[("facts.json", &serde_json::to_vec(&g)?, "application/json")],
        )
        .await?;
    anyhow::ensure!(
        jobs.first().is_some_and(|j| j["state"] == "done"),
        "genome import did not complete: {jobs:?}"
    );
    Ok(())
}

async fn ensure_clinvar_source(c: &Client, vcf_path: &std::path::Path) -> anyhow::Result<String> {
    let list = c.get("/api/inboxes").await?.expect(200)?.json;
    let existing = list
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["kind"] == "clinvar")
        .and_then(|s| s["id"].as_str())
        .map(str::to_owned);
    let cfg = json!({"path": vcf_path.to_str().context("utf8 path")?});
    if let Some(id) = existing {
        c.send(
            Method::PATCH,
            &format!("/api/inboxes/{id}"),
            Some(&json!({"config": cfg, "enabled": true})),
            &[],
        )
        .await?
        .expect(200)?;
        return Ok(id);
    }
    let created = c
        .post(
            "/api/inboxes",
            &json!({"kind": "clinvar", "label": "ClinVar", "config": cfg, "enabled": true}),
        )
        .await?
        .expect(201)?
        .json;
    created["id"]
        .as_str()
        .map(str::to_owned)
        .context("clinvar source id")
}

async fn sync_clinvar(
    c: &Client,
    source_id: &str,
    vcf_path: &std::path::Path,
) -> anyhow::Result<()> {
    let cfg = json!({"path": vcf_path.to_str().context("utf8 path")?});
    c.send(
        Method::PATCH,
        &format!("/api/inboxes/{source_id}"),
        Some(&json!({"config": cfg, "enabled": true})),
        &[],
    )
    .await?
    .expect(200)?;
    let sync = c
        .post(&format!("/api/inboxes/{source_id}/sync"), &json!({}))
        .await?
        .expect(202)?
        .json;
    let job_id = sync["job_id"].as_i64().context("clinvar sync job_id")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let runs = c
            .get(&format!("/api/inboxes/{source_id}/runs"))
            .await?
            .expect(200)?
            .json;
        if let Some(run) = runs
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["job_id"] == job_id && !r["finished_at"].is_null())
        {
            anyhow::ensure!(run["status"] == "ok", "clinvar sync run failed: {run}");
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("clinvar sync job {job_id} did not finish in 60 s: {runs}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

#[tokio::test]
#[ignore = "needs a running backend: contract-tests/run.sh rust"]
async fn v2_genome_comparisons_datasets_events_gating_and_audit() -> anyhow::Result<()> {
    let c = Client::new()?;
    let tmp = TempDir::new()?;
    let rel1 = tmp.write(
        "clinvar_20261005.vcf",
        &format!(
            "##fileDate=20261005\n{VCF_HEAD}{}{}",
            clinvar_row("CFTR", "Pathogenic", "reviewed_by_expert_panel"),
            clinvar_row("APOE", "risk_factor", "no_assertion_criteria_provided"),
        ),
    )?;
    let rel2 = tmp.write(
        "clinvar_20261012.vcf",
        &format!(
            "##fileDate=20261012\n{VCF_HEAD}{}{}",
            clinvar_row(
                "CFTR",
                "Uncertain_significance",
                "criteria_provided,_single_submitter"
            ),
            clinvar_row("APOE", "Pathogenic", "criteria_provided,_single_submitter"),
        ),
    )?;

    // Profiles: p has genome data; no_genome has none; foreign has its own; minor_p tests minor rule.
    let p = c.new_relative().await?;
    let no_genome = c.new_relative().await?;
    let foreign = c.new_relative().await?;
    let minor_p = c
        .relative_named("Synthetic Minor", "2020-04-02", "female")
        .await?;
    import_facts(&c, &p, &format!("GN-A-{p}"), None).await?;
    import_facts(&c, &foreign, &format!("GN-F-{foreign}"), None).await?;
    import_facts(&c, &minor_p, &format!("GN-M-{minor_p}"), None).await?;

    // 1. Token without read:genome cannot discover the tool and gets identical scope_missing
    //    whether or not the profile has genome data.
    let no_genome_tok = c
        .mcp(&["read:summary", "read:labs"], &[&p, &no_genome])
        .await?;
    for modern in [false, true] {
        let mcp = if modern {
            let (_, plain) = c
                .token(
                    json!({"scopes": ["read:summary", "read:labs"], "profiles": [&p, &no_genome]}),
                )
                .await?;
            Mcp::new(&plain)?.modern()
        } else {
            let (_, plain) = c
                .token(
                    json!({"scopes": ["read:summary", "read:labs"], "profiles": [&p, &no_genome]}),
                )
                .await?;
            Mcp::new(&plain)?
        };
        let names = mcp.tool_names().await?;
        assert!(
            !names.iter().any(|n| n == "list_genome_comparisons"),
            "token without read:genome discovered list_genome_comparisons: {names:?}"
        );
        let r_with = mcp
            .call("list_genome_comparisons", json!({"profile": &p}))
            .await?;
        let r_without = mcp
            .call("list_genome_comparisons", json!({"profile": &no_genome}))
            .await?;
        assert_eq!(r_with.code(), Some("scope_missing"));
        assert_eq!(r_without.code(), Some("scope_missing"));
        assert_eq!(r_with.sc, r_without.sc);
        let r_ungranted = mcp
            .call("list_genome_comparisons", json!({"profile": &foreign}))
            .await?;
        assert_eq!(r_ungranted.code(), Some("profile_not_granted"));
    }
    let _ = no_genome_tok;

    // 2. Before any ClinVar run, dataset is awaiting_comparison.
    let (_, genome_only_plain) = c
        .token(json!({"scopes": ["read:genome"], "profiles": [&p], "lang": "en", "identity_mode": "full"}))
        .await?;
    let (_, genome_sens_plain) = c
        .token(json!({"scopes": ["read:genome", "read:sensitive"], "profiles": [&p], "lang": "en", "identity_mode": "full"}))
        .await?;
    let (_, foreign_plain) = c
        .token(json!({"scopes": ["read:genome"], "profiles": [&foreign], "lang": "en", "identity_mode": "full"}))
        .await?;
    let (_, minimal_plain) = c
        .token(json!({"scopes": ["read:genome"], "profiles": [&p], "lang": "en", "identity_mode": "minimal"}))
        .await?;

    let initial = Mcp::new(&genome_only_plain)?
        .ok("list_genome_comparisons", json!({"profile": &p}))
        .await?;
    assert_envelope(&initial)?;
    assert_eq!(initial["data"]["view"], "datasets");
    let init_items = initial["data"]["items"].as_array().context("items")?;
    assert_eq!(init_items.len(), 1);
    assert_eq!(init_items[0]["state"], "awaiting_comparison");
    assert!(init_items[0].get("basis").is_none());
    assert!(init_items[0].get("last_compared_release").is_none());

    // 3. Run ClinVar release 1 (2026-10-05) -> facts_only comparison golden.
    let clinvar_id = ensure_clinvar_source(&c, &rel1).await?;
    sync_clinvar(&c, &clinvar_id, &rel1).await?;

    for modern in [false, true] {
        let mcp = Mcp::new(&genome_only_plain)?;
        let mcp = if modern { mcp.modern() } else { mcp };
        let reply = mcp
            .call("list_genome_comparisons", json!({"profile": &p}))
            .await?;
        assert!(!reply.is_error, "{}", reply.sc);
        assert_envelope(&reply.sc)?;
        assert_shape("mcp_v2_genome_facts_only", &reply.sc)?;
        assert_eq!(reply.sc["data"]["view"], "datasets");
        assert_eq!(reply.sc["data"]["weekly"], true);
        let items = reply.sc["data"]["items"].as_array().context("items")?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["state"], "compared");
        assert_eq!(items[0]["basis"], "facts_only");
        assert_eq!(items[0]["last_compared_release"], "2026-10-05");
        assert_eq!(items[0]["lifecycle"], "current");
        let src = items[0]["src"].as_str().context("dataset src")?;
        let resolved = mcp.ok("get_source", json!({"src_id": src})).await?;
        assert_eq!(resolved["data"]["src_id"], src);
    }

    // 4. Import a second facts file for p (supersedes the first) and run release 2 (2026-10-12).
    import_facts(&c, &p, &format!("GN-A-{p}"), Some("2026-10-06")).await?;
    sync_clinvar(&c, &clinvar_id, &rel2).await?;

    let foreign_ds = Mcp::new(&foreign_plain)?
        .ok("list_genome_comparisons", json!({"profile": &foreign}))
        .await?;
    let foreign_dataset_id = foreign_ds["data"]["items"][0]["id"]
        .as_str()
        .context("foreign dataset id")?
        .to_owned();

    // 5. Datasets view golden + superseded lifecycle + pagination + dataset_id + unknown + bad_input.
    let mcp_full = Mcp::new(&genome_only_plain)?.modern();
    let ds_env = mcp_full
        .ok(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "datasets"}),
        )
        .await?;
    assert_envelope(&ds_env)?;
    assert_shape("mcp_v2_genome_datasets", &ds_env)?;
    let ds_items = ds_env["data"]["items"].as_array().context("datasets")?;
    assert_eq!(
        ds_items.len(),
        2,
        "expected current + superseded datasets: {ds_env}"
    );
    assert_eq!(ds_items[0]["lifecycle"], "current");
    assert_eq!(ds_items[1]["lifecycle"], "superseded");
    let newest_ds_id = ds_items[0]["id"]
        .as_str()
        .context("newest ds id")?
        .to_owned();
    let older_ds_id = ds_items[1]["id"]
        .as_str()
        .context("older ds id")?
        .to_owned();

    // Pagination on datasets view (limit=1) + token-bound cursor rejection.
    let page1 = mcp_full
        .ok(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "datasets", "limit": 1}),
        )
        .await?;
    assert_eq!(page1["data"]["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(page1["data"]["items"][0]["id"], newest_ds_id);
    let cursor = page1["next_cursor"].as_str().context("dataset cursor")?;
    let page2 = mcp_full
        .ok(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "datasets", "limit": 1, "cursor": cursor}),
        )
        .await?;
    assert_eq!(page2["data"]["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(page2["data"]["items"][0]["id"], older_ds_id);
    assert!(page2["next_cursor"].is_null());
    let wrong_tok = Mcp::new(&genome_sens_plain)?
        .call(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "datasets", "limit": 1, "cursor": cursor}),
        )
        .await?;
    assert_eq!(wrong_tok.code(), Some("bad_input"));

    // dataset_id filter + unknown for foreign or missing dataset.
    let one_ds = mcp_full
        .ok(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "datasets", "dataset_id": &older_ds_id}),
        )
        .await?;
    assert_eq!(one_ds["data"]["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(one_ds["data"]["items"][0]["id"], older_ds_id);
    for hidden in [
        foreign_dataset_id.as_str(),
        "00000000-0000-4000-8000-000000000000",
    ] {
        for view in ["datasets", "events"] {
            let reply = mcp_full
                .call(
                    "list_genome_comparisons",
                    json!({"profile": &p, "view": view, "dataset_id": hidden}),
                )
                .await?;
            assert_eq!(reply.code(), Some("unknown"), "view={view} hidden={hidden}");
        }
    }

    // from_release applies to events only (datasets ignore it, invalid dates still fail).
    let ds_with_bound = mcp_full
        .ok(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "datasets", "from_release": "2026-10-13"}),
        )
        .await?;
    assert_eq!(
        ds_with_bound["data"]["items"].as_array().map(Vec::len),
        Some(2)
    );
    for bad in [
        json!({"profile": &p, "view": "invalid"}),
        json!({"profile": &p, "from_release": "2026-02-30"}),
        json!({"profile": &p, "limit": 101}),
        json!({"profile": &p, "cursor": ""}),
        json!({"profile": &p, "unknown_key": true}),
    ] {
        let reply = mcp_full
            .call("list_genome_comparisons", bad.clone())
            .await?;
        assert_eq!(reply.code(), Some("bad_input"), "{bad}");
    }

    // Minimal identity mode: opaque handles + relative imported_at.
    let mcp_min = Mcp::new(&minimal_plain)?.modern();
    // minimal mode takes no slug: it names the profile by its handle
    let min_p = mcp_min.only_handle().await?;
    let min_env = mcp_min
        .ok("list_genome_comparisons", json!({"profile": &min_p}))
        .await?;
    assert_envelope(&min_env)?;
    assert_ne!(min_env["profile"], p);
    let min_id = min_env["data"]["items"][0]["id"]
        .as_str()
        .context("minimal dataset id")?;
    assert!(min_id.starts_with("record_genome_dataset_"), "{min_id}");
    assert!(
        min_env["data"]["items"][0]["imported_at"]
            .as_str()
            .is_some_and(|s| s.contains("as_of")),
        "{}",
        min_env["data"]["items"][0]["imported_at"]
    );
    let min_by_handle = mcp_min
        .ok(
            "list_genome_comparisons",
            json!({"profile": &min_p, "dataset_id": min_id}),
        )
        .await?;
    assert_eq!(min_by_handle["data"]["items"][0]["id"], min_id);
    let min_by_raw = mcp_min
        .call(
            "list_genome_comparisons",
            json!({"profile": &min_p, "dataset_id": &newest_ds_id}),
        )
        .await?;
    assert_eq!(min_by_raw.code(), Some("unknown"));

    // 6. Events view with sensitive events withheld (agents switch off).
    let withheld_reply = mcp_full
        .call(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "events"}),
        )
        .await?;
    assert!(!withheld_reply.is_error, "{}", withheld_reply.sc);
    assert_envelope(&withheld_reply.sc)?;
    assert_shape("mcp_v2_genome_events_withheld", &withheld_reply.sc)?;
    assert_eq!(withheld_reply.sc["data"]["view"], "events");
    let withheld_items = withheld_reply.sc["data"]["items"]
        .as_array()
        .context("withheld items")?;
    assert!(!withheld_items.is_empty(), "CFTR event should be visible");
    assert!(
        withheld_reply.sc["withheld"]["sensitive"]
            .as_i64()
            .unwrap_or(0)
            >= 1,
        "APOE event should be counted in withheld.sensitive: {}",
        withheld_reply.sc
    );
    assert!(!withheld_reply.sc.to_string().contains("APOE"));
    assert!(!withheld_reply.sc.to_string().contains("9917864"));
    assert!(!withheld_reply.text.contains("APOE"));
    assert!(!withheld_reply.text.contains("9917864"));

    // 7. Enable agents switch + read:sensitive -> both CFTR and APOE events visible.
    c.put(
        &format!("/api/profiles/{p}/sensitive"),
        &json!({"agents": true}),
    )
    .await?
    .expect(200)?;

    // Token without read:sensitive still withholds APOE even with agents=true.
    let no_sens_reply = mcp_full
        .call(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "events"}),
        )
        .await?;
    assert!(!no_sens_reply.sc.to_string().contains("APOE"));
    assert!(
        no_sens_reply.sc["withheld"]["sensitive"]
            .as_i64()
            .unwrap_or(0)
            >= 1
    );
    // The withheld counts must not depend on the release bound, or varying it would
    // reveal when the withheld sensitive event happened.
    for bound in ["1900-01-01", "2999-12-31"] {
        let bounded = mcp_full
            .call(
                "list_genome_comparisons",
                json!({"profile": &p, "view": "events", "from_release": bound}),
            )
            .await?;
        assert_eq!(
            bounded.sc["withheld"], no_sens_reply.sc["withheld"],
            "withheld counts changed with from_release={bound}"
        );
    }

    let mut visible_event_ids = Vec::new();
    for modern in [false, true] {
        let mcp = Mcp::new(&genome_sens_plain)?;
        let mcp = if modern { mcp.modern() } else { mcp };
        let reply = mcp
            .call(
                "list_genome_comparisons",
                json!({"profile": &p, "view": "events"}),
            )
            .await?;
        assert!(!reply.is_error, "{}", reply.sc);
        assert_envelope(&reply.sc)?;
        assert_shape("mcp_v2_genome_events", &reply.sc)?;
        assert_eq!(reply.sc["withheld"]["sensitive"], 0);
        let items = reply.sc["data"]["items"].as_array().context("events")?;
        let genes: Vec<&str> = items
            .iter()
            .filter_map(|e| e.get("gene").and_then(Value::as_str))
            .collect();
        assert!(genes.contains(&"CFTR"), "{genes:?}");
        assert!(genes.contains(&"APOE"), "{genes:?}");
        // No raw genotypes anywhere in structuredContent or text.
        for forbidden in ["zygosity", "genotype", "0/1", "1/1"] {
            assert!(
                !reply.sc["data"].to_string().contains(forbidden),
                "raw genotype token {forbidden} leaked"
            );
            assert!(
                !reply.text.contains(forbidden),
                "raw genotype token {forbidden} leaked in text"
            );
        }
        if modern {
            visible_event_ids = items
                .iter()
                .filter_map(|e| e["id"].as_str().map(str::to_owned))
                .collect();
        }
    }

    // from_release filter and cursor pagination on events view.
    let mcp_sens = Mcp::new(&genome_sens_plain)?.modern();
    let bounded = mcp_sens
        .ok(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "events", "from_release": "2026-10-12"}),
        )
        .await?;
    assert!(
        !bounded["data"]["items"]
            .as_array()
            .context("bounded")?
            .is_empty()
    );
    let after_all = mcp_sens
        .ok(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "events", "from_release": "2026-10-13"}),
        )
        .await?;
    assert_eq!(after_all["data"]["items"], json!([]));

    let ev_p1 = mcp_sens
        .ok(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "events", "limit": 1}),
        )
        .await?;
    assert_eq!(ev_p1["data"]["items"].as_array().map(Vec::len), Some(1));
    let ev_cur = ev_p1["next_cursor"].as_str().context("event cursor")?;
    let ev_p2 = mcp_sens
        .ok(
            "list_genome_comparisons",
            json!({"profile": &p, "view": "events", "limit": 1, "cursor": ev_cur}),
        )
        .await?;
    assert_eq!(ev_p2["data"]["items"].as_array().map(Vec::len), Some(1));
    assert_ne!(
        ev_p1["data"]["items"][0]["id"],
        ev_p2["data"]["items"][0]["id"]
    );

    // 8. Minor rule: minor_p's carrier + sensitive/adult-onset events are withheld under minor_rule.
    let minor_mcp = c.mcp(&ALL_SCOPES, &[minor_p.as_str()]).await?.modern();
    let minor_events = minor_mcp
        .call(
            "list_genome_comparisons",
            json!({"profile": &minor_p, "view": "events"}),
        )
        .await?;
    assert!(!minor_events.is_error, "{}", minor_events.sc);
    // the answer says that the rule applies, never how much it hides (issue 561): the store says what is held back
    let held_back = psql(&format!(
        "select e.id from genome_event e join profile p on p.id = e.profile_id where p.slug = '{minor_p}' \
         and (e.sensitive or e.adult_onset or e.carrier)"
    ))?;
    assert!(
        held_back.len() >= 2,
        "the control: the store holds the minor's carrier and sensitive events: {held_back:?}"
    );
    assert_eq!(
        minor_events.sc["withheld"]["minor_rule"], 1,
        "the rule applies: {}",
        minor_events.sc
    );
    for id in &held_back {
        assert!(
            !minor_events.sc.to_string().contains(id.as_str()),
            "a hidden event shows"
        );
    }
    assert_eq!(minor_events.sc["data"]["items"], json!([]));
    assert!(!minor_events.sc.to_string().contains("APOE"));
    assert!(!minor_events.sc.to_string().contains("CFTR"));

    // 9. Audit: dataset reads log genome_dataset IDs, event reads log visible genome_event IDs only.
    let audit = c.audit(500).await?;
    let ds_audit = audit
        .iter()
        .find(|e| {
            e["tool"] == "list_genome_comparisons"
                && e["profile"] == p
                && e["resource_type"] == "genome_dataset"
                && e["resource_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|id| id == newest_ds_id.as_str()))
        })
        .context("genome_dataset audit row")?;
    assert_eq!(ds_audit["result_kind"], "ok");

    let ev_audit = audit
        .iter()
        .find(|e| {
            e["tool"] == "list_genome_comparisons"
                && e["profile"] == p
                && e["resource_type"] == "genome_event"
                && e["resource_ids"].as_array().is_some_and(|ids| {
                    let mut got: Vec<&str> = ids.iter().filter_map(Value::as_str).collect();
                    let mut want: Vec<&str> =
                        visible_event_ids.iter().map(String::as_str).collect();
                    got.sort_unstable();
                    want.sort_unstable();
                    !want.is_empty() && got == want
                })
        })
        .context("genome_event audit row")?;
    assert_eq!(ev_audit["result_kind"], "ok");

    // Leave the household ClinVar source switched off so other contract tests stay isolated.
    c.send(
        Method::PATCH,
        &format!("/api/inboxes/{clinvar_id}"),
        Some(&json!({"enabled": false})),
        &[],
    )
    .await?
    .expect(200)?;

    Ok(())
}
