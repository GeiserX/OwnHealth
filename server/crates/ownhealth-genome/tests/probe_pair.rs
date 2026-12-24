//! Scratch only: what the guardians of a made-up child and a person of age read today, with a calls VCF.
mod common;
use common::{Env, R, env};
use ownhealth_genome::clinvar;
use ownhealth_genome::synthetic::{self, VcfRow, write_vcf};
use serde_json::{Value, json};

const PLP: &str = "Pathogenic";
const MULTI: &str = "criteria_provided,_multiple_submitters,_no_conflicts";

/// One site: chromosome, position, REF, ALT.
type At = (&'static str, i64, &'static str, &'static str);

fn fact(category: &str, gene: &str, level: &str, sites: &[At], number: Option<i64>) -> Value {
    let sites: Vec<Value> = sites
        .iter()
        .map(|(c, pos, r, a)| {
            let chrom = format!("chr{c}");
            let mut v = json!({"chrom": chrom, "pos": pos, "ref": r, "alt": a,
                "vrs_id": synthetic::vrs_id(&chrom, *pos, r, a),
                "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}});
            if let Some(n) = number {
                v["clinvar_variation_id"] = json!(n);
            }
            v
        })
        .collect();
    let key = if category == "pgx" {
        gene.to_string()
    } else {
        sites[0]["vrs_id"].as_str().unwrap_or_default().into()
    };
    let mut f = json!({"id": ownhealth_genome::fact_id(category, gene, &key), "category": category, "gene": gene,
        "variants": sites, "summary": "A made-up finding.", "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": level}});
    if category == "pgx" {
        f["value"] = json!({"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"});
    } else {
        f["evidence"]["clinvar_stars"] = json!(2);
        f["condition"] = json!({"name": "A made-up condition", "inheritance": "AR"});
    }
    f
}

async fn person(facts: &[Value], calls: &[VcfRow], releases: &[Vec<(At, i64, &str, &str)>]) -> anyhow::Result<Env> {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::lucia_facts();
    let mut all = vec![fact("pgx", "SYNTH9", "normal", &[("4", 2_000_000, "C", "T")], None)];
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
        rows.sort_by_key(|r| (r.0.0.parse::<i64>().unwrap_or(99), r.0.1));
        for ((c, pos, r, a), id, class, stars) in rows {
            text += &format!("{c}\t{pos}\t{id}\t{r}\t{a}\t.\t.\tCLNREVSTAT={stars};CLNSIG={class};GENEINFO=SYNTH3:1\n");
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

/// A gene list is kept by place: a sensitive gene (BRCA2) and one of the carrier panel (HFE), each with 2 kb around it.
#[tokio::test]
async fn pairs() -> R {
    const OWN: At = ("3", 1_000_700, "C", "T");
    const RAW: At = ("3", 1_000_600, "C", "T");
    const IN_SENSITIVE: At = ("13", 32_338_000, "A", "G");
    const IN_PANEL: At = ("6", 26_092_913, "G", "A");
    // begin before the 2 kb and reach into them
    const INTO_SENSITIVE: At = ("13", 32_313_080, "CAAAAAAAAAAA", "C");
    const INTO_PANEL: At = ("6", 26_085_220, "CAAAAAAAAAAA", "C");
    let mono = "monogenic_pathogenic";
    let own = |n| fact("pgx", "SYNTH3", "normal", &[OWN], n);
    let cases = [
        (
            "1 adult-onset, inside a sensitive gene",
            vec![],
            fact(mono, "SYNTH3", "adult_onset", &[IN_SENSITIVE], None),
            IN_SENSITIVE,
        ),
        (
            "2 carrier, inside a panel gene",
            vec![],
            fact("carrier", "HFE", "normal", &[IN_PANEL], None),
            IN_PANEL,
        ),
        (
            "3 hidden by the name of a panel gene, place on no list",
            vec![],
            fact(mono, "HFE", "normal", &[RAW], None),
            RAW,
        ),
        (
            "4 two sites, the second on no list",
            vec![],
            fact(mono, "HFE", "normal", &[IN_PANEL, RAW], None),
            RAW,
        ),
        (
            "5 a deletion that reaches into a panel gene",
            vec![],
            fact("carrier", "HFE", "normal", &[INTO_PANEL], None),
            INTO_PANEL,
        ),
        (
            "6 a deletion that reaches into a sensitive gene",
            vec![],
            fact(mono, "SYNTH3", "adult_onset", &[INTO_SENSITIVE], None),
            INTO_SENSITIVE,
        ),
        (
            "7 a finding that shows is at the variant",
            vec![own(None)],
            fact(mono, "HFE", "normal", &[RAW], None),
            OWN,
        ),
        (
            "8 a finding that shows elsewhere names the number",
            vec![own(Some(900040))],
            fact(mono, "HFE", "normal", &[RAW], None),
            RAW,
        ),
        (
            "9 the same, the hidden one names it too",
            vec![own(Some(900040))],
            fact(mono, "HFE", "normal", &[RAW], Some(900040)),
            RAW,
        ),
    ];
    for (what, own, hidden, at) in cases {
        for vcf in [true, false] {
            let mut said = Vec::new();
            for with in [false, true] {
                let mut facts = own.clone();
                if with {
                    facts.push(hidden.clone());
                }
                let calls = [at, OWN].map(|(c, p, r, a)| VcfRow::new(&format!("chr{c}"), p, r, a, "0/1"));
                let calls = if at == OWN { &calls[..1] } else { &calls[..] };
                let releases = ["Benign", PLP, "Uncertain_significance"].map(|c| vec![(at, 900040, c, MULTI)]);
                let e = match person(&facts, if vcf { calls } else { &[] }, &releases).await {
                    Ok(e) => e,
                    Err(e) => {
                        println!("PAIR | {what} | calls file {vcf} | NOT ACCEPTED: {e:#}");
                        break;
                    }
                };
                for minor in [true, false] {
                    let lines: Vec<String> = read(&e, minor).await?.into_iter().map(|r| r.1).collect();
                    let who = if minor { "guardian" } else { "of age  " };
                    println!(
                        "PAIR | {what} | calls file {vcf} | hidden finding {with} | {who} | {}",
                        lines.join("; ")
                    );
                    if minor {
                        said.push(lines);
                    }
                }
            }
            if said.len() == 2 {
                println!(
                    "SAME FOR THE GUARDIAN | {what} | calls file {vcf} | {}",
                    said[0] == said[1]
                );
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
            a.extend(old.map(|(c, s)| (("3", pos, "C", "T"), id, c, s)));
            b.extend(new.map(|(c, s)| (("3", pos, "C", "T"), id, c, s)));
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
