//! Scratch only: what the guardians of a made-up child and a person of age read today, with a calls VCF.
mod common;
use common::{Env, R, env};
use ownhealth_genome::clinvar;
use ownhealth_genome::synthetic::{self, VcfRow, write_vcf};
use serde_json::{Value, json};

const OWN: i64 = 1_000_700;
const RAW: i64 = 1_000_600;
const PLP: &str = "Pathogenic";
const MULTI: &str = "criteria_provided,_multiple_submitters,_no_conflicts";

fn fact(category: &str, pos: i64, level: &str, number: Option<i64>) -> Value {
    let vrs = synthetic::vrs_id("chr3", pos, "C", "T");
    let mut site = json!({"chrom": "chr3", "pos": pos, "ref": "C", "alt": "T", "vrs_id": vrs,
                          "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}});
    if let Some(n) = number {
        site["clinvar_variation_id"] = json!(n);
    }
    let mut f = json!({"id": ownhealth_genome::fact_id(category, "SYNTH3", &vrs), "category": category, "gene": "SYNTH3",
        "variants": [site], "summary": "A made-up finding.", "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": level}});
    if category == "pgx" {
        f["value"] = json!({"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"});
    } else {
        f["evidence"]["clinvar_stars"] = json!(2);
        f["condition"] = json!({"name": "A made-up condition", "inheritance": "AD"});
    }
    f
}

async fn person(facts: &[Value], calls: &[VcfRow], releases: &[Vec<(i64, i64, &str, &str)>]) -> anyhow::Result<Env> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::lucia_facts();
    let mut all = vec![fact("pgx", 2_000_000, "normal", None)];
    all.extend_from_slice(facts);
    doc["facts"] = json!(all);
    let files: Vec<_> = if calls.is_empty() {
        vec![]
    } else {
        vec![("calls_vcf".to_string(), write_vcf("LR-01.vcf.gz", calls, "LR-01")?)]
    };
    let (doc, attached) = synthetic::with_files(&doc, &e.blobs, ownhealth_core::blobs::BlobOwner::Reference, &files)?;
    e.seed(&mut c, "lucia", &doc, &attached).await?;
    for (n, rows) in releases.iter().enumerate() {
        let mut text = format!(
            "##fileformat=VCFv4.1\n##fileDate=202610{:02}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n",
            n + 1
        );
        let mut rows = rows.clone();
        rows.sort_by_key(|r| r.0);
        for (pos, id, class, stars) in rows {
            text += &format!("3\t{pos}\t{id}\tC\tT\t.\t.\tCLNREVSTAT={stars};CLNSIG={class};GENEINFO=SYNTH3:1\n");
        }
        let file = e.dir.path().join(format!("{n}.vcf"));
        std::fs::write(&file, text)?;
        let done = clinvar::diff_release(&e.db.pool, &e.blobs, &file).await?;
        assert!(
            done.datasets.iter().all(|d| d.error.is_none() && d.skipped.is_none()),
            "{done:?}"
        );
    }
    Ok(e)
}

/// (record, release, kind, old class, new class, new stars, alert on file) of the last or of all releases.
async fn read(e: &Env, minor: bool) -> anyhow::Result<Vec<(i64, String)>> {
    let mut c = e.conn().await?;
    Ok(sqlx::query_as(
        "select variation_id, concat_ws(' ', release_to, kind, 'alert=' || alerted) from genome_event \
         where profile_id = $1 and not ($2 and (sensitive or adult_onset or carrier)) order by release_to, variation_id",
    )
    .bind(e.profile("lucia"))
    .bind(minor)
    .fetch_all(&mut *c)
    .await?)
}

#[tokio::test]
async fn pairs() -> R {
    let calls = [RAW, OWN].map(|p| VcfRow::new("chr3", p, "C", "T", "0/1"));
    let at = |pos| {
        ["Benign", PLP, "Uncertain_significance"]
            .map(|c| vec![(pos, 900040, c, MULTI)])
            .to_vec()
    };
    let hidden = || fact("monogenic_pathogenic", RAW, "adult_onset", None);
    for (what, own, changed) in [
        ("only the calls bring the variant", vec![], RAW),
        (
            "a finding that shows is at the variant",
            vec![fact("pgx", OWN, "normal", None)],
            OWN,
        ),
        (
            "a finding that shows elsewhere names the number",
            vec![fact("pgx", OWN, "normal", Some(900040))],
            RAW,
        ),
    ] {
        for vcf in [true, false] {
            for with in [false, true] {
                let mut facts = own.clone();
                if with {
                    facts.push(hidden());
                }
                let e = person(&facts, if vcf { &calls } else { &[] }, &at(changed)).await?;
                for minor in [true, false] {
                    let said: Vec<String> = read(&e, minor).await?.into_iter().map(|r| r.1).collect();
                    let who = if minor { "guardian" } else { "of age  " };
                    println!(
                        "PAIR | {what} | calls file {vcf} | hidden finding {with} | {who} | {}",
                        said.join("; ")
                    );
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn every_kind_of_change() -> R {
    let single = "criteria_provided,_single_submitter";
    let states: [Option<(&str, &str)>; 7] = [
        None,
        Some(("Benign", MULTI)),
        Some(("Uncertain_significance", MULTI)),
        Some(("Conflicting_classifications_of_pathogenicity", single)),
        Some(("drug_response", MULTI)),
        Some((PLP, "no_assertion_criteria_provided")),
        Some((PLP, MULTI)),
    ];
    let (mut a, mut b, mut calls, mut names) = (vec![], vec![], vec![], vec![]);
    for (i, old) in states.iter().enumerate() {
        for (j, new) in states.iter().enumerate() {
            let (pos, id) = (1_100_000 + (i * 7 + j) as i64 * 100, 910_000 + (i * 7 + j) as i64);
            calls.push(VcfRow::new("chr3", pos, "C", "T", "0/1"));
            a.extend(old.map(|(c, s)| (pos, id, c, s)));
            b.extend(new.map(|(c, s)| (pos, id, c, s)));
            names.push((id, format!("{old:?} -> {new:?}")));
        }
    }
    let e = person(&[], &calls, &[a, b]).await?;
    let said = read(&e, true).await?;
    for (id, name) in names {
        for (_, s) in said.iter().filter(|r| r.0 == id) {
            println!("KIND | {name} | {s}");
        }
    }
    Ok(())
}
