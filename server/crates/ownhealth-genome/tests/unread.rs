//! A pharmacogene or HLA row whose own call state says the site was not read is no result for any reader,
//! whatever phenotype it carries. Made-up findings.

mod common;

use common::{R, env, fact_mut};
use ownhealth_genome::couple::{join, load_person};
use ownhealth_genome::findings::pgx_grid;
use ownhealth_genome::{FindingsQuery, Gate, fact_id, list_findings_typed, pgx_for_drug, synthetic};
use serde_json::{Value, json};

const UNREAD: [&str; 3] = ["no_call", "not_on_array", "not_covered"];
const CLOPIDOGREL: &str = "RxNorm:32968";

/// Alex's file, with CYP2C19 cited by no site and the call state its producer states.
fn stated(state: &str) -> Value {
    let mut doc = synthetic::alex_facts();
    let cyp = fact_mut(&mut doc, "CYP2C19");
    cyp["variants"] = json!([]);
    cyp["value"]["call_state"] = json!(state);
    doc
}

fn row<'a>(rows: &'a [Value], gene: &str) -> &'a Value {
    rows.iter()
        .find(|r| r["gene"] == gene)
        .unwrap_or_else(|| panic!("no {gene} in {rows:?}"))
}

#[tokio::test]
async fn an_unread_row_is_not_assessed_and_never_actionable() -> R {
    for state in UNREAD {
        let e = env().await?;
        let mut c = e.conn().await?;
        let alex = e.profile("alex");
        e.seed(&mut c, "alex", &stated(state), &[]).await?;
        let drug = pgx_for_drug(&mut c, alex, CLOPIDOGREL, None).await?;
        let cyp = row(&drug, "CYP2C19");
        assert_eq!(cyp["status"], "not_assessed", "{state}: {cyp}");
        assert_eq!(cyp["actionable"], false, "{state}: {cyp}");
        assert_eq!(cyp["call_state"], state);

        let gate = Gate::new(false, false);
        let all = list_findings_typed(&mut c, alex, &gate, &FindingsQuery::default()).await?;
        let grid = pgx_grid(&all, None);
        let cell = row(&grid, "CYP2C19");
        assert_eq!(cell["status"], "not_assessed", "{state}: {cell}");
        assert_eq!(cell["actionable"], false, "{state}: {cell}");
        assert!(
            cell["phenotype"].is_null() && cell["diplotype"].is_null(),
            "{state}: {cell}"
        );
        assert_eq!(cell["call_state"], state);
        assert_eq!(row(&grid, "SLCO1B1")["status"], "found", "a gene that was read stays");

        // the query for the gene names it as not assessed beside the row
        let q = FindingsQuery {
            gene: Some("CYP2C19"),
            ..FindingsQuery::default()
        };
        let one = list_findings_typed(&mut c, alex, &gate, &q).await?;
        assert_eq!(one.findings.len(), 1);
        assert_eq!(one.not_assessed.len(), 1, "{state}: {:?}", one.not_assessed);
        assert_eq!(one.not_assessed[0]["gene"], "CYP2C19");
    }
    Ok(())
}

#[tokio::test]
async fn between_two_sources_a_call_wins_over_an_unread_row() -> R {
    for called_first in [true, false] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let alex = e.profile("alex");
        // the called row has the lower confidence, so confidence alone would pick the unread one
        let mut called = stated("alt");
        fact_mut(&mut called, "CYP2C19")["confidence"]["level"] = json!("medium");
        let mut unread = stated("no_call");
        fact_mut(&mut unread, "CYP2C19")["value"]["phenotype"] = json!("Normal Metabolizer");
        unread["subject"]["sample_id"] = json!("AR-02");
        let files = if called_first {
            [called, unread]
        } else {
            [unread, called]
        };
        for f in &files {
            e.seed(&mut c, "alex", f, &[]).await?;
        }
        let drug = pgx_for_drug(&mut c, alex, CLOPIDOGREL, None).await?;
        let cyp = row(&drug, "CYP2C19");
        assert_eq!(cyp["call_state"], "alt", "called first: {called_first}: {cyp}");
        assert_eq!(cyp["phenotype"], "Intermediate Metabolizer");
        assert_eq!(cyp["status"], "found");
    }
    Ok(())
}

#[tokio::test]
async fn the_grid_shows_no_marker_that_was_not_read() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::alex_facts();
    let mut other = fact_mut(&mut doc, "HLA-B").clone();
    other["id"] = json!(fact_id("hla", "HLA-B", "HLA-B*15:02"));
    other["value"]["marker"] = json!("HLA-B*15:02");
    other["value"]["present"] = json!(true);
    other["value"]["call_state"] = json!("no_call");
    if let Some(facts) = doc["facts"].as_array_mut() {
        facts.push(other);
    }
    e.seed(&mut c, "alex", &doc, &[]).await?;
    let gate = Gate::new(false, false);
    let all = list_findings_typed(&mut c, e.profile("alex"), &gate, &FindingsQuery::default()).await?;
    let grid = pgx_grid(&all, None);
    let cell = row(&grid, "HLA-B");
    assert_eq!(cell["status"], "found");
    assert_eq!(cell["actionable"], false, "{cell}");
    let markers: Vec<&Value> = cell["markers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| &m["marker"])
        .collect();
    assert_eq!(markers, ["HLA-B*58:01"], "{cell}");
    Ok(())
}

#[tokio::test]
async fn an_unread_row_below_the_evidence_level_is_not_withheld() -> R {
    for (state, status) in [("no_call", "not_assessed"), ("alt", "withheld")] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut doc = stated(state);
        fact_mut(&mut doc, "CYP2C19")["evidence"]["level"] = json!("E4");
        e.seed(&mut c, "alex", &doc, &[]).await?;
        let gate = Gate::new(false, false);
        let all = list_findings_typed(&mut c, e.profile("alex"), &gate, &FindingsQuery::default()).await?;
        let grid = pgx_grid(&all, None);
        assert_eq!(row(&grid, "CYP2C19")["status"], status, "{state}");
    }
    Ok(())
}

/// Sam's whole genome, sample `sample`, whose carrier panel calls CFTR assessed, with one CFTR carrier
/// finding per `(position, call state)`.
fn sam_genome(sample: &str, sites: &[(i64, &str)]) -> Value {
    let alex = synthetic::alex_facts();
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!(sample);
    doc["assay"] = alex["assay"].clone();
    if let Some(cov) = doc["coverage"].as_array_mut() {
        cov.push(json!({"scope": "gene", "id": "CFTR", "panel": "carrier", "state": "assessed"}));
    }
    for (pos, state) in sites {
        let vrs = synthetic::vrs_id("chr7", *pos, "A", "G");
        let genotype = match *state {
            "alt" => json!({"call_state": "alt", "gt": "0/1", "zygosity": "het"}),
            "ref" => json!({"call_state": "ref", "gt": "0/0", "zygosity": "ref"}),
            other => json!({"call_state": other}),
        };
        let fact = json!({
            "id": fact_id("carrier", "CFTR", &vrs),
            "category": "carrier",
            "gene": "CFTR",
            "variants": [{"chrom": "chr7", "pos": pos, "ref": "A", "alt": "G", "vrs_id": vrs, "genotype": genotype}],
            "condition": {"name": "Made-up condition", "inheritance": "AR"},
            "summary": "A made-up site (synthetic).",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        });
        if let Some(facts) = doc["facts"].as_array_mut() {
            facts.push(fact);
        }
    }
    doc
}

/// The CFTR row of the couple view of Alex, who carries one CFTR variant, and Sam with `files`.
async fn cftr_row(files: &[Value]) -> anyhow::Result<Value> {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.seed(&mut c, "alex", &synthetic::alex_facts(), &[]).await?;
    for f in files {
        e.seed(&mut c, "sam", f, &[]).await?;
    }
    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    let sam = load_person(&mut c, &e.blobs, e.profile("sam"), "Sam").await?;
    let gate = Gate::new(true, false);
    let couple = join(&alex, &sam, &gate, &gate, "en")?;
    Ok(row(&couple.rows, "CFTR").clone())
}

#[tokio::test]
async fn a_carrier_site_that_was_not_read_is_never_not_detected_in_the_couple_view() -> R {
    const SITE: i64 = 117_600_000;
    // the control: the same finding read as reference leaves the assessed gene without a variant
    let read = cftr_row(&[sam_genome("SR-01", &[(SITE, "ref")])]).await?;
    assert_eq!(read["b"]["state"], "not_detected", "{read}");
    for state in UNREAD {
        let r = cftr_row(&[sam_genome("SR-01", &[(SITE, state)])]).await?;
        assert_eq!(r["b"]["state"], "not_assessed", "{state}: {r}");
        assert_eq!(r["kind"], "ar_one_not_assessed", "{state}: {r}");
    }
    // another whole genome that read the site still speaks for the gene
    let two = [
        sam_genome("SR-01", &[(SITE, "no_call")]),
        sam_genome("SR-02", &[(SITE, "ref")]),
    ];
    let r = cftr_row(&two).await?;
    assert_eq!(r["b"]["state"], "not_detected", "{r}");
    Ok(())
}

#[tokio::test]
async fn a_second_site_that_was_not_read_leaves_no_figure() -> R {
    const SITES: (i64, i64) = (117_600_000, 117_600_100);
    let read = cftr_row(&[sam_genome("SR-01", &[(SITES.0, "alt"), (SITES.1, "ref")])]).await?;
    assert_eq!(read["kind"], "ar_both", "{read}");
    let r = cftr_row(&[sam_genome("SR-01", &[(SITES.0, "alt"), (SITES.1, "no_call")])]).await?;
    assert_eq!(r["kind"], "ar_both_no_figure", "{r}");
    assert!(r["risk"].is_null(), "{r}");
    Ok(())
}

/// The file may tag a finding sensitive although its gene is not on our list: the gene may not be named while
/// sensitive results are switched off, whether or not the site was read.
#[tokio::test]
async fn a_sensitive_site_that_was_not_read_withholds_its_row() -> R {
    // a made-up gene at a position on the carrier list; a tagged one sits inside BRCA2, which is on the
    // sensitive list too
    let genome = |state: &str, level: &str| {
        let (chrom, pos) = if level == "normal" {
            ("chr7", 117_570_000)
        } else {
            ("chr13", 32_330_000)
        };
        let mut doc = sam_genome("SR-01", &[(pos, state)]);
        let vrs = synthetic::vrs_id(chrom, pos, "A", "G");
        let fact = fact_mut(&mut doc, "CFTR");
        fact["id"] = json!(fact_id("carrier", "MADEUP1", &vrs));
        fact["gene"] = json!("MADEUP1");
        fact["variants"][0]["chrom"] = json!(chrom);
        fact["variants"][0]["vrs_id"] = json!(vrs);
        fact["sensitivity"]["level"] = json!(level);
        doc
    };
    for (state, level, withheld) in [
        ("alt", "sensitive", true),
        ("no_call", "sensitive", true),
        ("not_covered", "sensitive", true),
        // the control: an unread finding the file does not tag hides nothing
        ("no_call", "normal", false),
    ] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut carrier = synthetic::alex_facts();
        *fact_mut(&mut carrier, "CFTR") = fact_mut(&mut genome("alt", "normal"), "MADEUP1").clone();
        e.seed(&mut c, "alex", &carrier, &[]).await?;
        e.seed(&mut c, "sam", &genome(state, level), &[]).await?;
        let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
        let sam = load_person(&mut c, &e.blobs, e.profile("sam"), "Sam").await?;
        for open in [false, true] {
            let gate = Gate::new(open, false);
            let couple = join(&alex, &sam, &gate, &gate, "en")?;
            let named = json!(couple.rows).to_string().contains("MADEUP1");
            assert_eq!(
                named,
                open || !withheld,
                "{state} {level}, switch on: {open}: {:?}",
                couple.rows
            );
            assert_eq!(
                couple.withheld > 0,
                withheld && !open,
                "{state} {level}, switch on: {open}"
            );
        }
    }
    Ok(())
}
