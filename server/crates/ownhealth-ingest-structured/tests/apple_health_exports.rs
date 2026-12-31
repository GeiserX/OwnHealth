//! Several Apple Health exports of one person (#683, #685). The first one stores what they share, so when it
//! leaves the profile the others are read again and the profile keeps every reading and clinical record they
//! hold. What a person withdrew, corrected or dismissed stays as they left it.
//!
//! All data is made up.

mod common;

use std::io::{Cursor, Write};
use std::sync::Arc;

use common::{Env, R, ZIP, backend, correct_identity, family, store_doc};
use ownhealth_core::blobs::{BlobOwner, HOLD_JOB, REMOVE_UPLOAD_JOB, queue_removal, sha256_of};
use ownhealth_core::demo::Family;
use ownhealth_core::documents::{
    DROP_MOVED_JOB, LEFT_WITH_EXPORT, RETRACTED_WITH_DOCUMENT, StoredFile, dispatch_upload, document_is_sensitive,
};
use ownhealth_core::jobs::{self, JobContext, JobError};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, supersede_record};
use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, demo_clinical, ecg_csv};
use ownhealth_ingest_structured::apple_health::{BirthDates, confirm_birth_date, import_apple_health};
use ownhealth_ingest_structured::retract::retract_document_facts_as_system;
use serde_json::{Value, json};
use uuid::Uuid;
use zip::write::SimpleFileOptions;

const JOB: &str = "import.apple_health";
/// Alex's birth date, for an export with clinical records: without it they wait for a person.
const BORN: Option<&str> = Some("1979-05-14");
/// The ECG document that `ecgs` lists for no parent.
const NOBODY: &str = "";

/// An export with one step count per hour of `hours` (6 November 2026, the hour is also the value), the
/// clinical records and the numbered ECGs. `born` is the birth date it names, if any.
fn export(hours: &[u32], clinical: &[Value], ecgs: &[usize], born: Option<&str>) -> anyhow::Result<Vec<u8>> {
    let me = born.map_or_else(String::new, |d| {
        format!(" HKCharacteristicTypeIdentifierDateOfBirth=\"{d}\"")
    });
    let records: String = hours
        .iter()
        .map(|h| {
            format!(
                " <Record type=\"HKQuantityTypeIdentifierStepCount\" sourceName=\"x\" unit=\"count\" \
                 device=\"&lt;&lt;HKDevice: 0x1&gt;, name:iPhone, model:iPhone&gt;\" \
                 startDate=\"2026-11-06 {h:02}:00:00 +0100\" endDate=\"2026-11-06 {h:02}:05:00 +0100\" value=\"{h}\"/>\n"
            )
        })
        .collect();
    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default();
    z.start_file("apple_health_export/export.xml", opts)?;
    z.write_all(
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<HealthData locale=\"es_ES\">\n \
             <ExportDate value=\"2026-11-07 08:00:00 +0100\"/>\n <Me{me}/>\n{records}</HealthData>\n"
        )
        .as_bytes(),
    )?;
    for (n, r) in clinical.iter().enumerate() {
        z.start_file(format!("apple_health_export/clinical-records/r{n}.json"), opts)?;
        z.write_all(serde_json::to_string(r)?.as_bytes())?;
    }
    for n in ecgs {
        z.start_file(format!("apple_health_export/electrocardiograms/ecg_{n}.csv"), opts)?;
        z.write_all(ecg_csv(&ExportSpec::default(), *n).as_bytes())?;
    }
    Ok(z.finish()?.into_inner())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Leaves {
    Withdrawn,
    Moved,
}

struct Case {
    env: Env,
    fam: Family,
    ctx: JobContext,
}

impl Case {
    async fn new() -> anyhow::Result<Case> {
        let env = Env::new().await?;
        ownhealth_ingest_pdf::register();
        ownhealth_auth::household::register();
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        tx.commit().await?;
        let settings = Arc::new(env.db.settings(env.dir.path())?);
        let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
        Ok(Case { env, fam, ctx })
    }

    /// Stores an export on Alex's profile and imports it.
    async fn import(&self, name: &str, bytes: &[u8]) -> anyhow::Result<Uuid> {
        let mut tx = self.env.tx().await?;
        let doc = store_doc(&mut tx, &self.env.blobs, &self.fam, "alex", bytes, name, ZIP).await?;
        import_apple_health(&mut tx, &self.env.blobs, doc).await?;
        tx.commit().await?;
        Ok(doc)
    }

    /// A person uploads the file on Alex's profile. Its import waits as a job.
    async fn send(&self, name: &str, bytes: &[u8]) -> R {
        let alex = self.fam.profile("alex");
        let file = StoredFile {
            filename: name.into(),
            sha256: self.env.blobs.put_bytes(BlobOwner::Profile(alex), bytes)?,
            size: bytes.len() as i64,
        };
        let mut tx = self.env.tx().await?;
        dispatch_upload(&mut tx, &self.env.blobs, self.fam.household_id, alex, &[file], None).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The files of the active documents on a profile, as its own key opens them.
    async fn files(&self, slug: &str) -> anyhow::Result<Vec<Vec<u8>>> {
        let owner = BlobOwner::Profile(self.fam.profile(slug));
        let shas: Vec<String> = sqlx::query_scalar(
            "select encode(blob_sha256, 'hex') from document where profile_id = $1 and status = 'active'",
        )
        .bind(self.fam.profile(slug))
        .fetch_all(&self.env.db.pool)
        .await?;
        let mut files = Vec::new();
        for sha in shas {
            files.push(self.env.blobs.get_bytes(owner, &sha)?);
        }
        files.sort();
        Ok(files)
    }

    /// A person withdraws the document and types `reason`: what the route does, in its order.
    async fn withdraw(&self, doc: Uuid, reason: &str) -> R {
        let mut tx = self.env.tx().await?;
        let why = format!("{RETRACTED_WITH_DOCUMENT}{reason}");
        retract_document_facts_as_system(&mut tx, doc, &why).await?;
        sqlx::query("update document set status = 'retracted', status_reason = $2 where id = $1")
            .bind(doc)
            .bind(reason)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The document leaves Alex's profile.
    async fn leave(&self, doc: Uuid, how: Leaves) -> R {
        let mut tx = self.env.tx().await?;
        match how {
            Leaves::Withdrawn => {
                drop(tx);
                return self.withdraw(doc, "wrong person").await;
            }
            Leaves::Moved => {
                let (lucia, user) = (self.fam.profile("lucia"), self.fam.user("alex"));
                ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &self.env.blobs, doc, lucia, user, None)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Runs every waiting Apple Health import.
    async fn run(&self) -> R {
        jobs::drain(&self.ctx, "core", 20, Some(&[JOB.to_string()])).await?;
        Ok(())
    }

    async fn claim(&self) -> anyhow::Result<jobs::Job> {
        jobs::claim(&self.env.db.pool, "core", &self.ctx.worker_id, Some(&[JOB.to_string()]))
            .await?
            .ok_or_else(|| anyhow::anyhow!("no Apple Health import is waiting"))
    }

    async fn work(&self, job: &jobs::Job) -> R {
        let handler = jobs::handler_for(JOB).expect("import handler");
        handler(self.ctx.clone(), job.clone()).await?;
        Ok(())
    }

    /// The worker of `job` is gone: its lease ends and the reaper takes it.
    async fn reap(&self, job: &jobs::Job) -> anyhow::Result<String> {
        sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
            .bind(job.id)
            .execute(&self.env.db.pool)
            .await?;
        jobs::reap_expired(&self.env.db.pool).await?;
        Ok(sqlx::query_scalar("select state from job where id = $1")
            .bind(job.id)
            .fetch_one(&self.env.db.pool)
            .await?)
    }

    /// The readings on a profile: the value and the export that holds it.
    async fn readings(&self, slug: &str) -> anyhow::Result<Vec<(i64, Uuid)>> {
        Ok(sqlx::query_as(
            "select v::bigint, document_id from wearable_sample where profile_id = $1 order by v, document_id",
        )
        .bind(self.fam.profile(slug))
        .fetch_all(&self.env.db.pool)
        .await?)
    }

    /// The daily step total the charts read.
    async fn steps(&self, slug: &str) -> anyhow::Result<f64> {
        Ok(sqlx::query_scalar(
            "select coalesce(sum(v_sum), 0)::float8 from wearable_rollup \
             where profile_id = $1 and metric = 'steps' and bucket = 'day'",
        )
        .bind(self.fam.profile(slug))
        .fetch_one(&self.env.db.pool)
        .await?)
    }

    /// The ECG documents on a profile: status and the export that brought it.
    async fn ecgs(&self, slug: &str) -> anyhow::Result<Vec<(String, String)>> {
        Ok(sqlx::query_as(
            "select status, coalesce(flags->>'parent_document', '') from document \
             where profile_id = $1 and doc_type = 'ecg' order by id",
        )
        .bind(self.fam.profile(slug))
        .fetch_all(&self.env.db.pool)
        .await?)
    }

    async fn ecg_id(&self) -> anyhow::Result<Uuid> {
        Ok(sqlx::query_scalar("select id from document where doc_type = 'ecg'")
            .fetch_one(&self.env.db.pool)
            .await?)
    }

    /// The imported versions in a table of clinical records: status and the export that brought it.
    async fn versions(&self, table: &str, slug: &str) -> anyhow::Result<Vec<(String, Uuid)>> {
        let sql = format!(
            "select f.status, s.document_id from {table} f join src s on s.id = f.src_id \
             where f.profile_id = $1 and s.document_id is not null order by f.status, s.document_id"
        );
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(self.fam.profile(slug))
            .fetch_all(&self.env.db.pool)
            .await?)
    }

    /// The one version of a table that a reader of Alex's profile sees.
    async fn on_file(&self, table: &str) -> anyhow::Result<Uuid> {
        let sql =
            format!("select id from {table} where profile_id = $1 and status in ('current', 'provisional') limit 2");
        let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(self.fam.profile("alex"))
            .fetch_all(&self.env.db.pool)
            .await?;
        let [id] = ids[..] else {
            anyhow::bail!("{table}: {} on file", ids.len());
        };
        Ok(id)
    }

    /// A person corrects the medicine by hand.
    async fn correct_medicine(&self, name: &str) -> R {
        let (alex, old) = (self.fam.profile("alex"), self.on_file("medication_statement").await?);
        let corrected = RecordIn::from_json("medication", json!({"profile_id": alex, "name": name}))?;
        let by_hand = SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(self.fam.user("alex")))
        };
        let mut conn = self.env.db.pool.acquire().await?;
        let src = SrcRef::New(by_hand);
        supersede_record(&mut conn, old, &corrected, &src, "person", "typing error").await?;
        Ok(())
    }

    /// The names of the medicines on Alex's profile.
    async fn medicines(&self) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "select name from medication_statement where profile_id = $1 and status in ('current', 'provisional')",
        )
        .bind(self.fam.profile("alex"))
        .fetch_all(&self.env.db.pool)
        .await?)
    }

    /// The labels of the one version of a table that is on Alex's profile, and the export that brought it.
    async fn labels(&self, table: &str) -> anyhow::Result<(Vec<String>, Uuid)> {
        let sql =
            format!("select f.sensitivity, s.document_id from {table} f join src s on s.id = f.src_id where f.id = $1");
        Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(self.on_file(table).await?)
            .fetch_one(&self.env.db.pool)
            .await?)
    }

    /// Whether the file of a document needs the right to sensitive records.
    async fn closed(&self, doc: Uuid) -> anyhow::Result<bool> {
        let mut conn = self.env.db.pool.acquire().await?;
        Ok(document_is_sensitive(&mut conn, doc).await?)
    }

    /// A person approves everything that waits.
    async fn approve(&self) -> R {
        let mut tx = self.env.tx().await?;
        let waiting: Vec<Uuid> = sqlx::query_scalar("select id from review_item where status = 'open'")
            .fetch_all(&mut *tx)
            .await?;
        for item in waiting {
            ownhealth_core::review::accept(&mut tx, item, self.fam.user("alex"), None).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Alex's hospital sent `old`, and then `new`, which a person approved. The export with `old` leaves, and then the
    /// first one with `new`, which is the source of the record. A second export that holds `new` names the birth date
    /// `born`. It is read again. The two exports with `new`.
    async fn newer_version_left(&self, old: &Value, new: &Value, born: Option<&str>) -> anyhow::Result<(Uuid, Uuid)> {
        let sender = patient_of("urn:synthetic-hospital");
        let sent = |hour: u32, record: &Value, born| export(&[hour], &[sender.clone(), record.clone()], &[], born);
        let oldest = self.import("oldest.zip", &sent(7, old, None)?).await?;
        self.approve().await?;
        let first = self.import("first.zip", &sent(8, new, BORN)?).await?;
        assert_eq!(self.open_items().await?, 1, "the newer version waits");
        self.approve().await?;
        self.leave(oldest, Leaves::Withdrawn).await?;
        self.run().await?;
        let later = self.import("later.zip", &sent(9, new, born)?).await?;
        assert_eq!(self.open_items().await?, 0, "the later export brings nothing new");
        self.leave(first, Leaves::Withdrawn).await?;
        self.run().await?;
        Ok((first, later))
    }

    async fn flags(&self, doc: Uuid) -> anyhow::Result<Value> {
        Ok(sqlx::query_scalar("select flags from document where id = $1")
            .bind(doc)
            .fetch_one(&self.env.db.pool)
            .await?)
    }

    async fn open_items(&self) -> anyhow::Result<i64> {
        Ok(
            sqlx::query_scalar("select count(*) from review_item where status = 'open'")
                .fetch_one(&self.env.db.pool)
                .await?,
        )
    }

    /// How many second readings of `doc` were ever queued.
    async fn queued_again(&self, doc: Uuid) -> anyhow::Result<i64> {
        Ok(
            sqlx::query_scalar("select count(*) from job where starts_with(dedupe_key, $1)")
                .bind(format!("{JOB}:reimport:{doc}"))
                .fetch_one(&self.env.db.pool)
                .await?,
        )
    }
}

/// Case 1. The issue itself, for both ways an export leaves.
#[tokio::test]
async fn the_later_export_brings_back_what_it_shares_with_the_one_that_left() -> R {
    for how in [Leaves::Withdrawn, Leaves::Moved] {
        let c = Case::new().await?;
        let first = c.import("first.zip", &export(&[8, 9], &[], &[], None)?).await?;
        let later = c.import("later.zip", &export(&[8, 9, 10], &[], &[], None)?).await?;
        assert_eq!(c.readings("alex").await?, [(8, first), (9, first), (10, later)]);
        c.leave(first, how).await?;
        c.run().await?;
        assert_eq!(
            c.readings("alex").await?,
            [(8, later), (9, later), (10, later)],
            "{how:?}"
        );
        assert_eq!(c.steps("alex").await?, 27.0, "{how:?}");
        let moved: &[(i64, Uuid)] = if how == Leaves::Moved {
            &[(8, first), (9, first)]
        } else {
            &[]
        };
        assert_eq!(c.readings("lucia").await?, moved, "{how:?}");
        assert_eq!(c.open_items().await?, 0, "{how:?}: nobody is asked");
    }
    Ok(())
}

/// Case 2. The second reading leaves the clinical records alone: one that a person withdrew, corrected or
/// dismissed does not come back, and the others are not stored twice.
#[tokio::test]
async fn a_second_reading_leaves_clinical_records_as_the_person_left_them() -> R {
    let c = Case::new().await?;
    let (alex, user) = (c.fam.profile("alex"), c.fam.user("alex"));
    let mut clinical = demo_clinical("Alex");
    clinical.push(
        json!({"resourceType": "CarePlan", "id": "ah-alex-plan", "status": "active", "intent": "plan",
        "subject": {"reference": "Patient/1"}, "title": "Made-up plan"}),
    );
    let first = c.import("first.zip", &export(&[8], &[], &[], None)?).await?;
    let later = c.import("later.zip", &export(&[8, 9], &clinical, &[], BORN)?).await?;
    let pool = &c.env.db.pool;
    let mut conn = pool.acquire().await?;

    let ferritin: Uuid = sqlx::query_scalar("select id from observation where profile_id = $1 and loinc = '2276-4'")
        .bind(alex)
        .fetch_one(&mut *conn)
        .await?;
    ownhealth_core::lifecycle::retract(&mut conn, "observation", ferritin, "not my result").await?;
    let medicine: Uuid = sqlx::query_scalar("select id from medication_statement where profile_id = $1")
        .bind(alex)
        .fetch_one(&mut *conn)
        .await?;
    let corrected = RecordIn::from_json(
        "medication",
        json!({"profile_id": alex, "name": "Cetirizine 5 mg tablet"}),
    )?;
    let by_hand = SrcIn {
        profile_id: Some(alex),
        ..SrcIn::manual(Some(user))
    };
    supersede_record(
        &mut conn,
        medicine,
        &corrected,
        &SrcRef::New(by_hand),
        "person",
        "typing error",
    )
    .await?;
    let plan: Uuid = sqlx::query_scalar("select id from review_item where document_id = $1 and status = 'open'")
        .bind(later)
        .fetch_one(&mut *conn)
        .await?;
    ownhealth_core::review::dismiss(&mut conn, plan, user, Some("not needed")).await?;
    drop(conn);

    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    // the second reading did run
    assert_eq!(c.readings("alex").await?, [(8, later), (9, later)]);
    let results: Vec<String> = sqlx::query_scalar("select status from observation where profile_id = $1")
        .bind(alex)
        .fetch_all(pool)
        .await?;
    assert_eq!(results, ["retracted"], "the withdrawn result came back");
    let medicines: Vec<String> = sqlx::query_scalar(
        "select name from medication_statement where profile_id = $1 and status in ('current', 'provisional')",
    )
    .bind(alex)
    .fetch_all(pool)
    .await?;
    assert_eq!(
        medicines,
        ["Cetirizine 5 mg tablet"],
        "the corrected medicine has a second row"
    );
    assert_eq!(c.open_items().await?, 0, "the dismissed item came back");
    Ok(())
}

/// Case 3. Two exports hold the same ECG and share no reading. When the first leaves, the ECG stays on the
/// profile as one document with its file, its date and what the person noted on it. From then on it belongs
/// to the later export and leaves with it. When the first one moves, the other profile has the ECG once too.
#[tokio::test]
async fn a_shared_ecg_stays_as_one_document_and_goes_over_to_the_later_export() -> R {
    for how in [Leaves::Withdrawn, Leaves::Moved] {
        let c = Case::new().await?;
        let (alex, pool) = (c.fam.profile("alex"), &c.env.db.pool);
        let first = c.import("first.zip", &export(&[], &[], &[1], None)?).await?;
        let later = c.import("later.zip", &export(&[9], &[], &[1], None)?).await?;
        assert_eq!(c.ecgs("alex").await?, [("active".to_string(), first.to_string())]);
        let ecg = c.ecg_id().await?;
        sqlx::query(
            "update document set title = 'After the run', report_date = '2026-11-05', \
             flags = flags || '{\"sensitive\": 1}' where id = $1",
        )
        .bind(ecg)
        .execute(pool)
        .await?;
        let noted = "select jsonb_build_array(title, report_date, flags->'sensitive', collected_at, filename) \
                     from document where id = $1";
        let before: Value = sqlx::query_scalar(noted).bind(ecg).fetch_one(pool).await?;

        c.leave(first, how).await?;
        // a removal of the file that runs while the ECG is withdrawn leaves it
        let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
            .bind(ecg)
            .fetch_one(pool)
            .await?;
        queue_removal(&mut *pool.acquire().await?, c.fam.household_id, alex, &sha).await?;
        let removed = jobs::drain(&c.ctx, "core", 20, Some(&[REMOVE_UPLOAD_JOB.to_string()])).await?;
        assert!(removed > 0, "{how:?}: no removal ran");
        assert!(c.env.blobs.exists(BlobOwner::Profile(alex), &sha), "{how:?}");

        c.run().await?;
        assert_eq!(
            c.ecgs("alex").await?,
            [("active".to_string(), later.to_string())],
            "{how:?}"
        );
        let after: Value = sqlx::query_scalar(noted).bind(ecg).fetch_one(pool).await?;
        assert_eq!(after, before, "{how:?}");
        assert!(!c.env.blobs.get_bytes(BlobOwner::Profile(alex), &sha)?.is_empty());
        let elsewhere = match how {
            Leaves::Withdrawn => vec![],
            Leaves::Moved => vec![("active".to_string(), first.to_string())],
        };
        assert_eq!(c.ecgs("lucia").await?, elsewhere, "{how:?}");

        c.leave(later, Leaves::Withdrawn).await?;
        c.run().await?;
        assert_eq!(
            c.ecgs("alex").await?,
            [("retracted".to_string(), later.to_string())],
            "{how:?}"
        );
        assert_eq!(c.ecgs("lucia").await?, elsewhere, "{how:?}");
    }
    Ok(())
}

/// Case 4. An ECG that a person withdrew on its own stays withdrawn, whatever reason they typed: also one that
/// reads as if it had left with an export.
#[tokio::test]
async fn an_ecg_the_person_withdrew_stays_withdrawn() -> R {
    let as_if_withdrawn = format!("{RETRACTED_WITH_DOCUMENT}wrong person");
    for typed in [
        "not mine",
        "document moved to another profile",
        as_if_withdrawn.as_str(),
    ] {
        let c = Case::new().await?;
        let first = c.import("first.zip", &export(&[8], &[], &[1], None)?).await?;
        let later = c.import("later.zip", &export(&[8, 9], &[], &[1], None)?).await?;
        c.withdraw(c.ecg_id().await?, typed).await?;
        c.leave(first, Leaves::Withdrawn).await?;
        c.run().await?;
        assert_eq!(c.readings("alex").await?, [(8, later), (9, later)], "{typed}");
        assert_eq!(
            c.ecgs("alex").await?,
            [("retracted".to_string(), first.to_string())],
            "{typed}"
        );
    }
    Ok(())
}

/// Case 5. An ECG that a person moved to another profile is not filed on the old one again.
#[tokio::test]
async fn an_ecg_the_person_moved_away_is_not_filed_again() -> R {
    let c = Case::new().await?;
    let first = c.import("first.zip", &export(&[8], &[], &[1], None)?).await?;
    let later = c.import("later.zip", &export(&[8, 9], &[], &[1], None)?).await?;
    c.leave(c.ecg_id().await?, Leaves::Moved).await?;
    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(c.readings("alex").await?, [(8, later), (9, later)]);
    assert!(c.ecgs("alex").await?.is_empty());
    Ok(())
}

/// Case 6. An ECG that the person uploaded as a file of its own belongs to no export: it stays through both.
#[tokio::test]
async fn an_ecg_uploaded_on_its_own_never_becomes_an_exports() -> R {
    let c = Case::new().await?;
    let mut tx = c.env.tx().await?;
    let csv = ecg_csv(&ExportSpec::default(), 1);
    let own = store_doc(
        &mut tx,
        &c.env.blobs,
        &c.fam,
        "alex",
        csv.as_bytes(),
        "ecg.csv",
        "text/csv",
    )
    .await?;
    sqlx::query("update document set doc_type = 'ecg' where id = $1")
        .bind(own)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let first = c.import("first.zip", &export(&[8], &[], &[1], None)?).await?;
    c.import("later.zip", &export(&[8, 9], &[], &[1], None)?).await?;
    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(c.ecgs("alex").await?, [("active".to_string(), NOBODY.to_string())]);
    Ok(())
}

/// Case 7. The person was matched to the later export when it was imported. A birth date corrected since
/// neither refuses the second reading nor asks again, whether it is one day off or many.
#[tokio::test]
async fn a_birth_date_corrected_since_does_not_stop_the_second_reading() -> R {
    for born in ["1979-05-15", "1980-01-01"] {
        let c = Case::new().await?;
        let dob = Some("1979-05-14");
        let first = c.import("first.zip", &export(&[8], &[], &[], dob)?).await?;
        let later = c.import("later.zip", &export(&[8, 9], &[], &[], dob)?).await?;
        let mut conn = c.env.db.pool.acquire().await?;
        correct_identity(&mut conn, c.fam.profile("alex"), "male", born).await?;
        drop(conn);
        c.leave(first, Leaves::Withdrawn).await?;
        c.run().await?;
        assert_eq!(c.readings("alex").await?, [(8, later), (9, later)], "{born}");
        assert_eq!(c.open_items().await?, 0, "{born}");
    }
    Ok(())
}

/// Case 8. An export that waits for its owner to confirm the birth date was never imported, and a withdrawn
/// one is gone. Neither is read again.
#[tokio::test]
async fn an_export_that_waits_or_was_withdrawn_is_not_read_again() -> R {
    let c = Case::new().await?;
    let first = c.import("first.zip", &export(&[8], &[], &[], None)?).await?;
    let waits = c
        .import("waits.zip", &export(&[8, 9], &[], &[], Some("1979-05-13"))?)
        .await?;
    let gone = c.import("gone.zip", &export(&[8, 10], &[], &[], None)?).await?;
    assert_eq!(c.open_items().await?, 1);
    c.leave(gone, Leaves::Withdrawn).await?;
    c.leave(first, Leaves::Withdrawn).await?;
    assert_eq!((c.queued_again(waits).await?, c.queued_again(gone).await?), (0, 0));
    c.run().await?;
    assert!(c.readings("alex").await?.is_empty());
    assert_eq!(c.open_items().await?, 1, "the question to the owner stays, once");
    Ok(())
}

/// Case 9. The later export, or the whole profile, is withdrawn while its second reading waits: the job
/// ends done and stores nothing.
#[tokio::test]
async fn a_second_reading_that_comes_too_late_stores_nothing() -> R {
    for profile_too in [false, true] {
        let c = Case::new().await?;
        let first = c.import("first.zip", &export(&[8], &[], &[1], None)?).await?;
        let later = c.import("later.zip", &export(&[8, 9], &[], &[1], None)?).await?;
        c.leave(first, Leaves::Withdrawn).await?;
        assert_eq!(c.queued_again(later).await?, 1);
        if profile_too {
            let mut tx = c.env.tx().await?;
            ownhealth_auth::household::delete_profile(&mut tx, c.fam.profile("alex"))
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            tx.commit().await?;
        } else {
            c.leave(later, Leaves::Withdrawn).await?;
        }
        c.run().await?;
        assert!(c.readings("alex").await?.is_empty());
        assert!(!c.ecgs("alex").await?.iter().any(|(status, _)| status == "active"));
        let failed: i64 =
            sqlx::query_scalar("select count(*) from job where kind = $1 and state in ('dead', 'failed')")
                .bind(JOB)
                .fetch_one(&c.env.db.pool)
                .await?;
        assert_eq!(failed, 0, "profile too: {profile_too}");
    }
    Ok(())
}

/// Case 10. The server stops before or after the commit of the second reading. Both ways every reading is
/// there once at the end, and nobody is told of a failed import.
#[tokio::test]
async fn a_server_that_stops_during_the_second_reading_loses_nothing() -> R {
    for committed in [false, true] {
        let c = Case::new().await?;
        let first = c.import("first.zip", &export(&[8], &[], &[1], None)?).await?;
        let later = c.import("later.zip", &export(&[8, 9], &[], &[1], None)?).await?;
        c.leave(first, Leaves::Withdrawn).await?;
        let job = c.claim().await?;
        if committed {
            c.work(&job).await?;
        }
        let state = c.reap(&job).await?;
        assert_eq!(state, if committed { "done" } else { "queued" });
        sqlx::query("update job set run_after = now() where state = 'queued'")
            .execute(&c.env.db.pool)
            .await?;
        c.run().await?;
        assert_eq!(
            c.readings("alex").await?,
            [(8, later), (9, later)],
            "committed {committed}"
        );
        assert_eq!(c.ecgs("alex").await?, [("active".to_string(), later.to_string())]);
        assert_eq!(c.open_items().await?, 0);
    }
    Ok(())
}

/// Case 11. Another export leaves after a second reading saved its readings and before its job is marked
/// done. One more reading is queued behind it.
#[tokio::test]
async fn an_export_that_leaves_during_a_second_reading_causes_one_more() -> R {
    let c = Case::new().await?;
    let first = c.import("first.zip", &export(&[8], &[], &[], None)?).await?;
    let second = c.import("second.zip", &export(&[9], &[], &[], None)?).await?;
    let last = c.import("last.zip", &export(&[8, 9, 10], &[], &[], None)?).await?;
    c.leave(first, Leaves::Withdrawn).await?;
    let mut running = c.claim().await?;
    if running.payload["document_id"] != json!(last.to_string()) {
        // the reading of the second export holds nothing new: let it end
        c.work(&running).await?;
        jobs::complete(&c.env.db.pool, &running, &c.ctx.worker_id, None).await?;
        running = c.claim().await?;
    }
    assert_eq!(running.payload["document_id"], json!(last.to_string()));
    c.work(&running).await?;
    assert_eq!(c.readings("alex").await?, [(8, last), (9, second), (10, last)]);
    c.leave(second, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(c.readings("alex").await?, [(8, last), (9, last), (10, last)]);
    Ok(())
}

/// Case 12. A second reading that failed for good left the export without its import mark, and one review item
/// says so. The export is read again when another one leaves, and when the person sends the same file again. Both
/// ways it is a second reading: the clinical result that left with the first export comes back.
#[tokio::test]
async fn an_export_whose_second_reading_failed_is_read_at_the_next_chance() -> R {
    for sent_again in [false, true] {
        let c = Case::new().await?;
        failed_second_reading(&c, sent_again).await?;
    }
    Ok(())
}

async fn failed_second_reading(c: &Case, sent_again: bool) -> R {
    let clinical = demo_clinical("Alex");
    let file = export(&[8, 9, 10], &clinical, &[], BORN)?;
    let first = c.import("first.zip", &export(&[8], &clinical, &[], BORN)?).await?;
    let last = c.import("last.zip", &file).await?;
    let third = c.import("third.zip", &export(&[11], &[], &[], None)?).await?;
    c.leave(first, Leaves::Withdrawn).await?;
    for _ in 0..2 {
        let job = c.claim().await?;
        if job.payload["document_id"] == json!(last.to_string()) {
            let lost = JobError::permanent("made-up failure");
            jobs::fail(&c.env.db.pool, &job, &lost, &c.ctx.worker_id).await?;
        } else {
            c.work(&job).await?;
            jobs::complete(&c.env.db.pool, &job, &c.ctx.worker_id, None).await?;
        }
    }
    assert!(c.flags(last).await?.get("import").is_none());
    // it is an ordinary document, no import of it waits or runs, and one item says that the import failed
    let (status, open_jobs, items): (String, i64, i64) = sqlx::query_as(
        "select status, (select count(*) from job where payload->>'document_id' = d.id::text \
           and state in ('queued', 'running', 'failed')), \
         (select count(*) from review_item where document_id = d.id and kind = 'job_failed' and status = 'open') \
         from document d where id = $1",
    )
    .bind(last)
    .fetch_one(&c.env.db.pool)
    .await?;
    assert_eq!((status.as_str(), open_jobs, items), ("active", 0, 1));
    let mut held = vec![(8, last), (9, last), (10, last)];
    if sent_again {
        c.send("last.zip", &file).await?;
        held.push((11, third));
    } else {
        c.leave(third, Leaves::Withdrawn).await?;
    }
    c.run().await?;
    assert_eq!(c.readings("alex").await?, held, "sent again: {sent_again}");
    assert!(c.flags(last).await?.get("import").is_some());
    assert_eq!(
        c.versions("observation", "alex").await?,
        [("current".to_string(), last), ("retracted".to_string(), first)],
        "sent again: {sent_again}"
    );
    Ok(())
}

/// Case 13. What is said afterwards: the job of the first import keeps its result, the export's import mark
/// tells of the second reading, and its details still name what the file holds.
#[tokio::test]
async fn the_second_reading_says_what_it_did_and_leaves_the_first_result() -> R {
    let c = Case::new().await?;
    let first = c.import("first.zip", &export(&[8], &[], &[], None)?).await?;
    let clinical = demo_clinical("Alex");
    let later = c.import("later.zip", &export(&[8, 9], &clinical, &[1], BORN)?).await?;
    let before = c.flags(later).await?;
    // one new reading and two clinical records
    assert_eq!(before["import"]["accepted"], json!(3));
    let upload: i64 = sqlx::query_scalar(
        "insert into job (queue, kind, payload, state, result) values ('core', $1, '{}', 'done', $2) returning id",
    )
    .bind(JOB)
    .bind(&before["import"])
    .fetch_one(&c.env.db.pool)
    .await?;
    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    let after = c.flags(later).await?;
    assert_eq!(after["import"]["accepted"], json!(1), "{after}");
    // the reading and the two clinical records: the number of entries read does not tell what was on file
    assert_eq!(after["import"]["reasons"], json!({"duplicate": 3}), "{after}");
    let held = |f: &Value| {
        (
            f["apple_health"]["clinical_records"].clone(),
            f["apple_health"]["ecg_documents"].clone(),
        )
    };
    assert_eq!(held(&after), held(&before));
    let (kept, again): (Value, Value) =
        sqlx::query_as("select (select result from job where id = $1), (select result from job where dedupe_key = $2)")
            .bind(upload)
            .bind(format!("{JOB}:reimport:{later}"))
            .fetch_one(&c.env.db.pool)
            .await?;
    assert_eq!(kept, before["import"]);
    assert_eq!(again, after["import"]);
    Ok(())
}

/// Case 14. A second reading that already waits is enough for the next export that leaves. It starts before
/// that withdrawal is saved, when the export it reads still has its import mark. It must wait and then read,
/// not answer that the export is already imported.
#[tokio::test]
async fn a_waiting_second_reading_that_starts_during_a_withdrawal_reads_after_it() -> R {
    let c = Case::new().await?;
    let first = c.import("first.zip", &export(&[8], &[], &[], None)?).await?;
    let last = c.import("last.zip", &export(&[8, 9, 10], &[], &[], None)?).await?;
    let key = format!("{JOB}:reimport:{last}");
    let mut conn = c.env.db.pool.acquire().await?;
    let payload = json!({"document_id": last.to_string()});
    let queued = jobs::enqueue(&mut conn, JOB, &payload, jobs::EnqueueOptions::dedupe(&key)).await?;
    assert!(queued.is_some());
    drop(conn);

    let mut tx = c.env.tx().await?;
    let why = format!("{RETRACTED_WITH_DOCUMENT}wrong person");
    retract_document_facts_as_system(&mut tx, first, &why).await?;
    sqlx::query("update document set status = 'retracted', status_reason = 'wrong person' where id = $1")
        .bind(first)
        .execute(&mut *tx)
        .await?;
    let job = c.claim().await?;
    let work = c.work(&job);
    tokio::pin!(work);
    let early = tokio::time::timeout(std::time::Duration::from_secs(3), &mut work).await;
    tx.commit().await?;
    match early {
        Ok(done) => done?,
        Err(_) => work.await?,
    }
    assert_eq!(c.queued_again(last).await?, 1, "the waiting job was enough");
    assert_eq!(c.readings("alex").await?, [(8, last), (9, last), (10, last)]);
    Ok(())
}

/// Case 15. The first of two exports with the same ECG moves to another profile. After every waiting job, also
/// the one that removes the old copies, each profile has the ECG once and can open its files. The old profile's
/// ECG keeps its date and what the person noted on it.
#[tokio::test]
async fn a_moved_export_leaves_each_profile_its_own_readable_ecg() -> R {
    let c = Case::new().await?;
    let pool = &c.env.db.pool;
    let (one, two) = (export(&[8], &[], &[1], None)?, export(&[8, 9], &[], &[1], None)?);
    let first = c.import("first.zip", &one).await?;
    let later = c.import("later.zip", &two).await?;
    let ecg = c.ecg_id().await?;
    sqlx::query("update document set title = 'After the run', report_date = '2026-11-05' where id = $1")
        .bind(ecg)
        .execute(pool)
        .await?;
    let noted = "select title, report_date::text, collected_at::text from document where id = $1";
    let before: (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as(noted).bind(ecg).fetch_one(pool).await?;
    assert!(before.2.is_some(), "the ECG has no recording date");

    c.leave(first, Leaves::Moved).await?;
    let kinds = [JOB, REMOVE_UPLOAD_JOB, DROP_MOVED_JOB].map(str::to_string);
    jobs::drain(&c.ctx, "core", 20, Some(&kinds)).await?;
    let (dropped, open): (i64, i64) = sqlx::query_as(
        "select count(*) filter (where kind = $1 and state = 'done'), \
         count(*) filter (where kind = any($2) and state <> 'done') from job",
    )
    .bind(DROP_MOVED_JOB)
    .bind(&kinds[..])
    .fetch_one(pool)
    .await?;
    assert_eq!((dropped, open), (1, 0), "the old copies were not removed");

    assert_eq!(c.ecgs("alex").await?, [("active".to_string(), later.to_string())]);
    assert_eq!(c.ecgs("lucia").await?, [("active".to_string(), first.to_string())]);
    let csv = ecg_csv(&ExportSpec::default(), 1).into_bytes();
    for (slug, zip) in [("alex", two), ("lucia", one)] {
        let mut files = vec![csv.clone(), zip];
        files.sort();
        assert!(c.files(slug).await? == files, "{slug} cannot open their files");
    }
    let after: (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as(noted).bind(ecg).fetch_one(pool).await?;
    assert_eq!(after, before);
    Ok(())
}

/// Case 16. An ECG left with an export and came back, by a second reading or because the person sent the ECG
/// itself. One the person sent belongs to no export: it stays when the export that first brought it comes and
/// leaves once more. Then the person withdraws it on its own. No later second reading brings it back.
#[tokio::test]
async fn an_ecg_that_came_back_and_was_then_withdrawn_stays_withdrawn() -> R {
    for sent in [false, true] {
        let c = Case::new().await?;
        let one = export(&[8], &[], &[1], None)?;
        let first = c.import("first.zip", &one).await?;
        let later = c.import("later.zip", &export(&[8, 9], &[], &[1], None)?).await?;
        c.import("third.zip", &export(&[8, 9, 10], &[], &[1], None)?).await?;
        let ecg = c.ecg_id().await?;
        c.leave(first, Leaves::Withdrawn).await?;
        if sent {
            let csv = ecg_csv(&ExportSpec::default(), 1);
            let mut tx = c.env.tx().await?;
            let again = store_doc(
                &mut tx,
                &c.env.blobs,
                &c.fam,
                "alex",
                csv.as_bytes(),
                "ecg.csv",
                "text/csv",
            )
            .await?;
            tx.commit().await?;
            assert_eq!(again, ecg);
            assert_eq!(c.ecgs("alex").await?, [("active".to_string(), NOBODY.to_string())]);
            assert_eq!(c.import("first.zip", &one).await?, first);
            c.leave(first, Leaves::Withdrawn).await?;
        } else {
            c.run().await?;
        }
        assert_eq!(c.ecgs("alex").await?[0].0, "active", "sent: {sent}");
        c.withdraw(ecg, "not mine").await?;
        if !sent {
            c.leave(later, Leaves::Withdrawn).await?;
        }
        c.run().await?;
        assert_eq!(
            c.readings("alex").await?.len(),
            3,
            "sent: {sent}: no second reading ran"
        );
        let status: Vec<String> = c.ecgs("alex").await?.into_iter().map(|(status, _)| status).collect();
        assert_eq!(status, ["retracted"], "sent: {sent}");
    }
    Ok(())
}

/// Case 17. An ECG that left before OwnHealth marked such documents stays withdrawn: its reason alone cannot
/// tell whether a person withdrew it.
#[tokio::test]
async fn an_ecg_that_left_without_the_mark_stays_withdrawn() -> R {
    let c = Case::new().await?;
    let first = c.import("first.zip", &export(&[8], &[], &[1], None)?).await?;
    let later = c.import("later.zip", &export(&[8, 9], &[], &[1], None)?).await?;
    c.leave(first, Leaves::Withdrawn).await?;
    let marked = sqlx::query("update document set flags = flags - $1 where doc_type = 'ecg' and flags ? $1")
        .bind(LEFT_WITH_EXPORT)
        .execute(&c.env.db.pool)
        .await?;
    assert_eq!(marked.rows_affected(), 1);
    c.run().await?;
    assert_eq!(c.readings("alex").await?, [(8, later), (9, later)]);
    assert_eq!(c.ecgs("alex").await?, [("retracted".to_string(), first.to_string())]);
    Ok(())
}

/// Case 18. The first import of a stored export, after a move or after its owner confirmed a birth date that is one
/// day off, stores the ECG file and then fails. No document names the file, so the next clean-up removes it. The
/// next run stores it again.
#[tokio::test]
async fn a_stored_export_whose_import_fails_leaves_no_ecg_file_behind() -> R {
    for moved in [true, false] {
        let c = Case::new().await?;
        let pool = &c.env.db.pool;
        let born = (!moved).then_some("1979-05-13");
        let doc = c.import("export.zip", &export(&[8], &[], &[1], born)?).await?;
        let slug = if moved {
            c.leave(doc, Leaves::Moved).await?;
            "lucia"
        } else {
            let mut tx = c.env.tx().await?;
            let item: Uuid =
                sqlx::query_scalar("select id from review_item where document_id = $1 and status = 'open'")
                    .bind(doc)
                    .fetch_one(&mut *tx)
                    .await?;
            let item = ownhealth_core::review::get_item(&mut tx, item)
                .await?
                .expect("birth date item");
            let shown = BirthDates {
                export: "1979-05-13".parse()?,
                profile: "1979-05-14".parse()?,
            };
            confirm_birth_date(&mut tx, &item, c.fam.user("alex"), shown).await?;
            tx.commit().await?;
            "alex"
        };
        let owner = BlobOwner::Profile(c.fam.profile(slug));
        let ecg = sha256_of(ecg_csv(&ExportSpec::default(), 1).as_bytes());
        assert!(
            !c.env.blobs.exists(owner, &ecg),
            "moved {moved}: the file came too early"
        );

        // the import's last write to the export fails, after the ECG was stored
        sqlx::raw_sql(
            "create function no_space() returns trigger language plpgsql as $$ begin \
             raise exception 'x' using errcode = 'disk_full'; end $$; \
             create trigger no_space before update on document for each row \
             when (new.flags ? 'apple_health') execute function no_space()",
        )
        .execute(pool)
        .await?;
        c.run().await?;
        assert!(
            c.env.blobs.exists(owner, &ecg),
            "moved {moved}: the failure came too early"
        );
        let ecgs = "select count(*) from document where profile_id = $1 and doc_type = 'ecg'";
        let named: i64 = sqlx::query_scalar(ecgs)
            .bind(c.fam.profile(slug))
            .fetch_one(pool)
            .await?;
        assert_eq!(named, 0, "moved {moved}: the import did not roll back");
        let removals = [HOLD_JOB, REMOVE_UPLOAD_JOB].map(str::to_string);
        jobs::drain(&c.ctx, "core", 20, Some(&removals)).await?;
        assert!(!c.env.blobs.exists(owner, &ecg), "moved {moved}: the ECG file stayed");

        sqlx::query("drop trigger no_space on document").execute(pool).await?;
        sqlx::query("update job set run_after = now() where kind = $1 and state = 'queued'")
            .bind(JOB)
            .execute(pool)
            .await?;
        c.run().await?;
        jobs::drain(&c.ctx, "core", 20, Some(&removals)).await?;
        assert_eq!(c.ecgs(slug).await?, [("active".to_string(), doc.to_string())]);
        assert!(
            c.env.blobs.exists(owner, &ecg),
            "moved {moved}: the finished import lost its ECG"
        );
    }
    Ok(())
}

/// Case 19. An export moves away after the job of its second reading read the file, and before that job's
/// transaction. The job holds the ECG for the old profile only, so it stores nothing on the new one. The import that
/// the move queued does.
#[tokio::test]
async fn a_second_reading_leaves_an_export_that_moved_meanwhile_to_its_own_import() -> R {
    let c = Case::new().await?;
    let pool = &c.env.db.pool;
    let first = c.import("first.zip", &export(&[8], &[], &[1], None)?).await?;
    let later = c.import("later.zip", &export(&[8, 9], &[], &[1], None)?).await?;
    c.leave(first, Leaves::Withdrawn).await?;
    let job = c.claim().await?;
    // the import's transaction starts with the job's row, after it read the file
    let mut gate = c.env.tx().await?;
    sqlx::query("select 1 from job where id = $1 for update")
        .bind(job.id)
        .execute(&mut *gate)
        .await?;
    let holder = backend(&mut gate).await?;
    let handler = jobs::handler_for(JOB).expect("import handler");
    let reading = tokio::spawn(handler(c.ctx.clone(), job.clone()));
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let waits = "select exists (select 1 from pg_stat_activity where datname = current_database() \
                     and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))";
        while !sqlx::query_scalar::<_, bool>(waits)
            .bind(holder)
            .fetch_one(pool)
            .await?
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    c.leave(later, Leaves::Moved).await?;
    gate.commit().await?;
    let answer = reading.await??.expect("an answer");
    assert_eq!(answer["reasons"]["not_assigned_or_retracted"], json!(1), "{answer}");
    assert!(c.readings("lucia").await?.is_empty());
    c.run().await?;
    assert_eq!(c.readings("lucia").await?, [(8, later), (9, later)]);
    assert_eq!(c.ecgs("lucia").await?, [("active".to_string(), later.to_string())]);
    Ok(())
}

/// A condition with the given year of onset, as a hospital sends it.
fn asthma(onset: &str) -> Value {
    json!({"resourceType": "Condition", "id": "ah-alex-asthma",
        "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
        "verificationStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
        "code": {"coding": [{"system": "http://snomed.info/sct", "code": "195967001", "display": "Asthma"}]},
        "onsetDateTime": onset})
}

/// Alex as the hospital `system` names them. It says who sent the records of an export.
fn patient_of(system: &str) -> Value {
    json!({"resourceType": "Patient", "id": "p1", "identifier": [{"system": system, "value": "synthetic-alex"}]})
}

/// The clinical records that the exports below share: a result, a medicine, a condition and a relative.
fn shared_records() -> Vec<Value> {
    let mut clinical = demo_clinical("Alex");
    clinical.push(asthma("2019-04"));
    clinical.push(
        json!({"resourceType": "FamilyMemberHistory", "id": "ah-alex-mother", "status": "completed",
        "name": "Synthetic Mother",
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
        "condition": [{"code": {"text": "Hay fever"}}]}),
    );
    clinical
}

/// Case 20, issue 685. Two exports share clinical records and no reading. When the first one leaves, each record
/// stays and names the later export. When the first one moves, the other profile has the records too.
#[tokio::test]
async fn i685_a_clinical_record_stays_when_a_later_export_holds_it() -> R {
    for how in [Leaves::Withdrawn, Leaves::Moved] {
        let c = Case::new().await?;
        if how == Leaves::Moved {
            // the export fits the other profile too: its birth date was the wrong one
            let mut conn = c.env.db.pool.acquire().await?;
            correct_identity(&mut conn, c.fam.profile("lucia"), "female", "1979-05-14").await?;
        }
        let first = c
            .import("first.zip", &export(&[], &shared_records(), &[], BORN)?)
            .await?;
        let later = c
            .import("later.zip", &export(&[9], &shared_records(), &[], BORN)?)
            .await?;
        let tables = ["observation", "medication_statement", "condition", "family_member"];
        for table in tables {
            let stored = c.versions(table, "alex").await?;
            assert_eq!(stored, [("current".to_string(), first)], "{how:?}: {table}");
        }
        c.leave(first, how).await?;
        c.run().await?;
        let mut wrong = Vec::new();
        for table in tables {
            let stored = c.versions(table, "alex").await?;
            if stored != [("current".to_string(), later), ("retracted".to_string(), first)] {
                wrong.push(format!("{table}: {stored:?}"));
            }
        }
        assert!(wrong.is_empty(), "{how:?}: the later export is {later}: {wrong:#?}");
        assert_eq!(c.open_items().await?, 0, "{how:?}: nobody is asked");
        if how == Leaves::Moved {
            for table in ["observation", "medication_statement", "condition"] {
                let stored = c.versions(table, "lucia").await?;
                assert_eq!(stored, [("current".to_string(), first)], "{table}");
            }
        }
    }
    Ok(())
}

/// Case 21. A person withdrew one shared record, corrected another and dismissed a third. All stay so when the first
/// export leaves, while the record that nobody touched stays on file.
#[tokio::test]
async fn i685_what_a_person_decided_about_a_shared_record_stays() -> R {
    let c = Case::new().await?;
    let mut clinical = shared_records();
    clinical.push(
        json!({"resourceType": "CarePlan", "id": "ah-alex-plan", "status": "active", "intent": "plan",
        "subject": {"reference": "Patient/1"}, "title": "Made-up plan"}),
    );
    let first = c.import("first.zip", &export(&[8], &clinical, &[], BORN)?).await?;
    let later = c.import("later.zip", &export(&[8, 9], &clinical, &[], BORN)?).await?;
    let mut conn = c.env.db.pool.acquire().await?;
    let result = c.on_file("observation").await?;
    ownhealth_core::lifecycle::retract(&mut conn, "observation", result, "not my result").await?;
    c.correct_medicine("Cetirizine 5 mg tablet").await?;
    // no export says who sent it, so each one asks about the plan
    let plans: Vec<Uuid> = sqlx::query_scalar("select id from review_item where status = 'open'")
        .fetch_all(&mut *conn)
        .await?;
    assert_eq!(plans.len(), 2);
    for plan in plans {
        ownhealth_core::review::dismiss(&mut conn, plan, c.fam.user("alex"), Some("not needed")).await?;
    }
    drop(conn);

    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(c.readings("alex").await?, [(8, later), (9, later)], "it was read again");
    assert_eq!(
        c.versions("observation", "alex").await?,
        [("retracted".to_string(), first)]
    );
    assert_eq!(c.medicines().await?, ["Cetirizine 5 mg tablet"]);
    assert_eq!(c.open_items().await?, 0, "the dismissed item came back");
    assert_eq!(
        c.versions("condition", "alex").await?,
        [("current".to_string(), later), ("retracted".to_string(), first)]
    );
    Ok(())
}

/// Case 22. A record came back once, and only then a person corrected or withdrew it. The version that left with the
/// first export does not come back a second time when another export leaves.
#[tokio::test]
async fn i685_a_record_that_came_back_follows_what_the_person_did_since() -> R {
    let c = Case::new().await?;
    let first = c
        .import("first.zip", &export(&[8], &shared_records(), &[], BORN)?)
        .await?;
    let later = c
        .import("later.zip", &export(&[8, 9], &shared_records(), &[], BORN)?)
        .await?;
    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    c.correct_medicine("Cetirizine 5 mg tablet").await?;
    let condition = c.on_file("condition").await?;
    let mut conn = c.env.db.pool.acquire().await?;
    ownhealth_core::records::retract_record(&mut conn, "condition", condition, "entered by mistake").await?;
    drop(conn);
    let last = c.import("last.zip", &export(&[8, 9, 10], &[], &[], None)?).await?;
    let relative = c.on_file("family_member").await?;

    c.leave(last, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(c.queued_again(later).await?, 2, "it was read twice more");
    assert_eq!(c.medicines().await?, ["Cetirizine 5 mg tablet"]);
    let gone = "retracted".to_string();
    let mut both = [(gone.clone(), first), (gone, later)];
    both.sort();
    assert_eq!(c.versions("condition", "alex").await?, both);
    assert_eq!(
        c.on_file("family_member").await?,
        relative,
        "one that is on file stays as it is"
    );
    assert_eq!(c.open_items().await?, 0);
    Ok(())
}

/// Case 23. The later export holds a changed version, and the person said no to it. It does not come in when the
/// first export leaves, and nobody is asked again.
#[tokio::test]
async fn i685_a_changed_version_that_the_person_declined_stays_out() -> R {
    let c = Case::new().await?;
    // both exports name the same sender, so the second version is a change of the first
    let sender = patient_of("urn:synthetic-hospital");
    let first = c
        .import(
            "first.zip",
            &export(&[8], &[sender.clone(), asthma("2019-04")], &[], BORN)?,
        )
        .await?;
    let later = c
        .import("later.zip", &export(&[8, 9], &[sender, asthma("2018-01")], &[], BORN)?)
        .await?;
    let mut conn = c.env.db.pool.acquire().await?;
    let asked: Uuid = sqlx::query_scalar("select id from review_item where document_id = $1 and status = 'open'")
        .bind(later)
        .fetch_one(&mut *conn)
        .await?;
    ownhealth_core::review::dismiss(&mut conn, asked, c.fam.user("alex"), Some("the first one is right")).await?;
    drop(conn);
    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(c.readings("alex").await?, [(8, later), (9, later)], "it was read again");
    assert_eq!(
        c.versions("condition", "alex").await?,
        [("retracted".to_string(), first)]
    );
    assert_eq!(c.open_items().await?, 0);
    Ok(())
}

/// Case 24. Two exports without a birth date hold one record, and a person accepted it from the first. When that one
/// leaves, the record waits for the person again: nothing says that the later export is theirs.
#[tokio::test]
async fn i685_a_record_from_an_export_without_a_birth_date_waits_for_the_person() -> R {
    let c = Case::new().await?;
    let first = c
        .import("first.zip", &export(&[8], &[asthma("2019-04")], &[], None)?)
        .await?;
    let waiting = "select id, document_id from review_item where status = 'open'";
    let (asked, _): (Uuid, Uuid) = sqlx::query_as(waiting).fetch_one(&c.env.db.pool).await?;
    let mut tx = c.env.tx().await?;
    ownhealth_core::review::accept(&mut tx, asked, c.fam.user("alex"), None).await?;
    tx.commit().await?;
    let later = c
        .import("later.zip", &export(&[8, 9], &[asthma("2019-04")], &[], None)?)
        .await?;
    assert_eq!(c.versions("condition", "alex").await?, [("current".to_string(), first)]);
    assert_eq!(c.open_items().await?, 0);
    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(
        c.versions("condition", "alex").await?,
        [("retracted".to_string(), first)]
    );
    let asks: Vec<(Uuid, Uuid)> = sqlx::query_as(waiting).fetch_all(&c.env.db.pool).await?;
    assert_eq!(asks.iter().map(|(_, doc)| *doc).collect::<Vec<_>>(), [later]);
    Ok(())
}

/// Case 25. Three exports without a birth date hold one record. When the first one leaves, the two others are read
/// again, and the person is asked once. After a no, a further second reading does not ask again.
#[tokio::test]
async fn i685_a_question_about_a_record_that_left_is_asked_once() -> R {
    let c = Case::new().await?;
    let clinical = [asthma("2019-04")];
    let first = c.import("first.zip", &export(&[8], &clinical, &[], None)?).await?;
    let asked = "select id from review_item where status = 'open'";
    let mut conn = c.env.db.pool.acquire().await?;
    let item: Uuid = sqlx::query_scalar(asked).fetch_one(&mut *conn).await?;
    ownhealth_core::review::accept(&mut conn, item, c.fam.user("alex"), None).await?;
    let later = c.import("later.zip", &export(&[8, 9], &clinical, &[], None)?).await?;
    let last = c.import("last.zip", &export(&[8, 10], &clinical, &[], None)?).await?;
    let other = c.import("other.zip", &export(&[11], &[], &[], None)?).await?;
    assert_eq!(c.open_items().await?, 0);

    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(c.open_items().await?, 1, "one question for the two exports");
    let item: Uuid = sqlx::query_scalar(asked).fetch_one(&mut *conn).await?;
    ownhealth_core::review::dismiss(&mut conn, item, c.fam.user("alex"), Some("not mine")).await?;
    drop(conn);

    c.leave(other, Leaves::Withdrawn).await?;
    c.run().await?;
    for export in [later, last] {
        assert_eq!(c.queued_again(export).await?, 2, "it was read twice more");
    }
    assert_eq!(c.open_items().await?, 0, "the declined item came back");
    assert_eq!(
        c.versions("condition", "alex").await?,
        [("retracted".to_string(), first)]
    );
    Ok(())
}

/// Case 26. The profile had no birth date when the exports came, so nothing matched them to the person. A birth date
/// that the profile got since, and that is not the one in the export, does not make its records the person's.
#[tokio::test]
async fn i685_an_export_that_was_never_matched_still_asks() -> R {
    let c = Case::new().await?;
    let clinical = [asthma("2019-04")];
    let mut conn = c.env.db.pool.acquire().await?;
    sqlx::query("update profile set birth_date = null where id = $1")
        .bind(c.fam.profile("alex"))
        .execute(&mut *conn)
        .await?;
    let first = c.import("first.zip", &export(&[8], &clinical, &[], BORN)?).await?;
    let waiting = "select id, document_id from review_item where status = 'open'";
    let (item, _): (Uuid, Uuid) = sqlx::query_as(waiting).fetch_one(&mut *conn).await?;
    ownhealth_core::review::accept(&mut conn, item, c.fam.user("alex"), None).await?;
    let later = c.import("later.zip", &export(&[8, 9], &clinical, &[], BORN)?).await?;
    correct_identity(&mut conn, c.fam.profile("alex"), "male", "1980-01-01").await?;

    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(
        c.versions("condition", "alex").await?,
        [("retracted".to_string(), first)]
    );
    let asks: Vec<(Uuid, Uuid)> = sqlx::query_as(waiting).fetch_all(&mut *conn).await?;
    assert_eq!(asks.iter().map(|(_, doc)| *doc).collect::<Vec<_>>(), [later]);
    Ok(())
}

/// Case 27. The first export left, and another hospital sent the same record before the later export was read again.
/// The record is on file then, and it is not stored twice.
#[tokio::test]
async fn i685_a_record_that_another_sender_brought_meanwhile_is_stored_once() -> R {
    let c = Case::new().await?;
    let sent = [patient_of("urn:synthetic-hospital"), asthma("2019-04")];
    let first = c.import("first.zip", &export(&[8], &sent, &[], BORN)?).await?;
    let later = c.import("later.zip", &export(&[8, 9], &sent, &[], BORN)?).await?;
    c.leave(first, Leaves::Withdrawn).await?;
    let elsewhere = [patient_of("urn:synthetic-clinic"), asthma("2019-04")];
    let third = c.import("third.zip", &export(&[10], &elsewhere, &[], BORN)?).await?;
    c.run().await?;
    assert_eq!(c.readings("alex").await?, [(8, later), (9, later), (10, third)]);
    assert_eq!(
        c.versions("condition", "alex").await?,
        [("current".to_string(), third), ("retracted".to_string(), first)]
    );
    assert_eq!(c.open_items().await?, 0);
    Ok(())
}

/// Case 28. A dose is an entry of the health log. It still leaves with the first export (issue 649), and nobody is
/// asked about it.
#[tokio::test]
async fn i685_a_health_log_entry_still_leaves_with_the_first_export() -> R {
    let c = Case::new().await?;
    let dose = [
        json!({"resourceType": "MedicationAdministration", "id": "ah-alex-dose", "status": "completed",
        "medicationCodeableConcept": {"text": "Synthetic course"}, "effectiveDateTime": "2026-03-02T08:00:00Z"}),
    ];
    let first = c.import("first.zip", &export(&[8], &dose, &[], BORN)?).await?;
    let later = c.import("later.zip", &export(&[8, 9], &dose, &[], BORN)?).await?;
    assert_eq!(
        c.versions("dose_event", "alex").await?,
        [("current".to_string(), first)]
    );
    c.leave(first, Leaves::Withdrawn).await?;
    c.run().await?;
    assert_eq!(c.readings("alex").await?, [(8, later), (9, later)], "it was read again");
    assert_eq!(
        c.versions("dose_event", "alex").await?,
        [("retracted".to_string(), first)]
    );
    assert_eq!(c.open_items().await?, 0);
    Ok(())
}

/// Case 29. Two later exports hold the record, and only one of them was matched to the person. The other one is read
/// first and asks. Its question does not keep the matched export from bringing the record back.
#[tokio::test]
async fn i685_a_question_of_an_unmatched_export_does_not_hold_back_a_matched_one() -> R {
    let c = Case::new().await?;
    let clinical = [asthma("2019-04")];
    let first = c.import("first.zip", &export(&[8], &clinical, &[], BORN)?).await?;
    let unmatched = c
        .import("unmatched.zip", &export(&[8, 9], &clinical, &[], None)?)
        .await?;
    let later = c.import("later.zip", &export(&[8, 10], &clinical, &[], BORN)?).await?;
    assert_eq!(c.open_items().await?, 0);
    c.leave(first, Leaves::Withdrawn).await?;
    let mut waiting = [c.claim().await?, c.claim().await?];
    waiting.sort_by_key(|job| job.payload["document_id"] != json!(unmatched.to_string()));
    for job in &waiting {
        c.work(job).await?;
        jobs::complete(&c.env.db.pool, job, &c.ctx.worker_id, None).await?;
        assert_eq!(c.open_items().await?, 1, "the export without a birth date asks");
    }
    assert_eq!(
        c.versions("condition", "alex").await?,
        [("current".to_string(), later), ("retracted".to_string(), first)]
    );
    Ok(())
}

/// `resource` as its source labels it.
fn labelled(mut resource: Value) -> Value {
    resource["meta"] =
        json!({"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}]});
    resource
}

/// The result, the condition and the relative of the cases below, each with its table, in an older and a newer
/// version.
fn result_versions() -> (&'static str, Value, Value) {
    let new = demo_clinical("Alex")[0].clone();
    let mut old = new.clone();
    old["valueQuantity"]["value"] = json!(61);
    ("observation", old, new)
}

fn condition_versions() -> (&'static str, Value, Value) {
    ("condition", asthma("2018-01"), asthma("2019-04"))
}

fn relative_versions() -> (&'static str, Value, Value) {
    let new = json!({"resourceType": "FamilyMemberHistory", "id": "ah-alex-aunt", "status": "completed",
        "name": "Synthetic Aunt", "deceasedBoolean": true, "patient": {"reference": "Patient/p1"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MAUNT"}]},
        "condition": [{"code": {"text": "Hay fever"}}]});
    let mut old = new.clone();
    old["condition"][0]["code"]["text"] = json!("Asthma");
    ("family_member", old, new)
}

/// The older version came with a label and the newer one did not. The record that comes back keeps the label, and the
/// file it names now is closed like it.
async fn comes_back_with_its_label((table, old, new): (&str, Value, Value)) -> R {
    let c = Case::new().await?;
    let (_, later) = c.newer_version_left(&labelled(old), &new, BORN).await?;
    assert_eq!(c.labels(table).await?, (vec!["mental_health".to_string()], later));
    assert!(c.closed(later).await?);
    assert_eq!(c.open_items().await?, 0);
    Ok(())
}

/// Case 30.
#[tokio::test]
async fn i685_a_result_that_comes_back_keeps_its_labels() -> R {
    comes_back_with_its_label(result_versions()).await
}

/// Case 31.
#[tokio::test]
async fn i685_a_record_that_comes_back_keeps_its_labels() -> R {
    comes_back_with_its_label(condition_versions()).await
}

/// Case 32.
#[tokio::test]
async fn i685_a_relative_that_comes_back_keeps_its_labels() -> R {
    comes_back_with_its_label(relative_versions()).await
}

/// Case 33. The relative carries the tag of a shared relative. With a label it stays on the profile it was on.
#[tokio::test]
async fn i685_a_tagged_relative_that_comes_back_keeps_its_labels() -> R {
    let (table, mut old, mut new) = relative_versions();
    old = labelled(old);
    for version in [&mut old, &mut new] {
        version["meta"]["tag"] = json!([{"system": "urn:ownhealth:shared-ancestor", "code": "synthetic-aunt"}]);
    }
    let c = Case::new().await?;
    let (_, later) = c.newer_version_left(&old, &new, BORN).await?;
    let shared: i64 = sqlx::query_scalar("select count(*) from family_ancestor")
        .fetch_one(&c.env.db.pool)
        .await?;
    assert_eq!(shared, 0);
    assert_eq!(c.labels(table).await?, (vec!["mental_health".to_string()], later));
    Ok(())
}

/// Case 34. Nothing matched the later export to the person. The item that waits has the label, so it and its file are
/// closed like the record was, and what the person approves keeps it.
#[tokio::test]
async fn i685_an_item_for_a_record_that_left_keeps_its_labels() -> R {
    for (table, old, new) in [result_versions(), condition_versions(), relative_versions()] {
        let c = Case::new().await?;
        let (_, later) = c.newer_version_left(&labelled(old), &new, None).await?;
        let waiting: Vec<(Uuid, bool)> = sqlx::query_as(
            "select document_id, oh_held_is_sensitive(coalesce(payload->'observation', payload->'record', \
             payload->'member')) from review_item where status = 'open'",
        )
        .fetch_all(&c.env.db.pool)
        .await?;
        assert_eq!(waiting, [(later, true)], "{table}");
        assert!(c.closed(later).await?, "{table}");
        c.approve().await?;
        assert_eq!(
            c.labels(table).await?,
            (vec!["mental_health".to_string()], later),
            "{table}"
        );
    }
    Ok(())
}

/// Case 35. Only the older version of a relative says that it is restricted. The newer one, which kept that, leaves
/// with its export.
#[tokio::test]
async fn i685_a_relative_restricted_by_an_older_version_does_not_come_back() -> R {
    let (table, mut old, new) = relative_versions();
    old["meta"] = json!({"tag": [{"system": "urn:ownhealth:sensitivity", "code": "restricted"}]});
    let c = Case::new().await?;
    let (first, later) = c.newer_version_left(&old, &new, BORN).await?;
    let restricted: Vec<bool> = sqlx::query_scalar("select restricted from family_member where profile_id = $1")
        .bind(c.fam.profile("alex"))
        .fetch_all(&c.env.db.pool)
        .await?;
    assert_eq!(restricted, [true, true]);
    let left = c.versions(table, "alex").await?;
    assert_eq!(left[0], ("retracted".to_string(), first));
    assert_eq!(c.queued_again(later).await?, 1, "it was read again");
    assert_eq!(c.open_items().await?, 0);
    Ok(())
}
