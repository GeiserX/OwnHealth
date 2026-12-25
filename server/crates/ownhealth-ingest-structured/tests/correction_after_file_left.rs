//! Issue 646: a visit, a dose or a pregnancy came from a FHIR file, a person corrected it by hand, and then the file
//! left the profile. The corrected record stays. The next file of the same source is about that record, so it never
//! lands beside it as a second current record. Synthetic Rivera family only.
//!
//! `fault_*` fails while the fault is there. `control_*` passes before and after.

mod common;

use common::{Env, JSON, R, family, fhir_file, store_doc};
use ownhealth_core::Error;
use ownhealth_core::demo::Family;
use ownhealth_core::documents::mark_reviewed_ingest;
use ownhealth_core::health_log::{self as log, KindSpec, WriteOptions, kinds};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, list_records, supersede_record};
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_ingest_structured::fhir::import_fhir;
use ownhealth_ingest_structured::retract::retract_document_facts_as_system;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Visit,
    Dose,
    Pregnancy,
}

const KINDS: [Kind; 3] = [Kind::Visit, Kind::Dose, Kind::Pregnancy];

/// Who sent the second file.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sender {
    Person,
    Assistant,
}

/// What became of the first file after the correction.
#[derive(Clone, Copy, Debug, PartialEq)]
enum First {
    Stayed,
    /// It moved to another profile, whose import has not run yet.
    Moved,
    /// It moved, and the import on the other profile ran.
    MovedAndImported,
    Withdrawn,
}

impl Kind {
    fn table(self) -> &'static str {
        match self {
            Kind::Visit => "encounter",
            Kind::Dose => "dose_event",
            Kind::Pregnancy => "pregnancy_episode",
        }
    }

    fn spec(self) -> Option<&'static KindSpec> {
        match self {
            Kind::Visit => None,
            Kind::Dose => Some(kinds::DOSE_EVENT),
            Kind::Pregnancy => Some(kinds::PREGNANCY_EPISODE),
        }
    }

    /// The resource as its source first sent it, and as it sends it later.
    async fn sent(self, conn: &mut PgConnection, fam: &Family) -> anyhow::Result<[Value; 2]> {
        let subject = json!({"reference": "Patient/alex-rivera"});
        Ok(match self {
            Kind::Visit => ["09:00", "10:00"].map(|end| {
                json!({
                    "resourceType": "Encounter", "id": "synthetic-visit", "status": "finished",
                    "class": {"code": "AMB"}, "subject": subject,
                    "period": {"start": "2026-03-03T08:30:00+01:00", "end": format!("2026-03-03T{end}:00+01:00")},
                })
            }),
            Kind::Dose => ["08:20", "08:40"].map(|at| {
                json!({
                    "resourceType": "MedicationAdministration", "id": "synthetic-dose", "status": "completed",
                    "subject": subject, "medicationCodeableConcept": {"text": "Synthetic medicine"},
                    "effectiveDateTime": format!("2026-03-02T{at}:00Z"),
                })
            }),
            Kind::Pregnancy => {
                // The export of a made-up episode on a third profile.
                let (spec, other) = (kinds::PREGNANCY_EPISODE, fam.profile("carmen"));
                let fields = json!({"start_on": "2026-03-01", "start_precision": "month"});
                let fields = fields.as_object().expect("fields");
                let src = SrcRef::New(SrcIn::manual(Some(fam.user("alex"))));
                let opts = WriteOptions::new("person", true);
                let made = log::add(conn, spec, other, fields, &[], &src, &opts).await?;
                let row = log::get(conn, spec, other, made.id, true)
                    .await?
                    .expect("the made-up episode");
                let first = log::fhir_resource(spec, &row);
                let mut later = first.clone();
                later["period"]["start"] = json!("2026-04");
                [first, later]
            }
        })
    }
}

/// One source's export with this one resource. Each export is a bundle of its own.
fn bundle(export: &str, resource: &Value) -> anyhow::Result<Vec<u8>> {
    let fixture: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let mut patient = fixture["entry"]
        .as_array()
        .expect("fixture entries")
        .iter()
        .find(|e| e["resource"]["resourceType"] == "Patient")
        .expect("synthetic patient")["resource"]
        .clone();
    patient["identifier"] = json!([{"system": "urn:synthetic-issuer-x", "value": "synthetic-alex"}]);
    Ok(serde_json::to_vec(&json!({
        "resourceType": "Bundle", "id": export, "type": "collection",
        "entry": [{"resource": patient}, {"resource": resource}],
    }))?)
}

async fn import(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    from: Sender,
    file: &[u8],
) -> anyhow::Result<(Uuid, ImportSummary)> {
    let doc = store_doc(conn, &env.blobs, fam, "alex", file, "synthetic.json", JSON).await?;
    if from == Sender::Assistant {
        mark_reviewed_ingest(conn, doc).await?;
    }
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

async fn cards(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<ReviewItem>> {
    let query = ItemQuery {
        document_id: Some(doc),
        status: Some("open".into()),
        ..ItemQuery::default()
    };
    Ok(review::list_items(conn, &query).await?)
}

async fn current(conn: &mut PgConnection, kind: Kind, profile: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let sql = format!(
        "select id from {} where profile_id = $1 and status = 'current' order by recorded_at, id",
        kind.table()
    );
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(profile)
        .fetch_all(conn)
        .await?)
}

/// Alex corrects the record by hand.
async fn correct(conn: &mut PgConnection, fam: &Family, kind: Kind, id: Uuid) -> anyhow::Result<Uuid> {
    let (profile, user) = (fam.profile("alex"), fam.user("alex"));
    let src = SrcRef::New(SrcIn::manual(Some(user)));
    if let Some(spec) = kind.spec() {
        let patch = json!({"note": "Typed by hand"});
        let patch = patch.as_object().expect("a patch");
        let opts = WriteOptions::new("person", true);
        return Ok(
            log::correct(conn, spec, profile, id, patch, None, &src, &opts, "corrected")
                .await?
                .id,
        );
    }
    let mut fields = list_records(conn, "visit", profile, None, true)
        .await?
        .into_iter()
        .find(|row| row["id"] == json!(id))
        .expect("the stored visit");
    fields.shift_remove("fhir");
    fields.insert("period_end".into(), json!("2026-03-03T07:45:00Z"));
    let record = RecordIn::from_json("visit", Value::Object(fields))?;
    Ok(supersede_record(conn, id, &record, &src, "person", "corrected")
        .await?
        .id)
}

/// The first file leaves the profile, or stays.
async fn leave(conn: &mut PgConnection, env: &Env, fam: &Family, doc: Uuid, first: First) -> R {
    match first {
        First::Stayed => {}
        First::Moved | First::MovedAndImported => {
            let (sam, user) = (fam.profile("sam"), fam.user("alex"));
            ownhealth_ingest_pdf::assign_document_as_system(&mut *conn, &env.blobs, doc, sam, user, None).await?;
            if first == First::MovedAndImported {
                import_fhir(&mut *conn, &env.blobs, doc).await?;
            }
        }
        First::Withdrawn => {
            retract_document_facts_as_system(&mut *conn, doc, "document retracted: wrong file").await?;
            sqlx::query("update document set status = 'retracted', status_reason = 'wrong file' where id = $1")
                .bind(doc)
                .execute(&mut *conn)
                .await?;
        }
    }
    let (profile, known): (Uuid, bool) =
        sqlx::query_as("select profile_id, coalesce(flags->>'fhir_issuer', '') <> '' from document where id = $1")
            .bind(doc)
            .fetch_one(conn)
            .await?;
    let moved = matches!(first, First::Moved | First::MovedAndImported);
    let expected = fam.profile(if moved { "sam" } else { "alex" });
    assert_eq!(profile, expected, "{first:?}: the setup");
    let imported = matches!(first, First::Stayed | First::MovedAndImported);
    assert_eq!(
        known, imported,
        "{first:?}: whether the file still says which source it came from"
    );
    Ok(())
}

/// What is wrong once the source sent the record again: nothing when the corrected record stayed current until a
/// person approved an update of it, and there was one current record at every step.
async fn faults(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    (kind, first): (Kind, First),
    from: Sender,
    updated: bool,
) -> anyhow::Result<Vec<String>> {
    let profile = fam.profile("alex");
    let [sent, later] = kind.sent(conn, fam).await?;
    let (doc, _) = import(conn, env, fam, Sender::Person, &bundle("export-1", &sent)?).await?;
    let stored = current(conn, kind, profile).await?;
    assert_eq!(stored.len(), 1, "{kind:?}: the setup {stored:?}");
    let corrected = correct(conn, fam, kind, stored[0]).await?;
    leave(conn, env, fam, doc, first).await?;
    assert_eq!(
        current(conn, kind, profile).await?,
        [corrected],
        "{kind:?}, {first:?}: the setup"
    );

    let next = if updated { &later } else { &sent };
    let (second, _) = import(conn, env, fam, from, &bundle("export-2", next)?).await?;
    let mut found = Vec::new();
    if current(conn, kind, profile).await? != [corrected] {
        found.push("stored beside the corrected record at once".to_string());
    }
    let open = cards(conn, second).await?;
    if updated && open.is_empty() {
        found.push("the update waits for nobody".into());
    }
    for card in open {
        if card.payload.to_string().contains(&doc.to_string()) {
            found.push("the card names the file that left".into());
        }
        let mut sp = sqlx::Connection::begin(&mut *conn).await?;
        // A refusal that says a record is already there is as good as a replacement.
        match review::accept(&mut sp, card.id, fam.user("alex"), None).await {
            Ok(ids) => {
                sp.commit().await?;
                if updated && (ids.is_empty() || current(conn, kind, profile).await? == [corrected]) {
                    found.push("the approved update was not stored".into());
                }
            }
            Err(Error::Lifecycle(_)) => sp.rollback().await?,
            Err(e) => return Err(e.into()),
        }
    }
    let after = current(conn, kind, profile).await?;
    if after.len() != 1 {
        found.push(format!("{} current records after the approval", after.len()));
    } else if !updated && after != [corrected] {
        found.push("an unchanged copy replaced the corrected record".into());
    }
    Ok(found)
}

/// These cases, each undone afterwards, so one failure names them all.
async fn check(kinds: &[Kind], first: First, cases: &[(Sender, bool)]) -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    // One transaction runs what the app runs in several: every row it locks is its own.
    ownhealth_core::lock_set::own_rows_only(&mut tx).await?;
    let mut found = Vec::new();
    for kind in kinds {
        for (from, updated) in cases {
            let mut sp = sqlx::Connection::begin(&mut *tx).await?;
            let wrong = faults(&mut sp, &env, &fam, (*kind, first), *from, *updated).await?;
            sp.rollback().await?;
            if !wrong.is_empty() {
                found.push(format!("{kind:?}, {from:?}, updated {updated}: {}", wrong.join("; ")));
            }
        }
    }
    assert!(
        found.is_empty(),
        "FAULT, the first file {first:?}:\n{}",
        found.join("\n")
    );
    Ok(())
}

const ALL: [(Sender, bool); 4] = [
    (Sender::Person, false),
    (Sender::Person, true),
    (Sender::Assistant, false),
    (Sender::Assistant, true),
];

macro_rules! faults {
    ($($name:ident: $kind:ident, $first:ident;)*) => {$(
        #[tokio::test]
        async fn $name() -> R {
            check(&[Kind::$kind], First::$first, &ALL).await
        }
    )*};
}

faults! {
    fault_visit_whose_file_moved: Visit, Moved;
    fault_visit_whose_file_moved_and_was_imported: Visit, MovedAndImported;
    fault_visit_whose_file_was_withdrawn: Visit, Withdrawn;
    fault_dose_whose_file_moved: Dose, Moved;
    fault_dose_whose_file_moved_and_was_imported: Dose, MovedAndImported;
    fault_dose_whose_file_was_withdrawn: Dose, Withdrawn;
    fault_pregnancy_whose_file_moved: Pregnancy, Moved;
    fault_pregnancy_whose_file_moved_and_was_imported: Pregnancy, MovedAndImported;
    fault_pregnancy_whose_file_was_withdrawn: Pregnancy, Withdrawn;
}

/// The file is still there: every sender's update finds the corrected record.
#[tokio::test]
async fn control_the_file_stayed() -> R {
    check(&KINDS, First::Stayed, &ALL).await
}

/// An unchanged copy in a person's file is known by its content, wherever the first file went.
#[tokio::test]
async fn control_an_unchanged_copy_from_a_person() -> R {
    for first in [First::Moved, First::MovedAndImported, First::Withdrawn] {
        check(&KINDS, first, &[(Sender::Person, false)]).await?;
    }
    Ok(())
}

/// Once the other profile imported the file, it says again which source it came from.
#[tokio::test]
async fn control_an_update_from_a_person_after_the_other_import() -> R {
    check(&KINDS, First::MovedAndImported, &[(Sender::Person, true)]).await
}
