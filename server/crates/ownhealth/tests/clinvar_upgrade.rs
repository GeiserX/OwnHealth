//! Migration 1120 (the ClinVar diff) on a populated database: every migration before it with the demo
//! seed (the seed writes the current columns, so it needs the migrations it was written for, plus the
//! later ones that only add a column it writes: SEED_NEEDS), then 1120 and the rest, then a ClinVar diff. Every profile's state_hash stays the same at each
//! step: no ClinVar snapshot or event enters the hashed state body. Then a profile with snapshots
//! and events is deleted. All data is synthetic.

use std::collections::BTreeMap;

use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{as_of, create_rivera_family, seed_demo};
use ownhealth_core::migrate::{embedded, migrate};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};
use sqlx::PgConnection;
use sqlx::types::Uuid;

/// The ClinVar diff's migration.
const CLINVAR: i32 = 1120;

/// Later migrations the seed's code writes to, each only adding columns that older rows can do without: 1202 adds the
/// `oauth_grant_id` that `sources::begin_run` stamps on every run (the devices demo opens one), and
/// 1250 the `not_assessed_n` and `arg_bytes` that `audit::write_audit` writes (the demo's family
/// share logs its consent change; 1250 also starts the audit chain, which links that event), and
/// 1310 the `effective_precision`, `effective_date` and `effective_offset_minutes` that
/// `observations::insert` writes for every seeded observation (and 1770 `analyte_alias.profile_id`
/// that `ownhealth_normalize::judge` reads while seeding labs, 1803 its `ref_basis`, 1804 its
/// `source_fhir`). The family seed needs the fields in 1381, and its shared relative needs the
/// household history head and authored changes of 1394 (which reads the revision reason of 1384).
/// The FHIR demo import needs the bundle key column in 1392 and signer table in 1393. Every medicine
/// names the `schedule` of 1872, and the scan of an imported genome sets the
/// `extents_scan_version` of 1905. The
/// state_hash read before 1120 runs today's state code too: `provenance::FACT_TABLES` includes
/// `cycle_entry` (1320) and `cycle_interval` (1520), so that read needs both tables.
const SEED_NEEDS: &[i32] = &[
    1202, 1250, 1310, 1320, 1381, 1384, 1392, 1393, 1394, 1520, 1770, 1802, 1803, 1804, 1872, 1905,
];

async fn hashes(
    conn: &mut PgConnection,
    profiles: &BTreeMap<String, Uuid>,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (slug, id) in profiles {
        let body = ownhealth_rules::build_state(&mut *conn, *id, as_of(), None).await?;
        out.insert(
            slug.clone(),
            body["state_hash"].as_str().unwrap_or_default().to_string(),
        );
    }
    Ok(out)
}

async fn count(conn: &mut PgConnection, sql: &str, profile: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .bind(profile)
        .fetch_one(conn)
        .await?)
}

const HEAD: &str = "##fileformat=VCFv4.1\n##fileDate=20261005\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n";

#[tokio::test]
async fn a_030_database_migrates_diffs_clinvar_and_deletes_a_profile_with_every_state_hash_kept() -> anyhow::Result<()>
{
    ownhealth::register_lanes();
    let db = TestDb::empty().await?;
    let all = embedded()?;
    let old: Vec<_> = all
        .iter()
        .filter(|m| m.version < CLINVAR || SEED_NEEDS.contains(&m.version))
        .cloned()
        .collect();
    assert!(old.len() < all.len(), "1120 is not among the migrations");
    migrate(&db.pool, &old).await?;
    let dir = tempfile::tempdir()?;
    let settings = db.settings(dir.path())?;
    // 0.3.0 had no profile keys: its files are in the plain layout
    let blobs = BlobStore::new(settings.blobs_path())?;
    assert!(seed_demo(&db.pool, &settings, &blobs, false).await?);
    let profiles: BTreeMap<String, Uuid> = sqlx::query_as::<_, (String, Uuid)>("select slug, id from profile")
        .fetch_all(&db.pool)
        .await?
        .into_iter()
        .collect();
    let mut c = db.pool.acquire().await?;
    let before = hashes(&mut c, &profiles).await?;
    assert_eq!(before.len(), 4);
    assert!(before.values().all(|h| h.starts_with("sha256:")), "{before:?}");

    let applied = migrate(&db.pool, &all).await?;
    assert!(applied.contains(&1120), "{applied:?}");
    assert_eq!(
        hashes(&mut c, &profiles).await?,
        before,
        "the migration moved a state_hash"
    );

    // A release that downgrades Alex's and Lucía's CFTR (3 stars in the facts) and upgrades his MTHFR.
    let release = dir.path().join("clinvar.vcf");
    std::fs::write(
        &release,
        format!(
            "{HEAD}1\t11796321\t900030\tG\tA\t.\t.\tCLNREVSTAT=criteria_provided,_single_submitter;\
             CLNSIG=Likely_pathogenic;GENEINFO=MTHFR:4524\n\
             7\t117559590\t7105\tATCT\tA\t.\t.\tCLNREVSTAT=criteria_provided,_single_submitter;\
             CLNSIG=Uncertain_significance;GENEINFO=CFTR:1080\n"
        ),
    )?;
    let report = ownhealth_genome::clinvar::diff_release(&db.pool, &blobs, &release).await?;
    assert_eq!(report.datasets.len(), 3, "{report:?}");
    let alex = profiles["alex"];
    let kinds: Vec<(String, bool)> =
        sqlx::query_as("select kind, alerted from genome_event where profile_id = $1 order by variation_id")
            .bind(alex)
            .fetch_all(&mut *c)
            .await?;
    assert_eq!(
        kinds,
        vec![
            ("downgraded_from_plp".to_string(), true),
            ("upgraded_to_plp".to_string(), true)
        ]
    );
    assert_eq!(
        hashes(&mut c, &profiles).await?,
        before,
        "a ClinVar diff moved a state_hash"
    );

    // Deleting Alex goes through his snapshots, events and alerts.
    let snap = "select count(*) from clinvar_carried c join genome_dataset d on d.id = c.dataset_id \
                where d.profile_id = $1";
    assert_eq!(count(&mut c, snap, alex).await?, 2);
    let mut tx = db.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, alex).await?;
    tx.commit().await?;
    assert_eq!(count(&mut c, snap, alex).await?, 0);
    assert_eq!(
        count(&mut c, "select count(*) from genome_event where profile_id = $1", alex).await?,
        0
    );
    let left: i64 = sqlx::query_scalar("select count(*) from genome_event")
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(left, 1, "Lucía's event stays");
    Ok(())
}

/// The migration that lets a finding that shows be compared without one that is kept back (#600).
const APART: i32 = 1906;
/// The migration from which each change names its finding.
const NAMES_FINDING: i32 = 1897;
/// The newest migration of the last release.
const LAST_RELEASE: i32 = 1802;

/// A made-up DPYD finding. The minor rule keeps a `carrier` one back.
fn dpyd(category: &str, pos: i64, reference: &str, alt: &str) -> Value {
    let vrs = synthetic::vrs_id("chr1", pos, reference, alt);
    let key = if category == "pgx" { "DPYD" } else { vrs.as_str() };
    let mut fact = json!({
        "id": fact_id(category, "DPYD", key), "category": category, "gene": "DPYD",
        "variants": [{"chrom": "chr1", "pos": pos, "ref": reference, "alt": alt, "vrs_id": vrs,
                      "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"}}],
        "summary": "A made-up finding.", "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": "normal"}});
    if category == "pgx" {
        fact["value"] = json!({"diplotype": "*1/*2A", "phenotype": "Intermediate Metabolizer"});
    } else {
        fact["evidence"]["clinvar_stars"] = json!(2);
        fact["condition"] = json!({"name": "A made-up condition", "inheritance": "AD"});
    }
    fact
}

/// A child's file as an app before migration 1906 left it. The finding that shows was told Pathogenic, then withdrawn
/// and restored. In between, the hidden finding had the record as Benign, and that is the class on file. Returns
/// what the guardian is told of the next release, where ClinVar names `gene`, and the number of alerts of it for a
/// person of age. Without a calls file (`calls`) the dataset waits, and nothing on file changes.
async fn next_release_after(
    old_app: impl Fn(i32) -> bool,
    sites: bool,
    hidden: bool,
    gene: &str,
    calls: bool,
) -> anyhow::Result<(Vec<Value>, i64)> {
    ownhealth::register_lanes();
    let db = TestDb::empty().await?;
    let all = embedded()?;
    let old: Vec<_> = all.iter().filter(|m| old_app(m.version)).cloned().collect();
    migrate(&db.pool, &old).await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&db.settings(dir.path())?)?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let lucia = fam.profile("lucia");
    let shown = dpyd("pgx", 97_450_058, "C", "T");
    let other = dpyd("carrier", 97_515_787, "A", "C");
    let mut doc = synthetic::lucia_facts();
    doc["facts"] = if hidden { json!([shown, other]) } else { json!([shown]) };
    let sample = doc["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
    let called = [(97_450_058, "C", "T"), (97_515_787, "A", "C")]
        .map(|(pos, r, a)| synthetic::VcfRow::new("chr1", pos, r, a, "0/1"));
    let mut files = Vec::new();
    if calls {
        let name = format!("{sample}.vcf.gz");
        files.push(("calls_vcf".to_string(), synthetic::write_vcf(&name, &called, &sample)?));
    }
    let owner = ownhealth_core::blobs::BlobOwner::Reference;
    let (doc, attached) = synthetic::with_files(&doc, &blobs, owner, &files)?;
    synthetic::seed_genome(&mut c, &blobs, fam.household_id, lucia, &doc, &attached, "g.json", None).await?;
    let dataset: Uuid = sqlx::query_scalar("update genome_dataset set clinvar_compared = '2026-10-02' returning id")
        .fetch_one(&mut *c)
        .await?;
    sqlx::query(
        "insert into genome_finding_withdrawal (profile_id, fact_id, reason, restored_at) \
         values ($1, $2, 'a made-up reason', now())",
    )
    .bind(lucia)
    .bind(shown["id"].as_str())
    .execute(&mut *c)
    .await?;
    let event = "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
                 carrier, old, new, release_to, alerted) values ($1, $2, 900040, $3, 'DPYD', false, false, $4, $5, $6, \
                 $7, true)";
    let plp = json!({"class": "plp", "significance": "Pathogenic", "stars": 2});
    let blb = json!({"class": "blb", "significance": "Benign", "stars": 2});
    let mut told = vec![("upgraded_to_plp", false, json!({}), &plp, "2026-10-01")];
    // without the hidden finding only the raw calls can bring the record, and no finding is named
    let mut was = plp.clone();
    if hidden {
        was["fact_id"] = other["id"].clone();
    }
    if hidden || calls {
        told.push(("downgraded_from_plp", hidden, was, &blb, "2026-10-02"));
        sqlx::query(
            "insert into clinvar_carried (dataset_id, release_date, variation_id, gene, significance, stars) \
             values ($1, '2026-10-02', 900040, 'DPYD', 'Benign', 2)",
        )
        .bind(dataset)
        .execute(&mut *c)
        .await?;
    }
    for (kind, carrier, was, new, day) in told {
        sqlx::query(event)
            .bind(lucia)
            .bind(dataset)
            .bind(kind)
            .bind(carrier)
            .bind(was)
            .bind(new)
            .bind(day)
            .execute(&mut *c)
            .await?;
    }
    // the guardian dismissed the alert of the first change and has not seen to the other one
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, ref_table, ref_id, reasons, payload, status) \
         select $1, e.profile_id, 'genome_reinterpretation', 'genome_event', e.id, '{clinvar_change}', \
         jsonb_build_object('event_id', e.id, 'withheld', false, 'release_to', e.release_to), \
         case when e.release_to = '2026-10-01' then 'dismissed' else 'open' end from genome_event e",
    )
    .bind(fam.household_id)
    .execute(&mut *c)
    .await?;
    if old.iter().any(|m| m.version == NAMES_FINDING) {
        for (fact, carrier) in [(&shown, false), (&other, true)] {
            sqlx::query(
                "update genome_event set fact_id = $1 where carrier = $2 and (carrier or release_to = '2026-10-01')",
            )
            .bind(fact["id"].as_str())
            .bind(carrier)
            .execute(&mut *c)
            .await?;
        }
    }
    if sites {
        // the app of migration 1899 and later stored the place of each record
        for table in ["clinvar_carried", "genome_event"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "update {table} set chrom = '1', pos = 97515787, ref_allele = 'A', alt_allele = 'C'"
            )))
            .execute(&mut *c)
            .await?;
        }
        sqlx::query("update genome_event set pos = 97450058, ref_allele = 'C', alt_allele = 'T' where release_to = '2026-10-01'")
            .execute(&mut *c)
            .await?;
    }
    let mut kept = Vec::new();
    for table in [
        "genome_event",
        "clinvar_carried",
        "genome_finding",
        "genome_dataset",
        "review_item",
    ] {
        kept.push((table, rows(&mut c, table).await?));
    }
    drop(c);

    let applied = migrate(&db.pool, &all).await?;
    assert!(applied.contains(&APART), "{applied:?}");
    // a connection from before the migration can hold plans for the old rows
    db.pool.close().await;
    let pool = sqlx::PgPool::connect(&db.url).await?;
    let mut c = pool.acquire().await?;
    for (table, before) in &kept {
        let after = rows(&mut c, table).await?;
        assert_eq!(after.len(), before.len(), "{table}");
        for (before, after) in before.iter().zip(&after) {
            for (column, was) in before.as_object().into_iter().flatten() {
                // a later migration asks for a new scan of the extents
                if column != "extents_scanned_at" {
                    assert_eq!(&after[column], was, "{table}.{column}");
                }
            }
        }
    }
    for table in [
        "clinvar_finding_baseline",
        "clinvar_finding_state",
        "genome_event_reader",
    ] {
        assert_eq!(
            rows(&mut c, table).await?.len(),
            0,
            "{table}: the migration fills nothing"
        );
    }

    let last = dir.path().join("last.vcf");
    std::fs::write(
        &last,
        format!(
            "{}1\t97515787\t900040\tA\tC\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,_no_conflicts;\
             CLNSIG=Benign;GENEINFO=DPYD:1806\n",
            HEAD.replace("20261005", "20261002")
        ),
    )?;
    synthetic::publish(&last)?;
    let release = dir.path().join("next.vcf");
    std::fs::write(
        &release,
        format!(
            "{}1\t97450058\t900040\tC\tT\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,_no_conflicts;\
             CLNSIG=Uncertain_significance;GENEINFO={gene}:1806\n",
            HEAD.replace("20261005", "20261003")
        ),
    )?;
    let mut on_file = Vec::new();
    for table in ["genome_event", "clinvar_carried", "review_item"] {
        on_file.push((table, rows(&mut c, table).await?));
    }
    // a second try without a calls file is no other one
    for _ in 0..if calls { 1 } else { 2 } {
        let report = ownhealth_genome::clinvar::diff_release(&pool, &blobs, &release).await?;
        assert_eq!(report.datasets.len(), 1, "{report:?}");
        let waits = (!calls).then_some("waiting_for_older_release");
        assert_eq!(report.datasets[0].skipped, waits, "{report:?}");
    }
    if !calls {
        for (table, was) in &on_file {
            assert_eq!(&rows(&mut c, table).await?, was, "{table}: the dataset waits");
        }
        let compared: (String, String) =
            sqlx::query_as("select clinvar_compared::text, clinvar_state from genome_dataset where id = $1")
                .bind(dataset)
                .fetch_one(&mut *c)
                .await?;
        assert_eq!(compared, ("2026-10-02".to_string(), "awaiting_comparison".to_string()));
        let of_age: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select count(*) from genome_event e where not {}",
            ownhealth_genome::clinvar::other_reader_sql("e", false)
        )))
        .fetch_one(&mut *c)
        .await?;
        assert_eq!(
            usize::try_from(of_age)?,
            on_file[0].1.len(),
            "the person of age reads each line"
        );
    }
    let told = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select jsonb_build_array(e.release_from, e.release_to, e.kind, e.old, e.new, e.alerted, e.fact_id) \
         from genome_event e where e.profile_id = $1 and not (e.sensitive or e.adult_onset or e.carrier) and not {} \
         order by e.release_to",
        ownhealth_genome::clinvar::other_reader_sql("e", true)
    )))
    .bind(lucia)
    .fetch_all(&mut *c)
    .await?;
    let of_age: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select count(*) from genome_event e where e.profile_id = $1 and e.alerted and e.release_to = '2026-10-03' \
         and not {}",
        ownhealth_genome::clinvar::other_reader_sql("e", false)
    )))
    .bind(lucia)
    .fetch_one(&mut *c)
    .await?;
    drop(c);
    pool.close().await;
    Ok((told, of_age))
}

async fn rows(c: &mut PgConnection, table: &str) -> anyhow::Result<Vec<Value>> {
    let sql =
        format!("select to_jsonb(t) from {table} t order by to_jsonb(t) ->> 'id', to_jsonb(t) ->> 'variation_id'");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_all(c).await?)
}

/// An upgrade from the version before migration 1906, and from the last release, changes no row that is on file. The
/// first comparison after it tells a guardian the same with and without a hidden finding, although the older app
/// kept one class for both.
#[tokio::test]
async fn the_first_comparison_after_the_upgrade_takes_nothing_from_a_hidden_finding() -> anyhow::Result<()> {
    let before = |v: i32| v < APART;
    let released = |v: i32| v <= LAST_RELEASE || SEED_NEEDS.contains(&v);
    type OldApp = fn(i32) -> bool;
    let paths: [(&str, OldApp, bool); 3] = [
        ("before 1906", before, true),
        ("before 1906, without places", before, false),
        ("the last release", released, false),
    ];
    for (what, old_app, sites) in paths {
        let (with, _) = next_release_after(old_app, sites, true, "DPYD", true).await?;
        let (alone, _) = next_release_after(old_app, sites, false, "DPYD", true).await?;
        assert_eq!(with, alone, "{what}");
        // the last release did not say whose the first line is, so no guardian reads it
        let older = usize::from(what != "the last release");
        assert_eq!(with.len(), older + 1, "{what}: {with:?}");
        assert_eq!(
            (&with[older][2], &with[older][5]),
            (&json!("downgraded_from_plp"), &json!(true)),
            "{what}"
        );
        // a gene that alerts on any change is a sensitive one: no guardian reads it, and the person of age has the alert
        for hidden in [true, false] {
            let (told, of_age) = next_release_after(old_app, sites, hidden, "BRCA2", true).await?;
            assert_eq!((told.len(), of_age), (older, 1), "{what}, hidden {hidden}: {told:?}");
        }
    }
    Ok(())
}

/// Without a calls file nothing says yet which finding an older line is of, so the dataset waits (#600). Every line and
/// alert is still on file as it was, and the person of age reads them. The guardian reads the first line only if the older
/// app named its finding, and the same with and without a hidden one. A second try tells nothing.
#[tokio::test]
async fn an_upgrade_without_a_calls_file_waits_and_loses_nothing() -> anyhow::Result<()> {
    let before = |v: i32| v < APART;
    let released = |v: i32| v <= LAST_RELEASE || SEED_NEEDS.contains(&v);
    type OldApp = fn(i32) -> bool;
    let paths: [(&str, OldApp, bool, usize); 3] = [
        ("before 1906", before, true, 1),
        ("before 1906, without places", before, false, 1),
        ("the last release", released, false, 0),
    ];
    for (what, old_app, sites, read) in paths {
        let (with, new) = next_release_after(old_app, sites, true, "DPYD", false).await?;
        let (alone, none) = next_release_after(old_app, sites, false, "DPYD", false).await?;
        assert_eq!(with, alone, "{what}");
        assert_eq!((with.len(), new, none), (read, 0, 0), "{what}: {with:?}");
    }
    Ok(())
}
