//! A local rule may write an open reading frame gene in capitals (`C19ORF12`), as files did before both spellings
//! were accepted: it still matches the finding, whose gene reads as HGNC writes it. Made-up rules and findings.

mod common;

use common::{as_of, seeded};
use ownhealth_rules::engine::evaluate;
use ownhealth_rules::load_pack;
use serde_json::{Value, json};

#[tokio::test]
async fn a_local_rule_matches_an_orf_gene_in_either_spelling() -> anyhow::Result<()> {
    let s = seeded().await?;
    let mut rows = s.findings("alex");
    for f in &mut rows {
        if f["gene"] == "SLCO1B1" || f["gene"] == "LPA" {
            f["gene"] = json!("C19orf12");
        }
    }
    s.set_findings("alex", rows);
    let mut tx = s.pool().begin().await?;
    // the last one is the control: another gene matches nothing
    for (spelling, matches) in [("C19ORF12", true), ("C19orf12", true), ("C19ORF13", false)] {
        let mut pack = (*load_pack()?).clone();
        for rule in &mut pack.rules {
            if rule["id"] == "pgx.slco1b1.statin" {
                rule.insert("gene".into(), json!(spelling));
            }
            if rule["id"] == "genelab.lpa.lpa" {
                rule.insert("gene".into(), json!([spelling]));
                // a lab nobody measured, that no other rule asks for
                rule.insert("labs".into(), json!(["made_up_lab"]));
            }
        }
        let ev = evaluate(&mut tx, s.pid("alex"), as_of(), &pack, None, None).await?;
        let flagged = ev
            .flags
            .iter()
            .any(|f| f.get("rule").and_then(Value::as_str) == Some("pgx.slco1b1.statin"));
        assert_eq!(flagged, matches, "gene_drug rule on {spelling}: {:?}", ev.flags);
        let asked = json!(ev.never_measured).to_string().contains("genelab.lpa.lpa");
        assert_eq!(asked, matches, "gene_lab rule on {spelling}: {:?}", ev.never_measured);
    }
    Ok(())
}
