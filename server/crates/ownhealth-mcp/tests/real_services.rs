//! `tests/mcp/test_mcp_real_services.py`: the same contract against lanes D and E as they ship,
//! without the fakes: every tool answers in the envelope with a src on its facts, nothing crashes,
//! and the genome and sensitive gates hold.

mod common;

use std::collections::BTreeSet;

use common::*;
use serde_json::{Value, json};

fn calls() -> Vec<(&'static str, Value)> {
    vec![
        ("get_health_status", json!({"profile": "alex"})),
        (
            "search_observations",
            json!({"profile": "alex", "query": "LDL", "detail": "full"}),
        ),
        (
            "get_trend",
            json!({"profile": "alex", "code": "13457-7", "window": "all"}),
        ),
        ("check_drug", json!({"profile": "alex", "drug": "simvastatin"})),
        ("get_genome_findings", json!({"profile": "alex", "detail": "full"})),
        ("get_source", json!({"src_id": "vitd"})),
    ]
}

#[tokio::test]
async fn every_tool_answers_in_the_envelope() -> R {
    let w = world().await?;
    let c = w.connect_real(&w.tok().await?).await?;
    for (name, mut args) in calls() {
        if let Some(k) = args["src_id"].as_str()
            && let Some(s) = w.src.get(k)
        {
            args["src_id"] = json!(s);
        }
        let env = c.call(name, args).await?.ok();
        assert_envelope(&env);
        assert!(facts(&env["data"]).iter().all(|f| truthy(&f["src"])), "{name}");
    }
    let e = c
        .call_tool("lookup_variant", json!({"profile": "alex", "rsid": "rs1"}))
        .await?
        .err();
    assert_ne!(e["code"], "internal_error");
    Ok(())
}

#[tokio::test]
async fn real_services_hold_the_genome_and_sensitive_gates() -> R {
    let w = world().await?;
    let genome: BTreeSet<String> = ["slco1b1", "apoe", "hfe"].iter().map(|k| w.s(k)).collect();
    let c = w
        .connect_real(&w.tok_scopes(without(&["read:genome", "read:genome_raw"])).await?)
        .await?;
    for (name, args) in calls().into_iter().take(4) {
        let env = c.call_tool(name, args).await?.ok();
        assert!(
            all_srcs(&env).is_disjoint(&genome) && !dumps(&env).contains("Decreased function"),
            "{name}"
        );
    }
    w.set_switch("alex", true).await?;
    let c = w
        .connect_real(&w.tok_scopes(without(&["read:sensitive"])).await?)
        .await?;
    let env = c
        .call_tool("get_genome_findings", json!({"profile": "alex", "detail": "full"}))
        .await?
        .ok();
    assert!(!all_srcs(&env).contains(&w.s("apoe")) && !dumps(&env).contains("APOE"));
    let c = w.connect_real(&w.tok().await?).await?;
    let env = c
        .call_tool("get_genome_findings", json!({"profile": "alex", "detail": "full"}))
        .await?
        .ok();
    assert!(all_srcs(&env).contains(&w.s("apoe")));
    Ok(())
}

#[tokio::test]
async fn genome_gate_control_check_drug_shows_the_phenotype_with_read_genome() -> R {
    let w = world().await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let env = c
        .call_tool("check_drug", json!({"profile": "alex", "drug": "simvastatin"}))
        .await?
        .ok();
    assert!(
        dumps(&env).contains("Decreased function") && all_srcs(&env).contains(&w.s("slco1b1")),
        "{env}"
    );
    Ok(())
}

#[tokio::test]
async fn lookup_of_a_withheld_sensitive_site_is_counted_not_crashed() -> R {
    let w = world().await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let env = c
        .call_tool(
            "lookup_variant",
            json!({"profile": "alex", "hgvs": "NC_000019.10:g.44908684T>C"}),
        )
        .await?
        .ok();
    assert_eq!(env["data"]["withheld"], "withheld_sensitive");
    assert_eq!(env["data"]["calls"], json!([]));
    assert!(env["withheld"]["sensitive"].as_i64().unwrap_or(0) >= 1);
    Ok(())
}

#[path = "../../ownhealth-rules/tests/common/status_rows.rs"]
mod status_rows;

async fn status(c: &Client) -> anyhow::Result<Value> {
    Ok(c.call_tool("get_health_status", json!({"profile": "alex"})).await?.ok())
}

#[tokio::test]
async fn visibility_status_tool_and_resources_gate_corrections_and_freshness() -> R {
    let w = world().await?;
    let ids = status_rows::rows(&w.db.pool, w.pid("alex")).await?;
    let full = status(&w.connect_real(&w.tok().await?).await?).await?;
    let hash = &full["data"]["state_hash"];
    assert!(
        hash.is_string() && full.to_string().contains("survey withdrawn"),
        "{full}"
    );
    for s in [
        scopes(&["read:summary"]),
        scopes(&["read:summary", "read:labs"]),
        scopes(&["read:summary", "read:genome"]),
    ] {
        let labs = s.contains("read:labs");
        let c = w.connect_real(&w.tok_scopes(s).await?).await?;
        let env = status(&c).await?;
        assert_eq!(&env["data"]["state_hash"], hash);
        assert_eq!(env.to_string().contains("lab withdrawn"), labs, "{env}");
        if labs {
            assert_eq!(env["data"]["data_freshness"]["labs"], "2026-09-14");
        }
        for text in [
            env.to_string(),
            c.read_resource("ownhealth://profile/alex/status")
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .to_string(),
            c.read_resource("ownhealth://profile/alex/status.md")
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .to_string(),
        ] {
            status_rows::assert_hidden(&text, &ids);
            if !labs {
                for marker in ["lab withdrawn", "2026-10-24", &ids[3], &w.s("vitd")] {
                    assert!(!text.contains(marker), "{marker} in {text}");
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn visibility_status_gene_drug_needs_records_too() -> R {
    let w = world().await?;
    w.set_switch("alex", true).await?;
    let read = |s| async { status(&w.connect_real(&w.tok_scopes(s).await?).await?).await };
    let control = read(scopes(&["read:summary", "read:genome", "read:records"])).await?;
    assert!(control.to_string().contains("SLCO1B1"), "{control}");
    // finding core-data-35 first: without read:records the gene-drug flag, which names a medicine,
    // is left out
    let genome = read(scopes(&["read:summary", "read:genome"])).await?;
    assert!(!genome.to_string().contains("SLCO1B1"), "{genome}");
    assert_eq!(control["data"]["state_hash"], genome["data"]["state_hash"]);
    assert_eq!(genome["data"]["never_measured"], json!([]));
    // ranks count what the token is shown, not the flags left out before it
    assert_eq!(control["data"]["flags"][0]["rank"], 1, "{control}");
    Ok(())
}

/// Re-review finding 1 (2026-12-13) over MCP: a never-measured or stale gap is shown only to a
/// token that sees every fact its rule reads, in the tool and in both status resources.
/// `iron.ferritin.on_iron` reads the medicines, `genelab.thiopurine.blood_count` the medicines and
/// the genome. The last token reads every observation category and the genome, so the renderer
/// reads the shared body as it is.
#[tokio::test]
async fn visibility_status_gaps_need_every_fact_their_rule_reads() -> R {
    let w = world().await?;
    w.set_switch("alex", true).await?;
    let pid = w.pid("alex");
    let mut c = w.conn().await?;
    for (kind, name) in [
        ("supplement", "Ferrous sulfate 325 mg"),
        ("medication", "Azathioprine 50 mg"),
    ] {
        let med = json!({"profile_id": pid, "kind": kind, "name": name, "started": "2026-09-01"});
        add_record_json(&mut c, "medication", med, pid).await?;
    }
    let ds = sqlx::query_scalar("select id from genome_dataset where profile_id=$1")
        .bind(pid)
        .fetch_one(&mut *c)
        .await?;
    let f = Finding {
        phenotype: Some("Intermediate Metabolizer"),
        diplotype: Some("*1/*3A"),
        ..Finding::default()
    };
    add_finding(&mut c, pid, ds, &fact_hex(), "pgx", Some("TPMT"), f).await?;
    const IRON: &str = "iron.ferritin.on_iron";
    const THIOPURINE: &str = "genelab.thiopurine.blood_count";
    for (s, want) in [
        (all(), [IRON, THIOPURINE].as_slice()),
        (scopes(&["read:summary", "read:labs"]), &[]),
        (scopes(&["read:summary", "read:labs", "read:records"]), &[IRON]),
        (scopes(&["read:summary", "read:labs", "read:genome"]), &[]),
        (
            scopes(&[
                "read:summary",
                "read:labs",
                "read:vitals",
                "read:wearables",
                "read:genome",
            ]),
            &[],
        ),
    ] {
        let name = format!("{s:?}");
        let client = w.connect_real(&w.tok_scopes(s).await?).await?;
        for text in [
            status(&client).await?.to_string(),
            client
                .read_resource("ownhealth://profile/alex/status")
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .to_string(),
            client
                .read_resource("ownhealth://profile/alex/status.md")
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .to_string(),
        ] {
            for rule in [IRON, THIOPURINE] {
                assert_eq!(text.contains(rule), want.contains(&rule), "{rule}, {name}: {text}");
            }
        }
    }
    Ok(())
}

/// What a status answer tells a token about withheld content: the envelope's `withheld` and the
/// text body's `withheld:` line.
async fn withheld_of(c: &Client) -> anyhow::Result<(Value, Vec<String>)> {
    let r = c.call_tool("get_health_status", json!({"profile": "alex"})).await?;
    let lines = r
        .text
        .lines()
        .filter(|l| l.starts_with("withheld:") || l.starts_with("limitations"))
        .map(str::to_string)
        .collect();
    Ok((r.ok()["withheld"].clone(), lines))
}

/// Finding core-data-36 over MCP. The compact envelope carries no renderer count or limitation
/// (status_data keeps only the rendered `data`), so what could tell a token about rows it cannot
/// read is `withheld` and the text body's withheld line. Neither may change when only such rows
/// change: a sensitive value, survey, activity and exam rows (one exam result out of range) and a
/// sensitive genome finding. `by_scope` names every domain the token lacks from the start.
#[tokio::test]
async fn visibility_status_counts_only_granted_domains() -> R {
    let w = world().await?;
    let summary = w.connect_real(&w.tok_scopes(scopes(&["read:summary"])).await?).await?;
    let labs = w
        .connect_real(&w.tok_scopes(scopes(&["read:summary", "read:labs"])).await?)
        .await?;
    let genome = w
        .connect_real(&w.tok_scopes(scopes(&["read:summary", "read:genome"])).await?)
        .await?;
    let tokens = [("summary", &summary), ("labs", &labs), ("genome", &genome)];
    let mut before = Vec::new();
    for (_, c) in tokens {
        before.push(withheld_of(c).await?);
    }
    let first = status(&summary).await?;
    let mut c = w.conn().await?;
    let pid = w.pid("alex");
    add_obs(
        &mut c,
        pid,
        obs("Private", "43", None, "private", None, "2026-10-27").sensitive("mental_health"),
        None,
    )
    .await?;
    let ids = status_rows::rows(&w.db.pool, pid).await?;
    let day = ownhealth_core::access::today();
    let stored = ownhealth_rules::build_state(&mut c, pid, day, None).await?;
    let ds = sqlx::query_scalar("select id from genome_dataset where profile_id=$1")
        .bind(pid)
        .fetch_one(&mut *c)
        .await?;
    add_finding(
        &mut c,
        pid,
        ds,
        &fact_hex(),
        "risk_marker",
        Some("LPA"),
        Finding {
            sensitive: true,
            ..Default::default()
        },
    )
    .await?;
    let updated = ownhealth_rules::build_state(&mut c, pid, day, None).await?;
    // the rows reached the shared body: its hash and its sensitive count moved
    assert_eq!(
        updated["withheld"]["sensitive"].as_i64(),
        stored["withheld"]["sensitive"].as_i64().map(|n| n + 1)
    );
    for ((name, client), earlier) in tokens.into_iter().zip(before) {
        let now = withheld_of(client).await?;
        assert_eq!(earlier, now, "{name}");
        let env = status(client).await?;
        assert_eq!(env["data"]["state_hash"], updated["state_hash"], "{name}");
        assert_ne!(env["data"]["state_hash"], first["data"]["state_hash"], "{name}");
        status_rows::assert_hidden(&env.to_string(), &ids);
    }
    assert_eq!(
        withheld_of(&summary).await?.0["by_scope"],
        json!(["genome", "labs", "records", "wearables"])
    );
    Ok(())
}
