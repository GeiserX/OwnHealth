//! A pharmacogene or HLA row whose own call state says the site was not read is no result for any reader,
//! whatever phenotype it carries. Made-up findings.

mod common;

use common::{R, env, fact_mut};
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
