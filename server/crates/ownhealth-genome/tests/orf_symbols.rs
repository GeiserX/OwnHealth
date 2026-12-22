//! A gene HGNC writes with a lowercase `orf` (C9orf72) imports, is found in any letter case, is withheld like any
//! other gene of the sensitive and carrier lists, and shows as HGNC writes it. Made-up findings.

mod common;

use common::{Env, R, env};
use ownhealth_genome::couple::{join, load_person};
use ownhealth_genome::findings::pgx_grid;
use ownhealth_genome::withdrawal::{list_withdrawn, restore, withdraw};
use ownhealth_genome::{Findings, FindingsQuery, Gate, fact_id, list_findings_typed, synthetic};
use serde_json::{Value, json};
use sqlx::PgConnection;

const SPELLINGS: [&str; 3] = ["C9orf72", "c9orf72", "C9ORF72"];

/// A made-up carrier finding at one position of `gene`, tagged `normal` by the file.
fn carrier(gene: &str, chrom: &str, pos: i64) -> Value {
    let vrs = synthetic::vrs_id(chrom, pos, "A", "G");
    json!({
        "id": fact_id("carrier", gene, &vrs),
        "category": "carrier",
        "gene": gene,
        "variants": [{"chrom": chrom, "pos": pos, "ref": "A", "alt": "G", "vrs_id": vrs,
                      "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
        "condition": {"name": "Made-up condition", "inheritance": "AR"},
        "summary": "One copy of a made-up variant (synthetic).",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

fn with(mut doc: Value, fact: Value) -> Value {
    if let Some(facts) = doc["facts"].as_array_mut() {
        facts.push(fact);
    }
    doc
}

async fn import(e: &Env, c: &mut PgConnection, slug: &str, doc: &Value) {
    let refused = e.seed(c, slug, doc, &[]).await.err().map(|x| x.to_string());
    assert_eq!(refused, None, "the file of {slug} imports");
}

async fn by_gene(e: &Env, c: &mut PgConnection, gate: &Gate, gene: &str) -> anyhow::Result<Findings> {
    let q = FindingsQuery {
        gene: Some(gene),
        ..FindingsQuery::default()
    };
    Ok(list_findings_typed(c, e.profile("alex"), gate, &q).await?)
}

#[tokio::test]
async fn an_orf_gene_finding_imports_and_is_gated_in_any_letter_case() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let doc = with(synthetic::alex_facts(), carrier("C9orf72", "chr9", 27_550_000));
    import(&e, &mut c, "alex", &doc).await;
    for gene in SPELLINGS {
        let open = by_gene(&e, &mut c, &Gate::new(true, false), gene).await?;
        assert_eq!(open.findings.len(), 1, "{gene}");
        assert_eq!(open.findings[0]["gene"], "C9orf72", "{gene}");
        // C9orf72 is on the sensitive list, whatever the file says: counted, never described
        let closed = by_gene(&e, &mut c, &Gate::new(false, false), gene).await?;
        assert!(closed.findings.is_empty(), "{gene}");
        assert_eq!(closed.withheld_sensitive, 1, "{gene}");
        // a carrier result of a minor stays withheld with the sensitive switch on
        let minor = by_gene(&e, &mut c, &Gate::new(true, true), gene).await?;
        assert!(minor.findings.is_empty() && minor.withheld_minor == 1, "{gene}");
    }
    Ok(())
}

#[tokio::test]
async fn a_wrong_lowercase_symbol_still_refuses_the_whole_file() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    for gene in ["c19orf12", "C19Orf12", "Cftr"] {
        let doc = with(synthetic::alex_facts(), carrier(gene, "chr19", 29_700_000));
        let err = e.seed(&mut c, "alex", &doc, &[]).await.err().map(|x| x.to_string());
        assert!(
            err.as_deref().is_some_and(|x| x.contains("not an HGNC gene symbol")),
            "{gene}: {err:?}"
        );
    }
    let datasets: i64 = sqlx::query_scalar("select count(*) from genome_dataset")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(datasets, 0);
    Ok(())
}

#[tokio::test]
async fn a_withdrawn_finding_stays_withdrawn_when_a_later_file_respells_its_gene() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let gate = Gate::new(true, false);
    let old = carrier("C19ORF12", "chr19", 29_700_000);
    let new = carrier("C19orf12", "chr19", 29_700_000);
    assert_ne!(old["id"], new["id"]);
    let id = |f: &Value| f["id"].as_str().unwrap_or_default().to_string();
    import(&e, &mut c, "alex", &with(synthetic::alex_facts(), old.clone())).await;
    withdraw(&mut c, alex, &id(&old), "not confirmed (made up)", None).await?;

    import(&e, &mut c, "alex", &with(synthetic::alex_facts(), new.clone())).await;
    let found = by_gene(&e, &mut c, &gate, "C19orf12").await?;
    assert!(found.findings.is_empty(), "{:?}", found.findings);
    let (listed, _) = list_withdrawn(&mut c, alex, |_| false).await?;
    let row = listed
        .iter()
        .find(|w| w["fact_id"] == new["id"])
        .cloned()
        .unwrap_or_default();
    assert_eq!(row["gene"], "C19orf12", "{listed:?}");
    assert_eq!(row["reason"], "not confirmed (made up)");

    // the person restores it: a later file does not withdraw it again
    let withdrawal = row["withdrawal_id"]
        .as_str()
        .unwrap_or_default()
        .parse::<uuid::Uuid>()?;
    restore(&mut c, alex, &id(&new), withdrawal, None).await?;
    let mut later = with(synthetic::alex_facts(), new);
    later["provenance"]["generated_utc"] = json!("2026-12-01T00:00:00Z");
    import(&e, &mut c, "alex", &later).await;
    assert_eq!(by_gene(&e, &mut c, &gate, "C19orf12").await?.findings.len(), 1);
    Ok(())
}

#[tokio::test]
async fn the_couple_view_shows_the_symbol_as_hgnc_writes_it() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let fact = carrier("C19orf12", "chr19", 29_700_000);
    import(&e, &mut c, "alex", &with(synthetic::alex_facts(), fact.clone())).await;
    import(&e, &mut c, "sam", &with(synthetic::sam_facts(), fact)).await;
    let alex = load_person(&mut c, &e.blobs, e.profile("alex"), "Alex").await?;
    let sam = load_person(&mut c, &e.blobs, e.profile("sam"), "Sam").await?;
    let gate = Gate::new(true, false);
    let couple = join(&alex, &sam, &gate, &gate, "en")?;
    let row = couple
        .rows
        .iter()
        .find(|r| r["gene"].as_str().is_some_and(|g| g.eq_ignore_ascii_case("C19orf12")))
        .cloned()
        .unwrap_or_default();
    assert_eq!(row["gene"], "C19orf12", "{:?}", couple.rows);
    assert_eq!(row["a"]["state"], "carrier");
    assert_eq!(row["b"]["state"], "carrier");
    assert!(!row["text"].to_string().contains("C19ORF12"), "{row}");
    Ok(())
}

#[test]
fn the_gene_grid_shows_the_symbol_as_hgnc_writes_it() {
    let found = Findings {
        findings: vec![json!({"id": "f_0000000000000001", "category": "pgx", "gene": "C11orf65"})],
        ..Findings::default()
    };
    let grid = pgx_grid(&found, None);
    let row = grid
        .iter()
        .find(|r| r["status"] == "found")
        .cloned()
        .unwrap_or_default();
    assert_eq!(row["gene"], "C11orf65", "{row}");
}
