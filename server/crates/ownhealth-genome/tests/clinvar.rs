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

/// The alerts of the person. The guardians of a minor have their own, which is on file for a person of every age.
async fn alerts_of(c: &mut PgConnection, profile: Uuid) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select r.payload from review_item r join clinvar_alert a on a.item_id = r.id and not a.minor \
         where r.kind = 'genome_reinterpretation' and r.profile_id = $1 order by r.payload->>'event_id'",
    )
    .bind(profile)
    .fetch_all(c)
    .await?)
}

/// The person's review items of one event kind, found through genome_event: the item itself does not say.
async fn alert_for(c: &mut PgConnection, profile: Uuid, kind: &str) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select r.payload from review_item r join genome_event g on g.id = r.ref_id \
         join clinvar_alert a on a.item_id = r.id and not a.minor where r.kind = 'genome_reinterpretation' and r.profile_id = $1 and g.kind = $2 order by g.release_to",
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
    let reasons: Vec<Vec<String>> = sqlx::query_scalar(
        "select r.reasons from review_item r join clinvar_alert a on a.item_id = r.id and not a.minor \
         where r.kind = 'genome_reinterpretation'",
    )
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(reasons.len(), 5, "{reasons:?}");
    // Lucia's guardians were not shown the class that went down, so nobody has an alert of it, now or later.
    // BRCA2 has one although the person does not see sensitive results: what is stored does not depend on the switch.
    let raised: Vec<(String, i64, String, String)> = sqlx::query_as(
        "select p.slug, e.variation_id, e.kind, e.release_to from review_item r join genome_event e on e.id = r.ref_id \
         join clinvar_alert a on a.item_id = r.id and not a.minor join profile p on p.id = r.profile_id where r.kind = 'genome_reinterpretation' order by 1, 4, 2",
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
         join clinvar_alert a on a.item_id = r.id and not a.minor \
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
    retract_assay(&mut c, alex, "wgs").await?;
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
         join clinvar_alert a on a.item_id = r.id and not a.minor \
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
    let kinds: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select e.kind from genome_event e where e.profile_id = $1 and e.variation_id = 900020 \
         and e.release_to = '2026-10-19' and not {} order by e.kind",
        clinvar::other_reader_sql("e", false)
    )))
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
    kinds_read(c, alex, vid, false).await
}

/// The same for the person of age or, with `minor`, for the guardians of a child.
async fn kinds_read(c: &mut PgConnection, person: Uuid, vid: i64, minor: bool) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select e.kind from genome_event e where e.profile_id = $1 and e.variation_id = $2 and not {} \
         order by e.release_to, e.kind",
        ownhealth_genome::withdrawal::withdrawn_event_sql("e", "null", true, minor)
    )))
    .bind(person)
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
         join clinvar_alert a on a.item_id = r.id and not a.minor \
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
    // this version compared the release, so nothing but the gene can keep a record back
    sqlx::query(
        "insert into clinvar_finding_state (dataset_id, release_date, starts) select id, '2026-10-12', false \
         from genome_dataset where profile_id = $1",
    )
    .bind(lucia)
    .execute(&mut *c)
    .await?;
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
    // When ClinVar files that record under a gene that is not sensitive, every reader has it.
    for (gene, open) in [("BRCA2", false), ("SYNTH3", true)] {
        sqlx::query("update clinvar_carried set gene = $1 where variation_id = 900071")
            .bind(gene)
            .execute(&mut *c)
            .await?;
        let minors = vec![("SYNTH3".to_string(), open)];
        assert_eq!(
            sorted(shown(&mut c, Gate::new(true, false)).await?),
            both(true, true),
            "{gene}"
        );
        assert_eq!(
            sorted(shown(&mut c, Gate::new(false, false)).await?),
            both(true, open),
            "{gene}"
        );
        assert_eq!(sorted(shown(&mut c, Gate::new(true, true)).await?), minors, "{gene}");
        assert_eq!(sorted(shown(&mut c, Gate::new(false, true)).await?), minors, "{gene}");
    }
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
    sqlx::query(
        "insert into clinvar_finding_state (dataset_id, release_date, starts) values ($1, '2026-10-05', false)",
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
    let before = clinvar::list_dataset_comparisons(&mut c, e.profile("alex"), false).await?;
    assert_eq!(before.len(), 2, "{before:?}");
    assert!(
        before
            .iter()
            .all(|d| d.state == "awaiting_comparison" && d.basis.is_none() && d.last_compared_release.is_none())
    );

    let one = write_release(e.dir.path(), "one.vcf", "20261005", &release_one(), false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;

    let after = clinvar::list_dataset_comparisons(&mut c, e.profile("alex"), false).await?;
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

    let datasets = clinvar::list_dataset_comparisons(&mut c, e.profile("alex"), false).await?;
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

    let lucia = clinvar::list_dataset_comparisons(&mut c, e.profile("lucia"), true).await?;
    assert_eq!(lucia[0].state, "unsupported");
    assert_eq!(lucia[0].basis, None);
    assert_eq!(lucia[0].last_compared_release, None);

    let alex_before = clinvar::list_dataset_comparisons(&mut c, e.profile("alex"), false).await?;
    assert_eq!(alex_before[0].state, "compared");
    assert_eq!(
        alex_before[0].last_compared_release,
        NaiveDate::from_ymd_opt(2026, 10, 5)
    );

    // Break Alex's calls VCF before the second release: Alex becomes failed but retains 2026-10-05;
    // Sam still advances to 2026-10-12.
    unsort_alex_calls(&e, &mut c).await?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;

    let alex_after = clinvar::list_dataset_comparisons(&mut c, e.profile("alex"), false).await?;
    assert_eq!(alex_after[0].state, "failed");
    assert_eq!(alex_after[0].basis.as_deref(), Some("vcf"));
    assert_eq!(
        alex_after[0].last_compared_release,
        NaiveDate::from_ymd_opt(2026, 10, 5),
        "last successful release must be retained when a later release fails"
    );

    let sam_after = clinvar::list_dataset_comparisons(&mut c, e.profile("sam"), false).await?;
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
    /// The first comparison was made by an app from before migration 1899, which kept no place for a record.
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
        if self.no_place {
            as_an_older_app(&mut c).await?;
        }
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
                old_app(&mut c, false).await?;
            }
        }
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select jsonb_build_object('to', e.release_to, 'kind', e.kind, 'old', e.old, 'alerted', e.alerted, \
             'item', exists (select 1 from review_item r join genome_event o on o.id = r.ref_id \
             join clinvar_alert a on a.item_id = r.id and a.minor <> $2 where o.dataset_id = e.dataset_id and o.variation_id = e.variation_id and o.release_to = e.release_to \
             and (o.id = e.id or e.alerted))) from genome_event e \
             where e.profile_id = $1 and ($2 or not (e.sensitive or e.adult_onset or e.carrier)) \
             and not {} order by e.release_to",
            clinvar::other_reader_sql("e", grown.is_none())
        )))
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
    assert_eq!(told(&alone), [("2026-10-19", "upgraded_to_plp", true)]);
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
        // compared by this version
        sqlx::query(
            "insert into clinvar_finding_state (dataset_id, release_date, starts) \
             select distinct dataset_id, release_date, false from clinvar_carried on conflict do nothing",
        )
        .execute(&mut *c)
        .await?;
        let [minor, adult] = now_of_shown(&e, &mut c).await?;
        assert_eq!(minor["release"], "2026-10-05", "second file at {site:?}: {minor}");
        assert_eq!(adult["release"], day, "{adult}");
    }
    Ok(())
}

/// A file with calls has a record at two variants, and a newer file, not compared yet, has a finding that shows at one
/// of them. The current class that a guardian reads there is the same with and without a finding kept back in the first
/// file, wherever that one is and whether or not it names the record. It comes with the comparison of the newer file
/// (#600).
#[tokio::test]
async fn the_current_class_does_not_depend_on_a_hidden_finding_in_a_file_with_calls() -> R {
    let hidden = [
        None,
        Some(synth("DPYD", SYNTH_OTHER, None)),
        Some(synth("DPYD", SYNTH, None)),
        Some(synth("DPYD", SYNTH_OTHER, Some(900040))),
    ];
    for classes in [[PLP, BLB], [BLB, PLP], [PLP, PLP], [VUS, VUS]] {
        let mut read = Vec::new();
        for kept_back in &hidden {
            let e = env().await?;
            let mut c = e.conn().await?;
            let mut doc = synthetic::lucia_facts();
            // a file has a finding: this one is about something else
            doc["facts"] = json!([made_up("pgx", ("4", 1_000_800, "C", "T"), None)]);
            if let (Some(own), Some(facts)) = (kept_back, doc["facts"].as_array_mut()) {
                facts.push(own.clone());
            }
            let calls =
                [SYNTH_OTHER, SYNTH].map(|(chrom, pos, r, a)| VcfRow::new(&format!("chr{chrom}"), pos, r, a, "0/1"));
            let calls = [("calls_vcf".to_string(), write_vcf("LR-01.vcf.gz", &calls, "LR-01")?)];
            let owner = ownhealth_core::blobs::BlobOwner::Reference;
            let (doc, attached) = synthetic::with_files(&doc, &e.blobs, owner, &calls)?;
            e.seed(&mut c, "lucia", &doc, &attached).await?;
            let rows = [
                cv(SYNTH, 900040, classes[0], MULTI, "SYNTH3"),
                cv(SYNTH_OTHER, 900040, classes[1], MULTI, "SYNTH3"),
            ];
            let first = write_release(e.dir.path(), "one.vcf", "20261005", &rows, false)?;
            clinvar::diff_release(&e.db.pool, &e.blobs, &first).await?;
            let mut newer = synthetic::lucia_facts();
            newer["subject"]["sample_id"] = json!("SECOND");
            newer["facts"] = json!([synth("SYNTH3", SYNTH, Some(900040))]);
            e.seed(&mut c, "lucia", &newer, &[]).await?;
            let [before, _] = now_of_shown(&e, &mut c).await?;
            let second = write_release(e.dir.path(), "two.vcf", "20261012", &rows, false)?;
            clinvar::diff_release(&e.db.pool, &e.blobs, &second).await?;
            let [after, _] = now_of_shown(&e, &mut c).await?;
            read.push([before, after]);
        }
        for (n, with) in read.iter().enumerate() {
            assert_eq!(*with, read[0], "{classes:?}, hidden finding {n}");
        }
        let class = json!({"class": clinvar::class_of(classes[0]), "stars": 2, "release": "2026-10-12"});
        assert_eq!(read[0], [Value::Null, class], "{classes:?}");
    }
    Ok(())
}

/// One step in the years of a made-up person. A step about a finding the person does not have does nothing.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// The next ClinVar release has the record at this variant, with this class.
    Release((&'static str, i64, &'static str, &'static str), &'static str),
    /// The last release is compared once more, with the record at this variant.
    Again((&'static str, i64, &'static str, &'static str), &'static str),
    /// The next release has the record more than once.
    Rows(&'static [Row]),
    /// The same with another review status than that of several submitters.
    Reviewed(&'static [Row], &'static str),
    /// The next release does not have the record.
    Without,
    /// The older app kept no row: the last release had none of the person's records.
    NoRows,
    /// Every alert so far is dismissed.
    Dismissed,
    /// The reader dismisses the alerts that they have now.
    DismissShown,
    /// The same with this text, or a rejection. A rejected alert can be opened again.
    DismissWith(&'static str),
    Reject,
    Reopen,
    /// One more genome file, of this sample and with these findings. It replaces a file of the same sample.
    File(&'static str, &'static [&'static str]),
    /// The same from a chip.
    Chip(&'static str, &'static [&'static str]),
    /// The genome file with this number, counted from 1, is retracted.
    Retract(usize),
    /// The switch for sensitive results.
    Switch(bool),
    /// A finding is withdrawn or restored.
    Away(&'static str),
    Back(&'static str),
    /// An app from before migration 1929 withdraws the first finding, which hides the second one.
    OldAppAway(&'static str, &'static str),
    /// The date of birth says that the person is of age, or a child.
    Grown,
    Child,
    /// The household's age of majority. The person is a child of a few years.
    Majority(i32),
    /// The app starts and checks the stored flags again.
    Start,
    /// All that an app from before migration 1929 left on file. `places`: it stored where a record stands.
    OldApp {
        places: bool,
    },
    /// The same for the last release: from before migration 1897, it stored neither the finding of a change nor a place.
    LastRelease,
}
use Step::{
    Again, Away, Back, Child, Chip, DismissShown, DismissWith, Dismissed, File, Grown, LastRelease, Majority, NoRows,
    OldApp, OldAppAway, Reject, Release, Reopen, Retract, Reviewed, Rows, Start, Switch, Without,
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
    /// The person has none of the findings that are kept back ([`HIDDEN`]).
    open_only: bool,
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
    matches!(step, Release(..) | Rows(_) | Reviewed(..) | Without)
}

const PLP: &str = "Pathogenic";
const VUS: &str = "Uncertain_significance";
const BLB: &str = "Benign";
/// Two variants of one gene of the carrier panel. Together they show; when one is withdrawn, the other is kept back.
const PAIR_ONE: (&str, i64, &str, &str) = ("6", 26_092_913, "G", "A");
const PAIR_TWO: (&str, i64, &str, &str) = ("6", 26_091_128, "C", "G");

/// Another variant that the calls of no file have, in a gene of the carrier panel.
const FAR: (&str, i64, &str, &str) = ("9", 600_100, "C", "T");
/// The findings that are always kept back.
const HIDDEN: [&str; 4] = ["B", "H", "J", "K"];

/// The findings by name. A, E and M show, and M is another result at the variant of A. B is kept back, and so are H, at
/// the variant of A, and J and K, at [`FAR`]. The file says P/LP of B, H and J, and not of K. C and D show each other.
fn cast(names: &[&'static str], w: World) -> Vec<(&'static str, Value)> {
    let pair = |at: (&str, i64, &str, &str)| {
        let mut fact = synth("HFE", at, None);
        fact["condition"]["inheritance"] = json!("AR");
        fact
    };
    names
        .iter()
        .filter(|name| !w.open_only || !HIDDEN.contains(*name))
        .map(|name| {
            let fact = match *name {
                "A" => made_up("pgx", w.at(DPYD_REF), None),
                // off the list of places only the name of a carrier gene hides a finding
                "B" if w.unlisted => synth("DPYD", w.at(DPYD_OTHER), None),
                "B" => made_up("carrier", w.at(DPYD_OTHER), None),
                "H" => made_up("carrier", w.at(DPYD_REF), None),
                "M" => made_up("monogenic_pathogenic", w.at(DPYD_REF), None),
                "J" => made_up("carrier", FAR, None),
                "K" => {
                    let mut fact = made_up("trait", FAR, None);
                    if let Some(fact) = fact.as_object_mut() {
                        fact.shift_remove("condition");
                    }
                    if let Some(evidence) = fact["evidence"].as_object_mut() {
                        evidence.shift_remove("clinvar_stars");
                    }
                    fact
                }
                "C" => pair(PAIR_ONE),
                // one finding with both variants
                "E" => {
                    let mut fact = made_up("pgx", ONE, None);
                    let other = made_up("pgx", TWO, None)["variants"][0].clone();
                    if let Some(variants) = fact["variants"].as_array_mut() {
                        variants.push(other);
                    }
                    fact
                }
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
    /// Each change: its genome file, release, record, earlier release, kind, both classes, its finding and whether it
    /// alerts.
    entries: Vec<Value>,
    /// Each alert with its words, its state, its genome file and the release of the change it tells of.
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
    let own = cast(names, w);
    let mut facts = own.clone();
    for step in steps {
        if let File(_, more) | Chip(_, more) = step {
            facts.extend(cast(more, w));
        }
    }
    let id = |name: &str| {
        let own = facts.iter().find(|(n, _)| *n == name);
        own.and_then(|(_, f)| f["id"].as_str()).map(str::to_string)
    };
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = facts_of(own);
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
    if steps.iter().any(|s| matches!(s, OldApp { .. } | LastRelease)) {
        as_an_older_app(&mut c).await?;
    }
    let mut out = Vec::new();
    let mut day = 0;
    let mut number = 1;
    let mut older: Vec<Value> = Vec::new();
    for (n, step) in steps.iter().enumerate() {
        match *step {
            Release(..) | Again(..) | Rows(_) | Reviewed(..) | Without => {
                day += i32::from(is_release(step));
                let review = if let Reviewed(_, review) = *step { review } else { MULTI };
                let row = |at, class| cv(w.at(at), 900040, class, review, w.gene.unwrap_or("DPYD"));
                let mut rows = match *step {
                    Release(at, class) | Again(at, class) => vec![row(at, class)],
                    Rows(rows) | Reviewed(rows, _) => rows.iter().map(|(at, class)| row(*at, class)).collect(),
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
                set_majority(e, &mut c, age).await?;
            }
            Start => {
                ownhealth_genome::ingest::recheck_stored_flags(&e.db.pool).await?;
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
            DismissShown => decide_shown(&mut c, lucia, "open", "dismissed", None).await?,
            DismissWith(text) => decide_shown(&mut c, lucia, "open", "dismissed", Some(text)).await?,
            Reject => decide_shown(&mut c, lucia, "open", "rejected", Some("a made-up reason")).await?,
            Reopen => decide_shown(&mut c, lucia, "rejected", "open", None).await?,
            File(sample, names) | Chip(sample, names) => {
                number += 1;
                let mut doc = synthetic::lucia_facts();
                doc["subject"]["sample_id"] = json!(sample);
                // no two files have the same content
                doc["provenance"]["version"] = json!(format!("0.{number}"));
                doc["facts"] = facts_of(cast(names, w));
                let (file, _) = e.seed(&mut c, "lucia", &doc, &[]).await?;
                if matches!(step, Chip(..)) {
                    sqlx::query("update genome_dataset set assay = 'chip' where document_id = $1")
                        .bind(file)
                        .execute(&mut *c)
                        .await?;
                }
            }
            Retract(n) => {
                let file = file_number(&mut c, lucia, n).await?;
                retract(&mut c, lucia, file).await?;
            }
            Switch(on) => {
                sqlx::query("update profile set genome_sensitive_ui = $2 where id = $1")
                    .bind(lucia)
                    .bind(on)
                    .execute(&mut *c)
                    .await?;
            }
            NoRows => {
                sqlx::query("delete from clinvar_carried").execute(&mut *c).await?;
            }
            Dismissed => {
                sqlx::query("update review_item set status = 'dismissed' where kind = 'genome_reinterpretation'")
                    .execute(&mut *c)
                    .await?;
            }
        }
        // nothing alters a change of the older app, but for the flags of its finding and its place
        if matches!(step, OldApp { .. } | LastRelease) {
            older = as_told(&mut c).await?;
        }
        let on_file = as_told(&mut c).await?;
        for change in &older {
            assert!(
                on_file.contains(change),
                "{steps:?}, step {n}: an older change is another one: {change}"
            );
        }
        let now = read(&mut c, lucia).await?;
        for (list, by_file) in [(&now.entries, true), (&now.alerts, false)] {
            // an alert that went with its file can have a new one of another file beside it
            let told = list.iter().filter(|v| v["reason"] != "document retracted");
            let mut told: Vec<String> = told
                .map(|v| {
                    let file = v["file"].as_i64().filter(|_| by_file);
                    format!("{} {} {file:?}", v["to"], v["record"])
                })
                .collect();
            told.sort();
            let all = told.len();
            told.dedup();
            assert_eq!(told.len(), all, "{steps:?}, step {n}: one change told twice: {now:#?}");
        }
        for entry in now.entries.iter().filter(|entry| entry["alerted"] == true) {
            let there = now.alerts.iter().any(|alert| alert["to"] == entry["to"]);
            assert!(there, "{steps:?}, step {n}: a change without its alert: {now:#?}");
        }
        out.push(now);
    }
    Ok(out)
}

/// The findings of one file. One without any would be refused, so it has one about something else.
fn facts_of(own: Vec<(&'static str, Value)>) -> Value {
    if own.is_empty() {
        return json!([made_up("pgx", ("4", 1_000_800, "C", "T"), None)]);
    }
    own.into_iter().map(|(_, fact)| fact).collect()
}

/// What each change on file tells, without what may still change: the flags of its finding and its place.
async fn as_told(c: &mut PgConnection) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(
        "select to_jsonb(e) - array['sensitive', 'adult_onset', 'carrier', 'chrom', 'pos', 'ref_allele', 'alt_allele'] \
         from genome_event e order by e.id",
    )
    .fetch_all(c)
    .await?)
}

/// The document of a genome file by its number, counted from 1 in the order in which the files came.
async fn file_number(c: &mut PgConnection, person: Uuid, n: usize) -> anyhow::Result<Uuid> {
    let files: Vec<Uuid> =
        sqlx::query_scalar("select document_id from genome_dataset where profile_id = $1 order by imported_at, id")
            .bind(person)
            .fetch_all(c)
            .await?;
    files.get(n - 1).copied().ok_or_else(|| anyhow::anyhow!("no file {n}"))
}

/// A genome file is retracted in one transaction, as the route does it: its findings first, then the alerts, then the
/// document.
async fn retract(c: &mut PgConnection, person: Uuid, document: Uuid) -> R {
    use sqlx::Connection as _;
    let mut tx = c.begin().await?;
    ownhealth_genome::withdrawal::lock_person(&mut tx, person).await?;
    retract_in(&mut tx, document).await?;
    tx.commit().await?;
    Ok(())
}

/// What [`retract`] does once it holds the person.
async fn retract_in(c: &mut PgConnection, document: Uuid) -> R {
    sqlx::query(
        "update genome_finding set status = 'retracted', status_reason = 'document retracted: a made-up reason' \
         where status = 'current' and dataset_id in (select id from genome_dataset where document_id = $1)",
    )
    .bind(document)
    .execute(&mut *c)
    .await?;
    clinvar::hand_over_alerts(&mut *c, document).await?;
    for sql in [
        "update review_item set status = 'dismissed', decided_at = now(), decision_reason = 'document retracted' \
         where document_id = $1 and status = 'open'",
        "update document set status = 'retracted' where id = $1",
    ] {
        sqlx::query(sql).bind(document).execute(&mut *c).await?;
    }
    Ok(())
}

/// The reader of the person decides each alert that they have now in the state `from`.
async fn decide_shown(c: &mut PgConnection, person: Uuid, from: &str, to: &str, reason: Option<&str>) -> R {
    let profile = ownhealth_core::access::get_profile(&mut *c, person).await?;
    let profile = profile.ok_or_else(|| anyhow::anyhow!("no such person"))?;
    let items: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where kind = 'genome_reinterpretation' and profile_id = $1 and status = $2",
    )
    .bind(person)
    .bind(from)
    .fetch_all(&mut *c)
    .await?;
    for id in items {
        let Some(item) = ownhealth_core::review::get_item(&mut *c, id).await? else {
            continue;
        };
        if clinvar::alert_shown(&mut *c, &item, &profile).await?.is_some() {
            sqlx::query("update review_item set status = $2, decision_reason = $3 where id = $1")
                .bind(id)
                .bind(to)
                .bind(reason)
                .execute(&mut *c)
                .await?;
        }
    }
    Ok(())
}

/// The household changes the age of majority, as the settings page does it.
async fn set_majority(e: &Env, c: &mut PgConnection, years: i32) -> R {
    use sqlx::Connection as _;
    let mut tx = c.begin().await?;
    sqlx::query(
        "insert into household_setting (household_id, key, value) values ($1, 'age_of_majority', $2) \
         on conflict (household_id, key) do update set value = excluded.value",
    )
    .bind(e.fam.household_id)
    .bind(json!(years))
    .execute(&mut *tx)
    .await?;
    for person in clinvar::persons_with_genome(&mut tx, e.fam.household_id).await? {
        clinvar::settle_alerts(&mut tx, person).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Until [`old_app`], a change of the guardians is not passed on to the person: an older app has nothing like it. What
/// passes one on finds that its three statements change no row.
async fn as_an_older_app(c: &mut PgConnection) -> R {
    sqlx::raw_sql(
        "create function older_app() returns trigger language plpgsql as $$ begin
           if tg_table_name = 'genome_event_reader' then
             perform set_config('test.passed_on', 'yes', true);
           elsif tg_table_name = 'clinvar_withdrawn_baseline' then
             if coalesce(current_setting('test.passed_on', true), '') <> 'yes' then return old; end if;
             perform set_config('test.passed_on', '', true);
           end if;
           return null;
         end $$;
         create trigger older_app before update on genome_event_reader for each row
           when (old.minor and new.minor is null) execute function older_app();
         create trigger older_app before update on genome_event for each row
           when (new.alerted and not old.alerted) execute function older_app();
         create trigger older_app before delete on clinvar_withdrawn_baseline for each row
           execute function older_app();",
    )
    .execute(c)
    .await?;
    Ok(())
}

/// Leave on file what an app from before migration 1929 has there: one waiting class per record, one event per change, as
/// all findings together tell it, and the person's alerts alone.
async fn old_app(c: &mut PgConnection, places: bool) -> R {
    for sql in [
        "drop function if exists older_app() cascade",
        "delete from review_item r using clinvar_alert a where a.item_id = r.id and a.minor",
        "delete from genome_event where id in (select event_id from genome_event_reader where minor)",
        "delete from genome_event_reader",
        "delete from clinvar_finding_baseline",
        "delete from clinvar_finding_state",
        "update clinvar_alert set for_a_minor = null",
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

/// SQL for the number of the genome file of the change `e`, as [`file_number`] counts.
const FILE_OF_DATASET: &str = "(select count(*) from genome_dataset own join genome_dataset n \
    on n.profile_id = own.profile_id and (n.imported_at, n.id) <= (own.imported_at, own.id) where own.id = e.dataset_id)";

/// What the reader has now: the list of changes as the app and an agent read it, and the alerts that show.
async fn read(c: &mut PgConnection, person: Uuid) -> anyhow::Result<Read> {
    let profile = ownhealth_core::access::get_profile(&mut *c, person).await?;
    let profile = profile.ok_or_else(|| anyhow::anyhow!("no such person"))?;
    let minor = clinvar::is_minor_now(&mut *c, &profile).await?;
    let mut rows: Vec<(Uuid, Uuid, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select e.id, e.dataset_id, jsonb_build_object('file', {FILE_OF_DATASET}, \
         'to', e.release_to, 'record', e.variation_id, 'from', e.release_from, \
         'kind', e.kind, 'old', e.old, 'new', e.new, 'fact', e.fact_id, 'alerted', e.alerted, \
         'place', jsonb_build_array(e.chrom, e.pos, e.ref_allele, e.alt_allele), \
         'kept', e.sensitive or e.adult_onset or e.carrier) from genome_event e \
         where e.profile_id = $1 and not ({minor} and (e.sensitive or e.adult_onset or e.carrier)) and not {} \
         and not {} order by e.release_to, {FILE_OF_DATASET}, e.variation_id, e.id",
        clinvar::other_reader_sql("e", minor),
        ownhealth_genome::withdrawal::withdrawn_event_sql("e", "null", true, minor)
    )))
    .bind(person)
    .fetch_all(&mut *c)
    .await?;
    // one line for a genome file, a record and a release, as in the app
    clinvar::one_line_each(&mut rows, |(id, dataset, row)| {
        let of = (*dataset, row["record"].to_string(), row["to"].to_string());
        (
            of,
            (row["alerted"] != true, row["fact"].as_str().map(str::to_string), *id),
        )
    });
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
        if let Some(mut payload) = clinvar::alert_shown(&mut *c, &item, &profile).await? {
            payload["to"] = payload["release_to"].clone();
            payload["status"] = json!(item.status);
            payload["reason"] = json!(item.decision_reason);
            let event = payload.as_object_mut().and_then(|p| p.shift_remove("event_id"));
            let event: Uuid = serde_json::from_value(event.unwrap_or_default())?;
            // the change it names is never one this reader does not have, and the document is the one of that change
            let own: Option<(bool, Uuid, i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "select e.alerted, d.document_id, e.variation_id, {FILE_OF_DATASET} from genome_event e \
                 join genome_dataset d on d.id = e.dataset_id where e.id = $1 and not {} \
                 and not ({minor} and (e.sensitive or e.adult_onset or e.carrier))",
                clinvar::other_reader_sql("e", minor)
            )))
            .bind(event)
            .fetch_optional(&mut *c)
            .await?;
            let Some((true, document, record, file)) = own else {
                anyhow::bail!("an alert of another reader's change: {payload}");
            };
            assert_eq!(item.document_id, Some(document), "the file of the change: {payload}");
            payload["record"] = json!(record);
            payload["file"] = json!(file);
            alerts.push(payload);
        }
    }
    alerts.sort_by_key(|a| (a["to"].to_string(), a["status"].to_string(), a["file"].to_string()));
    Ok(Read {
        minor,
        entries: rows.into_iter().map(|(_, _, row)| row).collect(),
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

/// `lived` is what a person read after each step up to now, when they are of age. `adult` is a person with the same steps
/// who was always of age, with one step more at its start. If the first one never was a minor, they read the same. Else:
///
/// - On the day they come of age, they have an alert of every class that the guardians had one of.
/// - They have every line of the adult, and every alert, or know the same class from an earlier release. A minor gets no
///   alert when the class of a finding that is kept back goes down, and none of it later.
/// - Every other line was the guardians', or is of a finding that is kept back from them.
fn of_age(what: &str, steps: &[Step], lived: &[Read], adult: &[Read]) {
    let Some(now) = lived.last() else { return };
    let always = &adult[lived.len()];
    if lived.iter().all(|read| !read.minor) {
        assert_eq!(now, always, "{what}");
        return;
    }
    let knows = |told: &Value, alert: bool| {
        now.entries.iter().any(|own| {
            own["record"] == told["record"]
                && own["new"]["class"] == told["new"]["class"]
                && own["to"].as_str() <= told["to"].as_str()
                && (own["alerted"] == true || !alert)
        })
    };
    if let [.., before, _] = lived
        && before.minor
    {
        for told in before.entries.iter().filter(|e| e["alerted"] == true) {
            assert!(
                knows(told, true),
                "{what}: the guardians had an alert: {told}, {now:#?}"
            );
        }
    }
    let compared = steps.iter().zip(lived).filter(|(step, _)| is_release(step));
    let releases: Vec<bool> = compared.map(|(_, read)| read.minor).collect();
    let as_a_minor = |to: &Value| {
        let day = |n: usize| *to == format!("2026-10-{:02}", n + 1).as_str();
        (0..releases.len()).any(|n| releases[n] && day(n))
    };
    for told in &always.entries {
        assert!(knows(told, false), "{what}: a line of an adult: {told}, {now:#?}");
        let down = matches!(
            told["kind"].as_str(),
            Some("downgraded_from_plp" | "became_conflicting")
        );
        let quiet = told["kept"] == true && down && as_a_minor(&told["to"]);
        let needs = told["alerted"] == true && !quiet;
        assert!(
            !needs || knows(told, true),
            "{what}: an alert of an adult: {told}, {now:#?}"
        );
    }
    let same = |a: &Value, b: &Value| {
        ["to", "record", "kind", "old", "new", "fact"]
            .iter()
            .all(|k| a[*k] == b[*k])
    };
    for own in &now.entries {
        let line = |e: &&Value| e["to"] == own["to"] && e["record"] == own["record"];
        match always.entries.iter().find(line) {
            Some(other) => assert!(
                other["alerted"] != own["alerted"] || same(own, other),
                "{what}: {own}, {other}"
            ),
            None => {
                let mut guardians = lived.iter().filter(|read| read.minor).flat_map(|read| &read.entries);
                assert!(
                    own["kept"] == true || guardians.any(|e| same(e, own)),
                    "{what}: a line that nobody was told of: {own}"
                );
            }
        }
    }
}

async fn paired(what: &str, names: &[&'static str], steps: &[Step]) -> anyhow::Result<Vec<Read>> {
    paired_in(World::default(), what, names, steps).await
}

/// `steps` for a person with every finding of `names`, for one without those that are kept back, and for an adult with
/// all of them. After every step a guardian reads the same with and without them, and a person of age what [`of_age`] says. Gives what the first
/// person reads.
async fn paired_in(w: World, what: &str, names: &[&'static str], steps: &[Step]) -> anyhow::Result<Vec<Read>> {
    let grown: Vec<Step> = std::iter::once(Grown)
        .chain(steps.iter().map(|s| match s {
            Child | Majority(_) => Grown,
            other => *other,
        }))
        .collect();
    let with = live_in(w, names, steps).await?;
    let open_only = World { open_only: true, ..w };
    let alone = live_in(open_only, names, steps).await?;
    let adult = live_in(w, names, &grown).await?;
    for (n, seen) in with.iter().enumerate() {
        if seen.minor {
            assert_eq!(*seen, alone[n], "{what}, the guardian after step {n}, {:?}", steps[n]);
        } else {
            let what = format!("{what}, of age after step {n}, {:?}", steps[n]);
            of_age(&what, steps, &with[..=n], &adult);
        }
    }
    Ok(with)
}

/// A line of an older app has no place, and the next comparison gives it the one of the record, if a row of its own
/// finding has it.
#[tokio::test]
async fn an_older_line_gets_its_place_from_a_row_of_its_own_finding() -> R {
    for vcf in [false, true] {
        let w = World {
            vcf,
            ..World::default()
        };
        for (at, own) in [(ONE, true), (TWO, vcf)] {
            let steps = [Release(ONE, PLP), OldApp { places: false }, Release(at, PLP), Grown];
            for names in [&["A", "B"][..], &["A"]] {
                let read = live_in(w, names, &steps).await?.pop();
                let line = read.and_then(|read| read.entries.first().cloned()).unwrap_or_default();
                assert_eq!(line["to"], "2026-10-01", "vcf {vcf}, {at:?}, {names:?}");
                let place = if own { json!(at.1) } else { Value::Null };
                assert_eq!(line["place"][1], place, "vcf {vcf}, {at:?}, {names:?}");
            }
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

/// A record moves between the variants while findings are withdrawn (#600). The person reads the whole history after each
/// release: a downgrade once, with its alert and compared with the class from before the withdrawals, or an upgrade
/// once, whether or not they were of age when the next release came. An adult reads the same changes with the same
/// releases. A guardian reads the same with and without the hidden finding.
#[tokio::test]
async fn a_record_that_moves_during_withdrawals_is_told_once_with_its_alert() -> R {
    let downgrade = vec![
        Release(TWO, PLP),
        Away("B"),
        Release(TWO, BLB),
        Away("A"),
        Release(ONE, VUS),
        Grown,
        Back("A"),
        Back("B"),
        Release(TWO, VUS),
    ];
    let upgrade = |grown: usize| {
        let mut steps = vec![Release(ONE, BLB), Away("A")];
        steps.extend([Release(TWO, PLP); 3]);
        steps.insert(grown, Grown);
        steps
    };
    let up = ("2026-10-02", UP, true);
    for (what, steps, change) in [
        ("a downgrade", downgrade, ("2026-10-04", DOWN, true)),
        ("an upgrade, of age after the next release", upgrade(4), up),
        ("an upgrade, of age before the next release", upgrade(3), up),
    ] {
        let lived = paired(what, &["A", "B"], &steps).await?;
        let adult = live(&["A", "B"], &[&[Grown][..], &steps].concat()).await?;
        for (n, read) in lived.iter().enumerate() {
            let releases = steps[..=n].iter().filter(|s| is_release(s)).count();
            let there = format!("2026-10-{releases:02}").as_str() >= change.0;
            let told = |yes: bool| if yes { short(&[change]) } else { Vec::new() };
            assert_eq!(in_short(read), told(there && !read.minor), "{what}, step {n}");
            assert_eq!(in_short(&adult[n + 1]), told(there), "{what}, an adult, step {n}");
        }
        let last = lived.last().map(|r| r.entries.clone()).unwrap_or_default();
        assert_eq!(last[0]["from"], "2026-10-01", "{what}: {last:?}");
    }
    Ok(())
}

/// One record that moves between the two variants is one change per release. The guardian reads it from the visible
/// history. Once the person is of age, they read the line of the whole history for that release, and no second one.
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

    // new for the guardians alone, because the file of the person has the class from the start. From the day the person is
    // of age, what the guardians were told is theirs, with an alert of their own
    let only_one = [Release(TWO, PLP), Release(ONE, PLP), Release(ONE, PLP), Grown];
    let seen = paired("only for the guardian", &["A", "B"], &only_one).await?;
    for (n, read) in seen.iter().enumerate().skip(2) {
        assert_eq!(in_short(read), short(&[up("2026-10-02")]), "step {n}");
    }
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

/// The steps of an older app, those after the upgrade, and what the guardian is told of the first release after it.
type Upgrade = (&'static str, Vec<Step>, Vec<Step>, Option<(&'static str, bool)>);

/// What an app from before migration 1929 can have left on file.
const OLD_APPS: [Step; 3] = [LastRelease, OldApp { places: false }, OldApp { places: true }];

fn upgrades() -> [Upgrade; 9] {
    let up = Some((UP, true));
    [
        (
            "a waiting class",
            vec![Release(ONE, BLB), Away("A"), Release(TWO, PLP)],
            vec![Back("A"), Release(ONE, PLP)],
            up,
        ),
        (
            "two withdrawals",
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
            "told, and the same class now",
            vec![Release(ONE, PLP), Away("A"), Release(TWO, BLB), Back("A")],
            vec![Release(ONE, PLP)],
            up,
        ),
        (
            "told, and not P/LP now",
            vec![Release(ONE, PLP), Away("A"), Release(TWO, BLB)],
            vec![Back("A"), Release(ONE, VUS)],
            None,
        ),
        (
            "the record moves",
            vec![Release(TWO, PLP), Release(ONE, PLP)],
            vec![Release(ONE, PLP)],
            up,
        ),
        (
            "the record of the other finding",
            vec![Release(TWO, PLP)],
            vec![Release(ONE, PLP)],
            up,
        ),
        (
            "still withdrawn, and restored later",
            vec![Release(ONE, PLP), Away("A"), Release(TWO, BLB)],
            vec![Release(TWO, BLB), Back("A"), Release(ONE, VUS)],
            None,
        ),
        (
            "a silent class",
            vec![Release(ONE, BLB), Release(ONE, BLB)],
            vec![Release(ONE, PLP)],
            up,
        ),
        (
            "a move inside the class",
            vec![Release(ONE, PLP)],
            vec![Release(ONE, "Likely_pathogenic")],
            up,
        ),
    ]
}

/// After an upgrade, or a restore of an older backup, the guardians read no change and no alert of the older app, open or
/// dismissed. The first comparison starts from the genome file. Their whole list is the same with and without a finding
/// that is kept back, after every step. Once the person is of age, they read the changes of the older app again, and have an
/// alert of each class that the guardians have one of: the one of the older app, or their own (#600).
#[tokio::test]
async fn the_first_comparison_after_an_upgrade_does_not_depend_on_a_hidden_finding() -> R {
    let [last_release, no_places, places] = OLD_APPS;
    for (what, before, after, told) in upgrades() {
        for (old, vcf, dismissed) in [
            (last_release, false, false),
            (last_release, true, true),
            (no_places, true, false),
            (places, false, true),
            (places, true, false),
        ] {
            let what = format!("{what}, {old:?}, vcf {vcf}, dismissed {dismissed}");
            let w = World {
                vcf,
                ..World::default()
            };
            let mut steps = before.clone();
            steps.extend(dismissed.then_some(Dismissed));
            let upgrade = steps.len();
            let day = format!("2026-10-{:02}", steps.iter().filter(|s| is_release(s)).count() + 1);
            steps.push(old);
            steps.extend_from_slice(&after);
            steps.push(Grown);
            let with = live_in(w, &["A", "B"], &steps).await?;
            let alone = live_in(w, &["A"], &steps).await?;
            let grown = steps.len() - 1;
            let first = upgrade + after.iter().position(is_release).unwrap_or_default() + 1;
            for n in upgrade..grown {
                assert_eq!(with[n], alone[n], "{what}, after step {n}");
                if n < first {
                    assert_eq!(
                        (in_short(&with[n]), days(&with[n])),
                        (vec![], vec![]),
                        "{what}, step {n}"
                    );
                }
            }
            let told: Vec<(&str, &str, bool)> = told.iter().map(|(k, a)| (day.as_str(), *k, *a)).collect();
            assert_eq!(in_short(&with[first]), short(&told), "{what}");

            // of age: what the older app told, as an adult reads it, and the alerts since then
            let adult = live_in(w, &["A", "B"], &[&[Grown][..], &steps].concat()).await?.pop();
            let lines = |read: &Read| -> Vec<(String, String)> {
                let all = in_short(read).into_iter().map(|(to, kind, _)| (to, kind));
                all.filter(|(to, _)| *to < day).collect()
            };
            assert_eq!(Some(lines(&with[grown])), adult.as_ref().map(lines), "{what}, of age");
            let now = &with[grown].entries;
            for told in with[grown - 1].entries.iter().filter(|e| e["alerted"] == true) {
                let known = |e: &Value| {
                    e["alerted"] == true
                        && e["new"]["class"] == told["new"]["class"]
                        && e["to"].as_str() <= told["to"].as_str()
                };
                assert!(now.iter().any(known), "{what}, of age: {told}, {now:#?}");
            }
        }
    }
    Ok(())
}

/// The comparison for a person of age goes on from the rows of the older app: they read the same as without an upgrade,
/// with every alert (#600).
#[tokio::test]
async fn an_upgrade_changes_nothing_for_a_person_of_age() -> R {
    let mut alerts = 0;
    for (what, before, after, _) in upgrades() {
        for name in ["A", "B"] {
            let steps = [&[Grown][..], &before, &[OldApp { places: true }], &after].concat();
            let not: Vec<Step> = steps.iter().copied().filter(|s| !matches!(s, OldApp { .. })).collect();
            let upgraded = live(&[name], &steps).await?.pop();
            alerts += upgraded.as_ref().map_or(0, |read| read.alerts.len());
            assert_eq!(upgraded, live(&[name], &not).await?.pop(), "{what}, {name}");
        }
    }
    assert!(alerts > 9, "{alerts} alerts");
    Ok(())
}

/// The days of the alerts that show, each with its state.
fn days(read: &Read) -> Vec<(&str, &str)> {
    read.alerts
        .iter()
        .map(|a| {
            (
                a["to"].as_str().unwrap_or_default(),
                a["status"].as_str().unwrap_or_default(),
            )
        })
        .collect()
}

/// No genome that was compared stops after an upgrade: one without a calls file, and one with a calls file of which the
/// older app kept no row. A record that is P/LP in the first release after it gets one alert, for a child and for an
/// adult, and none if it has another class (#600).
#[tokio::test]
async fn a_new_warning_after_an_upgrade_arrives_once() -> R {
    let old = OldApp { places: true };
    for (vcf, upgrade) in [(false, &[old][..]), (true, &[old, NoRows])] {
        let w = World {
            vcf,
            ..World::default()
        };
        for grown in [false, true] {
            for (class, told) in [(PLP, &[("2026-10-02", "open")][..]), (VUS, &[]), (BLB, &[])] {
                let mut steps = if grown { vec![Grown] } else { Vec::new() };
                steps.push(Without);
                steps.extend_from_slice(upgrade);
                steps.extend([Release(ONE, class); 2]);
                let read = live_in(w, &["A"], &steps).await?;
                for read in &read[steps.len() - 2..] {
                    assert_eq!(days(read), told, "vcf {vcf}, grown {grown}, {class}: {read:?}");
                }
            }
        }
    }
    Ok(())
}

/// A person who comes of age after an upgrade and before the first comparison reads what the older app told, with each
/// alert as it was. The first comparison raises nothing twice, whether it is of the last release or of the next one, and
/// a later change has its own alert (#600).
#[tokio::test]
async fn a_person_who_comes_of_age_before_the_first_comparison_has_each_alert_once() -> R {
    for vcf in [false, true] {
        for old in OLD_APPS {
            for dismissed in [false, true] {
                for first in [Again(ONE, PLP), Release(ONE, PLP)] {
                    let mut steps = vec![Release(ONE, PLP)];
                    steps.extend(dismissed.then_some(Dismissed));
                    steps.extend([old, Grown, first, first, Release(ONE, VUS)]);
                    let w = World {
                        vcf,
                        ..World::default()
                    };
                    let read = live_in(w, &["A"], &steps).await?;
                    let what = format!("vcf {vcf}, {steps:?}");
                    let own = ("2026-10-01", if dismissed { "dismissed" } else { "open" });
                    let [.., grown, start, next, last] = &read[..] else {
                        anyhow::bail!("{what}: {read:?}");
                    };
                    for read in [grown, start, next] {
                        assert_eq!((days(read), read.entries.len()), (vec![own], 1), "{what}");
                    }
                    let day = if is_release(&first) { "2026-10-04" } else { "2026-10-02" };
                    assert_eq!(days(last), [own, (day, "open")], "{what}");
                }
            }
        }
    }
    Ok(())
}

/// A person who is of age gets nothing from the start of the guardians. The genome file says P/LP, and the release after
/// the upgrade has the class that they read before, without an alert. Their list stays as it was. The guardians of a
/// child with the same file have one alert of the difference (#600).
#[tokio::test]
async fn a_person_of_age_reads_nothing_new_from_the_start() -> R {
    let class = Release(PAIR_TWO, VUS);
    let again = Again(PAIR_TWO, VUS);
    for old in OLD_APPS {
        for (first, day) in [(class, "2026-10-03"), (again, "2026-10-02")] {
            let steps = [Without, class, old, first, first];
            let read = live_in(PAIR, &["C", "D"], &[&[Grown][..], &steps].concat()).await?;
            let silent = short(&[("2026-10-02", "new_assertion_on_carried_variant", false)]);
            assert_eq!(in_short(&read[2]), silent, "{steps:?}");
            for (n, read) in read.iter().enumerate().skip(3) {
                assert_eq!(
                    (in_short(read), days(read)),
                    (silent.clone(), vec![]),
                    "{steps:?}, step {n}"
                );
            }
            let read = live_in(PAIR, &["C", "D"], &steps).await?;
            for read in &read[3..] {
                assert_eq!(in_short(read), short(&[(day, DOWN, true)]), "{steps:?}, a child");
            }
        }
    }
    Ok(())
}

/// The start of the guardians raises no alert for a person of age: the report of the run counts no change and no alert,
/// and the inbox has none. After a corrected date of birth the guardians have the alert that a child's guardians get
/// (#600).
#[tokio::test]
async fn the_start_reports_nothing_for_a_person_of_age() -> R {
    let rows = [cv(PAIR_TWO, 900040, VUS, MULTI, "HFE")];
    for (date, day) in [("20261002", "2026-10-02"), ("20261003", "2026-10-03")] {
        for grown in [true, false] {
            let e = env().await?;
            let mut steps = if grown { vec![Grown] } else { Vec::new() };
            steps.extend([Without, Release(PAIR_TWO, VUS), OldApp { places: true }]);
            live_on(&e, PAIR, &["C", "D"], &steps).await?;
            let mut c = e.conn().await?;
            let lucia = e.profile("lucia");
            let release = write_release(e.dir.path(), "next.vcf", date, &rows, false)?;
            let done = clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
            let counts: Vec<_> = done.datasets.iter().map(|d| (d.skipped, d.events, d.alerts)).collect();
            let own = usize::from(!grown);
            assert_eq!(counts, [(None, own, own)], "{date}, of age {grown}");
            let alert = [(day, "open")];
            let now = read(&mut c, lucia).await?;
            assert_eq!(days(&now), alert[..own], "{date}, of age {grown}");
            sqlx::query("update profile set birth_date = (now() - interval '8 years')::date where id = $1")
                .bind(lucia)
                .execute(&mut *c)
                .await?;
            let child = read(&mut c, lucia).await?;
            assert_eq!(days(&child), alert, "{date}, of age {grown}, a corrected date of birth");
        }
    }
    Ok(())
}

/// A finding of a person of age is withdrawn at the start of the guardians and restored after it. The next release moves
/// its record inside the class that the person was told of. For them that is a silent change, as without the upgrade. The
/// guardians of a child with the same file have an alert of the difference from the genome file (#600).
#[tokio::test]
async fn a_silent_change_of_a_person_of_age_stays_silent_after_a_restore() -> R {
    let old = OldApp { places: true };
    let same = Release(ONE, PLP);
    let last = [same, Back("A"), Release(ONE, "Likely_pathogenic")];
    for vcf in [false, true] {
        let w = World {
            vcf,
            ..World::default()
        };
        for middle in [[Away("A"), old], [old, Away("A")]] {
            let steps = [&[same][..], &middle, &last].concat();
            let what = format!("vcf {vcf}, {steps:?}");
            let adult = live_in(w, &["A"], &[&[Grown][..], &steps].concat()).await?.pop();
            let told = short(&[("2026-10-01", UP, true), ("2026-10-03", "significance_changed", false)]);
            assert_eq!(adult.as_ref().map(in_short), Some(told), "{what}");
            let child = live_in(w, &["A"], &steps).await?.pop();
            assert_eq!(
                child.as_ref().map(in_short),
                Some(short(&[("2026-10-03", UP, true)])),
                "{what}, a child"
            );
        }
    }
    Ok(())
}

/// An older app told a person of age of a change. They add a second genome file after the upgrade, and the next check
/// compares both files with that same release, or only the second one. The change has the one alert that it had, open or
/// dismissed, and the report counts none. After a corrected date of birth the guardians have one open alert of it (#600).
#[tokio::test]
async fn a_second_file_after_an_upgrade_adds_no_alert_of_the_same_change() -> R {
    let w = World {
        vcf: true,
        ..World::default()
    };
    for (unreadable, dismissed) in [(false, false), (false, true), (true, false), (true, true)] {
        let what = format!("unreadable {unreadable}, dismissed {dismissed}");
        let e = env().await?;
        let mut steps = vec![Grown, Release(ONE, PLP)];
        steps.extend(dismissed.then_some(Dismissed));
        steps.push(OldApp { places: true });
        live_on(&e, w, &["A"], &steps).await?;
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        if unreadable {
            break_calls(&e, &mut c).await?;
        }
        add_file(&e, &mut c, "SECOND", json!([made_up("pgx", ONE, None)])).await?;
        let done = compare(&e, 1, &one_row(ONE, PLP)).await?;
        let skipped: Vec<_> = done.datasets.iter().map(|d| d.skipped).collect();
        assert_eq!(skipped, [unreadable.then_some("unreadable"), None], "{what}");
        assert_eq!(done.datasets.iter().map(|d| d.alerts).sum::<usize>(), 0, "{what}");
        let now = read(&mut c, lucia).await?;
        // the list has the change of each file
        assert_eq!(now.entries.len(), 2, "{what}: {now:?}");
        let own = if dismissed { "dismissed" } else { "open" };
        assert_eq!(days(&now), [("2026-10-01", own)], "{what}");
        set_age(&mut c, lucia, 8).await?;
        let child = read(&mut c, lucia).await?;
        assert_eq!(
            days(&child),
            [("2026-10-01", "open")],
            "{what}, a corrected date of birth"
        );
        // the first file is retracted: a closed alert stays closed, and an open one names the second file
        let first = file_number(&mut c, lucia, 1).await?;
        retract(&mut c, lucia, first).await?;
        set_age(&mut c, lucia, 30).await?;
        let now = read(&mut c, lucia).await?;
        assert_eq!(days(&now), [("2026-10-01", own)], "{what}, the first file is retracted");
    }
    Ok(())
}

/// The older alert of a person of age is one of a chip. After the upgrade the chip starts the comparison of the guardians,
/// and then a genome file has the same change. The person has the one alert that they had, and after a corrected date of
/// birth the guardians have one open alert (#600).
#[tokio::test]
async fn a_genome_file_after_a_chip_leaves_one_alert_of_a_change() -> R {
    for dismissed in [false, true] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        live_on(&e, World::default(), &["A"], &[Grown]).await?;
        sqlx::query("update genome_dataset set assay = 'chip'")
            .execute(&mut *c)
            .await?;
        compare(&e, 1, &one_row(ONE, PLP)).await?;
        if dismissed {
            dismiss_all(&mut c).await?;
        }
        old_app(&mut c, true).await?;
        compare(&e, 1, &one_row(ONE, PLP)).await?;
        add_file(&e, &mut c, "SECOND", json!([made_up("pgx", ONE, None)])).await?;
        compare(&e, 1, &one_row(ONE, PLP)).await?;
        let own = if dismissed { "dismissed" } else { "open" };
        let adult = read(&mut c, lucia).await?;
        assert_eq!(days(&adult), [("2026-10-01", own)], "dismissed {dismissed}");
        set_age(&mut c, lucia, 8).await?;
        let child = read(&mut c, lucia).await?;
        assert_eq!(days(&child), [("2026-10-01", "open")], "a child, dismissed {dismissed}");
    }
    Ok(())
}

/// The date of birth of a person was wrong: they are a child. An alert of the older app was theirs alone, so the start
/// after the upgrade stores one for the guardians, of the same release or of the next one. While the person counts as of
/// age, the start changes no alert of theirs (#600).
#[tokio::test]
async fn a_corrected_date_of_birth_has_the_alert_of_the_start() -> R {
    for (first, day) in [(Again(ONE, PLP), "2026-10-01"), (Release(ONE, PLP), "2026-10-02")] {
        for dismissed in [false, true] {
            let mut steps = vec![Grown, Release(ONE, PLP)];
            steps.extend(dismissed.then_some(Dismissed));
            steps.extend([OldApp { places: true }, first, Child]);
            let mut lived = Vec::new();
            for names in [&["A", "B"][..], &["A"]] {
                let what = format!("{names:?}, {steps:?}");
                let read = live_in(World::default(), names, &steps).await?;
                let [.., before, start, child] = &read[..] else {
                    anyhow::bail!("{what}: {read:?}");
                };
                assert_eq!(days(start), days(before), "{what}, of age");
                assert_eq!(days(child), [(day, "open")], "{what}, a child");
                lived.push(child.clone());
            }
            assert_eq!(lived[0], lived[1], "{steps:?}");
        }
    }
    Ok(())
}

/// A person of age has one genome file from before the upgrade and adds another one after it. The next release has the
/// record in both. The new file raises an alert, and the report counts that one alone (#600).
#[tokio::test]
async fn the_report_counts_an_alert_that_the_start_stored_first() -> R {
    let e = env().await?;
    let steps = [Grown, Release(ONE, PLP), OldApp { places: true }];
    live_on(&e, World::default(), &["A"], &steps).await?;
    let mut c = e.conn().await?;
    add_file(&e, &mut c, "SECOND", json!([made_up("pgx", ONE, None)])).await?;
    let done = compare(&e, 2, &one_row(ONE, PLP)).await?;
    let read = read(&mut c, e.profile("lucia")).await?;
    assert_eq!(days(&read), [("2026-10-01", "open"), ("2026-10-02", "open")]);
    let alerts: Vec<_> = done.datasets.iter().map(|d| d.alerts).collect();
    assert_eq!(alerts, [0, 1], "one new alert in the inbox");
    Ok(())
}

/// The comparison of a person of age goes on when the last release is compared once more after an upgrade: a class that
/// waits for a finding goes on waiting, and every later change is told as without the upgrade (#600).
#[tokio::test]
async fn the_last_release_once_more_changes_nothing_for_a_person_of_age() -> R {
    let same = Again(ONE, PLP);
    for (before, after) in [
        (vec![Release(ONE, PLP)], vec![Release(ONE, VUS)]),
        (
            vec![Release(ONE, BLB), Away("A"), Release(ONE, PLP)],
            vec![Back("A"), Release(ONE, PLP), Release(ONE, VUS)],
        ),
    ] {
        for vcf in [false, true] {
            let w = World {
                vcf,
                ..World::default()
            };
            let not = [&[Grown][..], &before, &[same], &after].concat();
            let steps = [&[Grown][..], &before, &[OldApp { places: true }, same], &after].concat();
            let (read, control) = (live_in(w, &["A"], &steps).await?, live_in(w, &["A"], &not).await?);
            let n = before.len() + 1;
            assert_eq!(read[n + 1..], control[n..], "vcf {vcf}, {steps:?}");
            assert_eq!(
                control.last().map(|read| read.alerts.len()),
                Some(2),
                "vcf {vcf}, {not:?}"
            );
        }
    }
    Ok(())
}

/// The first comparison after an upgrade can be of the release that the older app compared last. It starts the comparison
/// of the guardians: they have one alert of what differs from the genome file, also when the older app told a
/// change of that release. A second time, a restart and the next release add nothing. The older alert stays on file as it was,
/// open or dismissed (#600).
#[tokio::test]
async fn the_last_release_once_more_starts_the_comparison_of_the_guardians() -> R {
    let same = Again(ONE, PLP);
    for vcf in [false, true] {
        for old in OLD_APPS {
            for dismissed in [false, true] {
                let mut steps = vec![Release(ONE, PLP)];
                steps.extend(dismissed.then_some(Dismissed));
                steps.extend([old, same, same, Start, Release(ONE, PLP), Release(ONE, VUS)]);
                let w = World {
                    vcf,
                    ..World::default()
                };
                let mut lived = Vec::new();
                for names in [&["A", "B"][..], &["A"]] {
                    let what = format!("vcf {vcf}, {names:?}, {steps:?}");
                    let e = env().await?;
                    let read = live_on(&e, w, names, &steps).await?;
                    let [.., upgraded, start, again, restart, next, last] = &read[..] else {
                        anyhow::bail!("{what}: {read:?}");
                    };
                    assert_eq!((in_short(upgraded), days(upgraded)), (vec![], vec![]), "{what}");
                    for read in [start, again, restart, next] {
                        assert_eq!(states(read), states_of(&[("2026-10-01", UP, "open")]), "{what}");
                    }
                    let told = states_of(&[("2026-10-01", UP, "open"), ("2026-10-03", DOWN, "open")]);
                    assert_eq!(states(last), told, "{what}");
                    let was = if dismissed { "dismissed" } else { "open" };
                    assert_eq!(older_alerts(&e).await?, [was], "{what}: the older alert");
                    lived.push(read[read.len() - 6..].to_vec());
                }
                assert_eq!(lived[0], lived[1], "vcf {vcf}, {steps:?}");
            }
        }
    }
    Ok(())
}

/// Add one more genome file, without calls, to the person.
async fn add_file(e: &Env, c: &mut PgConnection, sample: &str, facts: Value) -> R {
    let mut doc = synthetic::lucia_facts();
    doc["subject"]["sample_id"] = json!(sample);
    doc["facts"] = facts;
    e.seed(c, "lucia", &doc, &[]).await?;
    Ok(())
}

/// Compare every genome file with the release of a day in October 2026.
async fn compare(e: &Env, day: u32, rows: &[Cv<'_>]) -> anyhow::Result<clinvar::DiffReport> {
    let date = format!("202610{day:02}");
    let release = write_release(e.dir.path(), &format!("{date}.vcf"), &date, rows, false)?;
    Ok(clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?)
}

/// A release with the record at one variant, and one more record that the calls of a file have.
fn one_row(at: At, class: &'static str) -> [Cv<'static>; 2] {
    [
        cv(at, 900040, class, MULTI, "DPYD"),
        cv(MTHFR, 3520, BLB, SINGLE, "MTHFR"),
    ]
}

async fn dismiss_all(c: &mut PgConnection) -> R {
    sqlx::query("update review_item set status = 'dismissed'")
        .execute(c)
        .await?;
    Ok(())
}

async fn set_age(c: &mut PgConnection, person: Uuid, years: i32) -> R {
    sqlx::query("update profile set birth_date = (now() - make_interval(years => $2))::date where id = $1")
        .bind(person)
        .bind(years)
        .execute(c)
        .await?;
    Ok(())
}

/// The genome with a calls file has one that cannot be read. Gives the file that it had.
async fn break_calls(e: &Env, c: &mut PgConnection) -> anyhow::Result<Vec<u8>> {
    let calls = sqlx::query_scalar("select vcf_blob from genome_dataset where vcf_blob is not null")
        .fetch_one(&mut *c)
        .await?;
    let text = "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tLR-01\n\
                chrM\t100\t.\tA\tG\t50\tPASS\t.\tGT\t1/1\nchr1\t100\t.\tA\tG\t50\tPASS\t.\tGT\t0/1\n";
    let owner = ownhealth_core::blobs::BlobOwner::Profile(e.profile("lucia"));
    let unsorted = e.blobs.put_bytes(owner, text.as_bytes())?;
    sqlx::query("update genome_dataset set vcf_blob = decode($1, 'hex') where vcf_blob is not null")
        .bind(&unsorted)
        .execute(&mut *c)
        .await?;
    Ok(calls)
}

/// The genome has its calls file again.
async fn mend_calls(c: &mut PgConnection, calls: &[u8]) -> R {
    sqlx::query("update genome_dataset set vcf_blob = $1 where vcf_blob is not null")
        .bind(calls)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// A child has two genome files that an older app compared, and the calls of one cannot be read in the first run after the
/// upgrade. That run is the start of the other file alone. The page goes on saying of the first one that its comparison
/// has not begun, and the next run with the same release starts it. The change has one alert (#600).
#[tokio::test]
async fn a_first_comparison_that_fails_is_not_the_start() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let w = World {
        vcf: true,
        ..World::default()
    };
    live_on(&e, w, &["A", "B"], &[]).await?;
    let mut second = synthetic::lucia_facts();
    second["subject"]["sample_id"] = json!("SECOND");
    second["facts"] = json!([made_up("pgx", ONE, None)]);
    e.seed(&mut c, "lucia", &second, &[]).await?;
    let rows = [
        cv(ONE, 900040, PLP, MULTI, "DPYD"),
        cv(MTHFR, 3520, BLB, SINGLE, "MTHFR"),
    ];
    let release = write_release(e.dir.path(), "one.vcf", "20261001", &rows, false)?;
    clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
    old_app(&mut c, true).await?;

    let calls = break_calls(&e, &mut c).await?;

    // the line of each file, the newest file first
    let day = Some("2026-10-01".to_string());
    let (next, started) = ((true, None), (false, day));
    assert_eq!(start_lines(&e).await?[0], [next.clone(), next.clone()]);
    for (run, first, lines, entries) in [
        ("the calls cannot be read", Some("unreadable"), [&started, &next], 1),
        ("once more", Some("unreadable"), [&started, &next], 1),
        ("the calls are there again", None, [&started, &started], 2),
        ("and once more", Some("already_compared"), [&started, &started], 2),
    ] {
        if first.is_none() {
            mend_calls(&mut c, &calls).await?;
        }
        let done = clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
        let skipped: Vec<_> = done.datasets.iter().map(|d| d.skipped).collect();
        let other = (run != "the calls cannot be read").then_some("already_compared");
        assert_eq!(skipped, [first, other], "{run}");
        assert_eq!(start_lines(&e).await?[0], lines.map(Clone::clone), "{run}");
        let read = read(&mut c, lucia).await?;
        assert_eq!(read.entries.len(), entries, "{run}: {read:?}");
        assert_eq!(days(&read), [("2026-10-01", "open")], "{run}");
    }
    Ok(())
}

/// A child has two genome files. The first comparison after the upgrade can read one of them, and the other one can be read
/// some releases later. What the guardians have an alert of already, open or dismissed, gets no second one from the
/// other file: its change is in the list without an alert. When their newest alert of the record says another class, there
/// is a new one. It is the same with and without a finding that is kept back (#600).
#[tokio::test]
async fn a_file_that_starts_later_repeats_no_alert() -> R {
    type Told = &'static [(&'static str, &'static str, bool)];
    const SILENT: &str = "significance_changed";
    const LIKELY: &str = "Likely_pathogenic";
    // the releases after the upgrade, and each change in the list with whether it raised an alert
    let cases: [(&str, &[Row], Told); 4] = [
        (
            "the same class",
            &[(ONE, PLP), (ONE, PLP)],
            &[("2026-10-02", UP, true), ("2026-10-03", UP, false)],
        ),
        (
            "a move inside the class",
            &[(ONE, PLP), (ONE, LIKELY)],
            &[
                ("2026-10-02", UP, true),
                ("2026-10-03", SILENT, false),
                ("2026-10-03", UP, false),
            ],
        ),
        (
            "at the other variant first",
            &[(TWO, PLP), (ONE, PLP)],
            &[("2026-10-03", UP, true), ("2026-10-03", UP, true)],
        ),
        (
            "another class in between",
            &[(ONE, PLP), (ONE, VUS), (ONE, PLP)],
            &[
                ("2026-10-02", UP, true),
                ("2026-10-03", DOWN, true),
                ("2026-10-04", UP, true),
                ("2026-10-04", UP, true),
            ],
        ),
    ];
    let w = World {
        vcf: true,
        ..World::default()
    };
    for (what, after, told) in cases {
        for (before, dismissed) in [(PLP, false), (PLP, true), (BLB, false), (BLB, true)] {
            let mut lived = Vec::new();
            for names in [&["A", "B"][..], &["A"]] {
                let what = format!("{what}, {before} before the upgrade, dismissed {dismissed}, {names:?}");
                let e = env().await?;
                let mut c = e.conn().await?;
                live_on(&e, w, names, &[]).await?;
                let mut second = synthetic::lucia_facts();
                second["subject"]["sample_id"] = json!("SECOND");
                second["facts"] = cast(names, w).into_iter().map(|(_, fact)| fact).collect();
                e.seed(&mut c, "lucia", &second, &[]).await?;
                let compare = async |day: usize, (at, class): Row| -> anyhow::Result<Vec<Option<&'static str>>> {
                    let date = format!("202610{day:02}");
                    let rows = [
                        cv(at, 900040, class, MULTI, "DPYD"),
                        cv(MTHFR, 3520, BLB, SINGLE, "MTHFR"),
                    ];
                    let release = write_release(e.dir.path(), &format!("{date}.vcf"), &date, &rows, false)?;
                    let done = clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
                    Ok(done.datasets.iter().map(|d| d.skipped).collect())
                };
                assert_eq!(compare(1, (ONE, before)).await?, [None, None], "{what}");
                old_app(&mut c, true).await?;
                let calls = break_calls(&e, &mut c).await?;
                for (n, row) in after.iter().enumerate() {
                    let last = n + 1 == after.len();
                    if last {
                        mend_calls(&mut c, &calls).await?;
                    }
                    let first = (!last).then_some("unreadable");
                    assert_eq!(compare(n + 2, *row).await?, [first, None], "{what}, release {n}");
                    if n == 0 && dismissed {
                        sqlx::raw_sql("update review_item set status = 'dismissed'")
                            .execute(&mut *c)
                            .await?;
                    }
                }
                let mut read = read(&mut c, e.profile("lucia")).await?;
                read.entries.sort_by_key(Value::to_string);
                let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
                let mut list: Vec<_> = read.entries.iter().collect();
                list.sort_by_key(|entry| (text(&entry["to"]), text(&entry["kind"])));
                let list: Vec<_> = list
                    .iter()
                    .map(|entry| (text(&entry["to"]), text(&entry["kind"]), entry["alerted"] == true))
                    .collect();
                assert_eq!(list, short(told), "{what}");
                let mut alerts: Vec<(&str, &str)> = told.iter().filter(|t| t.2).map(|t| (t.0, "open")).collect();
                alerts.dedup();
                for alert in alerts.iter_mut().filter(|a| dismissed && a.0 == "2026-10-02") {
                    alert.1 = "dismissed";
                }
                assert_eq!(days(&read), alerts, "{what}");
                lived.push(read);
            }
            assert_eq!(lived[0], lived[1], "{what}, {before}, dismissed {dismissed}");
        }
    }
    Ok(())
}

/// A release has one record at two variants, with two classes. A child has a genome file for each, and only the first one
/// raises the alert of the release. A third file starts later. When it says the class of that alert, there is no second
/// one. When it says the class of the other file, which the guardians have no alert of, there is a new one (#600).
#[tokio::test]
async fn a_file_that_starts_later_goes_by_the_alert_that_the_guardians_have() -> R {
    let upgraded = made_up("pgx", SYNTH, None);
    let downgraded = synth("SYNTH3", SYNTH_OTHER, None);
    let rows = [
        cv(SYNTH_OTHER, 900040, VUS, MULTI, "SYNTH3"),
        cv(SYNTH, 900040, PLP, MULTI, "SYNTH3"),
    ];
    for (what, third, news) in [("the upgrade", &upgraded, false), ("the downgrade", &downgraded, true)] {
        for dismissed in [false, true] {
            let what = format!("{what}, dismissed {dismissed}");
            let e = env().await?;
            let mut c = e.conn().await?;
            let mut doc = synthetic::lucia_facts();
            doc["facts"] = json!([third]);
            let calls =
                [SYNTH_OTHER, SYNTH].map(|(chrom, pos, r, a)| VcfRow::new(&format!("chr{chrom}"), pos, r, a, "0/1"));
            let files = [("calls_vcf".to_string(), write_vcf("LR-01.vcf.gz", &calls, "LR-01")?)];
            let owner = ownhealth_core::blobs::BlobOwner::Reference;
            let (doc, attached) = synthetic::with_files(&doc, &e.blobs, owner, &files)?;
            e.seed(&mut c, "lucia", &doc, &attached).await?;
            add_file(&e, &mut c, "SECOND", json!([upgraded])).await?;
            add_file(&e, &mut c, "THIRD", json!([downgraded])).await?;
            compare(&e, 1, &rows).await?;
            old_app(&mut c, true).await?;
            let calls = break_calls(&e, &mut c).await?;
            let done = compare(&e, 2, &rows).await?;
            let skipped: Vec<_> = done.datasets.iter().map(|d| d.skipped).collect();
            assert_eq!(skipped, [Some("unreadable"), None, None], "{what}");
            if dismissed {
                dismiss_all(&mut c).await?;
            }
            mend_calls(&mut c, &calls).await?;
            compare(&e, 3, &rows).await?;
            let mut alerts = vec![("2026-10-02", if dismissed { "dismissed" } else { "open" })];
            alerts.extend(news.then_some(("2026-10-03", "open")));
            let read = read(&mut c, e.profile("lucia")).await?;
            assert_eq!(days(&read), alerts, "{what}: {read:#?}");
        }
    }
    Ok(())
}

/// A finding is withdrawn while the second of two genome files starts. After the restore that file is compared with what
/// it says itself. The guardians have an alert of the same class from the first file, open or dismissed, and get no
/// second one. It is the same with and without a finding that is kept back (#600).
#[tokio::test]
async fn a_finding_that_is_restored_after_a_late_start_repeats_no_alert() -> R {
    let w = World {
        vcf: true,
        ..World::default()
    };
    for dismissed in [false, true] {
        let mut lived = Vec::new();
        for names in [&["A", "B"][..], &["A"]] {
            let what = format!("dismissed {dismissed}, {names:?}");
            let e = env().await?;
            let mut c = e.conn().await?;
            let lucia = e.profile("lucia");
            live_on(&e, w, names, &[]).await?;
            let facts = cast(names, w).into_iter().map(|(_, fact)| fact).collect();
            add_file(&e, &mut c, "SECOND", facts).await?;
            compare(&e, 1, &one_row(ONE, PLP)).await?;
            old_app(&mut c, true).await?;
            let calls = break_calls(&e, &mut c).await?;
            compare(&e, 2, &one_row(ONE, PLP)).await?;
            if dismissed {
                dismiss_all(&mut c).await?;
            }
            let shown = made_up("pgx", ONE, None);
            let id = shown["id"].as_str().unwrap_or_default();
            let gone = ownhealth_genome::withdrawal::withdraw(&mut c, lucia, id, "a lab artefact", None).await?;
            mend_calls(&mut c, &calls).await?;
            compare(&e, 3, &one_row(ONE, PLP)).await?;
            let gone: Uuid = gone["withdrawal_id"].as_str().unwrap_or_default().parse()?;
            ownhealth_genome::withdrawal::restore(&mut c, lucia, id, gone, None).await?;
            for day in [4, 5] {
                compare(&e, day, &one_row(ONE, PLP)).await?;
            }
            let read = read(&mut c, lucia).await?;
            let own = if dismissed { "dismissed" } else { "open" };
            assert_eq!(days(&read), [("2026-10-02", own)], "{what}: {read:#?}");
            // the change of the second file is in the list
            let list: Vec<_> = read
                .entries
                .iter()
                .map(|entry| (&entry["to"], &entry["alerted"]))
                .collect();
            let told = [(json!("2026-10-02"), json!(true)), (json!("2026-10-04"), json!(false))];
            assert_eq!(list, told.each_ref().map(|(to, alerted)| (to, alerted)), "{what}");
            lived.push(read);
        }
        assert_eq!(lived[0], lived[1], "dismissed {dismissed}");
    }
    Ok(())
}

/// A child has an alert of a change in one genome file. Another file says the same change in a later release: its
/// comparison starts later, or its finding was withdrawn when it was compared first. The guardians have the one alert. Once
/// the person is of age, they have what a person has who was always of age: the change of each file in its own release, as
/// before (#600).
#[tokio::test]
async fn a_second_file_with_the_same_change_later_repeats_no_alert_of_the_guardians() -> R {
    let w = World {
        vcf: true,
        ..World::default()
    };
    let shown = made_up("pgx", ONE, None);
    let id = shown["id"].as_str().unwrap_or_default();
    for late in [true, false] {
        for (dismissed, grown) in [(false, false), (false, true), (true, false), (true, true)] {
            let what = format!("a late start {late}, dismissed {dismissed}, always of age {grown}");
            let e = env().await?;
            let mut c = e.conn().await?;
            let lucia = e.profile("lucia");
            live_on(&e, w, &["A"], &[Grown][..usize::from(grown)]).await?;
            if late {
                add_file(&e, &mut c, "SECOND", json!([shown])).await?;
                compare(&e, 1, &one_row(ONE, BLB)).await?;
                old_app(&mut c, true).await?;
                let calls = break_calls(&e, &mut c).await?;
                compare(&e, 2, &one_row(ONE, PLP)).await?;
                mend_calls(&mut c, &calls).await?;
            } else {
                compare(&e, 1, &one_row(ONE, BLB)).await?;
                compare(&e, 2, &one_row(ONE, PLP)).await?;
                add_file(&e, &mut c, "SECOND", json!([shown])).await?;
                let gone = ownhealth_genome::withdrawal::withdraw(&mut c, lucia, id, "a lab artefact", None).await?;
                compare(&e, 3, &one_row(ONE, PLP)).await?;
                let gone: Uuid = gone["withdrawal_id"].as_str().unwrap_or_default().parse()?;
                ownhealth_genome::withdrawal::restore(&mut c, lucia, id, gone, None).await?;
            }
            if dismissed {
                dismiss_all(&mut c).await?;
            }
            compare(&e, 4, &one_row(ONE, PLP)).await?;
            let own = if dismissed { "dismissed" } else { "open" };
            for (years, alerts) in [(8, 1), (30, 2)] {
                set_age(&mut c, lucia, years).await?;
                let now = read(&mut c, lucia).await?;
                let told = [("2026-10-02", own), ("2026-10-04", "open")];
                assert_eq!(days(&now), told[..alerts], "{what}, {years} years: {now:#?}");
            }
        }
    }
    Ok(())
}

/// A record was told as P/LP, loses its stars and then its class without an alert, and is P/LP again. That is news of the
/// same file, so there is a new alert, although the last one says the same class (#600).
#[tokio::test]
async fn an_upgrade_after_a_silent_downgrade_has_its_own_alert() -> R {
    for dismissed in [false, true] {
        let e = env().await?;
        let mut c = e.conn().await?;
        live_on(&e, World::default(), &["A"], &[]).await?;
        for (day, class, stars) in [(1, PLP, MULTI), (2, PLP, NONE), (3, VUS, NONE), (4, PLP, MULTI)] {
            compare(&e, day, &[cv(ONE, 900040, class, stars, "DPYD")]).await?;
            if day == 1 && dismissed {
                dismiss_all(&mut c).await?;
            }
        }
        let read = read(&mut c, e.profile("lucia")).await?;
        let first = if dismissed { "dismissed" } else { "open" };
        assert_eq!(
            days(&read),
            [("2026-10-01", first), ("2026-10-04", "open")],
            "dismissed {dismissed}: {read:#?}"
        );
        assert_eq!(read.entries.len(), 4, "dismissed {dismissed}: {read:#?}");
    }
    Ok(())
}

/// A finding that is kept back is told as P/LP, and the finding that shows names the same record. The guardians have no
/// alert of that. So a genome file that starts later has its alert, as for a child without the hidden finding (#600).
#[tokio::test]
async fn an_alert_of_a_finding_kept_back_stops_none_of_a_later_file() -> R {
    let shown = made_up("pgx", ONE, Some(900040));
    let hidden = made_up("carrier", TWO, None);
    let mut lived = Vec::new();
    for facts in [json!([shown, hidden]), json!([shown])] {
        let what = format!("{} findings", facts.as_array().map_or(0, Vec::len));
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = facts.clone();
        let calls = [ONE, TWO].map(|(chrom, pos, r, a)| VcfRow::new(&format!("chr{chrom}"), pos, r, a, "0/1"));
        let files = [("calls_vcf".to_string(), write_vcf("LR-01.vcf.gz", &calls, "LR-01")?)];
        let owner = ownhealth_core::blobs::BlobOwner::Reference;
        let (doc, attached) = synthetic::with_files(&doc, &e.blobs, owner, &files)?;
        e.seed(&mut c, "lucia", &doc, &attached).await?;
        add_file(&e, &mut c, "SECOND", facts).await?;
        compare(&e, 1, &one_row(TWO, BLB)).await?;
        old_app(&mut c, true).await?;
        let calls = break_calls(&e, &mut c).await?;
        compare(&e, 2, &one_row(TWO, PLP)).await?;
        mend_calls(&mut c, &calls).await?;
        compare(&e, 3, &one_row(ONE, PLP)).await?;
        let mut read = read(&mut c, e.profile("lucia")).await?;
        read.entries.sort_by_key(Value::to_string);
        let alerted: Vec<_> = read.entries.iter().map(|entry| entry["alerted"] == true).collect();
        assert_eq!(alerted, [true, true], "{what}: {read:#?}");
        assert_eq!(days(&read), [("2026-10-03", "open")], "{what}");
        lived.push(read);
    }
    assert_eq!(lived[0], lived[1], "with and without the hidden finding");
    Ok(())
}

/// A finding has two variants, and a release has the record of one at the other variant too, with the same class. That is
/// no news, whichever row counts for the finding. A later class is told once (#600).
#[tokio::test]
async fn a_record_at_another_variant_of_the_same_finding_is_no_news() -> R {
    for first in [ONE, TWO] {
        for backwards in [false, true] {
            for grown in [false, true] {
                let w = World {
                    backwards,
                    ..World::default()
                };
                let mut steps = if grown { vec![Grown] } else { Vec::new() };
                steps.extend([
                    Release(first, PLP),
                    Rows(&[(ONE, PLP), (TWO, PLP)]),
                    Release(ONE, VUS),
                    Release(TWO, VUS),
                ]);
                let read = live_in(w, &["E"], &steps).await?;
                let told = [("2026-10-01", UP, true), ("2026-10-03", DOWN, true)];
                let what = format!("{first:?}, backwards {backwards}, grown {grown}");
                for (read, told) in read[usize::from(grown)..]
                    .iter()
                    .zip([&told[..1], &told[..1], &told, &told])
                {
                    assert_eq!(in_short(read), short(told), "{what}");
                }
            }
        }
    }
    Ok(())
}

/// The first release after an upgrade tells nothing when nothing is worth an alert. The next change of a finding that
/// shows is told once, and two children who differ only in a finding that is kept back read the same after every step.
#[tokio::test]
async fn the_next_change_after_the_start_is_told_once() -> R {
    let steps = [
        Release(ONE, BLB),
        OldApp { places: true },
        Rows(&[(ONE, VUS), (TWO, PLP)]),
        Rows(&[(ONE, PLP), (TWO, PLP)]),
        Rows(&[(ONE, PLP), (TWO, BLB)]),
        Release(ONE, VUS),
        Release(ONE, VUS),
    ];
    let told = [("2026-10-03", UP, true), ("2026-10-05", DOWN, true)];
    for vcf in [false, true] {
        for backwards in [false, true] {
            let w = World {
                vcf,
                backwards,
                ..World::default()
            };
            let read = paired_in(w, &format!("{w:?}"), &["A", "B"], &steps).await?;
            for (n, told) in [
                (2, &told[..0]),
                (3, &told[..1]),
                (4, &told[..1]),
                (5, &told),
                (6, &told),
            ] {
                assert_eq!(in_short(&read[n]), short(told), "{w:?}, step {n}: {:?}", read[n]);
            }
        }
    }
    Ok(())
}

/// What the guardian, and then a person of age, read of the start with each genome: whether the next release sets it, and
/// its day.
async fn start_lines(e: &Env) -> anyhow::Result<[Vec<(bool, Option<String>)>; 2]> {
    let mut c = e.conn().await?;
    let mut lines = [Vec::new(), Vec::new()];
    for (lines, minor) in lines.iter_mut().zip([true, false]) {
        let read = clinvar::list_dataset_comparisons(&mut c, e.profile("lucia"), minor).await?;
        lines.extend(
            read.iter()
                .map(|d| (d.starts_next, d.starts_release.map(|day| day.to_string()))),
        );
    }
    Ok(lines)
}

/// The guardians of a child whose comparison starts anew read it with each genome from the upgrade on: first that the next
/// release starts it, then the day of that release. It is the same whatever changed and with or without a finding that is
/// kept back. A person of age reads neither, and nobody does of a genome that no older app compared: one that is new, or
/// that waits for its first release.
#[tokio::test]
async fn the_guardians_read_the_start_from_the_upgrade_on() -> R {
    let upgraded = [
        Release(ONE, BLB),
        OldApp { places: true },
        Release(ONE, BLB),
        Release(ONE, PLP),
    ];
    let new = [Release(ONE, BLB), Release(ONE, BLB)];
    let day = Some("2026-10-02".to_string());
    for (steps, line) in [
        (&upgraded[..2], (true, None)),
        (&[Release(ONE, PLP), LastRelease], (true, None)),
        (&upgraded[..3], (false, day.clone())),
        (&upgraded[..], (false, day)),
        (&new[..0], (false, None)),
        (&new[..1], (false, None)),
        (&new[..], (false, None)),
    ] {
        for names in [&["A", "B"][..], &["A"], &["B"]] {
            let e = env().await?;
            live_on(&e, World::default(), names, steps).await?;
            let read = start_lines(&e).await?;
            assert_eq!(read, [vec![line.clone()], vec![(false, None)]], "{names:?}, {steps:?}");
        }
    }
    Ok(())
}

/// The first line stays until a release is compared, also after restarts. That can be the last release once more. Its day
/// then stays: a later release is no new start.
#[tokio::test]
async fn the_line_before_the_start_stays_until_a_release_is_compared() -> R {
    let start = |day: &str| (false, Some(day.to_string()));
    for (first, day) in [("20261001", "2026-10-01"), ("20261201", "2026-12-01")] {
        for names in [&["A", "B"][..], &["A"]] {
            let e = env().await?;
            let steps = [Release(ONE, PLP), OldApp { places: true }, Start, Start];
            live_on(&e, World::default(), names, &steps).await?;
            assert_eq!(start_lines(&e).await?[0], [(true, None)], "{names:?}, before");
            let rows = [cv(ONE, 900040, PLP, MULTI, "DPYD")];
            for date in [first, first, "20261208"] {
                let release = write_release(e.dir.path(), &format!("{date}.vcf"), date, &rows, false)?;
                clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
                ownhealth_genome::ingest::recheck_stored_flags(&e.db.pool).await?;
                let [guardian, of_age] = start_lines(&e).await?;
                assert_eq!(guardian, [start(day)], "{names:?}, {date}");
                assert_eq!(of_age, [(false, None)], "{names:?}, {date}");
            }
        }
    }
    Ok(())
}

/// The state of each alert of a change that an older app told, as it is stored.
async fn older_alerts(e: &Env) -> anyhow::Result<Vec<String>> {
    let sql = "select r.status from review_item r join genome_event e on e.id = r.ref_id \
               where not exists (select 1 from genome_event_reader m where m.event_id = e.id) order by e.release_to";
    Ok(sqlx::query_scalar(sql).fetch_all(&e.db.pool).await?)
}

/// An alert from before the upgrade, open or dismissed, leaves the guardian's inbox. What still differs from the genome
/// file is told once, with the first release that is compared, and not again after a restart, the same release or a later
/// one. The older alert stays on file as it is.
#[tokio::test]
async fn an_alert_from_before_an_upgrade_comes_back_exactly_once() -> R {
    let same = Release(ONE, PLP);
    let after = [Start, same, Start, same, DismissShown, Start, same];
    for vcf in [false, true] {
        for old in OLD_APPS {
            for dismissed in [false, true] {
                let w = World {
                    vcf,
                    ..World::default()
                };
                let was = if dismissed { "dismissed" } else { "open" };
                let mut before = vec![same];
                before.extend(dismissed.then_some(Dismissed));
                let steps = [&before[..], &[old], &after].concat();
                let mut lived = Vec::new();
                for names in [&["A", "B"][..], &["A"]] {
                    let what = format!("vcf {vcf}, {names:?}, {old:?}, dismissed {dismissed}");
                    let e = env().await?;
                    let read = live_on(&e, w, names, &steps).await?.split_off(before.len());
                    let told: Vec<_> = read.iter().map(days).collect();
                    let (none, open, done) = (vec![], vec![("2026-10-02", "open")], vec![("2026-10-02", "dismissed")]);
                    let expected = [&none, &none, &open, &open, &open, &done, &done, &done].map(Clone::clone);
                    assert_eq!(told, expected, "{what}");
                    assert_eq!(older_alerts(&e).await?, [was], "{what}");
                    lived.push(read);
                }
                assert_eq!(lived[0], lived[1], "vcf {vcf}, {old:?}, dismissed {dismissed}");
            }
        }
    }
    Ok(())
}

/// An alert of the last release about a finding that is kept back does not come back. It stays on file, and the guardian
/// reads the same as with a child who never had it: the changes, the alerts and the lines of the genome. Once a release has
/// the record at the finding that shows, both children have the alert of that.
#[tokio::test]
async fn an_alert_of_a_finding_that_is_kept_back_does_not_come_back() -> R {
    let hidden = Release(TWO, PLP);
    let steps = [
        Release(TWO, BLB),
        hidden,
        LastRelease,
        Start,
        hidden,
        Start,
        hidden,
        Release(ONE, PLP),
    ];
    for vcf in [false, true] {
        let w = World {
            vcf,
            ..World::default()
        };
        let mut lived = Vec::new();
        for names in [&["A", "B"][..], &["A"]] {
            let e = env().await?;
            let read = live_on(&e, w, names, &steps).await?;
            for (n, read) in read[..7].iter().enumerate() {
                assert_eq!(
                    (in_short(read), days(read)),
                    (vec![], vec![]),
                    "vcf {vcf}, {names:?}, step {n}"
                );
            }
            assert_eq!(days(&read[7]), [("2026-10-05", "open")], "vcf {vcf}, {names:?}");
            if names.contains(&"B") {
                assert_eq!(older_alerts(&e).await?, ["open"], "vcf {vcf}: the alert on file");
            }
            lived.push((read, start_lines(&e).await?));
        }
        assert_eq!(lived[0], lived[1], "vcf {vcf}");
    }
    Ok(())
}

/// Between an upgrade and the first release after it, a guardian has no current class beside the one of the genome file:
/// the same with and without a calls file, and with and without a hidden finding. From that release on they have it, as a
/// person of age has all the time.
#[tokio::test]
async fn the_current_class_between_an_upgrade_and_the_next_release() -> R {
    for vcf in [true, false] {
        for places in [true, false] {
            for hidden in [None, Some(SYNTH), Some(SYNTH_OTHER)] {
                let what = format!("vcf {vcf}, places {places}, hidden {hidden:?}");
                let e = env().await?;
                let mut c = e.conn().await?;
                let mut doc = synthetic::lucia_facts();
                doc["facts"] = json!([synth("SYNTH3", SYNTH, Some(900040))]);
                if let (Some(at), Some(facts)) = (hidden, doc["facts"].as_array_mut()) {
                    facts.push(synth("DPYD", at, None));
                }
                let mut files = Vec::new();
                if vcf {
                    let calls = [SYNTH_OTHER, SYNTH]
                        .map(|(chrom, pos, r, a)| VcfRow::new(&format!("chr{chrom}"), pos, r, a, "0/1"));
                    files.push(("calls_vcf".to_string(), write_vcf("LR-01.vcf.gz", &calls, "LR-01")?));
                }
                let owner = ownhealth_core::blobs::BlobOwner::Reference;
                let (doc, attached) = synthetic::with_files(&doc, &e.blobs, owner, &files)?;
                e.seed(&mut c, "lucia", &doc, &attached).await?;
                let rows = [cv(SYNTH, 900040, BLB, MULTI, "SYNTH3")];
                let one = write_release(e.dir.path(), "one.vcf", "20261005", &rows, false)?;
                clinvar::diff_release(&e.db.pool, &e.blobs, &one).await?;
                old_app(&mut c, places).await?;
                let of = |day: &str| json!({"class": "blb", "stars": 2, "release": day});
                let [minor, adult] = now_of_shown(&e, &mut c).await?;
                assert_eq!(adult, of("2026-10-05"), "{what}, an adult");
                assert_eq!(minor, Value::Null, "{what}, a guardian");
                let two = write_release(e.dir.path(), "two.vcf", "20261012", &rows, false)?;
                clinvar::diff_release(&e.db.pool, &e.blobs, &two).await?;
                assert_eq!(
                    now_of_shown(&e, &mut c).await?,
                    [of("2026-10-12"), of("2026-10-12")],
                    "{what}"
                );
            }
        }
    }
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
        let mut readings: Vec<(Vec<Read>, Option<Read>)> = Vec::new();
        for (swapped, backwards) in [(false, false), (false, true), (true, false), (true, true)] {
            let w = World {
                vcf,
                swapped,
                backwards,
                ..World::default()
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
                readings.push((minor, corrected.last().cloned()));
            }
        }
        assert_eq!(readings[0], readings[1], "{what}: the order of the rows");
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

/// Two rows of one record that differ only in the name of the gene. The gene decides here whether the change has an alert.
/// For the guardians the same row counts in every order of the file. For the person of age the first one counts, as before.
#[tokio::test]
async fn two_rows_that_differ_in_the_gene_read_the_same_in_every_order() -> R {
    for genes in [["BRCA2", "SYNTH2"], ["SYNTH2", "BRCA2"]] {
        let e = env().await?;
        let mut c = e.conn().await?;
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!([made_up("pgx", ONE, None)]);
        e.seed(&mut c, "lucia", &doc, &[]).await?;
        for (day, class) in [("20261001", VUS), ("20261002", BLB)] {
            let rows = genes.map(|gene| cv(ONE, 900040, class, MULTI, gene));
            let release = write_release(e.dir.path(), &format!("{day}.vcf"), day, &rows, false)?;
            clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
        }
        for (reader, gene) in [(true, "BRCA2"), (false, genes[0])] {
            let told: Vec<(String, String, bool)> = sqlx::query_as(
                "select e.kind, e.gene, e.alerted from genome_event e join genome_event_reader r on r.event_id = e.id \
                 where r.minor is null or r.minor = $1",
            )
            .bind(reader)
            .fetch_all(&mut *c)
            .await?;
            let own = [("vus_resolved".to_string(), gene.to_string(), gene == "BRCA2")];
            assert_eq!(told, own, "{genes:?}, for the guardians: {reader}");
        }
    }
    Ok(())
}

/// A record is at two variants of the calls, and only a finding that is kept back is at one of them. The other row is
/// the one of no finding: a person of age reads the change of the finding alone, and its alert does not come from the
/// other row (#600). A guardian reads nothing of it, with and without the finding.
#[tokio::test]
async fn a_row_that_no_finding_names_adds_nothing_to_the_change_of_a_finding() -> R {
    let w = World {
        vcf: true,
        unlisted: true,
        ..World::default()
    };
    let steps = [
        Rows(&[(ONE, BLB), (TWO, PLP)]),
        Rows(&[(ONE, BLB), (TWO, VUS)]),
        Rows(&[(ONE, PLP), (TWO, BLB)]),
    ];
    let minor = paired_in(w, "a child", &["B"], &steps).await?;
    assert!(
        minor.iter().all(|r| r.entries.is_empty() && r.alerts.is_empty()),
        "{minor:#?}"
    );
    let grown = [&[Grown][..], &steps].concat();
    let adult = live_in(w, &["B"], &grown).await?;
    assert_eq!(
        in_short(&adult[3]),
        short(&[("2026-10-02", DOWN, true), ("2026-10-03", "vus_resolved", false)]),
        "{adult:#?}"
    );
    // a downgrade of a finding that is kept back raises no alert for a child, and none later
    let later = live_in(w, &["B"], &[&steps[..], &[Grown]].concat()).await?;
    assert_eq!(
        in_short(&later[3]),
        short(&[("2026-10-02", DOWN, false), ("2026-10-03", "vus_resolved", false)]),
        "of age later: {later:#?}"
    );
    Ok(())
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
/// finding. As before, a record that the last release did not have counts as new, so only a class of P/LP alerts. The first
/// release after an upgrade tells P/LP too, because the genome file does not say it, and no other class.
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
                let mut told = vec![("2026-10-02", UP, true), ("2026-10-04", kind, alert)];
                if upgraded {
                    told.remove(0);
                    told.retain(|_| back == PLP);
                }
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
/// gets the class of its own variant or none, never the one of the other. When the rows agree, a person of age reads the
/// class for both, as before.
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
        let e = env().await?;
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!(findings);
        e.seed(&mut c, "lucia", &doc, &[]).await?;
        let rows = [
            cv(SYNTH, 900040, classes[0], MULTI, "SYNTH3"),
            cv(SYNTH_OTHER, 900040, classes[1], MULTI, "SYNTH3"),
        ];
        let release = write_release(e.dir.path(), "one.vcf", "20261005", &rows, false)?;
        clinvar::diff_release(&e.db.pool, &e.blobs, &release).await?;
        for minor in [true, false] {
            let gate = Gate::new(false, minor);
            let mut found = list_findings(&mut c, lucia, &gate, &FindingsQuery::default()).await?;
            clinvar::attach_now(&mut c, lucia, date("2026-12-01"), &gate, &mut found).await?;
            for (n, finding) in findings.iter().enumerate() {
                let list = found["findings"].as_array().into_iter().flatten();
                let own: Vec<&Value> = list.filter(|f| f["id"] == finding["id"]).collect();
                assert_eq!(own.len(), 1, "{found}");
                let now = &own[0]["clinvar_now"];
                let what = format!("{classes:?}, finding {n}, minor {minor}: {now}");
                if classes[0] != classes[1] {
                    let class = if shown[n] { json!("plp") } else { Value::Null };
                    assert_eq!(now["class"], class, "{what}");
                } else if !minor {
                    assert_eq!(now["class"], "plp", "{what}");
                }
            }
        }
    }
    Ok(())
}

/// The finding is withdrawn, and the first release after an upgrade omits its record. The record is new when it comes
/// back: a class of P/LP has an alert, and another one is in the list without one. Without an upgrade the class from
/// before the withdrawal waits: the same class is not told again, and a downgrade has its alert (#600).
#[tokio::test]
async fn a_record_that_the_first_release_omits_is_new_when_it_comes_back() -> R {
    let told_before = ("2026-10-01", UP, true);
    for old in OLD_APPS {
        for vcf in [false, true] {
            for omitted in [&[Without][..], &[Without, Without]] {
                for (class, change) in [(PLP, None), (VUS, Some(DOWN))] {
                    let w = World {
                        vcf,
                        ..World::default()
                    };
                    let day = format!("2026-10-{:02}", omitted.len() + 2);
                    let mut waited = vec![told_before];
                    waited.extend(change.map(|kind| (day.as_str(), kind, true)));
                    let new = if class == PLP {
                        (day.as_str(), UP, true)
                    } else {
                        (day.as_str(), "new_assertion_on_carried_variant", false)
                    };
                    for (upgrade, told) in [(&[][..], waited), (&[old], vec![new])] {
                        let steps = [
                            &[Release(ONE, PLP)][..],
                            upgrade,
                            &[Away("A")],
                            omitted,
                            &[Back("A"), Release(ONE, class), Release(ONE, class)],
                        ]
                        .concat();
                        let what = format!("vcf {vcf}, {steps:?}");
                        let with = live_in(w, &["A", "B"], &steps).await?;
                        let alone = live_in(w, &["A"], &steps).await?;
                        for n in steps.len() - 3..steps.len() {
                            assert_eq!(with[n], alone[n], "{what}: the hidden finding, step {n}");
                        }
                        for read in &with[steps.len() - 2..] {
                            assert_eq!(in_short(read), short(&told), "{what}");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// The ways from a finding that is hidden to one that shows again. `same` is a release that changes nothing.
fn until_it_shows(same: Step) -> [Vec<Step>; 2] {
    [vec![Back("D")], vec![same, Back("D")]]
}

const PAIR: World = World {
    vcf: false,
    swapped: false,
    backwards: false,
    gene: Some("HFE"),
    unlisted: false,
    open_only: false,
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
        let mut first = vec![same];
        first.extend(dismissed.then_some(DismissShown));
        first.push(Away("D"));
        let told = [("2026-10-01", DOWN, if dismissed { "dismissed" } else { "open" })];
        for way in until_it_shows(same) {
            for read in shows_again(&first, &way, &[same, same], &told).await? {
                assert_eq!(states(&read), states_of(&told), "{first:?}, {way:?}: the next releases");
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
/// finding shows (#600). A downgrade is there without an alert: the minor rule raises none for a hidden finding, and none
/// later.
#[tokio::test]
async fn a_change_that_nobody_saw_has_an_open_alert_when_the_finding_shows_again() -> R {
    let same = Release(PAIR_ONE, PLP);
    for dismissed in [false, true] {
        let mut first = vec![Release(PAIR_ONE, BLB)];
        first.extend(dismissed.then_some(DismissShown));
        first.extend([Away("D"), same]);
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

/// A finding was withdrawn and restored, and the next release omits its record. If a release was compared in between, what
/// was told waits: the same class is not told again, and a downgrade has its alert (#600). If not, the record left and is
/// new when it comes back, as before. After an upgrade it is new in both cases, and the older line is not read.
#[tokio::test]
async fn a_record_that_left_after_its_finding_was_restored() -> R {
    const NEW: &str = "new_assertion_on_carried_variant";
    let between: [(&str, &[Step]); 2] = [
        ("compared", &[Away("A"), Release(ONE, PLP), Back("A")]),
        ("not compared", &[Away("A"), Back("A")]),
    ];
    for (what, middle) in between {
        for old in [None, Some(OldApp { places: true }), Some(OldApp { places: false })] {
            for vcf in [false, true] {
                for class in [PLP, VUS] {
                    let mut steps = [&[Release(ONE, PLP)][..], middle].concat();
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
                    let left = old.is_some() || middle.len() == 2;
                    let change = match (left, class) {
                        (true, PLP) => Some((UP, true)),
                        (true, _) => Some((NEW, false)),
                        (false, PLP) => None,
                        (false, _) => Some((DOWN, true)),
                    };
                    let mut told = if old.is_none() {
                        vec![("2026-10-01", UP, true)]
                    } else {
                        vec![]
                    };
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

/// What the guardian is told of the first of two releases with the record at D.
type OfD = Option<(&'static str, bool)>;

/// `before`, an upgrade, one of the ways and then the record at D twice: the guardian reads `told` of the first of the
/// two, or after an upgrade what `upgraded` says for that way, with and without another hidden finding.
async fn after_an_upgrade(before: Step, own: Step, told: OfD, upgraded: [OfD; 3]) -> R {
    for old in OLDER {
        for (way, upgraded) in a_while(own).into_iter().zip(upgraded) {
            let mut steps = vec![before];
            steps.extend(old);
            steps.extend(way);
            steps.extend([own, own]);
            let day = format!("2026-10-{:02}", steps.iter().filter(|s| is_release(s)).count() - 1);
            let told = if old.is_some() { upgraded } else { told };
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

/// The genome file of D says P/LP. At the start that is no news. After the start the record is new, as without an
/// upgrade.
#[tokio::test]
async fn a_new_record_with_the_class_of_the_genome_file() -> R {
    let up = Some((UP, true));
    after_an_upgrade(Without, Release(PAIR_TWO, PLP), up, [None, up, None]).await
}

/// The genome file says P/LP and ClinVar another class: at the start that is a downgrade with an alert, as for a new
/// genome. After the start the record is new.
#[tokio::test]
async fn a_new_record_with_another_class_than_the_genome_file() -> R {
    let new = Some(("new_assertion_on_carried_variant", false));
    let down = Some((DOWN, true));
    after_an_upgrade(Without, Release(PAIR_TWO, VUS), new, [down, new, down]).await
}

/// The finding had its record all along, with the class of its genome file. That is no change. A record that the first
/// release after the upgrade does not have is new when it comes back.
#[tokio::test]
async fn a_record_that_an_older_app_had_is_not_new_after_an_upgrade() -> R {
    let own = Release(PAIR_TWO, PLP);
    after_an_upgrade(own, own, None, [None, Some((UP, true)), None]).await
}

/// The record stands at one finding while the other is hidden, and moves to it later. Each finding has its own line and
/// alert (#600). After an upgrade the line from before it is not read.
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
        let told = if old.is_some() { &told[1..] } else { &told };
        for names in [&["C", "D"][..], &["B", "C", "D"]] {
            let read = live_in(PAIR, names, &steps).await?;
            for read in &read[steps.len() - 2..] {
                assert_eq!(in_short(read), short(told), "{names:?}, {steps:?}");
            }
        }
    }
    Ok(())
}

/// The genome file of A does not say P/LP. A P/LP record is told of it once, whether it is new or the older app told it.
/// After an upgrade that is by the first release that has the record.
#[tokio::test]
async fn a_record_of_a_finding_without_that_class_in_its_file_is_told_once() -> R {
    let own = Release(ONE, PLP);
    for old in OLDER {
        for (before, day) in [(Without, "2026-10-03"), (own, "2026-10-01")] {
            let day = if old.is_some() { "2026-10-03" } else { day };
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

/// A file is retracted. A line that names no finding had a finding that shows, and a hidden one with the same record was
/// withdrawn. The hidden one takes no line away that a guardian may read. A withdrawal of the one that shows does. For
/// the person of age both count, as before.
#[tokio::test]
async fn a_hidden_withdrawal_takes_no_line_of_a_retracted_file_away() -> R {
    for (hidden, withdrawn, stays) in [
        (false, "none", true),
        (true, "hidden", true),
        (false, "shown", false),
        (true, "shown", false),
    ] {
        let what = format!("hidden finding: {hidden}, withdrawn: {withdrawn}");
        let e = env().await?;
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        // a drug result shows there, and one copy of any other result does not
        let finding = |category: &str| {
            let vrs = synthetic::vrs_id("chr1", 97_450_058, "C", "T");
            let key = if category == "pgx" { "DPYD" } else { vrs.as_str() };
            json!({
                "id": ownhealth_genome::fact_id(category, "DPYD", key), "category": category, "gene": "DPYD",
                "variants": [{"chrom": "chr1", "pos": 97_450_058, "ref": "C", "alt": "T", "vrs_id": vrs,
                              "clinvar_variation_id": 900040,
                              "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
                "value": {"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"},
                "summary": "A made-up finding.", "evidence": {"level": "E1", "native": "synthetic"},
                "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": "normal"}})
        };
        let shown = finding("pgx");
        let mut kept_back = finding("trait");
        if let Some(fact) = kept_back.as_object_mut() {
            fact.shift_remove("value");
        }
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = if hidden {
            json!([shown, kept_back])
        } else {
            json!([shown])
        };
        e.seed(&mut c, "lucia", &doc, &[]).await?;
        let marks: Vec<(String, bool)> =
            sqlx::query_as("select category, carrier from genome_finding where profile_id = $1 order by category")
                .bind(lucia)
                .fetch_all(&mut *c)
                .await?;
        let both = [("pgx".to_string(), false), ("trait".to_string(), true)];
        assert_eq!(marks, both[..if hidden { 2 } else { 1 }], "{what}");
        sqlx::query(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_to, alerted) select $1, id, 900040, 'upgraded_to_plp', 'DPYD', false, false, \
             false, '{}', '{\"class\": \"plp\", \"significance\": \"Pathogenic\", \"stars\": 2}', '2026-10-01', true \
             from genome_dataset where profile_id = $1",
        )
        .bind(lucia)
        .execute(&mut *c)
        .await?;
        if withdrawn != "none" {
            let which = if withdrawn == "shown" { &shown } else { &kept_back };
            let id = which["id"].as_str().unwrap_or_default();
            ownhealth_genome::withdrawal::withdraw(&mut c, lucia, id, "a lab artefact", None).await?;
        }
        for minor in [true, false] {
            let read = kinds_read(&mut c, lucia, 900040, minor).await?;
            assert_eq!(!read.is_empty(), stays, "{what}, on file, minor {minor}");
        }
        sqlx::query(
            "update genome_finding set status = 'retracted', status_reason = 'document retracted: a made-up reason' \
             where profile_id = $1",
        )
        .bind(lucia)
        .execute(&mut *c)
        .await?;
        for minor in [true, false] {
            let read = kinds_read(&mut c, lucia, 900040, minor).await?;
            let stays = stays && (minor || withdrawn != "hidden");
            assert_eq!(!read.is_empty(), stays, "{what}, retracted, minor {minor}");
        }
    }
    Ok(())
}

/// A genome file is retracted. Its closed alert and the change that it tells of stay on file, and a guardian reads them
/// as before, with and without the hidden finding. Whether the changes of a retracted file are listed is up to each
/// reader.
#[tokio::test]
async fn a_closed_alert_stays_when_its_file_is_retracted() -> R {
    let mut both = Vec::new();
    for names in [&["A", "B"][..], &["A"]] {
        let e = env().await?;
        let steps = [Release(ONE, BLB), Release(ONE, PLP), DismissShown];
        let before = live_on(&e, World::default(), names, &steps).await?;
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        for sql in [
            "update document set status = 'retracted' where id in \
             (select document_id from genome_dataset where profile_id = $1)",
            "update genome_finding set status = 'retracted', status_reason = 'document retracted: a made-up reason' \
             where profile_id = $1",
        ] {
            sqlx::query(sql).bind(lucia).execute(&mut *c).await?;
        }
        let after = read(&mut c, lucia).await?;
        let closed = states_of(&[("2026-10-02", "upgraded_to_plp", "dismissed")]);
        assert_eq!(states(&after), closed, "{names:?}: {after:#?}");
        assert_eq!(Some(&after), before.last(), "{names:?}: nothing else changed");
        both.push(after);
    }
    assert_eq!(both[0], both[1], "the hidden finding");
    Ok(())
}

/// A file has one result, which the minor rule keeps back and which names no record, and a line of it that names no
/// finding. The person of age withdraws the result, and the line goes with it.
#[tokio::test]
async fn a_withdrawal_takes_the_line_away_for_the_person_of_age() -> R {
    let e = env().await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let vrs = synthetic::vrs_id("chr1", 97_450_058, "C", "T");
    let id = ownhealth_genome::fact_id("trait", "DPYD", &vrs);
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = json!([{
        "id": id, "category": "trait", "gene": "DPYD",
        "variants": [{"chrom": "chr1", "pos": 97_450_058, "ref": "C", "alt": "T", "vrs_id": vrs,
                      "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
        "summary": "A made-up finding.", "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": "normal"}}]);
    e.seed(&mut c, "lucia", &doc, &[]).await?;
    sqlx::query(
        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
         carrier, old, new, release_to, alerted) select $1, id, 900040, 'upgraded_to_plp', 'DPYD', false, false, \
         false, '{}', '{\"class\": \"plp\", \"significance\": \"Pathogenic\", \"stars\": 2}', '2026-10-01', true \
         from genome_dataset where profile_id = $1",
    )
    .bind(lucia)
    .execute(&mut *c)
    .await?;
    assert_eq!(kinds_read(&mut c, lucia, 900040, false).await?, ["upgraded_to_plp"]);
    ownhealth_genome::withdrawal::withdraw(&mut c, lucia, &id, "a lab artefact", None).await?;
    assert_eq!(kinds_read(&mut c, lucia, 900040, false).await?, Vec::<String>::new());
    Ok(())
}

/// A guardian reads a ClinVar change only when a finding that shows supports it for that variant. The raw calls alone do
/// not count, with or without a hidden finding there. A change with such a finding is never held back because of a hidden
/// one. The person of age reads every change.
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
                    // and a person who is always of age reads the calls of a file without any finding there: of two
                    // rows the first one of the release counts, which is the other one here
                    if vcf && without.is_empty() {
                        let mut adult = vec![Grown];
                        adult.extend(steps);
                        let read = live_in(w, without, &adult).await?.pop();
                        let first_changes = !(at_a && what.starts_with("two rows"));
                        assert_eq!(
                            read.as_ref().map(in_short),
                            Some(if first_changes { all.clone() } else { Vec::new() }),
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
/// apart: after an older app the comparison starts from the genome file.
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
            sqlx::query("delete from clinvar_finding_state")
                .execute(&mut *c)
                .await?;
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

/// The events, who reads them, the alerts, whose they are, the waiting classes, the release they are of and the comparison are stored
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
    // two readings of one change, an alert for each reader, and a class that waits
    let rows = [cv(ONE, 900040, PLP, MULTI, "DPYD"), cv(TWO, 900041, PLP, MULTI, "DPYD")];
    let next = write_release(e.dir.path(), "b.vcf", "20261002", &rows, false)?;
    let tables = [
        "genome_event",
        "genome_event_reader",
        "review_item",
        "clinvar_alert",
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

/// A change or an alert without a stored reader is the person's, never the guardians': a row that came in by another way
/// than a comparison of this version shows them nothing. The person of age reads both (#600).
#[tokio::test]
async fn a_change_or_an_alert_without_a_reader_is_the_persons() -> R {
    let told = short(&[("2026-10-01", UP, true)]);
    for (lost, changes) in [("genome_event_reader", 0), ("clinvar_alert", 1)] {
        let e = env().await?;
        let read = live_on(&e, World::default(), &["A"], &[Release(ONE, PLP)]).await?;
        assert_eq!(read.last().map(in_short), Some(told.clone()));
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        for sql in [
            // the guardians' own alert goes, so that one is left for each reader to have or not
            "delete from review_item r using clinvar_alert a where a.item_id = r.id and a.minor".to_string(),
            format!("delete from {lost}"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&mut *c).await?;
        }
        let guardians = self::read(&mut c, lucia).await?;
        assert_eq!(
            (guardians.entries.len(), guardians.alerts.len()),
            (changes, 0),
            "{lost}"
        );
        set_age(&mut c, lucia, 30).await?;
        assert_eq!(in_short(&self::read(&mut c, lucia).await?), told, "{lost}, of age");
    }
    Ok(())
}

/// `steps` for a child with every finding of `names`, and for one without those that are kept back ([`HIDDEN`]). After
/// every step their guardians read the same. Gives what the first child's reader has.
async fn both_children(names: &[&'static str], steps: &[Step]) -> anyhow::Result<Vec<Read>> {
    let without = World {
        open_only: true,
        ..World::default()
    };
    let (with, alone) = (live(names, steps).await?, live_in(without, names, steps).await?);
    for (n, (with, alone)) in with.iter().zip(&alone).enumerate() {
        assert!(
            !with.minor || with == alone,
            "{names:?}, {steps:?}, step {n}: {with:#?}\n{alone:#?}"
        );
    }
    Ok(with)
}

/// Each alert of the reader: the release, the number of the genome file that it names, and its state.
fn filed(read: &Read) -> Vec<(&str, i64, &str)> {
    let files = read.alerts.iter().map(|a| a["file"].as_i64().unwrap_or_default());
    let states = days(read);
    states
        .into_iter()
        .zip(files)
        .map(|((to, state), file)| (to, file, state))
        .collect()
}

/// A person of age dismissed an alert in the older app. The next release says the same class. What the guardians' first
/// comparison after the upgrade tells is not theirs: they get no second alert and no second line (#600).
#[tokio::test]
async fn an_adult_has_no_second_alert_after_the_upgrade() -> R {
    let steps = [
        Grown,
        Release(ONE, PLP),
        DismissShown,
        OldApp { places: true },
        Release(ONE, PLP),
    ];
    let read = live(&["A"], &steps).await?;
    assert_eq!(days(&read[4]), [("2026-10-01", "dismissed")]);
    assert_eq!(in_short(&read[4]), short(&[("2026-10-01", UP, true)]));
    Ok(())
}

/// A child's record got more stars before the upgrade. The guardians are told of the class once more after it. The person
/// has their own alert of that class, open or dismissed, so they get no second one once they are of age. Their older
/// changes stay as they were, which [`live_on`] checks after every step (#600).
#[tokio::test]
async fn new_stars_give_the_person_no_second_alert() -> R {
    for dismissed in [false, true] {
        let mut steps = vec![Reviewed(&[(ONE, PLP)], SINGLE), Release(ONE, PLP)];
        steps.extend(dismissed.then_some(Dismissed));
        steps.extend([OldApp { places: true }, Release(ONE, PLP), Grown]);
        let read = live(&["A"], &steps).await?;
        let [.., guardians, person] = &read[..] else {
            anyhow::bail!("{read:?}");
        };
        assert_eq!(days(guardians), [("2026-10-03", "open")], "dismissed {dismissed}");
        let own = if dismissed { "dismissed" } else { "open" };
        assert_eq!(days(person), [("2026-10-01", own)], "dismissed {dismissed}");
        let told = short(&[("2026-10-01", UP, true), ("2026-10-02", "stars_changed", false)]);
        assert_eq!(in_short(person), told, "dismissed {dismissed}");
    }
    Ok(())
}

/// All findings together have nothing to tell, because the file says the same class of a finding that is kept back. The
/// guardians get an alert of the finding that shows. That is news for the person too: they have the change and an open
/// alert once they are of age, also when the guardians dismissed theirs (#600).
#[tokio::test]
async fn what_only_the_guardians_were_told_is_news_for_the_person() -> R {
    let steps = [Release(TWO, PLP), Release(ONE, PLP), DismissShown, Grown];
    let read = both_children(&["A", "B"], &steps).await?;
    let told = short(&[("2026-10-02", UP, true)]);
    assert_eq!((in_short(&read[1]), in_short(&read[3])), (told.clone(), told));
    assert_eq!(days(&read[2]), [("2026-10-02", "dismissed")], "the guardians");
    assert_eq!(days(&read[3]), [("2026-10-02", "open")], "the person");
    Ok(())
}

/// A class waited for the person's next comparison, because the finding was withdrawn. The guardians' first comparison
/// after the upgrade told it, and the person got it from them. It waits no more: the next release tells it to nobody
/// again (#600).
#[tokio::test]
async fn a_class_that_waited_is_not_told_twice() -> R {
    let steps = [
        Away("A"),
        Release(ONE, PLP),
        OldApp { places: true },
        Back("A"),
        Again(ONE, PLP),
        Release(ONE, PLP),
        Grown,
    ];
    let read = live(&["A"], &steps).await?;
    for read in &read[4..] {
        assert_eq!(days(read), [("2026-10-01", "open")], "{read:?}");
        assert_eq!(in_short(read), short(&[("2026-10-01", UP, true)]), "{read:?}");
    }
    Ok(())
}

/// While one of a pair is withdrawn, the other one is kept back, and so is the change of a third finding that alerts. When
/// the pair shows again, its change has no alert: it is the same with and without the third finding (#600).
#[tokio::test]
async fn a_hidden_change_leaves_a_shared_line_alone() -> R {
    let steps = [Away("D"), Reviewed(&[(PAIR_ONE, PLP), (FAR, PLP)], EXPERT), Back("D")];
    let read = both_children(&["C", "D", "K"], &steps).await?;
    assert_eq!(in_short(&read[2]), short(&[("2026-10-01", "stars_changed", false)]));
    Ok(())
}

/// The alert was closed by its reader, whatever the text of the reason says. A second file with the same change brings no
/// new one (#600).
#[tokio::test]
async fn the_reason_text_does_not_say_who_closed_an_alert() -> R {
    let steps = [
        Release(ONE, PLP),
        DismissWith("document retracted"),
        File("SECOND", &["A"]),
        Again(ONE, PLP),
    ];
    let mut read = live(&["A"], &[&steps[..], &[Grown]].concat()).await?;
    assert_eq!(
        read.pop().as_ref().map(filed),
        Some(vec![("2026-10-01", 1, "open")]),
        "the person"
    );
    let adult = live(&["A"], &[&[Grown][..], &steps].concat()).await?;
    for read in [read.last(), adult.last()] {
        assert_eq!(read.map(filed), Some(vec![("2026-10-01", 1, "dismissed")]));
    }
    Ok(())
}

/// A rejection is a decision of the reader like a dismissal: no second file and no later release brings the alert back.
/// Only the reader opens it again, also after its file was retracted, as before (#600).
#[tokio::test]
async fn a_rejected_alert_does_not_come_back() -> R {
    let later = [
        Release(ONE, PLP),
        Reject,
        File("SECOND", &["A"]),
        Again(ONE, PLP),
        Release(ONE, PLP),
    ];
    let reopened = [Release(ONE, PLP), Reject, Retract(1), Reopen];
    for grown in [false, true] {
        for (steps, state) in [(&later[..], "rejected"), (&reopened, "open")] {
            let read = live(&["A"], &[&[Grown][..usize::from(grown)], steps].concat()).await?;
            assert_eq!(
                read.last().map(days),
                Some(vec![("2026-10-01", state)]),
                "of age {grown}, {steps:?}"
            );
        }
    }
    Ok(())
}

/// A withdrawal of the finding closes no alert: after the restore it is open or dismissed, as it was (#600).
#[tokio::test]
async fn a_withdrawal_closes_no_alert() -> R {
    for grown in [false, true] {
        for (dismissed, state) in [(false, "open"), (true, "dismissed")] {
            let mut steps = [&[Grown][..usize::from(grown)], &[Release(ONE, PLP)]].concat();
            steps.extend(dismissed.then_some(DismissShown));
            steps.extend([Away("A"), Back("A")]);
            let read = live(&["A"], &steps).await?;
            assert_eq!(read.last().map(days), Some(vec![("2026-10-01", state)]), "{steps:?}");
            let [.., away, _] = &read[..] else {
                anyhow::bail!("{read:?}");
            };
            assert!(grown || away.alerts.is_empty(), "while it is withdrawn: {away:?}");
        }
    }
    Ok(())
}

/// The first file has a finding that an older version of the app stored as one that shows, and the second one has a
/// finding of its own with the same change. At the next start the app keeps the first one back. The alert then names the
/// second file, as with a child who never had that finding. One that a guardian closed stays closed: who closed it, when
/// and why stay as they were, and there is no new alert (#600).
#[tokio::test]
async fn an_alert_moves_when_an_app_start_hides_its_change() -> R {
    for closed in [false, true] {
        an_app_start_hides_its_change(closed).await?;
    }
    Ok(())
}

async fn an_app_start_hides_its_change(closed: bool) -> R {
    let items = "select to_jsonb(r) from review_item r order by id";
    let mut both = Vec::new();
    for names in [&["B"][..], &[]] {
        let e = env().await?;
        live_on(&e, World::default(), names, &[File("SECOND", &["A"])]).await?;
        let mut c = e.conn().await?;
        let lucia = e.profile("lucia");
        // the older version had no such rule, and no trigger that keeps the flag
        sqlx::raw_sql(
            "begin; set local session_replication_role = replica; update genome_finding set carrier = false; commit",
        )
        .execute(&mut *c)
        .await?;
        for (day, class) in [(1, BLB), (2, PLP)] {
            let rows = [ONE, TWO].map(|at| cv(at, 900040, class, MULTI, "DPYD"));
            compare(&e, day, &rows).await?;
        }
        let before = read(&mut c, lucia).await?;
        let file = if names.is_empty() { 2 } else { 1 };
        assert_eq!(filed(&before).last(), Some(&("2026-10-02", file, "open")), "{before:?}");
        let state = if closed { "dismissed" } else { "open" };
        if closed {
            sqlx::query(
                "update review_item r set status = 'dismissed', decided_by = $1, decided_at = '2026-10-03', \
                 decision_reason = 'a made-up note' from clinvar_alert a where a.item_id = r.id and a.minor",
            )
            .bind(e.fam.user("alex"))
            .execute(&mut *c)
            .await?;
        }
        let was: Vec<Value> = sqlx::query_scalar(items).fetch_all(&mut *c).await?;
        ownhealth_genome::ingest::recheck_stored_flags(&e.db.pool).await?;
        let after = read(&mut c, lucia).await?;
        assert_eq!(filed(&after), [("2026-10-02", 2, state)], "{names:?}");
        // only the change and the file that an alert names can differ
        let mut now: Vec<Value> = sqlx::query_scalar(items).fetch_all(&mut *c).await?;
        assert_eq!(now.len(), was.len(), "{names:?}: no new alert");
        for (now, was) in now.iter_mut().zip(&was).filter(|_| closed) {
            for key in ["ref_id", "document_id"] {
                now[key] = was[key].clone();
            }
            now["payload"]["event_id"] = was["payload"]["event_id"].clone();
            assert!(now["status"] == "open" || *now == *was, "{names:?}: {now}, not {was}");
        }
        both.push(after);
    }
    assert_eq!(both[0], both[1], "with and without the finding");
    Ok(())
}

/// Two findings with one record number are kept back when a release changes their class. Each one has its own change: when
/// one of them shows again, its guardians read it, as with a child who does not have the other one (#600).
#[tokio::test]
async fn each_finding_kept_back_has_its_own_change() -> R {
    let id = |name| {
        cast(&[name], World::default())
            .pop()
            .map(|(_, fact)| fact["id"].to_string())
    };
    assert!(id("J") < id("C"), "the finding that stays hidden is compared first");
    let steps = [
        Rows(&[(PAIR_ONE, PLP), (FAR, PLP)]),
        Away("D"),
        Rows(&[(PAIR_ONE, VUS), (FAR, VUS)]),
        Back("D"),
    ];
    let read = both_children(&["C", "D", "J"], &steps).await?;
    assert!(read[2].entries.is_empty(), "while it is kept back: {:?}", read[2]);
    assert_eq!(in_short(&read[3]), short(&[("2026-10-02", DOWN, false)]));
    Ok(())
}

/// The words of a stored alert follow the age only. One of a sensitive gene that was made while the person was a minor
/// follows the switch once they are of age. One that was made for a person of age says as little as on the day it was made,
/// also when the age of majority went up and down again since (#600).
#[tokio::test]
async fn a_changed_age_of_majority_leaves_the_words_right() -> R {
    let w = World {
        gene: Some("BRCA2"),
        ..World::default()
    };
    for (steps, withheld) in [
        (&[Release(ONE, PLP), Majority(1), Switch(true)][..], false),
        (&[Majority(1), Release(ONE, PLP), Switch(true)], true),
        (
            &[Majority(1), Release(ONE, PLP), Majority(18), Majority(1), Switch(true)],
            true,
        ),
    ] {
        let read = live_in(w, &["A"], steps).await?;
        let [.., off, on] = &read[..] else {
            anyhow::bail!("{read:?}");
        };
        for (read, withheld) in [(off, true), (on, withheld)] {
            assert_eq!(days(read), [("2026-10-01", "open")], "{steps:?}");
            assert_eq!(read.alerts[0]["withheld"], withheld, "{steps:?}: {read:?}");
        }
    }
    Ok(())
}

/// Every alert on file: its release, whether it is the guardians', and its state.
async fn stored_alerts(c: &mut PgConnection) -> anyhow::Result<Vec<(String, bool, String)>> {
    Ok(sqlx::query_as(
        "select a.release_to, a.minor, r.status from clinvar_alert a join review_item r on r.id = a.item_id \
         order by a.release_to, a.minor, r.status",
    )
    .fetch_all(c)
    .await?)
}

/// A change of a finding that is kept back from the guardians has an alert on file for the person, from the day of the
/// comparison on. The guardians have none, and the person reads theirs once they are of age (#600).
#[tokio::test]
async fn an_alert_of_a_hidden_result_is_stored_for_the_person() -> R {
    let e = env().await?;
    let read = live_on(&e, World::default(), &["B"], &[Release(TWO, BLB), Release(TWO, PLP)]).await?;
    assert_eq!(read.last().map(days), Some(Vec::new()), "the guardians");
    let mut c = e.conn().await?;
    let own = ("2026-10-02".to_string(), false, "open".to_string());
    assert_eq!(stored_alerts(&mut c).await?, [own]);
    set_age(&mut c, e.profile("lucia"), 30).await?;
    let now = self::read(&mut c, e.profile("lucia")).await?;
    assert_eq!(days(&now), [("2026-10-02", "open")], "the person");
    Ok(())
}

/// One change of a record in one release is one alert for a reader: also when a second file says it too, when a file is
/// replaced by a newer one, and when the next release repeats the class. Once dismissed, it stays so (#600).
#[tokio::test]
async fn no_reader_gets_an_alert_twice() -> R {
    for grown in [false, true] {
        for (dismissed, state) in [(false, "open"), (true, "dismissed")] {
            let mut steps = [&[Grown][..usize::from(grown)], &[Release(ONE, PLP)]].concat();
            steps.extend(dismissed.then_some(DismissShown));
            steps.extend([
                File("SECOND", &["A"]),
                Again(ONE, PLP),
                File("LR-01", &["A"]),
                Again(ONE, PLP),
                Release(ONE, PLP),
            ]);
            let read = live(&["A"], &steps).await?;
            assert_eq!(read.last().map(days), Some(vec![("2026-10-01", state)]), "{steps:?}");
        }
    }
    Ok(())
}

/// The guardians and the person each close their own alert. On the day the person comes of age, the guardians' alert is
/// gone and their own is there, open, also when the guardians dismissed theirs. The other way round the same holds after a
/// corrected date of birth (#600).
#[tokio::test]
async fn each_reader_closes_their_own_alert() -> R {
    let steps = [Release(ONE, PLP), DismissShown, Grown, DismissShown, Child];
    let read = live(&["A"], &steps).await?;
    let states: Vec<_> = read.iter().map(days).collect();
    let (open, closed) = ([("2026-10-01", "open")], [("2026-10-01", "dismissed")]);
    assert_eq!(states, [open, closed, open, closed, closed]);
    let read = live(&["A"], &[Release(ONE, PLP), Grown, DismissShown, Child]).await?;
    let states: Vec<_> = read.iter().map(days).collect();
    assert_eq!(states, [open, open, closed, open]);
    Ok(())
}

/// A finding that is kept back is at the variant of one that shows. The guardians' alert is of the one that shows, and its
/// words say nothing of another result: they are the same for a child without it, also after a dismissal (#600).
#[tokio::test]
async fn an_alert_of_the_guardians_says_only_what_they_may_read() -> R {
    let steps = [Release(ONE, PLP), DismissShown, Release(ONE, VUS)];
    let read = both_children(&["A", "H"], &steps).await?;
    assert_eq!(days(&read[2]), [("2026-10-01", "dismissed"), ("2026-10-02", "open")]);
    for alert in read.iter().flat_map(|read| &read.alerts) {
        assert_eq!(alert["withheld"], false, "{alert}");
    }
    Ok(())
}

/// Two files have a change that an older app told of the first one. The guardians get their alert after the upgrade and
/// dismiss it. The first file is retracted: their alert stays dismissed and names the second file. The person has theirs,
/// open as it was (#600).
#[tokio::test]
async fn a_retraction_after_an_upgrade_opens_no_dismissed_alert() -> R {
    let steps = [
        File("SECOND", &["A"]),
        Release(ONE, PLP),
        OldApp { places: true },
        Again(ONE, PLP),
        DismissShown,
        Retract(1),
        Grown,
    ];
    let read = live(&["A"], &steps).await?;
    assert_eq!(filed(&read[3]), [("2026-10-01", 1, "open")], "the start");
    assert_eq!(filed(&read[5]), [("2026-10-01", 2, "dismissed")], "retracted");
    assert_eq!(filed(&read[6]), [("2026-10-01", 2, "open")], "of age");
    Ok(())
}

/// The guardians dismissed an alert of a chip. A genome file with the same change comes later: the closed alert keeps its
/// file and its words, with and without a hidden finding in the first file (#600).
#[tokio::test]
async fn a_closed_alert_keeps_its_file_and_its_words() -> R {
    let steps = [
        Chip("SECOND", &["A"]),
        Rows(&[(ONE, BLB), (TWO, BLB)]),
        Rows(&[(ONE, PLP), (TWO, PLP)]),
        DismissShown,
        File("THIRD", &["A"]),
        Again(ONE, PLP),
    ];
    let read = both_children(&["B"], &steps).await?;
    for read in &read[3..] {
        assert_eq!(filed(read), [("2026-10-02", 2, "dismissed")]);
        assert_eq!(read.alerts[0]["unconfirmed"], true, "{read:?}");
    }
    Ok(())
}

/// The guardians' first comparison after the upgrade is of the release that the person had a change of. On the day they
/// come of age, the person reads that change once (#600).
#[tokio::test]
async fn the_change_of_the_release_of_the_upgrade_is_read_once() -> R {
    let steps = [Release(ONE, PLP), OldApp { places: true }, Again(ONE, PLP), Grown];
    let read = live(&["A"], &steps).await?;
    for read in &read[2..] {
        assert_eq!(in_short(read), short(&[("2026-10-01", UP, true)]));
    }
    Ok(())
}

/// A finding is kept back during the guardians' first comparison after the upgrade, and the release says of it what its
/// genome file says. Only the older app knew another class. When the finding shows again, the guardians read nothing of
/// that. The person reads both changes (#600).
#[tokio::test]
async fn a_change_against_the_rows_of_an_older_app_is_not_the_guardians() -> R {
    let steps = [
        Release(PAIR_ONE, BLB),
        Away("D"),
        OldApp { places: true },
        Release(PAIR_ONE, PLP),
        Back("D"),
        Grown,
    ];
    let read = live_in(PAIR, &["C", "D"], &steps).await?;
    assert_eq!((in_short(&read[4]), days(&read[4])), (vec![], vec![]), "the guardians");
    let told = short(&[("2026-10-01", DOWN, true), ("2026-10-02", UP, true)]);
    assert_eq!(in_short(&read[5]), told, "the person");
    Ok(())
}

/// The calls of a file have a record at two variants, and no finding names it. For a person of age the row that comes
/// first counts, as before: the class of the other one is no news, and the first one's next class is. An upgrade in between
/// changes nothing (#600).
#[tokio::test]
async fn a_person_of_age_keeps_the_row_that_comes_first() -> R {
    let w = World {
        vcf: true,
        ..World::default()
    };
    for upgraded in [false, true] {
        let e = env().await?;
        let mut steps = vec![Grown, Rows(&[(ONE, BLB), (TWO, PLP)])];
        steps.extend(upgraded.then_some(OldApp { places: true }));
        let before = live_on(&e, w, &[], &steps).await?;
        let mut c = e.conn().await?;
        if upgraded {
            // the older app kept the first row and nothing of the other one
            for sql in [
                "delete from clinvar_withdrawn_baseline",
                "update clinvar_carried set significance = 'Benign', pos = 97450058, ref_allele = 'C', alt_allele = 'T' \
                 where variation_id = 900040",
            ] {
                sqlx::query(sql).execute(&mut *c).await?;
            }
        }
        let rows = [
            cv(ONE, 900040, BLB, MULTI, "DPYD"),
            cv(TWO, 900040, PLP, MULTI, "DPYD"),
            cv(MTHFR, 3520, BLB, SINGLE, "MTHFR"),
        ];
        compare(&e, 1, &rows).await?;
        let same = read(&mut c, e.profile("lucia")).await?;
        assert_eq!(before.last().map(in_short), Some(Vec::new()), "upgraded {upgraded}");
        assert_eq!(in_short(&same), Vec::new(), "upgraded {upgraded}, the same release");
        compare(&e, 2, &one_row(ONE, PLP)).await?;
        let next = read(&mut c, e.profile("lucia")).await?;
        assert_eq!(
            in_short(&next),
            short(&[("2026-10-02", UP, true)]),
            "upgraded {upgraded}"
        );
    }
    Ok(())
}

/// Two files have the change, and the guardians dismissed its alert. Both files are retracted one after the other. The
/// closed list has the same entry after each step, with and without a hidden finding (#600).
#[tokio::test]
async fn a_retraction_leaves_two_children_the_same_closed_alert() -> R {
    for (first, then) in [(1, 2), (2, 1)] {
        for decided in [&[DismissShown][..], &[]] {
            let mut steps = vec![
                File("SECOND", &["A", "B"]),
                Rows(&[(ONE, BLB), (TWO, BLB)]),
                Rows(&[(ONE, PLP), (TWO, PLP)]),
            ];
            steps.extend(decided);
            steps.extend([Retract(first), Retract(then)]);
            let read = both_children(&["A", "B"], &steps).await?;
            let [.., one, both] = &read[..] else {
                anyhow::bail!("{read:?}");
            };
            let left = if decided.is_empty() { "open" } else { "dismissed" };
            assert_eq!(filed(one), [("2026-10-02", i64::try_from(then)?, left)], "{steps:?}");
            assert_eq!(days(both), [("2026-10-02", "dismissed")], "{steps:?}");
        }
    }
    Ok(())
}

/// The second file is replaced, then the first one is retracted, and the newer import is not compared yet. The alert moves
/// to the replaced file, which stands and has the change: for two children, and for a person of age. When the newer import
/// is compared before the retraction, it moves there, because a current file comes first (#600).
#[tokio::test]
async fn an_open_alert_moves_to_a_file_that_stands() -> R {
    const BEFORE: &[Row] = &[(ONE, BLB), (TWO, BLB)];
    const AFTER: &[Row] = &[(ONE, PLP), (TWO, PLP)];
    for (compared, file) in [(&[][..], 2), (&[Again(ONE, PLP)], 3)] {
        let steps = [
            &[
                File("SECOND", &["A"]),
                Rows(BEFORE),
                Rows(AFTER),
                File("SECOND", &["A"]),
            ][..],
            compared,
            &[Retract(1)],
        ]
        .concat();
        let child = both_children(&["A", "B"], &steps).await?;
        let adult = live(&["A"], &[&[Grown][..], &steps].concat()).await?;
        for read in [child, adult] {
            let [.., before, after] = &read[..] else {
                anyhow::bail!("{read:?}");
            };
            assert_eq!(filed(before), [("2026-10-02", 1, "open")], "{steps:?}");
            assert_eq!(filed(after), [("2026-10-02", file, "open")], "{steps:?}");
        }
    }
    Ok(())
}

/// A file is retracted, and a new file with the change is compared with the same release. A person of age gets an alert
/// again beside the closed one, as before. The guardians have one alert: it stays dismissed if they dismissed it, and is
/// open again if only the retraction closed it (#600).
#[tokio::test]
async fn a_new_file_after_a_retraction() -> R {
    let (open, closed) = (("2026-10-01", "open"), ("2026-10-01", "dismissed"));
    for (decided, guardians) in [(&[DismissShown][..], closed), (&[], open)] {
        let steps = [&[Release(ONE, PLP)][..], decided, &[Retract(1), File("SECOND", &["A"])]].concat();
        for grown in [false, true] {
            let e = env().await?;
            live_on(
                &e,
                World::default(),
                &["A"],
                &[&[Grown][..usize::from(grown)], &steps].concat(),
            )
            .await?;
            compare(&e, 1, &one_row(ONE, PLP)).await?;
            let mut c = e.conn().await?;
            let now = read(&mut c, e.profile("lucia")).await?;
            let own = if grown { vec![closed, open] } else { vec![guardians] };
            assert_eq!(days(&now), own, "of age {grown}, {steps:?}");
        }
    }
    Ok(())
}

/// The guardians' first comparison after the upgrade runs while the person counts as of age. Then the age of majority goes
/// up, and later down again. The guardians have their alert as soon as the person is a minor, and the person has their own
/// when they are of age again (#600).
#[tokio::test]
async fn a_person_who_is_a_minor_for_a_while_loses_no_alert() -> R {
    let steps = [
        Release(TWO, PLP),
        OldApp { places: true },
        Majority(1),
        Release(ONE, PLP),
        Majority(18),
        Majority(1),
    ];
    let read = live(&["A", "B"], &steps).await?;
    assert_eq!(days(&read[3]), Vec::new(), "all findings together tell nothing");
    for read in &read[4..] {
        assert_eq!(days(read), [("2026-10-02", "open")], "a minor: {}", read.minor);
        assert_eq!(in_short(read), short(&[("2026-10-02", UP, true)]));
    }
    Ok(())
}

/// Two children who differ only in findings that are kept back read the same after every retraction, withdrawal and
/// restore: the changes, the alerts, their states, their files and their order (#600).
#[tokio::test]
async fn two_children_read_the_same_after_every_step() -> R {
    const BEFORE: Step = Rows(&[(ONE, BLB), (TWO, BLB)]);
    const AFTER: Step = Rows(&[(ONE, PLP), (TWO, PLP)]);
    let cases: [(&[&str], &[Step]); 5] = [
        (
            &["A", "B"],
            &[
                File("SECOND", &["A", "H"]),
                BEFORE,
                AFTER,
                Retract(1),
                Away("A"),
                Back("A"),
                Retract(2),
            ],
        ),
        (
            &["A", "B"],
            &[
                File("SECOND", &["A", "B"]),
                BEFORE,
                AFTER,
                Away("B"),
                Back("B"),
                DismissShown,
                Away("A"),
                Retract(1),
                Back("A"),
                Retract(2),
            ],
        ),
        (
            &["B"],
            &[
                File("SECOND", &["A"]),
                BEFORE,
                OldApp { places: true },
                AFTER,
                Away("B"),
                File("SECOND", &["A", "H"]),
                Again(ONE, PLP),
                Back("B"),
                Retract(2),
                Retract(3),
            ],
        ),
        (
            &["A", "H"],
            &[
                BEFORE,
                Away("H"),
                AFTER,
                File("SECOND", &["A"]),
                Back("H"),
                Again(ONE, PLP),
                DismissShown,
                Retract(1),
                Release(ONE, VUS),
            ],
        ),
        (
            &["C", "D", "J"],
            &[
                File("SECOND", &["C", "D", "K"]),
                Rows(&[(PAIR_ONE, PLP), (FAR, BLB)]),
                Away("D"),
                Rows(&[(PAIR_ONE, VUS), (FAR, PLP)]),
                Retract(1),
                Back("D"),
                Rows(&[(PAIR_ONE, PLP), (FAR, PLP)]),
                Retract(2),
            ],
        ),
    ];
    for (names, steps) in cases {
        let read = both_children(names, steps).await?;
        assert!(
            read.iter().any(|read| !read.alerts.is_empty()),
            "nothing to compare: {steps:?}"
        );
    }
    Ok(())
}

/// Every statement that writes to `table` waits until this transaction ends. Gives it with its backend.
async fn pause_at(
    pool: &sqlx::PgPool,
    table: &str,
) -> anyhow::Result<(sqlx::Transaction<'static, sqlx::Postgres>, i32)> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "create function pause_here() returns trigger language plpgsql as $$ begin \
         perform pg_advisory_xact_lock(600600); return null; end $$; \
         create trigger pause_here after insert or update on {table} for each statement execute function pause_here()"
    )))
    .execute(pool)
    .await?;
    let mut held = pool.begin().await?;
    sqlx::query("select pg_advisory_xact_lock(600600)")
        .execute(&mut *held)
        .await?;
    let backend = backend_of(&mut held).await?;
    Ok((held, backend))
}

async fn backend_of(c: &mut PgConnection) -> anyhow::Result<i32> {
    Ok(sqlx::query_scalar("select pg_backend_pid()").fetch_one(c).await?)
}

/// The backend that waits for a lock of the backend `holder`, the kind of that lock and the statement that waits. An
/// error if `task` ends without waiting.
async fn waiter<T>(
    pool: &sqlx::PgPool,
    holder: i32,
    task: &tokio::task::JoinHandle<T>,
) -> anyhow::Result<(i32, String, String)> {
    for _ in 0..600 {
        let waiting = sqlx::query_as(
            "select pid, wait_event, query from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)) limit 1",
        )
        .bind(holder)
        .fetch_optional(pool)
        .await?;
        if let Some(waiting) = waiting {
            return Ok(waiting);
        }
        anyhow::ensure!(!task.is_finished(), "it ended and never waited for {holder}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::bail!("nothing ever waited for {holder}")
}

/// A check in the background of every genome file against the release of a day, with the record at the variant of A.
fn check_beside(
    e: &Env,
    day: u32,
) -> anyhow::Result<tokio::task::JoinHandle<ownhealth_core::Result<clinvar::DiffReport>>> {
    let date = format!("202610{day:02}");
    let rows = one_row(ONE, PLP);
    let release = write_release(e.dir.path(), &format!("{date}.vcf"), &date, &rows, false)?;
    let (pool, blobs) = (e.db.pool.clone(), e.blobs.clone());
    Ok(tokio::spawn(async move {
        clinvar::diff_release(&pool, &blobs, &release).await
    }))
}

/// A check compares the chip of a child and is about to store its alerts. The child gets a genome file with the same
/// change, and a second check takes that one first. It waits for the first check before it holds a row of the person, then
/// reads its alerts: there is one for each reader, and it names the genome file (#600).
#[tokio::test]
async fn two_comparisons_make_one_alert() -> R {
    let e = env().await?;
    live_on(&e, World::default(), &[], &[Chip("LR-01", &["A"])]).await?;
    let (held, pause) = pause_at(&e.db.pool, "clinvar_alert").await?;
    let first = check_beside(&e, 1)?;
    let (first_check, ..) = waiter(&e.db.pool, pause, &first).await?;
    let mut c = e.conn().await?;
    add_file(&e, &mut c, "SECOND", json!([made_up("pgx", ONE, None)])).await?;
    let second = check_beside(&e, 1)?;
    let (second_check, lock, _) = waiter(&e.db.pool, first_check, &second).await?;
    assert_eq!(lock, "advisory", "the second check waits for its turn");
    let rows_held: i64 = sqlx::query_scalar(
        "select count(*) from pg_locks where pid = $1 and locktype = 'relation' and relation = 'profile'::regclass \
         and mode = 'RowShareLock'",
    )
    .bind(second_check)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(rows_held, 0, "and it holds no row of a person");
    held.commit().await?;
    first.await??;
    second.await??;
    let one = |minor| ("2026-10-01".to_string(), minor, "open".to_string());
    assert_eq!(stored_alerts(&mut c).await?, [one(false), one(true)]);
    for years in [8, 30] {
        set_age(&mut c, e.profile("lucia"), years).await?;
        let now = read(&mut c, e.profile("lucia")).await?;
        assert_eq!(filed(&now), [("2026-10-01", 3, "open")], "{years} years");
    }
    Ok(())
}

/// The app starts while a check of the same person is about to store its alerts. The check of the flags at the start waits
/// for its turn, and changes no alert (#600).
#[tokio::test]
async fn the_check_at_start_waits_for_a_comparison() -> R {
    let e = env().await?;
    live_on(&e, World::default(), &["A"], &[]).await?;
    let (held, pause) = pause_at(&e.db.pool, "clinvar_alert").await?;
    let check = check_beside(&e, 1)?;
    let (check_backend, ..) = waiter(&e.db.pool, pause, &check).await?;
    let pool = e.db.pool.clone();
    let start = tokio::spawn(async move { ownhealth_genome::ingest::recheck_stored_flags(&pool).await });
    let (_, lock, _) = waiter(&e.db.pool, check_backend, &start).await?;
    assert_eq!(lock, "advisory", "the start waits for its turn");
    held.commit().await?;
    check.await??;
    assert_eq!(start.await??, 0);
    let mut c = e.conn().await?;
    let one = |minor| ("2026-10-01".to_string(), minor, "open".to_string());
    assert_eq!(stored_alerts(&mut c).await?, [one(false), one(true)]);
    Ok(())
}

/// While a genome file is compared, the household goes on: a new file comes in, and an alert of an earlier release is
/// dismissed. Neither waits for the check, and the alert stays dismissed (#600).
#[tokio::test]
async fn an_upload_and_a_decision_do_not_wait_for_a_comparison() -> R {
    let e = env().await?;
    live_on(&e, World::default(), &["A"], &[Grown, Release(ONE, PLP)]).await?;
    let (held, pause) = pause_at(&e.db.pool, "clinvar_carried").await?;
    let check = check_beside(&e, 2)?;
    waiter(&e.db.pool, pause, &check).await?;
    let mut c = e.conn().await?;
    // a statement that would wait for the check ends with an error
    sqlx::query("set lock_timeout = '5s'").execute(&mut *c).await?;
    add_file(&e, &mut c, "SECOND", json!([made_up("pgx", ONE, None)])).await?;
    let alert: Uuid =
        sqlx::query_scalar("select r.id from review_item r join clinvar_alert a on a.item_id = r.id and not a.minor")
            .fetch_one(&mut *c)
            .await?;
    ownhealth_core::review::dismiss(&mut c, alert, e.fam.user("alex"), None).await?;
    assert!(!check.is_finished(), "the check is still there");
    held.commit().await?;
    check.await??;
    sqlx::query("reset lock_timeout").execute(&mut *c).await?;
    let now = read(&mut c, e.profile("lucia")).await?;
    assert_eq!(filed(&now), [("2026-10-01", 1, "dismissed")]);
    Ok(())
}

/// A genome file with the change of a chip is compared, and the guardians dismiss the chip's alert at the same time. If
/// they come first, the check waits for them and leaves their closed alert with the chip. If the check comes first, they
/// dismiss the alert that names the genome file. The person's alert names the genome file both times and stays open
/// (#600).
#[tokio::test]
async fn an_alert_decided_beside_a_comparison_stays_decided() -> R {
    for decision_first in [true, false] {
        let e = env().await?;
        let steps = [Chip("LR-01", &["A"]), Release(ONE, PLP), File("SECOND", &["A"])];
        live_on(&e, World::default(), &[], &steps).await?;
        let mut c = e.conn().await?;
        let alert: Uuid =
            sqlx::query_scalar("select r.id from review_item r join clinvar_alert a on a.item_id = r.id and a.minor")
                .fetch_one(&mut *c)
                .await?;
        let user = e.fam.user("alex");
        if decision_first {
            let mut decision = e.db.pool.begin().await?;
            ownhealth_core::review::dismiss(&mut decision, alert, user, None).await?;
            let holder = backend_of(&mut decision).await?;
            let check = check_beside(&e, 1)?;
            waiter(&e.db.pool, holder, &check).await?;
            decision.commit().await?;
            check.await??;
        } else {
            let (held, pause) = pause_at(&e.db.pool, "review_item").await?;
            let check = check_beside(&e, 1)?;
            let (check_backend, ..) = waiter(&e.db.pool, pause, &check).await?;
            let pool = e.db.pool.clone();
            let decision = tokio::spawn(async move {
                let mut c = pool.acquire().await?;
                ownhealth_core::review::dismiss(&mut c, alert, user, None).await
            });
            waiter(&e.db.pool, check_backend, &decision).await?;
            held.commit().await?;
            check.await??;
            decision.await??;
        }
        let file = if decision_first { 2 } else { 3 };
        let guardians = read(&mut c, e.profile("lucia")).await?;
        assert_eq!(
            filed(&guardians),
            [("2026-10-01", file, "dismissed")],
            "decision first {decision_first}"
        );
        assert_eq!(guardians.alerts[0]["unconfirmed"], decision_first, "{guardians:?}");
        set_age(&mut c, e.profile("lucia"), 30).await?;
        let person = read(&mut c, e.profile("lucia")).await?;
        assert_eq!(
            filed(&person),
            [("2026-10-01", 3, "open")],
            "decision first {decision_first}"
        );
    }
    Ok(())
}

/// A genome file is being retracted when a check wants to compare another one of the same person. The check waits at the
/// person, before it reads anything of them, and then sees the file as retracted (#600).
#[tokio::test]
async fn a_comparison_waits_for_a_retraction() -> R {
    let e = env().await?;
    let steps = [Chip("LR-01", &["A"]), Release(ONE, PLP), File("SECOND", &["A"])];
    live_on(&e, World::default(), &[], &steps).await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let chip = file_number(&mut c, lucia, 2).await?;
    let mut retraction = e.db.pool.begin().await?;
    ownhealth_genome::withdrawal::lock_person(&mut retraction, lucia).await?;
    retract_in(&mut retraction, chip).await?;
    let holder = backend_of(&mut retraction).await?;
    let check = check_beside(&e, 1)?;
    let (_, _, statement) = waiter(&e.db.pool, holder, &check).await?;
    assert!(statement.contains("from profile where id"), "it waits at: {statement}");
    retraction.commit().await?;
    check.await??;
    let guardians = read(&mut c, lucia).await?;
    assert_eq!(
        filed(&guardians),
        [("2026-10-01", 3, "open")],
        "one alert, of the file that stands"
    );
    Ok(())
}

/// The database takes one alert for a reader, record and release. If a second one ever came to it, the check would end
/// with an error and leave everything as it was (#600).
#[tokio::test]
async fn a_second_alert_of_a_reader_ends_the_comparison() -> R {
    let e = env().await?;
    live_on(&e, World::default(), &["A"], &[]).await?;
    let mut c = e.conn().await?;
    // an alert that the check cannot find, because it names no change
    sqlx::query(
        "with item as (insert into review_item (kind, household_id, profile_id, payload, ref_table) \
         values ('genome_reinterpretation', $1, $2, '{}', 'genome_event') returning id) \
         insert into clinvar_alert (item_id, profile_id, variation_id, release_to, minor) \
         select id, $2, 900040, '2026-10-01', true from item",
    )
    .bind(e.fam.household_id)
    .bind(e.profile("lucia"))
    .execute(&mut *c)
    .await?;
    let tables = [
        "genome_event",
        "review_item",
        "clinvar_alert",
        "clinvar_carried",
        "genome_dataset",
    ];
    let before = stored(&mut c, &tables).await?;
    let failed = compare(&e, 1, &one_row(ONE, PLP)).await;
    let error = failed.err().map(|error| format!("{error:?}")).unwrap_or_default();
    assert!(error.contains("clinvar_alert_one"), "{error}");
    assert_eq!(stored(&mut c, &tables).await?, before);
    Ok(())
}

/// The index of 1929 is the one the migration writes, also over an index of the same name with another definition.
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
    let sql = include_str!("../../../../migrations/1929_clinvar_finding_baseline.sql");
    let of_the_index = |part: &&str| part.contains("create index genome_finding_variants");
    let own: Vec<&str> = sql.split("\n\n").filter(of_the_index).collect();
    assert_eq!(own.len(), 1, "the part of the migration that makes the index");
    sqlx::raw_sql(own[0]).execute(&mut *c).await?;
    let again: String = sqlx::query_scalar(shown).fetch_one(&mut *c).await?;
    assert_eq!(again, first, "the index after the migration");
    Ok(())
}

/// For a while the household's rule says that a child is of age. A release tells them of more stars, without an alert,
/// because the file has the same class of a finding that is kept back. Then the rule says that they are a minor. The
/// guardians have an alert of that release, of the finding that shows, and it is news for the person: the line that the
/// person has gets the alert. No second line comes beside it, and each reader has one alert (#600).
#[tokio::test]
async fn the_line_that_the_person_has_gets_the_alert_of_the_guardians() -> R {
    let e = env().await?;
    let steps = [Majority(1), Reviewed(&[(ONE, PLP)], EXPERT)];
    let before = live_on(&e, World::default(), &["A", "H"], &steps).await?;
    assert_eq!(
        in_short(&before[1]),
        short(&[("2026-10-01", "stars_changed", false)]),
        "the person has the line, without an alert"
    );
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let own: Uuid = sqlx::query_scalar("select event_id from genome_event_reader where not minor")
        .fetch_one(&mut *c)
        .await?;
    set_majority(&e, &mut c, 18).await?;
    let guardians = read(&mut c, lucia).await?;
    assert_eq!(
        in_short(&guardians),
        short(&[("2026-10-01", UP, true)]),
        "the guardians"
    );
    let lines: Vec<(Uuid, bool)> = sqlx::query_as(
        "select e.id, e.alerted from genome_event e join genome_event_reader m on m.event_id = e.id \
         where m.minor is not true",
    )
    .fetch_all(&mut *c)
    .await?;
    let alerts: Vec<Uuid> = sqlx::query_scalar(
        "select r.ref_id from clinvar_alert a join review_item r on r.id = a.item_id where not a.minor",
    )
    .fetch_all(&mut *c)
    .await?;
    assert_eq!(
        (lines, alerts),
        (vec![(own, true)], vec![own]),
        "the line of the person and their alert"
    );
    let one = |minor| ("2026-10-01".to_string(), minor, "open".to_string());
    assert_eq!(stored_alerts(&mut c).await?, [one(false), one(true)]);
    set_age(&mut c, lucia, 30).await?;
    let person = read(&mut c, lucia).await?;
    assert_eq!(
        in_short(&person),
        short(&[("2026-10-01", "stars_changed", true)]),
        "of age"
    );
    assert_eq!(days(&person), [("2026-10-01", "open")], "of age");
    Ok(())
}

/// An alert on file: whether it is the guardians', its release, the genome file of its change, its state and whether it
/// counts.
type OnFile = (bool, String, i64, String, bool);

async fn alerts_on_file(c: &mut PgConnection) -> anyhow::Result<Vec<OnFile>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select a.minor, a.release_to, {FILE_OF_DATASET}, r.status, a.counts from clinvar_alert a \
         join review_item r on r.id = a.item_id join genome_event e on e.id = r.ref_id \
         order by a.minor desc, a.release_to, a.item_id"
    )))
    .fetch_all(c)
    .await?)
}

/// An open alert of the guardians (true) or of the person (false) that counts.
fn open_alert(guardians: bool, release: &str, file: i64) -> OnFile {
    (guardians, release.into(), file, "open".into(), true)
}

/// What a reader has of each alert: its release, its genome file and its state.
fn files(read: &Read) -> Vec<(&str, i64, &str)> {
    let with_file = |(a, (to, status)): (&Value, (_, _))| (to, a["file"].as_i64().unwrap_or_default(), status);
    read.alerts.iter().zip(days(read)).map(with_file).collect()
}

/// Two genome files of a child tell the same upgrade, each of a finding of its own, A and M. The second one alone tells
/// the downgrade before it.
const TWO_RESULTS: [Step; 3] = [File("SECOND", &["M"]), Release(ONE, BLB), Release(ONE, PLP)];

/// The finding that the guardians' alert is about is withdrawn: the alert names the other file in the same step. The
/// person's own alert stays where it is (#600).
#[tokio::test]
async fn a_withdrawal_hands_the_alert_over_at_once() -> R {
    the_second_file_has_the_alerts(&[Away("A")]).await
}

/// The same when the other finding was withdrawn and restored before (#600).
#[tokio::test]
async fn a_second_withdrawal_hands_the_alert_over_at_once() -> R {
    the_second_file_has_the_alerts(&[Away("M"), Back("M"), Away("A")]).await
}

async fn the_second_file_has_the_alerts(after: &[Step]) -> R {
    let e = env().await?;
    let read = live_on(&e, World::default(), &["A"], &[&TWO_RESULTS[..], after].concat()).await?;
    let now = read.last().map(files);
    let both = vec![("2026-10-01", 2, "open"), ("2026-10-02", 2, "open")];
    assert_eq!(now, Some(both), "the guardians");
    let stored = [
        open_alert(true, "2026-10-01", 2),
        open_alert(true, "2026-10-02", 2),
        open_alert(false, "2026-10-01", 2),
        open_alert(false, "2026-10-02", 1),
    ];
    assert_eq!(alerts_on_file(&mut *e.conn().await?).await?, stored, "on file");
    Ok(())
}

/// A person of age withdraws a finding that they have an alert about. The change leaves their list and the alert stays.
/// They can close it then, and it stays closed after a restore and a start of the app (#600).
#[tokio::test]
async fn a_person_of_age_can_close_the_alert_of_a_finding_they_withdrew() -> R {
    let steps = [Grown, Release(ONE, PLP), Away("A"), DismissShown, Back("A"), Start];
    let e = env().await?;
    let read = live_on(&e, World::default(), &["A"], &steps).await?;
    let [_, _, away, closed, rest @ ..] = &read[..] else {
        anyhow::bail!("{read:?}");
    };
    assert!(
        away.entries.is_empty() && closed.entries.is_empty(),
        "the list: {away:?}"
    );
    assert_eq!(files(away), [("2026-10-01", 1, "open")], "withdrawn");
    for later in std::iter::once(closed).chain(rest) {
        assert_eq!(files(later), [("2026-10-01", 1, "dismissed")]);
    }
    let guardians = open_alert(true, "2026-10-01", 1);
    let person = (false, "2026-10-01".to_string(), 1, "dismissed".to_string(), true);
    assert_eq!(
        alerts_on_file(&mut *e.conn().await?).await?,
        [guardians, person],
        "on file"
    );
    Ok(())
}

/// The finding of two genome files is withdrawn, and the first file is retracted, which closes the alert of the
/// guardians. The restore opens it for the second file in the same step (#600).
#[tokio::test]
async fn a_restore_opens_the_alert_of_the_other_file_at_once() -> R {
    let e = env().await?;
    let steps = [
        File("SECOND", &["A"]),
        Release(ONE, PLP),
        Away("A"),
        Retract(1),
        Back("A"),
    ];
    let read = live_on(&e, World::default(), &["A"], &steps).await?;
    let now = read.last().map(files);
    assert_eq!(now, Some(vec![("2026-10-01", 2, "open")]), "the guardians");
    let stored = [open_alert(true, "2026-10-01", 2), open_alert(false, "2026-10-01", 2)];
    assert_eq!(alerts_on_file(&mut *e.conn().await?).await?, stored, "on file");
    Ok(())
}

/// A chip and a genome file tell the same change. While the finding of the genome file is withdrawn, the alert says that
/// a chip has it. The restore makes it the confirmed one in the same step, and it stays so when the guardians dismiss it
/// (#600).
#[tokio::test]
async fn a_restore_confirms_the_alert_of_a_chip_at_once() -> R {
    let steps = [
        Chip("SECOND", &["M"]),
        Release(ONE, BLB),
        Release(ONE, PLP),
        Away("A"),
        Back("A"),
        DismissShown,
        Start,
    ];
    let of = |read: &Read| {
        let alert = read.alerts.iter().find(|a| a["to"] == "2026-10-02");
        alert.map(|a| (a["file"].clone(), a["unconfirmed"].clone(), a["status"].clone()))
    };
    let e = env().await?;
    let read = live_on(&e, World::default(), &["A"], &steps[..5]).await?;
    let confirmed = |status: &str| Some((json!(1), json!(false), json!(status)));
    assert_eq!(read.last().and_then(of), confirmed("open"), "restored");
    assert_eq!(read.last().map(|r| r.alerts.len()), Some(2), "restored");
    let stored = [
        open_alert(true, "2026-10-01", 2),
        open_alert(true, "2026-10-02", 1),
        open_alert(false, "2026-10-01", 2),
        open_alert(false, "2026-10-02", 1),
    ];
    assert_eq!(alerts_on_file(&mut *e.conn().await?).await?, stored, "on file");
    let read = live(&["A"], &steps).await?;
    let chip = Some((json!(2), json!(true), json!("open")));
    assert_eq!(read.get(3).and_then(of), chip, "withdrawn");
    for after in &read[5..] {
        assert_eq!(of(after), confirmed("dismissed"));
    }
    Ok(())
}

/// For a person with a second finding at the same variant that is kept back: a release that changes the stars of the
/// record. That is no alert for somebody of age, and one for guardians.
const STARS: Step = Reviewed(&[(ONE, PLP)], SINGLE);

/// Somebody of age counts as a minor again while the finding is withdrawn. The restore gives them the alert
/// that their guardians have, before the day they come of age (#600).
#[tokio::test]
async fn a_restore_gives_the_person_their_own_alert_before_they_come_of_age() -> R {
    let steps = [Grown, STARS, Away("A"), Child, Back("A")];
    let e = env().await?;
    let read = live_on(&e, World::default(), &["A", "H"], &steps).await?;
    let now = read.last().map(files);
    assert_eq!(now, Some(vec![("2026-10-01", 1, "open")]), "the guardians");
    let stored = [open_alert(true, "2026-10-01", 1), open_alert(false, "2026-10-01", 1)];
    assert_eq!(alerts_on_file(&mut *e.conn().await?).await?, stored, "on file");
    for of_age in [Grown, Majority(5)] {
        let read = live(&["A", "H"], &[&steps[..], &[of_age]].concat()).await?;
        let person = read.last();
        let told = short(&[("2026-10-01", "stars_changed", true)]);
        assert_eq!(person.map(in_short), Some(told), "{of_age:?}");
        assert_eq!(person.map(days), Some(vec![("2026-10-01", "open")]), "{of_age:?}");
    }
    Ok(())
}

/// The same with a withdrawal while they count as a minor again. The guardians no longer read the change then, so the
/// withdrawal gives the person no alert of it (#600).
#[tokio::test]
async fn a_withdrawal_gives_the_person_no_alert_of_what_it_hides() -> R {
    let steps = [Grown, STARS, Child, Away("A")];
    let e = env().await?;
    let read = live_on(&e, World::default(), &["A", "H"], &steps).await?;
    assert_eq!(read.last().map(|r| r.alerts.len()), Some(0), "the guardians");
    let stored = [open_alert(true, "2026-10-01", 1)];
    assert_eq!(alerts_on_file(&mut *e.conn().await?).await?, stored, "on file");
    let read = live(&["A", "H"], &[&steps[..], &[Grown]].concat()).await?;
    let person = read.last();
    let told = short(&[("2026-10-01", "stars_changed", false)]);
    assert_eq!(person.map(in_short), Some(told));
    assert_eq!(person.map(|p| p.alerts.len()), Some(0));
    Ok(())
}

/// A finding is restored without what follows from it, as an earlier build did it: the person's own alert is missing.
/// While they are a minor, the next start of the app gives it to them. A second start adds none (#600).
#[tokio::test]
async fn a_start_gives_a_minor_the_alert_that_a_restore_left_out() -> R {
    let e = env().await?;
    let steps = [Grown, STARS, Away("A"), Child];
    live_on(&e, World::default(), &["A", "H"], &steps).await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let done = sqlx::query(
        "update genome_finding_withdrawal set restored_at = clock_timestamp() where profile_id = $1 \
         and restored_at is null",
    )
    .bind(lucia)
    .execute(&mut *c)
    .await?;
    assert_eq!(done.rows_affected(), 1, "the restore");
    let (guardians, person) = (open_alert(true, "2026-10-01", 1), open_alert(false, "2026-10-01", 1));
    assert_eq!(
        alerts_on_file(&mut c).await?,
        std::slice::from_ref(&guardians),
        "before a start"
    );
    let both = [guardians, person];
    for start in 1..=2 {
        ownhealth_genome::ingest::recheck_stored_flags(&e.db.pool).await?;
        assert_eq!(alerts_on_file(&mut c).await?, both, "after start {start}");
    }
    set_age(&mut c, lucia, 30).await?;
    let person = read(&mut c, lucia).await?;
    assert_eq!(in_short(&person), short(&[("2026-10-01", "stars_changed", true)]));
    assert_eq!(days(&person), [("2026-10-01", "open")]);
    Ok(())
}

/// The finding of the first file waits while two other files tell an upgrade and a downgrade. One of these is retracted
/// during a withdrawal, and the restore brings the alerts to the last one. The first file then tells the same downgrade
/// in the next release. The guardians have its alert already, so the change is in the list without one (#600).
#[tokio::test]
async fn a_restore_keeps_the_next_release_from_telling_a_change_again() -> R {
    let steps = [
        File("SECOND", &["A"]),
        File("THIRD", &["A"]),
        Away("M"),
        Release(ONE, PLP),
        Release(ONE, BLB),
        Away("A"),
        Retract(2),
        Back("M"),
        Back("A"),
        Release(ONE, BLB),
    ];
    let e = env().await?;
    let read = live_on(&e, World::default(), &["M"], &steps).await?;
    let now = read.last();
    let alerts = vec![("2026-10-01", 3, "open"), ("2026-10-02", 3, "open")];
    assert_eq!(now.map(files), Some(alerts), "the guardians");
    let last = now.and_then(|r| r.entries.iter().find(|e| e["to"] == "2026-10-03"));
    let last = last.map(|e| (e["file"].clone(), e["kind"].clone(), e["alerted"].clone()));
    assert_eq!(last, Some((json!(1), json!(DOWN), json!(false))));
    let stored = [
        open_alert(true, "2026-10-01", 3),
        open_alert(true, "2026-10-02", 3),
        open_alert(false, "2026-10-01", 3),
        open_alert(false, "2026-10-02", 3),
        open_alert(false, "2026-10-03", 1),
    ];
    assert_eq!(alerts_on_file(&mut *e.conn().await?).await?, stored, "on file");
    Ok(())
}

/// Every insert or update on `genome_finding_withdrawal` waits before evaluating `clock_timestamp()` until this
/// transaction ends. Gives it with its backend.
async fn pause_before_withdrawal(
    pool: &sqlx::PgPool,
) -> anyhow::Result<(sqlx::Transaction<'static, sqlx::Postgres>, i32)> {
    sqlx::raw_sql(
        "create function pause_withdrawal() returns trigger language plpgsql as $$ begin \
         perform pg_advisory_xact_lock(704704); return null; end $$; \
         create trigger pause_withdrawal before insert or update on genome_finding_withdrawal \
         for each statement execute function pause_withdrawal()",
    )
    .execute(pool)
    .await?;
    let mut held = pool.begin().await?;
    sqlx::query("select pg_advisory_xact_lock(704704)")
        .execute(&mut *held)
        .await?;
    let backend = backend_of(&mut held).await?;
    Ok((held, backend))
}

/// A check in the background of every genome file against the release of a day, with `rows`.
fn check_beside_rows(
    e: &Env,
    day: u32,
    rows: &[Cv<'_>],
) -> anyhow::Result<tokio::task::JoinHandle<ownhealth_core::Result<clinvar::DiffReport>>> {
    let date = format!("202610{day:02}");
    let release = write_release(e.dir.path(), &format!("{date}.vcf"), &date, rows, false)?;
    let (pool, blobs) = (e.db.pool.clone(), e.blobs.clone());
    Ok(tokio::spawn(async move {
        clinvar::diff_release(&pool, &blobs, &release).await
    }))
}

/// A ClinVar check starts while a restore holds the person's lock, waits for it, and goes on after the restore is
/// saved. The check sees the finding as restored, tells the change at once, and makes one alert for each reader (#704).
#[tokio::test]
async fn a_check_that_waits_for_a_restore_tells_the_change_at_once() -> R {
    let e = env().await?;
    live_on(&e, World::default(), &["A"], &[Away("A")]).await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let (fact_id, open): (String, Uuid) = sqlx::query_as(
        "select fact_id, id from genome_finding_withdrawal where profile_id = $1 and restored_at is null",
    )
    .bind(lucia)
    .fetch_one(&mut *c)
    .await?;
    let (held, pause) = pause_before_withdrawal(&e.db.pool).await?;
    let pool = e.db.pool.clone();
    let restore = tokio::spawn(async move {
        let mut c = pool.acquire().await?;
        ownhealth_genome::withdrawal::restore(&mut c, lucia, &fact_id, open, None).await
    });
    let (restore_backend, ..) = waiter(&e.db.pool, pause, &restore).await?;
    let check = check_beside(&e, 1)?;
    let (_, _, statement) = waiter(&e.db.pool, restore_backend, &check).await?;
    assert!(statement.contains("from profile where id"), "it waits at: {statement}");
    held.commit().await?;
    restore.await??;
    let done = check.await??;
    assert_eq!(done.datasets.len(), 1, "{done:?}");
    assert_eq!(
        (done.datasets[0].events, done.datasets[0].alerts),
        (1, 1),
        "this check tells the change: {done:?}"
    );
    let guardians = read(&mut c, lucia).await?;
    assert_eq!(files(&guardians), [("2026-10-01", 1, "open")], "the guardians");
    let stored = [open_alert(true, "2026-10-01", 1), open_alert(false, "2026-10-01", 1)];
    assert_eq!(alerts_on_file(&mut c).await?, stored, "on file");
    Ok(())
}

/// Another genome file already has the alert for a release. A second file's finding is restored while a check for that
/// release waits for the person's lock. Seeing the restore at once, the check records the change under that release
/// instead of a later one, so no second alert is raised (#704).
#[tokio::test]
async fn a_check_that_waits_for_a_restore_makes_no_second_alert() -> R {
    let e = env().await?;
    let steps = [
        Grown,
        Release(ONE, PLP),
        Release(ONE, BLB),
        File("SECOND", &["M"]),
        Away("M"),
    ];
    live_on(&e, World::default(), &["A"], &steps).await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    // A check takes the files by the time of their import. This one comes first, so it is the one that waits: a file after
    // it starts its own transaction when the restore is saved already.
    let moved = sqlx::query(
        "update genome_dataset set imported_at = (select min(imported_at) from genome_dataset) - interval '1 day' \
         where id = (select id from genome_dataset where profile_id = $1 order by imported_at desc, id desc limit 1)",
    )
    .bind(lucia)
    .execute(&mut *c)
    .await?;
    assert_eq!(moved.rows_affected(), 1);
    let (fact_id, open): (String, Uuid) = sqlx::query_as(
        "select fact_id, id from genome_finding_withdrawal where profile_id = $1 and restored_at is null",
    )
    .bind(lucia)
    .fetch_one(&mut *c)
    .await?;
    let (held, pause) = pause_before_withdrawal(&e.db.pool).await?;
    let pool = e.db.pool.clone();
    let restore = tokio::spawn(async move {
        let mut c = pool.acquire().await?;
        ownhealth_genome::withdrawal::restore(&mut c, lucia, &fact_id, open, None).await
    });
    let (restore_backend, ..) = waiter(&e.db.pool, pause, &restore).await?;
    let check = check_beside_rows(&e, 2, &one_row(ONE, BLB))?;
    let (_, _, statement) = waiter(&e.db.pool, restore_backend, &check).await?;
    assert!(statement.contains("from profile where id"), "it waits at: {statement}");
    held.commit().await?;
    restore.await??;
    check.await??;
    compare(&e, 3, &one_row(ONE, BLB)).await?;
    let person = read(&mut c, lucia).await?;
    assert_eq!(
        files(&person),
        [("2026-10-01", 2, "open"), ("2026-10-02", 2, "open")],
        "no second alert for the same change"
    );
    Ok(())
}

/// A finding whose earlier file holds the guardians' alert is restored while a check for a newer release waits on the
/// person's lock. After the wait, `guardians_know` sees the restored alert and the waiting file raises no second alert
/// for the guardians (#704).
#[tokio::test]
async fn a_check_that_waits_for_a_restore_sees_what_the_guardians_know() -> R {
    let e = env().await?;
    let steps = [
        File("SECOND", &["A"]),
        Away("M"),
        Release(ONE, PLP),
        Release(ONE, BLB),
        Away("A"),
        Back("M"),
    ];
    live_on(&e, World::default(), &["M"], &steps).await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let (fact_id, open): (String, Uuid) = sqlx::query_as(
        "select fact_id, id from genome_finding_withdrawal where profile_id = $1 and restored_at is null",
    )
    .bind(lucia)
    .fetch_one(&mut *c)
    .await?;
    let (held, pause) = pause_before_withdrawal(&e.db.pool).await?;
    let pool = e.db.pool.clone();
    let restore = tokio::spawn(async move {
        let mut c = pool.acquire().await?;
        ownhealth_genome::withdrawal::restore(&mut c, lucia, &fact_id, open, None).await
    });
    let (restore_backend, ..) = waiter(&e.db.pool, pause, &restore).await?;
    let check = check_beside_rows(&e, 3, &one_row(ONE, BLB))?;
    let (_, _, statement) = waiter(&e.db.pool, restore_backend, &check).await?;
    assert!(statement.contains("from profile where id"), "it waits at: {statement}");
    held.commit().await?;
    restore.await??;
    check.await??;
    let guardians = read(&mut c, lucia).await?;
    assert_eq!(
        files(&guardians),
        [("2026-10-01", 2, "open"), ("2026-10-02", 2, "open")],
        "the guardians already have the downgrade"
    );
    let last = guardians.entries.iter().find(|entry| entry["to"] == "2026-10-03");
    let last = last.map(|entry| (entry["file"].clone(), entry["kind"].clone(), entry["alerted"].clone()));
    assert_eq!(last, Some((json!(1), json!(DOWN), json!(false))));
    Ok(())
}

/// A ClinVar check starts while a person of age withdraws a finding, waits for the person's lock, and goes on after the
/// withdrawal is saved. It sees the finding as withdrawn and makes no event or alert about it (#704).
#[tokio::test]
async fn a_check_that_waits_for_a_withdrawal_makes_no_alert_of_age() -> R {
    let e = env().await?;
    live_on(&e, World::default(), &["A"], &[Grown]).await?;
    let mut c = e.conn().await?;
    let lucia = e.profile("lucia");
    let fact_id: String =
        sqlx::query_scalar("select fact_id from genome_finding where profile_id = $1 and status = 'current'")
            .bind(lucia)
            .fetch_one(&mut *c)
            .await?;
    let (held, pause) = pause_before_withdrawal(&e.db.pool).await?;
    let pool = e.db.pool.clone();
    let withdraw = tokio::spawn(async move {
        let mut c = pool.acquire().await?;
        ownhealth_genome::withdrawal::withdraw(&mut c, lucia, &fact_id, "a lab artefact", None).await
    });
    let (withdraw_backend, ..) = waiter(&e.db.pool, pause, &withdraw).await?;
    let check = check_beside(&e, 1)?;
    let (_, _, statement) = waiter(&e.db.pool, withdraw_backend, &check).await?;
    assert!(statement.contains("from profile where id"), "it waits at: {statement}");
    held.commit().await?;
    withdraw.await??;
    let done = check.await??;
    assert_eq!(done.datasets.len(), 1, "{done:?}");
    assert_eq!(
        (done.datasets[0].events, done.datasets[0].alerts),
        (0, 0),
        "withdrawn before the check ran: {done:?}"
    );
    let person = read(&mut c, lucia).await?;
    assert!(
        person.entries.is_empty() && person.alerts.is_empty(),
        "no event or alert: {person:?}"
    );
    assert!(alerts_on_file(&mut c).await?.is_empty(), "no alert stored");
    Ok(())
}

/// An older app stored `clinvar_carried` without a place and without `clinvar_finding_state` (`OldApp { places: false }`).
/// On a genome without a calls VCF:
/// - a record at the kept-back finding's variant before the upgrade does not hide an upgrade at the shown finding's
///   variant after it: the guardian sees the same with and without B, in both variant orders;
/// - when a P/LP finding's record stays at variant 1 in both releases, there is no false change;
/// - for an adult, the comparison still uses the stored siteless row and matches a run without the upgrade (#601).
#[tokio::test]
async fn a_siteless_carried_row_does_not_hide_a_change_of_a_finding_that_shows() -> R {
    for swapped in [false, true] {
        let w = World {
            swapped,
            ..World::default()
        };
        let moved = [Release(TWO, PLP), OldApp { places: false }, Release(ONE, PLP)];
        let with = live_in(w, &["A", "B"], &moved).await?;
        let alone = live_in(w, &["A"], &moved).await?;
        assert_eq!(with[1], alone[1], "swapped {swapped}, after upgrade");
        assert_eq!(with[2], alone[2], "swapped {swapped}, with and without B");
        assert_eq!(
            in_short(&with[2]),
            short(&[("2026-10-02", UP, true)]),
            "swapped {swapped}"
        );

        let stays = [Release(ONE, PLP), OldApp { places: false }, Release(ONE, PLP)];
        let with = live_in(w, &["M", "B"], &stays).await?;
        let alone = live_in(w, &["M"], &stays).await?;
        assert_eq!(with[2], alone[2], "swapped {swapped}, stays at variant 1");
        assert!(
            with[2].entries.is_empty() && with[2].alerts.is_empty(),
            "swapped {swapped}, no false change: {:?}",
            with[2]
        );

        for first in [TWO, ONE] {
            let upgraded = live_in(
                w,
                &["A", "B"],
                &[Grown, Release(first, PLP), OldApp { places: false }, Release(ONE, PLP)],
            )
            .await?
            .pop();
            let plain = live_in(w, &["A", "B"], &[Grown, Release(first, PLP), Release(ONE, PLP)])
                .await?
                .pop();
            let expected = if first == ONE {
                short(&[("2026-10-01", UP, true)])
            } else {
                Vec::new()
            };
            assert_eq!(upgraded, plain, "adult, swapped {swapped}, first {first:?}");
            assert_eq!(
                upgraded.as_ref().map(in_short),
                Some(expected),
                "adult, swapped {swapped}, first {first:?}"
            );
        }
    }
    Ok(())
}
