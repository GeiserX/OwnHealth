//! A lab result a person corrected or withdrew, when its laboratory sends it again: unchanged, updated,
//! in the other order and in a second file.

mod common;

use common::{
    Env, R, assert_correction_stands, correct_lab, family, held_labs, import_labs, import_labs_born, import_labs_for,
    item_status, lab_patient, lab_result, live_labs, withdraw_lab,
};
use ownhealth_core::demo::Family;
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::observations::retract_observation;
use ownhealth_core::review;
use ownhealth_ingest_structured::retract::retract_document_facts_as_system;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

const A1C: &str = "Hemoglobin A1c";
const GLUCOSE: &str = "Glucose";

fn labs(a1c: f64, glucose: f64) -> [Value; 2] {
    [
        lab_result("synthetic-a1c", "4548-4", A1C, a1c, "%"),
        lab_result("synthetic-glucose", "2345-7", GLUCOSE, glucose, "mg/dL"),
    ]
}

/// Rows stored, rows held for review and rows skipped as known.
fn counts(summary: &ImportSummary) -> (i64, i64, i64) {
    let known = summary.reasons.get("duplicate").copied().unwrap_or_default();
    (summary.accepted, summary.queued, known)
}

async fn only(conn: &mut PgConnection, fam: &Family, name: &str) -> anyhow::Result<Uuid> {
    let rows = live_labs(conn, fam, name).await?;
    anyhow::ensure!(rows.len() == 1, "{name}: {rows:?}");
    Ok(rows[0].0)
}

/// Import `resources`, then correct the A1c to 5.7 and withdraw the glucose. Their ids.
async fn corrected_and_withdrawn(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    resources: &[Value],
) -> anyhow::Result<(Uuid, Uuid)> {
    let (_, first) = import_labs(&mut *conn, env, fam, "first", resources, false).await?;
    assert_eq!(counts(&first), (2, 0, 0), "{first:?}");
    let sent = only(&mut *conn, fam, A1C).await?;
    let corrected = correct_lab(&mut *conn, fam, sent, "5.7").await?;
    let withdrawn = only(&mut *conn, fam, GLUCOSE).await?;
    // a typed reason that only looks like the one a removed file leaves
    retract_observation(&mut *conn, withdrawn, "document retracted by the clinic").await?;
    Ok((corrected, withdrawn))
}

/// The person's decisions stand: the corrected A1c alone, and no glucose.
async fn assert_decisions_stand(conn: &mut PgConnection, fam: &Family, corrected: Uuid, when: &str) -> R {
    assert_eq!(
        live_labs(&mut *conn, fam, A1C).await?,
        [(corrected, "5.7".to_string())],
        "{when}"
    );
    assert!(live_labs(&mut *conn, fam, GLUCOSE).await?.is_empty(), "{when}");
    Ok(())
}

/// Each result `doc` holds names the version it would replace. The two items, A1c first.
async fn assert_both_wait(
    conn: &mut PgConnection,
    doc: Uuid,
    a1c: Uuid,
    glucose: Uuid,
    when: &str,
) -> anyhow::Result<(Uuid, Uuid)> {
    let held = held_labs(conn, doc).await?;
    let named: Vec<(&str, Option<Uuid>)> = held.iter().map(|(_, name, old)| (name.as_str(), *old)).collect();
    assert_eq!(named, [(GLUCOSE, Some(glucose)), (A1C, Some(a1c))], "{when}");
    Ok((held[1].0, held[0].0))
}

#[tokio::test]
async fn an_unchanged_export_neither_repeats_a_corrected_lab_nor_restores_a_withdrawn_one() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let sent = labs(5.9, 92.5);
    let (corrected, _) = corrected_and_withdrawn(&mut tx, &env, &fam, &sent).await?;
    for export in ["second", "third"] {
        let (doc, again) = import_labs(&mut tx, &env, &fam, export, &sent, false).await?;
        assert_eq!(counts(&again), (0, 0, 2), "{export}: {again:?}");
        assert!(held_labs(&mut tx, doc).await?.is_empty(), "{export}");
        assert_decisions_stand(&mut tx, &fam, corrected, export).await?;
    }
    // a second correction is still the same result of the laboratory
    let twice = correct_lab(&mut tx, &fam, corrected, "5.6").await?;
    let (_, again) = import_labs(&mut tx, &env, &fam, "fourth", &sent, false).await?;
    assert_eq!(counts(&again), (0, 0, 2), "{again:?}");
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(twice, "5.6".to_string())]);
    // and so is a corrected result withdrawn later
    withdraw_lab(&mut tx, twice).await?;
    let (_, again) = import_labs(&mut tx, &env, &fam, "fifth", &sent, false).await?;
    assert_eq!(counts(&again), (0, 0, 2), "{again:?}");
    assert!(live_labs(&mut tx, &fam, A1C).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn an_update_of_a_corrected_or_withdrawn_lab_waits_once_and_keeps_the_history() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (sent, updated) = (labs(5.9, 92.5), labs(6.1, 97.5));
    let (corrected, withdrawn) = corrected_and_withdrawn(&mut tx, &env, &fam, &sent).await?;

    let (doc, update) = import_labs(&mut tx, &env, &fam, "update", &updated, false).await?;
    assert_eq!(counts(&update), (0, 2, 0), "{update:?}");
    let (a1c, glucose) = assert_both_wait(&mut tx, doc, corrected, withdrawn, "the update").await?;
    assert_decisions_stand(&mut tx, &fam, corrected, "while the update waits").await?;
    // the same update in a second file asks nothing again
    let (_, second) = import_labs(&mut tx, &env, &fam, "update-copy", &updated, false).await?;
    assert_eq!(counts(&second), (0, 0, 2), "{second:?}");

    let reviewer = fam.user("alex");
    let newer = review::accept(&mut tx, a1c, reviewer, None).await?;
    let restored = review::accept(&mut tx, glucose, reviewer, None).await?;
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(newer[0], "6.1".to_string())]);
    assert_eq!(
        live_labs(&mut tx, &fam, GLUCOSE).await?,
        [(restored[0], "97.5".to_string())]
    );
    // the update follows the correction, which follows the result as first sent
    let chain: Vec<(String, String, String)> = sqlx::query_as(
        "with recursive version(id, depth) as (
            select $1::uuid, 0 union all
            select o.supersedes, v.depth + 1 from version v join observation o on o.id = v.id
            where o.supersedes is not null)
         select o.printed_value, o.status, s.kind from version v
         join observation o on o.id = v.id join src s on s.id = o.src_id order by v.depth",
    )
    .bind(newer[0])
    .fetch_all(&mut *tx)
    .await?;
    let chain: Vec<(&str, &str, &str)> = chain
        .iter()
        .map(|(v, s, k)| (v.as_str(), s.as_str(), k.as_str()))
        .collect();
    assert_eq!(
        chain,
        [
            ("6.1", "current", "fhir_import"),
            ("5.7", "superseded", "manual"),
            ("5.9", "superseded", "fhir_import"),
        ]
    );
    let old: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(withdrawn)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(old, "retracted");

    let (_, replay) = import_labs(&mut tx, &env, &fam, "update-again", &updated, false).await?;
    assert_eq!(counts(&replay), (0, 0, 2), "{replay:?}");
    // the version the person withdrew does not come back beside the approved one
    let (doc, old) = import_labs(&mut tx, &env, &fam, "old-again", &sent, false).await?;
    assert_eq!(old.accepted, 0, "{old:?}");
    assert!(
        held_labs(&mut tx, doc)
            .await?
            .iter()
            .all(|(_, name, _)| name != GLUCOSE),
        "{old:?}"
    );
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(newer[0], "6.1".to_string())]);
    assert_eq!(
        live_labs(&mut tx, &fam, GLUCOSE).await?,
        [(restored[0], "97.5".to_string())]
    );
    Ok(())
}

#[tokio::test]
async fn an_older_version_that_arrives_after_the_correction_waits_once() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (older, newer) = (labs(5.9, 92.5), labs(6.1, 97.5));
    let (corrected, withdrawn) = corrected_and_withdrawn(&mut tx, &env, &fam, &newer).await?;

    let (doc, late) = import_labs(&mut tx, &env, &fam, "late", &older, false).await?;
    assert_eq!(counts(&late), (0, 2, 0), "{late:?}");
    let (a1c, glucose) = assert_both_wait(&mut tx, doc, corrected, withdrawn, "the older version").await?;
    review::dismiss(&mut tx, a1c, fam.user("alex"), Some("keep mine")).await?;
    review::reject(&mut tx, glucose, fam.user("alex"), "keep it withdrawn").await?;
    for (export, resources) in [
        ("late-copy", &older),
        ("newer-copy", &newer),
        ("late-third-copy", &older),
    ] {
        let (_, again) = import_labs(&mut tx, &env, &fam, export, resources, false).await?;
        assert_eq!(counts(&again), (0, 0, 2), "{export}: {again:?}");
        assert_decisions_stand(&mut tx, &fam, corrected, export).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_declined_update_is_not_asked_again_but_the_next_one_is() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (corrected, withdrawn) = corrected_and_withdrawn(&mut tx, &env, &fam, &labs(5.9, 92.5)).await?;
    let updated = labs(6.1, 97.5);

    // the file of the update leaves before anyone decides: nobody declined it
    let (gone, first) = import_labs(&mut tx, &env, &fam, "update", &updated, false).await?;
    assert_eq!(counts(&first), (0, 2, 0), "{first:?}");
    for (item, ..) in held_labs(&mut tx, gone).await? {
        review::dismiss(&mut tx, item, fam.user("alex"), Some("document retracted")).await?;
    }
    retract_document_facts_as_system(&mut tx, gone, "document retracted: test").await?;
    let (doc, second) = import_labs(&mut tx, &env, &fam, "update-copy", &updated, false).await?;
    assert_eq!(counts(&second), (0, 2, 0), "{second:?}");
    let (a1c, glucose) = assert_both_wait(&mut tx, doc, corrected, withdrawn, "the second file").await?;

    review::dismiss(&mut tx, a1c, fam.user("alex"), Some("keep mine")).await?;
    review::reject(&mut tx, glucose, fam.user("alex"), "keep it withdrawn").await?;
    let (_, third) = import_labs(&mut tx, &env, &fam, "update-third-copy", &updated, false).await?;
    assert_eq!(counts(&third), (0, 0, 2), "{third:?}");
    assert_decisions_stand(&mut tx, &fam, corrected, "after both answers").await?;

    let (doc, next) = import_labs(&mut tx, &env, &fam, "next", &labs(6.3, 99.5), false).await?;
    assert_eq!(counts(&next), (0, 2, 0), "{next:?}");
    assert_both_wait(&mut tx, doc, corrected, withdrawn, "the next update").await?;
    Ok(())
}

/// A person can decline an update because its file names the wrong birth date. The same update from the
/// right file was never answered.
#[tokio::test]
async fn an_update_declined_for_its_patient_is_asked_again_by_the_right_file() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (corrected, withdrawn) = corrected_and_withdrawn(&mut tx, &env, &fam, &labs(5.9, 92.5)).await?;
    let updated = labs(6.1, 97.5);
    let (wrong, first) = import_labs_born(&mut tx, &env, &fam, "wrong", "1979-05-15", &updated, false).await?;
    assert_eq!(counts(&first), (0, 2, 0), "{first:?}");
    for (item, ..) in held_labs(&mut tx, wrong).await? {
        review::reject(&mut tx, item, fam.user("alex"), "wrong birth date").await?;
    }
    let (doc, second) = import_labs(&mut tx, &env, &fam, "right", &updated, false).await?;
    assert_eq!(counts(&second), (0, 2, 0), "{second:?}");
    assert_both_wait(&mut tx, doc, corrected, withdrawn, "the right file").await?;
    Ok(())
}

/// The update waits for the result as first sent when the person corrects that one. A later file asks
/// again, now for the corrected result.
#[tokio::test]
async fn a_lab_corrected_while_its_update_waits_is_named_by_the_next_file() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let updated = labs(6.1, 92.5);
    import_labs(&mut tx, &env, &fam, "first", &labs(5.9, 92.5), false).await?;
    let sent = only(&mut tx, &fam, A1C).await?;
    let (doc, update) = import_labs(&mut tx, &env, &fam, "update", &updated, false).await?;
    assert_eq!(counts(&update), (0, 1, 1), "{update:?}");
    let held = held_labs(&mut tx, doc).await?;
    assert_eq!(held[0].2, Some(sent));
    let corrected = correct_lab(&mut tx, &fam, sent, "5.7").await?;
    review::dismiss(&mut tx, held[0].0, fam.user("alex"), Some("corrected meanwhile")).await?;

    let (doc, again) = import_labs(&mut tx, &env, &fam, "update-copy", &updated, false).await?;
    assert_eq!(counts(&again), (0, 1, 1), "{again:?}");
    let held = held_labs(&mut tx, doc).await?;
    assert_eq!(held[0].2, Some(corrected));
    let newer = review::accept(&mut tx, held[0].0, fam.user("alex"), None).await?;
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(newer[0], "6.1".to_string())]);
    Ok(())
}

/// The two values of one resource are two results: each keeps its own decision.
#[tokio::test]
async fn each_part_of_a_panel_keeps_its_own_correction() -> R {
    const SYSTOLIC: &str = "Systolic blood pressure";
    const DIASTOLIC: &str = "Diastolic blood pressure";
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let panel = |systolic: i64| {
        let part = |code: &str, name: &str, value: i64| {
            json!({"code": {"coding": [{"system": "http://loinc.org", "code": code, "display": name}]},
                "valueQuantity": {"value": value, "unit": "mmHg", "system": "http://unitsofmeasure.org",
                    "code": "mm[Hg]"}})
        };
        [json!({
            "resourceType": "Observation", "id": "synthetic-pressure", "status": "final",
            "category": [{"coding": [{
                "system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "vital-signs"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9", "display": "Blood pressure panel"}]},
            "subject": {"reference": "Patient/alex-rivera"}, "effectiveDateTime": "2026-05-12T08:40:00+02:00",
            "component": [part("8480-6", SYSTOLIC, systolic), part("8462-4", DIASTOLIC, 82)],
        })]
    };
    let (_, first) = import_labs(&mut tx, &env, &fam, "first", &panel(128), false).await?;
    assert_eq!(counts(&first), (2, 0, 0), "{first:?}");
    let sent = only(&mut tx, &fam, SYSTOLIC).await?;
    let corrected = correct_lab(&mut tx, &fam, sent, "126").await?;
    let withdrawn = only(&mut tx, &fam, DIASTOLIC).await?;
    withdraw_lab(&mut tx, withdrawn).await?;

    let (_, again) = import_labs(&mut tx, &env, &fam, "second", &panel(128), false).await?;
    assert_eq!(counts(&again), (0, 0, 2), "{again:?}");
    let (doc, update) = import_labs(&mut tx, &env, &fam, "update", &panel(130), false).await?;
    assert_eq!(counts(&update), (0, 2, 0), "{update:?}");
    let held = held_labs(&mut tx, doc).await?;
    let named: Vec<(&str, Option<Uuid>)> = held.iter().map(|(_, name, old)| (name.as_str(), *old)).collect();
    assert_eq!(named, [(DIASTOLIC, Some(withdrawn)), (SYSTOLIC, Some(corrected))]);
    assert_eq!(
        live_labs(&mut tx, &fam, SYSTOLIC).await?,
        [(corrected, "126".to_string())]
    );
    assert!(live_labs(&mut tx, &fam, DIASTOLIC).await?.is_empty());
    Ok(())
}

/// A file every row of which waits for a person: approving the unchanged result keeps the correction, and an
/// edited row or an update is refused, as its card does not show the correction it would replace. Once the
/// correction is withdrawn, the update can be stored.
#[tokio::test]
async fn an_approved_row_of_a_reviewed_file_resolves_to_the_corrected_lab() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let a1c = |value: f64| [lab_result("synthetic-a1c", "4548-4", A1C, value, "%")];
    import_labs(&mut tx, &env, &fam, "first", &a1c(5.9), false).await?;
    let sent = only(&mut tx, &fam, A1C).await?;
    let corrected = correct_lab(&mut tx, &fam, sent, "5.7").await?;

    let (doc, _) = import_labs(&mut tx, &env, &fam, "same", &a1c(5.9), true).await?;
    let held = held_labs(&mut tx, doc).await?;
    assert_eq!(held.len(), 1, "{held:?}");
    let edits = json!({"printed_value": "5.8", "value_num": "5.8"});
    assert_correction_stands(&review::accept(&mut tx, held[0].0, fam.user("alex"), Some(&edits)).await);
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(corrected, "5.7".to_string())]);
    let stored = review::accept(&mut tx, held[0].0, fam.user("alex"), None).await?;
    assert!(
        stored.is_empty(),
        "the unchanged result was stored beside its correction"
    );
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(corrected, "5.7".to_string())]);

    let (doc, _) = import_labs(&mut tx, &env, &fam, "update", &a1c(6.1), true).await?;
    let held = held_labs(&mut tx, doc).await?;
    assert_eq!(held.len(), 1, "{held:?}");
    assert_correction_stands(&review::accept(&mut tx, held[0].0, fam.user("alex"), None).await);
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(corrected, "5.7".to_string())]);
    assert_eq!(item_status(&mut tx, held[0].0).await?, "open");

    withdraw_lab(&mut tx, corrected).await?;
    let newer = review::accept(&mut tx, held[0].0, fam.user("alex"), None).await?;
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(newer[0], "6.1".to_string())]);
    Ok(())
}

/// A bulk accept of such a file leaves the row that would replace a correction, and takes the other one.
#[tokio::test]
async fn a_bulk_accept_of_a_reviewed_file_leaves_the_row_of_a_corrected_lab() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    import_labs(&mut tx, &env, &fam, "first", &labs(5.9, 92.5), false).await?;
    let sent = only(&mut tx, &fam, A1C).await?;
    let corrected = correct_lab(&mut tx, &fam, sent, "5.7").await?;

    let (doc, _) = import_labs(&mut tx, &env, &fam, "update", &labs(6.1, 97.5), true).await?;
    let held = held_labs(&mut tx, doc).await?;
    let [glucose, a1c] = held.as_slice() else {
        anyhow::bail!("{held:?}");
    };
    let accepted = review::bulk_accept(&mut tx, doc, fam.user("alex"), 0.9).await?;
    assert_eq!(accepted, [glucose.0]);
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(corrected, "5.7".to_string())]);
    assert_eq!(item_status(&mut tx, a1c.0).await?, "open");
    let glucose = live_labs(&mut tx, &fam, GLUCOSE).await?;
    assert_eq!(glucose.len(), 1, "{glucose:?}");
    assert_eq!(glucose[0].1, "97.5");
    Ok(())
}

/// The same file for a withdrawn result: a person who approves its row stores the result again.
#[tokio::test]
async fn an_approved_row_of_a_reviewed_file_restores_a_withdrawn_lab() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let a1c = [lab_result("synthetic-a1c", "4548-4", A1C, 5.9, "%")];
    import_labs(&mut tx, &env, &fam, "first", &a1c, false).await?;
    let sent = only(&mut tx, &fam, A1C).await?;
    withdraw_lab(&mut tx, sent).await?;

    let (doc, _) = import_labs(&mut tx, &env, &fam, "same", &a1c, true).await?;
    let held = held_labs(&mut tx, doc).await?;
    assert_eq!(held.len(), 1, "{held:?}");
    assert!(live_labs(&mut tx, &fam, A1C).await?.is_empty(), "restored before a yes");
    let restored = review::accept(&mut tx, held[0].0, fam.user("alex"), None).await?;
    assert_eq!(restored.len(), 1, "the approved result was not stored");
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(restored[0], "5.9".to_string())]);
    let status: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(sent)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(status, "retracted", "the withdrawn row itself stays withdrawn");
    Ok(())
}

/// Control: a result that left with its file was not withdrawn by a person, so another file brings it
/// back, a corrected one as its laboratory sends it.
#[tokio::test]
async fn labs_that_left_with_their_file_come_back_with_the_next_one() -> R {
    for reason in ["document retracted: test", "document moved to another profile"] {
        let env = Env::new().await?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let sent = labs(5.9, 92.5);
        let (doc, _) = import_labs(&mut tx, &env, &fam, "first", &sent, false).await?;
        let stored = only(&mut tx, &fam, A1C).await?;
        correct_lab(&mut tx, &fam, stored, "5.7").await?;
        retract_document_facts_as_system(&mut tx, doc, reason).await?;
        assert!(live_labs(&mut tx, &fam, A1C).await?.is_empty(), "{reason}");
        let (_, again) = import_labs(&mut tx, &env, &fam, "second", &sent, false).await?;
        assert_eq!(counts(&again), (2, 0, 0), "{reason}: {again:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_lab_withdrawn_before_its_file_left_stays_withdrawn() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let sent = labs(5.9, 92.5);
    let (doc, _) = import_labs(&mut tx, &env, &fam, "first", &sent, false).await?;
    let glucose = only(&mut tx, &fam, GLUCOSE).await?;
    withdraw_lab(&mut tx, glucose).await?;
    retract_document_facts_as_system(&mut tx, doc, "document retracted: test").await?;
    let (_, again) = import_labs(&mut tx, &env, &fam, "second", &sent, false).await?;
    assert_eq!(counts(&again), (1, 0, 1), "{again:?}");
    assert!(live_labs(&mut tx, &fam, GLUCOSE).await?.is_empty());
    Ok(())
}

/// The identical result in another laboratory's file is that laboratory's own: a person's answer about
/// the first one does not hide it. The withdrawn glucose is stored. The A1c differs from the corrected
/// value of the same moment, so it waits as a conflict. The first laboratory's own copy stays hidden.
#[tokio::test]
async fn another_laboratorys_copy_is_not_hidden_by_a_correction_or_a_withdrawal() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let other = lab_patient("urn:labsur", "1979-05-14");
    let sent = labs(5.9, 92.5);
    let (corrected, _) = corrected_and_withdrawn(&mut tx, &env, &fam, &sent).await?;
    let (_, same) = import_labs(&mut tx, &env, &fam, "same", &sent, false).await?;
    assert_eq!(counts(&same), (0, 0, 2), "{same:?}");
    assert_decisions_stand(&mut tx, &fam, corrected, "the same laboratory").await?;

    let (doc, copy) = import_labs_for(&mut tx, &env, &fam, "other", &other, &sent, false).await?;
    assert_eq!((copy.accepted, copy.queued, copy.skipped), (1, 1, 0), "{copy:?}");
    let glucose = live_labs(&mut tx, &fam, GLUCOSE).await?;
    assert_eq!(glucose.len(), 1, "{glucose:?}");
    assert_eq!(glucose[0].1, "92.5");
    let held = held_labs(&mut tx, doc).await?;
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].1, A1C);
    assert_eq!(live_labs(&mut tx, &fam, A1C).await?, [(corrected, "5.7".to_string())]);

    let (_, again) = import_labs(&mut tx, &env, &fam, "same-again", &sent, false).await?;
    assert_eq!(counts(&again), (0, 0, 2), "{again:?}");
    assert_eq!(live_labs(&mut tx, &fam, GLUCOSE).await?, glucose);
    Ok(())
}

/// Control: a result nobody decided about is not repeated by another laboratory's identical copy.
#[tokio::test]
async fn another_laboratorys_copy_of_an_untouched_lab_is_not_repeated() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let sent = labs(5.9, 92.5);
    import_labs(&mut tx, &env, &fam, "first", &sent, false).await?;
    let other = lab_patient("urn:labsur", "1979-05-14");
    let (_, copy) = import_labs_for(&mut tx, &env, &fam, "other", &other, &sent, false).await?;
    assert_eq!((copy.accepted, copy.queued, copy.skipped), (0, 0, 2), "{copy:?}");
    Ok(())
}

/// Two updates arrive after the person withdrew the result: one question is open at a time. The person
/// accepts the first and corrects it, and the second never stands beside that correction.
#[tokio::test]
async fn a_second_update_never_leaves_two_current_labs() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let glucose = |value: f64| [lab_result("synthetic-glucose", "2345-7", GLUCOSE, value, "mg/dL")];
    import_labs(&mut tx, &env, &fam, "first", &glucose(91.5), false).await?;
    let first = only(&mut tx, &fam, GLUCOSE).await?;
    withdraw_lab(&mut tx, first).await?;
    let (doc, second) = import_labs(&mut tx, &env, &fam, "second", &glucose(95.5), false).await?;
    assert_eq!(counts(&second), (0, 1, 0), "{second:?}");
    let (_, third) = import_labs(&mut tx, &env, &fam, "third", &glucose(97.5), false).await?;
    assert_eq!(counts(&third), (0, 0, 1), "{third:?}");

    let item = held_labs(&mut tx, doc).await?[0].0;
    let stored = review::accept(&mut tx, item, fam.user("alex"), None).await?;
    let corrected = correct_lab(&mut tx, &fam, stored[0], "96").await?;
    let (doc, third) = import_labs(&mut tx, &env, &fam, "third-copy", &glucose(97.5), false).await?;
    assert_eq!(counts(&third), (0, 1, 0), "{third:?}");
    let held = held_labs(&mut tx, doc).await?;
    assert_eq!(held[0].2, Some(corrected));
    assert_eq!(
        live_labs(&mut tx, &fam, GLUCOSE).await?,
        [(corrected, "96".to_string())]
    );
    review::dismiss(&mut tx, held[0].0, fam.user("alex"), Some("keep mine")).await?;
    for (export, value) in [("replay-2", 95.5), ("replay-3", 97.5)] {
        let (_, again) = import_labs(&mut tx, &env, &fam, export, &glucose(value), false).await?;
        assert_eq!(counts(&again), (0, 0, 1), "{export}: {again:?}");
    }
    assert_eq!(
        live_labs(&mut tx, &fam, GLUCOSE).await?,
        [(corrected, "96".to_string())]
    );
    Ok(())
}
