//! A finding with a normal label and a normal gene that cites a site in a withheld gene too (#555). With the
//! gate closed, every reader hides it like a finding its file calls sensitive; with the gate open, it shows.
//! All data is made up.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use ownhealth_api::ApiError;
use ownhealth_api::routes::auth::Fail;
use ownhealth_api::routes::genome;
use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, set_genome_switches};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::couple::{join, load_person};
use ownhealth_genome::findings::pgx_for_drug_with;
use ownhealth_genome::{Gate, fact_id, pgx_for_drug, synthetic, withdrawal};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

type R = anyhow::Result<()>;

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    fam: Family,
}

async fn env() -> anyhow::Result<Env> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    drop(c);
    Ok(Env { db, _dir: dir, rt, fam })
}

impl Env {
    async fn seed(&self, slug: &str, facts: &Value) -> R {
        let mut c = self.db.pool.acquire().await?;
        synthetic::seed_genome(
            &mut c,
            &self.rt.blobs,
            self.fam.household_id,
            self.fam.profile(slug),
            facts,
            &[],
            "genome-facts.json",
            None,
        )
        .await?;
        Ok(())
    }

    fn person(&self, slug: &str) -> Principal {
        Principal::session(self.fam.user(slug), self.fam.household_id)
    }

    /// The Genome page as its owner reads it.
    async fn page(&self, slug: &str) -> anyhow::Result<Value> {
        genome::overview(&self.rt, &self.person(slug), slug, Some("E4"))
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))
    }

    async fn open_switch(&self, slug: &str) -> R {
        let mut c = self.db.pool.acquire().await?;
        set_genome_switches(&mut c, self.fam.profile(slug), Some(true), None).await?;
        Ok(())
    }
}

fn site(chrom: &str, pos: i64, reference: &str, alt: &str, rsid: &str) -> Value {
    json!({
        "chrom": chrom, "pos": pos, "ref": reference, "alt": alt, "rsid": rsid,
        "vrs_id": synthetic::vrs_id(chrom, pos, reference, alt),
        "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
    })
}

/// The open site of the drug-response finding.
fn cyp2c19() -> Value {
    site("chr10", 94_781_859, "G", "A", "rs4244285")
}

/// A site in a withheld gene.
fn apoe() -> Value {
    site("chr19", 44_908_684, "T", "C", "rs429358")
}

/// A genome with a trait finding and a drug-response finding. `mixed`: both have a normal label and cite an
/// open site and the APOE one. Else the file calls both sensitive, and they cite the APOE site alone.
fn genome_doc(sample: &str, fingerprint: char, mixed: bool) -> Value {
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!(sample);
    doc["subject"]["fingerprint"]["genotypes"] = json!(fingerprint.to_string().repeat(37));
    let level = if mixed { "normal" } else { "sensitive" };
    let variants = |open: Value| if mixed { json!([open, apoe()]) } else { json!([apoe()]) };
    let marker = json!({
        "id": trait_id(),
        "category": "monogenic_pathogenic",
        "gene": "MCM6",
        "variants": variants(site("chr2", 135_851_076, "G", "A", "rs4988235")),
        "value": {"trait": "synthetic marker", "call": "present"},
        "summary": "SYNTHETIC-TEXT about both sites.",
        "evidence": {"level": "E2", "native": "synthetic"},
        "confidence": {"level": "low", "basis": "synthetic"},
        "sensitivity": {"level": level},
    });
    if let Some(all) = doc["facts"].as_array_mut() {
        for f in all.iter_mut().filter(|f| f["gene"] == "CYP2C19") {
            f["variants"] = variants(cyp2c19());
            f["sensitivity"] = json!({"level": level});
        }
        all.push(marker);
    }
    doc
}

/// The id is keyed by the APOE variant, so both genomes may use it.
fn trait_id() -> String {
    fact_id(
        "monogenic_pathogenic",
        "MCM6",
        &synthetic::vrs_id("chr19", 44_908_684, "T", "C"),
    )
}

fn pgx_id() -> String {
    fact_id("pgx", "CYP2C19", "CYP2C19")
}

fn ids(page: &Value) -> Vec<&str> {
    page["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["id"].as_str())
        .collect()
}

fn grid_row<'a>(page: &'a Value, gene: &str) -> &'a Value {
    page["pgx_grid"]
        .as_array()
        .and_then(|g| g.iter().find(|r| r["gene"] == gene))
        .unwrap_or(&Value::Null)
}

fn names_neither(body: &Value) {
    let text = body.to_string();
    for hidden in [trait_id().as_str(), pgx_id().as_str(), "rs429358", "SYNTHETIC-TEXT"] {
        assert!(!text.contains(hidden), "{hidden} in {text}");
    }
}

/// The page of a genome whose findings cite a withheld site is the page of one whose file calls them
/// sensitive: the same findings, counts, locks, tiles and notes.
#[tokio::test]
async fn the_genome_page_hides_a_finding_that_cites_a_withheld_site() -> R {
    let e = env().await?;
    e.seed("alex", &genome_doc("SF-01", '1', true)).await?;
    e.seed("sam", &genome_doc("SF-02", '2', false)).await?;
    let (mixed, labelled) = (e.page("alex").await?, e.page("sam").await?);
    names_neither(&mixed);
    assert_eq!(ids(&mixed), ids(&labelled));
    assert_eq!(mixed["withheld"], json!({"sensitive": 2, "minor_rule": 0}));
    for part in [
        "withheld",
        "locked",
        "tiles",
        "not_assessed",
        "limitations",
        "limitation_codes",
    ] {
        assert_eq!(mixed[part], labelled[part], "{part}");
    }

    e.open_switch("alex").await?;
    let open = e.page("alex").await?;
    for id in [trait_id(), pgx_id()] {
        assert!(ids(&open).contains(&id.as_str()), "{open}");
    }
    assert!(open.to_string().contains("rs429358"), "{open}");
    Ok(())
}

#[tokio::test]
async fn the_gene_grid_hides_a_call_that_cites_a_withheld_site() -> R {
    let e = env().await?;
    e.seed("alex", &genome_doc("SF-01", '1', true)).await?;
    e.seed("sam", &genome_doc("SF-02", '2', false)).await?;
    let (mixed, labelled) = (e.page("alex").await?, e.page("sam").await?);
    assert_eq!(grid_row(&mixed, "CYP2C19")["status"], "withheld", "{mixed}");
    assert_eq!(grid_row(&mixed, "CYP2C19"), grid_row(&labelled, "CYP2C19"));
    e.open_switch("alex").await?;
    assert_eq!(grid_row(&e.page("alex").await?, "CYP2C19")["status"], "found");
    Ok(())
}

/// A withheld finding cannot be named by its id, and a withdrawn one is counted, not listed.
#[tokio::test]
async fn the_withdrawal_routes_hide_a_finding_that_cites_a_withheld_site() -> R {
    let e = env().await?;
    e.seed("alex", &genome_doc("SF-01", '1', true)).await?;
    let alex = e.person("alex");
    let refused = genome::withdraw_finding(&e.rt, &alex, "alex", &trait_id(), "a made-up reason").await;
    let status = refused.err().map(|e| e.into_response().status());
    assert_eq!(status, Some(StatusCode::NOT_FOUND));
    {
        let mut c = e.db.pool.acquire().await?;
        withdrawal::withdraw(&mut c, e.fam.profile("alex"), &trait_id(), "a made-up reason", None).await?;
    }
    let listed = genome::withdrawn(&e.rt, &alex, "alex")
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert_eq!(listed, json!({"items": [], "withheld": 1}));
    e.open_switch("alex").await?;
    let listed = genome::withdrawn(&e.rt, &alex, "alex")
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert_eq!(listed["items"][0]["fact_id"], trait_id().as_str(), "{listed}");
    Ok(())
}

/// The drug check never quotes a sensitive call: its gene reads as not assessed, as in a genome that holds no
/// call for it, and never as a gene that was checked.
#[tokio::test]
async fn the_drug_check_has_no_result_for_a_call_that_cites_a_withheld_site() -> R {
    const CLOPIDOGREL: &str = "RxNorm:32968";
    let e = env().await?;
    e.seed("alex", &genome_doc("SF-01", '1', true)).await?;
    let mut without = genome_doc("SF-02", '2', true);
    if let Some(all) = without["facts"].as_array_mut() {
        all.retain(|f| f["gene"] != "CYP2C19");
    }
    e.seed("sam", &without).await?;
    let mut c = e.db.pool.acquire().await?;
    let mixed = pgx_for_drug(&mut c, e.fam.profile("alex"), CLOPIDOGREL, None).await?;
    let none = pgx_for_drug(&mut c, e.fam.profile("sam"), CLOPIDOGREL, None).await?;
    assert_eq!(mixed, none);
    assert_eq!(mixed.len(), 1, "{mixed:?}");
    assert_eq!(
        (&mixed[0]["gene"], &mixed[0]["status"]),
        (&json!("CYP2C19"), &json!("not_assessed"))
    );
    names_neither(&json!(mixed));
    Ok(())
}

/// The couple view names a gene only when neither side's finding in it is withheld.
#[tokio::test]
async fn the_couple_view_hides_a_carrier_finding_that_cites_a_withheld_site() -> R {
    let e = env().await?;
    let gjb2 = site("chr13", 20_189_546, "G", "A", "rs999000555");
    let brca2 = site("chr13", 32_340_300, "G", "A", "rs999000556");
    let mut doc = genome_doc("SF-01", '1', true);
    if let Some(all) = doc["facts"].as_array_mut() {
        all.push(json!({
            "id": fact_id("carrier", "GJB2", &synthetic::vrs_id("chr13", 20_189_546, "G", "A")),
            "category": "carrier",
            "gene": "GJB2",
            "variants": [gjb2, brca2],
            "condition": {"name": "Hearing loss", "inheritance": "AR"},
            "summary": "SYNTHETIC-TEXT about both sites.",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        }));
    }
    e.seed("alex", &doc).await?;
    e.seed("sam", &synthetic::sam_facts()).await?;
    let mut c = e.db.pool.acquire().await?;
    let a = load_person(&mut c, &e.rt.blobs, e.fam.profile("alex"), "Alex").await?;
    let b = load_person(&mut c, &e.rt.blobs, e.fam.profile("sam"), "Sam").await?;
    let (shut, open) = (Gate::new(false, false), Gate::new(true, false));
    let closed = join(&a, &b, &shut, &shut, "en")?;
    assert_eq!(closed.withheld, 1, "{:?}", closed.rows);
    assert!(!json!(closed.rows).to_string().contains("GJB2"), "{:?}", closed.rows);
    let opened = join(&a, &b, &open, &open, "en")?;
    assert_eq!(
        (opened.withheld, &opened.rows[0]["gene"]),
        (0, &json!("GJB2")),
        "{:?}",
        opened.rows
    );
    Ok(())
}

/// A child's finding with a normal label, outside the carrier category, over one copy of a variant in a gene
/// of the carrier panel says what a carrier finding would: it is withheld until the child is an adult, and
/// counted like any other finding the minor rule withholds. A drug-response finding in such a gene stays.
#[tokio::test]
async fn a_guardian_does_not_see_a_childs_carrier_state_under_another_category() -> R {
    let e = env().await?;
    let open = site("chr6", 26_092_913, "G", "A", "rs999000559");
    let id = fact_id(
        "monogenic_pathogenic",
        "HFE",
        open["vrs_id"].as_str().unwrap_or_default(),
    );
    let mut doc = genome_doc("SF-01", '1', true);
    doc["facts"] = json!([
        {
            "id": id,
            "category": "monogenic_pathogenic",
            "gene": "HFE",
            "variants": [open],
            "condition": {"name": "Made-up condition", "inheritance": "AR"},
            "summary": "SYNTHETIC-TEXT about one copy.",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        },
        {
            "id": fact_id("pgx", "DPYD", "DPYD"),
            "category": "pgx",
            "gene": "DPYD",
            "variants": [site("chr1", 97_450_058, "C", "T", "rs3918290")],
            "value": {"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"},
            "summary": "A made-up drug-response call.",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        },
    ]);
    e.seed("lucia", &doc).await?;
    let page = genome::overview(&e.rt, &e.person("alex"), "lucia", Some("E4"))
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    assert!(!page.to_string().contains("SYNTHETIC-TEXT"), "{page}");
    assert_eq!(page["withheld"], json!({"sensitive": 0, "minor_rule": 1}));
    assert_eq!(ids(&page), [fact_id("pgx", "DPYD", "DPYD")]);

    // the same findings of an adult show both
    let mut adults = genome_doc("SF-02", '2', true);
    adults["facts"] = doc["facts"].clone();
    e.seed("alex", &adults).await?;
    assert!(ids(&e.page("alex").await?).contains(&id.as_str()));
    Ok(())
}

/// Two findings of one gene, each with one copy of its own variant: the child may have no working copy, so the
/// one with a normal label shows, and says what is not known. The other one, which the file calls `carrier`,
/// stays withheld, and nothing on the page names it. Withdrawing it withholds the first one too.
#[tokio::test]
async fn a_guardian_sees_one_of_two_variants_with_a_note_that_names_no_other() -> R {
    let e = env().await?;
    let one = |category: &str, v: Value, text: &str| {
        json!({
            "id": fact_id(category, "HFE", v["vrs_id"].as_str().unwrap_or_default()),
            "category": category,
            "gene": "HFE",
            "variants": [v],
            "condition": {"name": "Made-up condition", "inheritance": "AR"},
            "summary": text,
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        })
    };
    let shown = one(
        "monogenic_pathogenic",
        site("chr6", 26_092_913, "G", "A", "rs999000559"),
        "SHOWN-TEXT",
    );
    let other = one(
        "carrier",
        site("chr6", 26_091_128, "C", "G", "rs999000560"),
        "OTHER-TEXT",
    );
    let (shown_id, other_id) = (
        shown["id"].as_str().unwrap_or_default().to_string(),
        other["id"].as_str().unwrap_or_default().to_string(),
    );
    let mut doc = genome_doc("SF-01", '1', true);
    doc["facts"] = json!([shown, other]);
    e.seed("lucia", &doc).await?;
    let read = || async {
        genome::overview(&e.rt, &e.person("alex"), "lucia", Some("E4"))
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))
    };
    let page = read().await?;
    assert_eq!(ids(&page), [shown_id.as_str()], "{page}");
    let note = &page["findings"][0]["phase_note"];
    assert_eq!(note["code"], "phase_unknown", "{page}");
    assert!(
        note["text"].as_str().is_some_and(|t| t.contains("not known whether")),
        "{note}"
    );
    for named in ["OTHER-TEXT", "26091128", "rs999000560", other_id.as_str()] {
        assert!(!page.to_string().contains(named), "{named}: {page}");
    }

    // a mistaken withdrawal of the other one withholds this one at once, and its restore undoes that
    let lucia = e.fam.profile("lucia");
    let mut c = e.db.pool.acquire().await?;
    let gone = withdrawal::withdraw(&mut c, lucia, &other_id, "a made-up reason", None).await?;
    assert_eq!(ids(&read().await?), Vec::<&str>::new());
    withdrawal::restore(&mut c, lucia, &other_id, withdrawal_id(&gone)?, None).await?;
    let page = read().await?;
    assert_eq!(ids(&page), [shown_id.as_str()], "{page}");
    assert_eq!(page["findings"][0]["phase_note"]["code"], "phase_unknown", "{page}");
    Ok(())
}

fn withdrawal_id(withdrawn: &Value) -> anyhow::Result<Uuid> {
    Ok(withdrawn["withdrawal_id"].as_str().unwrap_or_default().parse()?)
}

/// A restore opens nothing that another reason withholds: the partner is still withdrawn, is sensitive, or the
/// finding itself is sensitive or adult-onset.
#[tokio::test]
async fn a_restore_shows_no_finding_that_is_still_withheld() -> R {
    let e = env().await?;
    let lucia = e.fam.profile("lucia");
    let mut c = e.db.pool.acquire().await?;
    // two variants in each of four genes; the levels are those of the first and the second finding
    let genes = [
        ("HFE", "chr6", 26_092_913, 26_091_128, "normal", "normal"),
        ("CFTR", "chr7", 117_559_590, 117_587_806, "normal", "sensitive"),
        ("OCA2", "chr15", 27_985_172, 27_990_000, "sensitive", "normal"),
        ("DPYD", "chr1", 97_450_058, 97_573_863, "adult_onset", "normal"),
    ];
    let one = |gene: &str, chrom: &str, pos: i64, level: &str| {
        let v = site(chrom, pos, "G", "A", &format!("rs9990{pos}"));
        json!({
            "id": fact_id("monogenic_pathogenic", gene, v["vrs_id"].as_str().unwrap_or_default()),
            "category": "monogenic_pathogenic",
            "gene": gene,
            "variants": [v],
            "condition": {"name": "Made-up condition", "inheritance": "AR"},
            "summary": "SYNTHETIC-TEXT",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": level},
        })
    };
    let mut doc = genome_doc("SF-01", '1', true);
    let facts: Vec<Value> = genes
        .iter()
        .flat_map(|(gene, chrom, a, b, first, second)| [one(gene, chrom, *a, first), one(gene, chrom, *b, second)])
        .collect();
    let id = |i: usize| facts[i]["id"].as_str().unwrap_or_default().to_string();
    doc["facts"] = json!(facts);
    // the importer refuses a sensitive label outside the sensitive genes, so the levels are set as stored rows
    for f in doc["facts"].as_array_mut().into_iter().flatten() {
        f["sensitivity"]["level"] = json!("normal");
    }
    e.seed("lucia", &doc).await?;
    let mut tx = e.db.pool.begin().await?;
    sqlx::query("alter table genome_finding disable trigger genome_finding_lifecycle")
        .execute(&mut *tx)
        .await?;
    for f in &facts {
        let level = f["sensitivity"]["level"].as_str().unwrap_or_default();
        sqlx::query(
            "update genome_finding set fact = $2, sensitive = $3, adult_onset = $4, carrier = true \
             where fact_id = $1",
        )
        .bind(f["id"].as_str())
        .bind(f)
        .bind(level != "normal")
        .bind(level == "adult_onset")
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("alter table genome_finding enable trigger genome_finding_lifecycle")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let read = || async {
        genome::overview(&e.rt, &e.person("alex"), "lucia", Some("E4"))
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))
    };
    for second in [3, 5, 7] {
        let gone = withdrawal::withdraw(&mut c, lucia, &id(second), "a made-up reason", None).await?;
        withdrawal::restore(&mut c, lucia, &id(second), withdrawal_id(&gone)?, None).await?;
        let page = read().await?;
        assert!(!ids(&page).contains(&id(second - 1).as_str()), "{second}: {page}");
    }
    // HFE: both withdrawn, then one restored, and at last the other
    let first = withdrawal::withdraw(&mut c, lucia, &id(0), "a made-up reason", None).await?;
    let second = withdrawal::withdraw(&mut c, lucia, &id(1), "a made-up reason", None).await?;
    withdrawal::restore(&mut c, lucia, &id(0), withdrawal_id(&first)?, None).await?;
    let page = read().await?;
    assert!(!ids(&page).contains(&id(0).as_str()), "{page}");
    withdrawal::restore(&mut c, lucia, &id(1), withdrawal_id(&second)?, None).await?;
    let page = read().await?;
    assert!(
        ids(&page).contains(&id(0).as_str()) && ids(&page).contains(&id(1).as_str()),
        "{page}"
    );
    // outside a restore the flag cannot be lowered
    sqlx::query("update genome_finding set carrier = true")
        .execute(&mut *c)
        .await?;
    let e = sqlx::query("update genome_finding set carrier = false")
        .execute(&mut *c)
        .await;
    assert!(
        e.as_ref()
            .is_err_and(|e| e.to_string().contains("clinical rows are immutable")),
        "{e:?}"
    );
    Ok(())
}

/// Two variants of HFE in one copy each, in the findings [`pair_id`] 0 and 1. A child's guardians see both,
/// each because of the other.
fn pair_doc(sample: &str) -> Value {
    let one = |i: usize| {
        json!({
            "id": pair_id(i),
            "category": "monogenic_pathogenic",
            "gene": "HFE",
            "variants": [pair_site(i)],
            "condition": {"name": "Made-up condition", "inheritance": "AR"},
            "summary": "SYNTHETIC-TEXT",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        })
    };
    let mut doc = genome_doc(sample, '1', true);
    doc["facts"] = json!([one(0), one(1)]);
    doc
}

fn pair_site(i: usize) -> Value {
    let (pos, reference, alt) = [(26_092_913, "G", "A"), (26_091_128, "C", "G")][i];
    site("chr6", pos, reference, alt, &format!("rs99900056{i}"))
}

fn pair_id(i: usize) -> String {
    fact_id(
        "monogenic_pathogenic",
        "HFE",
        pair_site(i)["vrs_id"].as_str().unwrap_or_default(),
    )
}

impl Env {
    /// Import `doc` for the child on `conn`, as the import job does in its one transaction.
    async fn import(&self, conn: &mut PgConnection, doc: &Value) -> R {
        synthetic::seed_genome(
            conn,
            &self.rt.blobs,
            self.fam.household_id,
            self.fam.profile("lucia"),
            doc,
            &[],
            "genome-facts.json",
            None,
        )
        .await?;
        Ok(())
    }

    /// The child's page as a guardian reads it.
    async fn childs_page(&self) -> anyhow::Result<Value> {
        genome::overview(&self.rt, &self.person("alex"), "lucia", Some("E4"))
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))
    }

    /// The carrier flag of every stored copy of the finding, oldest import first.
    async fn carrier_flags(&self, fact_id: &str) -> anyhow::Result<Vec<bool>> {
        Ok(sqlx::query_scalar(
            "select f.carrier from genome_finding f join genome_dataset d on d.id = f.dataset_id \
             where f.fact_id = $1 order by d.sample_id",
        )
        .bind(fact_id)
        .fetch_all(&self.db.pool)
        .await?)
    }

    async fn open_withdrawals(&self) -> anyhow::Result<i64> {
        Ok(
            sqlx::query_scalar("select count(*) from genome_finding_withdrawal where restored_at is null")
                .fetch_one(&self.db.pool)
                .await?,
        )
    }
}

fn says_busy(e: &ApiError) -> bool {
    e.status == StatusCode::SERVICE_UNAVAILABLE && e.code == "busy"
}

/// A guardian withdraws a finding while a second file of the child is being imported. The answer is "busy" and
/// nothing is saved; the same request after the import hides the other finding in both files. A restore waits
/// for an import in the same way.
#[tokio::test]
async fn a_withdrawal_during_an_import_misses_no_imported_copy() -> R {
    let e = env().await?;
    let alex = e.person("alex");
    let (gone, other) = (pair_id(0), pair_id(1));
    e.seed("lucia", &pair_doc("SF-01")).await?;
    assert_eq!(ids(&e.childs_page().await?).len(), 2);

    let mut import = e.db.pool.begin().await?;
    e.import(&mut import, &pair_doc("SF-02")).await?;
    let first = genome::withdraw_finding(&e.rt, &alex, "lucia", &gone, "a made-up reason").await;
    let saved = e.open_withdrawals().await?;
    import.commit().await?;
    if first.is_err() {
        genome::withdraw_finding(&e.rt, &alex, "lucia", &gone, "a made-up reason")
            .await
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    }
    assert_eq!(
        e.carrier_flags(&other).await?,
        [true, true],
        "an imported copy stays visible"
    );
    let page = e.childs_page().await?;
    assert_eq!(ids(&page), Vec::<&str>::new(), "{page}");
    assert!(matches!(&first, Err(Fail::Api(e)) if says_busy(e)), "{first:?}");
    assert_eq!(saved, 0);

    let withdrawal: Uuid = sqlx::query_scalar("select id from genome_finding_withdrawal")
        .fetch_one(&e.db.pool)
        .await?;
    let lucia = e.fam.profile("lucia");
    let mut import = e.db.pool.begin().await?;
    e.import(&mut import, &pair_doc("SF-03")).await?;
    let mut c = e.db.pool.acquire().await?;
    let first = withdrawal::restore(&mut c, lucia, &gone, withdrawal, None).await;
    let still_open = e.open_withdrawals().await?;
    import.commit().await?;
    if first.is_err() {
        withdrawal::restore(&mut c, lucia, &gone, withdrawal, None).await?;
    }
    assert_eq!(e.carrier_flags(&other).await?, [false, false, false]);
    assert_eq!(ids(&e.childs_page().await?).len(), 2);
    assert!(
        first.map_err(ApiError::from).is_err_and(|e| says_busy(&e)),
        "the restore did not wait for the import"
    );
    assert_eq!(still_open, 1);
    Ok(())
}

/// The other order: the withdrawal is written and not yet committed when the import starts. The import waits for
/// it, then judges its findings without the withdrawn one.
#[tokio::test]
async fn an_import_during_a_withdrawal_reads_the_withdrawal() -> R {
    let e = env().await?;
    e.seed("lucia", &pair_doc("SF-01")).await?;
    let mut writer = e.db.pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    withdrawal::withdraw(
        &mut writer,
        e.fam.profile("lucia"),
        &pair_id(0),
        "a made-up reason",
        None,
    )
    .await?;
    let import = async {
        let mut tx = e.db.pool.begin().await?;
        e.import(&mut tx, &pair_doc("SF-02")).await?;
        tx.commit().await?;
        R::Ok(())
    };
    tokio::pin!(import);
    // poll the import until the database says that it waits for the withdrawal, or it ends without waiting
    let waited = loop {
        tokio::select! {
            done = &mut import => {
                done?;
                break false;
            }
            () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        let blocked: bool = sqlx::query_scalar(
            "select exists (select from pg_stat_activity where datname = current_database() \
             and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(holder)
        .fetch_one(&e.db.pool)
        .await?;
        if blocked {
            break true;
        }
    };
    writer.commit().await?;
    if waited {
        import.await?;
    }
    assert_eq!(
        e.carrier_flags(&pair_id(1)).await?,
        [true, true],
        "the imported copy stays visible"
    );
    let page = e.childs_page().await?;
    assert_eq!(ids(&page), Vec::<&str>::new(), "{page}");
    assert!(waited, "the import did not wait for the withdrawal");
    Ok(())
}

/// The withdrawal judges the rows committed since its transaction began, not a snapshot from before.
#[tokio::test]
async fn a_withdrawal_sees_an_import_that_committed_after_its_transaction_began() -> R {
    let e = env().await?;
    e.seed("lucia", &pair_doc("SF-01")).await?;
    let mut tx = e.db.pool.begin().await?;
    let before: i64 = sqlx::query_scalar("select count(*) from genome_finding")
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(before, 2);
    e.seed("lucia", &pair_doc("SF-02")).await?;
    withdrawal::withdraw(&mut tx, e.fam.profile("lucia"), &pair_id(0), "a made-up reason", None).await?;
    tx.commit().await?;
    assert_eq!(e.carrier_flags(&pair_id(1)).await?, [true, true]);
    // the app's own connections start every transaction in that mode
    let own = Runtime::new(e.db.settings(e._dir.path())?)?;
    let level: String = sqlx::query_scalar("show transaction_isolation")
        .fetch_one(&own.pool)
        .await?;
    assert_eq!(level, "read committed");
    Ok(())
}

/// A ClinVar comparison copies the flag of a finding to the event it writes. A withdrawal waits for it as for an
/// import, so the event of the other finding is withheld too, and a restore opens only that one again.
#[tokio::test]
async fn a_withdrawal_during_a_clinvar_comparison_withholds_the_new_event() -> R {
    let e = env().await?;
    let lucia = e.fam.profile("lucia");
    e.seed("lucia", &pair_doc("SF-01")).await?;
    let (dataset, document): (Uuid, Option<Uuid>) =
        sqlx::query_as("select id, document_id from genome_dataset where profile_id = $1")
            .bind(lucia)
            .fetch_one(&e.db.pool)
            .await?;
    let mut comparison = e.db.pool.begin().await?;
    let held = ownhealth_core::review_locks::lock_clinvar_dataset(&mut comparison, dataset, lucia, document).await?;
    assert!(held.is_some());
    // the event of the other finding as the comparison writes it, and one that names no finding
    for (variation, named, carrier) in [(999_001_i64, Some(pair_id(1)), false), (999_002, None, true)] {
        sqlx::query(
            "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
             carrier, old, new, release_from, release_to, alerted, fact_id) values ($1, $2, $3, \
             'significance_changed', 'HFE', false, false, $5, '{}', '{\"class\": \"plp\", \"stars\": 2}', \
             '2026-10-05', '2026-10-12', false, $4)",
        )
        .bind(lucia)
        .bind(dataset)
        .bind(variation)
        .bind(named)
        .bind(carrier)
        .execute(&mut *comparison)
        .await?;
    }
    let mut c = e.db.pool.acquire().await?;
    let first = withdrawal::withdraw(&mut c, lucia, &pair_id(0), "a made-up reason", None).await;
    comparison.commit().await?;
    let waited = first.is_err();
    let withdrawn = match first {
        Ok(done) => done,
        Err(_) => withdrawal::withdraw(&mut c, lucia, &pair_id(0), "a made-up reason", None).await?,
    };
    let flags = || async {
        sqlx::query_scalar::<_, bool>("select carrier from genome_event order by variation_id")
            .fetch_all(&e.db.pool)
            .await
    };
    assert_eq!(flags().await?, [true, true], "the new event stays visible");
    assert!(waited, "the withdrawal did not wait for the comparison");
    withdrawal::restore(&mut c, lucia, &pair_id(0), withdrawal_id(&withdrawn)?, None).await?;
    assert_eq!(flags().await?, [false, true]);
    Ok(())
}

/// An adult sees both findings, and the same note on each.
#[tokio::test]
async fn an_adult_reads_the_note_on_two_variants_too() -> R {
    let e = env().await?;
    e.seed("alex", &pair_doc("SF-01")).await?;
    let page = e.page("alex").await?;
    assert_eq!(ids(&page).len(), 2, "{page}");
    for f in page["findings"].as_array().into_iter().flatten() {
        assert_eq!(f["phase_note"]["code"], "phase_unknown", "{f}");
    }
    Ok(())
}

/// The drug check of a child has no result for a call that tells a carrier state, as if the file held none. The
/// same call of an adult, and a child's call that only guides drugs, are results.
#[tokio::test]
async fn the_drug_check_has_no_result_for_a_childs_carrier_state() -> R {
    let e = env().await?;
    let call = |gene: &str, sites: &[Value]| {
        json!({
            "id": fact_id("pgx", gene, gene),
            "category": "pgx",
            "gene": gene,
            "variants": sites,
            "value": {"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"},
            "summary": "SYNTHETIC-TEXT",
            "evidence": {"level": "E1", "native": "synthetic"},
            "confidence": {"level": "high", "basis": "synthetic"},
            "sensitivity": {"level": "normal"},
        })
    };
    let cftr = site("chr7", 117_559_590, "G", "A", "rs999000571");
    let dpyd = site("chr1", 97_450_058, "C", "T", "rs3918290");
    let mut doc = genome_doc("SF-01", '1', true);
    doc["facts"] = json!([
        call("CFTR", std::slice::from_ref(&cftr)),
        call("DPYD", &[dpyd.clone(), cftr])
    ]);
    let mut open = genome_doc("SF-02", '2', true);
    open["facts"] = json!([call("DPYD", &[dpyd])]);
    let genes = ["CFTR".to_string(), "DPYD".to_string()];
    let mut c = e.db.pool.acquire().await?;
    let mut check = async |slug: &str| {
        pgx_for_drug_with(&mut c, e.fam.profile(slug), "RxNorm:4492", None, Some(&genes), None).await
    };
    let status = |rows: &[Value]| -> Vec<(String, String)> {
        rows.iter()
            .map(|r| {
                let text = |k: &str| r[k].as_str().unwrap_or_default().to_string();
                (text("gene"), text("status"))
            })
            .collect()
    };
    let is = |a: &str, b: &str| [("CFTR".to_string(), a.to_string()), ("DPYD".to_string(), b.to_string())];
    let mut adults = genome_doc("SF-03", '0', true);
    adults["facts"] = doc["facts"].clone();
    e.seed("alex", &adults).await?;
    e.seed("lucia", &doc).await?;
    let child = check("lucia").await?;
    assert_eq!(status(&child), is("not_assessed", "not_assessed"), "{child:?}");
    assert!(!json!(child).to_string().contains("Intermediate"), "{child:?}");
    assert_eq!(status(&check("alex").await?), is("found", "found"));
    e.seed("sam", &open).await?;
    sqlx::query("update profile set birth_date = (select birth_date from profile where id = $2) where id = $1")
        .bind(e.fam.profile("sam"))
        .bind(e.fam.profile("lucia"))
        .execute(&e.db.pool)
        .await?;
    assert_eq!(status(&check("sam").await?), is("not_assessed", "found"));
    Ok(())
}

/// A finding without a gene shares none with another: its restore judges no other finding again.
#[tokio::test]
async fn a_restore_of_a_finding_without_a_gene_leaves_the_others_as_they_are() -> R {
    let e = env().await?;
    let lucia = e.fam.profile("lucia");
    e.seed("lucia", &pair_doc("SF-01")).await?;
    let mut tx = e.db.pool.begin().await?;
    for sql in [
        "alter table genome_finding disable trigger genome_finding_lifecycle",
        "update genome_finding set gene = null, category = 'trait', carrier = true, \
         fact = (fact - 'gene') || '{\"category\": \"trait\", \"variants\": []}'",
        "alter table genome_finding enable trigger genome_finding_lifecycle",
    ] {
        sqlx::query(sql).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    let mut c = e.db.pool.acquire().await?;
    let gone = withdrawal::withdraw(&mut c, lucia, &pair_id(0), "a made-up reason", None).await?;
    withdrawal::restore(&mut c, lucia, &pair_id(0), withdrawal_id(&gone)?, None).await?;
    assert_eq!(e.carrier_flags(&pair_id(1)).await?, [true]);
    Ok(())
}
