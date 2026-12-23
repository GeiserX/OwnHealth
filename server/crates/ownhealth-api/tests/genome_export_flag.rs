//! The profile archive leaves out a finding that is sensitive only for a site it cites (#555), with its ClinVar
//! change, while the switch for sensitive genome results is off. All data is made up.

use std::io::{Cursor, Read};

use ownhealth_core::Runtime;
use ownhealth_core::access::{Principal, effective_permission, set_genome_switches};
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, ingest, synthetic};
use ownhealth_ops::export::{ExportReach, export_profile_for};
use serde_json::{Value, json};
use uuid::Uuid;

type R = anyhow::Result<()>;

/// What the finding that cites a withheld site leaves in an archive: its text and its ClinVar change.
const MIXED: [&str; 2] = ["MIXED-TEXT", "MIXED-CHANGE"];
/// The same of a finding that cites no such site.
const PLAIN: [&str; 2] = ["PLAIN-TEXT", "PLAIN-CHANGE"];

struct Env {
    db: TestDb,
    _dir: tempfile::TempDir,
    rt: Runtime,
    fam: Family,
}

/// A made-up genome: the CYP2C19 finding cites an APOE site too, the CYP2D6 one does not.
fn genome() -> Value {
    let mut doc = synthetic::sam_facts();
    for f in doc["facts"].as_array_mut().into_iter().flatten() {
        if f["gene"] == "CYP2D6" {
            f["summary"] = json!(PLAIN[0]);
        }
        if f["gene"] == "CYP2C19" {
            f["summary"] = json!(MIXED[0]);
            if let Some(sites) = f["variants"].as_array_mut() {
                sites.push(json!({
                    "chrom": "chr19", "pos": 44_908_684, "ref": "T", "alt": "C", "rsid": "rs429358",
                    "vrs_id": synthetic::vrs_id("chr19", 44_908_684, "T", "C"),
                    "genotype": {"call_state": "alt", "gt": "0/1", "zygosity": "het"},
                }));
            }
        }
    }
    doc
}

fn mixed_id() -> String {
    fact_id("pgx", "CYP2C19", "CYP2C19")
}

fn plain_id() -> String {
    fact_id("pgx", "CYP2D6", "CYP2D6")
}

/// Alex's genome, imported, with the switch off.
async fn env() -> anyhow::Result<Env> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let rt = Runtime::with_pool(db.settings(dir.path())?, db.pool.clone())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let alex = fam.profile("alex");
    let name = "genome-facts.json";
    synthetic::seed_genome(&mut c, &rt.blobs, fam.household_id, alex, &genome(), &[], name, None).await?;
    set_genome_switches(&mut c, alex, Some(false), Some(false)).await?;
    drop(c);
    Ok(Env { db, _dir: dir, rt, fam })
}

impl Env {
    /// A ClinVar change of each finding, with the flag its finding has now, as a comparison writes it.
    async fn changes(&self) -> R {
        for (variation, fact, text) in [(999_001_i64, mixed_id(), MIXED[1]), (999_002, plain_id(), PLAIN[1])] {
            let written = sqlx::query(
                "insert into genome_event (profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, \
                 carrier, old, new, release_from, release_to, alerted, fact_id) select profile_id, dataset_id, $2, \
                 'significance_changed', gene, sensitive, false, false, '{}', $3, '2026-10-05', '2026-10-12', false, \
                 fact_id from genome_finding where fact_id = $1",
            )
            .bind(fact)
            .bind(variation)
            .bind(json!({"class": "plp", "stars": 2, "text": text}))
            .execute(&self.db.pool)
            .await?;
            assert_eq!(written.rows_affected(), 1);
        }
        Ok(())
    }

    /// Every entry of the archive the owner gets, as text.
    async fn archive(&self) -> anyhow::Result<String> {
        let mut c = self.db.pool.acquire().await?;
        let alex: Uuid = self.fam.profile("alex");
        let owner = Principal::session(self.fam.user("alex"), self.fam.household_id);
        let reach = ExportReach::of(&effective_permission(&mut c, &owner, alex).await?);
        let mut out = Cursor::new(Vec::new());
        export_profile_for(&mut c, &self.rt.blobs, alex, &mut out, "zip", reach).await?;
        let mut zip = zip::ZipArchive::new(Cursor::new(out.into_inner()))?;
        let mut all = String::new();
        for i in 0..zip.len() {
            let mut bytes = Vec::new();
            zip.by_index(i)?.read_to_end(&mut bytes)?;
            all.push_str(&String::from_utf8_lossy(&bytes));
            all.push('\n');
        }
        Ok(all)
    }
}

/// Assert that the archive holds the finding of no withheld site, and the mixed one only if `mixed`.
fn assert_holds(all: &str, mixed: bool, when: &str) {
    for trace in [plain_id().as_str(), PLAIN[0], PLAIN[1]] {
        assert!(all.contains(trace), "{when}: the archive lost {trace}");
    }
    for trace in [mixed_id().as_str(), MIXED[0], MIXED[1]] {
        assert_eq!(all.contains(trace), mixed, "{when}: {trace} in the archive");
    }
}

#[tokio::test]
async fn an_archive_leaves_out_a_finding_that_cites_a_withheld_site() -> R {
    let e = env().await?;
    e.changes().await?;
    assert_holds(&e.archive().await?, false, "the switch is off");
    {
        let mut c = e.db.pool.acquire().await?;
        set_genome_switches(&mut c, e.fam.profile("alex"), Some(true), Some(false)).await?;
    }
    assert_holds(&e.archive().await?, true, "the switch is on");
    Ok(())
}

/// A finding and its change stored by an earlier version have no flag. After the check at the start, the archive
/// leaves out both.
#[tokio::test]
async fn an_archive_after_the_check_at_the_start_leaves_out_what_was_stored_before_the_rule() -> R {
    let e = env().await?;
    let mut tx = e.db.pool.begin().await?;
    for sql in [
        "alter table genome_finding disable trigger genome_finding_lifecycle",
        "update genome_finding set sensitive = false where gene = 'CYP2C19'",
        "alter table genome_finding enable trigger genome_finding_lifecycle",
    ] {
        sqlx::query(sql).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    e.changes().await?;
    assert_holds(&e.archive().await?, true, "stored before the rule");
    ingest::recheck_stored_flags(&e.db.pool).await?;
    assert_holds(&e.archive().await?, false, "after the check");
    Ok(())
}
