//! The import contract with OwnGenome: a made-up facts file in the exact shape `og facts` writes
//! (fixtures/genome/owngenome-shape.genome-facts.json, mirrored from OwnGenome commit f66aa4ed) imports
//! whole, and each part of that shape is read the way OwnGenome means it. When OwnGenome changes what
//! it writes, this file changes with it, so a producer change that OwnHealth cannot read fails here.

mod common;

use std::collections::BTreeMap;

use common::{R, env};
use ownhealth_genome::{FindingsQuery, Gate, fact_id, list_findings_typed, validate_facts};
use serde_json::Value;

const SHAPE: &str = include_str!("../../../../fixtures/genome/owngenome-shape.genome-facts.json");

fn doc() -> anyhow::Result<Value> {
    Ok(serde_json::from_str(SHAPE)?)
}

#[test]
fn the_owngenome_shape_is_valid_and_its_ids_are_ours() -> R {
    let d = doc()?;
    let errors = validate_facts(&d).map_err(|e| anyhow::anyhow!("{e}"))?;
    assert!(errors.is_empty(), "{errors:?}");
    // What `og facts` leaves out today, and OwnHealth must not require.
    assert!(d["subject"].get("fingerprint").is_none());
    assert!(d["subject"].get("inferred_karyotype").is_none());
    assert!(d.get("qc").is_none());
    for f in d["facts"].as_array().into_iter().flatten() {
        let cat = f["category"].as_str().unwrap_or_default();
        let gene = f["gene"].as_str().unwrap_or_default();
        let key = match cat {
            "hla" => f["value"]["marker"].as_str().unwrap_or_default(),
            "prs" => f["value"]["pgs_id"].as_str().unwrap_or_default(),
            _ => gene,
        };
        assert_eq!(
            f["id"].as_str(),
            Some(fact_id(cat, gene, key).as_str()),
            "{cat} {gene} {key}"
        );
        assert!(
            f.get("variants").is_none(),
            "this shape's calls cite no site, as most OwnGenome PGx calls do"
        );
    }
    Ok(())
}

#[tokio::test]
async fn the_owngenome_shape_imports_whole_and_reads_as_meant() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let d = doc()?;
    let n = d["facts"].as_array().map_or(0, Vec::len);
    let (_, summary) = e.seed(&mut c, "sam", &d, &[]).await?;
    assert_eq!(summary.accepted as usize, n, "every fact imports");
    // The VCF is listed but not uploaded: the facts still import, and the gap is counted.
    assert_eq!(summary.reasons, BTreeMap::from([("raw_file_missing".to_string(), 1)]));

    let states: BTreeMap<String, Option<String>> = sqlx::query_as::<_, (String, Option<String>)>(
        "select fact_id, call_state from genome_finding where profile_id = $1",
    )
    .bind(e.profile("sam"))
    .fetch_all(&mut *c)
    .await?
    .into_iter()
    .collect();
    let state = |cat: &str, gene: &str, key: &str| states.get(&fact_id(cat, gene, key)).cloned().flatten();
    // A call that cites no site takes the call_state the file states.
    assert_eq!(state("pgx", "CACNA1S", "CACNA1S").as_deref(), Some("ref"));
    assert_eq!(state("pgx", "CYP2C19", "CYP2C19").as_deref(), Some("ref"), "*38/*38");
    assert_eq!(state("pgx", "CYP2C9", "CYP2C9").as_deref(), Some("alt"));
    assert_eq!(state("pgx", "CYP2D6", "CYP2D6").as_deref(), Some("no_call"));
    // One finding per tested HLA allele.
    assert_eq!(state("hla", "HLA-B", "HLA-B*58:01").as_deref(), Some("ref"));
    assert_eq!(state("hla", "HLA-B", "HLA-B*57:01").as_deref(), Some("ref"));
    assert_eq!(state("hla", "HLA-B", "HLA-B*15:02").as_deref(), Some("ref"));
    assert_eq!(state("hla", "HLA-A", "HLA-A*31:01").as_deref(), Some("alt"));

    let q = FindingsQuery {
        min_evidence: Some("E4"),
        ..Default::default()
    };
    let found = list_findings_typed(&mut c, e.profile("sam"), &Gate::new(true, false), &q).await?;
    let prs = found
        .findings
        .iter()
        .find(|f| f["category"] == "prs")
        .cloned()
        .unwrap_or_default();
    assert_eq!(prs["value"]["effect_evaluated_in"][0], "EUR", "{prs}");
    let notes: Vec<Option<String>> = sqlx::query_scalar(
        "select note from genome_coverage gc join genome_dataset d on d.id = gc.dataset_id \
         where d.profile_id = $1 and gc.target = 'CYP2D6'",
    )
    .bind(e.profile("sam"))
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(notes, vec![Some("Exon 9 was not read (88% callable)".to_string())]);
    Ok(())
}
