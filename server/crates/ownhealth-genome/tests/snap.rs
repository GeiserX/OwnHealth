//! Scratch only. Which records a comparison files for a dataset, by what the dataset holds. All data is synthetic.
mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use common::{Env, R, env};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_genome::clinvar::{self, FactAlleles, carried_records};
use ownhealth_genome::synthetic::{self, VcfRow, write_vcf};
use serde_json::{Value, json};

const PLP: &str = "Pathogenic";
const VUS: &str = "Uncertain_significance";
/// The places of finding one, of finding two, and of a call that no finding names.
const SPOT: [i64; 3] = [1_000_000, 1_000_010, 1_000_020];
/// (place, record, class)
type Row = (usize, i64, &'static str);
type Set = BTreeMap<i64, (String, i16)>;

fn fact(n: usize, at: usize) -> Value {
    let vrs = synthetic::vrs_id("chr3", SPOT[at], "C", "T");
    let gene = format!("SYNTH{n}");
    json!({"id": ownhealth_genome::fact_id("monogenic_pathogenic", &gene, &vrs), "category": "monogenic_pathogenic",
        "gene": gene, "variants": [{"chrom": "chr3", "pos": SPOT[at], "ref": "C", "alt": "T", "vrs_id": vrs,
        "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}], "summary": "A made-up finding.",
        "evidence": {"level": "E1", "native": "synthetic", "clinvar_stars": 2},
        "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": "normal"},
        "condition": {"name": "A made-up condition", "inheritance": "AD"}})
}

fn release(dir: &Path, name: &str, rows: &[Row]) -> anyhow::Result<PathBuf> {
    let mut rows = rows.to_vec();
    rows.sort_unstable();
    let mut text = "##fileformat=VCFv4.1\n##fileDate=20261005\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n".to_string();
    for (at, vid, class) in rows {
        text.push_str(&format!(
            "3\t{}\t{vid}\tC\tT\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,_no_conflicts;\
             CLNSIG={class};GENEINFO=SYNTH:1\n",
            SPOT[at]
        ));
    }
    let path = dir.join(name);
    std::fs::write(&path, text)?;
    Ok(path)
}

/// The set filed for a dataset with findings at `at`, after a comparison with `used`.
async fn filed(at: &[usize], calls: bool, used: &[Row]) -> anyhow::Result<(Set, Set)> {
    let e: Env = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!(at.iter().enumerate().map(|(n, at)| fact(n, *at)).collect::<Vec<_>>());
    let mut files = Vec::new();
    if calls {
        let rows: Vec<VcfRow> = SPOT.iter().map(|p| VcfRow::new("chr3", *p, "C", "T", "0/1")).collect();
        files.push(("calls_vcf".to_string(), write_vcf("LR-01.vcf.gz", &rows, "LR-01")?));
    }
    let (doc, attached) = synthetic::with_files(&doc, &e.blobs, BlobOwner::Reference, &files)?;
    e.seed(&mut c, "lucia", &doc, &attached).await?;
    let path = release(e.dir.path(), "used.vcf", used)?;
    let r = clinvar::diff_release(&e.db.pool, &e.blobs, &path).await?;
    anyhow::ensure!(r.datasets.len() == 1 && r.datasets[0].skipped.is_none(), "{r:?}");
    let rows: Vec<(i64, String, i16)> =
        sqlx::query_as("select variation_id, significance, stars from clinvar_carried").fetch_all(&mut *c).await?;
    // The same set rebuilt from the published release, at the alleles this dataset is compared by.
    let published = release(e.dir.path(), "published.vcf", &PUBLISHED)?;
    let alleles = if calls { SPOT.to_vec() } else { at.iter().map(|a| SPOT[*a]).collect() };
    let mut person =
        FactAlleles::new(alleles.into_iter().map(|p| ((3, p), "C".to_string(), "T".to_string())).collect());
    let rebuilt = carried_records(&published, &mut person)?.1;
    Ok((
        rows.into_iter().map(|(v, s, n)| (v, (s, n))).collect(),
        rebuilt.into_iter().map(|c| (c.variation_id, (c.significance, c.stars))).collect(),
    ))
}

/// The published release: one record at each finding.
const PUBLISHED: [Row; 2] = [(0, 101, PLP), (1, 102, PLP)];

fn verdict(filed: &Set, rebuilt: &Set) -> &'static str {
    match (filed.is_empty(), filed == rebuilt) {
        (true, _) => "pending (empty)",
        (_, true) => "goes on",
        _ => "pending (differs)",
    }
}

/// Findings [0, 1] against [0] alone, or [2, 1] against [2], where nothing is filed for the first one.
#[tokio::test]
async fn sets() -> R {
    let used: [(&str, Vec<Row>); 8] = [
        ("published file", PUBLISHED.to_vec()),
        ("class differs at the first", vec![(0, 101, VUS), (1, 102, PLP)]),
        ("class differs at the second", vec![(0, 101, PLP), (1, 102, VUS)]),
        ("record missing at the first", vec![(1, 102, PLP)]),
        ("record missing at the second", vec![(0, 101, PLP)]),
        ("extra record at the first", vec![(0, 101, PLP), (0, 103, VUS), (1, 102, PLP)]),
        ("extra record at the second", vec![(0, 101, PLP), (1, 102, PLP), (1, 103, VUS)]),
        ("record 102 at the place of the first", vec![(0, 101, PLP), (0, 102, PLP)]),
    ];
    for calls in [true, false] {
        for first in [0, 2] {
            for (what, rows) in &used {
                let (a, b) = tokio::try_join!(filed(&[first], calls, rows), filed(&[first, 1], calls, rows))?;
                println!(
                    "SET calls={calls} first_has_record={} | {what} | one finding: {:?} -> {} | two findings: {:?} -> {}",
                    first == 0,
                    a.0,
                    verdict(&a.0, &a.1),
                    b.0,
                    verdict(&b.0, &b.1)
                );
            }
        }
    }
    Ok(())
}

/// How often nothing is filed, over the shapes of the last release and of the findings.
#[tokio::test]
async fn empties() -> R {
    let states: [&[Row]; 5] = [&[], &[(0, 101, PLP)], &[(0, 101, VUS)], &[(1, 101, PLP)], &[(1, 101, VUS)]];
    for calls in [true, false] {
        for (name, at) in [("one", vec![0]), ("two, same place", vec![0, 0]), ("two, other place", vec![0, 1]), ("two, elsewhere", vec![0, 2])] {
            let mut n = 0;
            for s in states {
                n += usize::from(filed(&at, calls, s).await?.0.is_empty());
            }
            println!("EMPTY calls={calls} findings={name}: {n} of {}", states.len());
        }
    }
    Ok(())
}
