//! Scratch only. Made-up persons. OH_NEW: this version, after an older app; unset: a version that goes on by itself.
mod common;

use std::path::{Path, PathBuf};

use common::{Env, env};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_genome::clinvar;
use ownhealth_genome::synthetic::{self, VcfRow, write_vcf};
use serde_json::{Value, json};

type R<T = ()> = anyhow::Result<T>;

fn rows(path: &Path) -> R<Vec<VcfRow>> {
    let mut out = Vec::new();
    for l in std::fs::read_to_string(path)?.lines() {
        let f: Vec<&str> = l.split('\t').collect();
        out.push(VcfRow::new(f[0], f[1].parse()?, f[2], f[3], "0/1"));
    }
    Ok(out)
}

/// The findings of a child: one for each line, `show` or `keep` first. `second`: with those that are kept back.
fn facts(path: &Path, slug: &str, second: bool) -> R<Value> {
    let mut doc = if slug == "lucia" {
        synthetic::lucia_facts()
    } else {
        synthetic::alex_facts()
    };
    if slug != "lucia" {
        return Ok(doc);
    }
    let all = doc["facts"].as_array().cloned().unwrap_or_default();
    let of = |gene: &str| all.iter().find(|f| f["gene"] == gene).cloned().unwrap_or_default();
    let mut out = Vec::new();
    for (i, l) in std::fs::read_to_string(path)?.lines().enumerate() {
        let f: Vec<&str> = l.split('\t').collect();
        let kept = f[0] == "keep";
        if kept && !second {
            continue;
        }
        let mut fact = of(if kept { "CFTR" } else { "TPMT" });
        let (chrom, pos): (&str, i64) = (f[1], f[2].parse()?);
        let vrs = synthetic::vrs_id(chrom, pos, f[3], f[4]);
        let gene = if kept { "CFTR".to_string() } else { format!("SYNTH{i}") };
        fact["gene"] = json!(gene);
        let cat = if kept { "carrier" } else { "pgx" };
        fact["id"] = json!(ownhealth_genome::fact_id(cat, &gene, if kept { &vrs } else { &gene }));
        fact["variants"] = json!([{"chrom": chrom, "pos": pos, "ref": f[3], "alt": f[4], "vrs_id": vrs,
            "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}]);
        out.push(fact);
    }
    doc["facts"] = json!(out);
    Ok(doc)
}

async fn person(e: &Env, slug: &str, calls: &Path, found: &Path, second: bool) -> R {
    let mut doc = facts(found, slug, second)?;
    doc["provenance"]["db_versions"]["clinvar"] = json!("2026-01-01");
    let sample = doc["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
    let files = [(
        "calls_vcf".to_string(),
        write_vcf(&format!("{sample}.vcf.gz"), &rows(calls)?, &sample)?,
    )];
    let (doc, attached) = synthetic::with_files(&doc, &e.blobs, BlobOwner::Reference, &files)?;
    let mut c = e.conn().await?;
    e.seed(&mut c, slug, &doc, &attached).await?;
    Ok(())
}

async fn told(e: &Env, minor: bool) -> R<Vec<String>> {
    let hidden = hidden(minor);
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select concat_ws(' ', e.variation_id, e.kind, e.gene, coalesce(e.old ->> 'class', '-'), '>', coalesce(e.new ->> 'class', '-'), \
         e.release_from, e.release_to, e.alerted) from genome_event e where not ({hidden}) order by e.release_to, e.variation_id, e.kind"
    )))
    .fetch_all(&e.db.pool)
    .await?)
}

async fn as_older(e: &Env, carried: &Path) -> R {
    let mut c = e.conn().await?;
    sqlx::raw_sql(
        "delete from clinvar_finding_state; delete from clinvar_finding_baseline; delete from genome_event_reader; \
        update genome_event set fact_id = null, chrom = null, pos = null, ref_allele = null, alt_allele = null; \
        update clinvar_carried set chrom = null, pos = null, ref_allele = null, alt_allele = null",
    )
    .execute(&mut *c)
    .await?;
    if carried.exists() {
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(carried)?)?;
        let mine: Value = sqlx::query_scalar(CARRIED).fetch_one(&mut *c).await?;
        println!(
            "STORED by the last release {} rows, the same as this version stores: {}",
            stored.as_array().map_or(0, Vec::len),
            mine == stored
        );
        sqlx::query("delete from clinvar_carried").execute(&mut *c).await?;
        sqlx::query("insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars) \
            select d.id, d.clinvar_compared, (r ->> 'v')::bigint, r ->> 'g', r ->> 's', (r ->> 't')::smallint from genome_dataset d, jsonb_array_elements($1) r")
            .bind(stored)
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

const CARRIED: &str = "select coalesce(jsonb_agg(jsonb_build_object('v', variation_id, 'g', gene, 's', significance, 't', stars) \
    order by variation_id), '[]') from clinvar_carried";

/// Compare the first release as the older app, then each of the later ones.
async fn follow(name: &str, slug: &str, dir: &Path, second: bool) -> R {
    let new = std::env::var("OH_NEW").is_ok();
    let e = env().await?;
    person(&e, slug, &dir.join("calls.tsv"), &dir.join("found.tsv"), second).await?;
    let list: Vec<PathBuf> = std::fs::read_to_string(dir.join("releases"))?
        .lines()
        .map(PathBuf::from)
        .collect();
    let at = std::time::Instant::now();
    clinvar::diff_release(&e.db.pool, &e.blobs, &list[0]).await?;
    let kept = PathBuf::from("/tmp/oh-keep").join(format!("{name}-{slug}-{second}.json"));
    println!("STEP first {:?}", at.elapsed());
    if new {
        as_older(&e, &kept).await?;
    } else {
        let mine: Value = sqlx::query_scalar(CARRIED).fetch_one(&e.db.pool).await?;
        std::fs::write(&kept, mine.to_string())?;
    }
    for release in &list[1..] {
        println!("STEP before {:?}", at.elapsed());
        let report = clinvar::diff_release(&e.db.pool, &e.blobs, release).await?;
        for d in &report.datasets {
            println!(
                "RUN {name} {slug} {second} | {} | skipped {:?} | error {:?}",
                report.release, d.skipped, d.error
            );
        }
    }
    for l in told(&e, slug == "lucia").await? {
        println!("TOLD {name} {slug} {second} | {l}");
    }
    println!("TIME {name} {slug} {second} {:?}", at.elapsed());
    Ok(())
}

#[tokio::test]
async fn zz_panel() -> R {
    for dir in ["none", "elsewhere"] {
        let at = PathBuf::from("/tmp/data").join(dir);
        follow(dir, "alex", &at, false).await?;
        for second in [false, true] {
            follow(dir, "lucia", &at, second).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn zz_adult() -> R {
    follow("real", "alex", Path::new("/tmp/data/real"), false).await
}

#[tokio::test]
async fn zz_child() -> R {
    follow("real", "lucia", Path::new("/tmp/data/real"), false).await
}

#[tokio::test]
async fn zz_child_second() -> R {
    follow("real", "lucia", Path::new("/tmp/data/real"), true).await
}
