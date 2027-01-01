//! A backup of a child with one finding in two genome files, where the minor rule keeps back only one copy (#561).
//! Before #561 a newer hidden copy won, so the finding did not show and its drug raised no flag; a newer copy that
//! shows won over a hidden one. The hash in the manifest is still taken that way, so a backup from an older
//! release verifies, and the state a guardian sees tells nothing of the hidden copy. All data is synthetic.
//!
//! pg_dump and pg_restore 17 must be on PATH or in OWNHEALTH_PG_BINDIR, as for `backup.rs`.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{NaiveDate, TimeZone, Utc};
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::config::Settings;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::TestDb;
use ownhealth_genome::synthetic;
use ownhealth_ops::verify_restore;
use ownhealth_rules::{build_state, state_hash};
use serde_json::{Map, Value, json};
use uuid::Uuid;

type R = anyhow::Result<()>;

struct Child {
    db: TestDb,
    settings: Settings,
    lucia: Uuid,
}

/// Lucía takes mercaptopurine, and two files of hers hold the same TPMT finding.
async fn child(dir: &Path, hidden_is_newer: bool) -> anyhow::Result<Child> {
    ownhealth_ops::register();
    let db = TestDb::new().await?;
    let settings = db.settings(dir)?;
    let blobs = BlobStore::for_settings(&settings)?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let lucia = fam.profile("lucia");
    sqlx::query("insert into src (id, profile_id, kind, actor_kind) values ('src_med', $1, 'manual', 'user')")
        .bind(lucia)
        .execute(&mut *c)
        .await?;
    sqlx::query(
        "insert into medication_statement (profile_id, name, ingredient, started, src_id, fhir) \
         values ($1, 'Mercaptopurine', 'mercaptopurine', '2026-01-02', 'src_med', '{}')",
    )
    .bind(lucia)
    .execute(&mut *c)
    .await?;
    let mut facts = synthetic::lucia_facts();
    if let Some(all) = facts["facts"].as_array_mut() {
        all.retain(|f| f["gene"] == "TPMT");
    }
    let mut docs = Vec::new();
    for (sample, day) in [("LR-01", 2), ("LR-02", 3)] {
        facts["subject"]["sample_id"] = json!(sample);
        let at = Utc.with_ymd_and_hms(2026, 10, day, 8, 0, 0).single();
        let house = fam.household_id;
        docs.push(
            synthetic::seed_genome(&mut c, &blobs, house, lucia, &facts, &[], "g.json", at)
                .await?
                .0,
        );
    }
    let hidden = sqlx::query(
        "update genome_finding set carrier = true \
         where dataset_id in (select id from genome_dataset where document_id = $1)",
    )
    .bind(docs[usize::from(hidden_is_newer)])
    .execute(&mut *c)
    .await?;
    assert_eq!(hidden.rows_affected(), 1);
    drop(c);
    Ok(Child { db, settings, lucia })
}

async fn shown(db: &TestDb, profile: Uuid, day: NaiveDate) -> anyhow::Result<Value> {
    let mut c = db.pool.acquire().await?;
    let body = build_state(&mut c, profile, day, None).await?;
    assert_eq!(body["withheld"], json!({"sensitive": 0, "minor_rule": 1}));
    let flags = body["flags"].as_array().into_iter().flatten();
    assert_eq!(flags.filter(|f| f["gene"] == "TPMT").count(), 1, "{body:#}");
    Ok(body)
}

fn manifest(archive: &Path) -> anyhow::Result<Value> {
    Ok(serde_json::from_slice(&fs::read(archive.join("manifest.json"))?)?)
}

/// An empty database and data folder that can open the backup: the same secrets key and keyring folder.
async fn fresh(dir: &Path, key: Option<String>, keyring: &Path) -> anyhow::Result<(TestDb, Settings)> {
    let db = TestDb::empty().await?;
    let mut settings = db.settings(dir)?;
    settings.secrets_key = key;
    settings.keyring_dir = Some(keyring.to_path_buf());
    Ok((db, settings))
}

async fn round_trip(hidden_is_newer: bool) -> R {
    let dir = tempfile::tempdir()?;
    let live = child(&dir.path().join("live"), hidden_is_newer).await?;
    let archive = ownhealth_ops::backup(&live.settings, &dir.path().join("staging")).await?;
    let mut m = manifest(&archive)?;
    let day = NaiveDate::parse_from_str(m["as_of"].as_str().unwrap_or_default(), "%Y-%m-%d")?;
    let seen = shown(&live.db, live.lucia, day).await?;
    // The state as it was before #561, built without the code under test.
    let before = if hidden_is_newer {
        // the hidden copy wins: one hidden finding and nothing to show, as when both copies are hidden
        let mut tx = live.db.pool.begin().await?;
        sqlx::query("update genome_finding set carrier = true where profile_id = $1")
            .bind(live.lucia)
            .execute(&mut *tx)
            .await?;
        let body = build_state(&mut tx, live.lucia, day, None).await?;
        tx.rollback().await?;
        body
    } else {
        // the copy that shows wins: nothing counts as hidden
        let mut body = seen.clone();
        if let Some(b) = body.as_object_mut() {
            b.shift_remove("withheld");
        }
        body
    };
    let id = live.lucia.to_string();
    assert_eq!(m["state_hash"][&id], json!(state_hash(&before)?));
    assert_ne!(m["state_hash"][&id], seen["state_hash"]);

    let key = live.settings.secrets_key.clone();
    let keyring = live.settings.keyring_path();
    let (db, settings) = fresh(&dir.path().join("fresh"), key, &keyring).await?;
    let report = verify_restore(&settings, &archive).await?;
    assert_eq!(report["ok"], true, "{report:#}");
    // the check still tells one state from another: the hash of the state that shows is not accepted
    let right = std::mem::replace(&mut m["state_hash"][&id], seen["state_hash"].clone());
    fs::write(archive.join("manifest.json"), serde_json::to_vec(&m)?)?;
    let report = verify_restore(&settings, &archive).await?;
    assert_eq!(
        (&report["ok"], &report["profiles"][&id]["ok"]),
        (&json!(false), &json!(false))
    );
    m["state_hash"][&id] = right;
    fs::write(archive.join("manifest.json"), serde_json::to_vec(&m)?)?;

    let report = ownhealth_ops::restore(&settings, &archive).await?;
    assert_eq!(report["ok"], true, "{report:#}");
    // what a guardian sees after the restore is what they saw before, also in the stored states
    assert_eq!(shown(&db, live.lucia, day).await?, seen);
    let stored: Vec<Value> = sqlx::query_scalar("select body from state_snapshot where profile_id = $1")
        .bind(live.lucia)
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(stored, [seen]);
    Ok(())
}

#[tokio::test]
async fn a_newer_hidden_copy_keeps_the_backup_verifying_and_stays_hidden() -> R {
    round_trip(true).await
}

#[tokio::test]
async fn an_older_hidden_copy_keeps_the_backup_verifying_and_stays_hidden() -> R {
    round_trip(false).await
}

/// An adult with a CYP2C19 result that the genome file spells "Poor Metaboliser", and a backup of the family.
struct Adult {
    db: TestDb,
    settings: Settings,
    alex: Uuid,
    archive: PathBuf,
    manifest: Value,
    day: NaiveDate,
    /// The state of the backup's day.
    state: Value,
}

async fn adult(dir: &Path, takes_clopidogrel: bool) -> anyhow::Result<Adult> {
    ownhealth_ops::register();
    let db = TestDb::new().await?;
    let settings = db.settings(&dir.join("live"))?;
    let blobs = BlobStore::for_settings(&settings)?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    if takes_clopidogrel {
        sqlx::query("insert into src (id, profile_id, kind, actor_kind) values ('src_med', $1, 'manual', 'user')")
            .bind(alex)
            .execute(&mut *c)
            .await?;
        sqlx::query(
            "insert into medication_statement (profile_id, name, ingredient, started, src_id, fhir) \
             values ($1, 'Clopidogrel', 'clopidogrel', '2026-01-02', 'src_med', '{}')",
        )
        .bind(alex)
        .execute(&mut *c)
        .await?;
    }
    let mut facts = synthetic::alex_facts();
    facts["facts"] = json!([{
        "id": ownhealth_genome::fact_id("pgx", "CYP2C19", "CYP2C19"), "category": "pgx", "gene": "CYP2C19",
        "value": {"diplotype": "*2/*2", "phenotype": "Poor Metaboliser", "call_state": "alt"},
        "summary": "A made-up result.", "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"}, "sensitivity": {"level": "normal"}}]);
    let at = Utc.with_ymd_and_hms(2026, 10, 2, 8, 0, 0).single();
    synthetic::seed_genome(&mut c, &blobs, fam.household_id, alex, &facts, &[], "g.json", at).await?;
    let archive = ownhealth_ops::backup(&settings, &dir.join("staging")).await?;
    let manifest = manifest(&archive)?;
    let day = NaiveDate::parse_from_str(manifest["as_of"].as_str().unwrap_or_default(), "%Y-%m-%d")?;
    let state = build_state(&mut c, alex, day, None).await?;
    assert_eq!(manifest["state_hash"][alex.to_string()], state["state_hash"]);
    drop(c);
    Ok(Adult {
        db,
        settings,
        alex,
        archive,
        manifest,
        day,
        state,
    })
}

impl Adult {
    /// The state if the file gave this phenotype.
    async fn state_with(&self, phenotype: &str) -> anyhow::Result<Value> {
        let mut tx = self.db.pool.begin().await?;
        // a stored finding does not change; the rollback also brings its trigger back
        sqlx::query("alter table genome_finding disable trigger genome_finding_lifecycle")
            .execute(&mut *tx)
            .await?;
        let changed = sqlx::query("update genome_finding set phenotype = $2 where profile_id = $1")
            .bind(self.alex)
            .bind(phenotype)
            .execute(&mut *tx)
            .await?;
        assert_eq!(changed.rows_affected(), 1);
        let state = build_state(&mut tx, self.alex, self.day, None).await?;
        tx.rollback().await?;
        Ok(state)
    }

    /// The gene of each medicine warning in the state.
    fn warnings(&self) -> Vec<&Value> {
        let flags = self.state["flags"].as_array().into_iter().flatten();
        flags
            .filter(|f| f["reason"] == "GENE_DRUG")
            .map(|f| &f["gene"])
            .collect()
    }
}

/// An older version did not read "Poor Metaboliser" as "Poor Metabolizer", so it had no warning for the medicine. The
/// check of its backup reports the state of this person as changed, and nothing else: no other person, table or file.
#[tokio::test]
async fn a_backup_from_before_one_spelling_reports_only_the_person_with_the_new_warning() -> R {
    let dir = tempfile::tempdir()?;
    let mut backup = adult(dir.path(), true).await?;
    assert_eq!(backup.warnings(), ["CYP2C19"], "{:#}", backup.state);
    let clean = verify_restore(&backup.settings, &backup.archive).await?;
    let said = [&clean["ok"], &clean["audit_chain"]["ok"], &clean["keys"]["ok"]];
    assert_eq!(said, [&json!(true); 3], "{clean:#}");
    assert_eq!(clean["profiles"].as_object().map(Map::len), Some(4), "{clean:#}");

    // the state as the older version made it, built without the code under test
    let mut older = backup.state.clone();
    if let Some(flags) = older["flags"].as_array_mut() {
        flags.retain(|f| f["reason"] != "GENE_DRUG");
    }
    let older = json!(state_hash(&older)?);
    // to that version the word was one that no rule names, as a normal result is for this medicine
    assert_eq!(backup.state_with("Normal Metabolizer").await?["state_hash"], older);
    let id = backup.alex.to_string();
    let now = std::mem::replace(&mut backup.manifest["state_hash"][&id], older.clone());
    assert_ne!(older, now);
    fs::write(
        backup.archive.join("manifest.json"),
        serde_json::to_vec(&backup.manifest)?,
    )?;

    let mut report = verify_restore(&backup.settings, &backup.archive).await?;
    assert_eq!(report["ok"], false, "{report:#}");
    let person = json!({"expected": older, "actual": now, "ok": false});
    assert_eq!(report["profiles"][&id], person, "{report:#}");
    // with these three values as in the report of the unchanged backup, it is that report
    report["ok"] = json!(true);
    report["profiles"][&id] = json!({"expected": now, "actual": now, "ok": true});
    assert_eq!(report, clean);
    Ok(())
}

/// Without the medicine there is no warning, and the state does not hold the result. It is the same in both spellings,
/// so the backup of an older version still verifies.
#[tokio::test]
async fn a_backup_from_before_one_spelling_verifies_without_the_medicine() -> R {
    let dir = tempfile::tempdir()?;
    let backup = adult(dir.path(), false).await?;
    assert!(backup.warnings().is_empty(), "{:#}", backup.state);
    assert!(
        !backup.state.to_string().contains("Poor Metaboli"),
        "{:#}",
        backup.state
    );
    assert_eq!(backup.state_with("Poor Metabolizer").await?, backup.state);
    let report = verify_restore(&backup.settings, &backup.archive).await?;
    assert_eq!(report["ok"], true, "{report:#}");
    Ok(())
}

/// A made-up DPYD finding at one of two variants. The minor rule keeps a `carrier` one back.
fn dpyd(category: &str, pos: i64, reference: &str, alt: &str) -> Value {
    let vrs = synthetic::vrs_id("chr1", pos, reference, alt);
    let key = if category == "pgx" { "DPYD" } else { vrs.as_str() };
    let mut fact = json!({
        "id": ownhealth_genome::fact_id(category, "DPYD", key), "category": category, "gene": "DPYD",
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

const SHOWN: (i64, &str, &str) = (97_450_058, "C", "T");
const HIDDEN: (i64, &str, &str) = (97_515_787, "A", "C");

/// Import the file of a child, with a calls file that has these variants or with none.
async fn import(
    c: &mut sqlx::PgConnection,
    blobs: &BlobStore,
    (house, lucia): (Uuid, Uuid),
    facts: &Value,
    calls: &[(&str, i64, &str, &str)],
) -> R {
    let sample = facts["subject"]["sample_id"].as_str().unwrap_or_default().to_string();
    let mut files = Vec::new();
    if !calls.is_empty() {
        let rows: Vec<_> = calls
            .iter()
            .map(|(chrom, pos, r, a)| synthetic::VcfRow::new(chrom, *pos, r, a, "0/1"))
            .collect();
        let name = format!("{sample}.vcf.gz");
        files.push(("calls_vcf".to_string(), synthetic::write_vcf(&name, &rows, &sample)?));
    }
    let owner = ownhealth_core::blobs::BlobOwner::Reference;
    let (facts, attached) = synthetic::with_files(facts, blobs, owner, &files)?;
    synthetic::seed_genome(c, blobs, house, lucia, &facts, &attached, "g.json", None).await?;
    Ok(())
}

/// Compare the release of a day in October, which has the made-up record at one variant.
async fn release(
    db: &TestDb,
    settings: &Settings,
    dir: &Path,
    day: u32,
    at: (i64, &str, &str),
    (class, gene): (&str, &str),
) -> R {
    let file = dir.join(format!("{day}.vcf"));
    let (pos, reference, alt) = at;
    fs::write(
        &file,
        format!(
            "##fileformat=VCFv4.1\n##fileDate=202610{day:02}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
             1\t{pos}\t900040\t{reference}\t{alt}\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,\
             _no_conflicts;CLNSIG={class};GENEINFO={gene}:1806\n"
        ),
    )?;
    let blobs = BlobStore::for_settings(settings)?;
    let done = ownhealth_genome::clinvar::diff_release(&db.pool, &blobs, &file).await?;
    assert!(
        done.datasets.iter().all(|d| d.error.is_none() && d.skipped.is_none()),
        "{done:?}"
    );
    Ok(())
}

async fn restore_finding(db: &TestDb, lucia: Uuid) -> R {
    let (id, fact): (Uuid, String) =
        sqlx::query_as("select id, fact_id from genome_finding_withdrawal where restored_at is null")
            .fetch_one(&db.pool)
            .await?;
    let mut c = db.pool.acquire().await?;
    ownhealth_genome::withdrawal::restore(&mut c, lucia, &fact, id, None).await?;
    Ok(())
}

/// The ClinVar changes with the reader of each one, without row ids.
async fn changes(db: &TestDb) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select jsonb_build_array(e.release_to, e.kind, e.old, e.new, e.alerted, e.fact_id, \
         e.carrier or e.sensitive, r.minor, not {}) \
         from genome_event e left join genome_event_reader r on r.event_id = e.id order by e.release_to, r.minor",
        ownhealth_genome::clinvar::other_reader_sql("e", true)
    )))
    .fetch_all(&db.pool)
    .await?)
}

/// What a guardian reads of `changes`.
fn for_a_guardian(changes: &[Value]) -> Vec<Value> {
    let read = |c: &&Value| c[6] == false && c[8] == true;
    changes.iter().filter(read).cloned().collect()
}

/// A child's finding that shows is withdrawn, and a hidden one has the ClinVar record in the meantime. A backup of
/// this version brings the waiting class back, so the next release is told as without the backup. A backup of an
/// older app has no such class: the guardian then reads the same with and without the hidden finding (#600).
#[tokio::test]
async fn a_backup_brings_the_waiting_class_of_each_finding_back() -> R {
    let from_old = after_a_restore("DPYD").await?.map(|changes| for_a_guardian(&changes));
    assert_eq!(from_old[0], from_old[1], "a backup of an older app");
    assert_eq!(from_old[0].len(), 1, "{from_old:?}");
    assert_eq!(
        (&from_old[0][0][1], &from_old[0][0][4]),
        (&json!("upgraded_to_plp"), &json!(true))
    );
    Ok(())
}

/// The same for a gene that alerts on any change. It is a sensitive one, so no guardian reads it, and the person has
/// one alert when they are of age, whatever an older app compared last.
#[tokio::test]
async fn a_restore_loses_no_alert_of_a_gene_that_alerts_on_any_change() -> R {
    for changes in after_a_restore("BRCA2").await? {
        assert!(for_a_guardian(&changes).is_empty(), "{changes:?}");
        let alerts = changes.iter().filter(|c| c[4] == true && c[7] != true).count();
        assert_eq!(alerts, 1, "{changes:?}");
    }
    Ok(())
}

/// All changes after the restore of a backup of an older app, with the hidden finding and without it. A backup of this
/// version is compared with no backup at all.
async fn after_a_restore(gene: &str) -> anyhow::Result<[Vec<Value>; 2]> {
    ownhealth_ops::register();
    let mut from_old = Vec::new();
    for (hidden, old_app) in [(true, false), (true, true), (false, true)] {
        let what = format!("hidden {hidden}, old app {old_app}");
        let dir = tempfile::tempdir()?;
        let db = TestDb::new().await?;
        let settings = db.settings(&dir.path().join("live"))?;
        let mut c = db.pool.acquire().await?;
        let fam = create_rivera_family(&mut c, "Rivera").await?;
        let lucia = fam.profile("lucia");
        let shown = dpyd("pgx", SHOWN.0, SHOWN.1, SHOWN.2);
        let mut facts = synthetic::lucia_facts();
        facts["facts"] = json!([shown]);
        if hidden {
            facts["facts"] = json!([shown, dpyd("carrier", HIDDEN.0, HIDDEN.1, HIDDEN.2)]);
        }
        let blobs = BlobStore::for_settings(&settings)?;
        import(&mut c, &blobs, (fam.household_id, lucia), &facts, &[]).await?;
        release(&db, &settings, dir.path(), 1, SHOWN, ("Benign", gene)).await?;
        let id = shown["id"].as_str().unwrap_or_default();
        ownhealth_genome::withdrawal::withdraw(&mut c, lucia, id, "a made-up reason", None).await?;
        release(&db, &settings, dir.path(), 2, HIDDEN, ("Pathogenic", gene)).await?;
        if old_app {
            as_an_older_app(&mut c).await?;
        }
        drop(c);
        let archive = ownhealth_ops::backup(&settings, &dir.path().join("staging")).await?;
        let key = settings.secrets_key.clone();
        let (new_db, new_settings) = fresh(&dir.path().join("fresh"), key, &settings.keyring_path()).await?;
        let report = ownhealth_ops::restore(&new_settings, &archive).await?;
        assert_eq!(report["ok"], true, "{what}: {report:#}");
        ownhealth_core::migrate::migrate_embedded(&new_db.pool).await?;
        restore_finding(&new_db, lucia).await?;
        release(&new_db, &new_settings, dir.path(), 3, SHOWN, ("Pathogenic", gene)).await?;
        let restored = changes(&new_db).await?;
        if old_app {
            from_old.push(restored);
        } else {
            restore_finding(&db, lucia).await?;
            release(&db, &settings, dir.path(), 3, SHOWN, ("Pathogenic", gene)).await?;
            assert_eq!(restored, changes(&db).await?, "{what}");
            let shown = for_a_guardian(&restored);
            let Some(last) = shown.last() else {
                assert_eq!(gene, "BRCA2", "{what}: nothing shows");
                continue;
            };
            assert_eq!(
                (&last[0], &last[2]["class"]),
                (&json!("2026-10-03"), &json!("blb")),
                "{what}: {last}"
            );
        }
    }
    let [with, alone] = <[Vec<Value>; 2]>::try_from(from_old).map_err(|got| anyhow::anyhow!("{got:?}"))?;
    Ok([with, alone])
}

/// A made-up finding of a gene of the carrier panel. Two of them show each other, and one alone is kept back.
fn hfe(pos: i64, reference: &str, alt: &str) -> Value {
    let vrs = synthetic::vrs_id("chr6", pos, reference, alt);
    let mut fact = dpyd("monogenic_pathogenic", pos, reference, alt);
    fact["id"] = json!(ownhealth_genome::fact_id("monogenic_pathogenic", "HFE", &vrs));
    fact["gene"] = json!("HFE");
    fact["variants"][0]["chrom"] = json!("chr6");
    fact["variants"][0]["vrs_id"] = json!(vrs);
    fact["condition"]["inheritance"] = json!("AR");
    fact
}

/// Compare a release that has the record at the first of the two variants.
async fn hfe_release(db: &TestDb, settings: &Settings, dir: &Path, day: u32, class: &str) -> R {
    let file = dir.join(format!("hfe-{day}.vcf"));
    fs::write(
        &file,
        format!(
            "##fileformat=VCFv4.1\n##fileDate=202610{day:02}\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
             6\t26092913\t900040\tG\tA\t.\t.\tCLNREVSTAT=criteria_provided,_multiple_submitters,_no_conflicts;\
             CLNSIG={class};GENEINFO=HFE:3077\n"
        ),
    )?;
    let blobs = BlobStore::for_settings(settings)?;
    let done = ownhealth_genome::clinvar::diff_release(&db.pool, &blobs, &file).await?;
    assert!(
        done.datasets.iter().all(|d| d.error.is_none() && d.skipped.is_none()),
        "{done:?}"
    );
    Ok(())
}

/// What a guardian of a child reads: each change with the state of its alert.
async fn read_with_alerts(db: &TestDb, person: Uuid) -> anyhow::Result<Vec<(String, String, Option<String>)>> {
    let mut c = db.pool.acquire().await?;
    let profile = ownhealth_core::access::get_profile(&mut c, person).await?;
    let profile = profile.ok_or_else(|| anyhow::anyhow!("no such person"))?;
    let lines: Vec<(Uuid, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select e.id, e.release_to, e.kind from genome_event e where not (e.sensitive or e.adult_onset or e.carrier) \
         and not {} and not {} order by e.release_to",
        ownhealth_genome::clinvar::other_reader_sql("e", true),
        ownhealth_genome::withdrawal::withdrawn_event_sql("e", "null", true, true)
    )))
    .fetch_all(&mut *c)
    .await?;
    let items: Vec<Uuid> = sqlx::query_scalar("select id from review_item where kind = 'genome_reinterpretation'")
        .fetch_all(&mut *c)
        .await?;
    let mut alerts = Vec::new();
    for id in items {
        if let Some(item) = ownhealth_core::review::get_item(&mut c, id).await?
            && let Some(shown) = ownhealth_genome::clinvar::alert_shown(&mut c, &item, &profile).await?
        {
            alerts.push((shown["release_to"].clone(), item.status));
        }
    }
    assert!(alerts.len() <= lines.len(), "{lines:?}, {alerts:?}");
    let state = |to: &str| alerts.iter().find(|(day, _)| day == to).map(|(_, s)| s.clone());
    Ok(lines
        .into_iter()
        .map(|(_, to, kind)| (to.clone(), kind, state(&to)))
        .collect())
}

/// A finding is hidden, its record changes, and a backup is restored on a new server. When the finding shows again there,
/// the old line has its date and its alert as it was, open or dismissed. The change that the guardian never saw has an
/// open alert. The next release tells nothing again. A backup of an older app has the same rows on file after the
/// restore, but its changes are not read any more. What the next release says of the finding is what its genome file says,
/// so nothing is told, with and without a calls file (#600).
#[tokio::test]
async fn a_restore_keeps_the_state_of_each_alert_of_a_hidden_finding() -> R {
    ownhealth_ops::register();
    for (dismissed, old_app, calls) in [
        (false, false, false),
        (true, false, false),
        (false, true, true),
        (true, true, true),
        (false, true, false),
        (true, true, false),
    ] {
        let what = format!("dismissed {dismissed}, old app {old_app}, calls {calls}");
        let dir = tempfile::tempdir()?;
        let db = TestDb::new().await?;
        let settings = db.settings(&dir.path().join("live"))?;
        let mut c = db.pool.acquire().await?;
        let fam = create_rivera_family(&mut c, "Rivera").await?;
        let lucia = fam.profile("lucia");
        let other = hfe(26_091_128, "C", "G");
        let mut facts = synthetic::lucia_facts();
        facts["facts"] = json!([hfe(26_092_913, "G", "A"), other]);
        let blobs = BlobStore::for_settings(&settings)?;
        let called = [("chr6", 26_091_128, "C", "G"), ("chr6", 26_092_913, "G", "A")];
        let called = if calls { &called[..] } else { &[] };
        import(&mut c, &blobs, (fam.household_id, lucia), &facts, called).await?;
        hfe_release(&db, &settings, dir.path(), 1, "Benign").await?;
        let down = |state: &str| {
            (
                "2026-10-01".to_string(),
                "downgraded_from_plp".to_string(),
                Some(state.to_string()),
            )
        };
        assert_eq!(read_with_alerts(&db, lucia).await?, [down("open")], "{what}");
        if dismissed {
            sqlx::query("update review_item set status = 'dismissed' where kind = 'genome_reinterpretation'")
                .execute(&mut *c)
                .await?;
        }
        let id = other["id"].as_str().unwrap_or_default();
        ownhealth_genome::withdrawal::withdraw(&mut c, lucia, id, "a made-up reason", None).await?;
        hfe_release(&db, &settings, dir.path(), 2, "Pathogenic").await?;
        assert!(read_with_alerts(&db, lucia).await?.is_empty(), "{what}: hidden");
        if old_app {
            as_an_older_app(&mut c).await?;
        }
        drop(c);
        let was = lines_and_alerts(&db).await?;
        let archive = ownhealth_ops::backup(&settings, &dir.path().join("staging")).await?;
        let key = settings.secrets_key.clone();
        let (new_db, new_settings) = fresh(&dir.path().join("fresh"), key, &settings.keyring_path()).await?;
        let report = ownhealth_ops::restore(&new_settings, &archive).await?;
        assert_eq!(report["ok"], true, "{what}: {report:#}");
        ownhealth_core::migrate::migrate_embedded(&new_db.pool).await?;
        assert_eq!(
            lines_and_alerts(&new_db).await?,
            was,
            "{what}: on file after the restore"
        );
        assert!(
            read_with_alerts(&new_db, lucia).await?.is_empty(),
            "{what}: still hidden"
        );
        restore_finding(&new_db, lucia).await?;
        let up = (
            "2026-10-02".to_string(),
            "upgraded_to_plp".to_string(),
            Some("open".to_string()),
        );
        let mut told = vec![down(if dismissed { "dismissed" } else { "open" }), up];
        if old_app {
            told.clear();
        }
        assert_eq!(read_with_alerts(&new_db, lucia).await?, told, "{what}: shows again");
        for day in [3, 4] {
            hfe_release(&new_db, &new_settings, dir.path(), day, "Pathogenic").await?;
            assert_eq!(read_with_alerts(&new_db, lucia).await?, told, "{what}: release {day}");
        }
    }
    Ok(())
}

/// Each ClinVar alert that a reader of this person has: what it says, its state and its time.
async fn inbox(db: &TestDb, person: Uuid) -> anyhow::Result<Vec<Value>> {
    let mut c = db.pool.acquire().await?;
    let profile = ownhealth_core::access::get_profile(&mut c, person).await?;
    let profile = profile.ok_or_else(|| anyhow::anyhow!("no such person"))?;
    let items: Vec<Uuid> = sqlx::query_scalar(
        "select id from review_item where kind = 'genome_reinterpretation' and profile_id = $1 order by id",
    )
    .bind(person)
    .fetch_all(&mut *c)
    .await?;
    let mut out = Vec::new();
    for id in items {
        let Some(item) = ownhealth_core::review::get_item(&mut c, id).await? else {
            continue;
        };
        if let Some(shown) = ownhealth_genome::clinvar::alert_shown(&mut c, &item, &profile).await? {
            out.push(json!([id, shown, item.status, item.created_at]));
        }
    }
    Ok(out)
}

/// A backup of an older app has one alert per change, for every reader. After the restore on this version a person of
/// age has the same inbox. The older alert of a minor is out, and it stays on file for the day they are of age (#600).
#[tokio::test]
async fn an_older_backup_keeps_the_inbox_of_a_person_of_age() -> R {
    ownhealth_ops::register();
    let dir = tempfile::tempdir()?;
    let db = TestDb::new().await?;
    let settings = db.settings(&dir.path().join("live"))?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let (lucia, carmen) = (fam.profile("lucia"), fam.profile("carmen"));
    let blobs = BlobStore::for_settings(&settings)?;
    let mut facts = synthetic::lucia_facts();
    facts["facts"] = json!([hfe(26_092_913, "G", "A"), hfe(26_091_128, "C", "G")]);
    import(&mut c, &blobs, (fam.household_id, lucia), &facts, &[]).await?;
    facts["subject"]["sample_id"] = json!("CARMEN");
    import(&mut c, &blobs, (fam.household_id, carmen), &facts, &[]).await?;
    hfe_release(&db, &settings, dir.path(), 1, "Benign").await?;
    let was = inbox(&db, carmen).await?;
    assert_eq!((was.len(), inbox(&db, lucia).await?.len()), (1, 1), "{was:?}");
    as_an_older_app(&mut c).await?;
    drop(c);
    let on_file = lines_and_alerts(&db).await?;
    let alerts = on_file.1.iter().filter(|r| r["kind"] == "genome_reinterpretation");
    assert_eq!(alerts.count(), 2, "one alert for each person: {on_file:?}");
    let archive = ownhealth_ops::backup(&settings, &dir.path().join("staging")).await?;
    let key = settings.secrets_key.clone();
    let (new_db, new_settings) = fresh(&dir.path().join("fresh"), key, &settings.keyring_path()).await?;
    let report = ownhealth_ops::restore(&new_settings, &archive).await?;
    assert_eq!(report["ok"], true, "{report:#}");
    ownhealth_core::migrate::migrate_embedded(&new_db.pool).await?;
    assert_eq!(lines_and_alerts(&new_db).await?, on_file);
    assert_eq!(inbox(&new_db, carmen).await?, was);
    assert!(inbox(&new_db, lucia).await?.is_empty());
    sqlx::query("update profile set birth_date = '1990-01-01' where id = $1")
        .bind(lucia)
        .execute(&new_db.pool)
        .await?;
    assert_eq!(inbox(&new_db, lucia).await?.len(), 1, "of age");
    Ok(())
}

/// Each ClinVar change on file, and each alert with its state.
async fn lines_and_alerts(db: &TestDb) -> anyhow::Result<(Vec<Value>, Vec<Value>)> {
    let mut out = Vec::new();
    for table in ["genome_event", "review_item"] {
        let sql = format!("select to_jsonb(t) from {table} t order by t.id");
        out.push(sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_all(&db.pool).await?);
    }
    let alerts = out.pop().unwrap_or_default();
    Ok((out.pop().unwrap_or_default(), alerts))
}

/// Leave the database as an app from before migration 1929 has it.
async fn as_an_older_app(c: &mut sqlx::PgConnection) -> R {
    sqlx::raw_sql(
        "delete from review_item r using clinvar_alert a where a.item_id = r.id and a.minor; \
         delete from genome_event e using genome_event_reader r where r.event_id = e.id and r.minor; \
         drop table clinvar_alert, genome_event_reader, clinvar_finding_state, clinvar_finding_baseline; \
         delete from schema_migrations where version = 1929",
    )
    .execute(c)
    .await?;
    Ok(())
}
