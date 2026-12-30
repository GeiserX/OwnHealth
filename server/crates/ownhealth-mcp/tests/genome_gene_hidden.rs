//! A call that names a gene, by a reader without the right to every finding, answers the same whether or not a
//! hidden finding exists. Each test asks the same questions of two worlds that differ in one hidden finding and
//! compares the whole answers, the text block too. All data is made up.

mod common;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use common::*;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};

const COULD_EXIST: &str = "a finding on this gene that this token may not see could exist";

fn site(chrom: &str, pos: i64, rsid: &str) -> Value {
    json!({
        "chrom": chrom, "pos": pos, "ref": "G", "alt": "A", "rsid": rsid,
        "vrs_id": synthetic::vrs_id(chrom, pos, "G", "A"),
        "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
    })
}

/// One finding on these sites, keyed by the first.
fn finding(category: &str, gene: &str, sites: &[Value]) -> Value {
    json!({
        "id": fact_id(category, gene, sites[0]["vrs_id"].as_str().unwrap_or_default()),
        "category": category,
        "gene": gene,
        "variants": sites,
        "summary": "SYNTHETIC-TEXT about the variant.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

/// A drug-response call with this label.
fn call(gene: &str, label: &str, confidence: &str) -> Value {
    json!({
        "id": fact_id("pgx", gene, gene),
        "category": "pgx",
        "gene": gene,
        "value": {"diplotype": "*1/*2", "phenotype": "Intermediate Metabolizer", "call_state": "alt"},
        "summary": "SYNTHETIC-TEXT about the call.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": confidence, "basis": "synthetic"},
        "sensitivity": {"level": label},
    })
}

fn col(v: &Value, key: &str) -> Vec<Value> {
    v.as_array().into_iter().flatten().map(|x| x[key].clone()).collect()
}

fn coverage() -> Value {
    json!([
        {"scope": "gene", "id": "PMS2", "panel": "acmg_sf_v3.3", "state": "partial", "reason": "paralog",
         "fraction_callable": 0.81},
        {"scope": "gene", "id": "HFE", "panel": "carrier", "state": "partial", "reason": "low_depth",
         "fraction_callable": 0.5},
        {"scope": "gene", "id": "CYP2D6", "panel": "cpic", "state": "assessed", "fraction_callable": 0.97},
    ])
}

/// Import one made-up genome. A second file of another sample stands beside the first.
async fn import(w: &World, slug: &str, sample: &str, facts: &[Value], at: Option<DateTime<Utc>>) -> R {
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!(sample);
    doc["coverage"] = coverage();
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
        at,
    )
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Reader {
    /// The agents switch is off.
    SwitchOff,
    /// The switch is on and the token has no `read:sensitive`.
    NoScope,
    /// The profile is a child's: the minor rule holds whatever the switch and the scopes say.
    Child,
    /// An adult's token with every right.
    EveryRight,
}

const ALL: [Reader; 3] = [Reader::SwitchOff, Reader::NoScope, Reader::Child];

impl Reader {
    fn slug(self) -> &'static str {
        if self == Reader::Child { "lucia" } else { "alex" }
    }

    async fn connect(self, w: &World) -> anyhow::Result<Client> {
        w.set_switch(self.slug(), self != Reader::SwitchOff).await?;
        let mut t = Tok {
            profiles: vec![self.slug()],
            ..Tok::default()
        };
        if self == Reader::NoScope {
            t.scopes.remove("read:sensitive");
        }
        let token = w.token(t).await?;
        // one test asks 37 questions back to back with one token, and a bucket holds 20 calls
        w.set_limit(&token, "rate_per_min", 1_000_000).await?;
        w.connect_real(&token).await
    }
}

/// The whole answer, structure and text, with only what differs between any two imports replaced: the
/// references to the files, the times and the sealed cursor.
fn whole(r: &ToolRes) -> String {
    let env = r.ok();
    assert_envelope(&env);
    let mut ids: Vec<String> = all_srcs(&env).into_iter().collect();
    for at in ["/generated_at", "/next_cursor", "/data/assay/imported_at"] {
        ids.extend(env.pointer(at).and_then(Value::as_str).map(str::to_string));
    }
    let mut out = format!("{}\n{}", dumps(&env), r.text);
    for id in ids {
        out = out.replace(&id, "<replaced>");
    }
    out
}

/// Every question on the gene: both forms, with and without a category, three evidence levels, now and pinned.
fn questions(slug: &str, gene: &str, as_of: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for detail in ["summary", "full"] {
        for category in [None, Some("pgx"), Some("monogenic_pathogenic")] {
            for evidence in [None, Some("E1"), Some("E4")] {
                for at in [None, Some(as_of)] {
                    let mut q = json!({"profile": slug, "gene": gene, "detail": detail});
                    for (k, v) in [("category", category), ("min_evidence", evidence), ("as_of", at)] {
                        if let Some(v) = v {
                            q[k] = json!(v);
                        }
                    }
                    out.push(q);
                }
            }
        }
    }
    out
}

/// Two worlds with the same findings; the second has `hidden` too, in the newest file or in an older one.
async fn two_worlds(shared: &[Value], hidden: &Value, in_older_file: bool) -> anyhow::Result<[World; 2]> {
    let worlds = [world().await?, world().await?];
    for (w, extra) in worlds.iter().zip([None, Some(hidden.clone())]) {
        let (mut older, mut newest) = (Vec::new(), shared.to_vec());
        if in_older_file {
            older.extend(extra);
        } else {
            newest.extend(extra);
        }
        for slug in ["alex", "lucia"] {
            // both worlds store their files in the same order
            import(w, slug, &format!("NEW-{slug}"), &newest, None).await?;
            let past = Utc::now() - Duration::days(30);
            import(w, slug, &format!("OLD-{slug}"), &older, Some(past)).await?;
        }
    }
    Ok(worlds)
}

async fn findings(c: &Client, args: &Value) -> anyhow::Result<String> {
    Ok(whole(&c.call_tool("get_genome_findings", args.clone()).await?))
}

/// How many findings the profile has on file.
async fn on_file(w: &World, slug: &str) -> anyhow::Result<i64> {
    let mut c = w.conn().await?;
    Ok(
        sqlx::query_scalar("select count(*) from genome_finding where profile_id = $1")
            .bind(w.pid(slug))
            .fetch_one(&mut *c)
            .await?,
    )
}

/// These readers get the same answer to every question on `gene` from both worlds. The hidden finding is on
/// file, and the list without a gene tells an adult's token so by its count. A child's list has no count.
async fn assert_same(worlds: &[World; 2], readers: &[Reader], gene: &str) -> R {
    let as_of: DateTime<Utc> = sqlx::query_scalar("select now()").fetch_one(&worlds[1].db.pool).await?;
    let as_of = as_of.to_rfc3339_opts(SecondsFormat::Micros, true);
    for reader in readers {
        let [without, with] = [reader.connect(&worlds[0]).await?, reader.connect(&worlds[1]).await?];
        for q in questions(reader.slug(), gene, &as_of) {
            let (a, b) = (findings(&without, &q).await?, findings(&with, &q).await?);
            assert_eq!(a, b, "{reader:?} learns of the hidden finding by {q}");
        }
        assert_ne!(
            on_file(&worlds[0], reader.slug()).await?,
            on_file(&worlds[1], reader.slug()).await?,
            "{reader:?}: the worlds do not differ"
        );
        if *reader == Reader::Child {
            continue;
        }
        let list = json!({"profile": reader.slug(), "detail": "full", "min_evidence": "E4"});
        assert_ne!(
            findings(&without, &list).await?,
            findings(&with, &list).await?,
            "{reader:?}: the worlds do not differ"
        );
    }
    Ok(())
}

/// The reader with every right sees the finding, so the comparison can fail.
async fn assert_told(worlds: &[World; 2], gene: &str) -> R {
    let q = json!({"profile": "alex", "gene": gene, "detail": "full", "min_evidence": "E4"});
    let [without, with] = [
        Reader::EveryRight.connect(&worlds[0]).await?,
        Reader::EveryRight.connect(&worlds[1]).await?,
    ];
    assert_ne!(findings(&without, &q).await?, findings(&with, &q).await?, "{gene}");
    Ok(())
}

#[tokio::test]
async fn a_sensitive_gene_does_not_tell_of_a_hidden_finding() -> R {
    let hidden = finding(
        "monogenic_pathogenic",
        "PMS2",
        &[site("chr7", 5_987_000, "rs999000701")],
    );
    let worlds = two_worlds(&[], &hidden, false).await?;
    assert_same(&worlds, &ALL, "PMS2").await?;
    assert_told(&worlds, "PMS2").await
}

#[tokio::test]
async fn a_childs_carrier_gene_does_not_tell_of_a_hidden_finding() -> R {
    let hidden = finding(
        "monogenic_pathogenic",
        "HFE",
        &[site("chr6", 26_092_913, "rs999000559")],
    );
    let worlds = two_worlds(&[], &hidden, false).await?;
    assert_same(&worlds, &[Reader::Child], "HFE").await
}

/// The gene is on no list. The finding is hidden by its own label, or by one of the sites it cites.
#[tokio::test]
async fn an_ordinary_gene_does_not_tell_of_a_hidden_finding() -> R {
    let mut labelled = call("MCM6", "sensitive", "high");
    labelled["category"] = json!("risk_marker");
    labelled["id"] = json!(fact_id("risk_marker", "MCM6", "MCM6"));
    let by_site = finding(
        "monogenic_pathogenic",
        "MCM6",
        &[
            site("chr2", 135_851_076, "rs999000801"),
            site("chr19", 44_908_684, "rs999000802"),
        ],
    );
    let shown = finding("risk_marker", "MCM6", &[site("chr2", 135_851_900, "rs999000803")]);
    for (hidden, shared) in [(&labelled, vec![]), (&by_site, vec![]), (&labelled, vec![shown])] {
        let worlds = two_worlds(&shared, hidden, false).await?;
        assert_same(&worlds, &ALL, "MCM6").await?;
        assert_told(&worlds, "MCM6").await?;
    }
    Ok(())
}

/// A gene of a CPIC guideline, on the coverage map and not on it.
#[tokio::test]
async fn a_drug_gene_does_not_tell_of_a_hidden_call() -> R {
    for gene in ["CYP2D6", "CYP3A5"] {
        let worlds = two_worlds(&[], &call(gene, "sensitive", "high"), false).await?;
        assert_same(&worlds, &ALL, gene).await?;
        assert_told(&worlds, gene).await?;
    }
    Ok(())
}

/// A finding two files hold counts its sources. A hidden copy is not one the reader is told of.
#[tokio::test]
async fn the_number_of_sources_does_not_count_a_hidden_copy() -> R {
    let shown = call("CYP2D6", "normal", "high");
    let worlds = two_worlds(&[shown], &call("CYP2D6", "sensitive", "low"), true).await?;
    assert_same(&worlds, &ALL, "CYP2D6").await?;
    assert_told(&worlds, "CYP2D6").await
}

/// Only the hidden copy has drug guidance. The reader gets the answer of a person without that copy: no guidance and
/// no source of one.
#[tokio::test]
async fn a_hidden_copy_lends_no_guidance_and_no_source_of_it() -> R {
    let shown = call("CYP2D6", "normal", "high");
    let mut hidden = call("CYP2D6", "sensitive", "low");
    hidden["drug_guidance"] = json!([{
        "drug": "codeine", "source": "CPIC", "level": "A", "recommendation": "SYNTHETIC-TEXT about the drug.",
    }]);
    let worlds = two_worlds(&[shown], &hidden, true).await?;
    assert_same(&worlds, &ALL, "CYP2D6").await?;
    let q = json!({"profile": "alex", "gene": "CYP2D6"});
    let c = Reader::EveryRight.connect(&worlds[1]).await?;
    let env = c.call_tool("get_genome_findings", q).await?.ok();
    let f = &env["data"]["findings"][0];
    assert_eq!(f["drugs"], json!(["codeine"]), "{env}");
    assert!(f["guidance_src"].is_string() && f["guidance_src"] != f["src"], "{env}");
    Ok(())
}

/// Two files hold the same finding, and the copy that answers for both is labelled sensitive. The finding itself
/// is withheld then: the weaker copy without the label does not stand in for it, and the answer says what it
/// says of any gene. For a child the hidden copy takes no part, so the weaker one answers as if it were alone.
#[tokio::test]
async fn a_visible_copy_does_not_stand_in_for_the_hidden_one_that_answers() -> R {
    let weaker = call("CYP2D6", "normal", "medium");
    let worlds = two_worlds(&[weaker], &call("CYP2D6", "sensitive", "high"), true).await?;
    for reader in [Reader::SwitchOff, Reader::NoScope, Reader::EveryRight] {
        let [alone, both] = [reader.connect(&worlds[0]).await?, reader.connect(&worlds[1]).await?];
        for detail in ["summary", "full"] {
            let q = json!({"profile": reader.slug(), "gene": "CYP2D6", "detail": detail});
            // without the other copy, every reader sees the weaker one
            let env = alone.call_tool("get_genome_findings", q.clone()).await?.ok();
            assert_eq!(
                col(&env["data"]["findings"], "confidence"),
                vec![json!("medium")],
                "{reader:?}: {env}"
            );

            let res = both.call_tool("get_genome_findings", q).await?;
            let env = res.ok();
            let found = &env["data"]["findings"];
            if reader == Reader::EveryRight {
                assert_eq!(col(found, "confidence"), vec![json!("high")], "{env}");
                continue;
            }
            assert_eq!(found, &json!([]), "{reader:?}: {env}");
            assert!(
                !format!("{env}{}", res.text).contains("SYNTHETIC-TEXT"),
                "{reader:?}: {env}"
            );
            assert_eq!(
                env["withheld"],
                json!({"sensitive": "not_told", "by_scope": [], "minor_rule": "not_told"}),
                "{reader:?}: {env}"
            );
            assert!(
                strs(&env["limitations"]).iter().any(|l| l.contains(COULD_EXIST)),
                "{reader:?}: {env}"
            );
        }
    }
    assert_same(&worlds, &[Reader::Child], "CYP2D6").await?;
    let child = Reader::Child.connect(&worlds[1]).await?;
    let env = child
        .call_tool("get_genome_findings", json!({"profile": "lucia", "gene": "CYP2D6"}))
        .await?
        .ok();
    assert_eq!(
        col(&env["data"]["findings"], "confidence"),
        vec![json!("medium")],
        "{env}"
    );
    Ok(())
}

/// A child's one copy in a drug gene of the carrier panel shows only beside a second variant. The second one is
/// hidden, so the first may not tell of it.
#[tokio::test]
async fn a_childs_finding_does_not_tell_of_the_hidden_variant_beside_it() -> R {
    let first = finding(
        "monogenic_pathogenic",
        "G6PD",
        &[site("chrX", 154_532_000, "rs999000901")],
    );
    let second = finding("carrier", "G6PD", &[site("chrX", 154_533_000, "rs999000902")]);
    let worlds = two_worlds(&[first], &second, false).await?;
    assert_same(&worlds, &[Reader::Child], "G6PD").await
}

/// The answer on a gene of a fixed list comes from the gene and the right alone: no file is read for it.
#[tokio::test]
async fn a_closed_gene_has_one_fixed_answer() -> R {
    let w = world().await?;
    let two_copies = {
        let mut v = site("chr6", 26_092_913, "rs999000559");
        v["genotype"] = json!({"call_state": "alt", "gt": "1/1", "zygosity": "hom"});
        finding("monogenic_pathogenic", "HFE", &[v])
    };
    for slug in ["alex", "lucia"] {
        import(
            &w,
            slug,
            &format!("NEW-{slug}"),
            std::slice::from_ref(&two_copies),
            None,
        )
        .await?;
    }
    let closed: [(Reader, &[&str]); 3] = [
        (Reader::SwitchOff, &["PMS2", "brca2", "APOE"]),
        (Reader::NoScope, &["PMS2", "brca2", "APOE"]),
        (Reader::Child, &["PMS2", "brca2", "APOE", "HFE", "cftr"]),
    ];
    for (reader, genes) in closed {
        let c = reader.connect(&w).await?;
        for gene in genes {
            for extra in [json!({}), json!({"detail": "full"}), json!({"as_of": "2020-01-01"})] {
                let mut q = json!({"profile": reader.slug(), "gene": gene});
                for (k, v) in extra.as_object().into_iter().flatten() {
                    q[k] = v.clone();
                }
                let env = c.call_tool("get_genome_findings", q.clone()).await?.ok();
                assert_eq!(
                    env["data"],
                    json!({"findings": [], "coverage": [{"target": gene, "state": "withheld"}]}),
                    "{reader:?} {q}"
                );
                assert_eq!(env["not_assessed"], json!([]), "{reader:?} {q}");
                assert_eq!(env["db_versions"], json!({}), "{reader:?} {q}");
                assert_eq!(
                    env["withheld"],
                    json!({"sensitive": "not_told", "by_scope": [], "minor_rule": "not_told"}),
                    "{reader:?} {q}"
                );
                assert!(
                    strs(&env["limitations"]).iter().any(|l| l.contains(COULD_EXIST)),
                    "{env}"
                );
            }
        }
    }
    // the result about the child's own health still stands in the list without a gene
    let c = Reader::Child.connect(&w).await?;
    let list = c
        .call_tool("get_genome_findings", json!({"profile": "lucia"}))
        .await?
        .ok();
    assert!(col(&list["data"]["findings"], "gene").contains(&json!("HFE")), "{list}");
    Ok(())
}

/// Any other gene keeps the coverage of the file and what the reader may see, with one sentence and no count.
/// With the right, the counts stand as before and the sentence is absent.
#[tokio::test]
async fn an_ordinary_gene_keeps_its_coverage_and_gives_no_count() -> R {
    let w = world().await?;
    for slug in ["alex", "lucia"] {
        import(
            &w,
            slug,
            &format!("NEW-{slug}"),
            &[call("G6PD", "normal", "high")],
            None,
        )
        .await?;
    }
    for (reader, gene, state) in [
        (Reader::SwitchOff, "HFE", "partial"),
        (Reader::NoScope, "HFE", "partial"),
        (Reader::EveryRight, "HFE", "partial"),
        (Reader::SwitchOff, "G6PD", "unknown"),
        (Reader::Child, "G6PD", "unknown"),
        (Reader::Child, "CYP2D6", "assessed"),
        (Reader::EveryRight, "CYP2D6", "assessed"),
    ] {
        let c = reader.connect(&w).await?;
        let env = c
            .call_tool("get_genome_findings", json!({"profile": reader.slug(), "gene": gene}))
            .await?
            .ok();
        let told = reader == Reader::EveryRight;
        assert_eq!(env["data"]["coverage"][0]["state"], json!(state), "{reader:?}: {env}");
        let count = if told { json!(0) } else { json!("not_told") };
        assert_eq!(env["withheld"]["sensitive"], count, "{reader:?}: {env}");
        assert_eq!(env["withheld"]["minor_rule"], count, "{reader:?}: {env}");
        let says = strs(&env["limitations"]).iter().any(|l| l.contains(COULD_EXIST));
        assert_eq!(says, !told, "{reader:?}: {env}");
        if gene == "G6PD" {
            assert_eq!(col(&env["data"]["findings"], "gene"), vec![json!("G6PD")], "{env}");
        }
        if gene == "CYP2D6" {
            let reason = if told { "no_call" } else { "no_visible_call" };
            assert_eq!(col(&env["not_assessed"], "reason"), vec![json!(reason)], "{env}");
        }
    }
    Ok(())
}

/// The tool's own output schema allows the word it gives in place of a count. Every other tool keeps numbers.
#[tokio::test]
async fn the_output_schema_allows_the_word_in_place_of_a_count() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    for t in c.list_tools().await? {
        let counts = &t["outputSchema"]["properties"]["withheld"]["properties"];
        let want = if t["name"] == "get_genome_findings" {
            json!({"anyOf": [{"type": "integer"}, {"const": "not_told"}]})
        } else {
            json!({"type": "integer"})
        };
        assert_eq!(counts["sensitive"], want, "{}", t["name"]);
        assert_eq!(counts["minor_rule"], want, "{}", t["name"]);
    }
    Ok(())
}
