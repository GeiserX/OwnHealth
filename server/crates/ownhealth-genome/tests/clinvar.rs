//! The ClinVar diff (genomics.md 9) against two synthetic mini releases written as files: the first
//! run compares with the facts, the second with the first run's snapshot. All data is synthetic.

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use common::{Env, R, env};
use noodles::bgzf;
use ownhealth_genome::clinvar::{
    self, Before, FactAlleles, VcfAlleles, alerts, carried_records, event_kind, is_sf_gene, summary,
};
use ownhealth_genome::sensitive::{acmg_sf_genes, carrier_spans_overlapping, sensitive_gene_at, sensitive_genes};
use ownhealth_genome::synthetic::{self, VcfRow, write_vcf};
use ownhealth_genome::{FindingsQuery, Gate, list_findings};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

/// (chrom, pos, VariationID, REF, ALT, CLNSIG, CLNREVSTAT, gene)
type Cv<'a> = (&'a str, i64, i64, &'a str, &'a str, &'a str, &'a str, &'a str);

const EXPERT: &str = "reviewed_by_expert_panel";
const SINGLE: &str = "criteria_provided,_single_submitter";
const MULTI: &str = "criteria_provided,_multiple_submitters,_no_conflicts";
const NONE: &str = "no_assertion_criteria_provided";

// Alex's carried sites (synthetic.rs alex_facts) plus three this test adds to his calls VCF.
const CFTR: (&str, i64, &str, &str) = ("7", 117559590, "ATCT", "A"); // an indel, VariationID 7105
const MTHFR: (&str, i64, &str, &str) = ("1", 11796321, "G", "A");
const LCT: (&str, i64, &str, &str) = ("2", 135851076, "G", "A");
const CYP2C19: (&str, i64, &str, &str) = ("10", 94781859, "G", "A");
const BRCA2: (&str, i64, &str, &str) = ("13", 32338000, "A", "G");
const MULTI_POS: i64 = 5_000_000; // chr11, REF GT, ALT G,GTT, GT 1/2
const DPYD_REF: (&str, i64, &str, &str) = ("1", 97450058, "C", "T"); // Alex is ref here
const NO_CALL: (&str, i64, &str, &str) = ("3", 1_000_500, "A", "G"); // Alex's calls VCF has ./. here

fn cv<'a>(site: (&'a str, i64, &'a str, &'a str), vid: i64, sig: &'a str, rev: &'a str, gene: &'a str) -> Cv<'a> {
    (site.0, site.1, vid, site.2, site.3, sig, rev, gene)
}

/// Release one (2026-10-05): what the facts already say, plus a planted LP at MTHFR.
fn release_one() -> Vec<Cv<'static>> {
    vec![
        cv(MTHFR, 900030, "Likely_pathogenic", SINGLE, "MTHFR"),
        cv(DPYD_REF, 900040, "Pathogenic", MULTI, "DPYD"),
        cv(LCT, 900020, "Benign", MULTI, "LCT"),
        ("11", MULTI_POS, 900001, "GT", "G", "Benign", SINGLE, "SYNTH1"),
        (
            "11",
            MULTI_POS,
            900002,
            "G",
            "GT",
            "Uncertain_significance",
            SINGLE,
            "SYNTH1",
        ),
        cv(BRCA2, 900010, "Uncertain_significance", SINGLE, "BRCA2"),
        cv(CYP2C19, 12348, "drug_response", EXPERT, "CYP2C19"),
        cv(CFTR, 7105, "Pathogenic", EXPERT, "CFTR"),
        cv(NO_CALL, 900050, "Pathogenic", MULTI, "SYNTH3"),
    ]
}

/// Release two (2026-10-12): one change of every kind.
fn release_two() -> Vec<Cv<'static>> {
    vec![
        cv(MTHFR, 900030, "Likely_pathogenic", MULTI, "MTHFR"), // stars 1 -> 2: silent
        cv(DPYD_REF, 900040, "Pathogenic", MULTI, "DPYD"),
        cv(LCT, 900020, "Likely_pathogenic", SINGLE, "LCT"), // upgrade, 1 star: alert
        ("11", MULTI_POS, 900001, "GT", "G", "Benign", SINGLE, "SYNTH1"),
        ("11", MULTI_POS, 900002, "G", "GT", "Likely_pathogenic", NONE, "SYNTH1"), // upgrade, 0 stars
        cv(BRCA2, 900010, "Likely_benign", SINGLE, "BRCA2"),                       // SF gene: alert
        cv(CYP2C19, 12348, "drug_response", EXPERT, "CYP2C19"),
        cv(CFTR, 7105, "Uncertain_significance", SINGLE, "CFTR"), // downgrade of a shown P: alert
        cv(NO_CALL, 900050, "Likely_pathogenic", EXPERT, "SYNTH3"), // not covered: nothing
    ]
}

fn rank(chrom: &str) -> u8 {
    clinvar::contig_rank(chrom).unwrap_or(99)
}

/// A ClinVar-shaped GRCh38 VCF, sorted as ClinVar sorts it; bgzipped when `bgzip`.
fn write_release(dir: &Path, name: &str, date: &str, rows: &[Cv<'_>], bgzip: bool) -> anyhow::Result<PathBuf> {
    let mut rows = rows.to_vec();
    rows.sort_by_key(|r| (rank(r.0), r.1, r.2));
    let mut text = format!(
        "##fileformat=VCFv4.1\n##fileDate={date}\n##source=ClinVar (synthetic test release)\n\
         #CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n"
    );
    for (chrom, pos, vid, r, a, sig, rev, gene) in rows {
        text.push_str(&format!(
            "{chrom}\t{pos}\t{vid}\t{r}\t{a}\t.\t.\tALLELEID={vid};CLNREVSTAT={rev};CLNSIG={sig};GENEINFO={gene}:1\n"
        ));
    }
    let path = dir.join(name);
    if bgzip {
        let mut w = bgzf::io::Writer::new(std::fs::File::create(&path)?);
        w.write_all(text.as_bytes())?;
        w.finish()?;
    } else {
        std::fs::write(&path, text)?;
    }
    synthetic::publish(&path)?;
    Ok(path)
}

/// Alex's calls VCF as synthetic.rs builds it, plus a BRCA2 site and a multiallelic site.
fn alex_calls() -> Vec<VcfRow> {
    let mut rows = Vec::new();
    for fact in synthetic::alex_facts()["facts"].as_array().into_iter().flatten() {
        for v in fact.get("variants").and_then(Value::as_array).into_iter().flatten() {
            if v["genotype"]["call_state"] == "alt" {
                let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
                rows.push(VcfRow::new(
                    &s("chrom"),
                    v["pos"].as_i64().unwrap_or_default(),
                    &s("ref"),
                    &s("alt"),
                    "0/1",
                ));
            }
        }
    }
    rows.push(VcfRow::new("chr13", BRCA2.1, BRCA2.2, BRCA2.3, "0/1"));
    rows.push(VcfRow::new("chr11", MULTI_POS, "GT", "G,GTT", "1/2"));
    rows.push(VcfRow::new("chr3", NO_CALL.1, NO_CALL.2, NO_CALL.3, "./."));
    rows
}

async fn seed_alex(e: &Env, c: &mut PgConnection) -> anyhow::Result<()> {
    let raw = vec![(
        "calls_vcf".to_string(),
        write_vcf("AR-01.vcf.gz", &alex_calls(), "AR-01")?,
    )];
    let (facts, att) = synthetic::with_files(
        &synthetic::alex_facts(),
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    e.seed(c, "alex", &facts, &att).await?;
    Ok(())
}

/// Sam's chip: an LCT call and a DPYD site the array does not probe.
fn sam_chip() -> Value {
    let mut doc = synthetic::sam_facts();
    doc["assay"] = json!({"build": "GRCh38", "type": "chip", "platform": "synthetic array v1"});
    let site = |(chrom, pos, r, a): (&str, i64, &str, &str), state: &str, gt: &str| {
        json!({"chrom": format!("chr{chrom}"), "pos": pos, "ref": r, "alt": a,
               "vrs_id": synthetic::vrs_id(&format!("chr{chrom}"), pos, r, a),
               "genotype": {"call_state": state, "gt": gt}})
    };
    let lct = site(LCT, "alt", "0/1");
    let dpyd = site(DPYD_REF, "not_on_array", "./.");
    doc["facts"] = json!([
        {"id": ownhealth_genome::fact_id("trait", "LCT", lct["vrs_id"].as_str().unwrap_or_default()),
         "category": "trait", "gene": "LCT", "variants": [lct],
         "value": {"trait": "lactase persistence", "call": "likely"},
         "summary": "LCT -13910 C/T: lactase persistence likely.",
         "evidence": {"level": "E2", "native": "replicated association"},
         "confidence": {"level": "medium", "basis": "array call"}, "sensitivity": {"level": "normal"}},
        {"id": ownhealth_genome::fact_id("trait", "DPYD", dpyd["vrs_id"].as_str().unwrap_or_default()),
         "category": "trait", "gene": "DPYD", "variants": [dpyd],
         "value": {"trait": "synthetic marker", "call": "unknown"},
         "summary": "Not on this array.",
         "evidence": {"level": "E3", "native": "synthetic"},
         "confidence": {"level": "low", "basis": "not probed"}, "sensitivity": {"level": "normal"}},
    ]);
    doc
}

async fn seed_family(e: &Env, c: &mut PgConnection) -> anyhow::Result<()> {
    seed_alex(e, c).await?;
    e.seed(c, "lucia", &synthetic::lucia_facts(), &[]).await?;
    e.seed(c, "sam", &sam_chip(), &[]).await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct Ev {
    slug: String,
    variation_id: i64,
    kind: String,
    alerted: bool,
    release_from: Option<String>,
    release_to: String,
}

async fn events(c: &mut PgConnection) -> anyhow::Result<Vec<Ev>> {
    Ok(sqlx::query_as(
        "select p.slug, e.variation_id, e.kind, e.alerted, e.release_from, e.release_to from genome_event e \
         join profile p on p.id = e.profile_id order by p.slug, e.release_to, e.variation_id",
    )
    .fetch_all(c)
    .await?)
}

fn ev(slug: &str, vid: i64, kind: &str, alerted: bool, from: &str, to: &str) -> Ev {
    Ev {
        slug: slug.into(),
        variation_id: vid,
        kind: kind.into(),
        alerted,
        release_from: Some(from.into()),
        release_to: to.into(),
    }
}

async fn alerts_of(c: &mut PgConnection, profile: Uuid) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select payload from review_item where kind = 'genome_reinterpretation' and profile_id = $1 \
         order by payload->>'event_id'",
    )
    .bind(profile)
    .fetch_all(c)
    .await?)
}

/// The review items of one event kind, found through genome_event: the item itself does not say.
async fn alert_for(c: &mut PgConnection, profile: Uuid, kind: &str) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select r.payload from review_item r join genome_event g on g.id = r.ref_id \
         where r.kind = 'genome_reinterpretation' and r.profile_id = $1 and g.kind = $2 order by g.release_to",
    )
    .bind(profile)
    .bind(kind)
    .fetch_all(c)
    .await?)
}

/// A review payload names no gene, VariationID, class or the way the class moved: the reader's gate
/// decides that at read time.
fn names_nothing(item: &Value, words: &[&str]) {
    for key in ["gene", "variation_id", "from", "to", "event"] {
        assert!(item.get(key).is_none(), "{key} in {item}");
    }
    let text = item.to_string();
    for w in words.iter().copied().chain(clinvar::EVENT_KINDS) {
        assert!(!text.contains(w), "{w} in {text}");
    }
}

fn date(s: &str) -> chrono::NaiveDate {
    s.parse().unwrap_or_default()
}

#[tokio::test]
async fn two_releases_fire_exactly_on_the_three_alert_classes() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_family(&e, &mut c).await?;
    let one = write_release(
        e.dir.path(),
        "clinvar_20261005.vcf.gz",
        "20261005",
        &release_one(),
        true,
    )?;
    let two = write_release(
        e.dir.path(),
        "clinvar_20261012.vcf",
        "2026-10-12",
        &release_two(),
        false,
    )?;

    // First run: the facts are the baseline. Only the planted MTHFR LP (1 star, no fact) is new.
    let r1 = clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    assert_eq!(r1.release.to_string(), "2026-10-05");
    assert_eq!(r1.datasets.len(), 3);
    assert!(r1.datasets.iter().all(|d| d.skipped.is_none()), "{r1:?}");
    assert_eq!(
        events(&mut c).await?,
        vec![ev("alex", 900030, "upgraded_to_plp", true, "2026-09-28", "2026-10-05")]
    );
    let alex = e.profile("alex");
    let planted = alerts_of(&mut c, alex).await?;
    assert_eq!(planted.len(), 1);
    // The review item names nothing: the gene and classes come from the gated events route.
    assert_eq!(planted[0]["withheld"], false);
    assert_eq!(planted[0]["summary"], "A result you carry changed in ClinVar.");
    assert_eq!(planted[0]["summary_en"], planted[0]["summary"]);
    assert_eq!(
        planted[0]["summary_es"],
        "Ha cambiado en ClinVar un resultado que tienes."
    );
    names_nothing(&planted[0], &["MTHFR", "900030"]);

    // The snapshot holds exactly the carried records: the indel, both alleles of the multiallelic
    // site, and nothing at the ref site (Alex), the no-call site (Alex, 900050) or the not_on_array
    // site (Sam's chip).
    let snap: Vec<(String, i64)> = sqlx::query_as(
        "select p.slug, c.variation_id from clinvar_carried c join genome_dataset d on d.id = c.dataset_id \
         join profile p on p.id = d.profile_id order by 1, 2",
    )
    .fetch_all(&mut *c)
    .await?;
    let want: Vec<(String, i64)> = [
        ("alex", 7105),
        ("alex", 12348),
        ("alex", 900001),
        ("alex", 900002),
        ("alex", 900010),
        ("alex", 900020),
        ("alex", 900030),
        ("lucia", 7105),
        ("sam", 900020),
    ]
    .iter()
    .map(|(s, v)| (s.to_string(), *v))
    .collect();
    assert_eq!(snap, want);

    // Second run: diffed against the snapshot.
    let r2 = clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert!(r2.datasets.iter().all(|d| d.skipped.is_none()), "{r2:?}");
    let (a, b) = ("2026-10-05", "2026-10-12");
    assert_eq!(
        events(&mut c).await?,
        vec![
            ev("alex", 900030, "upgraded_to_plp", true, "2026-09-28", a),
            ev("alex", 7105, "downgraded_from_plp", true, a, b),
            ev("alex", 900002, "upgraded_to_plp", false, a, b), // 0 stars: an event, no alert
            ev("alex", 900010, "vus_resolved", true, a, b),     // ACMG SF gene
            ev("alex", 900020, "upgraded_to_plp", true, a, b),
            ev("alex", 900030, "stars_changed", false, a, b),
            ev("lucia", 7105, "downgraded_from_plp", false, a, b), // a minor's carrier fact is not shown
            ev("sam", 900020, "upgraded_to_plp", true, a, b),
        ]
    );

    let items = alerts_of(&mut c, alex).await?;
    assert_eq!(items.len(), 4);
    let sf = alert_for(&mut c, alex, "vus_resolved").await?;
    assert_eq!(sf.len(), 1);
    assert_eq!(sf[0]["withheld"], true);
    assert_eq!(sf[0]["summary"], "A withheld result changed in ClinVar.");
    assert_eq!(sf[0]["summary_en"], sf[0]["summary"]);
    assert_eq!(
        sf[0]["summary_es"],
        "Ha cambiado en ClinVar un resultado que está oculto."
    );
    let text = sf[0].to_string();
    assert!(!text.contains("BRCA2") && !text.contains("900010"), "{text}");
    let down = alert_for(&mut c, alex, "downgraded_from_plp").await?;
    names_nothing(&down[0], &["CFTR", "7105"]);
    for item in &items {
        names_nothing(item, &["MTHFR", "LCT", "BRCA2", "CFTR"]);
    }
    // The item's reasons are as neutral as its payload.
    let reasons: Vec<Vec<String>> =
        sqlx::query_scalar("select reasons from review_item where kind = 'genome_reinterpretation'")
            .fetch_all(&mut *c)
            .await?;
    assert_eq!(reasons.len(), 5, "{reasons:?}");
    // Lucia's guardians were not shown the class that went down, so nobody has an alert of it, now or later.
    let raised: Vec<(String, i64, String, String)> = sqlx::query_as(
        "select p.slug, e.variation_id, e.kind, e.release_to from review_item r join genome_event e on e.id = r.ref_id \
         join profile p on p.id = r.profile_id where r.kind = 'genome_reinterpretation' order by 1, 4, 2",
    )
    .fetch_all(&mut *c)
    .await?;
    let raised: Vec<_> = raised
        .iter()
        .map(|(who, vid, kind, to)| (who.as_str(), *vid, kind.as_str(), to.as_str()))
        .collect();
    assert_eq!(
        raised,
        [
            ("alex", 900030, "upgraded_to_plp", a),
            ("alex", 7105, "downgraded_from_plp", b),
            ("alex", 900010, "vus_resolved", b),
            ("alex", 900020, "upgraded_to_plp", b),
            ("sam", 900020, "upgraded_to_plp", b),
        ]
    );
    assert!(reasons.iter().all(|r| r == &["clinvar_change"]), "{reasons:?}");

    let sam = alerts_of(&mut c, e.profile("sam")).await?;
    assert_eq!(sam.len(), 1);
    assert_eq!(sam[0]["unconfirmed"], true);
    assert!(
        sam[0]["summary"]
            .as_str()
            .is_some_and(|s| s.ends_with("It comes from a chip and is unconfirmed: worth a clinical test.")),
        "{}",
        sam[0]
    );
    assert!(
        sam[0]["summary_es"]
            .as_str()
            .is_some_and(|s| s.ends_with("merece una prueba clínica."))
    );
    assert_eq!(sam[0]["summary_en"], sam[0]["summary"]);
    assert!(alerts_of(&mut c, e.profile("lucia")).await?.is_empty());

    // get_genome_findings' clinvar_now: the CFTR finding now reads what release two says.
    let mut found = list_findings(&mut c, alex, &Gate::new(false, false), &FindingsQuery::default()).await?;
    clinvar::attach_now(&mut c, alex, date(b), &Gate::new(false, false), &mut found).await?;
    let cftr_of = |found: &Value| {
        found["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|f| f["gene"] == "CFTR")
            .cloned()
            .unwrap_or_default()
    };
    // Only our own class vocabulary reaches an agent, never the release's free text.
    assert_eq!(
        cftr_of(&found)["clinvar_now"],
        json!({"class": "vus", "stars": 1, "release": b})
    );
    // A carried record ClinVar files under a sensitive gene stays behind the reader's gate, as its
    // event does, even when the finding citing it is not sensitive.
    sqlx::query("update clinvar_carried set gene = 'BRCA2' where variation_id = 7105")
        .execute(&mut *c)
        .await?;
    for (include_sensitive, shown) in [(false, false), (true, true)] {
        let gate = Gate::new(include_sensitive, false);
        let mut found = list_findings(&mut c, alex, &gate, &FindingsQuery::default()).await?;
        clinvar::attach_now(&mut c, alex, date(b), &gate, &mut found).await?;
        assert_eq!(cftr_of(&found).get("clinvar_now").is_some(), shown, "{found}");
    }
    sqlx::query("update clinvar_carried set gene = 'CFTR' where variation_id = 7105")
        .execute(&mut *c)
        .await?;
    // An as_of before the release compared knows nothing of it.
    let mut past = list_findings(&mut c, alex, &Gate::new(false, false), &FindingsQuery::default()).await?;
    clinvar::attach_now(&mut c, alex, date("2026-10-11"), &Gate::new(false, false), &mut past).await?;
    assert!(!past.to_string().contains("clinvar_now"), "{past}");
    // A retracted genome file's snapshot no longer feeds clinvar_now, as it feeds no event.
    sqlx::query(
        "update document set status = 'retracted' where id in (select document_id from genome_dataset where profile_id = $1)",
    )
    .bind(alex)
    .execute(&mut *c)
    .await?;
    assert!(clinvar::now_by_variation(&mut c, alex, date(b)).await?.is_empty());
    sqlx::query(
        "update document set status = 'active' where id in (select document_id from genome_dataset where profile_id = $1)",
    )
    .bind(alex)
    .execute(&mut *c)
    .await?;

    // The same release again, or an older one, compares nothing.
    let again = clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert!(
        again.datasets.iter().all(|d| d.skipped == Some("already_compared")),
        "{again:?}"
    );
    let older = clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    assert!(older.datasets.iter().all(|d| d.skipped == Some("already_compared")));
    assert_eq!(events(&mut c).await?.len(), 8);
    Ok(())
}

#[tokio::test]
async fn an_sf_gene_is_named_once_the_sensitive_switch_is_on() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    sqlx::query("update profile set genome_sensitive_ui = true where id = $1")
        .bind(e.profile("alex"))
        .execute(&mut *c)
        .await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    let sf = alert_for(&mut c, e.profile("alex"), "vus_resolved").await?;
    assert_eq!(sf[0]["withheld"], false);
    // Even with the switch on the item names nothing: the switch can be turned off later, and the
    // reviewer may be a caregiver without read:genome.
    names_nothing(&sf[0], &["BRCA2", "900010"]);
    Ok(())
}

#[test]
fn the_named_sentence_reads_well_for_every_class() {
    let vus = Before {
        class: "vus",
        stars: Some(1),
    };
    let plp = Before {
        class: "plp",
        stars: Some(3),
    };
    fn named(old: Option<&Before>, new_class: &str, lang: &str) -> String {
        summary(
            &clinvar::EventText {
                gene: Some("BRCA2"),
                old,
                new_class,
                new_stars: 1,
                withheld: false,
                unconfirmed: false,
                not_in_previous_release: false,
            },
            lang,
        )
    }
    assert_eq!(
        named(Some(&vus), "blb", "en"),
        "ClinVar's classification of a variant you carry in BRCA2 is now: benign or likely benign (1 star). \
         Before: uncertain significance (1 star)."
    );
    assert_eq!(
        named(Some(&plp), "vus", "es"),
        "La clasificación en ClinVar de una variante que tienes en BRCA2 es ahora: significado incierto \
         (1 estrella). Antes: patogénica o probablemente patogénica (3 estrellas)."
    );
    assert_eq!(
        named(Some(&plp), "conflicting", "en"),
        "ClinVar's classification of a variant you carry in BRCA2 is now: conflicting classifications \
         (1 star). Before: pathogenic or likely pathogenic (3 stars)."
    );
    let plp_one = Before {
        class: "plp",
        stars: Some(1),
    };
    assert_eq!(
        named(Some(&plp_one), "plp", "en"),
        "ClinVar changed its classification of a variant you carry in BRCA2 within the same group. It is \
         now: pathogenic or likely pathogenic (1 star)."
    );
    assert_eq!(
        named(Some(&plp_one), "plp", "es"),
        "ClinVar ha cambiado su clasificación de una variante que tienes en BRCA2 dentro del mismo grupo. \
         Es ahora: patogénica o probablemente patogénica (1 estrella)."
    );
    assert_eq!(
        named(None, "plp", "es"),
        "La clasificación en ClinVar de una variante que tienes en BRCA2 es ahora: patogénica o probablemente \
         patogénica (1 estrella). Antes: sin informar en tu archivo genómico."
    );
}

/// Alex's calls VCF replaced by one in text order (chrM first, then chr1, chr10...), as some producers
/// sort: stored as a blob of its own and named by the dataset, since a store that seals refuses a file
/// changed in place.
async fn unsort_alex_calls(e: &Env, c: &mut PgConnection) -> anyhow::Result<()> {
    let mut text = "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tAR-01\n".to_string();
    text.push_str("chrM\t100\t.\tA\tG\t50\tPASS\t.\tGT\t1/1\n");
    for r in alex_calls() {
        text.push_str(&format!(
            "{}\t{}\t.\t{}\t{}\t50\tPASS\t.\tGT\t{}\n",
            r.chrom, r.pos, r.reference, r.alt, r.gt
        ));
    }
    let sha = e.blobs.put_bytes(
        ownhealth_core::blobs::BlobOwner::Profile(e.profile("alex")),
        text.as_bytes(),
    )?;
    sqlx::query("update genome_dataset set vcf_blob = decode($1, 'hex') where profile_id = $2 and status = 'current'")
        .bind(&sha)
        .bind(e.profile("alex"))
        .execute(&mut *c)
        .await?;
    Ok(())
}

#[tokio::test]
async fn one_unreadable_calls_vcf_does_not_stop_the_other_datasets() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_family(&e, &mut c).await?;
    unsort_alex_calls(&e, &mut c).await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    let r1 = clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    let alex = r1.datasets.iter().find(|d| d.profile == "alex").cloned();
    let alex = alex.ok_or_else(|| anyhow::anyhow!("no alex in {r1:?}"))?;
    assert_eq!(alex.skipped, Some("unreadable"), "{r1:?}");
    assert!(
        alex.error.as_deref().is_some_and(|m| m.contains("not sorted")),
        "{alex:?}"
    );
    assert_eq!(r1.datasets.len(), 3);
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    // Nothing partial for Alex; Sam, compared after him, still gets his LCT alert.
    assert_eq!(
        events(&mut c).await?,
        vec![
            ev("lucia", 7105, "downgraded_from_plp", false, "2026-10-05", "2026-10-12"),
            ev("sam", 900020, "upgraded_to_plp", true, "2026-10-05", "2026-10-12"),
        ]
    );
    let n: i64 = sqlx::query_scalar(
        "select count(*) from clinvar_carried c join genome_dataset d on d.id = c.dataset_id where d.profile_id = $1",
    )
    .bind(e.profile("alex"))
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(n, 0);
    Ok(())
}

/// Alex's calls VCF as an install from before the keys stored it, in the plain layout: a read for his
/// profile hashes such a file once before it serves it. The diff opens it off the async runtime, so a
/// large VCF never holds up the requests that runtime serves while it is hashed.
#[tokio::test]
async fn a_legacy_plain_calls_vcf_is_checked_off_the_runtime() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_family(&e, &mut c).await?;
    // a sample name of its own, so no other test hashes the same bytes
    let raw = write_vcf(
        "AR-01.vcf.gz",
        &alex_calls(),
        &format!("AR-01-{}", Uuid::new_v4().simple()),
    )?;
    let sha = e
        .blobs
        .put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &raw.data)?;
    sqlx::query("update genome_dataset set vcf_blob = decode($1, 'hex') where profile_id = $2 and status = 'current'")
        .bind(&sha)
        .bind(e.profile("alex"))
        .execute(&mut *c)
        .await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let r = clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    assert!(r.datasets.iter().all(|d| d.error.is_none()), "{r:?}");
    let on = ownhealth_core::blobs::plain_hashed_on(&sha);
    assert!(!on.is_empty(), "the legacy VCF was never checked");
    let here = std::thread::current().name().map(str::to_string);
    assert!(
        on.iter().all(|t| Some(t) != here.as_ref()),
        "hashed on the runtime's own thread: {on:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_broken_release_stops_the_run_and_blames_no_genome() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_family(&e, &mut c).await?;
    // A release whose last record is out of order, after a chrM record past every allele the family
    // carries: each dataset stops reading before it, so only a full pass over the release sees it.
    let path = write_release(e.dir.path(), "broken.vcf", "20261005", &release_one(), false)?;
    let mut f = std::fs::OpenOptions::new().append(true).open(&path)?;
    f.write_all(b"MT\t16000\t2\tA\tG\t.\t.\tCLNREVSTAT=no_assertion_provided;CLNSIG=Benign\n")?;
    f.write_all(b"1\t1\t1\tA\tG\t.\t.\tCLNREVSTAT=no_assertion_provided;CLNSIG=Benign\n")?;
    drop(f);
    let r = clinvar::diff_release(&e.db.pool, &e.blobs, &path).await;
    let err = match r {
        Ok(report) => anyhow::bail!("a broken release was accepted: {report:?}"),
        Err(err) => err.to_string(),
    };
    assert!(err.contains("broken.vcf") && err.contains("not sorted"), "{err}");
    assert!(events(&mut c).await?.is_empty());
    let n: i64 = sqlx::query_scalar("select count(*) from clinvar_carried")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(n, 0, "no dataset may take a broken release as its snapshot");
    Ok(())
}

#[tokio::test]
async fn one_change_alerts_once_when_a_profile_has_two_current_datasets() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    // Alex also has a chip (another sample, so both datasets stay current) that carries LCT.
    let mut chip = sam_chip();
    chip["subject"] = synthetic::alex_facts()["subject"].clone();
    chip["subject"]["sample_id"] = json!("AR-CHIP");
    e.seed(&mut c, "alex", &chip, &[]).await?;
    let current: i64 =
        sqlx::query_scalar("select count(*) from genome_dataset where profile_id = $1 and status = 'current'")
            .bind(e.profile("alex"))
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(current, 2);
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    // Two LCT events, one per dataset, and one review item: the WGS one, which is confirmed.
    let lct: Vec<Ev> = events(&mut c)
        .await?
        .into_iter()
        .filter(|x| x.variation_id == 900020)
        .collect();
    assert_eq!(lct.len(), 2, "{lct:?}");
    let items = alert_for(&mut c, e.profile("alex"), "upgraded_to_plp").await?;
    let lct_items: Vec<&Value> = items.iter().filter(|p| p["release_to"] == "2026-10-12").collect();
    assert_eq!(lct_items.len(), 1, "{items:?}");
    assert_eq!(lct_items[0]["unconfirmed"], false);
    Ok(())
}

/// Sam's chip filed as Alex's second sample: it carries LCT.
fn alex_chip() -> Value {
    let mut chip = sam_chip();
    chip["subject"] = synthetic::alex_facts()["subject"].clone();
    chip["subject"]["sample_id"] = json!("AR-CHIP");
    chip
}

/// (status, unconfirmed, event's assay) of every LCT item of Alex that release two raised.
async fn lct_items(c: &mut PgConnection, alex: Uuid) -> anyhow::Result<Vec<(String, bool, String)>> {
    Ok(sqlx::query_as(
        "select r.status, (r.payload->>'unconfirmed')::boolean, d.assay from review_item r \
         join genome_event g on g.id = r.ref_id join genome_dataset d on d.id = g.dataset_id \
         where r.kind = 'genome_reinterpretation' and r.profile_id = $1 and g.variation_id = 900020 \
         and g.release_to = '2026-10-12' order by r.created_at",
    )
    .bind(alex)
    .fetch_all(c)
    .await?)
}

/// A dismissed alert stays dismissed: a dataset imported later that sees the same change in the same
/// release raises nothing new. Only when the alert's own genome file is retracted does the other
/// dataset raise it again.
#[tokio::test]
async fn a_dismissed_alert_is_not_raised_again_by_a_later_dataset() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let alex = e.profile("alex");
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    sqlx::query(
        "update review_item set status = 'dismissed', decided_at = now() where kind = 'genome_reinterpretation' \
         and profile_id = $1",
    )
    .bind(alex)
    .execute(&mut *c)
    .await?;
    e.seed(&mut c, "alex", &alex_chip(), &[]).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert_eq!(
        lct_items(&mut c, alex).await?,
        vec![("dismissed".to_string(), false, "wgs".to_string())]
    );
    // The WGS file is retracted (its open items would be dismissed), then a new chip sees the change:
    // the retracted file's dismissed alert no longer stands for it.
    sqlx::query(
        "update document set status = 'retracted' where id in \
         (select document_id from genome_dataset where profile_id = $1 and assay = 'wgs')",
    )
    .bind(alex)
    .execute(&mut *c)
    .await?;
    let mut chip2 = alex_chip();
    chip2["subject"]["sample_id"] = json!("AR-CHIP-2");
    e.seed(&mut c, "alex", &chip2, &[]).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    let items = lct_items(&mut c, alex).await?;
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[1], ("open".to_string(), true, "chip".to_string()));
    Ok(())
}

/// A chip compared before a genome file of the same person: when the genome file later sees the same
/// change in the same release, the chip's open alert becomes the confirmed one, without the chip
/// wording, instead of staying unconfirmed beside a skipped confirmation.
#[tokio::test]
async fn a_later_genome_file_confirms_an_open_chip_alert() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &alex_chip(), &[]).await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert_eq!(
        lct_items(&mut c, alex).await?,
        vec![("open".to_string(), true, "chip".to_string())]
    );
    seed_alex(&e, &mut c).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert_eq!(
        lct_items(&mut c, alex).await?,
        vec![("open".to_string(), false, "wgs".to_string())]
    );
    let item: (Value, Option<Uuid>) = sqlx::query_as(
        "select r.payload, r.document_id from review_item r join genome_event g on g.id = r.ref_id \
         where r.profile_id = $1 and g.variation_id = 900020 and g.release_to = '2026-10-12'",
    )
    .bind(alex)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(item.0["summary"], "A result you carry changed in ClinVar.");
    assert_eq!(item.0["summary_es"], "Ha cambiado en ClinVar un resultado que tienes.");
    let wgs_doc: Option<Uuid> =
        sqlx::query_scalar("select document_id from genome_dataset where profile_id = $1 and assay = 'wgs'")
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(item.1, wgs_doc, "a retraction of the genome file must reach the item");
    Ok(())
}

/// A finding the person withdrew supplies no carried allele to a facts-only comparison: a later ClinVar
/// change at its site stores no event and raises no alert (genomics.md 9; `withdrawal.rs`).
#[tokio::test]
async fn a_withdrawn_chip_finding_is_not_compared() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let chip = alex_chip();
    e.seed(&mut c, "alex", &chip, &[]).await?;
    let lct = chip["facts"][0]["id"].as_str().unwrap_or_default().to_string();
    ownhealth_genome::withdrawal::withdraw(&mut c, alex, &lct, "a lab artefact", None).await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    let lct_events: i64 =
        sqlx::query_scalar("select count(*) from genome_event where profile_id = $1 and variation_id = 900020")
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(lct_events, 0);
    assert_eq!(lct_items(&mut c, alex).await?, vec![]);
    Ok(())
}

/// LCT events of Alex filed against `release_to`.
async fn lct_events_to(c: &mut PgConnection, alex: Uuid, release_to: &str) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "select kind from genome_event where profile_id = $1 and variation_id = 900020 \
         and release_to = $2 order by kind",
    )
    .bind(alex)
    .bind(release_to)
    .fetch_all(c)
    .await?)
}

/// Withdraw the chip's LCT finding, compare `middle`, restore it, compare `last`.
async fn withdraw_across(e: &Env, c: &mut PgConnection, alex: Uuid, middle: &[Cv<'_>], last: &[Cv<'_>]) -> R {
    let chip = alex_chip();
    let lct = chip["facts"][0]["id"].as_str().unwrap_or_default().to_string();
    let out = ownhealth_genome::withdrawal::withdraw(&mut *c, alex, &lct, "a lab artefact", None).await?;
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_default();
    let two = write_release(e.dir.path(), "two.vcf", "20261012", middle, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    ownhealth_genome::withdrawal::restore(&mut *c, alex, &lct, wid, None).await?;
    let three = write_release(e.dir.path(), "three.vcf", "20261019", last, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &three).await?;
    Ok(())
}

/// A finding withdrawn and then restored on a facts-only chip keeps its place in the ClinVar
/// baseline: a release that did not change its record raises no event or alert after the restore.
#[tokio::test]
async fn a_restored_finding_keeps_its_clinvar_baseline() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &alex_chip(), &[]).await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    withdraw_across(&e, &mut c, alex, &release_two(), &release_two()).await?;
    assert_eq!(lct_events_to(&mut c, alex, "2026-10-12").await?, Vec::<String>::new());
    assert_eq!(lct_events_to(&mut c, alex, "2026-10-19").await?, Vec::<String>::new());
    let items: i64 = sqlx::query_scalar(
        "select count(*) from review_item r join genome_event g on g.id = r.ref_id \
         where r.profile_id = $1 and g.variation_id = 900020 and g.release_to > '2026-10-05'",
    )
    .bind(alex)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(items, 0);
    Ok(())
}

/// A ClinVar change made while the finding was withdrawn is told after the restore, against the
/// baseline from before the withdrawal.
#[tokio::test]
async fn a_change_made_while_withdrawn_is_told_after_the_restore() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &alex_chip(), &[]).await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    withdraw_across(&e, &mut c, alex, &release_two(), &release_two()).await?;
    assert_eq!(lct_events_to(&mut c, alex, "2026-10-12").await?, Vec::<String>::new());
    assert_eq!(
        lct_events_to(&mut c, alex, "2026-10-19").await?,
        vec!["upgraded_to_plp".to_string()]
    );
    Ok(())
}

/// Alex's CFTR carrier finding: a P/LP finding his calls VCF carries, ClinVar record 7105.
async fn cftr_fact(c: &mut PgConnection, alex: Uuid) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar(
        "select fact_id from genome_finding where profile_id = $1 and gene = 'CFTR' and status = 'current' limit 1",
    )
    .bind(alex)
    .fetch_one(c)
    .await?)
}

/// A P/LP finding withdrawn before the dataset's first ClinVar comparison keeps the genome file as its
/// baseline: a downgrade made while it was withdrawn is told after the restore, as the first comparison
/// would have told it.
#[tokio::test]
async fn a_finding_withdrawn_before_the_first_comparison_keeps_the_imported_baseline() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let alex = e.profile("alex");
    let cftr = cftr_fact(&mut c, alex).await?;
    let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &cftr, "a lab artefact", None).await?;
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_default();
    // The first comparison: CFTR's record went from Pathogenic (the genome file) to a VUS.
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    ownhealth_genome::withdrawal::restore(&mut c, alex, &cftr, wid, None).await?;
    let three = write_release(e.dir.path(), "three.vcf", "20261019", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &three).await?;
    let kinds: Vec<(String, Option<String>)> = sqlx::query_as(
        "select kind, release_from from genome_event where profile_id = $1 and variation_id = 7105 order by release_to",
    )
    .bind(alex)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        kinds,
        vec![("downgraded_from_plp".to_string(), Some("2026-09-28".to_string()))]
    );
    Ok(())
}

/// A frozen comparison baseline for a withdrawn finding must not become `clinvar_now` for a newer
/// release: after restore, `clinvar_now` reports the newer release's own classification (not the
/// earlier Pathogenic baseline labelled with the newer date), while the next comparison still
/// diffs against the frozen pre-withdrawal baseline.
#[tokio::test]
async fn a_frozen_baseline_does_not_become_clinvar_now_for_a_newer_release() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let alex = e.profile("alex");
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    let cftr = cftr_fact(&mut c, alex).await?;
    let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &cftr, "a lab artefact", None).await?;
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_default();
    // Release 2 changes CFTR (7105) from Pathogenic (3*) to Uncertain_significance (1*) while withdrawn.
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    ownhealth_genome::withdrawal::restore(&mut c, alex, &cftr, wid, None).await?;

    // Immediately after restore, `clinvar_now` for 2026-10-12 must reflect release 2's VUS (1*),
    // never release 1's frozen Pathogenic (3*) stamped with 2026-10-12.
    let now = clinvar::now_by_variation(&mut c, alex, date("2026-10-12")).await?;
    let (cftr_now, _) = now
        .get(&7105)
        .ok_or_else(|| anyhow::anyhow!("missing clinvar_now for 7105"))?;
    assert_eq!(
        cftr_now,
        &json!({"class": "vus", "stars": 1, "release": "2026-10-12"}),
        "clinvar_now must describe the stated release, not the frozen earlier baseline"
    );

    // The next comparison still diffs against the frozen Pathogenic baseline and reports the downgrade.
    let three = write_release(e.dir.path(), "three.vcf", "20261019", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &three).await?;
    let kinds: Vec<String> = sqlx::query_scalar(
        "select kind from genome_event where profile_id = $1 and variation_id = 7105 \
         and release_to = '2026-10-19' order by kind",
    )
    .bind(alex)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(kinds, vec!["downgraded_from_plp".to_string()]);
    Ok(())
}

/// If an intervening release omits a variation while its only naming finding is withdrawn, the
/// pre-withdrawal comparison baseline must survive: after restore, an unchanged P/LP record must
/// not raise a false `upgraded_to_plp` event or alert.
#[tokio::test]
async fn a_withdrawn_baseline_survives_a_release_that_omits_the_record() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let alex = e.profile("alex");
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;

    let cftr = cftr_fact(&mut c, alex).await?;
    let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &cftr, "a lab artefact", None).await?;
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_default();

    // Release 2 omits CFTR (7105) completely while the finding is withdrawn.
    let without_cftr: Vec<Cv<'_>> = release_one().into_iter().filter(|r| r.2 != 7105).collect();
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &without_cftr, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    ownhealth_genome::withdrawal::restore(&mut c, alex, &cftr, wid, None).await?;

    // Because release 2 omitted 7105, `clinvar_now` for 2026-10-12 has no entry for 7105.
    let now = clinvar::now_by_variation(&mut c, alex, date("2026-10-12")).await?;
    assert!(
        !now.contains_key(&7105),
        "omitted record must remain unavailable in clinvar_now until refreshed"
    );

    // Release 3 carries 7105 again with the exact same Pathogenic (3*) classification as release 1.
    let three = write_release(e.dir.path(), "three.vcf", "20261019", &release_one(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &three).await?;
    let kinds: Vec<String> = sqlx::query_scalar(
        "select kind from genome_event where profile_id = $1 and variation_id = 7105 \
         and release_to = '2026-10-19' order by kind",
    )
    .bind(alex)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        kinds,
        Vec::<String>::new(),
        "unchanged P/LP record after restore must not raise a false upgraded_to_plp"
    );
    let items: i64 = sqlx::query_scalar(
        "select count(*) from review_item r join genome_event g on g.id = r.ref_id \
         where r.profile_id = $1 and g.variation_id = 7105 and g.release_to = '2026-10-19'",
    )
    .bind(alex)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(items, 0);
    Ok(())
}

/// A legacy siteless `clinvar_carried` row (from before migration 1899) survives an omitting
/// release when the dataset has a withdrawn allele-only finding: after restore, the returning
/// unchanged P/LP record raises no false `upgraded_to_plp` or new-assertion event.
#[tokio::test]
async fn a_legacy_siteless_carried_row_survives_omission_with_withdrawn_allele_only_finding() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let chip = alex_chip();
    assert!(chip["facts"][0]["variants"][0].get("clinvar_variation_id").is_none());
    e.seed(&mut c, "alex", &chip, &[]).await?;

    let lct_plp = vec![cv(LCT, 900020, "Pathogenic", EXPERT, "LCT")];
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &lct_plp, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;

    // that app had no waiting class per finding either
    sqlx::query("delete from clinvar_finding_state")
        .execute(&mut *c)
        .await?;
    // Simulate a pre-1899 legacy clinvar_carried row without stored coordinates or alleles.
    sqlx::query(
        "update clinvar_carried set chrom = null, pos = null, ref_allele = null, alt_allele = null \
         where variation_id = 900020",
    )
    .execute(&mut *c)
    .await?;

    let lct = chip["facts"][0]["id"].as_str().unwrap_or_default().to_string();
    let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &lct, "a lab artefact", None).await?;
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_default();

    // Release 2 omits 900020 while the allele-only finding is withdrawn.
    let without_lct: Vec<Cv<'_>> = release_one().into_iter().filter(|r| r.2 != 900020).collect();
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &without_lct, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    ownhealth_genome::withdrawal::restore(&mut c, alex, &lct, wid, None).await?;

    // Release 3 brings 900020 back with the same Pathogenic (3*) classification.
    let three = write_release(e.dir.path(), "three.vcf", "20261019", &lct_plp, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &three).await?;
    let kinds: Vec<String> = sqlx::query_scalar(
        "select kind from genome_event where profile_id = $1 and variation_id = 900020 \
         and release_to = '2026-10-19' order by kind",
    )
    .bind(alex)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        kinds,
        Vec::<String>::new(),
        "legacy siteless baseline must survive omission when an allele-only finding is withdrawn"
    );
    Ok(())
}

/// Control for the legacy siteless retention rule: when the dataset has no withdrawn finding, a
/// siteless `clinvar_carried` row is dropped on omission as normal.
#[tokio::test]
async fn a_legacy_siteless_carried_row_is_dropped_on_omission_without_withdrawn_findings() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let chip = alex_chip();
    assert!(chip["facts"][0]["variants"][0].get("clinvar_variation_id").is_none());
    e.seed(&mut c, "alex", &chip, &[]).await?;

    let lct_plp = vec![cv(LCT, 900020, "Pathogenic", EXPERT, "LCT")];
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &lct_plp, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;

    sqlx::query(
        "update clinvar_carried set chrom = null, pos = null, ref_allele = null, alt_allele = null \
         where variation_id = 900020",
    )
    .execute(&mut *c)
    .await?;

    // Release 2 omits 900020 with no finding withdrawn: normal removal drops the baseline.
    let without_lct: Vec<Cv<'_>> = release_one().into_iter().filter(|r| r.2 != 900020).collect();
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &without_lct, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    let frozen: i64 = sqlx::query_scalar("select count(*) from clinvar_withdrawn_baseline where variation_id = 900020")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(
        frozen, 0,
        "siteless row must not be frozen when no finding is withdrawn"
    );

    let three = write_release(e.dir.path(), "three.vcf", "20261019", &lct_plp, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &three).await?;
    let kinds: Vec<String> = sqlx::query_scalar(
        "select kind from genome_event where profile_id = $1 and variation_id = 900020 \
         and release_to = '2026-10-19' order by kind",
    )
    .bind(alex)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(kinds, vec!["upgraded_to_plp".to_string()]);
    Ok(())
}

/// A pending frozen baseline survives an omitting release even after the finding has been
/// restored, and is consumed once the record returns and is compared against the frozen class.
#[tokio::test]
async fn a_frozen_baseline_survives_omission_after_restore_until_compared() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let alex = e.profile("alex");
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;

    let cftr = cftr_fact(&mut c, alex).await?;
    let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &cftr, "a lab artefact", None).await?;
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_default();

    // Release 2 changes CFTR (7105) from Pathogenic to VUS while withdrawn, creating a frozen baseline.
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    ownhealth_genome::withdrawal::restore(&mut c, alex, &cftr, wid, None).await?;

    // Release 3 omits 7105 after restore: the frozen baseline must survive until compared.
    let without_cftr: Vec<Cv<'_>> = release_two().into_iter().filter(|r| r.2 != 7105).collect();
    let three = write_release(e.dir.path(), "three.vcf", "20261019", &without_cftr, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &three).await?;

    // Release 4 brings 7105 back as VUS: it must diff against the frozen Pathogenic baseline.
    let four = write_release(e.dir.path(), "four.vcf", "20261026", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &four).await?;
    let events: Vec<(String, Option<String>)> = sqlx::query_as(
        "select kind, release_from from genome_event where profile_id = $1 and variation_id = 7105 \
         and release_to = '2026-10-26' order by kind",
    )
    .bind(alex)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        events,
        vec![("downgraded_from_plp".to_string(), Some("2026-10-05".to_string()))],
        "returning record must compare against the frozen pre-withdrawal class"
    );
    let remaining_frozen: i64 =
        sqlx::query_scalar("select count(*) from clinvar_withdrawn_baseline where variation_id = 7105")
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(remaining_frozen, 0, "consumed frozen baseline must not be re-inserted");
    Ok(())
}

/// An imported P/LP finding withdrawn before the first comparison whose first release omits its
/// VariationID keeps its imported facts baseline (and stars) outside `clinvar_carried`, so a later
/// VUS after restore reads as `downgraded_from_plp` rather than `new_assertion_on_carried_variant`.
#[tokio::test]
async fn a_finding_withdrawn_before_first_comparison_survives_an_omitting_first_release() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let alex = e.profile("alex");
    let cftr = cftr_fact(&mut c, alex).await?;
    let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &cftr, "a lab artefact", None).await?;
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_default();

    // First comparison omits CFTR (7105) completely.
    let without_cftr: Vec<Cv<'_>> = release_one().into_iter().filter(|r| r.2 != 7105).collect();
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &without_cftr, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;

    let carried_rows: i64 = sqlx::query_scalar("select count(*) from clinvar_carried where variation_id = 7105")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(carried_rows, 0, "omitted record must stay out of clinvar_carried");

    ownhealth_genome::withdrawal::restore(&mut c, alex, &cftr, wid, None).await?;

    // Release 2 brings 7105 as VUS (1*): must downgrade from imported P/LP (3*) with facts release.
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    let rows: Vec<(String, Option<String>, Value)> = sqlx::query_as(
        "select kind, release_from, old from genome_event where profile_id = $1 and variation_id = 7105 \
         and release_to = '2026-10-12' order by kind",
    )
    .bind(alex)
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "downgraded_from_plp");
    assert_eq!(rows[0].1.as_deref(), Some("2026-09-28"));
    assert_eq!(rows[0].2["class"], json!("plp"));
    assert_eq!(rows[0].2["stars"], json!(3));
    Ok(())
}

/// The kinds of Alex's events of ClinVar record `vid` the history still shows now: the filter both
/// readers, REST and MCP, apply (`withdrawal::withdrawn_event_sql`).
async fn shown_kinds(c: &mut PgConnection, alex: Uuid, vid: i64) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select e.kind from genome_event e where e.profile_id = $1 and e.variation_id = $2 and not {} \
         order by e.release_to, e.kind",
        ownhealth_genome::withdrawal::withdrawn_event_sql("e", "null", true)
    )))
    .bind(alex)
    .bind(vid)
    .fetch_all(c)
    .await?)
}

/// An event of a first comparison rests on the finding it was matched to, also when that finding cites
/// the record by its alleles alone: withdrawing it takes the event out of the history.
#[tokio::test]
async fn an_event_matched_by_alleles_alone_leaves_with_its_finding() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let chip = alex_chip();
    assert!(chip["facts"][0]["variants"][0].get("clinvar_variation_id").is_none());
    e.seed(&mut c, "alex", &chip, &[]).await?;
    // The first comparison: LCT's record is Likely_pathogenic, the chip's finding was a trait.
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert_eq!(
        shown_kinds(&mut c, alex, 900020).await?,
        vec!["upgraded_to_plp".to_string()]
    );
    let lct = chip["facts"][0]["id"].as_str().unwrap_or_default().to_string();
    ownhealth_genome::withdrawal::withdraw(&mut c, alex, &lct, "a lab artefact", None).await?;
    assert_eq!(shown_kinds(&mut c, alex, 900020).await?, Vec::<String>::new());
    Ok(())
}

/// A legacy event from before migration 1897 (fact_id null, old = {}) matched to a finding without
/// `clinvar_variation_id` still leaves history when that finding is withdrawn, comes back on
/// restore, and stays visible when an active sibling in the same dataset still names it.
#[tokio::test]
async fn a_legacy_event_matched_by_alleles_alone_leaves_with_its_finding() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let chip = alex_chip();
    assert!(chip["facts"][0]["variants"][0].get("clinvar_variation_id").is_none());
    e.seed(&mut c, "alex", &chip, &[]).await?;
    let dataset_id: Uuid =
        sqlx::query_scalar("select id from genome_dataset where profile_id = $1 and status = 'current'")
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;

    // Legacy-shaped event row: fact_id is NULL and old is {} (first-run upgraded_to_plp on a trait).
    sqlx::query(
        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, \
         adult_onset, carrier, old, new, release_from, release_to, alerted, fact_id) \
         values ($1, $2, 900020, 'upgraded_to_plp', 'LCT', false, false, false, '{}'::jsonb, \
         '{\"class\":\"plp\",\"significance\":\"Likely_pathogenic\",\"stars\":2}'::jsonb, \
         '2026-09-28', '2026-10-12', true, null)",
    )
    .bind(alex)
    .bind(dataset_id)
    .execute(&mut *c)
    .await?;

    assert_eq!(
        shown_kinds(&mut c, alex, 900020).await?,
        vec!["upgraded_to_plp".to_string()]
    );
    let lct = chip["facts"][0]["id"].as_str().unwrap_or_default().to_string();
    let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &lct, "a lab artefact", None).await?;
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_default();
    assert_eq!(
        shown_kinds(&mut c, alex, 900020).await?,
        Vec::<String>::new(),
        "legacy allele-only event must leave history when its finding is withdrawn"
    );
    ownhealth_genome::withdrawal::restore(&mut c, alex, &lct, wid, None).await?;
    assert_eq!(
        shown_kinds(&mut c, alex, 900020).await?,
        vec!["upgraded_to_plp".to_string()]
    );

    // With an active sibling in the same dataset, withdrawing only one finding keeps the legacy event.
    let mut sam_doc = sam_chip();
    let mut sibling = sam_doc["facts"][0].clone();
    let vrs = sibling["variants"][0]["vrs_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    sibling["id"] = json!(ownhealth_genome::fact_id("risk_marker", "LCT", &vrs));
    sibling["category"] = json!("risk_marker");
    sibling["summary"] = json!("Second LCT finding without clinvar_variation_id.");
    if let Some(facts) = sam_doc["facts"].as_array_mut() {
        facts.push(sibling.clone());
    }
    e.seed(&mut c, "sam", &sam_doc, &[]).await?;
    let sam = e.profile("sam");
    let sam_ds: Uuid = sqlx::query_scalar("select id from genome_dataset where profile_id = $1 and status = 'current'")
        .bind(sam)
        .fetch_one(&mut *c)
        .await?;
    sqlx::query(
        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, \
         adult_onset, carrier, old, new, release_from, release_to, alerted, fact_id) \
         values ($1, $2, 900020, 'upgraded_to_plp', 'LCT', false, false, false, '{}'::jsonb, \
         '{\"class\":\"plp\",\"significance\":\"Likely_pathogenic\",\"stars\":2}'::jsonb, \
         '2026-09-28', '2026-10-12', true, null)",
    )
    .bind(sam)
    .bind(sam_ds)
    .execute(&mut *c)
    .await?;
    let sam_sibling = sibling["id"].as_str().unwrap_or_default().to_string();
    ownhealth_genome::withdrawal::withdraw(&mut c, sam, &sam_sibling, "a lab artefact", None).await?;
    assert_eq!(
        shown_kinds(&mut c, sam, 900020).await?,
        vec!["upgraded_to_plp".to_string()],
        "legacy event must remain visible when an active sibling still names it"
    );
    Ok(())
}

/// When an event's variation has a known site in `clinvar_carried`, withdrawing a different
/// finding in the same gene at a different site must NOT hide that unrelated event.
#[tokio::test]
async fn a_same_gene_event_at_a_different_site_stays_visible_when_another_finding_is_withdrawn() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let chip = alex_chip();
    assert!(chip["facts"][0]["variants"][0].get("clinvar_variation_id").is_none());
    e.seed(&mut c, "alex", &chip, &[]).await?;
    let dataset_id: Uuid =
        sqlx::query_scalar("select id from genome_dataset where profile_id = $1 and status = 'current'")
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;

    // Record 900021 is in LCT, but at a different position and alleles from Alex's LCT finding.
    sqlx::query(
        "insert into clinvar_carried \
         (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele) \
         values ($1, '2026-10-12', 900021, 'LCT', 'Likely_pathogenic', 2, '2', $2, 'C', 'T')",
    )
    .bind(dataset_id)
    .bind(LCT.1 + 100)
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, \
         adult_onset, carrier, old, new, release_from, release_to, alerted, fact_id) \
         values ($1, $2, 900021, 'upgraded_to_plp', 'LCT', false, false, false, '{}'::jsonb, \
         '{\"class\":\"plp\",\"significance\":\"Likely_pathogenic\",\"stars\":2}'::jsonb, \
         '2026-09-28', '2026-10-12', true, null)",
    )
    .bind(alex)
    .bind(dataset_id)
    .execute(&mut *c)
    .await?;

    let lct = chip["facts"][0]["id"].as_str().unwrap_or_default().to_string();
    ownhealth_genome::withdrawal::withdraw(&mut c, alex, &lct, "a lab artefact", None).await?;
    assert_eq!(
        shown_kinds(&mut c, alex, 900021).await?,
        vec!["upgraded_to_plp".to_string()],
        "unrelated event in the same gene at a different site must stay visible"
    );
    Ok(())
}

/// When an event's variation has a known site in `clinvar_carried`, an allele-only finding whose
/// site and `trim_alleles`-normalised alleles match hides the event on withdrawal (and an active
/// same-gene sibling at a different site does not keep it visible).
#[tokio::test]
async fn an_allele_only_finding_matching_the_carried_site_and_trimmed_alleles_hides_the_event() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let mut chip = alex_chip();
    // Pad the finding's REF/ALT with a shared trailing base (e.g. GT > AT for G > A) so trim_alleles is exercised.
    chip["facts"][0]["variants"][0]["ref"] = json!(format!("{}T", LCT.2));
    chip["facts"][0]["variants"][0]["alt"] = json!(format!("{}T", LCT.3));
    // Add an active sibling in the same gene at a different position.
    let mut other_site = chip["facts"][0].clone();
    let other_pos = LCT.1 + 100;
    let other_vrs = synthetic::vrs_id("chr2", other_pos, "C", "T");
    other_site["id"] = json!(ownhealth_genome::fact_id("risk_marker", "LCT", &other_vrs));
    other_site["category"] = json!("risk_marker");
    other_site["summary"] = json!("Different LCT site without clinvar_variation_id.");
    other_site["variants"][0]["pos"] = json!(other_pos);
    other_site["variants"][0]["ref"] = json!("C");
    other_site["variants"][0]["alt"] = json!("T");
    other_site["variants"][0]["vrs_id"] = json!(other_vrs);
    if let Some(facts) = chip["facts"].as_array_mut() {
        facts.push(other_site);
    }
    e.seed(&mut c, "alex", &chip, &[]).await?;
    let dataset_id: Uuid =
        sqlx::query_scalar("select id from genome_dataset where profile_id = $1 and status = 'current'")
            .bind(alex)
            .fetch_one(&mut *c)
            .await?;

    sqlx::query(
        "insert into clinvar_carried \
         (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, ref_allele, alt_allele) \
         values ($1, '2026-10-12', 900020, 'LCT', 'Likely_pathogenic', 2, $2, $3, $4, $5)",
    )
    .bind(dataset_id)
    .bind(LCT.0)
    .bind(LCT.1)
    .bind(LCT.2)
    .bind(LCT.3)
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, \
         adult_onset, carrier, old, new, release_from, release_to, alerted, fact_id) \
         values ($1, $2, 900020, 'upgraded_to_plp', 'LCT', false, false, false, '{}'::jsonb, \
         '{\"class\":\"plp\",\"significance\":\"Likely_pathogenic\",\"stars\":2}'::jsonb, \
         '2026-09-28', '2026-10-12', true, null)",
    )
    .bind(alex)
    .bind(dataset_id)
    .execute(&mut *c)
    .await?;

    let lct = chip["facts"][0]["id"].as_str().unwrap_or_default().to_string();
    let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &lct, "a lab artefact", None).await?;
    let wid = out["withdrawal_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_default();
    assert_eq!(
        shown_kinds(&mut c, alex, 900020).await?,
        Vec::<String>::new(),
        "matching allele-only finding must hide the event even when another same-gene site stays active"
    );
    ownhealth_genome::withdrawal::restore(&mut c, alex, &lct, wid, None).await?;
    assert_eq!(
        shown_kinds(&mut c, alex, 900020).await?,
        vec!["upgraded_to_plp".to_string()]
    );
    Ok(())
}

/// A file may name a chromosome by its accession, and so may the stored site of an old change (#581). A change
/// that is tied to no finding still leaves with the withdrawn finding at its site, and one at another site stays.
#[tokio::test]
async fn an_event_leaves_with_a_finding_whose_file_names_the_chromosome_by_accession() -> R {
    // the name in the file, the name on the event, and whether both are one site
    for (in_file, on_event, same) in [
        ("NC_000002.12", "2", true),
        ("CM000664.2", "chr2", true),
        ("chr2", "NC_000002.12", true),
        ("nc_000002.12", "CM000664.2", true),
        ("NC_000002.12", "3", false),
        ("NC_000002.12", "NC_000003.12", false),
    ] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let alex = e.profile("alex");
        let mut chip = alex_chip();
        chip["facts"][0]["variants"][0]["chrom"] = json!(in_file);
        e.seed(&mut c, "alex", &chip, &[]).await?;
        sqlx::query(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id, chrom, pos, ref_allele, alt_allele) \
             select profile_id, id, 900020, 'upgraded_to_plp', 'LCT', false, false, false, '{}', \
             '{\"class\": \"plp\", \"stars\": 2}', '2026-09-28', '2026-10-12', true, null, $2, $3, $4, $5 \
             from genome_dataset where profile_id = $1",
        )
        .bind(alex)
        .bind(on_event)
        .bind(LCT.1)
        .bind(LCT.2)
        .bind(LCT.3)
        .execute(&mut *c)
        .await?;
        let shown = vec!["upgraded_to_plp".to_string()];
        assert_eq!(shown_kinds(&mut c, alex, 900020).await?, shown, "{in_file} {on_event}");
        let lct = chip["facts"][0]["id"].as_str().unwrap_or_default().to_string();
        let out = ownhealth_genome::withdrawal::withdraw(&mut c, alex, &lct, "a lab artefact", None).await?;
        let left = if same { vec![] } else { shown.clone() };
        assert_eq!(shown_kinds(&mut c, alex, 900020).await?, left, "{in_file} {on_event}");
        let id = out["withdrawal_id"].as_str().unwrap_or_default().parse()?;
        ownhealth_genome::withdrawal::restore(&mut c, alex, &lct, id, None).await?;
        assert_eq!(shown_kinds(&mut c, alex, 900020).await?, shown, "{in_file} {on_event}");
    }
    Ok(())
}

/// The SQL that names a chromosome gives the name `norm_chrom` gives, and keeps a name it does not know.
#[tokio::test]
async fn the_sql_names_a_chromosome_as_the_importer_does() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut names: Vec<String> = (1..=26).flat_map(|n| [n.to_string(), format!("chr{n:03}")]).collect();
    for (n, version) in [
        11, 12, 12, 12, 10, 12, 14, 11, 12, 11, 10, 12, 11, 9, 10, 10, 11, 10, 10, 11, 9, 11, 11, 10,
    ]
    .iter()
    .enumerate()
    {
        names.push(format!("NC_{:06}.{version}", n + 1));
        names.push(format!("cm{:06}.2", n + 663));
    }
    names.extend(["x", "chrY", "M", "chrMT", " chr7 ", "NC_012920.1"].map(String::from));
    let sql = format!("select {}", ownhealth_genome::sensitive::norm_chrom_sql("$1::text"));
    for name in names {
        let want = ownhealth_genome::sensitive::norm_chrom(&name);
        assert!(want.is_some(), "{name}");
        let got: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.clone()))
            .bind(&name)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(Some(format!("chr{got}")), want, "{name}");
    }
    for unknown in ["NC_000002.11", "KI270442V1", "27"] {
        assert_eq!(ownhealth_genome::sensitive::norm_chrom(unknown), None);
        let got: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.clone()))
            .bind(unknown)
            .fetch_one(&mut *c)
            .await?;
        assert_eq!(got, unknown);
    }
    Ok(())
}

/// Another variant Alex's calls VCF holds in LCT, which no finding names. Synthetic, like its record 900021.
const LCT_OTHER: (&str, i64, &str, &str) = ("2", LCT.1 + 100, "C", "T");

/// Alex's genome with its calls VCF, `LCT_OTHER` among the calls. Returns the dataset and the LCT finding.
async fn seed_two_lct_calls(e: &Env, c: &mut PgConnection) -> anyhow::Result<(Uuid, String)> {
    let mut calls = alex_calls();
    calls.push(VcfRow::new("chr2", LCT_OTHER.1, LCT_OTHER.2, LCT_OTHER.3, "0/1"));
    let raw = vec![("calls_vcf".to_string(), write_vcf("AR-01.vcf.gz", &calls, "AR-01")?)];
    let (facts, att) = synthetic::with_files(
        &synthetic::alex_facts(),
        &e.blobs,
        ownhealth_core::blobs::BlobOwner::Reference,
        &raw,
    )?;
    e.seed(&mut *c, "alex", &facts, &att).await?;
    let alex = e.profile("alex");
    let dataset = sqlx::query_scalar("select id from genome_dataset where profile_id = $1 and status = 'current'")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    let lct = sqlx::query_scalar("select fact_id from genome_finding where profile_id = $1 and gene = 'LCT'")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    Ok((dataset, lct))
}

/// Events as an older version stored them, tied to no finding and without a site: one for LCT's own record
/// (900020) and one for `LCT_OTHER`'s (900021).
async fn old_lct_events(c: &mut PgConnection, alex: Uuid, dataset: Uuid) -> R {
    sqlx::query(
        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
         carrier, old, new, release_from, release_to, alerted) \
         select $1, $2, v, 'upgraded_to_plp', 'LCT', false, false, false, '{}'::jsonb, \
         '{\"class\":\"plp\",\"significance\":\"Likely_pathogenic\",\"stars\":2}'::jsonb, \
         '2026-09-21', '2026-09-28', true from unnest(array[900020, 900021]::bigint[]) v",
    )
    .bind(alex)
    .bind(dataset)
    .execute(&mut *c)
    .await?;
    Ok(())
}

type EventSite = (i64, Option<String>, Option<i64>, Option<String>, Option<String>);

async fn lct_event_sites(c: &mut PgConnection, alex: Uuid) -> anyhow::Result<Vec<EventSite>> {
    Ok(sqlx::query_as(
        "select variation_id, chrom, pos, ref_allele, alt_allele from genome_event \
         where profile_id = $1 and variation_id in (900020, 900021) order by variation_id, release_to",
    )
    .bind(alex)
    .fetch_all(&mut *c)
    .await?)
}

fn event_site(vid: i64, (chrom, pos, r, a): (&str, i64, &str, &str)) -> EventSite {
    (vid, Some(chrom.into()), Some(pos), Some(r.into()), Some(a.into()))
}

/// Withdrawing LCT's finding hides the event of its own record and keeps the other variant's; a restore
/// brings the hidden one back.
async fn assert_only_the_own_event_leaves(c: &mut PgConnection, alex: Uuid, lct: &str) -> R {
    let shown = vec!["upgraded_to_plp".to_string()];
    let out = ownhealth_genome::withdrawal::withdraw(&mut *c, alex, lct, "a lab artefact", None).await?;
    assert_eq!(
        shown_kinds(&mut *c, alex, 900021).await?,
        shown,
        "the event of another variant in the gene stays"
    );
    assert_eq!(
        shown_kinds(&mut *c, alex, 900020).await?,
        Vec::<String>::new(),
        "the withdrawn finding's own event leaves"
    );
    let wid = Uuid::parse_str(out["withdrawal_id"].as_str().unwrap_or_default())?;
    ownhealth_genome::withdrawal::restore(&mut *c, alex, lct, wid, None).await?;
    assert_eq!(shown_kinds(&mut *c, alex, 900020).await?, shown);
    Ok(())
}

/// A comparison stores the site of an older event, and the event keeps it when a later release drops its
/// record (#514).
#[tokio::test]
async fn a_comparison_gives_an_older_event_its_site() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let (dataset, lct) = seed_two_lct_calls(&e, &mut c).await?;
    old_lct_events(&mut c, alex, dataset).await?;
    let cftr = cv(CFTR, 7105, "Pathogenic", EXPERT, "CFTR");
    let named = [
        cftr,
        cv(LCT, 900020, "Benign", MULTI, "LCT"),
        cv(LCT_OTHER, 900021, "Benign", MULTI, "LCT"),
    ];
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &named, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &[cftr], false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    let carried: i64 =
        sqlx::query_scalar("select count(*) from clinvar_carried where variation_id in (900020, 900021)")
            .fetch_one(&mut *c)
            .await?;
    assert_eq!(carried, 0, "the second release dropped both records");
    assert_eq!(
        lct_event_sites(&mut c, alex).await?,
        [event_site(900020, LCT), event_site(900021, LCT_OTHER)]
    );
    assert_only_the_own_event_leaves(&mut c, alex, &lct).await
}

/// A new event stores its own site: the event of a call no finding names stays when a finding in the same
/// gene is withdrawn, also after a release dropped its record (#514).
#[tokio::test]
async fn a_new_event_keeps_its_site_after_its_record_is_dropped() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let (_, lct) = seed_two_lct_calls(&e, &mut c).await?;
    let cftr = cv(CFTR, 7105, "Pathogenic", EXPERT, "CFTR");
    let named = [
        cftr,
        cv(LCT, 900020, "Likely_pathogenic", SINGLE, "LCT"),
        cv(LCT_OTHER, 900021, "Likely_pathogenic", SINGLE, "LCT"),
    ];
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &named, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &[cftr], false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert_eq!(
        lct_event_sites(&mut c, alex).await?,
        [event_site(900020, LCT), event_site(900021, LCT_OTHER)]
    );
    assert_only_the_own_event_leaves(&mut c, alex, &lct).await
}

/// Migration 1902 gives the events on file the sites the database still has (#514).
#[tokio::test]
async fn the_migration_gives_events_the_sites_still_stored() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let (dataset, lct) = seed_two_lct_calls(&e, &mut c).await?;
    old_lct_events(&mut c, alex, dataset).await?;
    for (table, vid, site) in [
        ("clinvar_carried", 900021_i64, LCT_OTHER),
        ("clinvar_withdrawn_baseline", 900020, LCT),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into {table} (dataset_id, release_date, variation_id, significance, stars, chrom, pos, \
             ref_allele, alt_allele) values ($1, '2026-09-28', $2, 'Likely_pathogenic', 2, $3, $4, $5, $6)"
        )))
        .bind(dataset)
        .bind(vid)
        .bind(site.0)
        .bind(site.1)
        .bind(site.2)
        .bind(site.3)
        .execute(&mut *c)
        .await?;
    }
    sqlx::raw_sql(include_str!("../../../../migrations/1902_genome_event_site.sql"))
        .execute(&mut *c)
        .await?;
    for table in ["clinvar_carried", "clinvar_withdrawn_baseline"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("delete from {table}")))
            .execute(&mut *c)
            .await?;
    }
    assert_eq!(
        lct_event_sites(&mut c, alex).await?,
        [event_site(900020, LCT), event_site(900021, LCT_OTHER)]
    );
    assert_only_the_own_event_leaves(&mut c, alex, &lct).await
}

/// An older event without a stored site stays when a finding in its gene is withdrawn, if the genome has a
/// calls VCF: the event may be of any other call in the gene (#514).
#[tokio::test]
async fn an_event_without_a_site_stays_when_the_genome_has_a_calls_vcf() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let (dataset, lct) = seed_two_lct_calls(&e, &mut c).await?;
    old_lct_events(&mut c, alex, dataset).await?;
    ownhealth_genome::withdrawal::withdraw(&mut c, alex, &lct, "a lab artefact", None).await?;
    assert_eq!(
        shown_kinds(&mut c, alex, 900021).await?,
        vec!["upgraded_to_plp".to_string()]
    );
    Ok(())
}

/// Two findings of one dataset cite the same ClinVar record and one of them is withdrawn: the event the
/// comparison tied to the other one stays in the history.
#[tokio::test]
async fn a_withdrawn_sibling_leaves_the_event_of_the_active_finding() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    let mut chip = alex_chip();
    chip["facts"][0]["variants"][0]["clinvar_variation_id"] = json!(900020);
    let mut twin = chip["facts"][0].clone();
    let vrs = twin["variants"][0]["vrs_id"].as_str().unwrap_or_default().to_string();
    twin["id"] = json!(ownhealth_genome::fact_id("trait", "MCM6", &vrs));
    twin["gene"] = json!("MCM6");
    twin["summary"] = json!("MCM6 site of the LCT enhancer: lactase persistence likely.");
    if let Some(facts) = chip["facts"].as_array_mut() {
        facts.push(twin.clone());
    }
    e.seed(&mut c, "alex", &chip, &[]).await?;
    let sibling = twin["id"].as_str().unwrap_or_default().to_string();
    ownhealth_genome::withdrawal::withdraw(&mut c, alex, &sibling, "a lab artefact", None).await?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert_eq!(
        shown_kinds(&mut c, alex, 900020).await?,
        vec!["upgraded_to_plp".to_string()]
    );
    Ok(())
}

/// Retract Alex's genome file of `assay` the way the retract route does: the open items of the file
/// are handed over or dismissed, then the file is retracted.
/// A retraction of the assay's genome file, in one transaction as the route runs it.
async fn retract_assay(c: &mut PgConnection, alex: Uuid, assay: &str) -> anyhow::Result<()> {
    use sqlx::Connection as _;
    let mut tx = c.begin().await?;
    let c = &mut *tx;
    let doc: Uuid = sqlx::query_scalar("select document_id from genome_dataset where profile_id = $1 and assay = $2")
        .bind(alex)
        .bind(assay)
        .fetch_one(&mut *c)
        .await?;
    clinvar::hand_over_alerts(&mut *c, doc).await?;
    sqlx::query(
        "update review_item set status = 'dismissed', decided_at = now(), decision_reason = 'document retracted' \
         where document_id = $1 and status = 'open'",
    )
    .bind(doc)
    .execute(&mut *c)
    .await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *c)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// The item of Alex's LCT change: its summary and its document.
async fn lct_item(c: &mut PgConnection, alex: Uuid) -> anyhow::Result<(Value, Option<Uuid>)> {
    Ok(sqlx::query_as(
        "select r.payload, r.document_id from review_item r join genome_event g on g.id = r.ref_id \
         where r.profile_id = $1 and g.variation_id = 900020 and g.release_to = '2026-10-12'",
    )
    .bind(alex)
    .fetch_one(c)
    .await?)
}

async fn chip_doc(c: &mut PgConnection, alex: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("select document_id from genome_dataset where profile_id = $1 and assay = 'chip'")
            .bind(alex)
            .fetch_one(c)
            .await?,
    )
}

/// The chip's alert, confirmed by a later genome file, comes back to the chip when that genome file
/// is retracted: the chip still shows the change.
#[tokio::test]
async fn retracting_the_confirming_genome_file_hands_the_alert_back_to_the_chip() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    e.seed(&mut c, "alex", &alex_chip(), &[]).await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    seed_alex(&e, &mut c).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert_eq!(
        lct_items(&mut c, alex).await?,
        vec![("open".to_string(), false, "wgs".to_string())]
    );
    retract_assay(&mut c, alex, "wgs").await?;
    assert_eq!(
        lct_items(&mut c, alex).await?,
        vec![("open".to_string(), true, "chip".to_string())]
    );
    let item = lct_item(&mut c, alex).await?;
    assert_eq!(item.1, chip_doc(&mut c, alex).await?);
    assert!(
        item.0["summary"]
            .as_str()
            .unwrap_or_default()
            .starts_with("A result you carry changed in ClinVar. "),
        "{}",
        item.0
    );
    Ok(())
}

/// A genome file and a chip compared in the same run: the genome file raised the alert and the chip
/// was skipped. Retracting the genome file hands the alert to the chip's event.
#[tokio::test]
async fn retracting_the_genome_file_hands_a_same_run_alert_to_the_chip() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let alex = e.profile("alex");
    seed_alex(&e, &mut c).await?;
    e.seed(&mut c, "alex", &alex_chip(), &[]).await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert_eq!(
        lct_items(&mut c, alex).await?,
        vec![("open".to_string(), false, "wgs".to_string())]
    );
    retract_assay(&mut c, alex, "wgs").await?;
    assert_eq!(
        lct_items(&mut c, alex).await?,
        vec![("open".to_string(), true, "chip".to_string())]
    );
    let item = lct_item(&mut c, alex).await?;
    assert_eq!(item.1, chip_doc(&mut c, alex).await?);
    assert_ne!(item.0["summary_es"], "Ha cambiado en ClinVar un resultado que tienes.");
    // Retracting the chip as well leaves nothing to hand over: the alert is dismissed.
    retract_assay(&mut c, alex, "chip").await?;
    assert_eq!(
        lct_items(&mut c, alex).await?,
        vec![("dismissed".to_string(), true, "chip".to_string())]
    );
    Ok(())
}

/// A change inside one class (Pathogenic to Likely_pathogenic, stars unchanged) is an event; in an
/// ACMG SF gene it alerts, as any change there does.
#[tokio::test]
async fn a_change_inside_one_class_is_an_event_and_alerts_in_an_sf_gene() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let one = write_release(
        e.dir.path(),
        "one.vcf",
        "20261005",
        &[
            cv(MTHFR, 900030, "Pathogenic", MULTI, "MTHFR"),
            cv(BRCA2, 900010, "Pathogenic", MULTI, "BRCA2"),
        ],
        false,
    )?;
    let two = write_release(
        e.dir.path(),
        "two.vcf",
        "20261012",
        &[
            cv(MTHFR, 900030, "Likely_pathogenic", MULTI, "MTHFR"),
            cv(BRCA2, 900010, "Likely_pathogenic", MULTI, "BRCA2"),
        ],
        false,
    )?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    let (a, b) = ("2026-10-05", "2026-10-12");
    let second: Vec<Ev> = events(&mut c)
        .await?
        .into_iter()
        .filter(|x| x.release_to == b)
        .collect();
    assert_eq!(
        second,
        vec![
            ev("alex", 900010, "significance_changed", true, a, b),
            ev("alex", 900030, "significance_changed", false, a, b),
        ]
    );
    assert_eq!(
        alert_for(&mut c, e.profile("alex"), "significance_changed")
            .await?
            .len(),
        1
    );
    // The same significance written differently is no change.
    let three = write_release(
        e.dir.path(),
        "three.vcf",
        "20261019",
        &[
            cv(MTHFR, 900030, "Likely_Pathogenic", MULTI, "MTHFR"),
            cv(BRCA2, 900010, "Likely_pathogenic", MULTI, "BRCA2"),
        ],
        false,
    )?;
    let r3 = clinvar::diff_release(&e.db.pool, &e.blobs, &three).await?;
    assert_eq!(r3.datasets[0].events, 0, "{r3:?}");
    Ok(())
}

/// A release in which the person carries nothing is still a compared release: a record that appears
/// in the next one is new against it, and the event's release_from is that release, not the facts'.
#[tokio::test]
async fn a_release_where_nothing_is_carried_is_still_the_baseline() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let one = write_release(
        e.dir.path(),
        "one.vcf",
        "20261005",
        &[cv(DPYD_REF, 900040, "Pathogenic", MULTI, "DPYD")],
        false,
    )?;
    let two = write_release(
        e.dir.path(),
        "two.vcf",
        "20261012",
        &[
            cv(DPYD_REF, 900040, "Pathogenic", MULTI, "DPYD"),
            cv(BRCA2, 900010, "Uncertain_significance", SINGLE, "BRCA2"),
        ],
        false,
    )?;
    let r1 = clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    assert_eq!((r1.datasets[0].carried, r1.datasets[0].events), (0, 0));
    // The same release again is already compared, though nothing was carried in it.
    let again = clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    assert_eq!(again.datasets[0].skipped, Some("already_compared"));
    let r2 = clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
    assert_eq!(r2.datasets[0].skipped, None);
    assert_eq!(
        events(&mut c).await?,
        vec![ev(
            "alex",
            900010,
            "new_assertion_on_carried_variant",
            true,
            "2026-10-05",
            "2026-10-12"
        )]
    );
    assert_eq!(
        alert_for(&mut c, e.profile("alex"), "new_assertion_on_carried_variant")
            .await?
            .len(),
        1
    );
    Ok(())
}

/// A minor's finding that carries no sensitive or carrier flag still gets no clinvar_now when ClinVar files
/// its record under a sensitive gene: the minor rule withholds the record as it withholds its event. One that
/// sits in a carrier-panel gene is withheld itself.
#[tokio::test]
async fn a_minor_sees_no_clinvar_now_for_a_sensitive_or_carrier_record() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    // Two trait findings: SYNTH7 inside the CFTR span, so its row has the carrier flag; SYNTH3 in no carrier or
    // sensitive span, so nothing flags its row.
    let trait_at = |gene: &str, chrom: &str, pos: i64, vid: i64| {
        let site = json!({"chrom": chrom, "pos": pos, "ref": "C", "alt": "T", "clinvar_variation_id": vid,
                          "vrs_id": synthetic::vrs_id(chrom, pos, "C", "T"),
                          "genotype": {"call_state": "alt", "gt": "0/1"}});
        json!({
            "id": ownhealth_genome::fact_id("trait", gene, site["vrs_id"].as_str().unwrap_or_default()),
            "category": "trait", "gene": gene, "variants": [site],
            "value": {"trait": "synthetic marker", "call": "likely"},
            "summary": "A synthetic marker.",
            "evidence": {"level": "E2", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": "normal"}})
    };
    assert!(!carrier_spans_overlapping("chr7", 117_559_000, 117_559_000).is_empty());
    assert!(carrier_spans_overlapping("chr3", 1_000_700, 1_000_700).is_empty());
    assert!(sensitive_gene_at("chr3", 1_000_700).is_none());
    let mut doc = synthetic::lucia_facts();
    if let Some(facts) = doc["facts"].as_array_mut() {
        facts.push(trait_at("SYNTH7", "chr7", 117_559_000, 900070));
        facts.push(trait_at("SYNTH3", "chr3", 1_000_700, 900071));
    }
    e.seed(&mut c, "lucia", &doc, &[]).await?;
    let lucia = e.profile("lucia");
    // SYNTH3's record is filed under BRCA2 by ClinVar.
    sqlx::query(
        "insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars, chrom, pos, \
         ref_allele, alt_allele) select id, '2026-10-12', v, g, 'Likely_benign', 1, chrom, pos, 'C', 'T' \
         from genome_dataset, (values (900070::bigint, 'SYNTH7', '7', 117559000::bigint), \
         (900071, 'BRCA2', '3', 1000700)) x(v, g, chrom, pos) where profile_id = $1",
    )
    .bind(lucia)
    .execute(&mut *c)
    .await?;
    let shown = async |c: &mut PgConnection, gate: Gate| -> anyhow::Result<Vec<(String, bool)>> {
        let mut found = list_findings(&mut *c, lucia, &gate, &FindingsQuery::default()).await?;
        clinvar::attach_now(&mut *c, lucia, date("2026-10-12"), &gate, &mut found).await?;
        Ok(found["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| f["gene"] == "SYNTH7" || f["gene"] == "SYNTH3")
            .map(|f| {
                (
                    f["gene"].as_str().unwrap_or_default().to_string(),
                    f.get("clinvar_now").is_some(),
                )
            })
            .collect())
    };
    let both = |s7: bool, s3: bool| vec![("SYNTH3".to_string(), s3), ("SYNTH7".to_string(), s7)];
    let sorted = |mut v: Vec<(String, bool)>| {
        v.sort();
        v
    };
    // Without the minor rule both records are shown (the sensitive one needs the switch). Under it SYNTH7 is not
    // listed at all and SYNTH3 has no record, even with the sensitive switch on.
    let minors = vec![("SYNTH3".to_string(), false)];
    assert_eq!(sorted(shown(&mut c, Gate::new(true, false)).await?), both(true, true));
    assert_eq!(sorted(shown(&mut c, Gate::new(false, false)).await?), both(true, false));
    assert_eq!(sorted(shown(&mut c, Gate::new(true, true)).await?), minors);
    assert_eq!(sorted(shown(&mut c, Gate::new(false, true)).await?), minors);
    Ok(())
}

#[tokio::test]
async fn a_release_older_than_the_genome_file_is_not_a_baseline() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let old = write_release(e.dir.path(), "old.vcf", "20260901", &release_two(), false)?;
    let r = clinvar::diff_release(&e.db.pool, &e.blobs, &old).await?;
    assert_eq!(r.datasets[0].skipped, Some("older_than_genome_file"));
    assert!(events(&mut c).await?.is_empty());
    Ok(())
}

#[test]
fn a_file_without_a_release_date_or_out_of_order_is_refused() -> R {
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("nodate.vcf");
    std::fs::write(
        &p,
        "##fileformat=VCFv4.1\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n",
    )?;
    let err = clinvar::release_date(&p)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("no ##fileDate"), "{err}");
    let mut rows = release_one();
    rows.sort_by_key(|r| (rank(r.0), r.1));
    rows.reverse();
    let mut text = "##fileDate=20261005\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n".to_string();
    for (chrom, pos, vid, r, a, sig, rev, gene) in rows {
        text.push_str(&format!(
            "{chrom}\t{pos}\t{vid}\t{r}\t{a}\t.\t.\tCLNREVSTAT={rev};CLNSIG={sig};GENEINFO={gene}:1\n"
        ));
    }
    let p = dir.path().join("unsorted.vcf");
    std::fs::write(&p, text)?;
    let mut person = FactAlleles::new(vec![((22, 1), "A".into(), "G".into())]);
    let err = carried_records(&p, &mut person)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("not sorted"), "{err}");
    Ok(())
}

#[test]
fn a_multiallelic_and_an_indel_site_are_matched_from_a_vcf() -> R {
    let dir = tempfile::tempdir()?;
    let rel = write_release(dir.path(), "r.vcf.gz", "20261005", &release_one(), true)?;
    let calls = write_vcf("AR-01.vcf.gz", &alex_calls(), "AR-01")?;
    let vcf = dir.path().join("calls.vcf.gz");
    std::fs::write(&vcf, &calls.data)?;
    let mut person = VcfAlleles::open(&vcf, "calls")?;
    let (_, carried) = carried_records(&rel, &mut person)?;
    let ids: Vec<i64> = carried.iter().map(|c| c.variation_id).collect();
    assert!(ids.contains(&7105), "the CFTR indel: {ids:?}");
    assert!(
        ids.contains(&900001) && ids.contains(&900002),
        "both alleles of the 1/2 site: {ids:?}"
    );
    assert!(!ids.contains(&900040), "a ref site is not carried: {ids:?}");
    // Only the carried allele: a person 0/1 at the multiallelic site carries GT>G, not G>GT.
    let mut one = calls_with(&dir, &[VcfRow::new("chr11", MULTI_POS, "GT", "G,GTT", "0/1")])?;
    let (_, carried) = carried_records(&rel, &mut one)?;
    assert_eq!(carried.iter().map(|c| c.variation_id).collect::<Vec<_>>(), vec![900001]);
    Ok(())
}

#[test]
fn calls_out_of_order_past_the_release_end_are_still_refused() -> R {
    // The release ends at chr13; the calls go chrM, chrM, then chr7. Reading only up to the release's
    // end would never see the chr7 line, and would miss its carried CFTR allele without a word.
    let dir = tempfile::tempdir()?;
    let rel = write_release(dir.path(), "r.vcf", "20261005", &release_one(), false)?;
    let calls = dir.path().join("calls.vcf");
    std::fs::write(
        &calls,
        format!(
            "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tX\n\
             chrM\t1\t.\tA\tG\t50\tPASS\t.\tGT\t1/1\n\
             chrM\t2\t.\tA\tG\t50\tPASS\t.\tGT\t1/1\n\
             chr7\t{}\t.\t{}\t{}\t50\tPASS\t.\tGT\t0/1\n",
            CFTR.1, CFTR.2, CFTR.3
        ),
    )?;
    let mut person = VcfAlleles::open(&calls, "calls")?;
    let err = carried_records(&rel, &mut person)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("calls") && err.contains("not sorted"), "{err}");
    Ok(())
}

#[test]
fn a_release_record_with_missing_columns_is_refused() -> R {
    // A row cut after ALT, at a site nobody carries: the full pass over the release must still refuse
    // it, or a later run could take a release with a lost record as its snapshot.
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("partial.vcf");
    std::fs::write(
        &p,
        "##fileDate=20261005\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
         1\t100\t1\tA\tG\t.\t.\tCLNREVSTAT=no_assertion_provided;CLNSIG=Benign\n\
         7\t117559590\t7105\tATCT\tA\n",
    )?;
    let mut person = FactAlleles::new(vec![((22, 1), "A".into(), "G".into())]);
    let err = carried_records(&p, &mut person)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("partial.vcf") && err.contains("columns"), "{err}");
    // A row cut right after a known contig, before POS, is refused too.
    let p = dir.path().join("cut.vcf");
    std::fs::write(
        &p,
        "##fileDate=20261005\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
         1\t100\t1\tA\tG\t.\t.\tCLNREVSTAT=no_assertion_provided;CLNSIG=Benign\n\
         7\n",
    )?;
    let mut person = FactAlleles::new(vec![((22, 1), "A".into(), "G".into())]);
    let err = carried_records(&p, &mut person)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("cut.vcf") && err.contains("columns"), "{err}");
    Ok(())
}

/// Wait until a statement of this test's database waits on a row lock: the run reached its lock.
async fn wait_for_a_lock_wait(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    for _ in 0..600 {
        let waiting: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock')",
        )
        .fetch_one(pool)
        .await?;
        if waiting {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::bail!("no statement ever waited on a lock")
}

#[tokio::test]
async fn a_dataset_is_compared_by_one_run_at_a_time() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    // Another run holds Alex's dataset and is about to commit its snapshot of this same release. This
    // run must wait for it and then find the release compared, never read the old compared date and
    // write the same events a second time.
    let mut other = e.db.pool.begin().await?;
    let dataset: Uuid =
        sqlx::query_scalar("select id from genome_dataset where profile_id = $1 and status = 'current' for update")
            .bind(e.profile("alex"))
            .fetch_one(&mut *other)
            .await?;
    sqlx::query(
        "insert into clinvar_carried (dataset_id, release_date, variation_id, significance, stars) \
         values ($1, '2026-10-05', 7105, 'Pathogenic', 3)",
    )
    .bind(dataset)
    .execute(&mut *other)
    .await?;
    sqlx::query("update genome_dataset set clinvar_compared = '2026-10-05' where id = $1")
        .bind(dataset)
        .execute(&mut *other)
        .await?;
    let (pool, blobs, path) = (e.db.pool.clone(), e.blobs.clone(), one.clone());
    let run = tokio::spawn(async move { clinvar::diff_release(&pool, &blobs, &path).await });
    wait_for_a_lock_wait(&e.db.pool).await?;
    other.commit().await?;
    let r = run.await??;
    assert_eq!(r.datasets[0].skipped, Some("already_compared"), "{r:?}");
    assert!(events(&mut c).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_genome_retracted_while_the_run_waits_is_not_compared() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    // Hold the same document lock as a retraction. The run can list the dataset, then waits
    // for the retraction to commit before it checks the document's status.
    let mut other = e.db.pool.begin().await?;
    let doc: Uuid = sqlx::query_scalar(
        "select d.id from document d join genome_dataset g on g.document_id = d.id \
         where g.profile_id = $1 and g.status = 'current' for update of d",
    )
    .bind(e.profile("alex"))
    .fetch_one(&mut *other)
    .await?;
    let (pool, blobs, path) = (e.db.pool.clone(), e.blobs.clone(), one.clone());
    let run = tokio::spawn(async move { clinvar::diff_release(&pool, &blobs, &path).await });
    wait_for_a_lock_wait(&e.db.pool).await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *other)
        .await?;
    other.commit().await?;
    let r = run.await??;
    assert_eq!(r.datasets[0].skipped, Some("no_longer_current"), "{r:?}");
    assert!(events(&mut c).await?.is_empty());
    assert!(alerts_of(&mut c, e.profile("alex")).await?.is_empty());
    Ok(())
}

fn calls_with(dir: &tempfile::TempDir, rows: &[VcfRow]) -> anyhow::Result<VcfAlleles> {
    let f = write_vcf("x.vcf.gz", rows, "X")?;
    let p = dir.path().join("x.vcf.gz");
    std::fs::write(&p, &f.data)?;
    Ok(VcfAlleles::open(&p, "x")?)
}

/// The policy fixture: (old class, old stars, new class, new stars, first run, SF gene, shown P/LP)
/// -> (event, alert).
type Case = (
    Option<(&'static str, Option<i16>)>,
    &'static str,
    i16,
    bool,
    bool,
    bool,
    Option<&'static str>,
    bool,
);

const POLICY: [Case; 14] = [
    (None, "plp", 1, true, false, false, Some("upgraded_to_plp"), true),
    (None, "plp", 0, true, false, false, Some("upgraded_to_plp"), false),
    (
        Some(("vus", Some(1))),
        "plp",
        1,
        false,
        false,
        false,
        Some("upgraded_to_plp"),
        true,
    ),
    (
        Some(("vus", Some(1))),
        "plp",
        0,
        false,
        false,
        false,
        Some("upgraded_to_plp"),
        false,
    ),
    (
        Some(("plp", Some(3))),
        "vus",
        1,
        false,
        false,
        true,
        Some("downgraded_from_plp"),
        true,
    ),
    (
        Some(("plp", Some(3))),
        "vus",
        1,
        false,
        false,
        false,
        Some("downgraded_from_plp"),
        false,
    ),
    (
        Some(("plp", Some(2))),
        "conflicting",
        1,
        false,
        false,
        true,
        Some("became_conflicting"),
        true,
    ),
    (
        Some(("plp", Some(3))),
        "plp",
        2,
        false,
        false,
        true,
        Some("stars_changed"),
        false,
    ),
    (Some(("plp", None)), "plp", 2, true, false, true, None, false),
    (
        Some(("vus", Some(1))),
        "blb",
        1,
        false,
        false,
        false,
        Some("vus_resolved"),
        false,
    ),
    (
        Some(("vus", Some(1))),
        "blb",
        1,
        false,
        true,
        false,
        Some("vus_resolved"),
        true,
    ),
    (
        Some(("blb", Some(2))),
        "vus",
        1,
        false,
        false,
        false,
        Some("significance_changed"),
        false,
    ),
    (None, "blb", 2, true, false, false, None, false),
    (
        None,
        "vus",
        1,
        false,
        false,
        false,
        Some("new_assertion_on_carried_variant"),
        false,
    ),
];

fn run_policy(cases: &[Case]) -> Vec<String> {
    let mut wrong = Vec::new();
    for (i, (old, new, stars, first, sf, shown, want_kind, want_alert)) in cases.iter().enumerate() {
        let old = old.map(|(class, stars)| Before { class, stars });
        let kind = event_kind(old.as_ref(), new, *stars, *first);
        let alert = kind.is_some_and(|k| alerts(k, old.as_ref(), *stars, *sf, *shown));
        if kind != *want_kind || alert != *want_alert {
            wrong.push(format!("case {i}: got {kind:?}/{alert}"));
        }
    }
    wrong
}

#[test]
fn the_policy_fixture_holds_and_one_flipped_star_breaks_it() {
    assert_eq!(run_policy(&POLICY), Vec::<String>::new());
    // The control: the 1-star upgrade read as 0 stars must fail the fixture.
    let mut flipped = POLICY;
    flipped[0].2 = 0;
    assert_eq!(
        run_policy(&flipped),
        vec!["case 0: got Some(\"upgraded_to_plp\")/false".to_string()]
    );
}

#[test]
fn every_alert_class_sf_gene_is_in_the_sensitive_set() {
    let sf = acmg_sf_genes();
    let sensitive = sensitive_genes();
    assert!(sf.iter().all(|g| sensitive.contains(g)));
    // ACMG SF v3.3 cancer (28) and cardiovascular (41, with PLN) genes.
    assert_eq!(sf.len(), 69, "{sf:?}");
    assert!(is_sf_gene(Some("PLN")) && is_sf_gene(Some("brca2")) && !is_sf_gene(Some("APOE")));
}

#[test]
fn a_withheld_alert_names_nothing_in_either_language() {
    let old = Before {
        class: "plp",
        stars: Some(3),
    };
    let t = clinvar::EventText {
        gene: Some("BRCA1"),
        old: Some(&old),
        new_class: "vus",
        new_stars: 1,
        withheld: true,
        unconfirmed: true,
        not_in_previous_release: false,
    };
    for lang in ["en", "es"] {
        let s = summary(&t, lang);
        assert!(
            !s.contains("BRCA1") && !s.contains("pathogen") && !s.contains("patogén"),
            "{s}"
        );
    }
}

/// The exit criterion on this box: a household of 4 genomes against a 3M-record synthetic release in
/// under 5 minutes with a peak RSS under 500 MB. Run with
/// `cargo test -p ownhealth-genome --release --test clinvar -- --ignored household_of_four`.
#[test]
#[ignore = "perf: writes about 300 MB of synthetic files"]
fn household_of_four_genomes_against_a_3m_record_release() -> R {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir()?;
    let contigs: Vec<String> = (1..=22)
        .map(|i| i.to_string())
        .chain(["X".into(), "Y".into(), "MT".into()])
        .collect();
    let per_contig = 3_000_000 / contigs.len() as i64 + 1;
    let rel = dir.path().join("clinvar.vcf.gz");
    {
        let mut w = bgzf::io::Writer::new(std::io::BufWriter::new(std::fs::File::create(&rel)?));
        writeln!(
            w,
            "##fileformat=VCFv4.1\n##fileDate=20261005\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO"
        )?;
        let sigs = [
            ("Benign", MULTI),
            ("Uncertain_significance", SINGLE),
            ("Likely_pathogenic", SINGLE),
        ];
        let mut vid = 1;
        for c in &contigs {
            for i in 0..per_contig {
                let (sig, rev) = sigs[(vid % 3) as usize];
                writeln!(
                    w,
                    "{c}\t{}\t{vid}\tA\tG\t.\t.\tALLELEID={vid};CLNDISDB=MedGen:CN169374;CLNDN=not_specified;\
                     CLNREVSTAT={rev};CLNSIG={sig};CLNVC=single_nucleotide_variant;GENEINFO=SYNTH{}:1;\
                     MC=SO:0001583|missense_variant;ORIGIN=1",
                    100 + i * 50,
                    vid % 500
                )?;
                vid += 1;
            }
        }
        w.finish()?;
    }
    // Four genomes of 1.2M calls each, one in three on a ClinVar position.
    let mut genomes = Vec::new();
    for g in 0..4 {
        let p = dir.path().join(format!("g{g}.vcf.gz"));
        let mut w = bgzf::io::Writer::new(std::io::BufWriter::new(std::fs::File::create(&p)?));
        writeln!(
            w,
            "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tS{g}"
        )?;
        for c in &contigs {
            for i in 0..(1_200_000 / contigs.len() as i64) {
                let pos = if i % 3 == 0 { 100 + i * 50 } else { 125 + i * 50 };
                writeln!(
                    w,
                    "chr{}\t{pos}\t.\tA\tG\t50\tPASS\t.\tGT:DP:GQ\t0/1:30:60",
                    if c == "MT" { "M" } else { c }
                )?;
            }
        }
        w.finish()?;
        genomes.push(p);
    }
    let peak = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampler = {
        let (peak, stop) = (peak.clone(), stop.clone());
        let pid = std::process::id().to_string();
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok(o) = std::process::Command::new("ps")
                    .args(["-o", "rss=", "-p", &pid])
                    .output()
                {
                    let kb: u64 = String::from_utf8_lossy(&o.stdout).trim().parse().unwrap_or(0);
                    peak.fetch_max(kb, std::sync::atomic::Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    };
    let t = Instant::now();
    let mut total = 0;
    for (g, p) in genomes.iter().enumerate() {
        let mut person = VcfAlleles::open(p, &format!("g{g}"))?;
        let (_, carried) = carried_records(&rel, &mut person)?;
        assert!(!carried.is_empty());
        total += carried.len();
    }
    let took = t.elapsed();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = sampler.join();
    let rss_mb = peak.load(std::sync::atomic::Ordering::Relaxed) / 1024;
    eprintln!("4 genomes x 3M records: {took:?}, {total} carried, peak RSS {rss_mb} MB");
    assert!(took < Duration::from_secs(300), "{took:?}");
    assert!(rss_mb < 500, "{rss_mb} MB");
    Ok(())
}

#[tokio::test]
async fn mixed_assays_and_bases_record_compared_state() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_alex(&e, &mut c).await?;
    e.seed(&mut c, "alex", &alex_chip(), &[]).await?;
    let before = clinvar::list_dataset_comparisons(&mut c, e.profile("alex")).await?;
    assert_eq!(before.len(), 2, "{before:?}");
    assert!(
        before
            .iter()
            .all(|d| d.state == "awaiting_comparison" && d.basis.is_none() && d.last_compared_release.is_none())
    );

    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;

    let after = clinvar::list_dataset_comparisons(&mut c, e.profile("alex")).await?;
    assert_eq!(after.len(), 2, "{after:?}");
    let wgs = after
        .iter()
        .find(|d| d.assay == "wgs")
        .ok_or_else(|| anyhow::anyhow!("missing wgs"))?;
    let chip = after
        .iter()
        .find(|d| d.assay == "chip")
        .ok_or_else(|| anyhow::anyhow!("missing chip"))?;
    assert_eq!(wgs.state, "compared");
    assert_eq!(wgs.basis.as_deref(), Some("vcf"));
    assert_eq!(wgs.last_compared_release, NaiveDate::from_ymd_opt(2026, 10, 5));
    assert_eq!(chip.state, "compared");
    assert_eq!(chip.basis.as_deref(), Some("facts_only"));
    assert_eq!(chip.last_compared_release, NaiveDate::from_ymd_opt(2026, 10, 5));
    Ok(())
}

#[tokio::test]
async fn superseded_dataset_contributes_history_without_duplicating_alerts_and_retracted_is_excluded() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    // Seed v1 then v2 of the same sample so v1 becomes superseded and v2 is current.
    let v1 = alex_chip();
    e.seed(&mut c, "alex", &v1, &[]).await?;
    let mut v2 = alex_chip();
    v2["provenance"]["version"] = json!("1.5.0");
    e.seed(&mut c, "alex", &v2, &[]).await?;
    // Seed a third sample and retract it.
    let mut v3 = alex_chip();
    v3["subject"]["sample_id"] = json!("AR-CHIP-RET");
    v3["provenance"]["version"] = json!("1.6.0");
    let (ret_doc, _) = e.seed(&mut c, "alex", &v3, &[]).await?;
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(ret_doc)
        .execute(&mut *c)
        .await?;

    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;

    let datasets = clinvar::list_dataset_comparisons(&mut c, e.profile("alex")).await?;
    assert_eq!(datasets.len(), 2, "retracted dataset must be excluded: {datasets:?}");
    let current = datasets
        .iter()
        .find(|d| d.lifecycle == "current")
        .ok_or_else(|| anyhow::anyhow!("missing current"))?;
    let superseded = datasets
        .iter()
        .find(|d| d.lifecycle == "superseded")
        .ok_or_else(|| anyhow::anyhow!("missing superseded"))?;
    assert_eq!(current.state, "compared");
    assert_eq!(superseded.state, "compared");
    assert_eq!(superseded.last_compared_release, NaiveDate::from_ymd_opt(2026, 10, 12));

    // Superseded dataset emitted history events with alerted=false and created no duplicate review items.
    let sup_events: Vec<(i64, bool)> =
        sqlx::query_as("select variation_id, alerted from genome_event where dataset_id = $1 order by variation_id")
            .bind(superseded.id)
            .fetch_all(&mut *c)
            .await?;
    assert!(
        !sup_events.is_empty(),
        "superseded dataset should record ClinVar history"
    );
    assert!(
        sup_events.iter().all(|(_, alerted)| !alerted),
        "superseded events must not alert: {sup_events:?}"
    );

    let items = alert_for(&mut c, e.profile("alex"), "upgraded_to_plp").await?;
    assert_eq!(
        items.len(),
        1,
        "only the current dataset should raise a review alert: {items:?}"
    );
    Ok(())
}

#[tokio::test]
async fn per_dataset_failure_retains_last_successful_release_and_unsupported_build_is_marked() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    seed_family(&e, &mut c).await?;
    // Mark Lucia's dataset as GRCh37 (unsupported by the GRCh38 ClinVar VCF).
    sqlx::query("update genome_dataset set build = 'GRCh37' where profile_id = $1")
        .bind(e.profile("lucia"))
        .execute(&mut *c)
        .await?;

    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    let two = write_release(e.dir.path(), "two.vcf", "20261012", &release_two(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;

    let lucia = clinvar::list_dataset_comparisons(&mut c, e.profile("lucia")).await?;
    assert_eq!(lucia[0].state, "unsupported");
    assert_eq!(lucia[0].basis, None);
    assert_eq!(lucia[0].last_compared_release, None);

    let alex_before = clinvar::list_dataset_comparisons(&mut c, e.profile("alex")).await?;
    assert_eq!(alex_before[0].state, "compared");
    assert_eq!(
        alex_before[0].last_compared_release,
        NaiveDate::from_ymd_opt(2026, 10, 5)
    );

    // Break Alex's calls VCF before the second release: Alex becomes failed but retains 2026-10-05;
    // Sam still advances to 2026-10-12.
    unsort_alex_calls(&e, &mut c).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;

    let alex_after = clinvar::list_dataset_comparisons(&mut c, e.profile("alex")).await?;
    assert_eq!(alex_after[0].state, "failed");
    assert_eq!(alex_after[0].basis.as_deref(), Some("vcf"));
    assert_eq!(
        alex_after[0].last_compared_release,
        NaiveDate::from_ymd_opt(2026, 10, 5),
        "last successful release must be retained when a later release fails"
    );

    let sam_after = clinvar::list_dataset_comparisons(&mut c, e.profile("sam")).await?;
    assert_eq!(sam_after[0].state, "compared");
    assert_eq!(
        sam_after[0].last_compared_release,
        NaiveDate::from_ymd_opt(2026, 10, 12)
    );
    Ok(())
}

/// A second made-up variant of the same gene.
const DPYD_OTHER: (&str, i64, &str, &str) = ("1", 97515787, "A", "C");

/// A made-up DPYD finding of a child. A carrier one is kept back.
fn made_up(category: &str, at: (&str, i64, &str, &str), vid: Option<i64>) -> Value {
    let chrom = format!("chr{}", at.0);
    let vrs = synthetic::vrs_id(&chrom, at.1, at.2, at.3);
    let mut site = json!({"chrom": chrom, "pos": at.1, "ref": at.2, "alt": at.3, "vrs_id": vrs,
                          "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}});
    if let Some(vid) = vid {
        site["clinvar_variation_id"] = json!(vid);
    }
    let key = if category == "pgx" { "DPYD" } else { vrs.as_str() };
    let mut fact = json!({
        "id": ownhealth_genome::fact_id(category, "DPYD", key), "category": category, "gene": "DPYD",
        "variants": [site], "summary": "A made-up finding.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"}});
    if category == "pgx" {
        fact["value"] = json!({"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"});
    } else {
        fact["evidence"]["clinvar_stars"] = json!(2);
        fact["condition"] = json!({"name": "A made-up condition", "inheritance": "AD"});
    }
    fact
}

/// The findings of a child's file, the releases it is compared with one after the other, and what happens between.
struct Story<'a> {
    /// The finding that shows.
    shown: Value,
    /// A finding that the minor rule keeps back.
    kept_back: Option<Value>,
    releases: Vec<Vec<Cv<'a>>>,
    /// Each finding is withdrawn before release `.1` and restored before release `.2`, both counted from 0.
    away: Vec<(Value, usize, usize)>,
    /// The first comparison was made by a version that kept no place for a record.
    no_place: bool,
}

impl Story<'_> {
    /// What the child's guardian can see: each change with whether it raised an alert.
    async fn changes(&self) -> anyhow::Result<Vec<Value>> {
        self.changes_of(None).await
    }

    /// The same for a person who comes of age before release `grown`: then every change shows.
    async fn changes_of(&self, grown: Option<usize>) -> anyhow::Result<Vec<Value>> {
        let e = env().await?;
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!([self.shown]);
        if let Some(other) = &self.kept_back {
            doc["facts"] = json!([self.shown, other]);
        }
        e.seed(&mut c, "lucia", &doc, &[]).await?;
        let shows: Vec<String> = sqlx::query_scalar(
            "select fact_id from genome_finding where profile_id = $1 and not (sensitive or adult_onset or carrier)",
        )
        .bind(lucia)
        .fetch_all(&mut *c)
        .await?;
        assert_eq!(json!(shows), json!([self.shown["id"]]));
        for (n, rows) in self.releases.iter().enumerate() {
            if grown == Some(n) {
                sqlx::query("update profile set birth_date = (now() - interval '30 years')::date where id = $1")
                    .bind(lucia)
                    .execute(&mut *c)
                    .await?;
            }
            for (fact, from, to) in &self.away {
                let id = fact["id"].as_str().unwrap_or_default();
                if n == *from {
                    ownhealth_genome::withdrawal::withdraw(&mut c, lucia, id, "a lab artefact", None).await?;
                }
                if n == *to {
                    let withdrawal: Uuid = sqlx::query_scalar(
                        "select id from genome_finding_withdrawal where profile_id = $1 and fact_id = $2",
                    )
                    .bind(lucia)
                    .bind(id)
                    .fetch_one(&mut *c)
                    .await?;
                    ownhealth_genome::withdrawal::restore(&mut c, lucia, id, withdrawal, None).await?;
                }
            }
            let day = format!("202610{:02}", 5 + 7 * n);
            let release = write_release(e.dir.path(), &format!("{day}.vcf"), &day, rows, false)?;
            clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
            if self.no_place && n == 0 {
                sqlx::query(
                    "update clinvar_carried set chrom = null, pos = null, ref_allele = null, alt_allele = null",
                )
                .execute(&mut *c)
                .await?;
                // that version kept no waiting class of each finding either
                sqlx::raw_sql("delete from clinvar_finding_state; delete from clinvar_finding_baseline")
                    .execute(&mut *c)
                    .await?;
            }
        }
        Ok(sqlx::query_scalar(
            "select jsonb_build_object('to', e.release_to, 'kind', e.kind, 'old', e.old, 'alerted', e.alerted, \
             'item', exists (select 1 from review_item r join genome_event o on o.id = r.ref_id \
             where o.dataset_id = e.dataset_id and o.variation_id = e.variation_id and o.release_to = e.release_to \
             and (o.id = e.id or e.alerted))) from genome_event e \
             where e.profile_id = $1 and ($2 or not (e.sensitive or e.adult_onset or e.carrier)) \
             and not exists (select 1 from genome_event_reader r where r.event_id = e.id and r.minor = $2) \
             order by e.release_to",
        )
        .bind(lucia)
        .bind(grown.is_some())
        .fetch_all(&mut *c)
        .await?)
    }
}

/// The record of the made-up variant in one release.
fn dpyd<'a>(significance: &'a str, review: &'a str) -> Vec<Cv<'a>> {
    vec![cv(DPYD_REF, 900040, significance, review, "DPYD")]
}

/// A release without that record.
fn without_dpyd() -> Vec<Cv<'static>> {
    vec![cv(MTHFR, 3520, "Benign", SINGLE, "MTHFR")]
}

/// Each change as its release, its kind and whether it is in the inbox.
fn told(changes: &[Value]) -> Vec<(&str, &str, bool)> {
    changes
        .iter()
        .map(|c| {
            assert_eq!(c["alerted"], c["item"], "{c}");
            (
                c["to"].as_str().unwrap_or_default(),
                c["kind"].as_str().unwrap_or_default(),
                c["item"] == true,
            )
        })
        .collect()
}

/// A finding of a child that shows is judged from itself alone (#576): the first comparison and a later downgrade
/// raise the same alerts, whether or not a finding that the minor rule keeps back cites the same variant.
#[tokio::test]
async fn a_finding_kept_back_does_not_decide_the_change_of_one_that_shows() -> R {
    let mut story = Story {
        shown: made_up("pgx", DPYD_REF, None),
        kept_back: None,
        releases: vec![dpyd("Pathogenic", MULTI), dpyd("Uncertain_significance", MULTI)],
        away: vec![],
        no_place: false,
    };
    let alone = story.changes().await?;
    assert_eq!(
        told(&alone),
        [
            ("2026-10-05", "upgraded_to_plp", true),
            ("2026-10-12", "downgraded_from_plp", true)
        ]
    );
    story.kept_back = Some(made_up("carrier", DPYD_REF, Some(900040)));
    assert_eq!(story.changes().await?, alone);
    Ok(())
}

/// A record that the person has only through a finding kept back is no news for the one that shows, also when both
/// name the record: the release has it at the other finding's variant.
#[tokio::test]
async fn a_record_only_a_finding_kept_back_brings_in_adds_no_change() -> R {
    let mut story = Story {
        shown: made_up("monogenic_pathogenic", DPYD_REF, Some(900040)),
        kept_back: None,
        releases: vec![vec![cv(DPYD_OTHER, 900040, "Uncertain_significance", MULTI, "DPYD")]],
        away: vec![],
        no_place: false,
    };
    assert_eq!(story.changes().await?, Vec::<Value>::new());
    story.kept_back = Some(made_up("carrier", DPYD_OTHER, Some(900040)));
    assert_eq!(story.changes().await?, Vec::<Value>::new());
    Ok(())
}

/// A change made while the finding that shows was withdrawn is told after its restore, also when a finding that is
/// kept back cites the same variant and was never withdrawn.
#[tokio::test]
async fn a_finding_kept_back_does_not_use_up_a_change_made_during_a_withdrawal() -> R {
    let shown = made_up("pgx", DPYD_REF, None);
    let mut story = Story {
        shown: shown.clone(),
        kept_back: None,
        releases: vec![
            dpyd("Benign", MULTI),
            dpyd("Likely_pathogenic", MULTI),
            dpyd("Likely_pathogenic", MULTI),
        ],
        away: vec![(shown, 1, 2)],
        no_place: false,
    };
    let alone = story.changes().await?;
    assert_eq!(told(&alone), [("2026-10-19", "upgraded_to_plp", true)]);
    story.kept_back = Some(made_up("carrier", DPYD_REF, Some(900040)));
    assert_eq!(story.changes().await?, alone);
    Ok(())
}

/// The number of a record that only a finding kept back names gives the one that shows no earlier class: withdrawn
/// before the first comparison and restored after it, it gets a silent line and no alert.
#[tokio::test]
async fn the_record_number_of_a_finding_kept_back_sets_no_earlier_class() -> R {
    let shown = made_up("monogenic_pathogenic", DPYD_REF, None);
    let mut story = Story {
        shown: shown.clone(),
        kept_back: None,
        releases: vec![without_dpyd(), dpyd("Uncertain_significance", SINGLE)],
        away: vec![(shown, 0, 1)],
        no_place: false,
    };
    let alone = story.changes().await?;
    assert_eq!(
        told(&alone),
        [("2026-10-12", "new_assertion_on_carried_variant", false)]
    );
    story.kept_back = Some(made_up("carrier", DPYD_REF, Some(900040)));
    assert_eq!(story.changes().await?, alone);
    Ok(())
}

/// A record stored without its place is kept through a release that omits it when a withdrawn finding may cite it.
/// A withdrawn finding that is kept back does not count for that when one that shows is known by its alleles alone.
#[tokio::test]
async fn a_withdrawn_finding_kept_back_holds_no_record_without_a_place() -> R {
    let mut story = Story {
        shown: made_up("pgx", DPYD_REF, None),
        kept_back: None,
        releases: vec![dpyd("Pathogenic", MULTI), without_dpyd(), dpyd("Pathogenic", MULTI)],
        away: vec![],
        no_place: true,
    };
    let alone = story.changes().await?;
    assert_eq!(
        told(&alone),
        [
            ("2026-10-05", "upgraded_to_plp", true),
            ("2026-10-19", "upgraded_to_plp", true)
        ]
    );
    for other in [
        made_up("carrier", DPYD_OTHER, None),
        made_up("carrier", DPYD_REF, Some(900040)),
    ] {
        story.kept_back = Some(other.clone());
        story.away = vec![(other, 1, 99)];
        assert_eq!(story.changes().await?, alone);
    }
    Ok(())
}

/// The same record, and the finding that is kept back is withdrawn while two releases omit it. What the comparison
/// knew before stays on file without showing: the guardians see what they would see without that finding, after every
/// release. When the person is of age and the finding is restored, the change since then is told.
#[tokio::test]
async fn a_change_during_the_withdrawal_of_a_finding_kept_back_is_told_once_the_person_is_of_age() -> R {
    let story = |kept_back: Option<Value>, back: usize, last: usize| Story {
        shown: made_up("pgx", DPYD_REF, None),
        away: kept_back.clone().map(|f| (f, 1, back)).into_iter().collect(),
        kept_back,
        releases: vec![
            dpyd("Pathogenic", MULTI),
            without_dpyd(),
            without_dpyd(),
            dpyd("Uncertain_significance", MULTI),
        ]
        .into_iter()
        .take(last)
        .collect(),
        no_place: true,
    };
    for other in [
        made_up("carrier", DPYD_OTHER, None),
        made_up("carrier", DPYD_REF, Some(900040)),
    ] {
        for last in 1..=4 {
            let alone = story(None, 99, last).changes().await?;
            for back in [3, 99] {
                let seen = story(Some(other.clone()), back, last).changes().await?;
                assert_eq!(seen, alone, "after release {last}, restored before {back}");
            }
        }
        let grown = story(Some(other.clone()), 3, 4).changes_of(Some(3)).await?;
        let later = told(&grown).last().copied();
        assert_eq!(later, Some(("2026-10-26", "downgraded_from_plp", true)), "{grown:?}");

        // the record returned with its new class while the rule still applied
        let returned = |kept_back: Option<Value>| Story {
            releases: vec![
                dpyd("Pathogenic", MULTI),
                without_dpyd(),
                dpyd("Uncertain_significance", MULTI),
                dpyd("Uncertain_significance", MULTI),
            ],
            ..story(kept_back, 3, 0)
        };
        let alone = returned(None).changes().await?;
        assert_eq!(returned(Some(other.clone())).changes().await?, alone);
        let grown = returned(Some(other.clone())).changes_of(Some(3)).await?;
        let later = told(&grown).last().copied();
        assert_eq!(
            later,
            Some(("2026-10-19", "downgraded_from_plp", true)),
            "returned: {grown:?}"
        );
    }
    Ok(())
}

/// While a finding that shows is withdrawn, a release has its record only at the variant of a finding kept back. For
/// the guardians the release omits the record, so what was known before stays, and the later change raises its alert.
#[tokio::test]
async fn a_record_at_the_variant_of_a_finding_kept_back_leaves_the_other_baseline() -> R {
    let shown = made_up("pgx", DPYD_REF, None);
    let elsewhere = || vec![cv(DPYD_OTHER, 900040, "Benign", MULTI, "DPYD")];
    for early in [true, false] {
        let story = |kept_back: Option<Value>| Story {
            shown: shown.clone(),
            away: vec![(shown.clone(), 1, 3)],
            kept_back,
            releases: vec![
                dpyd("Pathogenic", MULTI),
                if early { elsewhere() } else { dpyd("Pathogenic", MULTI) },
                elsewhere(),
                dpyd("Uncertain_significance", MULTI),
            ],
            no_place: false,
        };
        let alone = story(None).changes().await?;
        let last = told(&alone).last().copied();
        assert_eq!(last, Some(("2026-10-26", "downgraded_from_plp", true)), "{alone:?}");
        let seen = story(Some(made_up("carrier", DPYD_OTHER, None))).changes().await?;
        assert_eq!(seen, alone, "the other record, early {early}");
    }
    Ok(())
}

/// Two people with the same finding that shows, and one of them also has a withdrawn one that is kept back. The
/// record stands at the variant of the one or the other. What was known of the hidden finding is no baseline of the
/// one that shows, and it is not lost either: its change is told once, when the person is of age.
#[tokio::test]
async fn the_baselines_of_a_finding_that_shows_and_of_one_kept_back_stay_apart() -> R {
    let shown = made_up("pgx", DPYD_REF, None);
    let hidden = made_up("carrier", DPYD_OTHER, None);
    let here = |class: &'static str| dpyd(class, MULTI);
    let there = |class: &'static str| vec![cv(DPYD_OTHER, 900040, class, MULTI, "DPYD")];
    let vus = "Uncertain_significance";
    // the releases; when the finding that shows is away; when the hidden one is; what each person's guardian is
    // told last; what the person with both findings reads last when of age before the last release
    let cases = [
        (
            "no baseline for the other",
            vec![here("Pathogenic"), there("Pathogenic"), here("Pathogenic")],
            None,
            (1, 99),
            Some(("2026-10-19", "upgraded_to_plp", true)),
            None,
        ),
        (
            "kept until of age",
            vec![there("Pathogenic"), there("Pathogenic"), here(vus), here(vus)],
            None,
            (1, 3),
            Some(("2026-10-19", "new_assertion_on_carried_variant", false)),
            Some(("2026-10-19", "downgraded_from_plp", true)),
        ),
        (
            "used up by its own change",
            vec![there("Pathogenic"), there("Pathogenic"), there(vus), there(vus)],
            None,
            (1, 2),
            None,
            Some(("2026-10-19", "downgraded_from_plp", false)),
        ),
        (
            "the older one stays",
            vec![there("Pathogenic"), there("Benign"), without_dpyd(), there(vus)],
            None,
            (1, 3),
            None,
            Some(("2026-10-26", "downgraded_from_plp", true)),
        ),
        (
            "gives way to the other",
            vec![there("Pathogenic"), here("Pathogenic"), without_dpyd(), here(vus)],
            Some((2, 3)),
            (0, 99),
            Some(("2026-10-26", "downgraded_from_plp", true)),
            None,
        ),
    ];
    for (what, releases, shown_away, (from, to), last, of_age) in cases {
        let story = |kept_back: Option<Value>| Story {
            shown: shown.clone(),
            away: shown_away
                .map(|(from, to)| (shown.clone(), from, to))
                .into_iter()
                .chain(kept_back.clone().map(|f| (f, from, to)))
                .collect(),
            kept_back,
            releases: releases.clone(),
            no_place: false,
        };
        let alone = story(None).changes().await?;
        assert_eq!(told(&alone).last().copied(), last, "{what}, alone: {alone:?}");
        let both = story(Some(hidden.clone()));
        assert_eq!(both.changes().await?, alone, "{what}, the guardian");
        if of_age.is_some() {
            let grown = both.changes_of(Some(3)).await?;
            assert_eq!(told(&grown).last().copied(), of_age, "{what}, of age: {grown:?}");
        }
    }
    Ok(())
}

/// Two made-up variants where no gene of the rule lies.
const SYNTH: (&str, i64, &str, &str) = ("3", 1_000_700, "C", "T");
const SYNTH_OTHER: (&str, i64, &str, &str) = ("3", 1_000_600, "C", "T");

/// A made-up finding at one of them. The one of SYNTH3 shows. One of DPYD, a gene of the carrier panel, is kept back.
fn synth(gene: &str, at: (&str, i64, &str, &str), vid: Option<i64>) -> Value {
    let category = "monogenic_pathogenic";
    let mut fact = made_up(category, at, vid);
    let vrs = fact["variants"][0]["vrs_id"].as_str().unwrap_or_default().to_string();
    fact["id"] = json!(ownhealth_genome::fact_id(category, gene, &vrs));
    fact["gene"] = json!(gene);
    fact
}

/// `clinvar_now` of the one finding of Lucia that shows, for a reader under the minor rule and for one without it.
async fn now_of_shown(e: &Env, c: &mut PgConnection) -> anyhow::Result<[Value; 2]> {
    let lucia = e.profile("lucia");
    let shown = synth("SYNTH3", SYNTH, Some(900040));
    let mut now = [Value::Null, Value::Null];
    for (value, minor) in now.iter_mut().zip([true, false]) {
        let gate = Gate::new(false, minor);
        let mut found = list_findings(&mut *c, lucia, &gate, &FindingsQuery::default()).await?;
        clinvar::attach_now(&mut *c, lucia, date("2026-12-01"), &gate, &mut found).await?;
        let findings = found["findings"].as_array().into_iter().flatten();
        let own: Vec<&Value> = findings.filter(|f| f["id"] == shown["id"]).collect();
        assert_eq!(own.len(), 1, "{found}");
        *value = own[0]["clinvar_now"].clone();
    }
    Ok(now)
}

/// Without a calls VCF the findings alone bring a record in. The current classification of a finding that shows comes
/// from its own variant: a finding kept back changes nothing, wherever the release has the record.
#[tokio::test]
async fn the_current_class_of_a_finding_that_shows_never_comes_from_one_kept_back() -> R {
    let shown = synth("SYNTH3", SYNTH, Some(900040));
    let own = || cv(SYNTH, 900040, "Likely_pathogenic", MULTI, "SYNTH3");
    let elsewhere = || cv(SYNTH_OTHER, 900040, "Benign", SINGLE, "SYNTH3");
    let class = |now: &Value| now["class"].as_str().map(str::to_string);
    let mut plp = None;
    for (what, rows, own_value) in [
        ("own site", vec![own()], true),
        ("other site", vec![elsewhere()], false),
        ("both sites", vec![elsewhere(), own()], true),
    ] {
        let mut seen = Vec::new();
        for kept_back in [None, Some(synth("DPYD", SYNTH_OTHER, None))] {
            let e = env().await?;
            let mut c = e.conn().await?;
            let mut doc = synthetic::lucia_facts();
            doc["facts"] = json!([shown]);
            if let Some(other) = &kept_back {
                doc["facts"] = json!([shown, other]);
            }
            e.seed(&mut c, "lucia", &doc, &[]).await?;
            let release = write_release(e.dir.path(), "one.vcf", "20261005", &rows, false)?;
            clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
            let [minor, adult] = now_of_shown(&e, &mut c).await?;
            // without the rule the record counts wherever it stands
            assert_eq!(
                adult.is_null(),
                !own_value && kept_back.is_none(),
                "{what}, adult: {adult}"
            );
            seen.push(minor);
        }
        assert_eq!(seen[0], seen[1], "now, {what}");
        assert_eq!(!seen[0].is_null(), own_value, "now, {what}: {}", seen[0]);
        if what == "own site" {
            plp = class(&seen[0]);
        }
        if own_value {
            assert_eq!(class(&seen[1]), plp, "now, {what}");
        }
    }
    assert!(plp.is_some());
    Ok(())
}

/// With two files, a minor's finding takes the newest record among those of findings that show, not the newest of all.
#[tokio::test]
async fn the_current_class_comes_from_the_newest_file_whose_finding_shows() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!([synth("SYNTH3", SYNTH, Some(900040))]);
    e.seed(&mut c, "lucia", &doc, &[]).await?;
    // the second file has only findings kept back: one at the same variant and one at another
    doc["subject"]["sample_id"] = json!("SECOND");
    doc["facts"] = json!([synth("DPYD", SYNTH, None), synth("DPYD", SYNTH_OTHER, None)]);
    e.seed(&mut c, "lucia", &doc, &[]).await?;
    for (gene, day, site) in [
        ("SYNTH3", "2026-10-05", SYNTH),
        ("DPYD", "2026-10-12", SYNTH),
        ("DPYD", "2026-10-12", SYNTH_OTHER),
    ] {
        let stored = sqlx::query(
            "insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars, chrom, \
             pos, ref_allele, alt_allele) select distinct f.dataset_id, $3::date, 900040::bigint, 'SYNTH3', \
             'Likely_pathogenic', 1::smallint, $4, $5::bigint, $6, $7 from genome_finding f \
             where f.profile_id = $1 and f.gene = $2 on conflict (dataset_id, variation_id) do update \
             set chrom = excluded.chrom, pos = excluded.pos, ref_allele = excluded.ref_allele, \
             alt_allele = excluded.alt_allele",
        )
        .bind(e.profile("lucia"))
        .bind(gene)
        .bind(day)
        .bind(site.0)
        .bind(site.1)
        .bind(site.2)
        .bind(site.3)
        .execute(&mut *c)
        .await?;
        assert_eq!(stored.rows_affected(), 1);
        let [minor, adult] = now_of_shown(&e, &mut c).await?;
        assert_eq!(minor["release"], "2026-10-05", "second file at {site:?}: {minor}");
        assert_eq!(adult["release"], day, "{adult}");
    }
    Ok(())
}

/// One step in the years of a made-up person. A step about a finding the person does not have does nothing.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// The next ClinVar release has the record at this variant, with this class.
    Release((&'static str, i64, &'static str, &'static str), &'static str),
    /// The next release has the record more than once.
    Rows(&'static [Row]),
    /// The next release does not have the record.
    Without,
    /// As if the guardian had never been told anything: no change that shows, and no alert, is on file.
    Undelivered,
    /// The guardian was told of the second release that A went up, as main tells it.
    Delivered,
    /// Every alert so far is dismissed.
    Dismissed,
    /// The reader dismisses the alerts that they have now.
    DismissShown,
    /// A finding is withdrawn or restored.
    Away(&'static str),
    Back(&'static str),
    /// An app from before migration 1906 withdraws the first finding, which hides the second one.
    OldAppAway(&'static str, &'static str),
    /// The date of birth says that the person is of age, or a child.
    Grown,
    Child,
    /// The household's age of majority. The person is a child of a few years.
    Majority(i32),
    /// The app starts and checks the stored flags again.
    Start,
    /// The person with B also has a change on file that is kept back and names A, the finding that shows.
    HiddenChangeOfA,
    /// All that an app from before migration 1906 left on file. `places`: it stored where a record stands.
    OldApp {
        places: bool,
    },
    /// The same for the last release: from before migration 1897, it stored neither the finding of a change nor a place.
    LastRelease,
}
use Step::{
    Away, Back, Child, Delivered, DismissShown, Dismissed, Grown, HiddenChangeOfA, LastRelease, Majority, OldApp,
    OldAppAway, Release, Rows, Start, Undelivered, Without,
};

/// A variant: chromosome, position and both alleles.
type At = (&'static str, i64, &'static str, &'static str);

/// A row of a release: its variant and its class.
type Row = (At, &'static str);

/// What else differs between two people with the same findings and steps.
#[derive(Clone, Copy, Debug, Default)]
struct World {
    /// The genome has a calls VCF with both variants, whatever the findings are.
    vcf: bool,
    /// A and B change places, so the hidden variant comes first in a release.
    swapped: bool,
    /// The rows of one record come in the other order.
    backwards: bool,
    /// The gene that ClinVar names. None: the gene of the findings.
    gene: Option<&'static str>,
    /// A and B are at two variants outside every list of genes.
    unlisted: bool,
}

impl World {
    fn at(self, at: At) -> At {
        let at = match at {
            ONE if self.swapped => TWO,
            TWO if self.swapped => ONE,
            other => other,
        };
        match at {
            ONE if self.unlisted => SYNTH,
            TWO if self.unlisted => SYNTH_OTHER,
            other => other,
        }
    }
}

fn is_release(step: &Step) -> bool {
    matches!(step, Release(..) | Rows(_) | Without)
}

const PLP: &str = "Pathogenic";
const VUS: &str = "Uncertain_significance";
const BLB: &str = "Benign";
/// Two variants of one gene of the carrier panel. Together they show; when one is withdrawn, the other is kept back.
const PAIR_ONE: (&str, i64, &str, &str) = ("6", 26_092_913, "G", "A");
const PAIR_TWO: (&str, i64, &str, &str) = ("6", 26_091_128, "C", "G");

/// The findings by name. A shows. B is kept back. C and D show each other.
fn cast(names: &[&'static str], w: World) -> Vec<(&'static str, Value)> {
    let pair = |at: (&str, i64, &str, &str)| {
        let mut fact = synth("HFE", at, None);
        fact["condition"]["inheritance"] = json!("AR");
        fact
    };
    names
        .iter()
        .map(|name| {
            let fact = match *name {
                "A" => made_up("pgx", w.at(DPYD_REF), None),
                // off the list of places only the name of a carrier gene hides a finding
                "B" if w.unlisted => synth("DPYD", w.at(DPYD_OTHER), None),
                "B" => made_up("carrier", w.at(DPYD_OTHER), None),
                "C" => pair(PAIR_ONE),
                _ => pair(PAIR_TWO),
            };
            (*name, fact)
        })
        .collect()
}

/// What the reader of the person has after one step.
#[derive(Debug, Clone, PartialEq)]
struct Read {
    minor: bool,
    /// Each change: release, record, earlier release, kind, both classes, its finding and whether it alerts.
    entries: Vec<Value>,
    /// Each alert with its words, and the release of the change it tells of.
    alerts: Vec<Value>,
}

async fn live(names: &[&'static str], steps: &[Step]) -> anyhow::Result<Vec<Read>> {
    live_in(World::default(), names, steps).await
}

/// Live through `steps`, and read after each one. Every release is compared a second time, which must change nothing.
async fn live_in(w: World, names: &[&'static str], steps: &[Step]) -> anyhow::Result<Vec<Read>> {
    live_on(&env().await?, w, names, steps).await
}

async fn live_on(e: &Env, w: World, names: &[&'static str], steps: &[Step]) -> anyhow::Result<Vec<Read>> {
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let facts = cast(names, w);
    let id = |name: &str| {
        let own = facts.iter().find(|(n, _)| *n == name);
        own.and_then(|(_, f)| f["id"].as_str()).map(str::to_string)
    };
    let mut doc = synthetic::lucia_facts();
    let own: Vec<Value> = facts.iter().map(|(_, f)| f.clone()).collect();
    if own.is_empty() {
        // a file has a finding: this one is about something else
        doc["facts"] = json!([made_up("pgx", ("4", 1_000_800, "C", "T"), None)]);
    } else {
        doc["facts"] = json!(own);
    }
    let mut files = Vec::new();
    if w.vcf {
        // every release has a record at the last one, so that an older app kept a row also without the other record
        let calls = [w.at(ONE), w.at(TWO), MTHFR]
            .map(|(chrom, pos, r, a)| VcfRow::new(&format!("chr{chrom}"), pos, r, a, "0/1"));
        files.push(("calls_vcf".to_string(), write_vcf("LR-01.vcf.gz", &calls, "LR-01")?));
    }
    let owner = ownhealth_core::blobs::BlobOwner::Reference;
    let (doc, attached) = synthetic::with_files(&doc, &e.blobs, owner, &files)?;
    e.seed(&mut c, "lucia", &doc, &attached).await?;
    let mut out = Vec::new();
    let mut day = 0;
    for (n, step) in steps.iter().enumerate() {
        match *step {
            Release(..) | Rows(_) | Without => {
                day += 1;
                let row = |at, class| cv(w.at(at), 900040, class, MULTI, w.gene.unwrap_or("DPYD"));
                let mut rows = match *step {
                    Release(at, class) => vec![row(at, class)],
                    Rows(rows) => rows.iter().map(|(at, class)| row(*at, class)).collect(),
                    _ => without_dpyd(),
                };
                if w.vcf && !matches!(step, Without) {
                    rows.extend(without_dpyd());
                }
                if w.backwards {
                    rows.reverse();
                }
                let name = format!("202610{day:02}");
                let release = write_release(e.dir.path(), &format!("{name}.vcf"), &name, &rows, false)?;
                clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
                let first = read(&mut c, lucia).await?;
                let again = clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
                assert!(
                    again.datasets.iter().all(|d| d.events == 0 && d.alerts == 0),
                    "{steps:?}, step {n}, compared again: {again:?}"
                );
                assert_eq!(read(&mut c, lucia).await?, first, "{steps:?}, step {n}, read again");
            }
            Away(name) => {
                if let Some(id) = id(name) {
                    ownhealth_genome::withdrawal::withdraw(&mut c, lucia, &id, "a lab artefact", None).await?;
                }
            }
            Back(name) => {
                if let Some(id) = id(name) {
                    let open: Uuid = sqlx::query_scalar(
                        "select id from genome_finding_withdrawal where profile_id = $1 and fact_id = $2 \
                         and restored_at is null",
                    )
                    .bind(lucia)
                    .bind(&id)
                    .fetch_one(&mut *c)
                    .await?;
                    ownhealth_genome::withdrawal::restore(&mut c, lucia, &id, open, None).await?;
                }
            }
            OldAppAway(name, hides) => {
                if let (Some(gone), Some(hidden)) = (id(name), id(hides)) {
                    sqlx::query(
                        "insert into genome_finding_withdrawal (profile_id, fact_id, reason) values ($1, $2, 'x')",
                    )
                    .bind(lucia)
                    .bind(gone)
                    .execute(&mut *c)
                    .await?;
                    sqlx::query("update genome_finding set carrier = true where profile_id = $1 and fact_id = $2")
                        .bind(lucia)
                        .bind(hidden)
                        .execute(&mut *c)
                        .await?;
                }
            }
            Grown | Child => {
                let years = if matches!(step, Grown) { 30 } else { 8 };
                sqlx::query("update profile set birth_date = (now() - make_interval(years => $2))::date where id = $1")
                    .bind(lucia)
                    .bind(years)
                    .execute(&mut *c)
                    .await?;
            }
            Majority(age) => {
                sqlx::query(
                    "insert into household_setting (household_id, key, value) values ($1, 'age_of_majority', $2) \
                     on conflict (household_id, key) do update set value = excluded.value",
                )
                .bind(e.fam.household_id)
                .bind(json!(age))
                .execute(&mut *c)
                .await?;
            }
            Start => {
                ownhealth_genome::ingest::recheck_stored_flags(&e.db.pool).await?;
            }
            HiddenChangeOfA => {
                if let (Some(shown), true) = (id("A"), names.contains(&"B")) {
                    sqlx::query(
                        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, \
                         adult_onset, carrier, old, new, release_to, alerted, fact_id) select profile_id, id, 900040, \
                         'upgraded_to_plp', 'DPYD', false, false, true, '{}', \
                         '{\"class\": \"plp\", \"significance\": \"Pathogenic\", \"stars\": 2}', \
                         clinvar_compared::text, false, $2 from genome_dataset where profile_id = $1",
                    )
                    .bind(lucia)
                    .bind(shown)
                    .execute(&mut *c)
                    .await?;
                }
            }
            OldApp { places } => old_app(&mut c, places).await?,
            LastRelease => {
                old_app(&mut c, false).await?;
                sqlx::query(
                    "update genome_event set fact_id = null, created_at = \
                     (select applied_at from schema_migrations where version = 1897) - interval '1 day'",
                )
                .execute(&mut *c)
                .await?;
            }
            DismissShown => {
                let profile = ownhealth_core::access::get_profile(&mut c, lucia).await?;
                let profile = profile.ok_or_else(|| anyhow::anyhow!("no such person"))?;
                let open = "select id from review_item where kind = 'genome_reinterpretation' and status = 'open'";
                let items: Vec<Uuid> = sqlx::query_scalar(open).fetch_all(&mut *c).await?;
                for id in items {
                    let Some(item) = ownhealth_core::review::get_item(&mut c, id).await? else {
                        continue;
                    };
                    if clinvar::alert_shown(&mut c, &item, &profile).await?.is_some() {
                        sqlx::query("update review_item set status = 'dismissed' where id = $1")
                            .bind(id)
                            .execute(&mut *c)
                            .await?;
                    }
                }
            }
            Undelivered => {
                sqlx::raw_sql(
                    "delete from review_item where kind = 'genome_reinterpretation'; \
                     delete from genome_event where not (sensitive or adult_onset or carrier)",
                )
                .execute(&mut *c)
                .await?;
            }
            Delivered => {
                sqlx::query(
                    "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, \
                     adult_onset, carrier, old, new, release_from, release_to, alerted, fact_id) \
                     select profile_id, id, 900040, 'upgraded_to_plp', 'DPYD', false, false, false, \
                     '{\"in_previous_release\": false}', \
                     '{\"class\": \"plp\", \"significance\": \"Pathogenic\", \"stars\": 2}', '2026-10-01', \
                     '2026-10-02', true, $2 from genome_dataset where profile_id = $1",
                )
                .bind(lucia)
                .bind(id("A"))
                .execute(&mut *c)
                .await?;
            }
            Dismissed => {
                sqlx::query("update review_item set status = 'dismissed' where kind = 'genome_reinterpretation'")
                    .execute(&mut *c)
                    .await?;
            }
        }
        let now = read(&mut c, lucia).await?;
        for list in [&now.entries, &now.alerts] {
            let mut told: Vec<&str> = list.iter().filter_map(|v| v["to"].as_str()).collect();
            let all = told.len();
            told.dedup();
            assert_eq!(told.len(), all, "{steps:?}, step {n}: one change told twice: {now:#?}");
        }
        out.push(now);
    }
    Ok(out)
}

/// Leave on file what an app from before migration 1906 has there: one waiting class per record, and one event per
/// change, as all findings together tell it.
async fn old_app(c: &mut PgConnection, places: bool) -> R {
    for sql in [
        // an alert that names the reading for a minor named the other one
        "update review_item r set ref_id = o.id, \
         payload = r.payload || jsonb_build_object('event_id', o.id, 'release_from', o.release_from) \
         from genome_event e join genome_event_reader m on m.event_id = e.id and m.minor \
         join genome_event o on o.dataset_id = e.dataset_id and o.variation_id = e.variation_id \
         and o.release_to = e.release_to and o.id <> e.id and o.alerted where r.ref_id = e.id",
        "delete from review_item where ref_id in (select event_id from genome_event_reader where minor)",
        "delete from genome_event where id in (select event_id from genome_event_reader where minor)",
        "delete from genome_event_reader",
        "delete from clinvar_finding_baseline",
        "delete from clinvar_finding_state",
        // the upgrade is now: what was withdrawn or restored so far, the older app did
        "update schema_migrations set applied_at = now() where version = 1906",
    ] {
        sqlx::query(sql).execute(&mut *c).await?;
    }
    if !places {
        for sql in [
            "update clinvar_carried set chrom = null, pos = null, ref_allele = null, alt_allele = null",
            "update genome_event set chrom = null, pos = null, ref_allele = null, alt_allele = null",
            "delete from clinvar_withdrawn_baseline",
        ] {
            sqlx::query(sql).execute(&mut *c).await?;
        }
    }
    Ok(())
}

/// What the reader has now: the list of changes as the app and an agent read it, and the alerts that show.
async fn read(c: &mut PgConnection, person: Uuid) -> anyhow::Result<Read> {
    let profile = ownhealth_core::access::get_profile(&mut *c, person).await?;
    let profile = profile.ok_or_else(|| anyhow::anyhow!("no such person"))?;
    let minor = clinvar::is_minor_now(&mut *c, &profile).await?;
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select e.id, jsonb_build_object('to', e.release_to, 'record', e.variation_id, 'from', e.release_from, \
         'kind', e.kind, 'old', e.old, 'new', e.new, 'fact', e.fact_id, 'alerted', e.alerted, \
         'place', jsonb_build_array(e.chrom, e.pos, e.ref_allele, e.alt_allele), \
         'kept', e.sensitive or e.adult_onset or e.carrier) from genome_event e \
         where e.profile_id = $1 and not ({minor} and (e.sensitive or e.adult_onset or e.carrier)) and not {} \
         and not {} order by e.release_to, e.id",
        clinvar::other_reader_sql("e", minor),
        ownhealth_genome::withdrawal::withdrawn_event_sql("e", "null", true)
    )))
    .bind(person)
    .fetch_all(&mut *c)
    .await?;
    let items: Vec<Uuid> =
        sqlx::query_scalar("select id from review_item where kind = 'genome_reinterpretation' and profile_id = $1")
            .bind(person)
            .fetch_all(&mut *c)
            .await?;
    let mut alerts = Vec::new();
    for id in items {
        let Some(item) = ownhealth_core::review::get_item(&mut *c, id).await? else {
            continue;
        };
        if let Some(shown) = clinvar::alert_shown(&mut *c, &item, &profile).await? {
            let mut payload = shown.payload;
            payload["to"] = payload["release_to"].clone();
            payload["status"] = json!(item.status);
            let event = payload.as_object_mut().and_then(|p| p.shift_remove("event_id"));
            let event: Uuid = serde_json::from_value(event.unwrap_or_default())?;
            // the change it names is never one this reader does not have
            let own: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "select e.alerted from genome_event e where e.id = $1 and not {} \
                 and not ({minor} and (e.sensitive or e.adult_onset or e.carrier))",
                clinvar::other_reader_sql("e", minor)
            )))
            .bind(event)
            .fetch_optional(&mut *c)
            .await?;
            assert_eq!(own, Some(true), "an alert of another reader's change: {payload}");
            alerts.push(payload);
        }
    }
    alerts.sort_by_key(|a| a["to"].to_string());
    Ok(Read {
        minor,
        entries: rows.into_iter().map(|(_, row)| row).collect(),
        alerts,
    })
}

/// The kinds and alerts of the last step, each with its release.
fn in_short(read: &Read) -> Vec<(String, String, bool)> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let entry = |e: &Value| {
        (
            text(&e["to"]),
            text(&e["kind"]),
            read.alerts.iter().any(|a| a["to"] == e["to"]),
        )
    };
    read.entries.iter().map(entry).collect()
}

fn short(list: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
    let own = |(to, kind, alert): &(&str, &str, bool)| (to.to_string(), kind.to_string(), *alert);
    list.iter().map(own).collect()
}

/// Each change with the state of its alert, if it has one.
fn states(read: &Read) -> Vec<(String, String, Option<String>)> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let entry = |e: &Value| {
        let alert = read.alerts.iter().find(|a| a["to"] == e["to"]);
        (text(&e["to"]), text(&e["kind"]), alert.map(|a| text(&a["status"])))
    };
    read.entries.iter().map(entry).collect()
}

/// What a person who was always of age reads (`adult`, which has one step more at its start), without the alerts that
/// a person who was a minor during the comparison does not have: a downgrade of a finding that is kept back raises
/// none for a minor, and none later. The change itself is in both lists. `lived` is the person, up to now.
fn less_the_alerts_of_a_minor(lived: &[Read], steps: &[Step], adult: &[Read]) -> Read {
    let mut now = adult[lived.len()].clone();
    let mut day = 0;
    for (n, seen) in lived.iter().enumerate() {
        if !is_release(&steps[n]) {
            continue;
        }
        day += 1;
        let to = json!(format!("2026-10-{day:02}"));
        let told = seen.alerts.iter().any(|a| a["to"] == to);
        let quiet = |e: &Value| {
            e["to"] == to
                && e["kept"] == true
                && matches!(e["kind"].as_str(), Some("downgraded_from_plp" | "became_conflicting"))
        };
        if !seen.minor || told || !adult[n + 1].entries.iter().any(quiet) {
            continue;
        }
        for entry in now.entries.iter_mut().filter(|e| e["to"] == to) {
            entry["alerted"] = json!(false);
        }
        now.alerts.retain(|a| a["to"] != to);
    }
    now
}

async fn paired(what: &str, names: &[&'static str], steps: &[Step]) -> anyhow::Result<Vec<Read>> {
    paired_in(World::default(), what, names, steps).await
}

/// `steps` for a person with every finding of `names`, for one without B, and for an adult with all of them. After
/// every step a guardian reads the same with and without B, and a person of age what the adult reads, less the alerts
/// that a minor does not have. Gives what the first person reads.
async fn paired_in(w: World, what: &str, names: &[&'static str], steps: &[Step]) -> anyhow::Result<Vec<Read>> {
    let without: Vec<&'static str> = names.iter().copied().filter(|n| *n != "B").collect();
    let grown: Vec<Step> = std::iter::once(Grown)
        .chain(steps.iter().map(|s| match s {
            Child | Majority(_) => Grown,
            other => *other,
        }))
        .collect();
    let with = live_in(w, names, steps).await?;
    let alone = live_in(w, &without, steps).await?;
    let adult = live_in(w, names, &grown).await?;
    for (n, seen) in with.iter().enumerate() {
        if seen.minor {
            assert_eq!(*seen, alone[n], "{what}, the guardian after step {n}, {:?}", steps[n]);
        } else {
            let expected = less_the_alerts_of_a_minor(&with[..=n], steps, &adult);
            assert_eq!(*seen, expected, "{what}, of age after step {n}, {:?}", steps[n]);
        }
    }
    Ok(with)
}

/// A line of an older app has no place, and the next comparison gives it the one of the record, if a row of its own
/// finding has it.
#[tokio::test]
async fn an_older_line_gets_its_place_from_a_row_of_its_own_finding() -> R {
    let e = |read: &Read| read.entries.iter().map(|e| e["place"][1].clone()).collect::<Vec<_>>();
    for vcf in [false, true] {
        let w = World {
            vcf,
            ..World::default()
        };
        for (at, own) in [(ONE, true), (TWO, vcf)] {
            let steps = [Release(ONE, PLP), OldApp { places: false }, Release(at, PLP)];
            let read = paired_in(w, &format!("vcf {vcf}, {at:?}"), &["A", "B"], &steps).await?;
            assert_eq!(e(&read[1])[0], Value::Null, "vcf {vcf}, {at:?}");
            let place = if own { json!(at.1) } else { Value::Null };
            assert_eq!(e(&read[2])[0], place, "vcf {vcf}, {at:?}");
        }
    }
    Ok(())
}

/// A line of an older app names its finding, but has no place. The record moves to a variant of another finding, and the
/// line still goes with its own finding, and comes back with it. A line that names neither has no finding that supports
/// it, so a guardian does not read it until a comparison has read the release that brought it.
#[tokio::test]
async fn an_older_line_goes_with_its_own_finding_after_the_record_moved() -> R {
    for old in [LastRelease, OldApp { places: false }] {
        for (name, between) in [
            ("moved", &[Release(TWO, PLP)][..]),
            ("moved and left", &[Release(TWO, PLP), Without]),
            ("moved, away and left", &[Release(TWO, PLP), Away("B"), Without]),
            ("not compared since", &[]),
        ] {
            let steps = [
                &[Release(ONE, PLP), old],
                between,
                &[Away("A"), Back("A"), Release(ONE, PLP)],
            ]
            .concat();
            let what = format!("{name}, {old:?}");
            let read = paired_in(World::default(), &what, &["A", "B"], &steps).await?;
            let away = 2 + between.len();
            let of_old = |read: &Read| read.entries.iter().filter(|e| e["to"] == "2026-10-01").count();
            assert_eq!(
                [away - 1, away, away + 1].map(|n| of_old(&read[n])),
                if matches!(old, LastRelease) && between.is_empty() {
                    [0; 3]
                } else {
                    [1, 0, 1]
                },
                "{what}: before, during and after the withdrawal"
            );
        }
    }
    Ok(())
}

/// The same sequence with the person coming of age before each step in turn, and never.
async fn at_every_age(what: &str, names: &[&'static str], steps: &[Step]) -> R {
    paired(what, names, steps).await?;
    for n in 1..=steps.len() {
        let mut later = steps.to_vec();
        later.insert(n, Grown);
        paired(&format!("{what}, of age before step {n}"), names, &later).await?;
    }
    Ok(())
}

const ONE: (&str, i64, &str, &str) = DPYD_REF;
const TWO: (&str, i64, &str, &str) = DPYD_OTHER;

/// Two withdrawals overlap, and each finding waits with its own class (#600). The later downgrade raises its alert,
/// unless it is one of the finding that is kept back and the person is a minor then.
#[tokio::test]
async fn overlapping_withdrawals_lose_no_downgrade() -> R {
    let steps = [
        Release(TWO, PLP),
        Away("B"),
        Release(TWO, BLB),
        Away("A"),
        Release(ONE, VUS),
        Back("A"),
        Back("B"),
        Release(TWO, VUS),
        Release(TWO, VUS),
    ];
    at_every_age("overlap", &["A", "B"], &steps).await?;
    let mut grown = steps.to_vec();
    grown.insert(5, Grown);
    let last = paired("overlap", &["A", "B"], &grown).await?;
    let told = last.last().map(in_short).unwrap_or_default();
    let downgrade = ("2026-10-04", "downgraded_from_plp", true);
    assert_eq!(told, short(&[downgrade]));

    let mirror = [
        Release(ONE, PLP),
        Away("A"),
        Release(ONE, BLB),
        Away("B"),
        Release(TWO, VUS),
        Back("B"),
        Back("A"),
        Release(ONE, VUS),
        Release(ONE, VUS),
    ];
    at_every_age("overlap, mirror", &["A", "B"], &mirror).await?;
    let last = paired("overlap, mirror", &["A", "B"], &mirror).await?;
    let told = last.last().map(in_short).unwrap_or_default();
    assert_eq!(
        told,
        short(&[("2026-10-01", "upgraded_to_plp", true), downgrade]),
        "mirror"
    );
    Ok(())
}

/// The waiting class of the finding that shows stays when the other one's change is told, and no release tells that
/// change again (#600).
#[tokio::test]
async fn one_upgrade_is_told_once() -> R {
    let steps = [
        Release(ONE, BLB),
        Away("A"),
        Release(TWO, PLP),
        Release(TWO, PLP),
        Release(TWO, PLP),
        Back("A"),
        Release(ONE, PLP),
    ];
    at_every_age("upgrade", &["A", "B"], &steps).await?;
    let mut grown = steps.to_vec();
    grown.insert(3, Grown);
    let last = paired("upgrade", &["A", "B"], &grown).await?;
    let told = last.last().map(in_short).unwrap_or_default();
    assert_eq!(told, short(&[("2026-10-02", "upgraded_to_plp", true)]));
    // the guardian's own upgrade is compared with the class that waited
    let last = paired("upgrade", &["A", "B"], &steps).await?;
    let last = last.last().map(|r| r.entries.clone()).unwrap_or_default();
    assert_eq!((last.len(), &last[0]["old"]["class"]), (1, &json!("blb")), "{last:?}");

    let mirror = [
        Release(TWO, BLB),
        Away("B"),
        Release(ONE, PLP),
        Release(ONE, PLP),
        Release(ONE, PLP),
        Back("B"),
        Release(TWO, PLP),
    ];
    at_every_age("upgrade, mirror", &["A", "B"], &mirror).await
}

/// One record that moves between the two variants is one change per release. The guardian reads it from the visible
/// history. Once the person is of age, the same entry has the words of the whole history, without a second one.
#[tokio::test]
async fn one_change_has_one_entry_that_follows_the_reader() -> R {
    let up = |day| (day, "upgraded_to_plp", true);
    // without an alert for the guardian, and the first one comes with the age
    let silent = [
        Release(TWO, PLP),
        Away("B"),
        Release(TWO, PLP),
        Release(ONE, VUS),
        Release(ONE, VUS),
        Grown,
        Release(ONE, VUS),
        Child,
    ];
    let seen = paired("new, then downgrade", &["A", "B"], &silent).await?;
    let new = short(&[("2026-10-03", "new_assertion_on_carried_variant", false)]);
    let down = ("2026-10-03", "downgraded_from_plp", true);
    assert_eq!(in_short(&seen[4]), new);
    assert_eq!(in_short(&seen[5]), short(&[down]));
    assert_eq!(in_short(&seen[6]), short(&[down]), "not told again");
    assert_eq!(in_short(&seen[7]), new, "a corrected date of birth");
    at_every_age("new, then downgrade", &["A", "B"], &silent[..5]).await?;

    // both readings alert: one alert, with the words of its reader
    let both = [
        Release(TWO, BLB),
        Release(ONE, PLP),
        Release(ONE, PLP),
        Grown,
        Release(ONE, PLP),
    ];
    let seen = paired("two readings of one alert", &["A", "B"], &both).await?;
    assert_eq!(in_short(&seen[2]), short(&[up("2026-10-02")]));
    // kept back while they were a minor: in the list, without an alert
    let first = ("2026-10-01", "downgraded_from_plp", false);
    assert_eq!(in_short(&seen[4]), short(&[first, up("2026-10-02")]));
    assert_eq!(seen[2].entries[0]["old"], json!({"in_previous_release": false}));
    assert_eq!(seen[4].entries[1]["old"]["class"], "blb");
    at_every_age("two readings of one alert", &["A", "B"], &both[..3]).await?;

    // new for the guardian, and no change for the person of age, whose file has the class from the start
    let only_one = [Release(TWO, PLP), Release(ONE, PLP), Release(ONE, PLP), Grown];
    let seen = paired("only for the guardian", &["A", "B"], &only_one).await?;
    assert_eq!(in_short(&seen[2]), short(&[up("2026-10-02")]));
    assert_eq!(in_short(&seen[3]), short(&[]));
    at_every_age("only for the guardian", &["A", "B"], &only_one[..3]).await
}

/// Everything that makes a finding visible or hides it, with and without a release in between: a withdrawal, a
/// restore, a start of the app, the date of birth and the age of majority. A waiting class survives each one.
#[tokio::test]
async fn a_change_of_what_shows_loses_no_waiting_class() -> R {
    let changes: [(&str, &[Step]); 7] = [
        ("a third finding is hidden", &[Away("C")]),
        ("and shows again", &[Away("C"), Back("C")]),
        ("a start", &[Start]),
        ("a hidden third finding and a start", &[Away("C"), Start]),
        ("the date of birth", &[Grown, Child]),
        ("the age of majority", &[Majority(1), Majority(18)]),
        ("the old app hides a third finding", &[OldAppAway("C", "D")]),
    ];
    for (what, change) in changes {
        for between in [None, Some(Release(TWO, PLP)), Some(Without)] {
            for split in 0..change.len() {
                let mut steps = vec![Release(ONE, BLB), Away("A"), Release(TWO, PLP)];
                steps.extend_from_slice(&change[..=split]);
                steps.extend(between);
                steps.extend_from_slice(&change[split + 1..]);
                steps.extend([Back("A"), Release(ONE, PLP)]);
                let what = format!("{what}, {between:?} after {split}");
                let seen = paired(&what, &["A", "B", "C", "D"], &steps).await?;
                if let Some(last) = seen.last().filter(|r| r.minor) {
                    let old: Vec<&Value> = last.entries.iter().map(|e| &e["old"]["class"]).collect();
                    assert_eq!(old, [&json!("blb")], "{what}: the waiting class of A");
                }
            }
        }
    }
    Ok(())
}

/// D becomes visible again when C is restored. B, which stays hidden, had the same record in the meantime. Nothing
/// that D's guardian reads then comes from B.
#[tokio::test]
async fn a_finding_that_shows_again_brings_only_its_own_history() -> R {
    let release = |at, class| Release(at, class);
    let histories: [(&str, Vec<Step>); 5] = [
        (
            "compared by B",
            vec![release(PAIR_TWO, BLB), Away("C"), release(TWO, PLP)],
        ),
        (
            "D waits, B is told",
            vec![
                release(PAIR_TWO, BLB),
                Away("D"),
                release(TWO, PLP),
                Away("C"),
                Back("D"),
            ],
        ),
        (
            "both wait",
            vec![
                release(TWO, PLP),
                Away("B"),
                release(TWO, BLB),
                Away("D"),
                release(PAIR_TWO, VUS),
                Away("C"),
                Back("D"),
            ],
        ),
        (
            "told while hidden",
            vec![release(TWO, BLB), Away("C"), release(PAIR_TWO, PLP), release(TWO, PLP)],
        ),
        (
            "hidden by the old app",
            vec![release(PAIR_TWO, BLB), OldAppAway("C", "D"), release(TWO, PLP)],
        ),
    ];
    for (what, history) in histories {
        for between in [None, Some(release(TWO, VUS)), Some(Without)] {
            for last in [PLP, VUS] {
                let mut steps = history.clone();
                steps.extend(between);
                steps.push(Back("C"));
                steps.extend([release(PAIR_TWO, last), release(PAIR_TWO, last)]);
                paired(&format!("{what}, {between:?}, {last}"), &["B", "C", "D"], &steps).await?;
            }
        }
    }
    Ok(())
}

/// What the reader has of the releases from `day` on.
fn since(read: &Read, day: &str) -> Read {
    let late = |list: &[Value]| {
        let late = list.iter().filter(|v| v["to"].as_str().is_some_and(|to| to >= day));
        late.cloned().collect()
    };
    Read {
        minor: read.minor,
        entries: late(&read.entries),
        alerts: late(&read.alerts),
    }
}

/// The first comparison after an upgrade, or after a restore of an older backup. The old app kept one waiting class
/// per record, so the hidden finding may have replaced or used up the one of the finding that shows. The guardian
/// reads the same with and without it, and what the visible history proves is still told.
#[tokio::test]
async fn the_first_comparison_after_an_upgrade_does_not_depend_on_a_hidden_finding() -> R {
    // the steps of the old app, those after it, and what the guardian is told of the first release after it
    type Upgrade = (&'static str, Vec<Step>, Vec<Step>, Option<(&'static str, bool)>);
    let up = Some(("upgraded_to_plp", true));
    let down = Some(("downgraded_from_plp", true));
    let cases: [Upgrade; 9] = [
        (
            "used up",
            vec![Release(ONE, BLB), Away("A"), Release(TWO, PLP)],
            vec![Back("A"), Release(ONE, PLP)],
            up,
        ),
        (
            "replaced",
            vec![
                Release(TWO, PLP),
                Away("B"),
                Release(TWO, BLB),
                Away("A"),
                Release(ONE, VUS),
            ],
            vec![Back("A"), Release(ONE, PLP)],
            up,
        ),
        (
            "used up after a change that was told",
            vec![Release(ONE, PLP), Away("A"), Release(TWO, BLB)],
            vec![Back("A"), Release(ONE, VUS)],
            down,
        ),
        (
            "told before, and nothing new",
            vec![Release(ONE, PLP), Away("A"), Release(TWO, BLB)],
            vec![Back("A"), Release(ONE, PLP)],
            None,
        ),
        (
            "restored before the upgrade",
            vec![Release(ONE, PLP), Away("A"), Release(TWO, BLB), Back("A")],
            vec![Release(ONE, VUS)],
            down,
        ),
        (
            "the record of the other finding",
            vec![Release(TWO, PLP)],
            vec![Release(ONE, PLP)],
            up,
        ),
        (
            "never withdrawn",
            vec![Release(ONE, PLP)],
            vec![Release(ONE, VUS)],
            down,
        ),
        (
            "still withdrawn, and restored later",
            vec![Release(ONE, PLP), Away("A"), Release(TWO, BLB)],
            vec![Release(TWO, BLB), Back("A"), Release(ONE, VUS)],
            None,
        ),
        (
            "a silent class that nobody was told",
            vec![Release(ONE, BLB), Release(ONE, BLB)],
            vec![Release(ONE, PLP)],
            up,
        ),
    ];
    for (what, before, after, told) in cases {
        for places in [true, false] {
            let what = format!("{what}, with places {places}");
            let releases = before.iter().filter(|s| is_release(s)).count();
            let day = format!("2026-10-{:02}", releases + 1);
            let mut steps = before.clone();
            steps.push(OldApp { places });
            steps.extend_from_slice(&after);
            let with = live(&["A", "B"], &steps).await?;
            let alone = live(&["A"], &steps).await?;
            for n in before.len()..steps.len() {
                assert_eq!(since(&with[n], &day), since(&alone[n], &day), "{what}, after step {n}");
            }
            let first = after.iter().position(|s| matches!(s, Release(..))).unwrap_or_default();
            let seen = since(&with[before.len() + 1 + first], &day);
            let told: Vec<(&str, &str, bool)> = told.iter().map(|(k, a)| (day.as_str(), *k, *a)).collect();
            assert_eq!(in_short(&seen), short(&told), "{what}");
            // of age, nothing of the old app is lost
            steps.push(Grown);
            let mut adult = vec![Grown];
            adult.extend_from_slice(&steps);
            let (grown, adult) = (live(&["A", "B"], &steps).await?, live(&["A", "B"], &adult).await?);
            let expected = less_the_alerts_of_a_minor(&grown, &steps, &adult);
            assert_eq!(grown.last(), Some(&expected), "{what}, of age");
        }
    }
    Ok(())
}

/// The keys whose values differ between two objects.
fn differs(a: &Value, b: &Value) -> Vec<String> {
    let keys: std::collections::BTreeSet<&String> = [a, b]
        .into_iter()
        .filter_map(Value::as_object)
        .flat_map(|o| o.keys())
        .collect();
    keys.into_iter()
        .filter(|k| a.get(k.as_str()) != b.get(k.as_str()))
        .cloned()
        .collect()
}

/// The record stood at the hidden variant as Pathogenic, then at the one that shows, also as Pathogenic. An older app
/// kept one class for both, so it told no change of the finding that shows. The first comparison after the upgrade
/// tells it, once, because its class is on file and no guardian was ever told of it. Whether that was told is all that
/// makes two guardians read different things: not the hidden finding.
#[tokio::test]
async fn a_change_that_an_older_app_did_not_tell_is_told_once() -> R {
    const N: usize = 3;
    let later = [Release(ONE, PLP), Release(ONE, PLP), Release(ONE, VUS)];
    let run = async |w: World, names: &[&'static str], before: &[Step]| -> anyhow::Result<Vec<Read>> {
        let mut steps = vec![Release(TWO, PLP), Release(ONE, PLP), OldApp { places: true }];
        steps.extend_from_slice(before);
        steps.extend(later);
        let read = live_in(w, names, &steps).await?;
        Ok(read[N + before.len()..].to_vec())
    };
    let (both, one) = (["A", "B"], ["A"]);
    let here = World::default();
    let (with, alone) = (run(here, &both, &[]).await?, run(here, &one, &[]).await?);
    let (up, down) = ("upgraded_to_plp", "downgraded_from_plp");
    for (read, day) in [(&with, "2026-10-03"), (&alone, "2026-10-02")] {
        let told = [(day, up, true), ("2026-10-05", down, true)];
        assert_eq!(in_short(&read[0]), short(&told[..1]), "{read:?}");
        assert_eq!(in_short(&read[1]), short(&told[..1]), "not told again: {read:?}");
        assert_eq!(in_short(&read[2]), short(&told), "{read:?}");
    }
    // the late entry is compared with the genome file, the one of its time with the release before it
    let (late, then) = (&with[0], &alone[0]);
    assert_eq!(differs(&late.entries[0], &then.entries[0]), ["from", "old", "to"]);
    assert_eq!(
        differs(&late.alerts[0], &then.alerts[0]),
        ["release_from", "release_to", "to"]
    );
    assert_eq!(
        (&late.entries[0]["old"], &then.entries[0]["old"]),
        (&json!({}), &json!({"in_previous_release": false}))
    );
    let hidden = &cast(&["B"], here)[0].1;
    let (id, pos) = (hidden["id"].as_str().unwrap_or("?"), TWO.1.to_string());
    let text = format!("{with:?}");
    assert!(!text.contains(id) && !text.contains(&pos), "{text}");

    // the same earlier delivery, the same reading: with none, with one, and with a dismissed one
    assert_eq!(
        run(here, &both, &[Undelivered]).await?,
        run(here, &one, &[Undelivered]).await?,
        "nothing was told"
    );
    let new = |read: &[Read]| -> Vec<Read> { read.iter().map(|r| since(r, "2026-10-03")).collect() };
    assert_eq!(new(&run(here, &both, &[Delivered]).await?), new(&alone), "it was told");
    assert_eq!(
        new(&run(here, &one, &[Dismissed]).await?),
        new(&alone),
        "it was told and dismissed"
    );
    // a withdrawal in between changes nothing of this
    let between = [Away("A"), Back("A")];
    assert_eq!(run(here, &both, &between).await?, with);
    assert_eq!(run(here, &one, &between).await?, alone);
    // with a calls VCF the older app kept the class of the other variant for both people
    let vcf = World { vcf: true, ..here };
    let (with, alone) = (run(vcf, &both, &[]).await?, run(vcf, &one, &[]).await?);
    assert_eq!(with, alone);
    assert_eq!(in_short(&with[1]), short(&[("2026-10-03", up, true)]));
    Ok(())
}

/// Every alert that a guardian can get is of a class that goes to P/LP or leaves it, because a gene that alerts on any
/// change is also a sensitive one, which the minor rule keeps back. So a silent class that an older app compared during
/// a withdrawal costs a guardian no alert, and the person of age has theirs (#600).
#[tokio::test]
async fn an_upgrade_loses_no_alert_of_a_gene_that_alerts_on_any_change() -> R {
    let alerting = acmg_sf_genes();
    assert!(!alerting.is_empty() && alerting.is_subset(sensitive_genes()));
    let w = World {
        gene: Some("BRCA2"),
        ..World::default()
    };
    for middle in [ONE, TWO] {
        let steps = [
            Release(ONE, VUS),
            Away("A"),
            Release(middle, BLB),
            OldApp { places: true },
            Back("A"),
            Release(ONE, BLB),
            Release(ONE, BLB),
        ];
        let no_upgrade: Vec<Step> = steps.iter().copied().filter(|s| !matches!(s, OldApp { .. })).collect();
        for names in [&["A", "B"][..], &["A"][..]] {
            let what = format!("{names:?}, {middle:?}");
            for (n, read) in live_in(w, names, &steps).await?.iter().enumerate() {
                assert!(
                    read.minor && read.entries.is_empty() && read.alerts.is_empty(),
                    "{what}, {n}: {read:?}"
                );
            }
            let grown = |steps: &[Step], at: usize| {
                let mut steps = steps.to_vec();
                steps.insert(at, Grown);
                steps
            };
            let days = async |steps: Vec<Step>| -> anyhow::Result<Vec<Value>> {
                let read = live_in(w, names, &steps).await?.pop();
                Ok(read
                    .into_iter()
                    .flat_map(|r| r.alerts)
                    .map(|a| a["to"].clone())
                    .collect())
            };
            let control = days(grown(&no_upgrade, 0)).await?;
            assert_eq!(control.len(), 1, "{what}: {control:?}");
            assert_eq!(days(grown(&steps, 0)).await?, control, "{what}, always of age");
            assert_eq!(days(grown(&steps, steps.len())).await?, control, "{what}, of age later");
        }
    }
    Ok(())
}

/// A release can have one record number twice: at both variants, or at one with two classes. What a guardian is told
/// does not depend on the order of the rows, on the person's age at the comparison or on the hidden finding (#600).
async fn a_record_with_two_rows(vcf: bool) -> R {
    type Case = (
        &'static str,
        &'static [Step],
        &'static [(&'static str, &'static str, bool)],
    );
    const UP: &str = "upgraded_to_plp";
    const DOWN: &str = "downgraded_from_plp";
    const CASES: [Case; 5] = [
        (
            "the rows do not agree",
            &[
                Rows(&[(ONE, BLB), (TWO, PLP)]),
                Rows(&[(ONE, PLP), (TWO, PLP)]),
                Rows(&[(ONE, PLP), (TWO, BLB)]),
                Rows(&[(ONE, VUS), (TWO, PLP)]),
            ],
            &[("2026-10-02", UP, true), ("2026-10-04", DOWN, true)],
        ),
        (
            "two classes at one variant",
            &[
                Rows(&[(ONE, BLB), (ONE, PLP)]),
                Rows(&[(ONE, PLP), (ONE, BLB)]),
                Rows(&[(ONE, BLB)]),
            ],
            &[("2026-10-01", UP, true), ("2026-10-03", DOWN, true)],
        ),
        (
            "one row leaves and comes back",
            &[
                Rows(&[(ONE, PLP), (TWO, BLB)]),
                Rows(&[(TWO, BLB)]),
                Rows(&[(ONE, PLP), (TWO, VUS)]),
            ],
            &[("2026-10-01", UP, true), ("2026-10-03", UP, true)],
        ),
        (
            "the finding that shows is withdrawn",
            &[
                Rows(&[(ONE, PLP), (TWO, PLP)]),
                Away("A"),
                Rows(&[(ONE, BLB), (TWO, BLB)]),
                Back("A"),
                Rows(&[(ONE, BLB), (TWO, BLB)]),
            ],
            &[("2026-10-01", UP, true), ("2026-10-03", DOWN, true)],
        ),
        (
            "the hidden finding is withdrawn",
            &[
                Rows(&[(ONE, BLB), (TWO, PLP)]),
                Away("B"),
                Rows(&[(ONE, PLP), (TWO, BLB)]),
                Back("B"),
                Rows(&[(ONE, PLP), (TWO, BLB)]),
            ],
            &[("2026-10-02", UP, true)],
        ),
    ];
    let both = ["A", "B"];
    for (what, steps, told) in CASES {
        let mut readings: Vec<(Vec<Read>, Vec<Read>)> = Vec::new();
        for (swapped, backwards) in [(false, false), (false, true), (true, false), (true, true)] {
            let w = World {
                vcf,
                swapped,
                backwards,
                gene: None,
                unlisted: false,
            };
            let what = format!("{what}, {w:?}");
            let minor = paired_in(w, &what, &both, steps).await?;
            assert_eq!(minor.last().map(in_short), Some(short(told)), "{what}: {minor:#?}");
            // compared while the person counts as of age, and read by a guardian after a corrected date of birth
            let mut corrected = vec![Grown];
            corrected.extend_from_slice(steps);
            corrected.push(Child);
            let corrected = paired_in(w, &format!("{what}, of age at first"), &both, &corrected).await?;
            assert_eq!(corrected.last(), minor.last(), "{what}: the age at the comparison");
            if !swapped {
                readings.push((minor, corrected));
            }
        }
        assert_eq!(readings[0], readings[1], "{what}: the order of the rows, for every age");
    }
    Ok(())
}

#[tokio::test]
async fn a_record_with_two_rows_reads_the_same_in_every_order() -> R {
    a_record_with_two_rows(false).await
}

#[tokio::test]
async fn a_record_with_two_rows_reads_the_same_in_every_order_with_a_calls_file() -> R {
    a_record_with_two_rows(true).await
}

/// Without a calls VCF the findings alone bring a variant in. The record at the hidden variant is not told, also when
/// the finding that shows names its number, and it is not there at all for a person without the hidden finding. The
/// record at the variant that shows is told.
#[tokio::test]
async fn without_a_calls_file_only_a_variant_that_shows_brings_a_change() -> R {
    let hidden = made_up("carrier", DPYD_OTHER, None);
    for number in [None, Some(900040)] {
        for (at, told_of) in [(DPYD_OTHER, false), (DPYD_REF, true)] {
            let story = |kept_back: Option<Value>| Story {
                shown: made_up("pgx", DPYD_REF, number),
                kept_back,
                releases: ["Benign", "Pathogenic", "Pathogenic"]
                    .map(|class| vec![cv(at, 900040, class, MULTI, "DPYD")])
                    .to_vec(),
                away: Vec::new(),
                no_place: false,
            };
            let (with, alone) = (
                story(Some(hidden.clone())).changes().await?,
                story(None).changes().await?,
            );
            assert_eq!(with, alone, "{number:?}, {at:?}");
            let up = ("2026-10-12", "upgraded_to_plp", true);
            assert_eq!(
                told(&with),
                if told_of { vec![up] } else { Vec::new() },
                "{number:?}, {at:?}"
            );
        }
    }
    Ok(())
}

/// A record is told, leaves a release and comes back. A new class is told exactly once, with or without the hidden
/// finding. As before, a record that the last release did not have counts as new, so only a class of P/LP alerts. An
/// upgrade in between changes nothing of that: the release that the older app compared last says that the record was gone.
#[tokio::test]
async fn a_record_that_left_and_comes_back_is_told_once() -> R {
    const NEW: &str = "new_assertion_on_carried_variant";
    const UP: &str = "upgraded_to_plp";
    const DOWN: &str = "downgraded_from_plp";
    let cases = [(PLP, UP, true), (VUS, NEW, false), (BLB, NEW, false)];
    for (back, kind, alert) in cases {
        for vcf in [false, true] {
            for upgraded in [false, true] {
                let w = World {
                    vcf,
                    ..World::default()
                };
                let mut steps = vec![Release(ONE, BLB), Release(ONE, PLP), Without];
                if upgraded {
                    steps.push(OldApp { places: true });
                }
                let before = steps.len();
                let (last, change) = if back == PLP { (VUS, DOWN) } else { (PLP, UP) };
                steps.extend([Release(ONE, back), Release(ONE, back), Without, Release(ONE, back)]);
                steps.extend([Release(ONE, last), Release(ONE, last)]);
                let what = format!("{back}, {w:?}, upgraded {upgraded}");
                let with = live_in(w, &["A", "B"], &steps).await?;
                assert_eq!(with, live_in(w, &["A"], &steps).await?, "{what}: the hidden finding");
                let mut told = vec![("2026-10-02", UP, true)];
                told.push(("2026-10-04", kind, alert));
                assert_eq!(in_short(&with[before]), short(&told), "{what}: comes back");
                assert_eq!(in_short(&with[before + 1]), short(&told), "{what}: told again");
                told.push(("2026-10-07", kind, alert));
                assert_eq!(in_short(&with[before + 3]), short(&told), "{what}: a second time");
                told.push(("2026-10-08", change, true));
                for n in [before + 4, before + 5] {
                    assert_eq!(in_short(&with[n]), short(&told), "{what}: a later change, {n}");
                }
            }
        }
    }
    Ok(())
}

/// Two findings have one record number, and a release has it at both variants with different classes. Each finding
/// gets the class of its own variant or none, never the one of the other. The order of the rows does not count. When the
/// rows agree, a person of age reads the class for both, as before.
#[tokio::test]
async fn the_current_class_is_never_the_one_of_another_row() -> R {
    let findings = [
        synth("SYNTH3", SYNTH, Some(900040)),
        synth("SYNTH4", SYNTH_OTHER, Some(900040)),
    ];
    for (classes, shown) in [
        ([PLP, BLB], [true, false]),
        ([BLB, PLP], [false, true]),
        ([PLP, PLP], [true, true]),
    ] {
        let mut in_order: Vec<Vec<Value>> = Vec::new();
        for backwards in [false, true] {
            let e = env().await?;
            let mut c = e.conn().await?;
            let lucia = e.profile("lucia");
            let mut doc = synthetic::lucia_facts();
            doc["facts"] = json!(findings);
            e.seed(&mut c, "lucia", &doc, &[]).await?;
            let mut rows = vec![
                cv(SYNTH, 900040, classes[0], MULTI, "SYNTH3"),
                cv(SYNTH_OTHER, 900040, classes[1], MULTI, "SYNTH3"),
            ];
            if backwards {
                rows.reverse();
            }
            let release = write_release(e.dir.path(), "one.vcf", "20261005", &rows, false)?;
            clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
            let mut read = Vec::new();
            for minor in [true, false] {
                let gate = Gate::new(false, minor);
                let mut found = list_findings(&mut c, lucia, &gate, &FindingsQuery::default()).await?;
                clinvar::attach_now(&mut c, lucia, date("2026-12-01"), &gate, &mut found).await?;
                for (n, finding) in findings.iter().enumerate() {
                    let list = found["findings"].as_array().into_iter().flatten();
                    let own: Vec<&Value> = list.filter(|f| f["id"] == finding["id"]).collect();
                    assert_eq!(own.len(), 1, "{found}");
                    let now = own[0]["clinvar_now"].clone();
                    let what = format!("{classes:?}, finding {n}, minor {minor}, backwards {backwards}: {now}");
                    if classes[0] != classes[1] {
                        let class = if shown[n] { json!("plp") } else { Value::Null };
                        assert_eq!(now["class"], class, "{what}");
                    } else if !minor {
                        assert_eq!(now["class"], "plp", "{what}");
                    }
                    read.push(now);
                }
            }
            in_order.push(read);
        }
        assert_eq!(in_order[0], in_order[1], "{classes:?}: the order of the rows");
    }
    Ok(())
}

/// Before the upgrade a guardian was told of the record at a variant that only the calls have. That is no news of the
/// finding that shows, which has the same class later: its change is told, once, with or without the hidden finding.
#[tokio::test]
async fn a_change_told_of_another_variant_is_not_the_one_of_a_finding() -> R {
    let w = World {
        vcf: true,
        gene: Some("SYNTH3"),
        unlisted: true,
        ..World::default()
    };
    let steps = [
        Release(TWO, PLP),
        Release(ONE, PLP),
        OldApp { places: true },
        Release(ONE, PLP),
        Release(ONE, PLP),
    ];
    let (with, alone) = (
        live_in(w, &["A", "B"], &steps).await?,
        live_in(w, &["A"], &steps).await?,
    );
    let up = |day| (day, "upgraded_to_plp", true);
    // the change at the other variant is on file, and it names no finding
    let file = live_in(w, &["A"], &[Release(TWO, PLP), OldApp { places: true }, Grown]).await?;
    assert_eq!(in_short(&file[2]), short(&[up("2026-10-01")]), "{file:#?}");
    assert_eq!(file[2].entries[0]["fact"], Value::Null);
    for (n, read) in [(3, &alone), (4, &alone), (3, &with), (4, &with)] {
        assert_eq!(
            in_short(&since(&read[n], "2026-10-02")),
            short(&[up("2026-10-03")]),
            "{n}: {read:#?}"
        );
    }
    Ok(())
}

/// What is on file, without what differs by chance: the ids and the time.
async fn on_file(e: &Env) -> anyhow::Result<Vec<Value>> {
    let mut c = e.conn().await?;
    let mut out = Vec::new();
    for table in [
        "genome_event",
        "clinvar_carried",
        "clinvar_withdrawn_baseline",
        "review_item",
    ] {
        let sql = format!(
            "select (to_jsonb(t) - array['id', 'dataset_id', 'profile_id', 'household_id', 'document_id', 'ref_id', \
             'created_at']) #- '{{payload,event_id}}' from {table} t"
        );
        let mut rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_all(&mut *c).await?;
        rows.sort_by_key(Value::to_string);
        out.push(json!({table: rows}));
    }
    Ok(out)
}

/// A record stands at the hidden variant, then at the one that shows. An older app stored no place, and only the person
/// without the hidden finding was told of it, as a change that names no finding. Such a change is not one of the finding
/// that shows: its own change is told by the first comparison, once and on the same day for both (#600).
#[tokio::test]
async fn a_record_that_moved_before_an_upgrade_without_places_is_told_on_the_same_day() -> R {
    let w = World {
        vcf: true,
        gene: Some("SYNTH3"),
        unlisted: true,
        ..World::default()
    };
    let later = [Release(ONE, PLP), Release(ONE, PLP), Release(ONE, VUS)];
    // an app that names the finding of each change, and the last release, which names one beside an earlier class
    let named: (&[Step], Step) = (&[Release(TWO, PLP)], OldApp { places: false });
    let earlier: (&[Step], Step) = (&[Release(TWO, BLB), Release(TWO, PLP)], LastRelease);
    for (before, old) in [named, earlier] {
        let steps = [before, &[Release(ONE, PLP), old], &later].concat();
        let (n, day) = (before.len() + 2, format!("2026-10-{:02}", before.len() + 2));
        let down = format!("2026-10-{:02}", before.len() + 4);
        let told = [
            (day.as_str(), "upgraded_to_plp", true),
            (down.as_str(), "downgraded_from_plp", true),
        ];
        let (with, alone) = (
            live_in(w, &["A", "B"], &steps).await?,
            live_in(w, &["A"], &steps).await?,
        );
        for (at, told) in [(n, &told[..1]), (n + 1, &told[..1]), (n + 2, &told[..])] {
            for (who, read) in [("with", &with[at]), ("without", &alone[at])] {
                assert_eq!(
                    in_short(&since(read, &day)),
                    short(told),
                    "{old:?}, step {at}, {who} the hidden finding"
                );
            }
            assert_eq!(since(&with[at], &day), since(&alone[at], &day), "{old:?}, step {at}");
        }
    }
    Ok(())
}

/// The limit of the test before this one. The last release told a new record without saying of which variant. What it
/// left on file is the same whether the record moved or not, so nothing can tell the two apart. The change counts as
/// told, because else every change that the last release told would be told again. Its line names no finding, so a
/// guardian does not read it.
#[tokio::test]
async fn the_last_release_does_not_say_whether_a_new_record_moved() -> R {
    let w = World {
        vcf: true,
        gene: Some("SYNTH3"),
        unlisted: true,
        ..World::default()
    };
    let (moved, stayed) = (
        [Release(TWO, PLP), Release(ONE, PLP), LastRelease],
        [Release(ONE, PLP), Release(ONE, PLP), LastRelease],
    );
    let mut files = Vec::new();
    for steps in [&moved, &stayed] {
        let e = env().await?;
        live_on(&e, w, &["A"], steps).await?;
        files.push(on_file(&e).await?);
    }
    assert!(files[0][0]["genome_event"][0].is_object(), "{files:?}");
    assert_eq!(files[0], files[1]);
    for (names, steps, told) in [
        (&["A"][..], &moved, None),
        (&["A"][..], &stayed, None),
        (&["A", "B"][..], &stayed, None),
        (&["A", "B"][..], &moved, Some(("2026-10-03", "upgraded_to_plp", true))),
    ] {
        let steps = [&steps[..], &[Release(ONE, PLP), Release(ONE, PLP)]].concat();
        let read = live_in(w, names, &steps).await?;
        for read in &read[3..] {
            assert_eq!(in_short(read), short(told.as_slice()), "{names:?}, {steps:?}");
        }
    }
    Ok(())
}

/// An older app told a change without saying of which finding. The finding is withdrawn, and the first release after the
/// upgrade omits its record. What was told waits for it: the same class is not told again, and a later downgrade has its
/// alert (#600). As without an upgrade.
#[tokio::test]
async fn what_an_older_app_told_waits_when_the_next_release_omits_the_record() -> R {
    let up = ("2026-10-01", "upgraded_to_plp", true);
    for old in [LastRelease, OldApp { places: false }, OldApp { places: true }] {
        for vcf in [false, true] {
            for omitted in [&[Without][..], &[Without, Without]] {
                for (class, change) in [(PLP, None), (VUS, Some("downgraded_from_plp"))] {
                    let w = World {
                        vcf,
                        ..World::default()
                    };
                    let upgraded = [
                        &[Release(ONE, PLP), old, Away("A")],
                        omitted,
                        &[Back("A"), Release(ONE, class), Release(ONE, class)],
                    ]
                    .concat();
                    let not: Vec<Step> = upgraded
                        .iter()
                        .copied()
                        .filter(|s| !matches!(s, OldApp { .. } | LastRelease))
                        .collect();
                    let what = format!("{old:?}, vcf {vcf}, {} omitted, {class}", omitted.len());
                    let day = format!("2026-10-{:02}", omitted.len() + 2);
                    let mut told = vec![up];
                    told.extend(change.map(|kind| (day.as_str(), kind, true)));
                    for (how, steps) in [("no upgrade", not), ("upgraded", upgraded)] {
                        let with = live_in(w, &["A", "B"], &steps).await?;
                        let alone = live_in(w, &["A"], &steps).await?;
                        for n in steps.len() - 3..steps.len() {
                            assert_eq!(with[n], alone[n], "{what}, {how}: the hidden finding, step {n}");
                        }
                        for read in &with[steps.len() - 2..] {
                            assert_eq!(in_short(read), short(&told), "{what}, {how}");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// A line that an older app told of a finding goes when the finding is withdrawn and comes back with it. A hidden finding
/// of the same gene does not keep it in the list: the line was never one of a finding that is kept back (#600).
#[tokio::test]
async fn a_line_of_an_older_app_goes_with_its_finding() -> R {
    for old in [LastRelease, OldApp { places: false }, OldApp { places: true }] {
        for vcf in [false, true] {
            let w = World {
                vcf,
                ..World::default()
            };
            let steps = [
                Release(ONE, PLP),
                old,
                Away("A"),
                Without,
                Without,
                Back("A"),
                Release(ONE, PLP),
            ];
            let read = paired_in(w, &format!("{old:?}, vcf {vcf}"), &["A", "B"], &steps).await?;
            let up = |read: bool| {
                if read {
                    short(&[("2026-10-01", "upgraded_to_plp", true)])
                } else {
                    short(&[])
                }
            };
            // a line that names neither a finding nor a place has no support, until a comparison reads the release that
            // brought it
            let named = !matches!(old, LastRelease);
            assert_eq!(in_short(&read[1]), up(named), "{old:?}, vcf {vcf}");
            assert_eq!(in_short(&read[6]), up(true), "{old:?}, vcf {vcf}");
            for away in &read[2..5] {
                assert!(away.entries.is_empty(), "{old:?}, vcf {vcf}");
            }
        }
    }
    Ok(())
}

/// The ways from a finding that is hidden to one that shows again, with and without an upgrade. `same` is a release that
/// changes nothing.
fn until_it_shows(same: Step) -> Vec<Vec<Step>> {
    let mut ways = vec![vec![Back("D")], vec![same, Back("D")]];
    for places in [true, false] {
        let old = OldApp { places };
        ways.push(vec![old, Back("D")]);
        ways.push(vec![old, same, Back("D")]);
        ways.push(vec![Back("D"), old]);
        ways.push(vec![same, Back("D"), old]);
    }
    ways
}

const PAIR: World = World {
    vcf: false,
    swapped: false,
    backwards: false,
    gene: Some("HFE"),
    unlisted: false,
};

/// Live through `first`, then through a way until the finding shows again, then through `last`. While the finding is
/// hidden the guardian reads nothing; from then on they read `told`, after every step up to `last`. Gives what they read
/// after each step of `last`.
async fn shows_again(
    first: &[Step],
    way: &[Step],
    last: &[Step],
    told: &[(&str, &str, &str)],
) -> anyhow::Result<Vec<Read>> {
    let steps = [first, way, last].concat();
    let what = format!("{steps:?}");
    let read = live_in(PAIR, &["A", "C", "D"], &steps).await?;
    let hidden = steps.iter().position(|s| matches!(s, Away(_))).unwrap_or_default();
    let shows = steps.iter().position(|s| matches!(s, Back(_))).unwrap_or_default();
    for (n, read) in read[..shows].iter().enumerate().skip(hidden) {
        assert!(
            read.entries.is_empty() && read.alerts.is_empty(),
            "{what}, step {n}: {read:?}"
        );
    }
    let told = states_of(told);
    let end = first.len() + way.len();
    for (n, read) in read[..end].iter().enumerate().skip(shows) {
        assert_eq!(states(read), told, "{what}, step {n}");
    }
    Ok(read[end..].to_vec())
}

fn states_of(told: &[(&str, &str, &str)]) -> Vec<(String, String, Option<String>)> {
    let own = |(to, kind, state): &(&str, &str, &str)| (to.to_string(), kind.to_string(), Some(state.to_string()));
    told.iter().map(own).collect()
}

const DOWN: &str = "downgraded_from_plp";
const UP: &str = "upgraded_to_plp";

/// A finding is hidden and shows again. That is no change of its own: the line comes back with its date, and its alert
/// is open or dismissed as it was (#600).
#[tokio::test]
async fn a_line_that_shows_again_keeps_its_date_and_the_state_of_its_alert() -> R {
    let same = Release(PAIR_ONE, BLB);
    for dismissed in [false, true] {
        for upgraded in [false, true] {
            let mut first = vec![same];
            first.extend(dismissed.then_some(DismissShown));
            first.extend(upgraded.then_some(LastRelease));
            first.push(Away("D"));
            let told = [("2026-10-01", DOWN, if dismissed { "dismissed" } else { "open" })];
            for way in until_it_shows(same) {
                for read in shows_again(&first, &way, &[same, same], &told).await? {
                    assert_eq!(states(&read), states_of(&told), "{first:?}, {way:?}: the next releases");
                }
            }
        }
    }
    Ok(())
}

/// After a finding was hidden and shows again, another change of its record has its own line and alert, once. So has the
/// same change when the record stands at the variant of another finding (#600).
#[tokio::test]
async fn a_different_change_after_a_finding_shows_again_is_told_once() -> R {
    let same = Release(PAIR_ONE, BLB);
    for way in until_it_shows(same) {
        let first = [same, DismissShown, Away("D")];
        let days = 1 + way.iter().filter(|s| is_release(s)).count();
        let day = |n: usize| format!("2026-10-{:02}", days + n);
        let (up, other, down) = (day(1), day(3), day(5));
        let told = [
            ("2026-10-01", DOWN, "dismissed"),
            (up.as_str(), UP, "open"),
            (other.as_str(), UP, "open"),
            (down.as_str(), DOWN, "open"),
        ];
        let last = [
            Release(PAIR_ONE, PLP),
            Release(PAIR_ONE, PLP),
            Release(ONE, PLP),
            Release(ONE, PLP),
            Release(ONE, VUS),
            Release(ONE, VUS),
        ];
        let read = shows_again(&first, &way, &last, &told[..1]).await?;
        for (n, read) in read.iter().enumerate() {
            assert_eq!(
                states(read),
                states_of(&told[..2 + n / 2]),
                "{way:?}, later release {n}"
            );
        }
    }
    Ok(())
}

/// A change to P/LP while the finding is hidden was never seen by the guardian. It is there with an open alert once the
/// finding shows, before and after an upgrade (#600). A downgrade is there without an alert: the minor rule raises none
/// for a hidden finding, and none later.
#[tokio::test]
async fn a_change_that_nobody_saw_has_an_open_alert_when_the_finding_shows_again() -> R {
    let same = Release(PAIR_ONE, PLP);
    for dismissed in [false, true] {
        for upgraded in [
            None,
            Some(LastRelease),
            Some(OldApp { places: true }),
            Some(OldApp { places: false }),
        ] {
            let mut first = vec![Release(PAIR_ONE, BLB)];
            first.extend(dismissed.then_some(DismissShown));
            first.push(Away("D"));
            // the last release had no withdrawal: there the finding is hidden after the upgrade
            let at = first.len() - usize::from(matches!(upgraded, Some(LastRelease)));
            if let Some(old) = upgraded {
                first.insert(at, old);
            }
            first.push(same);
            let told = [
                ("2026-10-01", DOWN, if dismissed { "dismissed" } else { "open" }),
                ("2026-10-02", UP, "open"),
            ];
            for way in until_it_shows(same) {
                for read in shows_again(&first, &way, &[same, same], &told).await? {
                    assert_eq!(states(&read), states_of(&told), "{first:?}, {way:?}: the next releases");
                }
            }
        }
    }
    let steps = [
        Release(PAIR_ONE, BLB),
        Release(PAIR_ONE, PLP),
        Away("D"),
        Release(PAIR_ONE, VUS),
        Back("D"),
        Release(PAIR_ONE, VUS),
    ];
    let read = live_in(PAIR, &["C", "D"], &steps).await?;
    let seen = short(&[
        ("2026-10-01", DOWN, true),
        ("2026-10-02", UP, true),
        ("2026-10-03", DOWN, false),
    ]);
    assert_eq!((in_short(&read[4]), in_short(&read[5])), (seen.clone(), seen));
    Ok(())
}

/// A finding was withdrawn and restored before the upgrade, and the first release after it omits its record. The older app
/// does not say whether it compared a release in between. What was told counts: the same class is not told again, and a
/// downgrade has its alert (#600). Without an upgrade the first case is the same, and in the second one the record left
/// and is new when it comes back, as before.
#[tokio::test]
async fn what_an_older_app_told_counts_for_a_finding_restored_before_the_upgrade() -> R {
    const NEW: &str = "new_assertion_on_carried_variant";
    let between: [(&str, &[Step]); 2] = [
        ("compared", &[Away("A"), Release(ONE, PLP), Back("A")]),
        ("not compared", &[Away("A"), Back("A")]),
    ];
    for (what, middle) in between {
        for old in [None, Some(OldApp { places: true }), Some(OldApp { places: false })] {
            for vcf in [false, true] {
                for class in [PLP, VUS] {
                    let mut steps = [&[Release(ONE, PLP)], middle].concat();
                    steps.extend(old);
                    steps.extend([Without, Release(ONE, class), Release(ONE, class)]);
                    let what = format!("{what}, {old:?}, vcf {vcf}, {class}");
                    let w = World {
                        vcf,
                        ..World::default()
                    };
                    let with = live_in(w, &["A", "B"], &steps).await?;
                    assert_eq!(with, live_in(w, &["A"], &steps).await?, "{what}: the hidden finding");
                    let day = format!("2026-10-{:02}", steps.iter().filter(|s| is_release(s)).count() - 1);
                    let left = old.is_none() && middle.len() == 2;
                    let change = match (left, class) {
                        (true, PLP) => Some((UP, true)),
                        (true, _) => Some((NEW, false)),
                        (false, PLP) => None,
                        (false, _) => Some((DOWN, true)),
                    };
                    let mut told = vec![("2026-10-01", UP, true)];
                    told.extend(change.map(|(kind, alert)| (day.as_str(), kind, alert)));
                    for read in &with[steps.len() - 2..] {
                        assert_eq!(in_short(read), short(&told), "{what}");
                    }
                }
            }
        }
    }
    Ok(())
}

/// The first finding after an upgrade that ClinVar gets a record for: the older app had no such number, so it is new, as
/// without the upgrade. The finding shows all the time, or it was hidden while one release was compared (#600).
fn a_while(own: Step) -> [Vec<Step>; 3] {
    [
        vec![],
        vec![Away("D"), Without, Back("D")],
        vec![Away("D"), own, Back("D")],
    ]
}

const OLDER: [Option<Step>; 4] = [
    None,
    Some(LastRelease),
    Some(OldApp { places: false }),
    Some(OldApp { places: true }),
];

/// `before`, an upgrade, one of the ways and then the record at D twice: the guardian reads `told` of the first of the
/// two, with and without another hidden finding.
async fn after_an_upgrade(before: Step, own: Step, told: Option<(&str, bool)>) -> R {
    for old in OLDER {
        for way in a_while(own) {
            let mut steps = vec![before];
            steps.extend(old);
            steps.extend(way);
            steps.extend([own, own]);
            let day = format!("2026-10-{:02}", steps.iter().filter(|s| is_release(s)).count() - 1);
            let told: Vec<(&str, &str, bool)> =
                told.iter().map(|(kind, alert)| (day.as_str(), *kind, *alert)).collect();
            for names in [&["C", "D"][..], &["B", "C", "D"]] {
                let read = live_in(PAIR, names, &steps).await?;
                for read in &read[steps.len() - 2..] {
                    assert_eq!(in_short(read), short(&told), "{names:?}, {steps:?}");
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_new_record_after_an_upgrade_is_told_with_its_alert() -> R {
    after_an_upgrade(Without, Release(PAIR_TWO, PLP), Some((UP, true))).await
}

/// ClinVar did not have the variant before, so it takes nothing back from the genome file: no downgrade and no alert.
#[tokio::test]
async fn a_new_record_of_another_class_after_an_upgrade_is_no_downgrade() -> R {
    let new = Some(("new_assertion_on_carried_variant", false));
    after_an_upgrade(Without, Release(PAIR_TWO, VUS), new).await
}

/// The opposite case: the finding had its record all along, with the class of the genome file. That is no change.
#[tokio::test]
async fn a_record_that_an_older_app_had_is_not_new_after_an_upgrade() -> R {
    let own = Release(PAIR_TWO, PLP);
    after_an_upgrade(own, own, None).await
}

/// The record stands at one finding while the other is hidden, and moves to it later. Each finding has its own line and
/// alert (#600).
#[tokio::test]
async fn a_record_that_moves_to_a_finding_that_was_hidden_is_told_of_it() -> R {
    let same = Release(PAIR_ONE, BLB);
    for old in OLDER {
        let mut steps = vec![same];
        steps.extend(old);
        steps.extend([Away("D"), same, Back("D"), Release(PAIR_ONE, PLP)]);
        steps.extend([Release(PAIR_TWO, PLP); 2]);
        let told = [
            ("2026-10-01", DOWN, true),
            ("2026-10-03", UP, true),
            ("2026-10-04", UP, true),
        ];
        for names in [&["C", "D"][..], &["B", "C", "D"]] {
            let read = live_in(PAIR, names, &steps).await?;
            for read in &read[steps.len() - 2..] {
                assert_eq!(in_short(read), short(&told), "{names:?}, {steps:?}");
            }
        }
    }
    Ok(())
}

/// The genome file of A does not say P/LP. A P/LP record is told of it once, whether it is new or the older app told it.
#[tokio::test]
async fn a_record_of_a_finding_without_that_class_in_its_file_is_told_once() -> R {
    let own = Release(ONE, PLP);
    for old in OLDER {
        for (before, day) in [(Without, "2026-10-03"), (own, "2026-10-01")] {
            let mut steps = vec![before];
            steps.extend(old);
            steps.extend([Away("A"), Without, Back("A"), own, own]);
            for names in [&["A"][..], &["A", "B"]] {
                let read = live(names, &steps).await?;
                let told = [(day, UP, true)];
                for read in &read[steps.len() - 2..] {
                    assert_eq!(in_short(read), short(&told), "{names:?}, {steps:?}");
                }
            }
        }
    }
    Ok(())
}

/// Without a calls file, a record number moves from the variant of a hidden finding to one that shows, and an older app
/// compared the first of the two. It may have stored no place, but its release says where the record stood: the record is
/// new at the finding that shows, and it is told once, with or without the hidden one.
#[tokio::test]
async fn the_last_release_says_where_a_record_stood() -> R {
    let up = short(&[("2026-10-02", UP, true)]);
    for old in [LastRelease, OldApp { places: true }, OldApp { places: false }] {
        let steps = [Release(TWO, PLP), old, Release(PAIR_TWO, PLP), Release(PAIR_TWO, PLP)];
        for names in [&["C", "D"][..], &["B", "C", "D"]] {
            let read = live_in(PAIR, names, &steps).await?;
            assert_eq!(in_short(&read[3]), up, "{names:?}, {old:?}");
        }
    }
    Ok(())
}

/// The last release named one finding in a line. When that finding is withheld from the upgrade on, a line that was told
/// stays for another finding of the same variant that shows, and its alert stays open (#600).
#[tokio::test]
async fn a_line_that_was_told_stays_for_the_finding_that_shows() -> R {
    let at = |category: &str, gene: &str, pos: i64, stars: i64| {
        let vrs = synthetic::vrs_id("chr3", pos, "C", "T");
        let key = if category == "pgx" { gene } else { vrs.as_str() };
        json!({
            "id": ownhealth_genome::fact_id(category, gene, key), "category": category, "gene": gene,
            "variants": [{"chrom": "chr3", "pos": pos, "ref": "C", "alt": "T", "vrs_id": vrs,
                          "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
            "value": {"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"},
            "condition": {"name": "A made-up condition", "inheritance": "AD"},
            "summary": "A made-up finding.", "evidence": {"level": "E1", "native": "synthetic", "clinvar_stars": stars},
            "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": "normal"}})
    };
    let own = at("monogenic_pathogenic", "DPYD", 1_000_000, 2);
    let first = json!({"class": "plp", "stars": 2});
    let later = json!({"class": "plp", "stars": 2, "significance": "Pathogenic"});
    let cases = [
        (
            "the same class in its file",
            &first,
            Some(at("monogenic_pathogenic", "SYNTH1", 1_000_000, 3)),
            Some(3),
        ),
        (
            "another class in its file",
            &first,
            Some(at("pgx", "SYNTH1", 1_000_000, 2)),
            None,
        ),
        (
            "a later comparison",
            &later,
            Some(at("pgx", "SYNTH1", 1_000_000, 2)),
            Some(2),
        ),
        (
            "another variant",
            &later,
            Some(at("monogenic_pathogenic", "SYNTH1", 1_000_010, 2)),
            None,
        ),
        ("no other finding", &later, None, None),
        // no number says which of its variants the line is about, so nothing proves that it was of the hidden one alone
        (
            "at one of two variants",
            &later,
            Some(at("monogenic_pathogenic", "SYNTH1", 1_000_010, 2)),
            Some(2),
        ),
    ];
    for (what, old, other, stays) in cases {
        let mut own = own.clone();
        if what == "at one of two variants" {
            let second = at("monogenic_pathogenic", "DPYD", 1_000_010, 2)["variants"][0].clone();
            own["variants"]
                .as_array_mut()
                .into_iter()
                .for_each(|v| v.push(second.clone()));
        }
        let e = env().await?;
        let mut k = e.conn().await?;
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!(
            [Some(own.clone()), other.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        );
        e.seed(&mut k, "lucia", &doc, &[]).await?;
        let dataset: Uuid = sqlx::query_scalar("select id from genome_dataset where profile_id = $1")
            .bind(e.profile("lucia"))
            .fetch_one(&mut *k)
            .await?;
        // the last release did not know that the name of the gene hides the finding
        for sql in [
            "alter table genome_finding disable trigger genome_finding_lifecycle",
            "update genome_finding set carrier = false",
            "alter table genome_finding enable trigger genome_finding_lifecycle",
        ] {
            sqlx::query(sql).execute(&mut *k).await?;
        }
        let mut old = old.clone();
        old["fact_id"] = own["id"].clone();
        let line: Uuid = sqlx::query_scalar(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, carrier, old, new, \
             release_to, alerted) values ($1, $2, 900040, 'downgraded_from_plp', 'SYNTH1', false, false, false, $3, \
             '{\"class\": \"vus\", \"significance\": \"Uncertain_significance\", \"stars\": 2}', '2026-10-01', true) returning id",
        )
        .bind(e.profile("lucia"))
        .bind(dataset)
        .bind(&old)
        .fetch_one(&mut *k)
        .await?;
        for _ in 0..2 {
            ownhealth_genome::ingest::recheck_stored_flags(&e.db.pool).await?;
        }
        let hidden: bool = sqlx::query_scalar("select carrier from genome_finding where fact_id = $1")
            .bind(own["id"].as_str())
            .fetch_one(&mut *k)
            .await?;
        assert!(hidden, "{what}");
        let (withheld, now): (bool, Value) = sqlx::query_as("select carrier, old from genome_event where id = $1")
            .bind(line)
            .fetch_one(&mut *k)
            .await?;
        assert_eq!(withheld, stays.is_none(), "{what}");
        let named = if stays.is_some() { other } else { Some(own.clone()) };
        assert_eq!(now["fact_id"], named.unwrap_or_default()["id"], "{what}");
        assert_eq!(now["stars"], json!(stays.unwrap_or(2)), "{what}");
    }
    Ok(())
}

/// A guardian reads a ClinVar change only when a finding that shows supports it for that variant. The raw calls alone do
/// not count, with or without a hidden finding there, so a missing line says nothing. A change with such a finding is
/// never held back because of a hidden one. The person of age reads every change.
#[tokio::test]
async fn a_guardian_reads_only_a_change_that_a_finding_that_shows_supports() -> R {
    let (up, down) = ("upgraded_to_plp", "downgraded_from_plp");
    let all = short(&[("2026-10-02", up, true), ("2026-10-04", down, true)]);
    let one_row = |at| [Release(at, BLB), Release(at, PLP), Release(at, PLP), Release(at, VUS)];
    const OWN: &[Row] = &[(ONE, PLP), (TWO, BLB)];
    const OTHER: &[Row] = &[(ONE, BLB), (TWO, PLP)];
    // the second row never changes: only one of the two variants has something to tell
    const OWN_DOWN: &[Row] = &[(ONE, VUS), (TWO, BLB)];
    const OTHER_DOWN: &[Row] = &[(ONE, BLB), (TWO, VUS)];
    let two_rows = |rows, last| [Rows(&[(ONE, BLB), (TWO, BLB)]), Rows(rows), Rows(rows), Rows(last)];
    // what changes, and whether it changes at the variant of A
    let cases = [
        ("at the variant of A", one_row(ONE), true),
        ("at the other variant", one_row(TWO), false),
        ("two rows, A", two_rows(OWN, OWN_DOWN), true),
        ("two rows, the other", two_rows(OTHER, OTHER_DOWN), false),
    ];
    for (what, steps, at_a) in cases {
        for vcf in [true, false] {
            for backwards in [false, true] {
                let w = World {
                    vcf,
                    backwards,
                    gene: Some("SYNTH3"),
                    unlisted: true,
                    ..World::default()
                };
                for (with, without) in [(&["A", "B"][..], &["A"][..]), (&["B"], &[])] {
                    let what = format!("{what}, {w:?}, {with:?}");
                    let supported = at_a && with.contains(&"A");
                    let expected = if supported { all.clone() } else { Vec::new() };
                    // a guardian all the time; of age for the comparisons and a minor again; a minor who comes of age
                    let mut again = vec![Grown];
                    again.extend(steps);
                    again.push(Child);
                    for steps in [steps.to_vec(), again] {
                        let (seen, alone) = (live_in(w, with, &steps).await?, live_in(w, without, &steps).await?);
                        for (n, (a, b)) in seen.iter().zip(&alone).enumerate() {
                            assert!(!a.minor || a == b, "{what}, step {n}: {a:#?}\n{b:#?}");
                        }
                        assert_eq!(seen.last().map(in_short), Some(expected.clone()), "{what}: {seen:#?}");
                    }
                    // of age, the person has what the calls bring too
                    let mut grown = steps.to_vec();
                    grown.push(Grown);
                    let brought = vcf || with.contains(&if at_a { "A" } else { "B" });
                    let of_age = live_in(w, with, &grown).await?.pop();
                    let kinds: Vec<String> = of_age.iter().flat_map(in_short).map(|(_, kind, _)| kind).collect();
                    if brought && !what.starts_with("two rows") {
                        // the file has B as pathogenic, so its first release is a change too
                        assert!(
                            kinds.ends_with(&[up.to_string(), down.to_string()]),
                            "{what}, of age: {kinds:?}"
                        );
                    }
                    // and a person who is always of age reads the calls of a file without any finding there
                    if vcf && without.is_empty() {
                        let mut adult = vec![Grown];
                        adult.extend(steps);
                        let read = live_in(w, without, &adult).await?.pop();
                        assert_eq!(
                            read.as_ref().map(in_short),
                            Some(all.clone()),
                            "{what}, an adult: {read:#?}"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// No waiting class can mean two things: nothing waits, or an older app compared last. The stored release tells them
/// apart: only for an older app's comparison, a finding that it withdrew is read from what was told of it.
#[tokio::test]
async fn an_empty_list_of_waiting_classes_says_whether_it_was_written() -> R {
    for written in [true, false] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        let shown = made_up("pgx", ONE, None);
        let id = shown["id"].as_str().unwrap_or_default();
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!([shown]);
        e.seed(&mut c, "lucia", &doc, &[]).await?;
        let first = write_release(e.dir.path(), "a.vcf", "20261001", &dpyd(BLB, MULTI), false)?;
        clinvar::diff_release(&e.db.pool, &e.blobs, &first).await?;
        assert_eq!(waiting(&mut c).await?, json!([0, "2026-10-01", "2026-10-01"]));
        let gone = ownhealth_genome::withdrawal::withdraw(&mut c, lucia, id, "a lab artefact", None).await?;
        let open: Uuid = serde_json::from_value(gone["withdrawal_id"].clone())?;
        ownhealth_genome::withdrawal::restore(&mut c, lucia, id, open, None).await?;
        if !written {
            for sql in [
                "delete from clinvar_finding_state",
                "update schema_migrations set applied_at = now() where version = 1906",
            ] {
                sqlx::query(sql).execute(&mut *c).await?;
            }
        }
        let next = write_release(e.dir.path(), "b.vcf", "20261002", &dpyd(PLP, MULTI), false)?;
        clinvar::diff_release(&e.db.pool, &e.blobs, &next).await?;
        let seen = read(&mut c, lucia).await?;
        assert_eq!(in_short(&seen), short(&[("2026-10-02", "upgraded_to_plp", true)]));
        let old = if written { json!("blb") } else { Value::Null };
        assert_eq!(seen.entries[0]["old"]["class"], old, "written {written}: {seen:?}");
        assert_eq!(waiting(&mut c).await?, json!([0, "2026-10-02", "2026-10-02"]));
    }
    Ok(())
}

/// How many classes wait, the release that wrote them and the last release compared.
async fn waiting(c: &mut PgConnection) -> anyhow::Result<Value> {
    Ok(sqlx::query_scalar(
        "select jsonb_build_array((select count(*) from clinvar_finding_baseline), \
         (select max(release_date) from clinvar_finding_state), (select max(clinvar_compared) from genome_dataset))",
    )
    .fetch_one(c)
    .await?)
}

/// The events, who reads them, the alert, the waiting classes, the release they are of and the comparison are stored
/// together or not at all, wherever it stops.
#[tokio::test]
async fn a_comparison_that_stops_changes_nothing() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let (shown, hidden) = (made_up("pgx", ONE, None), made_up("carrier", TWO, None));
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!([shown, hidden]);
    e.seed(&mut c, "lucia", &doc, &[]).await?;
    let first = write_release(
        e.dir.path(),
        "a.vcf",
        "20261001",
        &[cv(TWO, 900040, BLB, MULTI, "DPYD")],
        false,
    )?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &first).await?;
    let id = hidden["id"].as_str().unwrap_or_default();
    ownhealth_genome::withdrawal::withdraw(&mut c, lucia, id, "a lab artefact", None).await?;
    // two readings of one change, one alert, and a class that waits
    let rows = [cv(ONE, 900040, PLP, MULTI, "DPYD"), cv(TWO, 900041, PLP, MULTI, "DPYD")];
    let next = write_release(e.dir.path(), "b.vcf", "20261002", &rows, false)?;
    let tables = [
        "genome_event",
        "genome_event_reader",
        "review_item",
        "clinvar_carried",
        "clinvar_withdrawn_baseline",
        "clinvar_finding_baseline",
        "clinvar_finding_state",
        "genome_dataset",
    ];
    let before = stored(&mut c, &tables).await?;
    sqlx::raw_sql(
        "create function stop_here() returns trigger language plpgsql as $$ begin raise exception 'stop'; end $$",
    )
    .execute(&mut *c)
    .await?;
    for table in tables {
        // after the statement, also when it changed no row
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "create trigger stop_here after insert or update on {table} for each statement \
             execute function stop_here()"
        )))
        .execute(&mut *c)
        .await?;
        assert!(
            clinvar::diff_release(&e.db.pool, &e.blobs, &next).await.is_err(),
            "{table}"
        );
        assert_eq!(stored(&mut c, &tables).await?, before, "stopped at {table}");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("drop trigger stop_here on {table}")))
            .execute(&mut *c)
            .await?;
    }
    clinvar::diff_release(&e.db.pool, &e.blobs, &next).await?;
    let after = stored(&mut c, &tables).await?;
    for (table, (before, after)) in tables.iter().zip(before.iter().zip(&after)) {
        assert_ne!(before, after, "{table} has no part in the comparison");
    }
    Ok(())
}

async fn stored(c: &mut PgConnection, tables: &[&str]) -> anyhow::Result<Vec<Value>> {
    let mut out = Vec::new();
    for table in tables {
        let sql = format!("select coalesce(jsonb_agg(to_jsonb(t) order by to_jsonb(t)::text), '[]') from {table} t");
        out.push(sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_one(&mut *c).await?);
    }
    Ok(out)
}

/// A change that is kept back, but names the finding that shows, is no source for that finding: not of a class, and
/// not of whether its record was known.
#[tokio::test]
async fn a_hidden_change_of_a_visible_finding_does_not_say_that_its_record_was_known() -> R {
    let after: [&[Step]; 4] = [
        &[Without, Back("A"), Release(ONE, VUS)],
        &[Without, Back("A"), Release(ONE, PLP)],
        &[Back("A"), Release(ONE, VUS)],
        &[Release(TWO, PLP), Back("A"), Without, Release(ONE, VUS)],
    ];
    for places in [true, false] {
        for (n, after) in after.iter().enumerate() {
            let mut steps = vec![Without, Away("A"), HiddenChangeOfA, OldApp { places }];
            steps.extend_from_slice(after);
            let what = format!("case {n}, places {places}");
            assert_eq!(live(&["A", "B"], &steps).await?, live(&["A"], &steps).await?, "{what}");
        }
    }
    Ok(())
}

/// An event of this version without its mark is a fault: no guardian reads it or its alert, and it is counted. An
/// event of an older app never had one, and reads as before.
#[tokio::test]
async fn an_event_whose_mark_is_missing_does_not_show_to_a_guardian() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!([made_up("pgx", ONE, None)]);
    e.seed(&mut c, "lucia", &doc, &[]).await?;
    let release = write_release(e.dir.path(), "a.vcf", "20261001", &dpyd(PLP, MULTI), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
    let told = read(&mut c, lucia).await?;
    assert_eq!(in_short(&told), short(&[("2026-10-01", "upgraded_to_plp", true)]));
    assert_eq!(clinvar::unmarked_events(&mut c).await?, 0);

    sqlx::query("delete from genome_event_reader").execute(&mut *c).await?;
    let lost = read(&mut c, lucia).await?;
    assert_eq!((lost.entries.len(), lost.alerts.len()), (0, 0), "{lost:?}");
    assert_eq!(clinvar::unmarked_events(&mut c).await?, 1);

    sqlx::query("delete from clinvar_finding_state")
        .execute(&mut *c)
        .await?;
    assert_eq!(read(&mut c, lucia).await?, told, "an older app compared this release");
    assert_eq!(clinvar::unmarked_events(&mut c).await?, 0);
    Ok(())
}

/// A record that never made an entry, of a finding that names no record number. An older app kept it without its
/// place, the finding was withdrawn, and a release omitted the record. When it comes back it is nothing new.
#[tokio::test]
async fn a_record_that_waited_without_its_place_does_not_come_back_as_new() -> R {
    for (class, told) in [(VUS, 0), (PLP, 1)] {
        let steps = [
            Release(ONE, class),
            OldApp { places: false },
            Away("A"),
            Without,
            Without,
            Back("A"),
            Without,
            Release(ONE, class),
        ];
        let seen = paired(class, &["A", "B"], &steps).await?;
        let last = seen.last().ok_or_else(|| anyhow::anyhow!("no reading"))?;
        assert_eq!(
            (last.entries.len(), last.alerts.len()),
            (told, told),
            "{class}: {last:#?}"
        );
    }
    Ok(())
}

/// The index of 1906 is the one the migration writes, also over an index of the same name with another definition.
#[tokio::test]
async fn an_index_of_the_same_name_does_not_stay() -> R {
    let e = env().await?;
    let mut c = e.db.pool.acquire().await?;
    let shown = "select indexdef from pg_indexes where indexname = 'genome_finding_variants'";
    let first: String = sqlx::query_scalar(shown).fetch_one(&mut *c).await?;
    assert!(
        first.contains("jsonb_path_ops") && first.contains("fastupdate"),
        "{first}"
    );
    sqlx::raw_sql("drop index genome_finding_variants; create index genome_finding_variants on genome_finding (gene)")
        .execute(&mut *c)
        .await?;
    let sql = include_str!("../../../../migrations/1906_clinvar_finding_baseline.sql");
    let last = sql.trim_end().rsplit("\n\n").next().unwrap_or_default();
    assert!(last.contains("genome_finding_variants"), "{last}");
    sqlx::raw_sql(last).execute(&mut *c).await?;
    let again: String = sqlx::query_scalar(shown).fetch_one(&mut *c).await?;
    assert_eq!(again, first, "the index after the migration");
    Ok(())
}
