//! lookup_variant: call_state for every site, sensitive gating of raw lookups, regions, the
//! 1,000-rsID exit criterion of ROADMAP v0.1 (`tests/genome/test_genome_lookup.py`).

mod common;

use std::collections::BTreeMap;

use common::{Env, R, env};
use ownhealth_genome::lookup::UNKNOWN_NOTE;
use ownhealth_genome::sensitive::{norm_chrom, spans_overlapping};
use ownhealth_genome::synthetic::{self, VcfRow, write_vcf};
use ownhealth_genome::{CALL_STATES, Gate, GenomeQueryError, RefSite, VariantQuery, load_ref_sites, lookup_variant};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

fn closed() -> Gate {
    Gate::new(false, false)
}

fn open() -> Gate {
    Gate::new(true, false)
}

fn rsid(r: &str) -> VariantQuery<'_> {
    VariantQuery {
        rsid: Some(r),
        ..Default::default()
    }
}

fn hgvs(h: &str) -> VariantQuery<'_> {
    VariantQuery {
        hgvs: Some(h),
        ..Default::default()
    }
}

fn region(r: &str) -> VariantQuery<'_> {
    VariantQuery {
        region: Some(r),
        ..Default::default()
    }
}

async fn try_look(
    e: &Env,
    c: &mut PgConnection,
    p: Uuid,
    gate: &Gate,
    q: VariantQuery<'_>,
) -> anyhow::Result<Result<Value, GenomeQueryError>> {
    Ok(lookup_variant(c, &e.blobs, p, gate, &q).await?)
}

async fn look(e: &Env, c: &mut PgConnection, p: Uuid, gate: &Gate, q: VariantQuery<'_>) -> anyhow::Result<Value> {
    try_look(e, c, p, gate, q)
        .await?
        .map_err(|err| anyhow::anyhow!("{}: {}", err.code, err.message))
}

fn state(out: &Value) -> String {
    let calls = out["calls"].as_array().cloned().unwrap_or_default();
    assert_eq!(calls.len(), 1, "{out}");
    calls[0]["call_state"].as_str().unwrap_or_default().to_string()
}

fn site(rsid: &str, chrom: &str, pos: i32, reference: &str) -> RefSite {
    RefSite {
        rsid: rsid.into(),
        chrom: chrom.into(),
        pos,
        reference: reference.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn alt_call_from_the_vcf() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let out = look(&e, &mut c, e.profile("alex"), &closed(), rsid("rs4244285")).await?;
    let call = &out["calls"][0];
    assert!(call["call_state"] == "alt" && call["genotype"] == "G/A" && call["zygosity"] == "het");
    assert!(call["basis"] == "vcf" && call["gq"] == 60);
    assert!(call["src"].as_str().unwrap_or_default().starts_with("src_gd_"));
    assert!(out["variant"]["gene"] == "CYP2C19" && out["variant"]["pos"] == 94781859);
    assert_eq!(out["cited_by_findings"].as_array().map(Vec::len), Some(1));
    assert!(out["withheld"].is_null());
    Ok(())
}

#[tokio::test]
async fn ref_inside_a_passing_gvcf_block() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let out = look(&e, &mut c, e.profile("alex"), &closed(), rsid("rs3918290")).await?;
    assert_eq!(state(&out), "ref");
    assert!(out["calls"][0]["basis"] == "gvcf_block" && out["calls"][0]["genotype"] == "C/C");
    Ok(())
}

#[tokio::test]
async fn unknown_states_by_position() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let low = look(&e, &mut c, alex, &closed(), hgvs("NC_000003.12:g.2000100A>G")).await?;
    assert!(state(&low) == "not_covered" && low["calls"][0]["reason"] == "block_below_quality");
    let none = look(&e, &mut c, alex, &closed(), hgvs("NC_000003.12:g.5000000A>G")).await?;
    assert!(state(&none) == "not_covered" && none["calls"][0]["reason"] == "no_reference_block");
    let failed = look(&e, &mut c, alex, &closed(), hgvs("NC_000003.12:g.1000500A>G")).await?;
    assert_eq!(state(&failed), "no_call");
    assert!(
        none["limitations"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|l| l == UNKNOWN_NOTE)
    );
    Ok(())
}

#[tokio::test]
async fn not_assessed_gene_answers_not_covered() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let fmr1 = RefSite {
        gene: Some("FMR1".into()),
        ..site("rs999000001", "chrX", 147912100, "C")
    };
    load_ref_sites(&mut c, &[fmr1], "test").await?;
    let out = look(&e, &mut c, e.profile("alex"), &closed(), rsid("rs999000001")).await?;
    assert!(state(&out) == "not_covered" && out["calls"][0]["reason"] == "not_run");
    assert_eq!(out["coverage"]["state"], "not_assessed");
    Ok(())
}

#[tokio::test]
async fn sensitive_gene_lookup_is_gated() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    // a withheld finding never resolves an rsID (that would say it exists), so the curated index does
    let sites = [
        site("rs429358", "chr19", 44908684, "T"),
        site("rs113993960", "chr7", 117559590, "ATCT"),
    ];
    load_ref_sites(&mut c, &sites, "t").await?;
    let shut = look(&e, &mut c, alex, &closed(), rsid("rs429358")).await?;
    assert!(shut["withheld"] == "withheld_sensitive" && shut["calls"] == json!([]));
    let text = shut.to_string();
    assert!(!text.contains("0/1") && !text.contains("T/C"));
    let opened = look(&e, &mut c, alex, &open(), rsid("rs429358")).await?;
    assert!(state(&opened) == "alt" && opened["variant"]["gene"] == "APOE");
    // a position in APOE that no finding cites is gated by the gene list, not by the facts
    let by_pos = look(&e, &mut c, alex, &closed(), hgvs("NC_000019.10:g.44906000A>G")).await?;
    assert_eq!(by_pos["withheld"], "withheld_sensitive");
    // the minor rule wins over an open switch, and covers carrier sites too
    let minor = Gate::new(true, true);
    assert_eq!(
        look(&e, &mut c, alex, &minor, rsid("rs429358")).await?["withheld"],
        "withheld_minor"
    );
    assert_eq!(
        look(&e, &mut c, alex, &minor, rsid("rs113993960")).await?["withheld"],
        "withheld_minor"
    );
    assert_eq!(state(&look(&e, &mut c, alex, &minor, rsid("rs4244285")).await?), "alt"); // PGx stays visible
    Ok(())
}

/// A position in a carrier-panel gene that no finding cites is withheld for a minor, and a region over
/// it is clipped: the fixed list gates, not the person's own findings (genomics.md 7).
#[tokio::test]
async fn minor_lookups_are_gated_by_the_carrier_panel_spans() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let minor = Gate::new(true, true);
    let uncited = look(&e, &mut c, alex, &minor, hgvs("NC_000007.14:g.117560000A>G")).await?;
    assert!(uncited["withheld"] == "withheld_minor" && uncited["calls"] == json!([]));
    let adult = look(&e, &mut c, alex, &open(), hgvs("NC_000007.14:g.117560000A>G")).await?;
    assert!(adult["withheld"].is_null());
    let r = look(&e, &mut c, alex, &minor, region("chr7:117559000-117560000")).await?;
    assert_eq!(r["records"], json!([]));
    let genes: Vec<&Value> = r["clipped"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| &c["gene"])
        .collect();
    assert_eq!(genes, vec![&json!("CFTR")]);
    assert_eq!(r["clipped"][0]["reason"], "withheld_minor");
    Ok(())
}

/// Lucía's CFTR carrier finding is withheld by the minor rule. Asking for its rsID must answer the way
/// it does for Sam, who has no such finding, and a region answer carries no count of hidden rows.
#[tokio::test]
async fn a_withheld_answer_does_not_depend_on_the_persons_findings() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    e.seed(&mut c, "lucia", &synthetic::lucia_facts(), &[]).await?;
    e.seed(&mut c, "sam", &synthetic::sam_facts(), &[]).await?;
    let minor = Gate::new(false, true);
    let mut codes = Vec::new();
    for slug in ["lucia", "sam"] {
        let err = try_look(&e, &mut c, e.profile(slug), &minor, rsid("rs113993960"))
            .await?
            .err()
            .map(|e| e.code);
        codes.push(err);
    }
    assert_eq!(codes, vec![Some("rsid_unknown"), Some("rsid_unknown")]);
    let out = look(&e, &mut c, e.profile("alex"), &minor, region("chr10:94781000-94782000")).await?;
    assert!(out.get("withheld_records").is_none());
    let pos: Vec<&Value> = out["records"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| &r["pos"])
        .collect();
    assert_eq!(pos, vec![&json!(94781859)]);
    Ok(())
}

#[tokio::test]
async fn region_clips_sensitive_genes_and_pages() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let shut = look(&e, &mut c, alex, &closed(), region("chr19:44900000-44910000")).await?;
    assert!(shut["records"] == json!([]) && shut["clipped"][0]["gene"] == "APOE");
    let opened = look(&e, &mut c, alex, &open(), region("chr19:44900000-44910000")).await?;
    let pos: Vec<&Value> = opened["records"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| &r["pos"])
        .collect();
    assert_eq!(pos, vec![&json!(44908684)]);
    assert_eq!(opened["clipped"], json!([]));
    let err = try_look(&e, &mut c, alex, &closed(), region("chr1:1-1000001"))
        .await?
        .err();
    assert_eq!(err.map(|e| e.code), Some("region_too_large"));
    Ok(())
}

#[tokio::test]
async fn bad_queries() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let alex = e.profile("alex");
    let cases = [
        (rsid("rs123456789012"), "rsid_unknown"),
        (rsid("4244285"), "bad_input"),
        (hgvs("NM_000410.4:c.845G>A"), "hgvs_unresolved"),
        (
            VariantQuery {
                rsid: Some("rs1"),
                region: Some("chr1:1-2"),
                ..Default::default()
            },
            "bad_input",
        ),
        (VariantQuery::default(), "bad_input"),
    ];
    for (q, code) in cases {
        let err = try_look(&e, &mut c, alex, &closed(), q).await?.err();
        assert_eq!(err.map(|e| e.code), Some(code), "{q:?}");
    }
    let err = try_look(&e, &mut c, e.profile("carmen"), &closed(), rsid("rs4244285"))
        .await?
        .err();
    assert_eq!(err.map(|e| e.code), Some("no_genome"));
    Ok(())
}

#[tokio::test]
async fn facts_only_source_answers_cited_sites() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.seed(&mut c, "lucia", &synthetic::lucia_facts(), &[]).await?;
    let out = look(
        &e,
        &mut c,
        e.profile("lucia"),
        &Gate::new(false, true),
        rsid("rs1142345"),
    )
    .await?;
    assert!(state(&out) == "alt" && out["calls"][0]["basis"] == "facts_file");
    Ok(())
}

// --------------------------------------------- exit criterion: 1,000 rsIDs ----

const N: usize = 1000;

/// N synthetic positions outside every sensitive gene (those are gated, tested above).
fn sites() -> Vec<(String, i64)> {
    let mut out = Vec::new();
    let mut j: i64 = 0;
    while out.len() < N {
        let (chrom, pos) = (format!("chr{}", j % 22 + 1), 1_000_000 + j * 1000);
        if spans_overlapping(&chrom, pos, pos).is_empty() {
            out.push((chrom, pos));
        }
        j += 1;
    }
    out
}

fn facts(sample: &str, assay: &str, fp: &str) -> Value {
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!(sample);
    doc["subject"]["fingerprint"]["genotypes"] = json!(fp);
    doc["assay"] = json!({"type": assay, "build": "GRCh38"});
    if assay == "chip" {
        // the chip confidence caps (importer rule 6)
        for f in doc["facts"].as_array_mut().into_iter().flatten() {
            let low = f["gene"] == "CYP2D6";
            f["confidence"]["level"] = json!(if low { "low" } else { "medium" });
        }
    }
    doc
}

/// 1,000 curated rsIDs; a WGS source (calls + gVCF) on Carmen and a chip (calls + site list) on Sam.
async fn thousand(e: &Env, c: &mut PgConnection) -> anyhow::Result<Vec<String>> {
    let sites = sites();
    let rows: Vec<RefSite> = sites
        .iter()
        .enumerate()
        .map(|(i, (chrom, pos))| RefSite {
            alts: vec!["G".into()],
            ..site(
                &format!("rs9{i:08}"),
                chrom,
                i32::try_from(*pos).unwrap_or_default(),
                "A",
            )
        })
        .collect();
    load_ref_sites(c, &rows, "test").await?;
    let (mut calls, mut gvcf, mut chip, mut probed) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (i, (chrom, p)) in sites.iter().enumerate() {
        let (chrom, p) = (chrom.as_str(), *p);
        let k = i % 10;
        if k <= 2 {
            calls.push(VcfRow::new(chrom, p, "A", "G", "0/1"));
        } else if k == 3 {
            calls.push(VcfRow::new(chrom, p, "A", "G", "./.").gq(0));
        } else if k <= 7 {
            gvcf.push(
                VcfRow::new(chrom, p - 10, "A", "<NON_REF>", "0/0")
                    .gq(60)
                    .block_end(p + 10),
            );
        } else if k == 8 {
            gvcf.push(
                VcfRow::new(chrom, p - 10, "A", "<NON_REF>", "0/0")
                    .gq(5)
                    .block_end(p + 10),
            );
        }
        if k <= 5 {
            let gt = if k <= 1 {
                "0/1"
            } else if k <= 4 {
                "0/0"
            } else {
                "./."
            };
            chip.push(VcfRow::new(chrom, p, "A", "G", gt));
        }
        if k <= 6 {
            probed.push(VcfRow::new(chrom, p, "A", "G", "0/0"));
        }
    }
    let gvcf_rows: Vec<VcfRow> = gvcf.into_iter().chain(calls.iter().cloned()).collect();
    let wgs_raw = vec![
        ("calls_vcf".to_string(), write_vcf("w.vcf.gz", &calls, "SAMPLE")?),
        ("gvcf".to_string(), write_vcf("w.g.vcf.gz", &gvcf_rows, "SAMPLE")?),
    ];
    let chip_raw = vec![
        ("calls_vcf".to_string(), write_vcf("c.vcf.gz", &chip, "SAMPLE")?),
        ("chip_sites".to_string(), write_vcf("s.vcf.gz", &probed, "SAMPLE")?),
    ];
    for (slug, sample, assay, raw, fp) in [
        ("carmen", "CO-01", "wgs", wgs_raw, "0".repeat(37)),
        ("sam", "SR-CHIP", "chip", chip_raw, "1".repeat(37)),
    ] {
        let (doc, att) = synthetic::with_files(
            &facts(sample, assay, &fp),
            &e.blobs,
            ownhealth_core::blobs::BlobOwner::Reference,
            &raw,
        )?;
        e.seed(c, slug, &doc, &att).await?;
    }
    Ok(rows.into_iter().map(|r| r.rsid).collect())
}

#[tokio::test]
async fn thousand_rsids_all_get_a_call_state() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let rsids = thousand(&e, &mut c).await?;
    let expected = [
        (
            "carmen",
            [("alt", 300), ("no_call", 100), ("ref", 400), ("not_covered", 200)].as_slice(),
        ),
        (
            "sam",
            [("alt", 200), ("ref", 300), ("no_call", 200), ("not_on_array", 300)].as_slice(),
        ),
    ];
    for (slug, want) in expected {
        let mut states: BTreeMap<String, usize> = BTreeMap::new();
        for r in &rsids {
            let out = look(&e, &mut c, e.profile(slug), &closed(), rsid(r)).await?;
            let calls = out["calls"].as_array().cloned().unwrap_or_default();
            assert!(!calls.is_empty(), "{r}");
            for call in calls {
                let s = call["call_state"].as_str().unwrap_or_default().to_string();
                assert!(CALL_STATES.contains(&s.as_str()), "{s}");
                *states.entry(s).or_default() += 1;
            }
        }
        assert_eq!(states.values().sum::<usize>(), N);
        let want: BTreeMap<String, usize> = want.iter().map(|(k, v)| ((*k).to_string(), *v)).collect();
        assert_eq!(states, want, "{slug}");
    }
    Ok(())
}

/// The same lookups from raw files htslib wrote (pysam's bgzip and tabix, as every real import
/// brings), so noodles is checked against htslib's own `.tbi`, not only against itself.
#[tokio::test]
async fn htslib_made_files_answer_the_same() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../fixtures/genome/htslib"));
    let read = |name: &str| std::fs::read(dir.join(name));
    let raw = vec![
        (
            "calls_vcf".to_string(),
            synthetic::RawFile {
                name: "AR-01.vcf.gz".into(),
                data: read("AR-01.vcf.gz")?,
                index: read("AR-01.vcf.gz.tbi")?,
            },
        ),
        (
            "gvcf".to_string(),
            synthetic::RawFile {
                name: "AR-01.g.vcf.gz".into(),
                data: read("AR-01.g.vcf.gz")?,
                index: read("AR-01.g.vcf.gz.tbi")?,
            },
        ),
    ];
    let (facts, att) = synthetic::with_files(
        &synthetic::alex_facts(),
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    let (_, summary) = e.seed(&mut c, "alex", &facts, &att).await?;
    assert!(summary.reasons.is_empty(), "{:?}", summary.reasons);
    let alex = e.profile("alex");
    let alt = look(&e, &mut c, alex, &closed(), rsid("rs4244285")).await?;
    assert!(alt["calls"][0]["basis"] == "vcf" && alt["calls"][0]["genotype"] == "G/A");
    let block = look(&e, &mut c, alex, &closed(), rsid("rs3918290")).await?;
    assert!(state(&block) == "ref" && block["calls"][0]["basis"] == "gvcf_block");
    let low = look(&e, &mut c, alex, &closed(), hgvs("NC_000003.12:g.2000100A>G")).await?;
    assert_eq!(low["calls"][0]["reason"], "block_below_quality");
    let none = look(&e, &mut c, alex, &closed(), hgvs("NC_000003.12:g.5000000A>G")).await?;
    assert_eq!(none["calls"][0]["reason"], "no_reference_block");
    assert_eq!(
        state(&look(&e, &mut c, alex, &closed(), hgvs("NC_000003.12:g.1000500A>G")).await?),
        "no_call"
    );
    let r = look(&e, &mut c, alex, &open(), region("chr19:44900000-44910000")).await?;
    let pos: Vec<&Value> = r["records"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| &x["pos"])
        .collect();
    assert_eq!(pos, vec![&json!(44908684)]);
    Ok(())
}

#[tokio::test]
async fn a_record_reaching_into_a_withheld_gene_is_withheld_wherever_it_starts() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    // The padded BRCA1 span. A made-up deletion starts 1 kb before it and ends inside it; a made-up
    // SNV 2 kb before it stays outside.
    let span = spans_overlapping("chr17", 43_080_000, 43_080_000)
        .into_iter()
        .find(|s| s.gene == "BRCA1")
        .map_or(0, |s| s.start);
    assert!(span > 3_000, "BRCA1 is a sensitive span");
    let (snv, del) = (span - 2_000, span - 1_000);
    let rows = [
        VcfRow::new("chr17", snv, "A", "G", "0/1"),
        VcfRow::new("chr17", del, "N", "<DEL>", "0/1").block_end(span + 500),
    ];
    let raw = vec![("calls_vcf".to_string(), write_vcf("del.vcf.gz", &rows, "SAMPLE")?)];
    let (doc, att) = synthetic::with_files(
        &facts("DL-01", "wgs", &"2".repeat(37)),
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    e.seed(&mut c, "carmen", &doc, &att).await?;
    let carmen = e.profile("carmen");
    let query = format!("chr17:{}-{}", snv - 10, del + 10);
    let positions = |out: &Value| -> Vec<i64> {
        out["records"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["pos"].as_i64())
            .collect()
    };

    // The query overlaps no withheld span, yet the deletion reaches into one.
    let shut = look(&e, &mut c, carmen, &closed(), region(&query)).await?;
    assert_eq!(positions(&shut), vec![snv], "{shut}");
    assert_eq!(shut["clipped"], json!([]), "nothing says the deletion was there");
    assert!(
        shut["limitations"].to_string().contains("reaches into a withheld gene"),
        "{shut}"
    );
    let opened = look(&e, &mut c, carmen, &open(), region(&query)).await?;
    assert_eq!(positions(&opened), vec![snv, del], "{opened}");

    // The same rule by rsID: a site where the deletion starts does not show its call.
    load_ref_sites(
        &mut c,
        &[site("rs999000077", "chr17", i32::try_from(del)?, "N")],
        "test",
    )
    .await?;
    let shut = look(&e, &mut c, carmen, &closed(), rsid("rs999000077")).await?;
    assert_ne!(state(&shut), "alt", "{shut}");
    assert!(!shut.to_string().contains("<DEL>"), "{shut}");
    let opened = look(&e, &mut c, carmen, &open(), rsid("rs999000077")).await?;
    assert_eq!(state(&opened), "alt", "{opened}");
    Ok(())
}

/// A symbolic deletion that gives only SVLEN (no END) reaches as far as SVLEN says. When the record a
/// site asks for is withheld, another allele at the same position, in the calls VCF or in the gVCF, does
/// not answer in its place.
#[tokio::test]
async fn a_deletion_sized_by_svlen_is_withheld_and_no_other_allele_stands_in() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = spans_overlapping("chr17", 43_080_000, 43_080_000)
        .into_iter()
        .find(|s| s.gene == "BRCA1")
        .map_or(0, |s| s.start);
    assert!(span > 3_000, "BRCA1 is a sensitive span");
    // A made-up deletion 1 kb before the padded span, 1.5 kb long by SVLEN, and a made-up SNV at the same
    // position.
    let del = span - 1_000;
    let rows = [
        VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-1_500),
        VcfRow::new("chr17", del, "N", "A", "0/1"),
    ];
    // The gVCF holds another made-up SNV at the same position: it does not answer for the deletion either.
    let gvcf_rows = [VcfRow::new("chr17", del, "N", "C", "0/1")];
    let raw = vec![
        ("calls_vcf".to_string(), write_vcf("svlen.vcf.gz", &rows, "SAMPLE")?),
        ("gvcf".to_string(), write_vcf("svlen.g.vcf.gz", &gvcf_rows, "SAMPLE")?),
    ];
    let (doc, att) = synthetic::with_files(
        &facts("DL-01", "wgs", &"2".repeat(37)),
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    e.seed(&mut c, "carmen", &doc, &att).await?;
    let carmen = e.profile("carmen");
    let query = format!("chr17:{}-{}", del - 10, del + 10);
    let alts = |out: &Value| -> Vec<String> {
        out["records"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| r["alts"].to_string())
            .collect()
    };

    let shut = look(&e, &mut c, carmen, &closed(), region(&query)).await?;
    assert_eq!(alts(&shut), vec![r#"["A"]"#.to_string()], "{shut}");
    let opened = look(&e, &mut c, carmen, &open(), region(&query)).await?;
    assert_eq!(alts(&opened).len(), 2, "{opened}");

    load_ref_sites(
        &mut c,
        &[RefSite {
            alts: vec!["<DEL>".into()],
            ..site("rs999000078", "chr17", i32::try_from(del)?, "N")
        }],
        "test",
    )
    .await?;
    // A deletion in the curated index may reach into BRCA1 however long the person's is: withheld before
    // any file is read, so the SNV cannot answer for it and the files decide nothing.
    let shut = look(&e, &mut c, carmen, &closed(), rsid("rs999000078")).await?;
    assert_eq!(shut["withheld"], "withheld_sensitive", "{shut}");
    assert_eq!(shut["calls"], json!([]), "{shut}");
    let opened = look(&e, &mut c, carmen, &open(), rsid("rs999000078")).await?;
    assert_eq!(state(&opened), "alt", "{opened}");
    Ok(())
}

/// The padded BRCA1 span start, for the made-up records below.
fn brca1_span() -> i64 {
    spans_overlapping("chr17", 43_080_000, 43_080_000)
        .into_iter()
        .find(|s| s.gene == "BRCA1")
        .map_or(0, |s| s.start)
}

/// A made-up SNV far from BRCA1, so a calls VCF is not empty.
fn far_snv(span: i64) -> VcfRow {
    VcfRow::new("chr17", span - 50_000, "A", "G", "0/1")
}

/// A site whose own record is withheld answers unknown, never ref from a gVCF reference block that
/// covers it: whether the calls VCF or the gVCF itself withheld the record.
#[tokio::test]
async fn a_withheld_site_never_reads_ref_from_a_reference_block() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    assert!(span > 3_000, "BRCA1 is a sensitive span");
    let del = span - 1_000;
    // An SNV at the deletion's start: the curated site itself stays clear of BRCA1, so only the
    // person's withheld deletion could decide the answer.
    load_ref_sites(
        &mut c,
        &[RefSite {
            alts: vec!["T".into()],
            ..site("rs999000080", "chr17", i32::try_from(del)?, "N")
        }],
        "test",
    )
    .await?;
    let block = VcfRow::new("chr17", del - 100, "N", "<NON_REF>", "0/0").block_end(del + 100);
    let deletion = VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-1_500);
    for (slug, sample, fp, calls, gvcf) in [
        // The calls VCF holds the deletion; the gVCF only a block over it.
        ("carmen", "DL-01", "2", vec![deletion.clone()], vec![block.clone()]),
        // The calls VCF has nothing there; the gVCF holds the block and the deletion.
        (
            "lucia",
            "DL-02",
            "1",
            vec![far_snv(span)],
            vec![block.clone(), deletion.clone()],
        ),
    ] {
        let raw = vec![
            (
                "calls_vcf".to_string(),
                write_vcf(&format!("{slug}.vcf.gz"), &calls, "SAMPLE")?,
            ),
            (
                "gvcf".to_string(),
                write_vcf(&format!("{slug}.g.vcf.gz"), &gvcf, "SAMPLE")?,
            ),
        ];
        let (doc, att) = synthetic::with_files(
            &facts(sample, "wgs", &fp.repeat(37)),
            &e.blobs,
            ownhealth_core::blobs::BlobOwner::Reference,
            &raw,
        )?;
        e.seed(&mut c, slug, &doc, &att).await?;
        let p = e.profile(slug);
        let shut = look(&e, &mut c, p, &closed(), rsid("rs999000080")).await?;
        assert_ne!(
            state(&shut),
            "ref",
            "{slug}: a block must not speak for a withheld record: {shut}"
        );
        assert_ne!(state(&shut), "alt", "{slug}: {shut}");
        let opened = look(&e, &mut c, p, &open(), rsid("rs999000080")).await?;
        assert_eq!(state(&opened), "alt", "{slug}: {opened}");
    }
    Ok(())
}

/// A made-up deletion of a gene next to BRCA1 that reaches into its padded span. Not sensitive by its
/// gene, so only its span shows that it reaches a withheld gene.
fn reaching_fact(span: i64) -> Value {
    let cn = "ga4gh:CN.synthetic-nbr2-del";
    json!({
        "id": ownhealth_genome::fact_id("trait", "NBR2", cn),
        "category": "trait",
        "gene": "NBR2",
        "variants": [{"chrom": "chr17", "pos": span - 1_000, "end": span + 500, "ref": "N", "alt": "<DEL>",
                      "sv_type": "DEL", "copy_number": 1, "vrs_id": cn, "rsid": "rs999000081",
                      "clinvar_variation_id": 999081,
                      "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
        "value": {"trait": "synthetic marker", "call": "present"},
        "summary": "A synthetic deletion next to BRCA1.",
        "evidence": {"level": "E3", "native": "synthetic"},
        "confidence": {"level": "low", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

/// A fact whose variant reaches into a withheld gene shapes nothing in a raw lookup, with or without a
/// calls VCF: not the call (the facts-only fallback), not the site's alt or gene, not
/// cited_by_findings, not the ClinVar annotation.
#[tokio::test]
async fn a_fact_reaching_into_a_withheld_gene_shapes_no_lookup() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    assert!(span > 3_000, "BRCA1 is a sensitive span");
    let fact = reaching_fact(span);
    let fid = fact["id"].as_str().unwrap_or_default().to_string();
    load_ref_sites(
        &mut c,
        &[site("rs999000081", "chr17", i32::try_from(span - 1_000)?, "N")],
        "test",
    )
    .await?;
    // Carmen: facts only. Lucia: a calls VCF without the deletion.
    let mut only = facts("DL-01", "wgs", &"2".repeat(37));
    only["structural_facts"] = json!([fact.clone()]);
    e.seed(&mut c, "carmen", &only, &[]).await?;
    let raw = vec![(
        "calls_vcf".to_string(),
        write_vcf("lucia.vcf.gz", &[far_snv(span)], "SAMPLE")?,
    )];
    let mut base = facts("DL-02", "wgs", &"1".repeat(37));
    base["structural_facts"] = json!([fact.clone()]);
    let (with_vcf, att) = synthetic::with_files(&base, &e.blobs, ownhealth_core::blobs::BlobOwner::Reference, &raw)?;
    e.seed(&mut c, "lucia", &with_vcf, &att).await?;

    for slug in ["carmen", "lucia"] {
        let p = e.profile(slug);
        let shut = look(&e, &mut c, p, &closed(), rsid("rs999000081")).await?;
        let text = shut.to_string();
        assert_ne!(state(&shut), "alt", "{slug}: {shut}");
        assert_eq!(shut["cited_by_findings"], json!([]), "{slug}: {shut}");
        assert_eq!(shut["annotations"], json!({}), "{slug}: {shut}");
        assert!(
            !text.contains(&fid) && !text.contains("<DEL>") && !text.contains("NBR2"),
            "{slug}: {shut}"
        );
        let opened = look(&e, &mut c, p, &open(), rsid("rs999000081")).await?;
        assert_eq!(opened["cited_by_findings"], json!([fid.as_str()]), "{slug}: {opened}");
        assert!(opened["annotations"].get("clinvar").is_some(), "{slug}: {opened}");
    }
    Ok(())
}

/// Seed `slug` with a WGS facts file and these raw files.
async fn seed_raw(
    e: &Env,
    c: &mut PgConnection,
    slug: &str,
    sample: &str,
    fp: &str,
    raw: Vec<(String, synthetic::RawFile)>,
) -> R {
    let (doc, att) = synthetic::with_files(
        &facts(sample, "wgs", &fp.repeat(37)),
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    e.seed(c, slug, &doc, &att).await?;
    Ok(())
}

/// A gVCF reference block that runs from outside BRCA1 into it is gated like any record: the site
/// outside reads unknown, not ref with the block's depth and quality.
#[tokio::test]
async fn a_reference_block_reaching_into_a_withheld_gene_answers_nothing() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    load_ref_sites(
        &mut c,
        &[RefSite {
            alts: vec!["T".into()],
            ..site("rs999000082", "chr17", i32::try_from(span - 200)?, "N")
        }],
        "test",
    )
    .await?;
    let raw = vec![
        (
            "calls_vcf".to_string(),
            write_vcf("b.vcf.gz", &[far_snv(span)], "SAMPLE")?,
        ),
        (
            "gvcf".to_string(),
            write_vcf(
                "b.g.vcf.gz",
                &[VcfRow::new("chr17", span - 500, "N", "<NON_REF>", "0/0").block_end(span + 500)],
                "SAMPLE",
            )?,
        ),
    ];
    seed_raw(&e, &mut c, "carmen", "DL-01", "2", raw).await?;
    let p = e.profile("carmen");
    let shut = look(&e, &mut c, p, &closed(), rsid("rs999000082")).await?;
    assert_eq!(state(&shut), "not_covered", "{shut}");
    assert!(
        shut["calls"][0]["dp"].is_null() && shut["calls"][0]["gq"].is_null(),
        "{shut}"
    );
    let opened = look(&e, &mut c, p, &open(), rsid("rs999000082")).await?;
    assert_eq!(state(&opened), "ref", "{opened}");
    Ok(())
}

/// A withheld deletion that starts before the site and covers it, sized by END or by SVLEN, in the
/// calls VCF or the gVCF: the reference block over the site does not read ref.
#[tokio::test]
async fn a_withheld_deletion_starting_earlier_keeps_its_covered_sites_unknown() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    let (del, at) = (span - 1_000, span - 800);
    load_ref_sites(
        &mut c,
        &[RefSite {
            alts: vec!["T".into()],
            ..site("rs999000083", "chr17", i32::try_from(at)?, "N")
        }],
        "test",
    )
    .await?;
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    let by_end = VcfRow::new("chr17", del, "N", "<DEL>", "0/1").block_end(span + 500);
    let by_svlen = VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-1_500);
    for (slug, sample, fp, calls, gvcf) in [
        ("carmen", "DL-01", "2", vec![by_end.clone()], vec![block.clone()]),
        ("lucia", "DL-02", "1", vec![by_svlen.clone()], vec![block.clone()]),
        (
            "sam",
            "DL-03",
            "0",
            vec![far_snv(span)],
            vec![by_svlen.clone(), block.clone()],
        ),
    ] {
        let raw = vec![
            (
                "calls_vcf".to_string(),
                write_vcf(&format!("{slug}.vcf.gz"), &calls, "SAMPLE")?,
            ),
            (
                "gvcf".to_string(),
                write_vcf(&format!("{slug}.g.vcf.gz"), &gvcf, "SAMPLE")?,
            ),
        ];
        seed_raw(&e, &mut c, slug, sample, fp, raw).await?;
        let p = e.profile(slug);
        let shut = look(&e, &mut c, p, &closed(), rsid("rs999000083")).await?;
        assert_eq!(state(&shut), "not_covered", "{slug}: {shut}");
        let opened = look(&e, &mut c, p, &open(), rsid("rs999000083")).await?;
        assert_eq!(state(&opened), "ref", "{slug}: {opened}");
    }
    Ok(())
}

/// A deletion in the curated index is withheld before any file is read when it could reach a
/// withheld gene: two people, one with the deletion and one without, get the same answer.
#[tokio::test]
async fn a_symbolic_query_near_a_withheld_gene_answers_the_same_for_everyone() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    let del = span - 1_000;
    load_ref_sites(
        &mut c,
        &[RefSite {
            alts: vec!["<DEL>".into()],
            ..site("rs999000084", "chr17", i32::try_from(del)?, "N")
        }],
        "test",
    )
    .await?;
    let block = VcfRow::new("chr17", del - 100, "N", "<NON_REF>", "0/0").block_end(del + 100);
    let deletion = VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-1_500);
    let mut answers = Vec::new();
    for (slug, sample, fp, gvcf) in [
        ("carmen", "DL-01", "2", vec![block.clone(), deletion.clone()]),
        ("lucia", "DL-02", "1", vec![block.clone()]),
    ] {
        let raw = vec![
            (
                "calls_vcf".to_string(),
                write_vcf(&format!("{slug}.vcf.gz"), &[far_snv(span)], "SAMPLE")?,
            ),
            (
                "gvcf".to_string(),
                write_vcf(&format!("{slug}.g.vcf.gz"), &gvcf, "SAMPLE")?,
            ),
        ];
        seed_raw(&e, &mut c, slug, sample, fp, raw).await?;
        let shut = look(&e, &mut c, e.profile(slug), &closed(), rsid("rs999000084")).await?;
        assert_eq!(shut["withheld"], "withheld_sensitive", "{slug}: {shut}");
        answers.push(shut);
    }
    assert_eq!(answers[0], answers[1]);
    Ok(())
}

/// A sequence deletion in the facts file covers its REF bases: `AC>A` one base before BRCA1's padded
/// span deletes a base inside it, so the fact is gated like the same deletion in a VCF.
#[tokio::test]
async fn a_sequence_deletion_fact_is_gated_over_its_ref_bases() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    let va = synthetic::vrs_id("chr17", span - 1, "AC", "A");
    let fact = json!({
        "id": ownhealth_genome::fact_id("trait", "NBR2", &va),
        "category": "trait",
        "gene": "NBR2",
        "variants": [{"chrom": "chr17", "pos": span - 1, "ref": "AC", "alt": "A", "vrs_id": va, "rsid": "rs999000085",
                      "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
        "value": {"trait": "synthetic marker", "call": "present"},
        "summary": "A synthetic deletion next to BRCA1.",
        "evidence": {"level": "E3", "native": "synthetic"},
        "confidence": {"level": "low", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    });
    let mut doc = facts("DL-01", "wgs", &"2".repeat(37));
    if let Some(f) = doc["facts"].as_array_mut() {
        f.push(fact);
    }
    e.seed(&mut c, "carmen", &doc, &[]).await?;
    let p = e.profile("carmen");
    // Closed: as if the fact were not there, and the curated index does not know the rsID.
    let shut = try_look(&e, &mut c, p, &closed(), rsid("rs999000085")).await?;
    assert_eq!(shut.as_ref().err().map(|x| x.code), Some("rsid_unknown"), "{shut:?}");
    let opened = look(&e, &mut c, p, &open(), rsid("rs999000085")).await?;
    assert_eq!(state(&opened), "alt", "{opened}");
    Ok(())
}

/// A chip's site list is gated like its calls: a probed site that reaches into a withheld gene does
/// not turn "not on the array" into "probed, not called".
#[tokio::test]
async fn a_chip_site_reaching_into_a_withheld_gene_is_no_site() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    load_ref_sites(
        &mut c,
        &[RefSite {
            alts: vec!["G".into()],
            ..site("rs999000086", "chr17", i32::try_from(span - 1)?, "A")
        }],
        "test",
    )
    .await?;
    let raw = vec![
        (
            "calls_vcf".to_string(),
            write_vcf("c.vcf.gz", &[far_snv(span)], "SAMPLE")?,
        ),
        (
            "chip_sites".to_string(),
            write_vcf(
                "s.vcf.gz",
                &[VcfRow::new("chr17", span - 1, "AC", "A", "0/0")],
                "SAMPLE",
            )?,
        ),
    ];
    let (doc, att) = synthetic::with_files(
        &facts("SR-CHIP", "chip", &"1".repeat(37)),
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    e.seed(&mut c, "sam", &doc, &att).await?;
    let p = e.profile("sam");
    let shut = look(&e, &mut c, p, &closed(), rsid("rs999000086")).await?;
    assert_eq!(state(&shut), "not_on_array", "{shut}");
    let opened = look(&e, &mut c, p, &open(), rsid("rs999000086")).await?;
    assert_eq!(state(&opened), "no_call", "{opened}");
    Ok(())
}

#[test]
fn grch38_names_have_one_identity() {
    let versions = [
        11, 12, 12, 12, 10, 12, 14, 11, 12, 11, 10, 12, 11, 9, 10, 10, 11, 10, 10, 11, 9, 11, 11, 10,
    ];
    for (i, version) in versions.into_iter().enumerate() {
        let n = i + 1;
        let canonical = match n {
            23 => "chrX".to_string(),
            24 => "chrY".to_string(),
            _ => format!("chr{n}"),
        };
        for name in [
            format!("NC_{n:06}.{version}"),
            format!("CM{:06}.2", 662 + n),
            format!("ChR{n:04}"),
            n.to_string(),
        ] {
            assert_eq!(norm_chrom(&name).as_ref(), Some(&canonical), "{name}");
        }
    }
    for (name, want) in [
        ("NC_012920.1", "chrM"),
        ("chrMt", "chrM"),
        ("025", "chrX"),
        ("26", "chrM"),
        ("cm000679.2", "chr17"),
    ] {
        assert_eq!(norm_chrom(name).as_deref(), Some(want), "{name}");
    }
    assert!(!ownhealth_genome::sensitive::carrier_spans_overlapping("CM000669.2", 117559590, 117559590).is_empty());
    for bad in [
        "chr0",
        "chr27",
        "NC_000017.10",
        "CM000679.1",
        "CM000687.2",
        "NC_000025.1",
        "chrUn_KI270442v1",
        "+7",
    ] {
        assert_eq!(norm_chrom(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn a_refseq_fact_in_brca1_withholds_the_same_answer_for_both_genomes() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let chrom = "NC_000017.11";
    let pos = 43_100_000;
    let va = synthetic::vrs_id(chrom, pos, "A", "G");
    let mut answers = Vec::new();
    for (slug, sample, fp, gt, call) in [
        ("carmen", "TEST-01", "2", "0/0", "ref"),
        ("sam", "TEST-02", "1", "0/1", "alt"),
    ] {
        let mut doc = facts(sample, "wgs", &fp.repeat(37));
        doc["facts"] = json!([{
            "id": ownhealth_genome::fact_id("trait", "NBR2", &va),
            "category": "trait", "gene": "NBR2",
            "variants": [{"chrom": chrom, "pos": pos, "ref": "A", "alt": "G", "vrs_id": va,
                "rsid": "rs999000087", "hgvs_c": "NM_999999.1:c.10A>G",
                "genotype": {"call_state": call, "gt": gt}}],
            "value": {"trait": "synthetic marker"}, "summary": "A synthetic marker.",
            "evidence": {"level": "E3", "native": "synthetic"},
            "confidence": {"level": "low", "basis": "synthetic"},
            "sensitivity": {"level": "normal"}
        }]);
        let raw = [(
            "calls_vcf".into(),
            write_vcf("test.vcf.gz", &[VcfRow::new(chrom, pos, "A", "G", gt)], "SAMPLE")?,
        )];
        let (doc, att) = synthetic::with_files(&doc, &e.blobs, ownhealth_core::blobs::BlobOwner::Reference, &raw)?;
        e.seed(&mut c, slug, &doc, &att).await?;
        let p = e.profile(slug);
        let opened = look(&e, &mut c, p, &open(), rsid("rs999000087")).await?;
        assert_eq!(opened["calls"][0]["gt"], gt, "{opened}");
        answers.push([
            look(&e, &mut c, p, &closed(), rsid("rs999000087")).await?,
            look(&e, &mut c, p, &closed(), hgvs("NM_999999.1:c.10A>G")).await?,
        ]);
    }
    assert_eq!(answers[0], answers[1]);
    for answer in &answers[0] {
        assert_eq!(answer["withheld"], "withheld_sensitive", "{answer}");
        assert_eq!(answer["calls"], json!([]));
        assert_eq!(answer["cited_by_findings"], json!([]));
        assert!(answer["variant"].is_null());
    }
    Ok(())
}

/// Different files can use different spellings. Only the primary contig contributes records.
#[tokio::test]
async fn regions_and_sites_read_the_matching_genbank_contig_only() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let rows = [
        VcfRow::new("CM000679.2", 43_000_000, "A", "G", "0/1"),
        VcfRow::new("CM000679.2", 43_100_000, "A", "G", "0/1"),
        VcfRow::new("chr17_KI270857v1_alt", 43_100_001, "A", "G", "0/1"),
    ];
    let raw = vec![("calls_vcf".to_string(), write_vcf("m.vcf.gz", &rows, "SAMPLE")?)];
    seed_raw(&e, &mut c, "carmen", "DL-01", "2", raw).await?;
    let p = e.profile("carmen");
    let shut = look(&e, &mut c, p, &closed(), region("chr017:43000000-43100001")).await?;
    assert_eq!(shut["records"].as_array().map(Vec::len), Some(1), "{shut}");
    assert_eq!(shut["records"][0]["pos"], 43_000_000);
    assert_eq!(shut["records"][0]["chrom"], "chr17");
    let site = look(&e, &mut c, p, &closed(), hgvs("NC_000017.11:g.43000000A>G")).await?;
    assert_eq!(state(&site), "alt", "{site}");
    let opened = look(&e, &mut c, p, &open(), region("chr17:43000000-43100001")).await?;
    assert_eq!(opened["records"].as_array().map(Vec::len), Some(2), "{opened}");
    Ok(())
}

#[tokio::test]
async fn an_unplaced_legacy_site_never_reads_an_auxiliary_contig() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let rows = [VcfRow::new("chrEBV", 100, "A", "G", "0/1")];
    let raw = vec![("calls_vcf".to_string(), write_vcf("test.vcf.gz", &rows, "SAMPLE")?)];
    seed_raw(&e, &mut c, "carmen", "DL-01", "2", raw).await?;
    sqlx::query("insert into genome_ref_site (rsid, chrom, pos, ref, source) values ('rs999000088', 'chrEBV', 100, 'A', 'test')")
        .execute(&mut *c).await?;
    let out = look(&e, &mut c, e.profile("carmen"), &closed(), rsid("rs999000088")).await?;
    assert_eq!(out["withheld"], "withheld_sensitive", "{out}");
    assert_eq!(out["calls"], json!([]));
    assert!(out["variant"].is_null());
    Ok(())
}

/// A position past every GRCh38 chromosome is bad input, whether or not the file knows the contig.
#[tokio::test]
async fn a_position_past_every_chromosome_is_bad_input() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    let raw = vec![(
        "calls_vcf".to_string(),
        write_vcf(
            "o.vcf.gz",
            &[VcfRow::new("chr17", span + 1_000, "A", "G", "0/1")],
            "SAMPLE",
        )?,
    )];
    seed_raw(&e, &mut c, "carmen", "DL-01", "2", raw).await?;
    for q in ["chr17:600000000-600000000", "chr3:600000000-600000000"] {
        // an internal error here is the bug: the caller must get bad_input, not a failed lookup
        let out = try_look(&e, &mut c, e.profile("carmen"), &closed(), region(q)).await;
        let code = match &out {
            Ok(Err(x)) => Some(x.code),
            _ => None,
        };
        assert_eq!(code, Some("bad_input"), "{q}: {out:?}");
    }
    Ok(())
}
