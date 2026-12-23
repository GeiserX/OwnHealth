//! A finding with a normal label and a normal gene that cites a site in a withheld gene too (#555): an agent
//! without the switch sees neither the finding, nor its source, nor the gene in a relative's hint. All data
//! is made up.

mod common;

use common::*;
use ownhealth_core::family::{self, MemberIn};
use ownhealth_core::provenance::SrcRef;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};

fn site(chrom: &str, pos: i64, reference: &str, alt: &str, rsid: &str) -> Value {
    json!({
        "chrom": chrom, "pos": pos, "ref": reference, "alt": alt, "rsid": rsid,
        "vrs_id": synthetic::vrs_id(chrom, pos, reference, alt),
        "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
    })
}

/// A finding in `gene` with a normal label, keyed by its first site.
fn finding(gene: &str, sites: &[Value]) -> Value {
    json!({
        "id": fact_id("monogenic_pathogenic", gene, sites[0]["vrs_id"].as_str().unwrap_or_default()),
        "category": "monogenic_pathogenic",
        "gene": gene,
        "variants": sites,
        "summary": "SYNTHETIC-TEXT about every site.",
        "evidence": {"level": "E2", "native": "synthetic"},
        "confidence": {"level": "low", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

/// Import one made-up genome that holds `fact` alone, and return the source id of its finding.
async fn seed(w: &World, slug: &str, fact: Value) -> anyhow::Result<String> {
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("SF-01");
    doc["subject"]["fingerprint"]["genotypes"] = json!("1".repeat(37));
    let id = fact["id"].clone();
    doc["facts"] = json!([fact]);
    let mut c = w.conn().await?;
    synthetic::seed_genome(
        &mut c,
        &w.rt.blobs,
        w.family.household_id,
        w.pid(slug),
        &doc,
        &[],
        "genome-facts.json",
        None,
    )
    .await?;
    Ok(
        sqlx::query_scalar("select src_id from genome_finding where profile_id = $1 and fact_id = $2")
            .bind(w.pid(slug))
            .bind(id.as_str())
            .fetch_one(&mut *c)
            .await?,
    )
}

fn mixed_marker() -> Value {
    finding(
        "MCM6",
        &[
            site("chr2", 135_851_076, "G", "A", "rs4988235"),
            site("chr19", 44_908_684, "T", "C", "rs429358"),
        ],
    )
}

#[tokio::test]
async fn an_agent_does_not_list_a_finding_that_cites_a_withheld_site() -> R {
    let w = world().await?;
    let src = seed(&w, "alex", mixed_marker()).await?;
    w.set_switch("alex", false).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let list = c
        .call_tool("get_genome_findings", json!({"profile": "alex", "gene": "MCM6"}))
        .await?
        .ok();
    assert!(!all_srcs(&list).contains(&src), "{list}");
    assert!(!dumps(&list).contains("SYNTHETIC-TEXT"), "{list}");
    assert_eq!(list["data"]["findings"], json!([]), "{list}");

    w.set_switch("alex", true).await?;
    let list = c
        .call_tool("get_genome_findings", json!({"profile": "alex", "gene": "MCM6"}))
        .await?
        .ok();
    assert!(all_srcs(&list).contains(&src), "{list}");
    Ok(())
}

/// A source handle the agent kept answers as the one of any other withheld finding does.
#[tokio::test]
async fn an_agent_does_not_open_the_source_of_a_finding_that_cites_a_withheld_site() -> R {
    let w = world().await?;
    let src = seed(&w, "alex", mixed_marker()).await?;
    w.set_switch("alex", false).await?;
    let c = w.connect_real(&w.tok().await?).await?;
    let labelled = c.call_tool("get_source", json!({"src_id": w.s("apoe")})).await?.err();
    let mixed = c.call_tool("get_source", json!({"src_id": &src})).await?;
    assert!(mixed.is_error, "the source opened: {}", mixed.sc);
    let mixed = mixed.err();
    assert_eq!(
        (&mixed["code"], &mixed["message"]),
        (&labelled["code"], &labelled["message"])
    );

    w.set_switch("alex", true).await?;
    c.call_tool("get_source", json!({"src_id": &src})).await?.ok();
    Ok(())
}

/// Carmen shares her genome hints with her son. The gene of a finding that also cites a withheld gene stays
/// out of the hint, as a sensitive gene does.
#[tokio::test]
async fn a_family_hint_does_not_name_the_gene_of_a_finding_that_cites_a_withheld_site() -> R {
    let w = world().await?;
    let fact = finding(
        "HFE",
        &[
            site("chr6", 26_092_913, "G", "A", "rs999000557"),
            site("chr13", 32_340_300, "G", "A", "rs999000558"),
        ],
    );
    seed(&w, "carmen", fact).await?;
    let mut c = w.conn().await?;
    let mut mother = MemberIn::new(w.pid("alex"), "MTH");
    mother.conditions = Vec::new();
    family::add(
        &mut c,
        &mother,
        &SrcRef::New(manual(w.pid("alex"))),
        "person",
        None,
        Some(w.pid("carmen")),
    )
    .await?;
    sqlx::query(
        "insert into family_share (source_profile_id, target_profile_id, categories) values ($1, $2, '{cascade}')",
    )
    .bind(w.pid("carmen"))
    .bind(w.pid("alex"))
    .execute(&mut *c)
    .await?;
    drop(c);

    w.set_switch("alex", false).await?;
    let agent = w.connect_real(&w.tok().await?).await?;
    let shut = agent
        .call_tool("get_health_status", json!({"profile": "alex"}))
        .await?
        .ok();
    assert_eq!(
        shut["data"]["family"]["hints"],
        json!([{"rule": "genome.cascade", "rel": "MTH", "withheld": true}]),
        "{shut}"
    );
    w.set_switch("alex", true).await?;
    let opened = agent
        .call_tool("get_health_status", json!({"profile": "alex"}))
        .await?
        .ok();
    assert_eq!(opened["data"]["family"]["hints"][0]["gene"], "HFE", "{opened}");
    Ok(())
}
