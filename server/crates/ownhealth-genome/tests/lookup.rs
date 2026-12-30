//! lookup_variant: call_state for every site, sensitive gating of raw lookups, regions, the
//! 1,000-rsID exit criterion of ROADMAP v0.1 (`tests/genome/test_genome_lookup.py`).

mod common;

use std::collections::BTreeMap;

use common::{Env, R, env};
use ownhealth_genome::lookup::UNKNOWN_NOTE;
use ownhealth_genome::sensitive::{carrier_spans_overlapping, norm_chrom, spans_overlapping};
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

/// Normalises only dataset-specific `src` ids in `calls` and `records` so two genomes' full answer
/// JSON values can be compared directly.
fn strip_src(v: &mut Value) {
    for key in ["calls", "records"] {
        if let Some(items) = v.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                if item.get("src").is_some() {
                    item["src"] = json!("<src>");
                }
            }
        }
    }
}

/// Full lookup answer as `Result<Value, Value>` with only `src` ids normalised.
async fn whole_answer(
    e: &Env,
    c: &mut PgConnection,
    p: Uuid,
    gate: &Gate,
    q: VariantQuery<'_>,
) -> anyhow::Result<Result<Value, Value>> {
    match try_look(e, c, p, gate, q).await? {
        Ok(mut out) => {
            strip_src(&mut out);
            Ok(Ok(out))
        }
        Err(err) => Ok(Err(err.as_value())),
    }
}

fn assert_unknown(out: &Value, call_state: &str, basis: &str, reason: &str) {
    assert!(out["withheld"].is_null(), "{out}");
    assert_eq!(state(out), call_state, "{out}");
    assert_eq!(out["calls"][0]["basis"], basis, "{out}");
    assert_eq!(out["calls"][0]["reason"], reason, "{out}");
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
    assert!(out["variant"]["gene"].is_null() && out["variant"]["pos"] == 94781859);
    assert_eq!(out["cited_by_findings"], json!([]));
    assert!(out["withheld"].is_null());
    let opened = look(&e, &mut c, e.profile("alex"), &open(), rsid("rs4244285")).await?;
    assert_eq!(opened["variant"]["gene"], "CYP2C19");
    assert_eq!(opened["cited_by_findings"].as_array().map(Vec::len), Some(1));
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
    let mut answers = Vec::new();
    for slug in ["lucia", "sam"] {
        answers.push(whole_answer(&e, &mut c, e.profile(slug), &minor, rsid("rs113993960")).await?);
    }
    assert_eq!(
        answers[0].as_ref().err().map(|v| &v["code"]),
        Some(&json!("rsid_unknown")),
        "{:?}",
        answers[0]
    );
    assert_eq!(answers[1], answers[0]);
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
    // The TPMT fact cites rs1800460 and rs1142345. The second lies in a minor's carrier flank and is a
    // catalogued drug-response site, so it does not keep the fact from answering for the first.
    let doc = synthetic::lucia_facts();
    e.seed(&mut c, "lucia", &doc, &[]).await?;
    let out = look(
        &e,
        &mut c,
        e.profile("lucia"),
        &Gate::new(false, true),
        rsid("rs1800460"),
    )
    .await?;
    assert!(state(&out) == "alt" && out["calls"][0]["basis"] == "facts_file");
    Ok(())
}

// --------------------------------------------- exit criterion: 1,000 rsIDs ----

const N: usize = 1000;

/// Within this many bases of a sensitive gene, a closed lookup answers withheld for everyone.
const FLANK: i64 = 100_000;

/// N synthetic positions outside every sensitive gene and its flank (those are gated, tested above).
fn sites() -> Vec<(String, i64)> {
    let mut out = Vec::new();
    let mut j: i64 = 0;
    while out.len() < N {
        let (chrom, pos) = (format!("chr{}", j % 22 + 1), 1_000_000 + j * 1000);
        if spans_overlapping(&chrom, pos - FLANK, pos + FLANK).is_empty() {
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
    // The padded BRCA1 span. A made-up deletion starts 200 kb before it, outside the flank, and ends
    // inside it; a made-up SNV 1 kb before the deletion stays outside.
    let span = spans_overlapping("chr17", 43_080_000, 43_080_000)
        .into_iter()
        .find(|s| s.gene == "BRCA1")
        .map_or(0, |s| s.start);
    assert!(span > 300_000, "BRCA1 is a sensitive span");
    let (snv, del) = (span - 201_000, span - 200_000);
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
    assert_unknown(&shut, "no_call", "absent", "variant_only_vcf_absence_unknown");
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
    assert!(span > 300_000, "BRCA1 is a sensitive span");
    // A made-up deletion 150 kb before the padded span (outside the flank), 151 kb long by SVLEN, and a
    // made-up SNV at the same position.
    let del = span - 150_000;
    let rows = [
        VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-151_000),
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
    assert!(span > 300_000, "BRCA1 is a sensitive span");
    let del = span - 150_000;
    // An SNV at the deletion's start, outside the flank: the curated site itself stays clear of BRCA1, so
    // only the person's withheld deletion could decide the answer.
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
    let deletion = VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-151_000);
    let mut answers = Vec::new();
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
        let shut = whole_answer(&e, &mut c, p, &closed(), rsid("rs999000080")).await?;
        let out = shut
            .as_ref()
            .unwrap_or_else(|err| panic!("{slug}: unexpected error: {err}"));
        assert_unknown(out, "not_covered", "gvcf_block", "no_reference_block");
        answers.push(shut);
        let opened = look(&e, &mut c, p, &open(), rsid("rs999000080")).await?;
        assert_eq!(state(&opened), "alt", "{slug}: {opened}");
    }
    assert_eq!(answers[1], answers[0]);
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
        "variants": [{"chrom": "chr17", "pos": span - 150_000, "end": span + 500, "ref": "N", "alt": "<DEL>",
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
    assert!(span > 300_000, "BRCA1 is a sensitive span");
    let fact = reaching_fact(span);
    let fid = fact["id"].as_str().unwrap_or_default().to_string();
    // The site is where the deletion starts, outside the flank, so the files answer there.
    load_ref_sites(
        &mut c,
        &[site("rs999000081", "chr17", i32::try_from(span - 150_000)?, "N")],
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

    for (slug, want_state, want_basis, want_reason) in [
        ("carmen", "not_covered", "absent", "raw_genome_not_on_file"),
        ("lucia", "no_call", "absent", "variant_only_vcf_absence_unknown"),
    ] {
        let p = e.profile(slug);
        let shut = look(&e, &mut c, p, &closed(), rsid("rs999000081")).await?;
        let text = shut.to_string();
        assert_unknown(&shut, want_state, want_basis, want_reason);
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

/// A lookup quotes the words of a finding that cites the variant beside the ClinVar record. The words on a score that
/// does not apply to the person can quote its position, so they stay away; the record and its stars stay.
#[tokio::test]
async fn a_lookup_quotes_no_words_on_a_score_that_does_not_apply() -> R {
    const WORDS: &str = "NATIVE-TEXT: rank 86.4 of the group.";
    for (matched, said) in [(70.5, Value::Null), (97.2, json!(WORDS))] {
        let e = env().await?;
        let mut c = e.conn().await?;
        load_ref_sites(&mut c, &[site("rs999000082", "chr1", 1_000_000, "C")], "test").await?;
        let mut doc = facts("PL-01", "wgs", &"2".repeat(37));
        let score = json!({
            "id": ownhealth_genome::fact_id("prs", "", "PGS000018"),
            "category": "prs",
            "variants": [{"chrom": "chr1", "pos": 1_000_000, "ref": "C", "alt": "T", "rsid": "rs999000082",
                          "clinvar_variation_id": 999082,
                          "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
            "value": {"pgs_id": "PGS000018", "percentile": 86.4, "matched_pct": matched,
                      "most_similar_pop": "EUR", "evaluated_in": ["EUR"]},
            "summary": "A synthetic score.",
            "evidence": {"level": "E3", "native": WORDS, "clinvar_stars": 2},
            "confidence": {"level": "low", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        });
        if let Some(list) = doc["facts"].as_array_mut() {
            list.push(score);
        }
        e.seed(&mut c, "carmen", &doc, &[]).await?;
        let out = look(&e, &mut c, e.profile("carmen"), &open(), rsid("rs999000082")).await?;
        assert_eq!(
            out["annotations"]["clinvar"],
            json!({"variation_id": 999082, "stars": 2, "native": said}),
            "{matched}: {out}"
        );
        assert_eq!(out.to_string().contains("86.4"), !said.is_null(), "{matched}: {out}");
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

/// A gVCF reference block that runs from outside BRCA1's flank into the gene is gated like any record:
/// the site outside the flank reads unknown, not ref with the block's depth and quality.
#[tokio::test]
async fn a_reference_block_reaching_into_a_withheld_gene_answers_nothing() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    load_ref_sites(
        &mut c,
        &[RefSite {
            alts: vec!["T".into()],
            ..site("rs999000082", "chr17", i32::try_from(span - 120_000)?, "N")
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
                &[VcfRow::new("chr17", span - 150_000, "N", "<NON_REF>", "0/0").block_end(span + 500)],
                "SAMPLE",
            )?,
        ),
    ];
    seed_raw(&e, &mut c, "carmen", "DL-01", "2", raw).await?;
    let p = e.profile("carmen");
    let shut = look(&e, &mut c, p, &closed(), rsid("rs999000082")).await?;
    assert_unknown(&shut, "not_covered", "gvcf_block", "no_reference_block");
    assert!(
        shut["calls"][0]["dp"].is_null() && shut["calls"][0]["gq"].is_null(),
        "{shut}"
    );
    let opened = look(&e, &mut c, p, &open(), rsid("rs999000082")).await?;
    assert_eq!(state(&opened), "ref", "{opened}");
    Ok(())
}

/// A withheld deletion that starts before the site and covers it, sized by END or by SVLEN, in the
/// calls VCF or the gVCF: the reference block over the site, outside the flank, does not read ref.
#[tokio::test]
async fn a_withheld_deletion_starting_earlier_keeps_its_covered_sites_unknown() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    let (del, at) = (span - 200_000, span - 150_000);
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
    let by_svlen = VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-201_000);
    let mut answers = Vec::new();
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
        let shut = whole_answer(&e, &mut c, p, &closed(), rsid("rs999000083")).await?;
        let out = shut
            .as_ref()
            .unwrap_or_else(|err| panic!("{slug}: unexpected error: {err}"));
        assert_unknown(out, "not_covered", "gvcf_block", "no_reference_block");
        answers.push(shut);
        let opened = look(&e, &mut c, p, &open(), rsid("rs999000083")).await?;
        assert_eq!(state(&opened), "ref", "{slug}: {opened}");
    }
    assert_eq!(answers[1], answers[0]);
    assert_eq!(answers[2], answers[0]);
    Ok(())
}

/// A deletion in the curated index is withheld before any file is read when it could reach a
/// withheld gene, even outside the flank: two people, one with the deletion and one without, get the
/// same answer.
#[tokio::test]
async fn a_symbolic_query_near_a_withheld_gene_answers_the_same_for_everyone() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    let del = span - 150_000;
    assert!(
        spans_overlapping("chr17", del - FLANK, del + FLANK).is_empty(),
        "outside the flank"
    );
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
    let deletion = VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-151_000);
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

/// A chip's site list is gated like its calls: a probed site outside the flank that reaches into a
/// withheld gene does not turn "not on the array" into "probed, not called".
#[tokio::test]
async fn a_chip_site_reaching_into_a_withheld_gene_is_no_site() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    load_ref_sites(
        &mut c,
        &[RefSite {
            alts: vec!["G".into()],
            ..site("rs999000086", "chr17", i32::try_from(span - 150_000)?, "A")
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
                &[VcfRow::new("chr17", span - 150_000, "A", "<DEL>", "0/0").svlen(-150_500)],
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
            try_look(&e, &mut c, p, &closed(), rsid("rs999000087")).await?,
            try_look(&e, &mut c, p, &closed(), hgvs("NM_999999.1:c.10A>G")).await?,
        ]);
    }
    assert_eq!(answers[0], answers[1]);
    assert_eq!(
        answers[0][0].as_ref().err().map(|x| x.code),
        Some("rsid_unknown"),
        "{:?}",
        answers[0][0]
    );
    assert_eq!(
        answers[0][1].as_ref().err().map(|x| x.code),
        Some("hgvs_unresolved"),
        "{:?}",
        answers[0][1]
    );
    Ok(())
}

/// Different files can use different spellings. Only the primary contig contributes records.
#[tokio::test]
async fn regions_and_sites_read_the_matching_genbank_contig_only() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let rows = [
        VcfRow::new("CM000679.2", 42_900_000, "A", "G", "0/1"),
        VcfRow::new("CM000679.2", 42_900_002, "A", "G", "0/1"),
        VcfRow::new("chr17_KI270857v1_alt", 42_900_003, "A", "G", "0/1"),
    ];
    let raw = vec![("calls_vcf".to_string(), write_vcf("m.vcf.gz", &rows, "SAMPLE")?)];
    seed_raw(&e, &mut c, "carmen", "DL-01", "2", raw).await?;
    let p = e.profile("carmen");
    let shut = look(&e, &mut c, p, &closed(), region("chr017:42900000-42900001")).await?;
    assert_eq!(shut["records"].as_array().map(Vec::len), Some(1), "{shut}");
    assert_eq!(shut["records"][0]["pos"], 42_900_000);
    assert_eq!(shut["records"][0]["chrom"], "chr17");
    let site = look(&e, &mut c, p, &closed(), hgvs("NC_000017.11:g.42900000A>G")).await?;
    assert_eq!(state(&site), "alt", "{site}");
    let opened = look(&e, &mut c, p, &open(), region("chr17:42900000-42900003")).await?;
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

/// A query under `chr17` sees the open record under `17` even when the same index contains a
/// withheld record. An index may use only one spelling of the chromosome.
#[tokio::test]
async fn a_withheld_record_under_one_contig_spelling_hides_nothing_under_the_other() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1_span();
    let rows = [
        VcfRow::new("17", span - 160_000, "A", "G", "0/1"),
        VcfRow::new("17", span + 1_000, "A", "G", "0/1"),
    ];
    let raw = vec![("calls_vcf".to_string(), write_vcf("m.vcf.gz", &rows, "SAMPLE")?)];
    seed_raw(&e, &mut c, "carmen", "DL-01", "2", raw).await?;
    let q = format!("chr17:{}-{}", span - 161_000, span - 159_000);
    let shut = look(&e, &mut c, e.profile("carmen"), &closed(), region(&q)).await?;
    assert_eq!(shut["records"].as_array().map(Vec::len), Some(1), "{shut}");
    assert_eq!(shut["records"][0]["pos"], json!(span - 160_000), "{shut}");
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

// ------------------------------------------ the flank and the stored extents (#467) ----

/// The padded BRCA1 span, start and end.
fn brca1() -> (i64, i64) {
    spans_overlapping("chr17", 43_080_000, 43_080_000)
        .into_iter()
        .find(|s| s.gene == "BRCA1")
        .map_or((0, 0), |s| (s.start, s.end))
}

/// An HGVS query for a made-up SNV on chr17.
fn chr17(pos: i64) -> String {
    format!("NC_000017.11:g.{pos}A>G")
}

/// A WGS genome with this calls VCF, and this gVCF unless it is empty.
async fn seed_wgs(
    e: &Env,
    c: &mut PgConnection,
    slug: &str,
    sample: &str,
    fp: &str,
    calls: &[VcfRow],
    gvcf: &[VcfRow],
) -> R {
    let mut raw = vec![(
        "calls_vcf".to_string(),
        write_vcf(&format!("{slug}.vcf.gz"), calls, "SAMPLE")?,
    )];
    if !gvcf.is_empty() {
        raw.push((
            "gvcf".to_string(),
            write_vcf(&format!("{slug}.g.vcf.gz"), gvcf, "SAMPLE")?,
        ));
    }
    seed_raw(e, c, slug, sample, fp, raw).await
}

/// A made-up deletion 1.5 Mb long, sized by SVLEN alone, that starts 1.2 Mb before a site outside the
/// flank and reaches BRCA1. It starts too far back for any fixed look-back, yet the reference block over
/// the site never reads ref while the gate is closed, whether the calls VCF or the gVCF holds it.
#[tokio::test]
async fn a_withheld_deletion_starting_far_before_the_site_keeps_it_unknown() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let at = span - 200_000;
    let del = at - 1_200_000;
    let deletion = VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-1_500_000);
    assert!(del + 1_500_000 >= span, "the deletion reaches BRCA1");
    assert!(
        spans_overlapping("chr17", at - FLANK, at + FLANK).is_empty(),
        "the site is outside the flank"
    );
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    let mut answers = Vec::new();
    for (slug, sample, fp, calls, gvcf) in [
        ("carmen", "DL-01", "2", vec![deletion.clone()], vec![block.clone()]),
        (
            "lucia",
            "DL-02",
            "1",
            vec![far_snv(span)],
            vec![deletion.clone(), block.clone()],
        ),
    ] {
        seed_wgs(&e, &mut c, slug, sample, fp, &calls, &gvcf).await?;
        let p = e.profile(slug);
        let shut = whole_answer(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
        let out = shut
            .as_ref()
            .unwrap_or_else(|err| panic!("{slug}: unexpected error: {err}"));
        assert_unknown(out, "not_covered", "gvcf_block", "no_reference_block");
        answers.push(shut);
        let opened = look(&e, &mut c, p, &open(), hgvs(&chr17(at))).await?;
        assert_eq!(state(&opened), "ref", "{slug}: {opened}");
    }
    assert_eq!(answers[1], answers[0]);
    Ok(())
}

/// Two genomes with the same reference block over a site near BRCA1: one also holds a withheld deletion
/// over the site, the other does not. While the gate is closed both answer byte for byte the same, so
/// the answer does not show that the deletion exists.
#[tokio::test]
async fn a_hidden_deletion_does_not_change_the_answer_near_a_withheld_gene() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let at = span - 30_000;
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    let deletion = VcfRow::new("chr17", span - 50_000, "N", "<DEL>", "0/1").svlen(-51_000);
    let mut answers = Vec::new();
    for (slug, sample, fp, gvcf) in [
        ("carmen", "DL-01", "2", vec![deletion.clone(), block.clone()]),
        ("lucia", "DL-02", "1", vec![block.clone()]),
    ] {
        seed_wgs(&e, &mut c, slug, sample, fp, &[far_snv(span)], &gvcf).await?;
        let shut = look(&e, &mut c, e.profile(slug), &closed(), hgvs(&chr17(at))).await?;
        assert_eq!(shut["withheld"], "withheld_sensitive", "{slug}: {shut}");
        assert_eq!(shut["calls"], json!([]), "{slug}: {shut}");
        answers.push(serde_json::to_string(&shut)?);
    }
    assert_eq!(answers[0], answers[1]);
    // The gate opened, each genome answers for itself.
    let opened = look(&e, &mut c, e.profile("lucia"), &open(), hgvs(&chr17(at))).await?;
    assert_eq!(state(&opened), "ref", "{opened}");
    Ok(())
}

/// While the adult gate is closed, every site within 100 kb of a sensitive gene answers withheld for
/// every genome before any file is read, on both sides of the gene. One base further, the files answer.
#[tokio::test]
async fn a_site_in_the_flank_answers_withheld_for_everyone() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (start, end) = brca1();
    let inside = [start - FLANK, end + FLANK];
    let outside = [start - FLANK - 1, end + FLANK + 1];
    let calls: Vec<VcfRow> = inside
        .iter()
        .chain(&outside)
        .map(|p| VcfRow::new("chr17", *p, "A", "G", "0/1"))
        .collect();
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &[]).await?;
    seed_wgs(&e, &mut c, "lucia", "DL-02", "1", &[far_snv(start)], &[]).await?;
    for at in inside {
        let mut answers = Vec::new();
        for slug in ["carmen", "lucia"] {
            let shut = look(&e, &mut c, e.profile(slug), &closed(), hgvs(&chr17(at))).await?;
            assert_eq!(shut["withheld"], "withheld_sensitive", "{slug} {at}: {shut}");
            assert_eq!(shut["calls"], json!([]), "{slug} {at}: {shut}");
            answers.push(serde_json::to_string(&shut)?);
        }
        assert_eq!(answers[0], answers[1], "{at}");
        let opened = look(&e, &mut c, e.profile("carmen"), &open(), hgvs(&chr17(at))).await?;
        assert_eq!(state(&opened), "alt", "{at}: {opened}");
    }
    for at in outside {
        let shut = look(&e, &mut c, e.profile("carmen"), &closed(), hgvs(&chr17(at))).await?;
        assert!(shut["withheld"].is_null(), "{at}: {shut}");
        assert_eq!(state(&shut), "alt", "{at}: {shut}");
    }
    Ok(())
}

/// The minor gate keeps a 10 kb flank around the carrier-panel genes and the full 100 kb around the
/// sensitive genes: a child's sensitive genes never get a smaller flank than an adult's.
#[tokio::test]
async fn the_minor_gate_flanks_carrier_genes_by_10_kb_and_sensitive_genes_by_100_kb() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let minor = Gate::new(true, true);
    let carrier_flank = 10_000;
    let cftr = carrier_spans_overlapping("chr7", 117_559_590, 117_559_590)
        .into_iter()
        .find(|s| s.gene == "CFTR")
        .map_or(0, |s| s.start);
    let (brca, _) = brca1();
    // (query, withheld for a minor)
    let sites = [
        (format!("NC_000007.14:g.{}A>G", cftr - carrier_flank), true),
        (format!("NC_000007.14:g.{}A>G", cftr - carrier_flank - 1), false),
        (chr17(brca - FLANK), true),
        (chr17(brca - FLANK - 1), false),
    ];
    // The open sites are clear of every other span and its flank, so only the flank sizes decide.
    for (chrom, pos) in [("chr7", cftr - carrier_flank - 1), ("chr17", brca - FLANK - 1)] {
        assert!(
            carrier_spans_overlapping(chrom, pos - carrier_flank, pos + carrier_flank).is_empty()
                && spans_overlapping(chrom, pos - FLANK, pos + FLANK).is_empty(),
            "{chrom}:{pos}"
        );
    }
    let calls = [
        VcfRow::new("chr7", cftr - carrier_flank - 1, "A", "G", "0/1"),
        VcfRow::new("chr7", cftr - carrier_flank, "A", "G", "0/1"),
        VcfRow::new("chr17", brca - FLANK - 1, "A", "G", "0/1"),
        VcfRow::new("chr17", brca - FLANK, "A", "G", "0/1"),
    ];
    seed_wgs(&e, &mut c, "lucia", "DL-02", "1", &calls, &[]).await?;
    let p = e.profile("lucia");
    for (q, withheld) in &sites {
        let out = look(&e, &mut c, p, &minor, hgvs(q)).await?;
        if *withheld {
            assert_eq!(out["withheld"], "withheld_minor", "{q}: {out}");
            assert_eq!(out["calls"], json!([]), "{q}: {out}");
        } else {
            assert_eq!(state(&out), "alt", "{q}: {out}");
        }
    }
    Ok(())
}

/// The last base of NHLRC1's padded span, a carrier-panel gene, before the TPMT site rs1142345.
fn nhlrc1_end() -> i64 {
    let end = carrier_spans_overlapping("chr6", 18_121_000, 18_121_000)
        .into_iter()
        .find(|s| s.gene == "NHLRC1")
        .map_or(0, |s| s.end);
    assert!(end > 18_121_000 && end < TPMT_SITE && TPMT_SITE <= end + 10_000);
    end
}

/// TPMT rs1142345, a catalogued drug-response site in NHLRC1's 10 kb flank.
const TPMT_SITE: i64 = 18_130_687;

fn chr6(pos: i64, change: &str) -> String {
    format!("NC_000006.12:g.{pos}{change}")
}

/// A child's lookup of a catalogued drug-response site answers although a carrier-panel gene is within
/// 10 kb (#516). The base beside it, and a region over both, stay withheld.
#[tokio::test]
async fn a_minor_reads_a_catalogued_pgx_site_in_a_carrier_flank() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    nhlrc1_end();
    let ref_site = 18_130_781;
    let calls = [
        VcfRow::new("chr6", TPMT_SITE, "T", "C", "0/1"),
        VcfRow::new("chr6", TPMT_SITE + 1, "A", "G", "0/1"),
    ];
    let gvcf = [VcfRow::new("chr6", ref_site - 50, "N", "<NON_REF>", "0/0").block_end(ref_site + 50)];
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &gvcf).await?;
    e.seed(&mut c, "lucia", &synthetic::lucia_facts(), &[]).await?;
    let (vcf, facts_only) = (e.profile("carmen"), e.profile("lucia"));
    let (by_position, beside) = (chr6(TPMT_SITE, "T>C"), chr6(TPMT_SITE + 1, "A>G"));
    for gate in [Gate::new(false, true), Gate::new(true, true)] {
        for q in [rsid("rs1142345"), hgvs(&by_position)] {
            let out = look(&e, &mut c, vcf, &gate, q).await?;
            assert!(out["withheld"].is_null(), "{gate:?}: {out}");
            assert_eq!(out["calls"][0]["genotype"], "T/C", "{gate:?}: {out}");
        }
        let out = look(&e, &mut c, vcf, &gate, hgvs(&chr6(ref_site, "C>T"))).await?;
        assert_eq!(state(&out), "ref", "{gate:?}: {out}");
        let out = look(&e, &mut c, facts_only, &gate, rsid("rs1142345")).await?;
        assert_eq!(state(&out), "alt", "{gate:?}: {out}");
        assert_eq!(out["calls"][0]["basis"], "facts_file", "{gate:?}: {out}");

        let out = look(&e, &mut c, vcf, &gate, hgvs(&beside)).await?;
        assert_eq!(out["withheld"], "withheld_minor", "{gate:?}: {out}");
        assert_eq!(out["calls"], json!([]), "{gate:?}: {out}");
        let q = format!("chr6:{}-{}", TPMT_SITE - 5, TPMT_SITE + 5);
        let out = look(&e, &mut c, vcf, &gate, region(&q)).await?;
        assert_eq!(out["records"], json!([]), "{gate:?}: {out}");
        assert_eq!(out["clipped"][0]["gene"], "NHLRC1", "{gate:?}: {out}");
    }
    Ok(())
}

/// A small variant inside the withheld gene beside a catalogued site changes nothing in the whole answer.
#[tokio::test]
async fn a_catalogued_pgx_site_tells_nothing_of_the_carrier_gene_beside_it() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let minor = Gate::new(true, true);
    let inside = nhlrc1_end() - 3_000;
    let site_call = VcfRow::new("chr6", TPMT_SITE, "T", "C", "0/1");
    let small = VcfRow::new("chr6", inside, "A", "G", "0/1");
    let mut answers = Vec::new();
    for (slug, sample, fp, calls) in [
        ("carmen", "DL-01", "2", vec![site_call.clone()]),
        ("lucia", "DL-02", "1", vec![small, site_call]),
    ] {
        seed_wgs(&e, &mut c, slug, sample, fp, &calls, &[]).await?;
        let got = whole_answer(&e, &mut c, e.profile(slug), &minor, rsid("rs1142345")).await?;
        answers.push(got);
    }
    let first = answers[0].as_ref().map_err(|x| anyhow::anyhow!("{x}"))?;
    assert_eq!(state(first), "alt", "{first}");
    assert_eq!(answers[0], answers[1]);
    Ok(())
}

/// A deletion that reaches from the withheld gene over a catalogued site, in either file, makes the site
/// unknown: neither its call nor a reference block answers, and no gene is named.
#[tokio::test]
async fn a_deletion_from_the_carrier_gene_over_a_catalogued_pgx_site_makes_it_unknown() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let minor = Gate::new(true, true);
    let inside = nhlrc1_end() - 3_000;
    let site_call = VcfRow::new("chr6", TPMT_SITE, "T", "C", "0/1");
    let block = VcfRow::new("chr6", TPMT_SITE - 50, "N", "<NON_REF>", "0/0").block_end(TPMT_SITE + 200);
    let long = VcfRow::new("chr6", inside, "N", "<DEL>", "0/1").svlen(-(TPMT_SITE + 150 - inside));
    let covered_ref = chr6(TPMT_SITE + 94, "C>T");
    let in_calls = (vec![long.clone(), site_call.clone()], vec![block.clone()]);
    let in_gvcf = (vec![site_call], vec![long, block]);
    for (slug, sample, fp, (calls, gvcf)) in [("carmen", "DL-01", "2", in_calls), ("lucia", "DL-02", "1", in_gvcf)] {
        seed_wgs(&e, &mut c, slug, sample, fp, &calls, &gvcf).await?;
        for q in [rsid("rs1142345"), hgvs(&covered_ref)] {
            let out = look(&e, &mut c, e.profile(slug), &minor, q).await?;
            assert_unknown(&out, "not_covered", "gvcf_block", "no_reference_block");
            assert!(!out.to_string().contains("NHLRC1"), "{slug}: {out}");
        }
    }
    Ok(())
}

/// A record longer than one base at a catalogued site stays withheld for a child although it lies outside
/// the carrier-panel gene, in either file, and makes the site unknown whether it starts there or one base
/// before. A one-base record and a reference block at the site still answer.
#[tokio::test]
async fn a_multibase_record_at_a_catalogued_pgx_site_stays_withheld() -> R {
    nhlrc1_end();
    let (minor, adult) = (Gate::new(true, true), Gate::new(true, false));
    let block = VcfRow::new("chr6", TPMT_SITE - 50, "N", "<NON_REF>", "0/0").block_end(TPMT_SITE + 50);
    let snv = VcfRow::new("chr6", TPMT_SITE, "T", "C", "0/1");
    let at_site = VcfRow::new("chr6", TPMT_SITE, "TA", "T", "0/1");
    let before = VcfRow::new("chr6", TPMT_SITE - 1, "GT", "G", "0/1");
    // An INFO/END that stops short of the REF bases does not make the record one base long.
    let short_end = at_site.clone().block_end(TPMT_SITE);
    // A block line whose genotype carries an ALT allele is no reference block.
    let alt_block = VcfRow::new("chr6", TPMT_SITE, "T", "<NON_REF>", "0/1").block_end(TPMT_SITE + 13);
    // (calls, gVCF, the child's call state)
    let cases = [
        (vec![snv.clone()], vec![block.clone()], "alt"),
        (vec![], vec![block.clone()], "ref"),
        (vec![at_site.clone()], vec![block.clone()], "not_covered"),
        (vec![], vec![block.clone(), at_site.clone()], "not_covered"),
        (vec![before], vec![block.clone()], "not_covered"),
        (vec![snv, at_site], vec![block.clone()], "not_covered"),
        (vec![short_end], vec![block], "not_covered"),
        (vec![], vec![alt_block], "not_covered"),
    ];
    for (i, (calls, gvcf, want)) in cases.iter().enumerate() {
        let e = env().await?;
        let mut c = e.conn().await?;
        // Every file needs a record, so a case with no call here has one far away.
        let mut calls = calls.clone();
        calls.push(VcfRow::new("chr6", TPMT_SITE + 5_000_000, "A", "G", "0/1"));
        seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, gvcf).await?;
        let p = e.profile("carmen");
        for q in [rsid("rs1142345"), hgvs(&chr6(TPMT_SITE, "T>C"))] {
            let out = look(&e, &mut c, p, &minor, q).await?;
            assert!(out["withheld"].is_null(), "case {i}: {out}");
            assert_eq!(state(&out), *want, "case {i}: {out}");
            if *want == "not_covered" {
                assert_unknown(&out, "not_covered", "gvcf_block", "no_reference_block");
                assert!(!out.to_string().contains("NHLRC1"), "case {i}: {out}");
            }
        }
        if i == 2 {
            let out = look(&e, &mut c, p, &adult, rsid("rs1142345")).await?;
            assert_eq!(out["calls"][0]["genotype"], "TA/T", "{out}");
        }
    }
    Ok(())
}

/// A stored extent that lies in the carrier flank alone and covers a catalogued site is withheld too: the site
/// reads unknown, not ref. No raw record is there to say so, so the stored extent alone decides.
#[tokio::test]
async fn a_stored_extent_in_the_carrier_flank_over_a_catalogued_pgx_site_makes_it_unknown() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (start, end) = (nhlrc1_end() + 2_000, TPMT_SITE + 60);
    assert!(carrier_spans_overlapping("chr6", start, end).is_empty());
    let block = VcfRow::new("chr6", TPMT_SITE - 50, "N", "<NON_REF>", "0/0").block_end(TPMT_SITE + 50);
    let far = VcfRow::new("chr6", TPMT_SITE + 5_000_000, "A", "G", "0/1");
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &[far], &[block]).await?;
    let (p, minor) = (e.profile("carmen"), Gate::new(true, true));
    let out = look(&e, &mut c, p, &minor, rsid("rs1142345")).await?;
    assert_eq!(state(&out), "ref", "{out}");
    let stored = sqlx::query(
        "insert into genome_record_extent (dataset_id, file, chrom, pos, reach) \
         select id, 'vcf', 'chr6', $2, $3 from genome_dataset where profile_id = $1",
    )
    .bind(p)
    .bind(start)
    .bind(end)
    .execute(&mut *c)
    .await?;
    assert_eq!(stored.rows_affected(), 1);
    let out = look(&e, &mut c, p, &minor, rsid("rs1142345")).await?;
    assert_unknown(&out, "not_covered", "gvcf_block", "no_reference_block");
    Ok(())
}

/// A region answer clips the withheld span plus its flank: a record in the flank is not listed, a record
/// outside it is, and the clipped part says where the cut is.
#[tokio::test]
async fn a_region_clips_the_span_and_its_flank() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let (open_at, flank_at) = (span - 120_000, span - 80_000);
    let calls = [
        VcfRow::new("chr17", open_at, "A", "G", "0/1"),
        VcfRow::new("chr17", flank_at, "A", "G", "0/1"),
    ];
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &[]).await?;
    let p = e.profile("carmen");
    let q = format!("chr17:{}-{}", span - 150_000, span - 50_000);
    let shut = look(&e, &mut c, p, &closed(), region(&q)).await?;
    let pos: Vec<i64> = shut["records"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["pos"].as_i64())
        .collect();
    assert_eq!(pos, vec![open_at], "{shut}");
    assert_eq!(
        shut["clipped"],
        json!([{"gene": "BRCA1", "start": span - FLANK, "end": span - 50_000, "reason": "withheld_sensitive"}]),
        "{shut}"
    );
    let opened = look(&e, &mut c, p, &open(), region(&q)).await?;
    assert_eq!(opened["records"].as_array().map(Vec::len), Some(2), "{opened}");
    assert_eq!(opened["clipped"], json!([]), "{opened}");
    Ok(())
}

/// A dataset imported before the stored extents (its `extents_scanned_at` is null) keeps the 1 Mb
/// look-back: a withheld deletion that starts 500 kb before a site outside the flank still keeps the site
/// unknown. Once a dataset counts as scanned, the stored list alone decides, with no look-back.
#[tokio::test]
async fn a_dataset_not_yet_scanned_keeps_the_look_back() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let at = span - 150_000;
    let del = at - 500_000;
    let deletion = VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-650_500);
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &[deletion], &[block]).await?;
    let p = e.profile("carmen");
    sqlx::query(
        "delete from genome_record_extent where dataset_id in (select id from genome_dataset where profile_id = $1)",
    )
    .bind(p)
    .execute(&mut *c)
    .await?;
    sqlx::query("update genome_dataset set extents_scanned_at = null where profile_id = $1")
        .bind(p)
        .execute(&mut *c)
        .await?;
    let shut = look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
    assert_eq!(state(&shut), "not_covered", "{shut}");
    // Marked as scanned with no stored extent: nothing looks back any more.
    sqlx::query("update genome_dataset set extents_scanned_at = now() where profile_id = $1")
        .bind(p)
        .execute(&mut *c)
        .await?;
    let shut = look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
    assert_eq!(state(&shut), "ref", "{shut}");
    Ok(())
}

/// The import stores the extent of each record that reaches past its REF bases, and nothing else; the
/// startup backfill stores the same for a dataset imported before, once, however often it runs.
#[tokio::test]
async fn the_backfill_stores_the_extents_of_an_older_dataset() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, end) = brca1();
    let at = span - 200_000;
    let del = at - 1_200_000;
    let calls = [
        VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-1_500_000),
        far_snv(span),
    ];
    let gvcf = [
        VcfRow::new("17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100),
        // A duplication sized by END, under the gVCF spelling of the contig, and an inversion of
        // unknown length on another chromosome: stored too, but neither covers the site.
        VcfRow::new("17", end + 300_000, "N", "<DUP>", "0/1").block_end(end + 310_000),
        VcfRow::new("chr3", 5_000_000, "N", "<INV>", "0/1"),
    ];
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &gvcf).await?;
    let p = e.profile("carmen");
    let extents = || {
        sqlx::query_as::<_, (String, String, i64, i64)>(
            "select x.file, x.chrom, x.pos, x.reach from genome_record_extent x join genome_dataset d \
             on d.id = x.dataset_id where d.profile_id = $1 order by x.chrom, x.pos",
        )
        .bind(p)
    };
    let want = vec![
        ("vcf".to_string(), "chr17".to_string(), del, del + 1_500_000),
        ("gvcf".to_string(), "chr17".to_string(), end + 300_000, end + 310_000),
        ("gvcf".to_string(), "chr3".to_string(), 5_000_000, i64::MAX),
    ];
    assert_eq!(extents().fetch_all(&mut *c).await?, want);

    // As if imported before the change.
    sqlx::query(
        "delete from genome_record_extent where dataset_id in (select id from genome_dataset where profile_id = $1)",
    )
    .bind(p)
    .execute(&mut *c)
    .await?;
    sqlx::query("update genome_dataset set extents_scanned_at = null where profile_id = $1")
        .bind(p)
        .execute(&mut *c)
        .await?;
    // The look-back misses a deletion that starts 1.2 Mb back.
    assert_eq!(state(&look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?), "ref");
    let first = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((first.scanned, first.failed), (1, 0));
    assert_eq!(extents().fetch_all(&mut *c).await?, want);
    let scanned: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("select extents_scanned_at from genome_dataset where profile_id = $1")
            .bind(p)
            .fetch_one(&mut *c)
            .await?;
    assert!(scanned.is_some());
    assert_eq!(
        state(&look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?),
        "not_covered"
    );
    let again = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((again.scanned, again.failed), (0, 0));
    assert_eq!(extents().fetch_all(&mut *c).await?, want);
    Ok(())
}

// ------------------------------------------------ review of the stored extents (#467) ----

/// Seeds a WGS genome and returns whether the import went through.
async fn try_seed_wgs(
    e: &Env,
    c: &mut PgConnection,
    slug: &str,
    sample: &str,
    fp: &str,
    calls: &[VcfRow],
    gvcf: &[VcfRow],
) -> anyhow::Result<Result<(), String>> {
    let mut raw = vec![(
        "calls_vcf".to_string(),
        write_vcf(&format!("{slug}.vcf.gz"), calls, "SAMPLE")?,
    )];
    if !gvcf.is_empty() {
        raw.push((
            "gvcf".to_string(),
            write_vcf(&format!("{slug}.g.vcf.gz"), gvcf, "SAMPLE")?,
        ));
    }
    let (doc, att) = synthetic::with_files(
        &facts(sample, "wgs", &fp.repeat(37)),
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    Ok(e.seed(c, slug, &doc, &att).await.map(|_| ()).map_err(|x| x.to_string()))
}

/// Takes the profile's datasets back to before the stored extents: none stored, none scanned.
async fn unscan(c: &mut PgConnection, p: Uuid) -> R {
    sqlx::query(
        "delete from genome_record_extent where dataset_id in (select id from genome_dataset where profile_id = $1)",
    )
    .bind(p)
    .execute(&mut *c)
    .await?;
    sqlx::query("update genome_dataset set extents_scanned_at = null where profile_id = $1")
        .bind(p)
        .execute(&mut *c)
        .await?;
    Ok(())
}

async fn scanned_at(c: &mut PgConnection, p: Uuid) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
    Ok(
        sqlx::query_scalar("select extents_scanned_at from genome_dataset where profile_id = $1")
            .bind(p)
            .fetch_one(&mut *c)
            .await?,
    )
}

/// Seeds a WGS dataset as if it had been imported before the plain-input rule: imports plain facts,
/// writes the non-plain raw blobs directly, points `genome_dataset` at them, clears
/// `extents_scanned_at`, and runs the extent backfill so the dataset's extents go through the scan.
async fn seed_legacy_raw(
    e: &Env,
    c: &mut PgConnection,
    slug: &str,
    sample: &str,
    fp: &str,
    raw: &[(String, synthetic::RawFile)],
) -> R {
    let doc = facts(sample, "wgs", &fp.repeat(37));
    e.seed(c, slug, &doc, &[]).await?;
    let p = e.profile(slug);
    let owner = ownhealth_core::blobs::BlobOwner::Profile(p);
    let claim = ownhealth_core::blobs::Claim::unclaimed("test: legacy raw fixture");
    for (role, file) in raw {
        let data_sha = e.blobs.write_bytes(&claim, owner, &file.data)?;
        let index_sha = e.blobs.write_bytes(&claim, owner, &file.index)?;
        let (data_col, index_col) = match role.as_str() {
            "calls_vcf" => ("vcf_blob", "tbi_blob"),
            "gvcf" => ("gvcf_blob", "gvcf_tbi_blob"),
            "chip_sites" => ("sites_blob", "sites_tbi_blob"),
            other => panic!("unknown raw role {other}"),
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update genome_dataset set {data_col} = decode($2, 'hex'), {index_col} = decode($3, 'hex') \
             where profile_id = $1 and status = 'current'"
        )))
        .bind(p)
        .bind(&data_sha)
        .bind(&index_sha)
        .execute(&mut *c)
        .await?;
    }
    unscan(c, p).await?;
    let done = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!(done.failed, 0, "legacy extent backfill failed");
    Ok(())
}

/// A made-up line over 1 MiB inside APOE on chr19 is valid VCF: the import and the backfill still store
/// every extent of the file, so a long withheld deletion on chr17 keeps a site unknown.
#[tokio::test]
async fn a_long_line_on_one_chromosome_keeps_the_extents_of_another() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let at = span - 200_000;
    let calls = [
        VcfRow::new("chr17", at - 1_200_000, "N", "<DEL>", "0/1").svlen(-1_500_000),
        VcfRow::new("chr19", 44_908_684, "T", "C", "0/1").id(&"x".repeat(1_100_000)),
    ];
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    let raw = [
        ("calls_vcf".to_string(), write_vcf("carmen.vcf.gz", &calls, "SAMPLE")?),
        ("gvcf".to_string(), write_vcf("carmen.g.vcf.gz", &[block], "SAMPLE")?),
    ];
    seed_legacy_raw(&e, &mut c, "carmen", "DL-01", "2", &raw).await?;
    let p = e.profile("carmen");
    assert_eq!(
        state(&look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?),
        "not_covered"
    );
    unscan(&mut c, p).await?;
    let done = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((done.scanned, done.failed), (1, 0));
    assert_eq!(
        state(&look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?),
        "not_covered"
    );
    Ok(())
}

/// A withheld deletion over a site keeps the site unknown whichever file holds it: a gVCF deletion
/// keeps an explicit 0/0 call in the calls VCF from reading ref, and a calls-VCF deletion keeps a 0/0
/// record in the gVCF from reading ref.
#[tokio::test]
async fn a_withheld_deletion_in_either_file_keeps_a_zero_zero_call_from_reading_ref() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let at = span - 200_000;
    let deletion = VcfRow::new("chr17", at - 1_200_000, "N", "<DEL>", "0/1").svlen(-1_500_000);
    let call = VcfRow::new("chr17", at, "A", "G", "0/0");
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    let mut answers = Vec::new();
    for (slug, sample, fp, calls, gvcf) in [
        (
            "carmen",
            "DL-01",
            "2",
            vec![call.clone()],
            vec![deletion.clone(), block.clone()],
        ),
        (
            "lucia",
            "DL-02",
            "1",
            vec![deletion.clone()],
            vec![call.clone(), block.clone()],
        ),
    ] {
        seed_wgs(&e, &mut c, slug, sample, fp, &calls, &gvcf).await?;
        let p = e.profile(slug);
        let shut = whole_answer(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
        let out = shut
            .as_ref()
            .unwrap_or_else(|err| panic!("{slug}: unexpected error: {err}"));
        assert_unknown(out, "not_covered", "gvcf_block", "no_reference_block");
        answers.push(shut);
        let opened = look(&e, &mut c, p, &open(), hgvs(&chr17(at))).await?;
        assert_eq!(state(&opened), "ref", "{slug}: {opened}");
    }
    assert_eq!(answers[1], answers[0]);
    Ok(())
}

/// A breakend anchored outside every flank can name a mate inside BRCA1: a closed region over the anchor
/// leaves it out, and a site lookup there does not show it.
#[tokio::test]
async fn a_breakend_is_left_out_of_closed_answers() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let anchor = span - 150_000;
    let calls = [
        VcfRow::new("chr17", anchor, "N", "N]chr17:43100000]", "0/1"),
        VcfRow::new("chr17", anchor + 1_000, "A", "G", "0/1"),
    ];
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &[]).await?;
    let p = e.profile("carmen");
    let q = format!("chr17:{}-{}", anchor - 10, anchor + 1_010);
    let pos = |out: &Value| -> Vec<i64> {
        out["records"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["pos"].as_i64())
            .collect()
    };
    let shut = look(&e, &mut c, p, &closed(), region(&q)).await?;
    assert_eq!(pos(&shut), vec![anchor + 1_000], "{shut}");
    assert!(!shut.to_string().contains("43100000"), "{shut}");
    let site = look(&e, &mut c, p, &closed(), hgvs(&chr17(anchor))).await?;
    assert_unknown(&site, "no_call", "absent", "variant_only_vcf_absence_unknown");
    assert!(!site.to_string().contains("43100000"), "{site}");
    let opened = look(&e, &mut c, p, &open(), region(&q)).await?;
    assert_eq!(pos(&opened), vec![anchor, anchor + 1_000], "{opened}");
    Ok(())
}

/// A chromosome written with a leading zero (`07`, `chr07`) is that chromosome: a minor's region over
/// CFTR spelled `chr07` is clipped, and a record under contig `07` is not listed.
#[tokio::test]
async fn a_zero_padded_chromosome_meets_the_same_spans() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let calls = [VcfRow::new("07", 117_559_590, "A", "G", "0/1")];
    seed_wgs(&e, &mut c, "lucia", "DL-02", "1", &calls, &[]).await?;
    let minor = Gate::new(true, true);
    let out = look(
        &e,
        &mut c,
        e.profile("lucia"),
        &minor,
        region("chr07:117559000-117560000"),
    )
    .await?;
    assert_eq!(out["records"], json!([]), "{out}");
    let genes: Vec<&Value> = out["clipped"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| &c["gene"])
        .collect();
    assert_eq!(genes, vec![&json!("CFTR")], "{out}");
    Ok(())
}

/// The backfill leaves a dataset whose genome-facts document was retracted alone.
#[tokio::test]
async fn the_backfill_skips_a_retracted_dataset() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &[far_snv(span)], &[]).await?;
    let p = e.profile("carmen");
    unscan(&mut c, p).await?;
    sqlx::query(
        "update document set status = 'retracted', status_reason = 'test' where id = \
         (select document_id from genome_dataset where profile_id = $1)",
    )
    .bind(p)
    .execute(&mut *c)
    .await?;
    let done = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((done.scanned, done.failed), (0, 0));
    assert!(scanned_at(&mut c, p).await?.is_none());
    Ok(())
}

/// A stored file that is no VCF (an empty bgzip stream here) is never marked scanned with no extents:
/// it keeps the look-back and counts as failed.
#[tokio::test]
async fn the_backfill_does_not_mark_a_file_without_a_vcf_header_scanned() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &[far_snv(span)], &[]).await?;
    let p = e.profile("carmen");
    let (empty, _) = ownhealth_genome::vcf::write_indexed(&[], &[])?;
    let sha = e.blobs.write_bytes(
        &ownhealth_core::blobs::Claim::unclaimed("test: a new household that no other transaction sees"),
        ownhealth_core::blobs::BlobOwner::Reference,
        &empty,
    )?;
    unscan(&mut c, p).await?;
    sqlx::query("update genome_dataset set vcf_blob = decode($2, 'hex') where profile_id = $1")
        .bind(p)
        .bind(&sha)
        .execute(&mut *c)
        .await?;
    let done = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((done.scanned, done.failed), (0, 1));
    assert!(scanned_at(&mut c, p).await?.is_none());
    Ok(())
}

// ---------------------------------------- second review of the stored extents (#467) ----

/// A site lookup's call state, or how it ended: a refusal's code, or a server error's text.
async fn answer(e: &Env, c: &mut PgConnection, p: Uuid, gate: &Gate, q: VariantQuery<'_>) -> Result<String, String> {
    match lookup_variant(c, &e.blobs, p, gate, &q).await {
        Ok(Ok(out)) => Ok(state(&out)),
        Ok(Err(err)) => Err(err.code.to_string()),
        Err(err) => Err(err.to_string()),
    }
}

/// `rows` as `write_vcf` writes them, with `edit` applied to each data line before indexing.
fn edited_vcf(name: &str, rows: &[VcfRow], edit: impl Fn(&str) -> String) -> anyhow::Result<synthetic::RawFile> {
    let (header, lines) = synthetic::vcf_text(rows, "SAMPLE");
    let lines: Vec<String> = lines.iter().map(|l| edit(l.as_str())).collect();
    let (data, index) = ownhealth_genome::vcf::write_indexed(&header, &lines)?;
    Ok(synthetic::RawFile {
        name: name.into(),
        data,
        index,
    })
}

/// A made-up single-site trait fact on chr17.
fn trait_fact(vrs: &str, rsid: &str, pos: i64, alt: &str, gt: &str) -> Value {
    let (state, zygosity, call) = if gt == "0/0" {
        ("ref", "ref", "absent")
    } else {
        ("alt", "het", "present")
    };
    json!({
        "id": ownhealth_genome::fact_id("trait", "NBR2", vrs),
        "category": "trait",
        "gene": "NBR2",
        "variants": [{"chrom": "chr17", "pos": pos, "ref": "A", "alt": alt, "vrs_id": vrs, "rsid": rsid,
                      "genotype": {"call_state": state, "gt": gt, "zygosity": zygosity}}],
        "value": {"trait": "synthetic marker", "call": call},
        "summary": "A synthetic marker next to BRCA1.",
        "evidence": {"level": "E3", "native": "synthetic"},
        "confidence": {"level": "low", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

/// An SNV inside BRCA1 whose INFO carries a made-up 1.1 MiB annotation reaches no further than its REF:
/// a 0/0 call outside the flank answers the same for a genome with that SNV and one without it.
#[tokio::test]
async fn a_long_annotation_inside_a_withheld_gene_extends_no_record() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, end) = brca1();
    let (snv, at) = (span + 1_000, end + 150_000);
    assert!(
        spans_overlapping("chr17", at - FLANK, at + FLANK).is_empty(),
        "outside the flank"
    );
    let call = VcfRow::new("chr17", at, "A", "G", "0/0");
    let inside = VcfRow::new("chr17", snv, "A", "G", "0/1");
    let note = format!("\tPASS\tNOTE={}\t", "x".repeat(1_100_000));
    let mut answers = Vec::new();
    for (slug, sample, fp, rows) in [
        ("carmen", "DL-01", "2", vec![call.clone()]),
        ("lucia", "DL-02", "1", vec![inside.clone(), call.clone()]),
    ] {
        let calls = edited_vcf(&format!("{slug}.vcf.gz"), &rows, |l| {
            if l.contains(&format!("\t{snv}\t")) {
                l.replacen("\tPASS\t.\t", &note, 1)
            } else {
                l.to_string()
            }
        })?;
        seed_legacy_raw(&e, &mut c, slug, sample, fp, &[("calls_vcf".to_string(), calls)]).await?;
        answers.push(whole_answer(&e, &mut c, e.profile(slug), &closed(), hgvs(&chr17(at))).await?);
    }
    let first = answers[0]
        .as_ref()
        .unwrap_or_else(|err| panic!("unexpected error: {err}"));
    assert!(first["withheld"].is_null(), "{first}");
    assert_eq!(state(first), "ref", "{first}");
    assert_eq!(answers[1], answers[0], "the annotation inside BRCA1 changed the answer");
    Ok(())
}

/// A made-up SNV in the flank with a 1.1 MiB ID shares a 16 kb tabix bin with the first site past the
/// flank: a site and a region lookup there answer the same with or without it, and never fail.
#[tokio::test]
async fn a_long_line_in_the_flank_breaks_no_lookup_past_it() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (_, end) = brca1();
    let site = end + FLANK + 1;
    let long = site - 1;
    assert!(
        spans_overlapping("chr17", site - FLANK, site + FLANK).is_empty(),
        "past the flank"
    );
    assert!(
        !spans_overlapping("chr17", long - FLANK, long + FLANK).is_empty(),
        "in the flank"
    );
    assert_eq!((long - 1) >> 14, (site - 1) >> 14, "one tabix bin");
    let call = VcfRow::new("chr17", site, "A", "G", "0/0");
    let block = VcfRow::new("chr17", site, "A", "<NON_REF>", "0/0").block_end(site + 100);
    let noisy = VcfRow::new("chr17", long, "C", "T", "0/1").id(&"x".repeat(1_100_000));
    let q = format!("chr17:{site}-{}", site + 50);
    let mut answers = Vec::new();
    for (slug, sample, fp, extra) in [
        ("carmen", "DL-01", "2", vec![]),
        ("lucia", "DL-02", "1", vec![noisy.clone()]),
    ] {
        let calls: Vec<VcfRow> = extra.iter().cloned().chain([call.clone()]).collect();
        let gvcf: Vec<VcfRow> = extra.iter().cloned().chain([block.clone()]).collect();
        let raw = [
            (
                "calls_vcf".to_string(),
                write_vcf(&format!("{slug}.vcf.gz"), &calls, "SAMPLE")?,
            ),
            (
                "gvcf".to_string(),
                write_vcf(&format!("{slug}.g.vcf.gz"), &gvcf, "SAMPLE")?,
            ),
        ];
        seed_legacy_raw(&e, &mut c, slug, sample, fp, &raw).await?;
        let p = e.profile(slug);
        let at_site = whole_answer(&e, &mut c, p, &closed(), hgvs(&chr17(site))).await?;
        let in_region = whole_answer(&e, &mut c, p, &closed(), region(&q)).await?;
        answers.push((at_site, in_region));
    }
    let first_site = answers[0]
        .0
        .as_ref()
        .unwrap_or_else(|err| panic!("unexpected site error: {err}"));
    assert!(first_site["withheld"].is_null(), "{first_site}");
    assert_eq!(state(first_site), "ref", "{first_site}");
    let first_region = answers[0]
        .1
        .as_ref()
        .unwrap_or_else(|err| panic!("unexpected region error: {err}"));
    assert_eq!(
        first_region["records"].as_array().map(Vec::len),
        Some(1),
        "{first_region}"
    );
    assert_eq!(answers[1], answers[0], "the long line in the flank changed the answer");
    Ok(())
}

/// A single-site fact whose ALT is a breakend anchored outside every flank names a mate inside BRCA1: a
/// closed lookup by its rsID answers as for a genome without that fact, and never shows the mate.
#[tokio::test]
async fn a_breakend_fact_shapes_no_closed_lookup() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let fact = trait_fact(
        "ga4gh:VA.synthetic-bnd",
        "rs999000091",
        span - 150_000,
        "A]chr17:43100000]",
        "0/1",
    );
    let mut answers = Vec::new();
    for (slug, sample, fp, extra) in [
        ("carmen", "DL-01", "2", vec![]),
        ("lucia", "DL-02", "1", vec![fact.clone()]),
    ] {
        let mut doc = facts(sample, "wgs", &fp.repeat(37));
        if let Some(all) = doc["facts"].as_array_mut() {
            all.extend(extra);
        }
        e.seed(&mut c, slug, &doc, &[]).await?;
        let out = whole_answer(&e, &mut c, e.profile(slug), &closed(), rsid("rs999000091")).await?;
        let text = match &out {
            Ok(v) | Err(v) => v.to_string(),
        };
        assert!(!text.contains("43100000"), "{slug}: {text}");
        answers.push(out);
    }
    assert_eq!(
        answers[0].as_ref().err().map(|v| &v["code"]),
        Some(&json!("rsid_unknown")),
        "{:?}",
        answers[0]
    );
    assert_eq!(answers[1], answers[0]);
    Ok(())
}

/// The files may write chromosome 7 as `07`: a lookup reads the call under that contig as under `chr7`.
#[tokio::test]
async fn a_contig_written_with_a_leading_zero_is_read() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pos = 1_000_000;
    assert!(
        spans_overlapping("chr7", pos - FLANK, pos + FLANK).is_empty()
            && carrier_spans_overlapping("chr7", pos - FLANK, pos + FLANK).is_empty(),
        "far from every withheld span"
    );
    let q = format!("NC_000007.14:g.{pos}A>G");
    let mut answers = Vec::new();
    for (slug, sample, fp, contig) in [("carmen", "DL-01", "2", "chr7"), ("lucia", "DL-02", "1", "07")] {
        seed_wgs(
            &e,
            &mut c,
            slug,
            sample,
            fp,
            &[VcfRow::new(contig, pos, "A", "G", "0/1")],
            &[],
        )
        .await?;
        for gate in [open(), closed()] {
            let out = whole_answer(&e, &mut c, e.profile(slug), &gate, hgvs(&q)).await?;
            let val = out
                .as_ref()
                .unwrap_or_else(|err| panic!("{contig} {gate:?}: unexpected error: {err}"));
            assert!(val["withheld"].is_null(), "{contig} {gate:?}: {val}");
            assert_eq!(state(val), "alt", "{contig} {gate:?}: {val}");
            assert_eq!(val["calls"][0]["genotype"], "A/G", "{contig} {gate:?}: {val}");
            assert_eq!(val["calls"][0]["gt"], "0/1", "{contig} {gate:?}: {val}");
            assert_eq!(val["calls"][0]["zygosity"], "het", "{contig} {gate:?}: {val}");
            assert_eq!(val["calls"][0]["basis"], "vcf", "{contig} {gate:?}: {val}");
            answers.push(out);
        }
    }
    // a closed answer is the open one and the note that findings are not named
    let mut shut = answers[1].clone();
    if let Ok(Some(notes)) = shut.as_mut().map(|v| v["limitations"].as_array_mut()) {
        let before = notes.len();
        notes.retain(|n| !n.to_string().contains(NOT_NAMED));
        assert_eq!(notes.len() + 1, before, "the note is said once: {notes:?}");
    }
    assert_eq!(shut, answers[0], "open and closed differed for chr7");
    assert_eq!(answers[2..], answers[..2], "the call under 07 was not read");
    Ok(())
}

/// A withheld deletion whose POS is written with 300 leading zeros is the same deletion to the extent
/// scan as to the lookups: the site it covers outside the flank answers as for the deletion written
/// plainly.
#[tokio::test]
async fn a_zero_padded_pos_hides_no_deletion_from_the_scan() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let at = span - 200_000;
    let start = at - 1_200_000;
    let deletion = VcfRow::new("chr17", start, "N", "<DEL>", "0/1").svlen(-1_500_000);
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    let mut answers = Vec::new();
    for (slug, sample, fp, zeros) in [("carmen", "DL-01", "2", 0), ("lucia", "DL-02", "1", 300)] {
        let calls = edited_vcf(&format!("{slug}.vcf.gz"), std::slice::from_ref(&deletion), |l| {
            l.replacen(&format!("\t{start}\t"), &format!("\t{}{start}\t", "0".repeat(zeros)), 1)
        })?;
        let gvcf = write_vcf(&format!("{slug}.g.vcf.gz"), std::slice::from_ref(&block), "SAMPLE")?;
        seed_legacy_raw(
            &e,
            &mut c,
            slug,
            sample,
            fp,
            &[("calls_vcf".to_string(), calls), ("gvcf".to_string(), gvcf)],
        )
        .await?;
        answers.push(whole_answer(&e, &mut c, e.profile(slug), &closed(), hgvs(&chr17(at))).await?);
    }
    let first = answers[0]
        .as_ref()
        .unwrap_or_else(|err| panic!("unexpected error: {err}"));
    assert_unknown(first, "not_covered", "gvcf_block", "no_reference_block");
    assert_eq!(answers[1], answers[0], "the zero-padded deletion was not stored");
    Ok(())
}

/// A genome with a gVCF and no calls VCF, whose facts cite a 0/0 at a site that a withheld gVCF deletion
/// covers: the site reads unknown, as for the same genome with a calls VCF, and the fact's ref does not
/// stand in.
#[tokio::test]
async fn a_withheld_gvcf_deletion_keeps_a_cited_fact_from_answering() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let at = span - 200_000;
    let deletion = VcfRow::new("chr17", at - 1_200_000, "N", "<DEL>", "0/1").svlen(-1_500_000);
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    let fact = trait_fact("ga4gh:VA.synthetic-ref", "rs999000095", at, "G", "0/0");
    let mut answers = Vec::new();
    for (slug, sample, fp, with_calls) in [("carmen", "DL-01", "2", true), ("lucia", "DL-02", "1", false)] {
        let mut raw = Vec::new();
        if with_calls {
            raw.push((
                "calls_vcf".to_string(),
                write_vcf(&format!("{slug}.vcf.gz"), &[far_snv(span)], "SAMPLE")?,
            ));
        }
        raw.push((
            "gvcf".to_string(),
            write_vcf(
                &format!("{slug}.g.vcf.gz"),
                &[deletion.clone(), block.clone()],
                "SAMPLE",
            )?,
        ));
        let mut doc = facts(sample, "wgs", &fp.repeat(37));
        if let Some(all) = doc["facts"].as_array_mut() {
            all.push(fact.clone());
        }
        let (doc, att) = synthetic::with_files(&doc, &e.blobs, ownhealth_core::blobs::BlobOwner::Reference, &raw)?;
        e.seed(&mut c, slug, &doc, &att).await?;
        answers.push(whole_answer(&e, &mut c, e.profile(slug), &closed(), rsid("rs999000095")).await?);
    }
    let first = answers[0]
        .as_ref()
        .unwrap_or_else(|err| panic!("unexpected error: {err}"));
    assert_unknown(first, "not_covered", "gvcf_block", "no_reference_block");
    assert_eq!(
        answers[1], answers[0],
        "the cited fact answered over the withheld deletion"
    );
    Ok(())
}

/// Both sides of the tabix comparison must resolve. In particular two unknown names cannot match.
#[test]
fn an_unplaced_contig_is_never_selected_by_the_index() -> R {
    let rows = [
        VcfRow::new("chrEBV", 100, "A", "G", "0/1"),
        VcfRow::new("chrUn_test", 100, "A", "G", "0/1"),
        VcfRow::new("CM000679.2", 100, "A", "G", "0/0"),
    ];
    let raw = write_vcf("test.vcf.gz", &rows, "SAMPLE")?;
    let mut vf = ownhealth_genome::vcf::VcfFile::from_readers(std::io::Cursor::new(raw.data), &raw.index[..])?;
    let placed = vf.names_for("chr17");
    let unplaced = vf.names_for("chrEBV");
    let records = vf.fetch_chrom("chrEBV", 100, 100)?;
    assert!(unplaced.is_empty() && records.is_empty(), "{unplaced:?} {records:?}");
    assert_eq!(placed, ["CM000679.2"]);
    Ok(())
}

/// The scan and lookup both exclude auxiliary sequences. Only the primary deletion may block
/// a reference call on the same chromosome written under another name.
#[tokio::test]
async fn an_auxiliary_extent_is_rejected_and_a_refseq_deletion_is_stored() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let at = brca1_span() - 200_000;
    let start = at - 1_200_000;
    let calls = [
        VcfRow::new("chrEBV", 100, "N", "<DEL>", "0/1").svlen(-500),
        VcfRow::new("NC_000017.11", start, "N", "<DEL>", "0/1").svlen(-1_500_000),
    ];
    let blocks = [VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100)];
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &blocks).await?;
    let p = e.profile("carmen");
    let extents: Vec<(String, i64)> = sqlx::query_as(
        "select x.chrom, x.pos from genome_record_extent x join genome_dataset d on d.id = x.dataset_id \
         where d.profile_id = $1 order by x.pos",
    )
    .bind(p)
    .fetch_all(&mut *c)
    .await?;
    let shut = look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
    assert_eq!(extents, vec![("chr17".to_string(), start)], "{shut}");
    assert_eq!(state(&shut), "not_covered", "{shut}");
    assert_eq!(state(&look(&e, &mut c, p, &open(), hgvs(&chr17(at))).await?), "ref");
    Ok(())
}

/// Simulate a finding already stored before chromosome validation. A lookup by its own rsID is
/// withheld and it cannot add a citation to the known site at the same position.
#[tokio::test]
async fn an_unplaced_legacy_fact_is_withheld_and_cannot_supply_a_citation() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = facts("TEST-01", "wgs", &"2".repeat(37));
    let pos = brca1_span() - 200_000;
    let known = trait_fact("ga4gh:VA.synthetic-known", "rs999000096", pos, "G", "0/0");
    doc["facts"] = json!([known]);
    e.seed(&mut c, "carmen", &doc, &[]).await?;
    let p = e.profile("carmen");
    let before = look(&e, &mut c, p, &closed(), rsid("rs999000096")).await?;
    let mut legacy = trait_fact("ga4gh:VA.synthetic-unknown", "rs999000097", pos, "G", "0/1");
    legacy["variants"][0]["chrom"] = json!("chr99");
    sqlx::query(
        "insert into genome_finding (dataset_id, profile_id, fact_id, category, gene, evidence, confidence, \
         call_state, sensitive, adult_onset, src_id, fact) select id, profile_id, $2, 'trait', 'NBR2', \
         'E3', 'low', 'alt', false, false, src_id, $3 from genome_dataset where profile_id = $1",
    )
    .bind(p)
    .bind(legacy["id"].as_str().unwrap_or_default())
    .bind(&legacy)
    .execute(&mut *c)
    .await?;
    let unknown = look(&e, &mut c, p, &closed(), rsid("rs999000097")).await?;
    let after = look(&e, &mut c, p, &closed(), rsid("rs999000096")).await?;
    assert_eq!(unknown["withheld"], "withheld_sensitive", "{unknown}");
    assert_eq!(unknown["calls"], json!([]));
    assert_eq!(unknown["cited_by_findings"], json!([]));
    assert_eq!(state(&before), "ref");
    assert_eq!(after, before);
    Ok(())
}

#[tokio::test]
async fn an_unplaced_region_is_withheld_for_a_minor() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let out = look(
        &e,
        &mut c,
        e.profile("alex"),
        &Gate::new(true, true),
        region("chr99:100-101"),
    )
    .await?;
    assert_eq!(out["withheld"], "withheld_minor", "{out}");
    assert_eq!(out["calls"], json!([]));
    assert!(out.get("records").is_none());
    Ok(())
}

#[tokio::test]
async fn an_unplaced_curated_site_is_rejected_before_storage() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let result = load_ref_sites(&mut c, &[site("rs999000098", "chr99", 100, "A")], "test").await;
    assert!(
        matches!(&result, Err(ownhealth_core::Error::Invalid(msg)) if !msg.contains("chr99")),
        "{result:?}"
    );
    Ok(())
}

#[test]
fn a_signed_chromosome_is_rejected_by_clinvar() {
    assert_eq!(ownhealth_genome::clinvar::contig_rank("+7"), None);
}

// ------------------------------------------------ flank facts and records (#505) ----

/// A made-up single-site trait fact with optional transcript HGVS on `chrom`.
#[allow(clippy::too_many_arguments)]
fn flank_trait_fact(
    chrom: &str,
    gene: &str,
    vrs: &str,
    rsid: &str,
    hgvs_c: Option<&str>,
    pos: i64,
    alt: &str,
) -> Value {
    let mut variant = json!({
        "chrom": chrom,
        "pos": pos,
        "ref": "A",
        "alt": alt,
        "vrs_id": vrs,
        "rsid": rsid,
        "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
    });
    if let Some(h) = hgvs_c {
        variant["hgvs_c"] = json!(h);
    }
    json!({
        "id": ownhealth_genome::fact_id("trait", gene, vrs),
        "category": "trait",
        "gene": gene,
        "variants": [variant],
        "value": {"trait": "synthetic marker", "call": "present"},
        "summary": "A synthetic marker near a withheld gene.",
        "evidence": {"level": "E3", "native": "synthetic"},
        "confidence": {"level": "low", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

/// Case 1 (rsID): a private trait fact inside BRCA1's 100 kb flank must not resolve an uncurated
/// rsID under a closed gate. Genome A (no fact) and Genome B (fact in the flank) return the same
/// whole answer JSON (`rsid_unknown`).
#[tokio::test]
async fn a_flank_fact_does_not_resolve_an_uncurated_rsid() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let pos = span - 50_000;
    assert!(spans_overlapping("chr17", pos, pos).is_empty(), "outside BRCA1");
    assert!(
        !spans_overlapping("chr17", pos - FLANK, pos + FLANK).is_empty(),
        "inside the BRCA1 flank"
    );
    let fact = flank_trait_fact("chr17", "NBR2", "ga4gh:VA.flank-rsid", "rs999000101", None, pos, "G");
    let mut answers = Vec::new();
    for (slug, sample, fp, extra) in [("carmen", "DL-01", "2", vec![]), ("lucia", "DL-02", "1", vec![fact])] {
        let mut doc = facts(sample, "wgs", &fp.repeat(37));
        if let Some(all) = doc["facts"].as_array_mut() {
            all.extend(extra);
        }
        e.seed(&mut c, slug, &doc, &[]).await?;
        answers.push(whole_answer(&e, &mut c, e.profile(slug), &closed(), rsid("rs999000101")).await?);
    }
    assert_eq!(answers[1], answers[0], "flank fact changed the closed rsID answer");
    assert_eq!(
        answers[0].as_ref().err().map(|v| &v["code"]),
        Some(&json!("rsid_unknown"))
    );
    let opened = look(&e, &mut c, e.profile("lucia"), &open(), rsid("rs999000101")).await?;
    assert_eq!(state(&opened), "alt", "{opened}");
    Ok(())
}

/// Case 1 (transcript HGVS): a private trait fact inside BRCA1's 100 kb flank must not resolve
/// transcript HGVS under a closed gate. Genome A and Genome B return the same whole answer JSON
/// (`hgvs_unresolved`).
#[tokio::test]
async fn a_flank_fact_does_not_resolve_transcript_hgvs() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let pos = span - 50_000;
    assert!(spans_overlapping("chr17", pos, pos).is_empty(), "outside BRCA1");
    assert!(
        !spans_overlapping("chr17", pos - FLANK, pos + FLANK).is_empty(),
        "inside the BRCA1 flank"
    );
    let query = "NM_999999.1:c.42A>G";
    let fact = flank_trait_fact(
        "chr17",
        "NBR2",
        "ga4gh:VA.flank-hgvs",
        "rs999000102",
        Some(query),
        pos,
        "G",
    );
    let mut answers = Vec::new();
    for (slug, sample, fp, extra) in [("carmen", "DL-01", "2", vec![]), ("lucia", "DL-02", "1", vec![fact])] {
        let mut doc = facts(sample, "wgs", &fp.repeat(37));
        if let Some(all) = doc["facts"].as_array_mut() {
            all.extend(extra);
        }
        e.seed(&mut c, slug, &doc, &[]).await?;
        answers.push(whole_answer(&e, &mut c, e.profile(slug), &closed(), hgvs(query)).await?);
    }
    assert_eq!(answers[1], answers[0], "flank fact changed the closed HGVS answer");
    assert_eq!(
        answers[0].as_ref().err().map(|v| &v["code"]),
        Some(&json!("hgvs_unresolved"))
    );
    let opened = look(&e, &mut c, e.profile("lucia"), &open(), hgvs(query)).await?;
    assert_eq!(state(&opened), "alt", "{opened}");
    Ok(())
}

/// Case 2 (region and site): a two-base substitution anchored 1 bp before BRCA1's flank reaches
/// into the flank with its second base. Two genomes that differ only at that second base (`CG` vs
/// `CT`) return the same whole answer JSON under a closed gate (only `src` ids are normalised).
#[tokio::test]
async fn a_record_ending_in_the_flank_is_withheld_from_region_answers() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let anchor = span - FLANK - 1;
    assert!(
        spans_overlapping("chr17", anchor - FLANK, anchor + FLANK).is_empty(),
        "anchor is outside the flank"
    );
    assert!(
        !spans_overlapping("chr17", (anchor + 1) - FLANK, (anchor + 1) + FLANK).is_empty(),
        "second base is inside the flank"
    );
    let q = format!("chr17:{}-{}", anchor - 10, anchor);
    let mut region_answers = Vec::new();
    let mut site_answers = Vec::new();
    for (slug, sample, fp, alt) in [("carmen", "DL-01", "2", "CG"), ("lucia", "DL-02", "1", "CT")] {
        let row = VcfRow::new("chr17", anchor, "AA", alt, "0/1");
        seed_wgs(&e, &mut c, slug, sample, fp, &[row], &[]).await?;
        let p = e.profile(slug);
        region_answers.push(whole_answer(&e, &mut c, p, &closed(), region(&q)).await?);
        site_answers.push(whole_answer(&e, &mut c, p, &closed(), hgvs(&chr17(anchor))).await?);
    }
    assert_eq!(
        region_answers[1], region_answers[0],
        "record ending in the flank changed the closed region answer"
    );
    assert_eq!(region_answers[0].as_ref().ok().map(|v| &v["records"]), Some(&json!([])));
    assert_eq!(
        site_answers[1], site_answers[0],
        "record ending in the flank changed the closed site answer"
    );
    let first_site = site_answers[0]
        .as_ref()
        .unwrap_or_else(|err| panic!("unexpected site error: {err}"));
    assert_unknown(first_site, "no_call", "absent", "variant_only_vcf_absence_unknown");
    let open_a = look(&e, &mut c, e.profile("carmen"), &open(), region(&q)).await?;
    let open_b = look(&e, &mut c, e.profile("lucia"), &open(), region(&q)).await?;
    assert_eq!(open_a["records"][0]["alts"], json!(["CG"]), "{open_a}");
    assert_eq!(open_b["records"][0]["alts"], json!(["CT"]), "{open_b}");
    Ok(())
}

/// Carrier-flank variant under the minor gate (10 kb around CFTR): both a fact inside the carrier
/// flank and a two-base substitution ending inside it stay hidden, so two genomes that differ only
/// inside the flank return the same whole answer JSON (only `src` ids are normalised).
#[tokio::test]
async fn a_carrier_flank_fact_and_record_stay_hidden_under_the_minor_gate() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let minor = Gate::new(true, true);
    let carrier_flank = 10_000;
    let cftr = carrier_spans_overlapping("chr7", 117_559_590, 117_559_590)
        .into_iter()
        .find(|s| s.gene == "CFTR")
        .map_or(0, |s| s.start);
    let fact_pos = cftr - 5_000;
    let anchor = cftr - carrier_flank - 1;
    assert!(
        carrier_spans_overlapping("chr7", fact_pos, fact_pos).is_empty()
            && spans_overlapping("chr7", fact_pos - FLANK, fact_pos + FLANK).is_empty(),
        "outside CFTR and every sensitive flank"
    );
    assert!(
        !carrier_spans_overlapping("chr7", fact_pos - carrier_flank, fact_pos + carrier_flank).is_empty(),
        "inside the CFTR carrier flank"
    );
    assert!(
        carrier_spans_overlapping("chr7", anchor - carrier_flank, anchor + carrier_flank).is_empty()
            && spans_overlapping("chr7", anchor - FLANK, anchor + FLANK).is_empty(),
        "anchor is outside every flank"
    );
    let fact = flank_trait_fact(
        "chr7",
        "ASZ1",
        "ga4gh:VA.cftr-flank-rsid",
        "rs999000104",
        None,
        fact_pos,
        "G",
    );
    let q = format!("chr7:{}-{}", anchor - 10, anchor);
    let mut rsid_answers = Vec::new();
    let mut region_answers = Vec::new();
    for (slug, sample, fp, alt, extra) in [
        ("carmen", "DL-01", "2", "CG", vec![]),
        ("lucia", "DL-02", "1", "CT", vec![fact]),
    ] {
        let mut doc = facts(sample, "wgs", &fp.repeat(37));
        if let Some(all) = doc["facts"].as_array_mut() {
            all.extend(extra);
        }
        let raw = vec![(
            "calls_vcf".to_string(),
            write_vcf(
                &format!("{slug}.vcf.gz"),
                &[VcfRow::new("chr7", anchor, "AA", alt, "0/1")],
                "SAMPLE",
            )?,
        )];
        let (doc, att) = synthetic::with_files(&doc, &e.blobs, ownhealth_core::blobs::BlobOwner::Reference, &raw)?;
        e.seed(&mut c, slug, &doc, &att).await?;
        let p = e.profile(slug);
        rsid_answers.push(whole_answer(&e, &mut c, p, &minor, rsid("rs999000104")).await?);
        region_answers.push(whole_answer(&e, &mut c, p, &minor, region(&q)).await?);
    }
    assert_eq!(
        rsid_answers[1], rsid_answers[0],
        "carrier flank fact changed the minor rsID answer"
    );
    assert_eq!(
        rsid_answers[0].as_ref().err().map(|v| &v["code"]),
        Some(&json!("rsid_unknown"))
    );
    assert_eq!(
        region_answers[1], region_answers[0],
        "record ending in the carrier flank changed the minor region answer"
    );
    assert_eq!(region_answers[0].as_ref().ok().map(|v| &v["records"]), Some(&json!([])));
    let open_a = look(&e, &mut c, e.profile("carmen"), &open(), region(&q)).await?;
    let open_b = look(&e, &mut c, e.profile("lucia"), &open(), region(&q)).await?;
    assert_eq!(open_a["records"][0]["alts"], json!(["CG"]), "{open_a}");
    assert_eq!(open_b["records"][0]["alts"], json!(["CT"]), "{open_b}");
    Ok(())
}

/// Control: a fact and a two-base record whose full extents sit just outside the sensitive flank
/// (adult gate) and just outside the carrier flank (minor gate) still answer normally.
#[tokio::test]
async fn facts_and_records_just_outside_the_flank_answer_normally() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let carrier_flank = 10_000;
    let cftr = carrier_spans_overlapping("chr7", 117_559_590, 117_559_590)
        .into_iter()
        .find(|s| s.gene == "CFTR")
        .map_or(0, |s| s.start);
    let brca_fact_pos = span - FLANK - 1;
    let brca_mnv_pos = span - FLANK - 2;
    let cftr_fact_pos = cftr - carrier_flank - 1;
    let cftr_mnv_pos = cftr - carrier_flank - 2;

    let brca_hgvs = "NM_999999.1:c.99A>G";
    let brca_fact = flank_trait_fact(
        "chr17",
        "NBR2",
        "ga4gh:VA.brca-outside",
        "rs999000105",
        Some(brca_hgvs),
        brca_fact_pos,
        "G",
    );
    let cftr_fact = flank_trait_fact(
        "chr7",
        "ASZ1",
        "ga4gh:VA.cftr-outside",
        "rs999000106",
        None,
        cftr_fact_pos,
        "G",
    );
    let brca_fid = brca_fact["id"].as_str().unwrap_or_default().to_string();
    let cftr_fid = cftr_fact["id"].as_str().unwrap_or_default().to_string();

    let mut doc = facts("DL-01", "wgs", &"2".repeat(37));
    if let Some(all) = doc["facts"].as_array_mut() {
        all.push(brca_fact);
        all.push(cftr_fact);
    }
    let rows = [
        VcfRow::new("chr7", cftr_mnv_pos, "AA", "CG", "0/1"),
        VcfRow::new("chr7", cftr_fact_pos, "A", "G", "0/1"),
        VcfRow::new("chr17", brca_mnv_pos, "AA", "CG", "0/1"),
        VcfRow::new("chr17", brca_fact_pos, "A", "G", "0/1"),
    ];
    let raw = vec![("calls_vcf".to_string(), write_vcf("outside.vcf.gz", &rows, "SAMPLE")?)];
    let (doc, att) = synthetic::with_files(&doc, &e.blobs, ownhealth_core::blobs::BlobOwner::Reference, &raw)?;
    e.seed(&mut c, "carmen", &doc, &att).await?;
    let p = e.profile("carmen");

    let by_rsid = look(&e, &mut c, p, &closed(), rsid("rs999000105")).await?;
    assert!(by_rsid["withheld"].is_null(), "{by_rsid}");
    assert_eq!(state(&by_rsid), "alt", "{by_rsid}");
    assert_eq!(
        by_rsid["cited_by_findings"],
        json!([]),
        "a closed lookup names no finding: {by_rsid}"
    );
    let opened = look(&e, &mut c, p, &open(), rsid("rs999000105")).await?;
    assert_eq!(opened["cited_by_findings"], json!([brca_fid]), "{opened}");

    let by_hgvs = look(&e, &mut c, p, &closed(), hgvs(brca_hgvs)).await?;
    assert!(by_hgvs["withheld"].is_null(), "{by_hgvs}");
    assert_eq!(state(&by_hgvs), "alt", "{by_hgvs}");

    let brca_reg = look(
        &e,
        &mut c,
        p,
        &closed(),
        region(&format!("chr17:{}-{}", brca_mnv_pos - 5, brca_mnv_pos)),
    )
    .await?;
    assert_eq!(brca_reg["records"].as_array().map(Vec::len), Some(1), "{brca_reg}");
    assert_eq!(brca_reg["records"][0]["alts"], json!(["CG"]), "{brca_reg}");

    let minor = Gate::new(true, true);
    let cftr_rsid = look(&e, &mut c, p, &minor, rsid("rs999000106")).await?;
    assert!(cftr_rsid["withheld"].is_null(), "{cftr_rsid}");
    assert_eq!(state(&cftr_rsid), "alt", "{cftr_rsid}");
    assert_eq!(
        cftr_rsid["cited_by_findings"],
        json!([]),
        "a closed lookup names no finding: {cftr_rsid}"
    );
    let opened = look(&e, &mut c, p, &open(), rsid("rs999000106")).await?;
    assert_eq!(opened["cited_by_findings"], json!([cftr_fid]), "{opened}");

    let cftr_reg = look(
        &e,
        &mut c,
        p,
        &minor,
        region(&format!("chr7:{}-{}", cftr_mnv_pos - 5, cftr_mnv_pos)),
    )
    .await?;
    assert_eq!(cftr_reg["records"].as_array().map(Vec::len), Some(1), "{cftr_reg}");
    assert_eq!(cftr_reg["records"][0]["alts"], json!(["CG"]), "{cftr_reg}");
    Ok(())
}

/// An uncurated rsID or transcript HGVS placed inside BRCA1 by a normal-tag fact must not turn a
/// failed resolution into `withheld_sensitive`: a genome with the fact and one without return the
/// exact same whole error, while a curated rsID at the same BRCA1 position is still withheld.
#[tokio::test]
async fn an_uncurated_rsid_answers_the_same_with_or_without_a_protected_fact() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let pos = span + 1_000;
    assert!(!spans_overlapping("chr17", pos, pos).is_empty(), "inside BRCA1");
    let uncurated_rsid = "rs999000107";
    let uncurated_hgvs = "NM_999999.1:c.99A>G";
    let curated_rsid = "rs999000108";
    load_ref_sites(&mut c, &[site(curated_rsid, "chr17", i32::try_from(pos)?, "A")], "test").await?;

    let fact = flank_trait_fact(
        "chr17",
        "NBR2",
        "ga4gh:VA.brca1-uncurated",
        uncurated_rsid,
        Some(uncurated_hgvs),
        pos,
        "G",
    );
    let mut uncurated = Vec::new();
    let mut curated = Vec::new();
    for (slug, sample, fp, extra) in [("carmen", "DL-01", "2", vec![]), ("lucia", "DL-02", "1", vec![fact])] {
        let mut doc = facts(sample, "wgs", &fp.repeat(37));
        if let Some(all) = doc["facts"].as_array_mut() {
            all.extend(extra);
        }
        e.seed(&mut c, slug, &doc, &[]).await?;
        let p = e.profile(slug);
        uncurated.push([
            whole_answer(&e, &mut c, p, &closed(), rsid(uncurated_rsid)).await?,
            whole_answer(&e, &mut c, p, &closed(), hgvs(uncurated_hgvs)).await?,
        ]);
        curated.push(whole_answer(&e, &mut c, p, &closed(), rsid(curated_rsid)).await?);
    }
    assert_eq!(
        uncurated[1], uncurated[0],
        "protected fact changed the closed answer for an uncurated identifier"
    );
    assert_eq!(
        uncurated[0][0].as_ref().err().map(|v| &v["code"]),
        Some(&json!("rsid_unknown"))
    );
    assert_eq!(
        uncurated[0][1].as_ref().err().map(|v| &v["code"]),
        Some(&json!("hgvs_unresolved"))
    );
    assert_eq!(curated[1], curated[0]);
    assert_eq!(
        curated[0].as_ref().ok().map(|v| &v["withheld"]),
        Some(&json!("withheld_sensitive"))
    );
    let opened = look(&e, &mut c, e.profile("lucia"), &open(), rsid(uncurated_rsid)).await?;
    assert_eq!(state(&opened), "alt", "{opened}");
    Ok(())
}

/// Under an open gate (`span_reason(gate)` is `None`), an explicit call in the calls VCF answers
/// without opening the gVCF, so a missing gVCF blob does not break direct calls. Under a closed
/// gate, the early cross-file coverage check still reads the gVCF.
#[tokio::test]
async fn an_open_gate_direct_call_does_not_open_a_missing_gvcf() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pos = 94_781_859;
    let query_rsid = "rs999000109";
    load_ref_sites(&mut c, &[site(query_rsid, "chr10", i32::try_from(pos)?, "G")], "test").await?;
    let raw = vec![(
        "calls_vcf".to_string(),
        write_vcf("direct.vcf.gz", &[VcfRow::new("chr10", pos, "G", "A", "0/1")], "SAMPLE")?,
    )];
    seed_raw(&e, &mut c, "carmen", "DL-01", "2", raw).await?;
    let p = e.profile("carmen");
    // Point gvcf_blob / gvcf_tbi_blob at hashes absent from the blob store.
    sqlx::query(
        "update genome_dataset set gvcf_blob = decode(repeat('00', 32), 'hex'), \
         gvcf_tbi_blob = decode(repeat('11', 32), 'hex') where profile_id = $1",
    )
    .bind(p)
    .execute(&mut *c)
    .await?;

    let opened = look(&e, &mut c, p, &open(), rsid(query_rsid)).await?;
    assert_eq!(state(&opened), "alt", "{opened}");
    assert_eq!(opened["calls"][0]["basis"], "vcf", "{opened}");

    let shut = lookup_variant(&mut c, &e.blobs, p, &closed(), &rsid(query_rsid)).await;
    assert!(
        shut.is_err(),
        "closed gate still checks the gVCF early and surfaces the missing blob: {shut:?}"
    );
    Ok(())
}

// ------------------------------------------------ plain input and legacy long lines (#506) ----

/// A legacy dataset whose raw file has a >1 MiB line reaching the queried site answers `not_covered`
/// (never an error) under both a closed gate and an open gate, and region queries succeed too.
#[tokio::test]
async fn a_long_line_reaching_the_query_answers_not_covered_without_error() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let at = span - 200_000;
    let long_call = VcfRow::new("chr17", at, "A", "G", "0/1").id(&"x".repeat(1_100_000));
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    let raw = [
        (
            "calls_vcf".to_string(),
            write_vcf("legacy.vcf.gz", &[long_call], "SAMPLE")?,
        ),
        ("gvcf".to_string(), write_vcf("legacy.g.vcf.gz", &[block], "SAMPLE")?),
    ];
    seed_legacy_raw(&e, &mut c, "carmen", "DL-01", "2", &raw).await?;
    let p = e.profile("carmen");
    assert_eq!(
        answer(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await,
        Ok("not_covered".to_string())
    );
    assert_eq!(
        answer(&e, &mut c, p, &open(), hgvs(&chr17(at))).await,
        Ok("not_covered".to_string())
    );
    let q = format!("chr17:{}-{}", at - 10, at + 10);
    let reg_closed = look(&e, &mut c, p, &closed(), region(&q)).await?;
    assert_eq!(reg_closed["records"], json!([]), "{reg_closed}");
    let reg_open = look(&e, &mut c, p, &open(), region(&q)).await?;
    assert_eq!(reg_open["records"], json!([]), "{reg_open}");
    Ok(())
}

/// Two legacy genomes, carmen's with `lines` and lucia's with only a short SNV at `near`.
async fn seed_long_lines(e: &Env, c: &mut PgConnection, near: i64, lines: &[VcfRow]) -> R {
    let near = VcfRow::new("chr17", near, "C", "T", "0/1");
    let with: Vec<VcfRow> = std::iter::once(near.clone()).chain(lines.iter().cloned()).collect();
    for (slug, sample, fp, calls) in [("carmen", "DL-01", "2", with), ("lucia", "DL-02", "1", vec![near])] {
        let raw = [(
            "calls_vcf".to_string(),
            write_vcf(&format!("{slug}.vcf.gz"), &calls, "SAMPLE")?,
        )];
        seed_legacy_raw(e, c, slug, sample, fp, &raw).await?;
    }
    Ok(())
}

fn tells_unreadable(answer: &Value) -> bool {
    answer["limitations"].to_string().contains("too long to read")
}

/// A region answer cannot list a record on a line over 1 MiB, so it says that it is incomplete.
#[tokio::test]
async fn a_region_with_an_unreadable_record_says_it_is_incomplete() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let at = brca1().0 - 210_000;
    let long = VcfRow::new("chr17", at, "A", "G", "0/1").id(&"x".repeat(1_100_000));
    seed_long_lines(&e, &mut c, at - 5, &[long]).await?;
    let (with, without) = (e.profile("carmen"), e.profile("lucia"));
    let around = format!("chr17:{}-{}", at - 10, at + 10);
    let beside = format!("chr17:{}-{}", at - 10, at - 1);
    for gate in [open(), closed()] {
        let got = look(&e, &mut c, with, &gate, region(&around)).await?;
        assert!(tells_unreadable(&got), "{gate:?}: {got}");
        assert_eq!(got["records"].as_array().map(Vec::len), Some(1), "{gate:?}: {got}");
        for (p, q) in [(without, &around), (with, &beside)] {
            let got = look(&e, &mut c, p, &gate, region(q)).await?;
            assert!(!tells_unreadable(&got), "{gate:?} {q}: {got}");
        }
    }
    Ok(())
}

/// While the gate is closed, a region answer stays silent about an unreadable record that reaches into a
/// withheld gene, and about an unreadable breakend, which may name a mate in one: the whole answer is the
/// one a genome without that line gives.
#[tokio::test]
async fn a_closed_region_does_not_tell_of_an_unreadable_withheld_record() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let span = brca1().0;
    let long = "x".repeat(1_100_000);
    let (del, bnd) = (span - 220_000, span - 210_000);
    let lines = [
        VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-225_000).id(&long),
        VcfRow::new("chr17", bnd, "N", "N]chr13:32340000]", "0/1").id(&long),
    ];
    seed_long_lines(&e, &mut c, span - 230_000, &lines).await?;
    let (with, without) = (e.profile("carmen"), e.profile("lucia"));
    let mut told = Vec::new();
    for (kind, at) in [("deletion", del), ("breakend", bnd)] {
        let q = format!("chr17:{}-{}", at - 10, at + 10);
        let shut = look(&e, &mut c, with, &closed(), region(&q)).await?;
        if shut != look(&e, &mut c, without, &closed(), region(&q)).await? {
            told.push(kind);
        }
    }
    assert!(told.is_empty(), "a closed region answer tells of a withheld {told:?}");
    for at in [del, bnd] {
        let q = format!("chr17:{}-{}", at - 10, at + 10);
        let shown = look(&e, &mut c, with, &open(), region(&q)).await?;
        assert!(tells_unreadable(&shown), "{shown}");
    }
    Ok(())
}

/// An open gate reads the gVCF only when the calls VCF has no answer. A >1 MiB gVCF line that reaches the
/// site still keeps the reference block under it from answering `ref`, as it does under a closed gate.
#[tokio::test]
async fn a_long_gvcf_line_keeps_its_block_from_answering_under_either_gate() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let at = span - 210_000;
    let elsewhere = VcfRow::new("chr17", at + 5_000, "A", "G", "0/1");
    let block = VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100);
    let long = VcfRow::new("chr17", at - 2, "AAAA", "A", "0/1").id(&"x".repeat(1_100_000));
    for (slug, sample, fp, gvcf, want) in [
        ("carmen", "DL-01", "2", vec![block.clone()], "ref"),
        ("lucia", "DL-02", "1", vec![block.clone(), long], "not_covered"),
    ] {
        let raw = [
            (
                "calls_vcf".to_string(),
                write_vcf(&format!("{slug}.vcf.gz"), std::slice::from_ref(&elsewhere), "SAMPLE")?,
            ),
            (
                "gvcf".to_string(),
                write_vcf(&format!("{slug}.g.vcf.gz"), &gvcf, "SAMPLE")?,
            ),
        ];
        seed_legacy_raw(&e, &mut c, slug, sample, fp, &raw).await?;
        let p = e.profile(slug);
        for gate in [open(), closed()] {
            let got = answer(&e, &mut c, p, &gate, hgvs(&chr17(at))).await;
            assert_eq!(got, Ok(want.to_string()), "{slug} {gate:?}");
        }
    }
    Ok(())
}

/// Seeds a dataset of this assay as `seed_legacy_raw` does, from the rows of each file role.
async fn seed_legacy_rows(
    e: &Env,
    c: &mut PgConnection,
    (slug, sample, fp): (&str, &str, &str),
    assay: &str,
    files: &[(&str, Vec<VcfRow>)],
) -> R {
    let mut raw = Vec::new();
    for (role, rows) in files {
        let file = write_vcf(&format!("{slug}.{role}.vcf.gz"), rows, "SAMPLE")?;
        raw.push(((*role).to_string(), file));
    }
    seed_legacy_raw(e, c, slug, sample, fp, &raw).await?;
    sqlx::query("update genome_dataset set assay = $2 where profile_id = $1")
        .bind(e.profile(slug))
        .bind(assay)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// While the gate is closed, a withheld record on a line over 1 MiB answers exactly as the same record on
/// a short line, whichever file holds it: a breakend, and a deletion that reaches into BRCA1. Neither ever
/// lets the 0/0 call or the reference block at the site read ref.
#[tokio::test]
async fn a_closed_site_does_not_tell_a_long_withheld_record_from_a_short_one() -> R {
    let span = brca1().0;
    let (bnd, del) = (span - 150_000, span - 140_000);
    let withheld = |id: &str| {
        vec![
            VcfRow::new("chr17", bnd, "N", "N]chr13:32340000]", "0/1").id(id),
            VcfRow::new("chr17", del, "N", "<DEL>", "0/1").svlen(-145_000).id(id),
        ]
    };
    let plain = [bnd, del].map(|at| VcfRow::new("chr17", at, "A", "G", "0/0")).to_vec();
    let blocks = [bnd, del]
        .map(|at| VcfRow::new("chr17", at - 100, "N", "<NON_REF>", "0/0").block_end(at + 100))
        .to_vec();
    let elsewhere = vec![VcfRow::new("chr17", span - 160_000, "C", "T", "0/1")];
    let unknown = ["not_covered", "gvcf_block", "no_reference_block"];
    let absent = ["no_call", "absent", "variant_only_vcf_absence_unknown"];
    let probed = ["no_call", "chip_sites", "probed_not_called"];
    let not_probed = ["not_on_array", "chip_sites", "not_probed"];
    let cases = [
        ("calls", "wgs", "calls_vcf", vec![], absent),
        ("calls, gVCF block", "wgs", "calls_vcf", vec![("gvcf", blocks)], unknown),
        (
            "gVCF, 0/0 call",
            "wgs",
            "gvcf",
            vec![("calls_vcf", plain.clone())],
            unknown,
        ),
        ("chip calls", "chip", "calls_vcf", vec![("chip_sites", plain)], probed),
        (
            "chip sites",
            "chip",
            "chip_sites",
            vec![("calls_vcf", elsewhere)],
            not_probed,
        ),
    ];
    let long = "x".repeat(1_100_000);
    let mut told = Vec::new();
    for (case, assay, role, others, [call_state, basis, reason]) in cases {
        let e = env().await?;
        let mut c = e.conn().await?;
        for (who, id) in [
            (("carmen", "DL-01", "2"), long.as_str()),
            (("lucia", "DL-02", "1"), "."),
        ] {
            let mut files = others.clone();
            files.push((role, withheld(id)));
            seed_legacy_rows(&e, &mut c, who, assay, &files).await?;
        }
        for (kind, at) in [("breakend", bnd), ("deletion", del)] {
            let mut answers = Vec::new();
            for slug in ["carmen", "lucia"] {
                let got = whole_answer(&e, &mut c, e.profile(slug), &closed(), hgvs(&chr17(at))).await?;
                answers.push(got.map_err(|x| anyhow::anyhow!("{case}, {kind}: {x}"))?);
            }
            assert_unknown(&answers[1], call_state, basis, reason);
            if answers[0] != answers[1] {
                told.push(format!("{case}, {kind}: {}", state(&answers[0])));
            }
        }
    }
    assert!(
        told.is_empty(),
        "a long withheld record answers unlike a short one: {told:?}"
    );
    Ok(())
}

/// A long line that the gate cannot clear, or does not withhold, never lets its site read ref or unprobed:
/// a deletion whose length is too long to read, before BRCA1 (withheld, it may reach the gene) and past the
/// last sensitive gene of chr17 (not withheld), and an SNV in a chip's site list.
#[tokio::test]
async fn a_long_line_keeps_its_own_site_unknown_whether_or_not_it_is_withheld() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let before = brca1().0 - 150_000;
    let last = spans_overlapping("chr17", 1, i64::MAX).iter().map(|s| s.end).max();
    let past = last.unwrap_or(0) + FLANK + 10_000;
    let endless = format!("SVLEN=-{}\t", "9".repeat((1 << 20) + 10));
    for (slug, sample, fp, at) in [("carmen", "DL-01", "2", before), ("lucia", "DL-02", "1", past)] {
        let del = VcfRow::new("chr17", at, "N", "<DEL>", "0/1").svlen(-5);
        let block = VcfRow::new("chr17", at - 1_000, "N", "<NON_REF>", "0/0").block_end(at + 1_000);
        let calls = edited_vcf("c.vcf.gz", &[del], |l| l.replace("SVLEN=-5\t", &endless))?;
        let raw = [
            ("calls_vcf".to_string(), calls),
            ("gvcf".to_string(), write_vcf("g.vcf.gz", &[block], "SAMPLE")?),
        ];
        seed_legacy_raw(&e, &mut c, slug, sample, fp, &raw).await?;
        for gate in [closed(), open()] {
            for (pos, want) in [(at - 500, "ref"), (at, "not_covered")] {
                let got = answer(&e, &mut c, e.profile(slug), &gate, hgvs(&chr17(pos))).await;
                assert_eq!(got, Ok(want.to_string()), "{slug} {gate:?} {pos}");
            }
        }
    }
    let probe = VcfRow::new("chr17", before, "A", "G", "0/0").id(&"x".repeat(1_100_000));
    let files = [
        ("calls_vcf", vec![VcfRow::new("chr17", before - 5_000, "C", "T", "0/1")]),
        ("chip_sites", vec![probe]),
    ];
    seed_legacy_rows(&e, &mut c, ("sam", "DL-03", "0"), "chip", &files).await?;
    for gate in [closed(), open()] {
        let got = answer(&e, &mut c, e.profile("sam"), &gate, hgvs(&chr17(before))).await;
        assert_eq!(got, Ok("not_covered".to_string()), "chip sites {gate:?}");
    }
    Ok(())
}

/// Control: a plain well-formed VCF with symbolic, breakend and spanning-deletion (`*`) ALTs still
/// imports and answers.
#[tokio::test]
async fn plain_vcf_with_symbolic_and_breakend_alts_imports_and_answers() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (span, _) = brca1();
    let snv_pos = span - 200_000;
    let star_c_pos = span - 195_000;
    let star_ta_pos = span - 194_000;
    let del_pos = span - 190_000;
    let dup_pos = span - 180_000;
    let bnd_pos = span - 170_000;
    let ref_pos = span - 210_000;
    let calls = [
        VcfRow::new("chr17", snv_pos, "A", "G", "0/1"),
        VcfRow::new("chr17", star_c_pos, "T", "C,*", "0/1"),
        VcfRow::new("chr17", star_ta_pos, "T", "TA,*", "0/1"),
        VcfRow::new("chr17", del_pos, "N", "<DEL>", "0/1").svlen(-500),
        VcfRow::new("chr17", dup_pos, "N", "<DUP:TANDEM>", "0/1").block_end(dup_pos + 400),
        VcfRow::new("chr17", bnd_pos, "N", "N]chr17:43100000]", "0/1"),
    ];
    let gvcf = [VcfRow::new("chr17", ref_pos - 50, "N", "<NON_REF>", "0/0").block_end(ref_pos + 50)];
    assert_eq!(
        try_seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &gvcf).await?,
        Ok(())
    );
    let p = e.profile("carmen");
    assert_eq!(
        answer(&e, &mut c, p, &closed(), hgvs(&chr17(snv_pos))).await,
        Ok("alt".to_string())
    );
    assert_eq!(
        answer(&e, &mut c, p, &open(), hgvs(&chr17(star_c_pos))).await,
        Ok("alt".to_string())
    );
    assert_eq!(
        answer(&e, &mut c, p, &open(), hgvs(&chr17(star_ta_pos))).await,
        Ok("alt".to_string())
    );
    assert_eq!(
        answer(&e, &mut c, p, &closed(), hgvs(&chr17(ref_pos))).await,
        Ok("ref".to_string())
    );
    let reg = format!("chr17:{}-{}", bnd_pos - 5, bnd_pos + 5);
    assert_eq!(
        look(&e, &mut c, p, &closed(), region(&reg)).await?["records"],
        json!([])
    );
    assert_eq!(
        look(&e, &mut c, p, &open(), region(&reg)).await?["records"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    Ok(())
}

// ------------------------------------------------ an INFO/END short of the REF bases (#546) ----

/// A deletion written out in full that reaches the flank before BRCA1, and a site it covers outside that
/// flank. An index window of 16 kb ends between the two, so an index that places the deletion by an END at
/// its POS does not return it for the site. Returns (POS, site, last REF base, REF).
fn long_ref_deletion() -> (i64, i64, i64, String) {
    let flank = brca1_span() - ownhealth_genome::lookup::FLANK_BP;
    let window = (flank - 200) / 16_384 * 16_384;
    let (pos, at, last) = (window - 50, window + 50, flank + 10);
    let bases = usize::try_from(last - pos).unwrap_or(0);
    (pos, at, last, format!("G{}", "A".repeat(bases)))
}

async fn extents_of(c: &mut PgConnection, p: Uuid) -> anyhow::Result<Vec<(String, i64, i64)>> {
    Ok(sqlx::query_as(
        "select x.chrom, x.pos, x.reach from genome_record_extent x join genome_dataset d on d.id = x.dataset_id \
         where d.profile_id = $1 order by x.chrom, x.pos",
    )
    .bind(p)
    .fetch_all(&mut *c)
    .await?)
}

/// A withheld record covers a site from every base of its REF, whatever its INFO/END says: a reference
/// block over the site does not answer ref in its place.
#[tokio::test]
async fn a_withheld_record_with_a_short_end_keeps_its_last_ref_bases_unknown() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (pos, at, last, bases) = long_ref_deletion();
    let deletion = VcfRow::new("chr17", pos, &bases, "G", "0/1").block_end(pos);
    let block = VcfRow::new("chr17", at - 10, "N", "<NON_REF>", "0/0").block_end(at + 10);
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &[deletion], &[block]).await?;
    let p = e.profile("carmen");
    let shut = look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
    assert_unknown(&shut, "not_covered", "gvcf_block", "no_reference_block");
    assert_eq!(extents_of(&mut c, p).await?, [("chr17".to_string(), pos, last)]);
    // Nothing is withheld under an open gate: the block answers.
    let opened = look(&e, &mut c, p, &open(), hgvs(&chr17(at))).await?;
    assert_eq!(state(&opened), "ref", "{opened}");
    Ok(())
}

/// Migration 1901 has every scanned dataset scanned once more and keeps the extents it has until then.
#[tokio::test]
async fn a_dataset_scanned_before_the_short_ends_is_scanned_again() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (pos, at, last, bases) = long_ref_deletion();
    let calls = [
        VcfRow::new("chr3", 5_000_000, "N", "<DEL>", "0/1").svlen(-2_000_000),
        VcfRow::new("chr17", pos, &bases, "G", "0/1").block_end(pos),
    ];
    let block = VcfRow::new("chr17", at - 10, "N", "<NON_REF>", "0/0").block_end(at + 10);
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &[block]).await?;
    let p = e.profile("carmen");
    // As the earlier scan left it: marked as scanned, without the record whose END is short.
    sqlx::query(
        "delete from genome_record_extent where chrom = 'chr17' and dataset_id in \
         (select id from genome_dataset where profile_id = $1)",
    )
    .bind(p)
    .execute(&mut *c)
    .await?;
    let kept = ("chr3".to_string(), 5_000_000, 7_000_000);
    assert!(scanned_at(&mut c, p).await?.is_some());
    assert_eq!(extents_of(&mut c, p).await?, std::slice::from_ref(&kept));

    sqlx::raw_sql(include_str!("../../../../migrations/1901_genome_extent_rescan.sql"))
        .execute(&mut *c)
        .await?;
    assert_eq!(scanned_at(&mut c, p).await?, None);
    assert_eq!(extents_of(&mut c, p).await?, std::slice::from_ref(&kept));
    // The look-back finds the record in the meantime.
    let before = look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
    assert_unknown(&before, "not_covered", "gvcf_block", "no_reference_block");

    let done = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((done.scanned, done.failed), (1, 0));
    assert!(scanned_at(&mut c, p).await?.is_some());
    assert_eq!(extents_of(&mut c, p).await?, [("chr17".to_string(), pos, last), kept]);
    let after = look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
    assert_unknown(&after, "not_covered", "gvcf_block", "no_reference_block");
    Ok(())
}

/// An app of the version before that finishes its scan while the database is upgraded sets the scan time again,
/// without the record whose END is short (#565). Its scan does not count: lookups still look back, and the
/// startup backfill scans the dataset once more.
#[tokio::test]
async fn a_scan_the_old_app_finished_during_the_upgrade_is_done_again() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let (pos, at, last, bases) = long_ref_deletion();
    let calls = [VcfRow::new("chr17", pos, &bases, "G", "0/1").block_end(pos)];
    let block = VcfRow::new("chr17", at - 10, "N", "<NON_REF>", "0/0").block_end(at + 10);
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &[block]).await?;
    let p = e.profile("carmen");
    // a dataset this version imported is scanned: nothing to do at startup
    let none = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((none.scanned, none.failed), (0, 0));
    unscan(&mut c, p).await?;
    sqlx::query(
        "update genome_dataset set extents_scanned_at = now(), extents_scan_version = null where profile_id = $1",
    )
    .bind(p)
    .execute(&mut *c)
    .await?;
    let before = look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
    assert_unknown(&before, "not_covered", "gvcf_block", "no_reference_block");

    let done = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((done.scanned, done.failed), (1, 0));
    assert_eq!(extents_of(&mut c, p).await?, [("chr17".to_string(), pos, last)]);
    let after = look(&e, &mut c, p, &closed(), hgvs(&chr17(at))).await?;
    assert_unknown(&after, "not_covered", "gvcf_block", "no_reference_block");
    let again = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((again.scanned, again.failed), (0, 0));
    Ok(())
}

/// The same, read by the startup scan alone.
#[tokio::test]
async fn the_startup_scan_does_not_trust_a_scan_without_a_version() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let calls = [VcfRow::new("chr3", 5_000_000, "N", "<DEL>", "0/1").svlen(-2_000_000)];
    seed_wgs(&e, &mut c, "carmen", "DL-01", "2", &calls, &[]).await?;
    let p = e.profile("carmen");
    sqlx::query("update genome_dataset set extents_scan_version = null where profile_id = $1")
        .bind(p)
        .execute(&mut *c)
        .await?;
    let done = ownhealth_genome::ingest::backfill_record_extents(&e.db.pool, &e.blobs).await?;
    assert_eq!((done.scanned, done.failed), (1, 0));
    Ok(())
}

// ------------------------------------------------ findings over open and withheld sites (#471) ----

const NOT_NAMED: &str = "a lookup names no finding";

/// A made-up variant of a finding, het unless it says otherwise.
fn cited(chrom: &str, pos: i64, reference: &str, alt: &str, rs: &str, clinvar: i64) -> Value {
    json!({
        "chrom": chrom, "pos": pos, "ref": reference, "alt": alt, "rsid": rs,
        "vrs_id": format!("ga4gh:VA.{rs}"), "clinvar_variation_id": clinvar,
        "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
    })
}

/// A made-up trait finding over `variants`, with evidence that speaks of all its sites.
fn sites_fact(gene: &str, key: &str, native: &str, variants: &[&Value]) -> Value {
    json!({
        "id": ownhealth_genome::fact_id("trait", gene, key),
        "category": "trait",
        "gene": gene,
        "variants": variants,
        "value": {"trait": "synthetic marker", "call": "present"},
        "summary": "A synthetic marker.",
        "evidence": {"level": "E3", "native": native, "clinvar_stars": 2},
        "confidence": {"level": "low", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

fn with_facts(sample: &str, fp: char, extra: Vec<Value>) -> Value {
    let mut doc = facts(sample, "wgs", &fp.to_string().repeat(37));
    if let Some(all) = doc["facts"].as_array_mut() {
        all.extend(extra);
    }
    doc
}

/// Three genomes with the same open site. Carmen's finding cites it alone; Lucia's and Sam's cite a withheld
/// site too, Lucia's under Carmen's id and Sam's as a rule of its own, with another gene and evidence. Every
/// closed answer about the open site is the same, whole, by rsID and by HGVS, and names no finding.
#[tokio::test]
async fn a_finding_over_an_open_and_a_withheld_site_answers_as_the_open_site_alone() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pos = brca1().0 - FLANK - 1;
    let transcript = "NM_999999.1:c.471A>G";
    let mut outside = cited("chr17", pos, "A", "G", "rs999000471", 999_471);
    outside["hgvs_c"] = json!(transcript);
    let apoe = cited("chr19", 44_908_684, "T", "C", "rs429358", 999_472);
    let alone = sites_fact("NBR2", "ga4gh:VA.rs999000471", "synthetic", &[&outside]);
    let same_id = sites_fact("NBR2", "ga4gh:VA.rs999000471", "synthetic", &[&apoe, &outside]);
    let rule = sites_fact("NBR1", "rule", "two sites, one withheld", &[&outside, &apoe]);
    let mut answers = Vec::new();
    for (slug, sample, fp, fact) in [
        ("carmen", "DL-01", '2', &alone),
        ("lucia", "DL-02", '1', &same_id),
        ("sam", "DL-03", '0', &rule),
    ] {
        e.seed(&mut c, slug, &with_facts(sample, fp, vec![fact.clone()]), &[])
            .await?;
        let p = e.profile(slug);
        let mut mine = Vec::new();
        for q in [rsid("rs999000471"), hgvs(transcript), rsid("rs429358")] {
            mine.push(whole_answer(&e, &mut c, p, &closed(), q).await?);
        }
        answers.push(mine);

        // With the gate open, the finding is named, with its gene and evidence, at each site it cites.
        let cites = fact["variants"].as_array().map_or(0, Vec::len);
        for (q, on_file) in [("rs999000471", true), ("rs429358", cites == 2)] {
            let opened = whole_answer(&e, &mut c, p, &open(), rsid(q)).await?;
            let Ok(opened) = &opened else {
                assert!(!on_file, "{slug} {q}: {opened:?}");
                continue;
            };
            assert!(on_file, "{slug} {q}: {opened}");
            assert_eq!(state(opened), "alt", "{slug} {q}: {opened}");
            assert_eq!(opened["cited_by_findings"], json!([fact["id"]]), "{slug} {q}: {opened}");
            assert_eq!(opened["variant"]["gene"], fact["gene"], "{slug} {q}: {opened}");
            assert_eq!(opened["annotations"]["clinvar"]["stars"], 2, "{slug} {q}: {opened}");
            assert!(!opened["limitations"].to_string().contains(NOT_NAMED), "{opened}");
        }
    }
    assert_eq!(answers[1], answers[0], "the withheld site changed a closed answer");
    assert_eq!(
        answers[2], answers[0],
        "the finding's own labels changed a closed answer"
    );
    for by in &answers[0][..2] {
        let out = by.as_ref().map_err(|err| anyhow::anyhow!("{err}"))?;
        assert_eq!(state(out), "alt", "{out}");
        assert_eq!(out["calls"][0]["basis"], "facts_file", "{out}");
        assert_eq!(out["cited_by_findings"], json!([]), "{out}");
        assert_eq!(
            out["annotations"]["clinvar"],
            json!({"variation_id": 999_471, "stars": null, "native": null}),
            "{out}"
        );
        assert!(out["limitations"].to_string().contains(NOT_NAMED), "{out}");
    }
    assert_eq!(
        answers[0][2].as_ref().err().map(|v| &v["code"]),
        Some(&json!("rsid_unknown"))
    );
    Ok(())
}

/// A curated rsID with a calls VCF: the call comes from the file, and the finding adds neither its gene nor
/// its id. A genome without the finding answers the same but for the ClinVar record the finding cites.
#[tokio::test]
async fn a_curated_open_site_answers_the_same_whatever_else_its_finding_cites() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let pos = brca1().0 - FLANK - 1;
    let curated = RefSite {
        alts: vec!["G".into()],
        gene: Some("CURATED1".into()),
        ..site("rs999000473", "chr17", i32::try_from(pos)?, "A")
    };
    load_ref_sites(&mut c, &[curated], "test").await?;
    let outside = cited("chr17", pos, "A", "G", "rs999000473", 999_473);
    let apoe = cited("chr19", 44_908_684, "T", "C", "rs429358", 999_472);
    let alone = sites_fact("NBR2", "ga4gh:VA.rs999000473", "synthetic", &[&outside]);
    let both = sites_fact("NBR1", "rule", "two sites, one withheld", &[&apoe, &outside]);
    let raw = vec![(
        "calls_vcf".to_string(),
        write_vcf("open.vcf.gz", &[VcfRow::new("chr17", pos, "A", "G", "0/1")], "SAMPLE")?,
    )];
    let mut answers = Vec::new();
    for (slug, sample, fp, extra) in [
        ("carmen", "DL-01", '2', vec![alone]),
        ("lucia", "DL-02", '1', vec![both]),
        ("sam", "DL-03", '0', vec![]),
    ] {
        let doc = with_facts(sample, fp, extra);
        let (doc, att) = synthetic::with_files(&doc, &e.blobs, ownhealth_core::blobs::BlobOwner::Reference, &raw)?;
        e.seed(&mut c, slug, &doc, &att).await?;
        let mut out = look(&e, &mut c, e.profile(slug), &closed(), rsid("rs999000473")).await?;
        strip_src(&mut out);
        answers.push(out);
    }
    assert_eq!(answers[1], answers[0], "the withheld site changed a closed answer");
    assert_eq!(answers[0]["calls"][0]["basis"], "vcf", "{}", answers[0]);
    assert_eq!(answers[0]["variant"]["gene"], "CURATED1", "{}", answers[0]);
    assert_eq!(answers[2]["annotations"], json!({}), "{}", answers[2]);
    for (k, v) in answers[2].as_object().into_iter().flatten() {
        if !["annotations", "variant"].contains(&k.as_str()) {
            assert_eq!(&answers[0][k], v, "{k}");
        }
    }
    Ok(())
}

/// The importer takes a drug-response finding that cites a site in a withheld gene. Its open site answers the
/// same as that of one that does not, and names neither.
#[tokio::test]
async fn a_drug_response_finding_that_cites_a_withheld_site_answers_like_one_that_does_not() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let site = cited("chr10", 94_781_859, "G", "A", "rs4244285", 999_474);
    let apoe = cited("chr19", 44_908_684, "T", "C", "rs429358", 999_472);
    let mut answers = Vec::new();
    for (slug, sample, fp, variants) in [
        ("carmen", "DL-01", '2', json!([site.clone()])),
        ("lucia", "DL-02", '1', json!([apoe, site])),
    ] {
        let mut doc = with_facts(sample, fp, vec![]);
        for f in doc["facts"].as_array_mut().into_iter().flatten() {
            if f["gene"] == "CYP2C19" {
                f["variants"] = variants.clone();
            }
        }
        e.seed(&mut c, slug, &doc, &[]).await?;
        answers.push(whole_answer(&e, &mut c, e.profile(slug), &closed(), rsid("rs4244285")).await?);
    }
    assert_eq!(answers[1], answers[0], "the withheld site changed a closed answer");
    let out = answers[0].as_ref().map_err(|err| anyhow::anyhow!("{err}"))?;
    assert_eq!(state(out), "alt", "{out}");
    assert_eq!(out["cited_by_findings"], json!([]), "{out}");
    assert!(out["variant"]["gene"].is_null(), "{out}");
    let id = ownhealth_genome::fact_id("pgx", "CYP2C19", "CYP2C19");
    let opened = look(&e, &mut c, e.profile("lucia"), &open(), rsid("rs4244285")).await?;
    assert_eq!(opened["cited_by_findings"], json!([id]), "{opened}");
    Ok(())
}

/// The minor gate, with the sensitive switch on: a finding that also cites a carrier-panel gene answers for
/// its open site as one that cites the open site alone.
#[tokio::test]
async fn a_minor_reads_the_open_site_of_a_finding_that_also_cites_a_carrier_gene() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let minor = Gate::new(true, true);
    let cftr = carrier_spans_overlapping("chr7", 117_559_590, 117_559_590)
        .into_iter()
        .find(|s| s.gene == "CFTR")
        .map_or(0, |s| s.start);
    let outside = cited("chr7", cftr - 10_001, "A", "G", "rs999000475", 999_475);
    let inside = cited("chr7", 117_559_590, "A", "G", "rs999000476", 999_476);
    let alone = sites_fact("ASZ1", "ga4gh:VA.rs999000475", "synthetic", &[&outside]);
    let both = sites_fact("ASZ1", "rule", "two sites, one withheld", &[&inside, &outside]);
    let mut answers = Vec::new();
    for (slug, sample, fp, fact) in [("carmen", "DL-01", '2', alone), ("lucia", "DL-02", '1', both)] {
        e.seed(&mut c, slug, &with_facts(sample, fp, vec![fact]), &[]).await?;
        answers.push(whole_answer(&e, &mut c, e.profile(slug), &minor, rsid("rs999000475")).await?);
    }
    assert_eq!(answers[1], answers[0], "the withheld site changed a minor's answer");
    let out = answers[0].as_ref().map_err(|err| anyhow::anyhow!("{err}"))?;
    assert_eq!(state(out), "alt", "{out}");
    Ok(())
}

/// Every closed answer carries the same note, whether the site or region is open or withheld and whether or
/// not a finding cites it. No open answer does.
#[tokio::test]
async fn every_closed_answer_says_that_findings_are_not_named() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let p = e.profile("alex");
    for q in [
        rsid("rs4244285"),
        rsid("rs3918290"),
        hgvs("NC_000019.10:g.44908684T>C"),
        region("chr10:94781000-94782000"),
        region("chr19:44905000-44910000"),
    ] {
        let shut = look(&e, &mut c, p, &closed(), q).await?;
        assert!(shut["limitations"].to_string().contains(NOT_NAMED), "{shut}");
        let opened = look(&e, &mut c, p, &open(), q).await?;
        assert!(!opened["limitations"].to_string().contains(NOT_NAMED), "{opened}");
    }
    Ok(())
}

/// A closed lookup of a site that was read gives no coverage, and says nowhere that the site was not covered.
#[tokio::test]
async fn a_closed_lookup_without_coverage_does_not_call_the_site_uncovered() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    e.alex_genome(&mut c).await?;
    let out = look(&e, &mut c, e.profile("alex"), &closed(), rsid("rs4244285")).await?;
    assert_eq!(state(&out), "alt", "{out}");
    assert!(out["coverage"].is_null() && out["variant"]["gene"].is_null(), "{out}");
    let text = out.to_string();
    for word in ["not_covered", "not covered", "not_assessed", "not_on_array"] {
        assert!(!text.contains(word), "{word} in {text}");
    }
    Ok(())
}
