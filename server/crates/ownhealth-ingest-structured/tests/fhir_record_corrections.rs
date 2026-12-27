//! A condition, medicine, allergy, vaccine, procedure or relative a person corrected, when its source sends
//! it again: unchanged or updated, in the next file or in a reviewed one. One current row is left each time.

mod common;

use common::{
    Env, R, assert_correction_stands, backend, commit_once_waited_for, family, import_labs, import_labs_for,
    lab_patient,
};
use ownhealth_core::demo::Family;
use ownhealth_core::family::{self as relatives, LinkChange, MemberIn};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{get_record, prepare_record_patch, retract_record, supersede_record};
use ownhealth_core::review;
use ownhealth_ingest_structured::retract::retract_document_facts_as_system;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

fn coded(system: &str, code: &str, text: &str) -> Value {
    json!({"text": text, "coding": [{"system": system, "code": code, "display": text}]})
}

fn snomed(code: &str, text: &str) -> Value {
    coded("http://snomed.info/sct", code, text)
}

fn atc(code: &str, text: &str) -> Value {
    coded("http://www.whocc.no/atc", code, text)
}

/// One record of each kind as its source sends it first, and later with a change. A medicine comes twice:
/// named in the statement, and named only by the Medication that a request points to.
fn kinds() -> Vec<[Vec<Value>; 2]> {
    let alex = || json!({"reference": "Patient/alex-rivera"});
    let condition = |onset: &str| {
        vec![
            json!({"resourceType": "Condition", "id": "synthetic-condition", "subject": alex(),
            "code": snomed("38341003", "Hypertensive disorder"), "onsetDateTime": onset}),
        ]
    };
    let statement = |dose: &str| {
        vec![
            json!({"resourceType": "MedicationStatement", "id": "synthetic-statement", "status": "active",
            "medicationCodeableConcept": atc("A10BA02", "Synthetic tablets"), "subject": alex(),
            "dosage": [{"text": dose}]}),
        ]
    };
    let request = |name: &str| {
        vec![
            json!({"resourceType": "Medication", "id": "synthetic-medicine", "code": atc("C09AA02", name)}),
            json!({"resourceType": "MedicationRequest", "id": "synthetic-request", "status": "active",
                "intent": "order", "medicationReference": {"reference": "Medication/synthetic-medicine"},
                "subject": alex(), "authoredOn": "2026-01-10"}),
        ]
    };
    let allergy = |criticality: &str| {
        vec![
            json!({"resourceType": "AllergyIntolerance", "id": "synthetic-allergy", "patient": alex(),
            "code": snomed("91935009", "Allergy to peanut"), "criticality": criticality}),
        ]
    };
    let vaccine = |lot: &str| {
        vec![
            json!({"resourceType": "Immunization", "id": "synthetic-vaccine", "status": "completed",
            "patient": alex(), "vaccineCode": coded("http://hl7.org/fhir/sid/cvx", "88", "Synthetic vaccine"),
            "occurrenceDateTime": "2025-10-03", "lotNumber": lot}),
        ]
    };
    let procedure = |day: &str| {
        vec![
            json!({"resourceType": "Procedure", "id": "synthetic-procedure", "status": "completed",
            "subject": alex(), "code": snomed("80146002", "Appendectomy"), "performedDateTime": day}),
        ]
    };
    let relative = |born: &str| {
        vec![
            json!({"resourceType": "FamilyMemberHistory", "id": "synthetic-relative", "status": "completed",
            "patient": alex(), "name": "Synthetic Mother", "bornDate": born,
            "relationship": {"coding": [{"system": relatives::ROLE_CODE, "code": "MTH"}]}}),
        ]
    };
    vec![
        [condition("2015-03"), condition("2016-03")],
        [statement("1 tablet"), statement("2 tablets")],
        [request("Synthetic drops 5 mg"), request("Synthetic drops 10 mg")],
        [allergy("low"), allergy("high")],
        [vaccine("lot-1"), vaccine("lot-2")],
        [procedure("2010-06-01"), procedure("2010-06-02")],
        [relative("1950"), relative("1951")],
    ]
}

/// Every kind alone in its file, then all of them in one file, which searches the stored imports once.
fn files() -> Vec<[Vec<Value>; 2]> {
    let mut files = kinds();
    let all = |version: usize| kinds().iter().flat_map(|kind| kind[version].clone()).collect();
    files.push([all(0), all(1)]);
    files
}

/// A row a person sees.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct Live {
    kind: String,
    id: Uuid,
    name: Option<String>,
    supersedes: Option<Uuid>,
    labels: Vec<String>,
}

async fn live(conn: &mut PgConnection, fam: &Family) -> anyhow::Result<Vec<Live>> {
    Ok(sqlx::query_as(
        "select * from (
            select 'condition' as kind, id, text as name, supersedes, sensitivity as labels, profile_id, status
                from condition
            union all select 'medication', id, name, supersedes, sensitivity, profile_id, status from medication_statement
            union all select 'allergy', id, substance, supersedes, sensitivity, profile_id, status from allergy
            union all select 'immunization', id, vaccine, supersedes, sensitivity, profile_id, status from immunization
            union all select 'procedure', id, text, supersedes, sensitivity, profile_id, status from procedure
            union all select 'relative', id, display_name, supersedes, sensitivity, profile_id, status from family_member
         ) row where profile_id = $1 and status in ('current', 'provisional') order by kind, id",
    )
    .bind(fam.profile("alex"))
    .fetch_all(conn)
    .await?)
}

/// Alex gives `row` another name and these sensitive labels, as the correction forms do. The id of the new version.
async fn correct(conn: &mut PgConnection, fam: &Family, row: &Live, labels: &[&str]) -> anyhow::Result<Uuid> {
    let profile = fam.profile("alex");
    let src = SrcRef::New(SrcIn {
        profile_id: Some(profile),
        ..SrcIn::manual(Some(fam.user("alex")))
    });
    let name = format!("{} by hand", row.name.as_deref().unwrap_or_default());
    if row.kind == "relative" {
        let old = relatives::get(&mut *conn, row.id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no relative {}", row.id))?;
        let mut new = MemberIn::new(profile, &old.relationship);
        (new.display_name, new.born_date) = (Some(name), old.born_date.clone());
        new.sensitivity = labels.iter().map(|label| label.to_string()).collect();
        let new = new.normalized_correction(Some(&old), old.death_age)?;
        let kept = LinkChange::Keep;
        return Ok(
            relatives::supersede(conn, row.id, &new, &src, "person", "corrected", kept)
                .await?
                .id,
        );
    }
    let old = get_record(&mut *conn, &row.kind, row.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no record {}", row.id))?;
    let field = match row.kind.as_str() {
        "medication" => "name",
        "allergy" => "substance",
        "immunization" => "vaccine",
        _ => "text",
    };
    let patch = Map::from_iter([
        (field.to_string(), json!(name)),
        ("sensitivity".to_string(), json!(labels)),
    ]);
    let new = prepare_record_patch(&row.kind, profile, Some(&old), &patch)?;
    Ok(supersede_record(conn, row.id, &new, &src, "person", "corrected")
        .await?
        .id)
}

/// Import `sent` and correct every row it stored. The corrected rows.
async fn corrected(conn: &mut PgConnection, env: &Env, fam: &Family, sent: &[Value]) -> anyhow::Result<Vec<Live>> {
    let (_, first) = import_labs(&mut *conn, env, fam, "first", sent, false).await?;
    let stored = live(&mut *conn, fam).await?;
    assert_eq!(counts(&first), (stored.len() as i64, 0, 0), "{first:?}");
    assert!(!stored.is_empty());
    for row in &stored {
        correct(&mut *conn, fam, row, &[]).await?;
    }
    let rows = live(conn, fam).await?;
    assert_eq!(rows.len(), stored.len(), "{rows:?}");
    Ok(rows)
}

/// Rows stored, rows held for review and rows skipped as known.
fn counts(summary: &ImportSummary) -> (i64, i64, i64) {
    (summary.accepted, summary.queued, summary.skipped)
}

/// The open items of `doc`, and the rows they say they would replace, sorted.
async fn held(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<(Vec<Uuid>, Vec<Option<Uuid>>)> {
    let rows: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "select id, (payload->>'supersedes')::uuid from review_item where document_id = $1 and status = 'open'",
    )
    .bind(doc)
    .fetch_all(conn)
    .await?;
    let (items, mut replaced): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
    replaced.sort();
    Ok((items, replaced))
}

/// The rows of `before`, each replaced once.
fn assert_each_replaced(before: &[Live], after: &[Live]) {
    let mut old: Vec<Option<Uuid>> = before.iter().map(|row| Some(row.id)).collect();
    let mut replaced: Vec<Option<Uuid>> = after.iter().map(|row| row.supersedes).collect();
    old.sort();
    replaced.sort();
    assert_eq!(replaced, old, "{after:?}");
}

#[tokio::test]
async fn the_next_file_leaves_a_corrected_record_alone_and_asks_about_an_update() -> R {
    let env = Env::new().await?;
    for [sent, updated] in files() {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let mine = corrected(&mut tx, &env, &fam, &sent).await?;
        let n = mine.len() as i64;

        let (doc, again) = import_labs(&mut tx, &env, &fam, "second", &sent, false).await?;
        assert_eq!(live(&mut tx, &fam).await?, mine, "a second row beside the correction");
        assert_eq!(counts(&again), (0, 0, n), "{again:?}");
        assert!(held(&mut tx, doc).await?.0.is_empty());

        // an update waits, and names the corrected row
        let (doc, update) = import_labs(&mut tx, &env, &fam, "third", &updated, false).await?;
        assert_eq!(live(&mut tx, &fam).await?, mine, "an update replaced a correction");
        assert_eq!(counts(&update), (0, n, 0), "{update:?}");
        let (items, replaced) = held(&mut tx, doc).await?;
        let mut named: Vec<Option<Uuid>> = mine.iter().map(|row| Some(row.id)).collect();
        named.sort();
        assert_eq!(replaced, named);
        for item in items {
            let stored = review::accept(&mut tx, item, fam.user("alex"), None).await?;
            assert_eq!(stored.len(), 1);
        }
        let after = live(&mut tx, &fam).await?;
        assert_each_replaced(&mine, &after);

        // the update a person approved is known from then on
        let (_, again) = import_labs(&mut tx, &env, &fam, "fourth", &updated, false).await?;
        assert_eq!(counts(&again), (0, 0, n), "{again:?}");
        assert_eq!(live(&mut tx, &fam).await?, after);
        tx.rollback().await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_approved_record_of_a_reviewed_file_resolves_to_the_corrected_one() -> R {
    let env = Env::new().await?;
    for [sent, updated] in files() {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let mine = corrected(&mut tx, &env, &fam, &sent).await?;
        for (export, file) in [("second", &sent), ("third", &updated)] {
            let (doc, summary) = import_labs(&mut tx, &env, &fam, export, file, true).await?;
            assert_eq!(counts(&summary), (0, mine.len() as i64, 0), "{summary:?}");
            let items = held(&mut tx, doc).await?.0;
            for item in &items {
                let answer = review::accept(&mut tx, *item, fam.user("alex"), None).await;
                if export == "second" {
                    assert!(answer?.is_empty(), "a second row beside the correction");
                } else {
                    assert_correction_stands(&answer);
                }
            }
            assert_eq!(live(&mut tx, &fam).await?, mine, "{export}");
            if export == "second" {
                continue;
            }
            // the refused rows wait, and can be stored once the corrected ones are withdrawn
            assert_eq!(held(&mut tx, doc).await?.0.len(), items.len());
            for row in &mine {
                if row.kind == "relative" {
                    relatives::retract(&mut tx, row.id, "synthetic entry error").await?;
                } else {
                    retract_record(&mut tx, &row.kind, row.id, "synthetic entry error").await?;
                }
            }
            assert!(live(&mut tx, &fam).await?.is_empty());
            for item in items {
                assert_eq!(review::accept(&mut tx, item, fam.user("alex"), None).await?.len(), 1);
            }
            let after = live(&mut tx, &fam).await?;
            assert_eq!(after.len(), mine.len(), "{after:?}");
            assert!(after.iter().all(|row| row.supersedes.is_none()), "{after:?}");
        }
        tx.rollback().await?;
    }
    Ok(())
}

/// A person marked the corrected row as sensitive, and the source sends an update without that label. The row that
/// replaces it keeps the label (#639). A reviewed file does not name that row, so there the label is a correction
/// that stands.
#[tokio::test]
async fn an_approved_update_keeps_the_label_of_a_corrected_record() -> R {
    const LABEL: [&str; 1] = ["mental_health"];
    let env = Env::new().await?;
    for reviewed in [false, true] {
        for [sent, updated] in files() {
            let mut tx = env.tx().await?;
            let fam = family(&mut tx).await?;
            for row in corrected(&mut tx, &env, &fam, &sent).await? {
                correct(&mut tx, &fam, &row, &LABEL).await?;
            }
            let mine = live(&mut tx, &fam).await?;
            assert!(mine.iter().all(|row| row.labels == LABEL), "{mine:?}");
            let (doc, update) = import_labs(&mut tx, &env, &fam, "second", &updated, reviewed).await?;
            assert_eq!(counts(&update), (0, mine.len() as i64, 0), "{update:?}");
            for item in held(&mut tx, doc).await?.0 {
                let answer = review::accept(&mut tx, item, fam.user("alex"), None).await;
                if reviewed {
                    assert_correction_stands(&answer);
                } else {
                    assert_eq!(answer?.len(), 1);
                }
            }
            let after = live(&mut tx, &fam).await?;
            if reviewed {
                assert_eq!(after, mine);
            } else {
                assert_each_replaced(&mine, &after);
                assert!(
                    after.iter().all(|row| row.labels == LABEL),
                    "the update took the label off: {after:?}"
                );
            }
            tx.rollback().await?;
        }
    }
    Ok(())
}

/// The approval waits for a correction that is not saved yet, and then sees it.
#[tokio::test]
async fn a_record_corrected_while_it_is_approved_stays_the_only_one() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let [sent, _] = kinds().swap_remove(0);
    import_labs(&mut tx, &env, &fam, "first", &sent, false).await?;
    let stored = live(&mut tx, &fam).await?;
    let (doc, _) = import_labs(&mut tx, &env, &fam, "second", &sent, true).await?;
    let (items, _) = held(&mut tx, doc).await?;
    assert_eq!((stored.len(), items.len()), (1, 1));
    tx.commit().await?;

    let mut correcting = env.tx().await?;
    let mine = correct(&mut correcting, &fam, &stored[0], &[]).await?;
    let mut approving = env.tx().await?;
    let waiter = backend(&mut approving).await?;
    let (approved, waited) = tokio::join!(
        review::accept(&mut approving, items[0], fam.user("alex"), None),
        commit_once_waited_for(&env.db.pool, correcting, waiter)
    );
    waited?;
    approved?;
    approving.commit().await?;
    let after = live(&mut *env.tx().await?, &fam).await?;
    assert_eq!(after.iter().map(|row| row.id).collect::<Vec<_>>(), [mine], "{after:?}");
    Ok(())
}

/// A person's correction of one source's record says nothing of another source's copy.
#[tokio::test]
async fn another_sources_copy_is_not_hidden_by_a_corrected_record() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let [sent, _] = kinds().swap_remove(0);
    let mine = corrected(&mut tx, &env, &fam, &sent).await?;
    let other = lab_patient("urn:synthetic-other-source", "1979-05-14");
    let (_, copy) = import_labs_for(&mut tx, &env, &fam, "other", &other, &sent, false).await?;
    assert_eq!(counts(&copy), (1, 0, 0), "{copy:?}");
    let after = live(&mut tx, &fam).await?;
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(after.contains(&mine[0]), "{after:?}");
    Ok(())
}

/// A correction stays when the file of its record is removed. Another file with the same content adds nothing.
#[tokio::test]
async fn a_corrected_record_whose_file_left_is_still_known() -> R {
    let env = Env::new().await?;
    for [sent, _] in files() {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let mine = corrected(&mut tx, &env, &fam, &sent).await?;
        let doc: Uuid = sqlx::query_scalar("select id from document where profile_id = $1")
            .bind(fam.profile("alex"))
            .fetch_one(&mut *tx)
            .await?;
        retract_document_facts_as_system(&mut tx, doc, "document retracted: test").await?;
        assert_eq!(live(&mut tx, &fam).await?, mine, "the correction left with the file");
        let (_, again) = import_labs(&mut tx, &env, &fam, "second", &sent, false).await?;
        assert_eq!(live(&mut tx, &fam).await?, mine, "a second row beside the correction");
        assert_eq!(counts(&again), (0, 0, mine.len() as i64), "{again:?}");
        tx.rollback().await?;
    }
    Ok(())
}

/// A record nobody corrected is still compared with the import itself.
#[tokio::test]
async fn a_record_nobody_corrected_is_known_and_its_update_waits() -> R {
    let env = Env::new().await?;
    for [sent, updated] in files() {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        import_labs(&mut tx, &env, &fam, "first", &sent, false).await?;
        let stored = live(&mut tx, &fam).await?;
        let n = stored.len() as i64;
        let (_, again) = import_labs(&mut tx, &env, &fam, "second", &sent, false).await?;
        assert_eq!(counts(&again), (0, 0, n), "{again:?}");
        let (_, update) = import_labs(&mut tx, &env, &fam, "third", &updated, false).await?;
        assert_eq!(counts(&update), (0, n, 0), "{update:?}");
        assert_eq!(live(&mut tx, &fam).await?, stored);
        tx.rollback().await?;
    }
    Ok(())
}
