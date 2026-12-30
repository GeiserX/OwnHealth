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

/// The file with one more carrier finding at the same place, its gene spelled as `gene`, from run `n`.
fn run(gene: &str, n: u32) -> Value {
    let mut doc = with(synthetic::alex_facts(), carrier(gene, "chr19", 29_700_000));
    doc["provenance"]["generated_utc"] = json!(format!("2026-10-{:02}T09:15:00Z", n + 1));
    doc
}

#[tokio::test]
async fn a_withdrawal_and_a_restore_hold_whatever_the_spelling_of_the_gene() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let gate = Gate::new(true, false);
    import(&e, &mut c, "alex", &run("C19ORF12", 1)).await;
    let found = by_gene(&e, &mut c, &gate, "C19orf12").await?;
    let id = found.findings[0]["id"].as_str().unwrap_or_default().to_string();
    let out = withdraw(&mut c, alex, &id, "not confirmed (made up)", None).await?;
    let withdrawal = out["withdrawal_id"]
        .as_str()
        .unwrap_or_default()
        .parse::<uuid::Uuid>()?;

    // the next runs respell the gene, there and back: still withdrawn, at every instant
    for (gene, n) in [("C19orf12", 2), ("C19ORF12", 3), ("C19orf12", 4)] {
        import(&e, &mut c, "alex", &run(gene, n)).await;
        let found = by_gene(&e, &mut c, &gate, gene).await?;
        assert!(found.findings.is_empty(), "{gene}, run {n}: {:?}", found.findings);
        let (listed, _) = list_withdrawn(&mut c, alex, false, |_| false).await?;
        assert_eq!(listed.len(), 1, "{gene}, run {n}: {listed:?}");
        assert_eq!(listed[0]["reason"], "not confirmed (made up)");
        assert_eq!(listed[0]["gene"], "C19orf12", "{gene}, run {n}");
    }
    // restored once, it stays restored under both spellings
    restore(&mut c, alex, &id, withdrawal, None).await?;
    for (gene, n) in [("C19ORF12", 5), ("C19orf12", 6)] {
        import(&e, &mut c, "alex", &run(gene, n)).await;
        let found = by_gene(&e, &mut c, &gate, gene).await?;
        assert_eq!(found.findings.len(), 1, "{gene}, run {n}");
        assert_eq!(found.findings[0]["id"], id.as_str(), "{gene}, run {n}");
    }
    Ok(())
}

#[tokio::test]
async fn two_sources_that_spell_a_gene_differently_hold_one_finding() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    import(&e, &mut c, "alex", &run("C19ORF12", 1)).await;
    let mut other = run("C19orf12", 2);
    other["subject"]["sample_id"] = json!("AR-02");
    import(&e, &mut c, "alex", &other).await;
    let found = by_gene(&e, &mut c, &Gate::new(true, false), "C19orf12").await?;
    assert_eq!(found.findings.len(), 1, "{:?}", found.findings);
    assert_eq!(found.findings[0]["n_sources"], 2);

    // one file that holds both spellings of one finding names it twice
    let mut twice = run("C19ORF12", 3);
    twice = with(twice, carrier("C19orf12", "chr19", 29_700_000));
    let err = e.seed(&mut c, "alex", &twice, &[]).await.err().map(|x| x.to_string());
    assert!(
        err.as_deref().is_some_and(|x| x.contains("duplicate fact id")),
        "{err:?}"
    );

    // nor may two findings share the id the file gives, whatever id one of them is stored under
    let id = carrier("C19orf12", "chr19", 29_700_000)["id"].clone();
    let ancestry = json!({"id": id, "category": "ancestry", "summary": "Made up.", "value": {},
                          "evidence": {"level": "E3", "native": "synthetic"},
                          "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": "normal"}});
    let shared = with(run("C19orf12", 4), ancestry);
    let err = e.seed(&mut c, "alex", &shared, &[]).await.err().map(|x| x.to_string());
    assert!(
        err.as_deref().is_some_and(|x| x.contains("duplicate fact id")),
        "{err:?}"
    );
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
