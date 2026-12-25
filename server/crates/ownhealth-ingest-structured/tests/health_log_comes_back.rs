//! Issue 649: a record that left with its file comes back with it. The same file is uploaded again, or it moves back,
//! or a later export of the same source holds the record. A record a person withdrew stays withdrawn. Synthetic
//! Rivera family only.
//!
//! `fault_*` fails while the fault is there. `control_*` passes before and after.

mod common;

use common::{Env, JSON, R, family, fhir_file, store_doc};
use ownhealth_core::demo::Family;
use ownhealth_core::health_log::{self as log, KindSpec, WriteOptions, kinds};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_ingest_structured::fhir::import_fhir;
use ownhealth_ingest_structured::retract::retract_document_facts_as_system;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Result,
    Condition,
    Visit,
    Dose,
    Pregnancy,
}

/// How the record is offered again once its file left.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Again {
    /// The file was withdrawn, and a person uploads it again.
    SameFile,
    /// The file was withdrawn, and a later export of the same source holds the same record.
    LaterExport,
    /// The file moved to another profile, and a person moves it back.
    MovedBack,
}

const EVERY_WAY: [Again; 3] = [Again::SameFile, Again::LaterExport, Again::MovedBack];

impl Kind {
    fn table(self) -> &'static str {
        match self {
            Kind::Result => "observation",
            Kind::Condition => "condition",
            Kind::Visit => "encounter",
            Kind::Dose => "dose_event",
            Kind::Pregnancy => "pregnancy_episode",
        }
    }

    fn spec(self) -> Option<&'static KindSpec> {
        match self {
            Kind::Dose => Some(kinds::DOSE_EVENT),
            Kind::Pregnancy => Some(kinds::PREGNANCY_EPISODE),
            Kind::Result | Kind::Condition | Kind::Visit => None,
        }
    }

    async fn sent(self, conn: &mut PgConnection, fam: &Family) -> anyhow::Result<Value> {
        let subject = json!({"reference": "Patient/alex-rivera"});
        let fixture = |id: &str| -> anyhow::Result<Value> {
            let ips: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
            let entries = ips["entry"].as_array().expect("fixture entries");
            let entry = entries
                .iter()
                .find(|e| e["resource"]["id"] == id)
                .expect("the resource");
            Ok(entry["resource"].clone())
        };
        Ok(match self {
            Kind::Result => fixture("alex-rivera-hba1c")?,
            Kind::Condition => fixture("alex-rivera-htn")?,
            Kind::Visit => json!({
                "resourceType": "Encounter", "id": "synthetic-visit", "status": "finished",
                "class": {"code": "AMB"}, "subject": subject,
                "period": {"start": "2026-03-03T08:30:00+01:00", "end": "2026-03-03T09:00:00+01:00"},
            }),
            Kind::Dose => json!({
                "resourceType": "MedicationAdministration", "id": "synthetic-dose", "status": "completed",
                "subject": subject, "medicationCodeableConcept": {"text": "Synthetic medicine"},
                "effectiveDateTime": "2026-03-02T08:20:00Z",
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
                log::fhir_resource(spec, &row)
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

async fn import(conn: &mut PgConnection, env: &Env, fam: &Family, file: &[u8]) -> anyhow::Result<Uuid> {
    let doc = store_doc(conn, &env.blobs, fam, "alex", file, "synthetic.json", JSON).await?;
    import_fhir(conn, &env.blobs, doc).await?;
    Ok(doc)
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

/// The records in use after the file left and the record was offered again. With `by_hand`, a person withdrew the
/// record while its file was still there.
async fn after(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    kind: Kind,
    again: Again,
    by_hand: bool,
) -> anyhow::Result<Vec<Uuid>> {
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let sent = kind.sent(conn, fam).await?;
    let file = bundle("export-1", &sent)?;
    let doc = import(conn, env, fam, &file).await?;
    let stored = current(conn, kind, alex).await?;
    assert_eq!(stored.len(), 1, "{kind:?}: the setup {stored:?}");
    if by_hand {
        let spec = kind.spec().expect("a health log kind");
        log::retract(conn, spec, alex, stored[0], "entered twice").await?;
    }
    if again == Again::MovedBack {
        let sam = fam.profile("sam");
        ownhealth_ingest_pdf::assign_document_as_system(&mut *conn, &env.blobs, doc, sam, user, None).await?;
    } else {
        retract_document_facts_as_system(&mut *conn, doc, "document retracted: wrong file").await?;
        sqlx::query("update document set status = 'retracted', status_reason = 'wrong file' where id = $1")
            .bind(doc)
            .execute(&mut *conn)
            .await?;
    }
    let left = current(conn, kind, alex).await?;
    assert!(
        left.is_empty(),
        "{kind:?}, {again:?}: the record left with its file: {left:?}"
    );
    match again {
        Again::SameFile => {
            let back = import(conn, env, fam, &file).await?;
            assert_eq!(back, doc, "{kind:?}: the upload brings the same file back");
        }
        Again::LaterExport => {
            import(conn, env, fam, &bundle("export-2", &sent)?).await?;
        }
        Again::MovedBack => {
            ownhealth_ingest_pdf::assign_document_as_system(&mut *conn, &env.blobs, doc, alex, user, None).await?;
            import_fhir(&mut *conn, &env.blobs, doc).await?;
        }
    }
    current(conn, kind, alex).await
}

/// Each case is undone afterwards, so one failure names them all.
async fn check(kinds: &[Kind], ways: &[Again], by_hand: bool) -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    // One transaction runs what the app runs in several: every row it locks is its own.
    ownhealth_core::lock_set::own_rows_only(&mut tx).await?;
    let expected = usize::from(!by_hand);
    let mut found = Vec::new();
    for kind in kinds {
        for again in ways {
            let mut sp = sqlx::Connection::begin(&mut *tx).await?;
            let shown = after(&mut sp, &env, &fam, *kind, *again, by_hand).await?.len();
            sp.rollback().await?;
            if shown != expected {
                found.push(format!("{kind:?}, {again:?}: {shown} records in use, not {expected}"));
            }
        }
    }
    assert!(found.is_empty(), "FAULT:\n{}", found.join("\n"));
    Ok(())
}

#[tokio::test]
async fn fault_a_dose_comes_back_with_its_file() -> R {
    check(&[Kind::Dose], &[Again::SameFile], false).await
}

#[tokio::test]
async fn fault_a_dose_comes_back_with_a_later_export() -> R {
    check(&[Kind::Dose], &[Again::LaterExport], false).await
}

#[tokio::test]
async fn fault_a_dose_comes_back_when_its_file_moves_back() -> R {
    check(&[Kind::Dose], &[Again::MovedBack], false).await
}

#[tokio::test]
async fn fault_a_pregnancy_comes_back_with_its_file() -> R {
    check(&[Kind::Pregnancy], &[Again::SameFile], false).await
}

#[tokio::test]
async fn fault_a_pregnancy_comes_back_with_a_later_export() -> R {
    check(&[Kind::Pregnancy], &[Again::LaterExport], false).await
}

#[tokio::test]
async fn fault_a_pregnancy_comes_back_when_its_file_moves_back() -> R {
    check(&[Kind::Pregnancy], &[Again::MovedBack], false).await
}

#[tokio::test]
async fn control_a_result_a_condition_and_a_visit_come_back() -> R {
    check(&[Kind::Result, Kind::Condition, Kind::Visit], &EVERY_WAY, false).await
}

/// A dose or a pregnancy that a person withdrew stays withdrawn, whatever becomes of its file.
#[tokio::test]
async fn control_what_a_person_withdrew_stays_withdrawn() -> R {
    check(&[Kind::Dose, Kind::Pregnancy], &EVERY_WAY, true).await
}
