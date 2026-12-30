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
    let id = fact["id"].clone();
    seed_all(w, slug, &[fact]).await?;
    Ok(
        sqlx::query_scalar("select src_id from genome_finding where profile_id = $1 and fact_id = $2")
            .bind(w.pid(slug))
            .bind(id.as_str())
            .fetch_one(&w.db.pool)
            .await?,
    )
}

/// Import one made-up genome that holds `facts` alone.
async fn seed_all(w: &World, slug: &str, facts: &[Value]) -> R {
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("SF-01");
    doc["subject"]["fingerprint"]["genotypes"] = json!("1".repeat(37));
    doc["facts"] = json!(facts);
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
    Ok(())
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

/// A CYP2C19 drug-response finding over `sites`.
fn drug_response(sites: &[Value]) -> Value {
    let mut fact = finding("CYP2C19", sites);
    fact["id"] = json!(fact_id("pgx", "CYP2C19", "CYP2C19"));
    fact["category"] = json!("pgx");
    fact["value"] = json!({"diplotype": "*1/*2", "phenotype": "Intermediate Metabolizer"});
    fact
}

/// The drug check leaves out a call that cites a withheld site, with the switch on and off. Its gene then has
/// no result, in the words a genome without a call for it gets: unknown, never checked and clear.
#[tokio::test]
async fn the_drug_check_says_the_gene_is_unknown_whatever_the_switch_says() -> R {
    let (open, withheld) = (
        site("chr10", 94_781_859, "G", "A", "rs4244285"),
        site("chr19", 44_908_684, "T", "C", "rs429358"),
    );
    let mut seen = Vec::new();
    for fact in [
        drug_response(&[open.clone(), withheld]),
        // a genome with no CYP2C19 call at all
        finding("MCM6", &[site("chr2", 135_851_076, "G", "A", "rs4988235")]),
        // the control: the same call over its open site alone
        drug_response(&[open]),
    ] {
        let w = world().await?;
        seed(&w, "alex", fact).await?;
        let c = w.connect_real(&w.tok().await?).await?;
        let mut answers = Vec::new();
        for on in [false, true] {
            w.set_switch("alex", on).await?;
            let r = c
                .call_tool("check_drug", json!({"profile": "alex", "drug": "clopidogrel"}))
                .await?
                .ok();
            let part = |k: &str| r["data"][k].clone();
            answers.push(json!({
                "pgx": part("pgx"), "guidance": part("guidance"), "phenoconversion": part("phenoconversion"),
                "not_assessed": r["not_assessed"], "in_data": part("not_assessed"),
                "withheld": r["withheld"], "limitations": r["limitations"],
            }));
        }
        seen.push(answers);
    }
    let unknown = "CYP2C19: no genome finding on record";
    for (state, answer) in ["off", "on"].iter().zip(&seen[0]) {
        assert!(answer.to_string().contains(unknown), "switch {state}: {answer}");
        assert!(!answer.to_string().contains("Intermediate"), "switch {state}: {answer}");
    }
    assert_eq!(
        seen[0], seen[1],
        "the answer differs from the one of a genome without a call"
    );
    for answer in &seen[2] {
        assert!(!answer.to_string().contains(unknown), "{answer}");
        assert!(answer["pgx"].to_string().contains("CYP2C19"), "{answer}");
    }
    Ok(())
}

/// Two genomes with the same open drug-response site: in one the finding cites a withheld site too. With the
/// switch off the lookup answers the same, and so does everything the answer names when the agent follows it.
#[tokio::test]
async fn following_what_a_closed_lookup_names_tells_two_genomes_apart_nowhere() -> R {
    let mut seen = Vec::new();
    for mixed in [true, false] {
        let w = world().await?;
        let mut sites = vec![site("chr10", 94_781_859, "G", "A", "rs4244285")];
        if mixed {
            sites.push(site("chr19", 44_908_684, "T", "C", "rs429358"));
        }
        let finding_src = seed(&w, "alex", drug_response(&sites)).await?;
        w.set_switch("alex", false).await?;
        let c = w.connect_real(&w.tok().await?).await?;
        let answer = c
            .call_tool("lookup_variant", json!({"profile": "alex", "rsid": "rs4244285"}))
            .await?
            .ok();
        let named = all_srcs(&answer);
        assert!(!named.is_empty() && !named.contains(&finding_src), "{answer}");
        assert_eq!(answer["data"]["cited_by_findings"], json!([]), "{answer}");
        assert!(answer["data"]["variant"]["gene"].is_null(), "{answer}");
        let mut opened = Vec::new();
        for src in &named {
            let r = c.call_tool("get_source", json!({"src_id": src})).await?;
            opened.push((r.is_error, r.sc["code"].clone()));
        }
        let mut data = answer["data"].clone();
        for call in data["calls"].as_array_mut().into_iter().flatten() {
            call["src"] = json!("<src>");
        }
        seen.push((data, answer["limitations"].clone(), answer["withheld"].clone(), opened));
    }
    assert_eq!(seen[0], seen[1]);
    Ok(())
}

/// An agent whose token covers the child.
async fn guardians_agent(w: &World) -> anyhow::Result<Client> {
    let token = w
        .token(Tok {
            profiles: vec!["lucia"],
            ..Tok::default()
        })
        .await?;
    w.connect_real(&token).await
}

/// An agent of a guardian: a child's one copy of a variant in a carrier-panel gene is withheld whatever category
/// the file gives it, in the list and by its source.
#[tokio::test]
async fn an_agent_does_not_read_a_childs_carrier_state_under_another_category() -> R {
    let w = world().await?;
    let one_copy = finding("HFE", &[site("chr6", 26_092_913, "G", "A", "rs999000559")]);
    let src = seed(&w, "lucia", one_copy).await?;
    let c = guardians_agent(&w).await?;
    let list = c
        .call_tool(
            "get_genome_findings",
            json!({"profile": "lucia", "gene": "HFE", "min_evidence": "E4"}),
        )
        .await?
        .ok();
    assert_eq!(list["data"]["findings"], json!([]), "{list}");
    assert!(!dumps(&list).contains("SYNTHETIC-TEXT"), "{list}");
    let source = c.call_tool("get_source", json!({"src_id": &src})).await?;
    assert!(source.is_error, "the source opened: {}", source.sc);
    Ok(())
}

/// A child has two variants of HFE in one copy each: a finding a guardian sees and a `carrier` one.
#[tokio::test]
async fn an_agent_reads_the_note_on_one_of_two_variants_and_nothing_of_the_other() -> R {
    let w = world().await?;
    let shown = finding("HFE", &[site("chr6", 26_092_913, "G", "A", "rs999000559")]);
    let mut other = finding("HFE", &[site("chr6", 26_091_128, "C", "G", "rs999000560")]);
    other["category"] = json!("carrier");
    other["id"] = json!(fact_id(
        "carrier",
        "HFE",
        other["variants"][0]["vrs_id"].as_str().unwrap_or_default()
    ));
    other["condition"] = json!({"name": "Made-up condition", "inheritance": "AR"});
    other["summary"] = json!("OTHER-TEXT");
    let other_id = other["id"].as_str().unwrap_or_default().to_string();
    seed_all(&w, "lucia", &[shown, other]).await?;
    let c = guardians_agent(&w).await?;
    // the list without a gene: a call that names HFE has one fixed answer for every child
    let list = c
        .call_tool("get_genome_findings", json!({"profile": "lucia", "min_evidence": "E4"}))
        .await?
        .ok();
    let mut found = list["data"]["findings"].as_array().cloned().unwrap_or_default();
    found.retain(|f| f["gene"] == "HFE");
    assert_eq!(found.len(), 1, "{list}");
    assert_eq!(found[0]["phase_note"]["code"], "phase_unknown", "{list}");
    for named in ["OTHER-TEXT", "26091128", "rs999000560", other_id.as_str()] {
        assert!(!dumps(&list).contains(named), "{named}: {list}");
    }
    Ok(())
}

/// The drug check of a child says the gene is unknown when its call also cites a site in a carrier-panel gene
/// that guides no drug the child may be told of. The call over its own site alone is a result.
#[tokio::test]
async fn the_drug_check_does_not_tell_a_childs_carrier_state() -> R {
    let own = site("chr1", 97_450_058, "C", "T", "rs3918290");
    let cftr = site("chr7", 117_559_590, "G", "A", "rs999000571");
    for (sites, told) in [(vec![own.clone(), cftr], false), (vec![own], true)] {
        let w = world().await?;
        let mut call = drug_response(&sites);
        call["gene"] = json!("DPYD");
        call["id"] = json!(fact_id("pgx", "DPYD", "DPYD"));
        seed(&w, "lucia", call).await?;
        let c = guardians_agent(&w).await?;
        let r = c
            .call_tool("check_drug", json!({"profile": "lucia", "drug": "fluorouracil"}))
            .await?
            .ok();
        let unknown = dumps(&r).contains("DPYD: no genome finding on record");
        assert_eq!(unknown, !told, "{r}");
        assert_eq!(dumps(&r["data"]["pgx"]).contains("DPYD"), told, "{r}");
    }
    Ok(())
}
