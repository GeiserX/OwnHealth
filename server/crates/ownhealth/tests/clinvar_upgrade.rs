//! Migration 1120 (the ClinVar diff) on a populated database: every migration before it with the demo
//! seed (the seed writes the current columns, so it needs the migrations it was written for, plus the
//! later ones that only add a column it writes: SEED_NEEDS), then 1120 and the rest, then a ClinVar diff. Every profile's state_hash stays the same at each
//! step: no ClinVar snapshot or event enters the hashed state body. Then a profile with snapshots
//! and events is deleted. All data is synthetic.

use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use http::Request;
use ownhealth_auth::sessions;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::{as_of, create_rivera_family, seed_demo};
use ownhealth_core::migrate::{embedded, migrate};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic};
use serde_json::{Value, json};
use sqlx::PgConnection;
use sqlx::types::Uuid;
use tower::ServiceExt;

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
/// `extents_scan_version` of 1928. The
/// state_hash read before 1120 runs today's state code too: `provenance::FACT_TABLES` includes
/// `cycle_entry` (1320) and `cycle_interval` (1520), so that read needs both tables.
const SEED_NEEDS: &[i32] = &[
    1202, 1250, 1310, 1320, 1381, 1384, 1392, 1393, 1394, 1520, 1770, 1802, 1803, 1804, 1872, 1928,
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
const APART: i32 = 1929;

/// The migrations of release 1.0.6. The four with a lower number came after it.
fn last_release(version: i32) -> bool {
    version <= 1802 && !(301..=304).contains(&version)
}

/// The migrations of the version before this change.
fn before_this_change(version: i32) -> bool {
    version <= 1925
}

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

/// An older app with one family and the genome files of its child.
struct OlderApp {
    db: TestDb,
    dir: tempfile::TempDir,
    blobs: BlobStore,
    household: Uuid,
    /// The guardian of the child.
    alex: Uuid,
    lucia: Uuid,
    /// The dataset of each file, in the order given.
    datasets: Vec<Uuid>,
}

/// The tables of a database with the columns that a row can bring, without the tables that number their own rows.
async fn tables(pool: &sqlx::PgPool) -> anyhow::Result<BTreeMap<String, Vec<String>>> {
    let all: Vec<(String, Vec<String>)> = sqlx::query_as(
        "select c.table_name::text, \
         array_agg(quote_ident(c.column_name) order by c.ordinal_position) filter (where c.is_generated = 'NEVER') \
         from information_schema.columns c join information_schema.tables t using (table_schema, table_name) \
         where table_schema = 'public' and t.table_type = 'BASE TABLE' and c.table_name <> 'schema_migrations' \
         group by c.table_name having bool_and(c.is_identity = 'NO')",
    )
    .fetch_all(pool)
    .await?;
    Ok(all.into_iter().collect())
}

/// A database with exactly the migrations of an older app (`old_app`). The import of today writes columns that such an
/// app did not have. So it fills another database, and each row is copied here as far as this schema has room for it.
/// Each file is a facts file with its attachments.
async fn older_app(
    old_app: fn(i32) -> bool,
    files: &[(Value, Vec<(String, synthetic::RawFile)>)],
) -> anyhow::Result<OlderApp> {
    ownhealth::register_lanes();
    let newer = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::for_settings(&newer.settings(dir.path())?)?;
    let mut from = newer.pool.acquire().await?;
    let fam = create_rivera_family(&mut from, "Rivera").await?;
    let (household, lucia) = (fam.household_id, fam.profile("lucia"));
    let mut datasets = Vec::new();
    for (doc, attached) in files {
        let owner = ownhealth_core::blobs::BlobOwner::Reference;
        let (doc, attached) = synthetic::with_files(doc, &blobs, owner, attached)?;
        let (document, _) =
            synthetic::seed_genome(&mut from, &blobs, household, lucia, &doc, &attached, "g.json", None).await?;
        let dataset = "select id from genome_dataset where document_id = $1";
        datasets.push(sqlx::query_scalar(dataset).bind(document).fetch_one(&mut *from).await?);
    }

    let db = TestDb::empty().await?;
    let old: Vec<_> = embedded()?.into_iter().filter(|m| old_app(m.version)).collect();
    migrate(&db.pool, &old).await?;
    let has = tables(&newer.pool).await?;
    let mut to = db.pool.begin().await?;
    // the rows are complete already: no trigger adds to them, and their order does not matter
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *to)
        .await?;
    for (table, columns) in tables(&db.pool).await? {
        let columns: Vec<String> = columns
            .into_iter()
            .filter(|c| has.get(&table).is_some_and(|has| has.contains(c)))
            .collect();
        if columns.is_empty() {
            continue;
        }
        let read = format!("select coalesce(jsonb_agg(to_jsonb(t)), '[]') from {table} t");
        let rows: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(read))
            .fetch_one(&mut *from)
            .await?;
        let columns = columns.join(", ");
        // a table that the migrations filled has its rows
        let write = format!(
            "insert into {table} ({columns}) select {columns} from jsonb_populate_recordset(null::{table}, $1) \
             where not exists (select 1 from {table})"
        );
        sqlx::query(sqlx::AssertSqlSafe(write))
            .bind(rows)
            .execute(&mut *to)
            .await?;
    }
    to.commit().await?;
    let copied: i64 = sqlx::query_scalar("select count(*) from genome_finding")
        .fetch_one(&db.pool)
        .await?;
    anyhow::ensure!(copied > 0, "the older app has no finding");
    Ok(OlderApp {
        db,
        dir,
        blobs,
        household,
        alex: fam.user("alex"),
        lucia,
        datasets,
    })
}

/// A child's file as an older app left it. The finding that shows was told Pathogenic. After that, the hidden finding
/// had the record as Benign, and that is the class on file. Returns what the guardian is told until the next release,
/// where ClinVar names `gene` and gives `class`, and the number of alerts of that release for a person of age.
async fn next_release_after(
    old_app: fn(i32) -> bool,
    sites: bool,
    hidden: bool,
    (gene, class): (&str, &str),
    calls: bool,
) -> anyhow::Result<(Vec<Value>, i64)> {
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
    let app = older_app(old_app, &[(doc, files)]).await?;
    let (db, lucia, dataset) = (app.db, app.lucia, app.datasets[0]);
    let mut c = db.pool.acquire().await?;
    sqlx::query("update genome_dataset set clinvar_compared = '2026-10-02'")
        .execute(&mut *c)
        .await?;
    if old_app(302) {
        // the person withdrew the finding that shows and restored it
        sqlx::query(
            "insert into genome_finding_withdrawal (profile_id, fact_id, reason, restored_at) \
             values ($1, $2, 'a made-up reason', now())",
        )
        .bind(lucia)
        .bind(shown["id"].as_str())
        .execute(&mut *c)
        .await?;
    }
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
    .bind(app.household)
    .execute(&mut *c)
    .await?;
    if old_app(1897) {
        // from this migration on each change names its finding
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

    let applied = migrate(&db.pool, &embedded()?).await?;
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
    let (alerts, of_age): (i64, i64) = sqlx::query_as(
        "select (select count(*) from review_item), \
         count(*) filter (where not minor and counts and for_a_minor is null) from clinvar_alert",
    )
    .fetch_one(&mut *c)
    .await?;
    assert!(alerts > 0);
    assert_eq!(of_age, alerts, "each older alert is the one of the person of age");

    let release = app.dir.path().join("next.vcf");
    std::fs::write(
        &release,
        format!(
            "{}1\t97450058\t900040\tC\tT\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,_no_conflicts;\
             CLNSIG={class};GENEINFO={gene}:1806\n",
            HEAD.replace("20261005", "20261003")
        ),
    )?;
    let report = ownhealth_genome::clinvar::diff_release(&pool, &app.blobs, &release).await?;
    assert_eq!(
        (report.datasets.len(), report.datasets[0].skipped),
        (1, None),
        "{report:?}"
    );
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

/// An upgrade from the version before this change, and from release 1.0.6, changes no row that is on file, and a genome
/// without a calls file is compared too. The first comparison after it tells a guardian the same with and without a
/// hidden finding: what differs from the genome file. That is all they read, and the lines of the older app are for the
/// person of age.
#[tokio::test]
async fn the_first_comparison_after_the_upgrade_takes_nothing_from_a_hidden_finding() -> anyhow::Result<()> {
    type OldApp = fn(i32) -> bool;
    let paths: [(&str, OldApp, bool); 3] = [
        ("the version before", before_this_change, true),
        ("the version before, without places", before_this_change, false),
        ("release 1.0.6", last_release, false),
    ];
    let (vus, plp) = ("Uncertain_significance", "Pathogenic");
    for (what, old_app, sites) in paths {
        for calls in [true, false] {
            for (class, told) in [(vus, vec![]), (plp, vec!["upgraded_to_plp"])] {
                let what = format!("{what}, calls {calls}, {class}");
                let (with, _) = next_release_after(old_app, sites, true, ("DPYD", class), calls).await?;
                let (alone, _) = next_release_after(old_app, sites, false, ("DPYD", class), calls).await?;
                assert_eq!(with, alone, "{what}");
                let kinds: Vec<&str> = with.iter().filter_map(|e| e[2].as_str()).collect();
                assert_eq!(kinds, told, "{what}: {with:?}");
                assert!(
                    with.iter().all(|e| e[1] == "2026-10-03" && e[5] == true),
                    "{what}: {with:?}"
                );
            }
            // a gene that alerts on any change is a sensitive one: no guardian reads it, and the person of age has the alert
            for hidden in [true, false] {
                let (told, of_age) = next_release_after(old_app, sites, hidden, ("BRCA2", vus), calls).await?;
                assert_eq!(
                    (told.len(), of_age),
                    (0, 1),
                    "{what}, calls {calls}, hidden {hidden}: {told:?}"
                );
            }
        }
    }
    Ok(())
}

/// After the upgrade the ClinVar check is due in each household with a genome that was compared. It is queued once, and
/// not again after it ran. The upgrade writes no other health value of a source, turns none on, and changes nothing in a
/// household without a compared genome (#600).
#[tokio::test]
async fn the_check_is_due_after_the_upgrade_and_runs_once() -> anyhow::Result<()> {
    const HOUR: i64 = 3600;
    for old_app in [before_this_change as fn(i32) -> bool, last_release] {
        let mut doc = synthetic::lucia_facts();
        doc["facts"] = json!([dpyd("pgx", 97_450_058, "C", "T")]);
        let app = older_app(old_app, &[(doc, Vec::new())]).await?;
        let mut c = app.db.pool.acquire().await?;
        sqlx::query("update genome_dataset set clinvar_compared = '2026-10-02'")
            .execute(&mut *c)
            .await?;
        let other = ownhealth_core::access::create_household(&mut c, "Without a genome").await?;
        // (household, kind, whether it is on, hours since the last run, whether it is due after the upgrade)
        let sources: [(Uuid, &str, bool, i32, bool); 5] = [
            (app.household, "clinvar", true, 5, true),
            (app.household, "clinvar", true, 200, true),
            (app.household, "clinvar", false, 5, true),
            (app.household, "brands", true, 5, false),
            (other, "clinvar", true, 5, false),
        ];
        let mut ids: Vec<Uuid> = Vec::new();
        for (household, kind, on, hours, _) in sources {
            let id = sqlx::query_scalar(
                "insert into source (household_id, kind, label, enabled, poll_seconds, last_run_at, last_success_at, \
                 consecutive_failures) values ($1, $2, 'made up', $3, 604800, now() - make_interval(hours => $4), \
                 now() - make_interval(hours => $4), 0) returning id",
            )
            .bind(household)
            .bind(kind)
            .bind(on)
            .bind(hours)
            .fetch_one(&mut *c)
            .await?;
            ids.push(id);
        }
        let before = rows(&mut c, "source").await?;
        drop(c);

        let applied = migrate(&app.db.pool, &embedded()?).await?;
        assert!(applied.contains(&APART), "{applied:?}");
        // a connection from before the migration can hold plans for the old rows
        app.db.pool.close().await;
        let pool = sqlx::PgPool::connect(&app.db.url).await?;
        let mut c = pool.acquire().await?;
        for (id, (household, kind, on, hours, due)) in ids.iter().zip(sources) {
            let since: i64 =
                sqlx::query_scalar("select extract(epoch from now() - last_run_at)::bigint from source where id = $1")
                    .bind(id)
                    .fetch_one(&mut *c)
                    .await?;
            let what = format!("{kind}, on {on}, {hours} hours, own household {}", household != other);
            assert_eq!(since >= 604_800, due, "{what}: {since}");
            let hours = i64::from(hours);
            assert!(
                due || (hours * HOUR..(hours + 1) * HOUR).contains(&since),
                "{what}: {since}"
            );
            assert!(
                hours < 168 || since >= hours * HOUR,
                "{what}: an older run keeps its time"
            );
        }
        for (was, now) in before.iter().zip(&rows(&mut c, "source").await?) {
            for (column, was) in was.as_object().into_iter().flatten() {
                assert!(column == "last_run_at" || now[column] == *was, "source.{column}: {now}");
            }
        }
        let polls = ownhealth_core::sources::schedule_due(&mut c).await?;
        assert_eq!(polls.len(), 2, "the two checks that are on");
        let again = ownhealth_core::sources::schedule_due(&mut c).await?;
        assert!(again.is_empty(), "a queued check is not queued again: {again:?}");
        let mut polled = Vec::new();
        for job in polls {
            let id: Uuid = sqlx::query_scalar("select (payload ->> 'source_id')::uuid from job where id = $1")
                .bind(job)
                .fetch_one(&mut *c)
                .await?;
            ownhealth_core::sources::begin_run(&mut c, id, "poll", Some(job)).await?;
            polled.push(id);
        }
        polled.sort_unstable();
        let mut expected = [ids[0], ids[1]];
        expected.sort_unstable();
        assert_eq!(polled, expected, "one check for each source that is on");
        sqlx::query("delete from job").execute(&mut *c).await?;
        let later = ownhealth_core::sources::schedule_due(&mut c).await?;
        assert!(later.is_empty(), "after its run it waits as before: {later:?}");
        drop(c);
        pool.close().await;
    }
    Ok(())
}

/// What the guardian of the child reads on the Genome page: the changes, and the comparison of the one genome. With the
/// number of open items in the inbox.
async fn page(app: &OlderApp, pool: &sqlx::PgPool) -> anyhow::Result<(Value, Value, i64)> {
    let rt = ownhealth_core::Runtime::with_pool(app.db.settings(app.dir.path())?, pool.clone())?;
    let alex = ownhealth_core::access::Principal::session(app.alex, app.household);
    let page = ownhealth_api::routes::genome::events::events(&rt, &alex, "lucia").await;
    let page = page.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut c = pool.acquire().await?;
    let perms = ownhealth_core::access::accessible_profiles(&mut c, &alex).await?;
    let perm = perms.iter().find(|p| p.profile.id == app.lucia);
    let perm = perm.ok_or_else(|| anyhow::anyhow!("the guardian has no access"))?;
    let open = ownhealth_mcp::review_shown::count_shown_on_profile(&mut c, perm).await?;
    Ok((page["events"].clone(), page["datasets"][0].clone(), open))
}

/// The ClinVar check is switched off when the upgrade comes. A guardian reads that the comparison starts with the next
/// release, and reads no change and no alert of the older app. Everything that they read is the same with the older alerts
/// and without them. It stays so until a release is compared: here somebody switches the check on, with a file on the
/// server, and the line is gone (#600).
#[tokio::test]
async fn without_a_release_the_guardians_read_the_start_and_no_older_alert() -> anyhow::Result<()> {
    for compared in [false, true] {
        let app = before_apart(&["FIRST"]).await?;
        let mut c = app.db.pool.acquire().await?;
        let plp = json!({"class": "plp", "significance": "Pathogenic", "stars": 2});
        let days = (Some("2026-10-05"), "2026-10-12");
        let shown = dpyd("pgx", 97_450_058, "C", "T");
        let older = [(900_040, "open"), (900_041, "dismissed"), (900_042, "open")];
        for &(record, state) in &older[..if compared { 1 } else { 3 }] {
            let up = (record, "upgraded_to_plp");
            line(
                &mut c,
                app.datasets[0],
                &shown,
                up,
                (json!({}), &plp),
                days,
                Some(state),
            )
            .await?;
        }
        let source: Uuid = sqlx::query_scalar(
            "insert into source (household_id, kind, label, enabled, poll_seconds, last_run_at) \
             values ($1, 'clinvar', 'ClinVar', false, 604800, now()) returning id",
        )
        .bind(app.household)
        .fetch_one(&mut *c)
        .await?;
        drop(c);
        let applied = migrate(&app.db.pool, &embedded()?).await?;
        assert!(applied.contains(&APART), "{applied:?}");
        // a connection from before the migration can hold plans for the old rows
        app.db.pool.close().await;
        let pool = sqlx::PgPool::connect(&app.db.url).await?;
        let mut c = pool.acquire().await?;
        let due = ownhealth_core::sources::schedule_due(&mut c).await?;
        assert!(due.is_empty(), "the check is off: {due:?}");
        let (events, genome, open) = page(&app, &pool).await?;
        assert_eq!((&events, open), (&json!([]), 0), "nothing of the older app");
        assert_eq!(
            (&genome["starts_next"], &genome["starts_release"]),
            (&json!(true), &Value::Null),
            "{genome}"
        );
        if !compared {
            let with = all_answers(&app, &pool).await?;
            for sql in [
                "delete from review_item where kind = 'genome_reinterpretation'",
                "delete from genome_event",
            ] {
                assert_eq!(sqlx::query(sql).execute(&mut *c).await?.rows_affected(), 3, "{sql}");
            }
            assert_eq!(all_answers(&app, &pool).await?, with, "without the older alerts");
            drop(c);
            pool.close().await;
            continue;
        }

        let release = app.dir.path().join("local.vcf");
        std::fs::write(
            &release,
            format!(
                "{}1\t97450058\t900040\tC\tT\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,_no_conflicts;\
                 CLNSIG=Pathogenic;GENEINFO=DPYD:1806\n",
                HEAD.replace("20261005", "20261019")
            ),
        )?;
        sqlx::query("update source set enabled = true, config = $2 where id = $1")
            .bind(source)
            .bind(json!({"path": release}))
            .execute(&mut *c)
            .await?;
        let source = ownhealth_core::sources::get_source(&mut c, source).await?;
        let source = source.ok_or_else(|| anyhow::anyhow!("no such source"))?;
        drop(c);
        let settings = std::sync::Arc::new(app.db.settings(app.dir.path())?);
        let ctx = ownhealth_core::jobs::JobContext::new(pool.clone(), settings, app.blobs.clone());
        let run = ownhealth_genome::clinvar_fetch::poll_clinvar(ctx, source).await?;
        assert_eq!((run.seen, run.new), (1, 1), "{run:?}");
        let (events, genome, open) = page(&app, &pool).await?;
        assert_eq!(events.as_array().map(Vec::len), Some(1), "{events}");
        assert_eq!((&events[0]["release_to"], open), (&json!("2026-10-19"), 1), "{events}");
        assert_eq!(
            (&genome["starts_next"], &genome["starts_release"]),
            (&json!(false), &json!("2026-10-19")),
            "{genome}"
        );
        pool.close().await;
    }
    Ok(())
}

/// All that a guardian reads on the Genome page: the results, the ClinVar status with the changes, and the inbox.
async fn all_answers(app: &OlderApp, pool: &sqlx::PgPool) -> anyhow::Result<[Value; 3]> {
    let rt = ownhealth_core::Runtime::with_pool(app.db.settings(app.dir.path())?, pool.clone())?;
    let alex = ownhealth_core::access::Principal::session(app.alex, app.household);
    let failed = |e| anyhow::anyhow!("{e:?}");
    let results = ownhealth_api::routes::genome::overview(&rt, &alex, "lucia", None).await;
    let changes = ownhealth_api::routes::genome::events::events(&rt, &alex, "lucia").await;
    let mut inbox = Vec::new();
    for status in ["open", ""] {
        inbox.extend(self::inbox(app, pool, status).await?);
    }
    Ok([results.map_err(failed)?, changes.map_err(failed)?, json!(inbox)])
}

/// The files of a child in the version before this change, each with a finding that shows and one that is kept back. None
/// has a calls file, and the first one was compared.
async fn before_apart(samples: &[&str]) -> anyhow::Result<OlderApp> {
    let mut files = Vec::new();
    for sample in samples {
        let mut doc = synthetic::lucia_facts();
        doc["subject"]["sample_id"] = json!(sample);
        doc["facts"] = json!([dpyd("pgx", 97_450_058, "C", "T"), dpyd("carrier", 97_515_787, "A", "C")]);
        files.push((doc, Vec::new()));
    }
    let app = older_app(before_this_change, &files).await?;
    sqlx::query("update genome_dataset set clinvar_compared = '2026-10-12' where id = $1")
        .bind(app.datasets[0])
        .execute(&app.db.pool)
        .await?;
    Ok(app)
}

/// A waiting row can say that a release did not have the record. If a change of that release is on file, the upgrade gives
/// the row the class and the place of that change. It changes no other waiting row: one without such a change, one with a
/// class, or one of the genome file (#600).
#[tokio::test]
async fn the_upgrade_gives_a_waiting_row_the_class_of_its_release() -> anyhow::Result<()> {
    let app = before_apart(&["FIRST"]).await?;
    let (db, lucia, dataset) = (&app.db, app.lucia, app.datasets[0]);
    let mut c = db.pool.acquire().await?;
    // (record, waiting class, its release, the release of the change on file)
    let waiting = [
        (900_040_i64, "ownhealth:absent", Some("2026-10-05"), Some("2026-10-05")),
        (900_041, "ownhealth:absent", Some("2026-10-05"), None),
        (900_042, "ownhealth:absent", Some("2026-10-05"), Some("2026-09-28")),
        (900_043, "Benign", Some("2026-10-05"), Some("2026-10-05")),
        (900_044, "ownhealth:facts_file", None, Some("2026-10-05")),
    ];
    for (record, class, day, change) in waiting {
        sqlx::query(
            "insert into clinvar_withdrawn_baseline (dataset_id, variation_id, significance, stars, release_date, \
             chrom, pos, ref_allele, alt_allele) values ($1, $2, $3, 0, $4::text::date, '1', 97450058, 'C', 'T')",
        )
        .bind(dataset)
        .bind(record)
        .bind(class)
        .bind(day)
        .execute(&mut *c)
        .await?;
        if let Some(day) = change {
            sqlx::query(
                "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
                 carrier, old, new, release_to, alerted, chrom, pos, ref_allele, alt_allele) \
                 values ($1, $2, $3, 'stars_changed', 'DPYD', false, false, true, \
                 '{\"class\": \"plp\", \"stars\": 1}', \
                 '{\"class\": \"plp\", \"significance\": \"Pathogenic\", \"stars\": 2}', $4, false, '1', 97515787, \
                 'A', 'C')",
            )
            .bind(lucia)
            .bind(dataset)
            .bind(record)
            .bind(day)
            .execute(&mut *c)
            .await?;
        }
    }
    let mut expected = rows(&mut c, "clinvar_withdrawn_baseline").await?;
    let events = rows(&mut c, "genome_event").await?;
    assert_eq!((expected.len(), &expected[0]["variation_id"]), (5, &json!(900_040)));
    for (column, value) in [
        ("significance", json!("Pathogenic")),
        ("stars", json!(2)),
        ("pos", json!(97_515_787)),
        ("ref_allele", json!("A")),
        ("alt_allele", json!("C")),
    ] {
        expected[0][column] = value;
    }
    drop(c);

    let applied = migrate(&db.pool, &embedded()?).await?;
    assert!(applied.contains(&APART), "{applied:?}");
    let mut c = db.pool.acquire().await?;
    assert_eq!(rows(&mut c, "clinvar_withdrawn_baseline").await?, expected);
    assert_eq!(rows(&mut c, "genome_event").await?, events, "no change is rewritten");
    Ok(())
}

/// A change of a record that an older app told of `fact`, with the status of its alert if it had one.
async fn line(
    c: &mut PgConnection,
    dataset: Uuid,
    fact: &Value,
    (record, kind): (i64, &str),
    (old, new): (Value, &Value),
    (from, to): (Option<&str>, &str),
    alert: Option<&str>,
) -> anyhow::Result<()> {
    let site = &fact["variants"][0];
    let event: Uuid = sqlx::query_scalar(
        "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
         carrier, old, new, release_from, release_to, alerted, fact_id, chrom, pos, ref_allele, alt_allele) \
         select profile_id, id, $2, $3, 'DPYD', false, false, $4, $5, $6, $7, $8, $9, $10, '1', $11, $12, $13 \
         from genome_dataset where id = $1 returning id",
    )
    .bind(dataset)
    .bind(record)
    .bind(kind)
    .bind(fact["category"] == "carrier")
    .bind(old)
    .bind(new)
    .bind(from)
    .bind(to)
    .bind(alert.is_some())
    .bind(fact["id"].as_str())
    .bind(site["pos"].as_i64())
    .bind(site["ref"].as_str())
    .bind(site["alt"].as_str())
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, ref_table, ref_id, reasons, payload, document_id, \
         status) select p.household_id, p.id, 'genome_reinterpretation', 'genome_event', $2::uuid, '{clinvar_change}', \
         jsonb_build_object('event_id', $2::uuid, 'withheld', true, 'unconfirmed', d.assay = 'chip', \
         'release_to', $3::text), d.document_id, $4 from genome_dataset d join profile p on p.id = d.profile_id \
         where d.id = $1 and $4::text is not null",
    )
    .bind(dataset)
    .bind(event)
    .bind(to)
    .bind(alert)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// A change calls a record new, and the release before has it as Pathogenic on file, with an alert. After the upgrade the
/// person of age reads the downgrade and has its alert. Every other change stays as it is, and so does one of a finding
/// that is kept back. A guardian reads none of them (#600).
#[tokio::test]
async fn the_upgrade_tells_a_downgrade_with_its_alert() -> anyhow::Result<()> {
    const NEW: &str = "new_assertion_on_carried_variant";
    let app = before_apart(&["FIRST"]).await?;
    let (db, lucia, dataset) = (&app.db, app.lucia, app.datasets[0]);
    let mut c = db.pool.acquire().await?;
    let (shown, hidden) = (dpyd("pgx", 97_450_058, "C", "T"), dpyd("carrier", 97_515_787, "A", "C"));
    let plp = json!({"class": "plp", "significance": "Pathogenic", "stars": 2});
    let vus = json!({"class": "vus", "significance": "Uncertain_significance", "stars": 1});
    // (record, the release of the upgrade, whether it had an alert, whether the later change is of the hidden finding)
    for (record, day, alert, kept) in [
        (900_040_i64, "2026-10-05", true, false),
        (900_041, "2026-09-28", true, false),
        (900_042, "2026-10-05", false, false),
        (900_043, "2026-10-05", true, true),
    ] {
        let own = if kept { &hidden } else { &shown };
        let alert = alert.then_some("dismissed");
        let (up, new) = ((record, "upgraded_to_plp"), (record, NEW));
        line(&mut c, dataset, &hidden, up, (json!({}), &plp), (None, day), alert).await?;
        let was = json!({"in_previous_release": false});
        let days = (Some("2026-10-05"), "2026-10-12");
        line(&mut c, dataset, own, new, (was, &vus), days, None).await?;
    }
    let on_file = [rows(&mut c, "genome_event").await?, rows(&mut c, "review_item").await?];
    drop(c);

    let applied = migrate(&db.pool, &embedded()?).await?;
    assert!(applied.contains(&APART), "{applied:?}");
    let mut c = db.pool.acquire().await?;
    for (table, before) in ["genome_event", "review_item"].into_iter().zip(&on_file) {
        let after = rows(&mut c, table).await?;
        assert!(
            before.iter().all(|row| after.contains(row)),
            "{table}: a row on file changed"
        );
        assert_eq!(after.len(), before.len() + 1, "{table}");
    }
    let alert: Uuid = sqlx::query_scalar("select id from review_item where status = 'open'")
        .fetch_one(&mut *c)
        .await?;
    for (years, minor) in [(8, true), (30, false)] {
        sqlx::query("update profile set birth_date = (now() - make_interval(years => $2))::date where id = $1")
            .bind(lucia)
            .bind(years)
            .execute(&mut *c)
            .await?;
        let told: Vec<(Uuid, i64, String, Value, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select e.id, e.variation_id, e.kind, e.old, e.alerted from genome_event e \
             where e.release_to = '2026-10-12' and not ({minor} and e.carrier) and not {} order by e.variation_id",
            ownhealth_genome::clinvar::other_reader_sql("e", minor)
        )))
        .fetch_all(&mut *c)
        .await?;
        let read: Vec<(i64, &str, bool)> = told
            .iter()
            .map(|(_, v, kind, _, alert)| (*v, kind.as_str(), *alert))
            .collect();
        let profile = ownhealth_core::access::get_profile(&mut c, lucia).await?;
        let profile = profile.ok_or_else(|| anyhow::anyhow!("no such person"))?;
        let item = ownhealth_core::review::get_item(&mut c, alert).await?;
        let item = item.ok_or_else(|| anyhow::anyhow!("no such alert"))?;
        let shown_alert = ownhealth_genome::clinvar::alert_shown(&mut c, &item, &profile).await?;
        if minor {
            assert!(read.is_empty(), "{read:?}");
            assert!(shown_alert.is_none(), "{shown_alert:?}");
            continue;
        }
        assert_eq!(
            read,
            [
                (900_040, "downgraded_from_plp", true),
                (900_041, NEW, false),
                (900_042, NEW, false),
                (900_043, NEW, false)
            ]
        );
        let was = json!({"class": "plp", "stars": 2, "significance": "Pathogenic", "fact_id": shown["id"]});
        assert_eq!(told[0].3, was);
        let payload = shown_alert.unwrap_or_default();
        assert_eq!(
            (
                &payload["event_id"],
                &payload["release_from"],
                &payload["release_to"],
                &payload["withheld"]
            ),
            (
                &json!(told[0].0),
                &json!("2026-10-05"),
                &json!("2026-10-12"),
                &json!(false)
            ),
            "{payload}"
        );
    }
    Ok(())
}

/// The downgrade that the upgrade tells has one alert, whatever the other genome files of the person have. One that
/// another file raised for the same record and release stays the only one, open or dismissed. An open one of a chip
/// becomes the one of the genome file. One of a retracted file does not count, and two files with the same
/// downgrade get one alert. All of them are for the person of age (#600).
#[tokio::test]
async fn the_upgrade_gives_one_change_one_alert_whatever_file_it_is_in() -> anyhow::Result<()> {
    let app = before_apart(&["FIRST", "SECOND", "CHIP", "GONE"]).await?;
    let (db, lucia) = (&app.db, app.lucia);
    let (first, second, chip, gone) = (app.datasets[0], app.datasets[1], app.datasets[2], app.datasets[3]);
    let mut c = db.pool.acquire().await?;
    let (shown, hidden) = (dpyd("pgx", 97_450_058, "C", "T"), dpyd("carrier", 97_515_787, "A", "C"));
    sqlx::query("update genome_dataset set assay = 'chip' where id = $1")
        .bind(chip)
        .execute(&mut *c)
        .await?;
    sqlx::query(
        "update document set status = 'retracted' where id = (select document_id from genome_dataset where id = $1)",
    )
    .bind(gone)
    .execute(&mut *c)
    .await?;
    let plp = json!({"class": "plp", "significance": "Pathogenic", "stars": 2});
    let vus = json!({"class": "vus", "significance": "Uncertain_significance", "stars": 1});
    let days = (Some("2026-10-05"), "2026-10-12");
    // (record, the other file that told the downgrade, the status of its alert), or a second file without one
    let records = [
        (900_050_i64, second, Some("open")),
        (900_051, second, Some("dismissed")),
        (900_052, chip, Some("open")),
        (900_053, gone, Some("dismissed")),
        (900_054, second, None),
    ];
    for (record, other, alert) in records {
        let files = if alert.is_none() {
            vec![first, other]
        } else {
            vec![first]
        };
        for file in files {
            let (up, new) = (
                (record, "upgraded_to_plp"),
                (record, "new_assertion_on_carried_variant"),
            );
            let was = json!({"in_previous_release": false});
            line(
                &mut c,
                file,
                &hidden,
                up,
                (json!({}), &plp),
                (None, "2026-10-05"),
                Some("dismissed"),
            )
            .await?;
            line(&mut c, file, &shown, new, (was, &vus), days, None).await?;
        }
        if alert.is_some() {
            let down = (record, "downgraded_from_plp");
            line(&mut c, other, &shown, down, (plp.clone(), &vus), days, alert).await?;
        }
    }
    drop(c);

    let applied = migrate(&db.pool, &embedded()?).await?;
    assert!(applied.contains(&APART), "{applied:?}");
    let mut c = db.pool.acquire().await?;
    type Alert = (Uuid, i64, String, Uuid, bool, bool);
    let alerts: Vec<Alert> = sqlx::query_as(
        "select r.id, e.variation_id, r.status, e.dataset_id, (r.payload ->> 'unconfirmed')::boolean, \
         r.document_id = d.document_id and r.payload ->> 'event_id' = e.id::text from review_item r \
         join genome_event e on e.id = r.ref_id join genome_dataset d on d.id = e.dataset_id \
         where e.release_to = '2026-10-12' order by e.variation_id, r.created_at",
    )
    .fetch_all(&mut *c)
    .await?;
    assert!(
        alerts.iter().all(|a| a.5),
        "each alert names its own file and change: {alerts:?}"
    );
    let on_file: Vec<(i64, &str, Uuid, bool)> = alerts.iter().map(|a| (a.1, a.2.as_str(), a.3, a.4)).collect();
    assert_eq!(
        on_file,
        [
            (900_050, "open", second, false),
            (900_051, "dismissed", second, false),
            (900_052, "open", first, false),
            (900_053, "dismissed", gone, false),
            (900_053, "open", first, false),
            (900_054, "open", first, false),
        ]
    );
    for (years, read) in [(8, [0; 5]), (30, [1, 1, 1, 2, 1])] {
        sqlx::query("update profile set birth_date = (now() - make_interval(years => $2))::date where id = $1")
            .bind(lucia)
            .bind(years)
            .execute(&mut *c)
            .await?;
        let profile = ownhealth_core::access::get_profile(&mut c, lucia).await?;
        let profile = profile.ok_or_else(|| anyhow::anyhow!("no such person"))?;
        let mut seen = [0; 5];
        for alert in &alerts {
            let item = ownhealth_core::review::get_item(&mut c, alert.0).await?;
            let item = item.ok_or_else(|| anyhow::anyhow!("no such alert"))?;
            if ownhealth_genome::clinvar::alert_shown(&mut c, &item, &profile)
                .await?
                .is_some()
            {
                seen[usize::try_from(alert.1 - 900_050)?] += 1;
            }
        }
        assert_eq!(seen, read, "the alerts of a person of {years} years");
    }
    Ok(())
}

/// The review items about the child in the state `status` (`""`: any), as the guardian's inbox gives them.
async fn inbox(app: &OlderApp, pool: &sqlx::PgPool, status: &str) -> anyhow::Result<Vec<Value>> {
    let mut settings = app.db.settings(app.dir.path())?;
    settings.dev_auth = false;
    let rt = ownhealth_core::Runtime::with_pool(settings, pool.clone())?;
    let mut c = pool.acquire().await?;
    let secret = sessions::create_session_with(&mut c, app.alex, None, None, "passkey", Some(false)).await?;
    drop(c);
    let req = Request::get(format!("/api/review?profile=lucia&status={status}"))
        .header("cookie", format!("{}={secret}", sessions::COOKIE))
        .body(Body::empty())?;
    let api = axum::Router::new().nest("/api", ownhealth_api::router()).with_state(rt);
    let res = api.oneshot(req).await?;
    assert_eq!(res.status(), http::StatusCode::OK);
    let list: Value = serde_json::from_slice(&to_bytes(res.into_body(), 1 << 24).await?)?;
    Ok(list["items"].as_array().cloned().unwrap_or_default())
}

/// The inbox of a person of age has after the upgrade what the older app stored: the same alerts in the same order, open
/// and closed, each with the same words, file and decision. The guardians of a minor have none of them at once, with no
/// comparison before that (#600).
#[tokio::test]
async fn the_upgrade_leaves_the_inbox_of_a_person_of_age() -> anyhow::Result<()> {
    let app = before_apart(&["FIRST", "SECOND"]).await?;
    let mut c = app.db.pool.acquire().await?;
    let shown = dpyd("pgx", 97_450_058, "C", "T");
    let plp = json!({"class": "plp", "significance": "Pathogenic", "stars": 2});
    // (record, its file, the day, the state of the alert, whether the change is a sensitive one)
    for (record, file, day, state, sensitive) in [
        (900_040_i64, 0, "2026-09-28", "dismissed", false),
        (900_041, 1, "2026-10-05", "open", true),
        (900_042, 0, "2026-10-12", "open", false),
        (900_042, 1, "2026-10-12", "dismissed", false),
    ] {
        let up = (record, "upgraded_to_plp");
        line(
            &mut c,
            app.datasets[file],
            &shown,
            up,
            (json!({}), &plp),
            (None, day),
            Some(state),
        )
        .await?;
        sqlx::query("update genome_event set sensitive = $2 where variation_id = $1")
            .bind(record)
            .bind(sensitive)
            .execute(&mut *c)
            .await?;
    }
    // the words of the older app: only a sensitive result is withheld from an adult
    sqlx::query(
        "update review_item r set payload = r.payload || jsonb_build_object('withheld', e.sensitive, 'summary', \
         'made-up words ' || e.variation_id), decision_reason = case when r.status <> 'open' then 'a made-up reason' end \
         from genome_event e where e.id = r.ref_id",
    )
    .execute(&mut *c)
    .await?;
    let rows = "select to_jsonb(r) from review_item r where profile_id = $1 order by created_at, id";
    let on_file: Vec<Value> = sqlx::query_scalar(rows).bind(app.lucia).fetch_all(&mut *c).await?;
    drop(c);
    let applied = migrate(&app.db.pool, &embedded()?).await?;
    assert!(applied.contains(&APART), "{applied:?}");
    // a connection from before the migration can hold plans for the old rows
    app.db.pool.close().await;
    let pool = sqlx::PgPool::connect(&app.db.url).await?;
    for (years, reads) in [(8, false), (30, true)] {
        sqlx::query("update profile set birth_date = (now() - make_interval(years => $2))::date where id = $1")
            .bind(app.lucia)
            .bind(years)
            .execute(&pool)
            .await?;
        for status in ["open", ""] {
            let had = on_file
                .iter()
                .filter(|r| reads && (status.is_empty() || r["status"] == status));
            let had: Vec<&Value> = had.collect();
            let has = inbox(&app, &pool, status).await?;
            assert_eq!(has.len(), had.len(), "{years} years, status {status:?}: {has:?}");
            for (has, had) in has.iter().zip(had) {
                for (key, value) in has.as_object().into_iter().flatten() {
                    // the page writes a time in another form, and adds what else the item names
                    if had.get(key).is_some() && !["created_at", "decided_at"].contains(&key.as_str()) {
                        assert_eq!(value.to_string(), had[key].to_string(), "{key} of {had}");
                    }
                }
            }
        }
    }
    pool.close().await;
    Ok(())
}

/// Every row of the database, by table.
async fn everything(pool: &sqlx::PgPool) -> anyhow::Result<BTreeMap<String, String>> {
    let mut c = pool.acquire().await?;
    let mut out = BTreeMap::new();
    for table in tables(pool).await?.into_keys() {
        let sql =
            format!("select coalesce(jsonb_agg(to_jsonb(t) order by to_jsonb(t)::text), '[]')::text from {table} t");
        let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_one(&mut *c).await?;
        out.insert(table, rows);
    }
    Ok(out)
}

/// The statements of the migration once more change no row: right after the upgrade, with a downgrade that it told, a
/// waiting class that it gave a place and an alert for each reader to come, and again after the first comparison (#600).
#[tokio::test]
async fn the_body_of_the_upgrade_again_changes_nothing() -> anyhow::Result<()> {
    let app = before_apart(&["FIRST"]).await?;
    let mut c = app.db.pool.acquire().await?;
    let (shown, hidden) = (dpyd("pgx", 97_450_058, "C", "T"), dpyd("carrier", 97_515_787, "A", "C"));
    let plp = json!({"class": "plp", "significance": "Pathogenic", "stars": 2});
    let vus = json!({"class": "vus", "significance": "Uncertain_significance", "stars": 1});
    let (first, next) = ((None, "2026-10-05"), (Some("2026-10-05"), "2026-10-12"));
    let up = (900_040, "upgraded_to_plp");
    line(
        &mut c,
        app.datasets[0],
        &hidden,
        up,
        (json!({}), &plp),
        first,
        Some("open"),
    )
    .await?;
    let new = (900_040, "new_assertion_on_carried_variant");
    let was = json!({"in_previous_release": false});
    line(&mut c, app.datasets[0], &shown, new, (was, &vus), next, None).await?;
    sqlx::query(
        "insert into clinvar_withdrawn_baseline (dataset_id, variation_id, significance, stars, release_date) \
         values ($1, 900040, 'ownhealth:absent', 0, '2026-10-05')",
    )
    .bind(app.datasets[0])
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "insert into source (household_id, kind, label, poll_seconds, last_run_at) \
         values ($1, 'clinvar', 'ClinVar', 604800, now())",
    )
    .bind(app.household)
    .execute(&mut *c)
    .await?;
    drop(c);
    let before = everything(&app.db.pool).await?;
    let all = embedded()?;
    let applied = migrate(&app.db.pool, &all).await?;
    assert!(applied.contains(&APART), "{applied:?}");
    app.db.pool.close().await;
    let pool = sqlx::PgPool::connect(&app.db.url).await?;
    let body = all.iter().find(|m| m.version == APART).map(|m| m.sql.clone());
    let body = body.ok_or_else(|| anyhow::anyhow!("no such migration"))?;
    for moment in ["after the upgrade", "after the first comparison"] {
        if moment == "after the first comparison" {
            let release = app.dir.path().join("next.vcf");
            std::fs::write(
                &release,
                format!(
                    "{}1\t97450058\t900040\tC\tT\t.\t.\tCLNREVSTAT=criteria_provided,_single_submitter;\
                     CLNSIG=Pathogenic;GENEINFO=DPYD:1806\n",
                    HEAD.replace("20261005", "20261019")
                ),
            )?;
            let done = ownhealth_genome::clinvar::diff_release(&pool, &app.blobs, &release).await?;
            assert_eq!(done.datasets[0].skipped, None, "{done:?}");
        }
        let once = everything(&pool).await?;
        for table in ["genome_event", "review_item", "source"] {
            assert_ne!(before.get(table), once.get(table), "{table} has no part in the upgrade");
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(body.clone())).execute(&pool).await?;
        let twice = everything(&pool).await?;
        for (table, rows) in &once {
            assert_eq!(Some(rows), twice.get(table), "{table}, {moment}");
        }
    }
    pool.close().await;
    Ok(())
}
