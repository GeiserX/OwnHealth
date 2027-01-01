//! `check_drug` for an earlier day answers with what the record held at the end of that day: its medicines and its
//! labs, as its genome part does (#629). All data is made up.

mod common;

use std::collections::HashSet;

use anyhow::Context;
use common::*;
use ownhealth_core::access::{all_scopes, effective_permission};
use ownhealth_core::observations::{
    CommitOptions, commit_observation, correct_observation, get_observation, retract_observation, supersede_observation,
};
use ownhealth_core::provenance::SrcRef;
use ownhealth_core::records::{
    RecordIn, RecordOptions, add_record, retract_record, supersede_record, supersede_record_from_source,
};
use ownhealth_genome::{fact_id, synthetic};
use ownhealth_mcp::services::Lanes;
use ownhealth_mcp::tools::{AsOf, Call, drug, end_of_day};
use ownhealth_rules::drugs::{DrugDay, check_drug, past_sources};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const MEDICINE: &str = "Warfarin 5 mg";
const ENTERED: &str = "2026-04-02T12:00:00Z";
/// Something changes at noon of the 10th. The day before does not know of it, the 10th does.
const CHANGED: &str = "2026-06-10T12:00:00Z";
const BEFORE: &str = "2026-06-09";
const SINCE: &str = "2026-06-10";
/// What the answer for a past day says about later changes.
const SAYS: &str = "held at the end of that day";

/// Set when a version was entered and when it was replaced or withdrawn, which every write stamps with the clock.
async fn stamp(w: &World, table: &str, id: Uuid, entered: &str, left: Option<&str>) -> R {
    let left = left.map_or(String::new(), |t| format!(", superseded_at = '{t}'"));
    w.exec(&format!(
        "alter table {table} disable trigger user;
         update {table} set recorded_at = '{entered}'{left} where id = '{id}';
         alter table {table} enable trigger user;"
    ))
    .await
}

fn medicine(alex: Uuid, labels: Value) -> anyhow::Result<RecordIn> {
    Ok(RecordIn::from_json(
        "medication",
        json!({"profile_id": alex, "name": MEDICINE, "ingredient": "warfarin", "started": "2026-03-01",
               "sensitivity": labels}),
    )?)
}

fn inr(value: &str) -> Obs {
    obs("INR", value, Some("{INR}"), "inr", Some("6301-6"), "2026-04-01")
}

async fn add_medicine(w: &World, entered: &str) -> anyhow::Result<Uuid> {
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let src = SrcRef::New(manual(alex));
    let med = add_record(&mut c, &medicine(alex, json!([]))?, &src, RecordOptions::new("person")).await?;
    stamp(w, "medication_statement", med.id, entered, None).await?;
    Ok(med.id)
}

async fn add_inr(w: &World, value: &str, entered: &str) -> anyhow::Result<Uuid> {
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let src = SrcRef::New(manual(alex));
    let lab = commit_observation(&mut c, &inr(value).model(alex)?, &src, CommitOptions::new("person")).await?;
    stamp(w, "observation", lab.id, entered, None).await?;
    Ok(lab.id)
}

/// The drug check of warfarin: whether the medicine counts as taken, whether it is listed, and the INR it shows.
async fn told(agent: &Client, as_of: Option<&str>) -> anyhow::Result<(Value, bool, Value)> {
    told_of(agent, "alex", as_of).await
}

/// [`told`], with the profile by its short name or by the handle that the token has for it.
async fn told_of(agent: &Client, profile: &str, as_of: Option<&str>) -> anyhow::Result<(Value, bool, Value)> {
    let mut args = json!({"profile": profile, "drug": "warfarin"});
    if let Some(day) = as_of {
        args["as_of"] = json!(day);
    }
    let env = agent.call_tool("check_drug", args).await?.ok();
    let data = &env["data"];
    let labs: Vec<_> = data["relevant_labs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["alias_group"] == "inr")
        .collect();
    assert_eq!(labs.len(), 1, "the answer always has a row for the INR: {env}");
    Ok((
        data["drug"]["currently_taking"].clone(),
        data["current_medications_relevant"].to_string().contains(MEDICINE),
        labs[0]["value"].clone(),
    ))
}

/// The whole answer about a drug for a past day, without its own clock.
async fn whole(agent: &Client, drug: &str, day: &str) -> anyhow::Result<Value> {
    let args = json!({"profile": "alex", "drug": drug, "as_of": day});
    let mut env = agent.call_tool("check_drug", args).await?.ok();
    assert!(env["generated_at"].is_string(), "{env}");
    env["generated_at"] = Value::Null;
    Ok(env)
}

/// A file of Alex, with nothing read from it yet.
async fn file(w: &World) -> anyhow::Result<Uuid> {
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, pages) \
         values ($1, $2, decode(md5($3), 'hex'), 'application/pdf', 1, 'lab_report', 1) returning id",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(Uuid::new_v4().to_string())
    .fetch_one(&mut *w.conn().await?)
    .await?;
    Ok(doc)
}

async fn withdraw(w: &World, doc: Uuid) -> R {
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *w.conn().await?)
        .await?;
    Ok(())
}

/// A file of Alex that gave a medicine, a lab result or both on [`ENTERED`] and was withdrawn on [`CHANGED`].
async fn withdrawn_file(w: &World, med: Option<RecordIn>, lab: Option<Obs>) -> anyhow::Result<Uuid> {
    let alex = w.pid("alex");
    let doc = file(w).await?;
    let mut c = w.conn().await?;
    let src = || SrcRef::New(region(alex, doc, [10.0, 20.0, 30.0, 40.0]));
    if let Some(med) = med {
        let med = add_record(&mut c, &med, &src(), RecordOptions::new("person")).await?;
        retract_record(&mut c, "medication", med.id, "Its file was withdrawn").await?;
        stamp(w, "medication_statement", med.id, ENTERED, Some(CHANGED)).await?;
    }
    if let Some(lab) = lab {
        let lab = lab.doc(doc).model(alex)?;
        let lab = commit_observation(&mut c, &lab, &src(), CommitOptions::new("person")).await?;
        retract_observation(&mut c, lab.id, "Its file was withdrawn").await?;
        stamp(w, "observation", lab.id, ENTERED, Some(CHANGED)).await?;
    }
    withdraw(w, doc).await?;
    Ok(doc)
}

/// The file is deleted, or goes to Sam.
async fn leave(w: &World, doc: Uuid, deleted: bool) -> R {
    let mut c = w.conn().await?;
    let done = if deleted {
        sqlx::query("delete from document where id = $1").bind(doc)
    } else {
        sqlx::query("update document set profile_id = $2 where id = $1")
            .bind(doc)
            .bind(w.pid("sam"))
    };
    assert_eq!(done.execute(&mut *c).await?.rows_affected(), 1);
    Ok(())
}

/// A new version of both on [`CHANGED`], with a sensitive label.
async fn label_both(w: &World, med: Uuid, lab: Uuid) -> R {
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let src = || SrcRef::New(manual(alex));
    let next = medicine(alex, json!(["mental_health"]))?;
    let next = supersede_record(&mut c, med, &next, &src(), "person", "Synthetic label").await?;
    stamp(w, "medication_statement", med, ENTERED, Some(CHANGED)).await?;
    stamp(w, "medication_statement", next.id, CHANGED, None).await?;
    let next = inr("2.4").sensitive("mental_health").model(alex)?;
    let next = supersede_observation(&mut c, lab, &next, &src(), "person", "Synthetic label", None).await?;
    stamp(w, "observation", lab, ENTERED, Some(CHANGED)).await?;
    stamp(w, "observation", next.id, CHANGED, None).await
}

/// Paroxetine changes what a CYP2D6 result means for codeine.
fn paroxetine(alex: Uuid) -> anyhow::Result<RecordIn> {
    Ok(RecordIn::from_json(
        "medication",
        json!({"profile_id": alex, "name": "Paroxetine", "ingredient": "paroxetine", "strength": "20 mg",
               "started": "2026-04-01"}),
    )?)
}

/// A normal CYP2D6 result of Alex, on file since [`ENTERED`].
async fn seed_cyp2d6(w: &World) -> R {
    let mut doc = synthetic::sam_facts();
    doc["subject"]["sample_id"] = json!("PD-01");
    doc["facts"] = json!([{
        "id": fact_id("pgx", "CYP2D6", "CYP2D6"),
        "category": "pgx",
        "gene": "CYP2D6",
        "value": {"diplotype": "*1/*1", "phenotype": "Normal Metabolizer", "activity_score": 2.0, "call_state": "alt"},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    }]);
    let (blobs, home, on) = (&w.rt.blobs, w.family.household_id, Some(ENTERED.parse()?));
    let mut c = w.conn().await?;
    synthetic::seed_genome(&mut c, blobs, home, w.pid("alex"), &doc, &[], "genome-facts.json", on).await?;
    Ok(())
}

/// An agent of somebody without the right to sensitive records.
async fn narrow_agent(w: &World) -> anyhow::Result<Client> {
    let mut scopes = all_scopes();
    scopes.remove("read:sensitive");
    w.connect_real(&w.tok_scopes(scopes).await?).await
}

async fn agent(w: &World) -> anyhow::Result<Client> {
    w.connect_real(&w.tok().await?).await
}

#[tokio::test]
async fn a_medicine_entered_later_is_not_in_the_answer_for_an_earlier_day() -> R {
    let w = world().await?;
    add_medicine(&w, CHANGED).await?;
    let agent = agent(&w).await?;
    for (as_of, known) in [(None, true), (Some(SINCE), true), (Some(BEFORE), false)] {
        let (taking, listed, _) = told(&agent, as_of).await?;
        assert_eq!((taking, listed), (json!(known), known), "as_of {as_of:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_medicine_withdrawn_later_stays_in_the_answer_for_an_earlier_day() -> R {
    let w = world().await?;
    let id = add_medicine(&w, ENTERED).await?;
    retract_record(&mut *w.conn().await?, "medication", id, "Entered in error").await?;
    stamp(&w, "medication_statement", id, ENTERED, Some(CHANGED)).await?;
    let agent = agent(&w).await?;
    for (as_of, known) in [(None, false), (Some(SINCE), false), (Some(BEFORE), true)] {
        let (taking, listed, _) = told(&agent, as_of).await?;
        assert_eq!((taking, listed), (json!(known), known), "as_of {as_of:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_lab_result_entered_later_is_not_in_the_answer_for_an_earlier_day() -> R {
    let w = world().await?;
    add_inr(&w, "2.4", CHANGED).await?;
    let agent = agent(&w).await?;
    for (as_of, value) in [
        (None, json!("2.4")),
        (Some(SINCE), json!("2.4")),
        (Some(BEFORE), Value::Null),
    ] {
        assert_eq!(told(&agent, as_of).await?.2, value, "as_of {as_of:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_lab_result_corrected_or_withdrawn_later_shows_as_it_was_on_an_earlier_day() -> R {
    let w = world().await?;
    let first = add_inr(&w, "2.4", ENTERED).await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let src = SrcRef::New(manual(alex));
    let next = inr("3.1").model(alex)?;
    let next = supersede_observation(&mut c, first, &next, &src, "person", "Misread", None).await?;
    stamp(&w, "observation", first, ENTERED, Some(CHANGED)).await?;
    stamp(&w, "observation", next.id, CHANGED, None).await?;
    let agent = agent(&w).await?;
    for (as_of, value) in [(None, "3.1"), (Some(SINCE), "3.1"), (Some(BEFORE), "2.4")] {
        assert_eq!(told(&agent, as_of).await?.2, value, "corrected, as_of {as_of:?}");
    }
    retract_observation(&mut c, next.id, "Another person's result").await?;
    let withdrawn = "2026-07-01T12:00:00Z";
    stamp(&w, "observation", next.id, CHANGED, Some(withdrawn)).await?;
    for (as_of, value) in [
        (None, Value::Null),
        (Some("2026-07-01"), Value::Null),
        (Some("2026-06-30"), json!("3.1")),
        (Some(BEFORE), json!("2.4")),
    ] {
        assert_eq!(told(&agent, as_of).await?.2, value, "withdrawn, as_of {as_of:?}");
    }
    Ok(())
}

/// A label counts as of now: a version that a later one marks as sensitive stays out of the answer for the day before.
/// The labs of a drug check leave sensitive results out for every reader.
#[tokio::test]
async fn an_earlier_day_does_not_show_what_was_marked_as_sensitive_later() -> R {
    let w = world().await?;
    let (med, lab) = (add_medicine(&w, ENTERED).await?, add_inr(&w, "2.4", ENTERED).await?);
    label_both(&w, med, lab).await?;
    let (narrow, full) = (narrow_agent(&w).await?, agent(&w).await?);
    for as_of in [None, Some(SINCE), Some(BEFORE)] {
        assert_eq!(
            told(&narrow, as_of).await?,
            (json!(false), false, Value::Null),
            "as_of {as_of:?}"
        );
        assert_eq!(
            told(&full, as_of).await?,
            (json!(true), true, Value::Null),
            "as_of {as_of:?}"
        );
    }
    Ok(())
}

/// Without the right to sensitive records, the whole answer for the day before is the one of a record that never held
/// the medicine and the result that got a label later.
#[tokio::test]
async fn an_earlier_day_reads_as_if_what_was_marked_later_never_was_there() -> R {
    let w = world().await?;
    let narrow = narrow_agent(&w).await?;
    let without = whole(&narrow, "warfarin", BEFORE).await?;
    let (med, lab) = (add_medicine(&w, ENTERED).await?, add_inr(&w, "2.4", ENTERED).await?);
    let unmarked = told(&narrow, Some(BEFORE)).await?;
    assert_eq!(unmarked, (json!(true), true, json!("2.4")), "nothing is marked yet");
    label_both(&w, med, lab).await?;
    let marked = whole(&narrow, "warfarin", BEFORE).await?;
    assert_eq!(marked, without, "the whole answer");
    Ok(())
}

#[tokio::test]
async fn what_a_withdrawn_file_gave_stays_in_the_answer_for_an_earlier_day() -> R {
    let w = world().await?;
    let med = medicine(w.pid("alex"), json!([]))?;
    withdrawn_file(&w, Some(med), Some(inr("2.4"))).await?;
    let agent = agent(&w).await?;
    assert_eq!(told(&agent, Some(BEFORE)).await?, (json!(true), true, json!("2.4")));
    assert_eq!(told(&agent, Some(SINCE)).await?, (json!(false), false, Value::Null));
    Ok(())
}

/// The whole answer for the day before is the one of a record that never held the medicine.
#[tokio::test]
async fn a_medicine_whose_file_left_the_profile_does_not_count_on_an_earlier_day() -> R {
    for deleted in [false, true] {
        let w = world().await?;
        let agent = agent(&w).await?;
        let without = whole(&agent, "warfarin", BEFORE).await?;
        let doc = withdrawn_file(&w, Some(medicine(w.pid("alex"), json!([]))?), None).await?;
        assert_eq!(told(&agent, Some(BEFORE)).await?.0, json!(true), "still in the profile");
        leave(&w, doc, deleted).await?;
        assert_eq!(whole(&agent, "warfarin", BEFORE).await?, without, "deleted: {deleted}");
    }
    Ok(())
}

/// The whole answer for the day before is the one of a record that never held the result.
#[tokio::test]
async fn a_lab_result_whose_file_left_the_profile_does_not_count_on_an_earlier_day() -> R {
    for deleted in [false, true] {
        let w = world().await?;
        let agent = agent(&w).await?;
        let without = whole(&agent, "warfarin", BEFORE).await?;
        let doc = withdrawn_file(&w, None, Some(inr("2.4"))).await?;
        assert_eq!(
            told(&agent, Some(BEFORE)).await?.2,
            json!("2.4"),
            "still in the profile"
        );
        leave(&w, doc, deleted).await?;
        assert_eq!(whole(&agent, "warfarin", BEFORE).await?, without, "deleted: {deleted}");
    }
    Ok(())
}

/// A medicine that changes what a genome result means chooses the guidance of the earlier day only while its file is
/// in the profile. After that, the guidance is the one for the result alone.
#[tokio::test]
async fn an_inhibitor_whose_file_left_the_profile_changes_no_guidance_on_an_earlier_day() -> R {
    for deleted in [false, true] {
        let w = world().await?;
        seed_cyp2d6(&w).await?;
        let agent = agent(&w).await?;
        let without = whole(&agent, "codeine", BEFORE).await?;
        let quoted = without["data"]["guidance"].as_array().is_some_and(|g| !g.is_empty());
        assert!(quoted, "the result alone has guidance: {without}");
        let doc = withdrawn_file(&w, Some(paroxetine(w.pid("alex"))?), None).await?;
        let converted = whole(&agent, "codeine", BEFORE).await?;
        assert_eq!(converted["data"]["phenoconversion"][0]["computed"], true, "{converted}");
        let other = converted["data"]["guidance"] != without["data"]["guidance"];
        assert!(other, "the medicine changes the guidance: {converted}");
        leave(&w, doc, deleted).await?;
        assert_eq!(whole(&agent, "codeine", BEFORE).await?, without, "deleted: {deleted}");
    }
    Ok(())
}

/// The answer for a past day says that later changes are missing, also when there is none: the line tells nothing about
/// the record. The answers of today do not have it.
#[tokio::test]
async fn every_answer_for_a_past_day_says_that_later_changes_are_missing() -> R {
    let w = world().await?;
    let today = today();
    let agent = agent(&w).await?;
    let mut said = Vec::new();
    for entered in [false, true] {
        if entered {
            add_medicine(&w, CHANGED).await?;
        }
        for day in [None, Some(today), today.pred_opt(), BEFORE.parse().ok()] {
            let mut args = json!({"profile": "alex", "drug": "warfarin"});
            if let Some(day) = day {
                args["as_of"] = json!(day.to_string());
            }
            let env = agent.call_tool("check_drug", args).await?.ok();
            said.push(env["limitations"].to_string().contains(SAYS));
        }
    }
    assert_eq!(said, [false, false, true, true, false, false, true, true]);
    Ok(())
}

/// The last microsecond of a day belongs to it, and midnight to the next day.
#[tokio::test]
async fn a_change_at_midnight_belongs_to_the_day_that_starts() -> R {
    for (moment, same_day) in [("2026-06-09T23:59:59.999999Z", true), ("2026-06-10T00:00:00Z", false)] {
        let w = world().await?;
        add_medicine(&w, moment).await?;
        let lab = add_inr(&w, "2.4", ENTERED).await?;
        retract_observation(&mut *w.conn().await?, lab, "Entered in error").await?;
        stamp(&w, "observation", lab, ENTERED, Some(moment)).await?;
        let agent = agent(&w).await?;
        let value = if same_day { Value::Null } else { json!("2.4") };
        let before = told(&agent, Some(BEFORE)).await?;
        assert_eq!(before, (json!(same_day), same_day, value), "the day before, {moment}");
        let since = told(&agent, Some(SINCE)).await?;
        assert_eq!(since, (json!(true), true, Value::Null), "the day itself, {moment}");
    }
    Ok(())
}

/// Nobody knows yet what a day to come will hold: the answer reads the record as it is.
#[tokio::test]
async fn a_day_to_come_reads_the_record_as_it_is() -> R {
    let w = world().await?;
    add_medicine(&w, CHANGED).await?;
    let lab = add_inr(&w, "2.4", ENTERED).await?;
    retract_observation(&mut *w.conn().await?, lab, "Entered in error").await?;
    let day = today() + chrono::Days::new(30);
    let agent = agent(&w).await?;
    let day = day.to_string();
    assert_eq!(told(&agent, Some(&day)).await?, (json!(true), true, Value::Null));
    let env = whole(&agent, "warfarin", &day).await?;
    assert!(!env["limitations"].to_string().contains(SAYS), "{env}");
    Ok(())
}

/// A withdrawn medicine that comes back with an update of its source is missing only on the days in between.
#[tokio::test]
async fn a_medicine_that_came_back_is_missing_only_while_it_was_withdrawn() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let first = add_medicine(&w, ENTERED).await?;
    let mut c = w.conn().await?;
    retract_record(&mut c, "medication", first, "Entered in error").await?;
    let (again, src) = (medicine(alex, json!([]))?, SrcRef::New(manual(alex)));
    let again = supersede_record_from_source(&mut c, first, &again, &src, "person", "Sent again").await?;
    stamp(&w, "medication_statement", first, ENTERED, Some(CHANGED)).await?;
    stamp(&w, "medication_statement", again.id, "2026-06-20T12:00:00Z", None).await?;
    let agent = agent(&w).await?;
    for (as_of, known) in [
        (None, true),
        (Some(BEFORE), true),
        (Some(SINCE), false),
        (Some("2026-06-19"), false),
        (Some("2026-06-20"), true),
    ] {
        let (taking, listed, _) = told(&agent, as_of).await?;
        assert_eq!((taking, listed), (json!(known), known), "as_of {as_of:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_medicine_corrected_to_another_one_shows_as_it_was_on_an_earlier_day() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let first = add_medicine(&w, ENTERED).await?;
    let src = SrcRef::New(manual(alex));
    let next = supersede_record(
        &mut *w.conn().await?,
        first,
        &paroxetine(alex)?,
        &src,
        "person",
        "Misread",
    )
    .await?;
    stamp(&w, "medication_statement", first, ENTERED, Some(CHANGED)).await?;
    stamp(&w, "medication_statement", next.id, CHANGED, None).await?;
    let agent = agent(&w).await?;
    for (day, warfarin) in [(BEFORE, true), (SINCE, false)] {
        let mut taking = Vec::new();
        for drug in ["warfarin", "paroxetine"] {
            let env = whole(&agent, drug, day).await?;
            taking.push(env["data"]["drug"]["currently_taking"].clone());
        }
        assert_eq!(taking, [json!(warfarin), json!(!warfarin)], "{day}");
    }
    Ok(())
}

/// A correction cites a source of its own, and the result still comes from the file. Two corrections, then the file
/// is withdrawn and leaves: the whole answer for the day before is the one of a record that never held the result.
#[tokio::test]
async fn a_corrected_lab_result_whose_file_left_the_profile_does_not_count_on_an_earlier_day() -> R {
    for deleted in [false, true] {
        let w = world().await?;
        let (alex, person) = (w.pid("alex"), w.user("alex"));
        let agent = agent(&w).await?;
        let without = whole(&agent, "warfarin", BEFORE).await?;
        let doc = file(&w).await?;
        let mut c = w.conn().await?;
        let src = SrcRef::New(region(alex, doc, [10.0, 20.0, 30.0, 40.0]));
        let first = inr("2.4").doc(doc).model(alex)?;
        let mut last = commit_observation(&mut c, &first, &src, CommitOptions::new("person"))
            .await?
            .id;
        let mut entered = ENTERED;
        for (value, corrected) in [("3.1", "2026-04-10T12:00:00Z"), ("2.9", "2026-04-20T12:00:00Z")] {
            let previous = get_observation(&mut c, last).await?.context("the version before")?;
            let (next, src) = (inr(value).model(alex)?, SrcRef::New(manual(alex)));
            let timing = previous.timing();
            let next = correct_observation(&mut c, &previous, next, &src, "Misread", person, &timing).await?;
            stamp(&w, "observation", last, entered, Some(corrected)).await?;
            (last, entered) = (next.id, corrected);
        }
        retract_observation(&mut c, last, "Its file was withdrawn").await?;
        stamp(&w, "observation", last, entered, Some(CHANGED)).await?;
        withdraw(&w, doc).await?;
        let kept = told(&agent, Some(BEFORE)).await?.2;
        assert_eq!(kept, json!("2.9"), "still in the profile");
        leave(&w, doc, deleted).await?;
        assert_eq!(whole(&agent, "warfarin", BEFORE).await?, without, "deleted: {deleted}");
    }
    Ok(())
}

/// A medicine that a person corrected belongs to the profile: it stays on the list when the file of its first version
/// goes to another profile. An earlier day tells the same, and only the first version does not count.
#[tokio::test]
async fn a_medicine_that_a_person_corrected_does_not_leave_with_the_file() -> R {
    for deleted in [false, true] {
        let w = world().await?;
        let alex = w.pid("alex");
        let doc = file(&w).await?;
        let mut c = w.conn().await?;
        let src = SrcRef::New(region(alex, doc, [10.0, 20.0, 30.0, 40.0]));
        let first = medicine(alex, json!([]))?;
        let first = add_record(&mut c, &first, &src, RecordOptions::new("person")).await?;
        let (next, src) = (medicine(alex, json!([]))?, SrcRef::New(manual(alex)));
        let next = supersede_record(&mut c, first.id, &next, &src, "person", "Misread").await?;
        let corrected = "2026-04-20T12:00:00Z";
        stamp(&w, "medication_statement", first.id, ENTERED, Some(corrected)).await?;
        retract_record(&mut c, "medication", next.id, "No longer taken").await?;
        stamp(&w, "medication_statement", next.id, corrected, Some(CHANGED)).await?;
        withdraw(&w, doc).await?;
        leave(&w, doc, deleted).await?;
        let agent = agent(&w).await?;
        for (day, known) in [("2026-04-15", false), (BEFORE, true), (SINCE, false)] {
            let (taking, listed, _) = told(&agent, Some(day)).await?;
            assert_eq!((taking, listed), (json!(known), known), "{day}, deleted: {deleted}");
        }
    }
    Ok(())
}

/// The whole answer for the day before is the one of a record that never held what cites a source that the reader may
/// not see.
#[tokio::test]
async fn an_earlier_day_is_calculated_only_from_what_the_reader_may_see() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    seed_cyp2d6(&w).await?;
    add_inr(&w, "2.4", ENTERED).await?;
    let (narrow, full) = (narrow_agent(&w).await?, agent(&w).await?);
    let warfarin = whole(&narrow, "warfarin", BEFORE).await?;
    let codeine = whole(&narrow, "codeine", BEFORE).await?;

    // one entry of the diary gave a sensitive condition, two medicines and a newer result
    let mut c = w.conn().await?;
    let condition = json!({"profile_id": alex, "text": "Synthetic condition", "sensitivity": ["mental_health"]});
    let shared = SrcRef::Id(add_record_json(&mut c, "condition", condition, alex).await?);
    for med in [medicine(alex, json!([]))?, paroxetine(alex)?] {
        let med = add_record(&mut c, &med, &shared, RecordOptions::new("person")).await?;
        retract_record(&mut c, "medication", med.id, "Entered in error").await?;
        stamp(&w, "medication_statement", med.id, ENTERED, Some(CHANGED)).await?;
    }
    let newer = obs("INR", "3.9", Some("{INR}"), "inr", Some("6301-6"), "2026-05-01").model(alex)?;
    let newer = commit_observation(&mut c, &newer, &shared, CommitOptions::new("person")).await?;
    retract_observation(&mut c, newer.id, "Entered in error").await?;
    stamp(&w, "observation", newer.id, ENTERED, Some(CHANGED)).await?;

    let seen = told(&full, Some(BEFORE)).await?;
    assert_eq!(seen, (json!(true), true, json!("3.9")), "with the right to see them");
    let converted = whole(&full, "codeine", BEFORE).await?;
    assert_eq!(converted["data"]["phenoconversion"][0]["computed"], true, "{converted}");
    assert_eq!(whole(&narrow, "warfarin", BEFORE).await?, warfarin, "without it");
    assert_eq!(whole(&narrow, "codeine", BEFORE).await?, codeine, "without it");
    Ok(())
}

/// A result and the journal note about it can cite one source. A call that names the profile by its handle asks for the
/// rights to the result alone, and one that names it by the short name for the rights to both.
#[tokio::test]
async fn an_earlier_day_asks_for_the_rights_that_the_form_of_the_call_needs() -> R {
    let w = world().await?;
    let lab = add_inr(&w, "2.4", ENTERED).await?;
    sqlx::query(
        "insert into note (profile_id, kind, author_kind, author_id, lang, attach_to, body, effective_at, src_id) \
         select profile_id, 'journal', 'person', $2, 'en', src_id, 'Made up.', now(), src_id from observation where id = $1",
    )
    .bind(lab)
    .bind(w.user("alex"))
    .execute(&mut *w.conn().await?)
    .await?;
    let token = w.tok_scopes(without(&["read:summary"])).await?;
    let (agent, handle) = (w.connect_real(&token).await?, w.handle(&token, "alex").await?);
    let by_handle = told_of(&agent, &handle, Some(BEFORE)).await?.2;
    assert_eq!(by_handle, "2.4", "the note is not asked");
    assert_eq!(
        told(&agent, Some(BEFORE)).await?.2,
        Value::Null,
        "the note is asked too"
    );
    Ok(())
}

/// What comes to the record after the sources were asked about is not in the answer.
#[tokio::test]
async fn an_earlier_day_is_read_only_from_the_sources_that_were_asked_about() -> R {
    let w = world().await?;
    let (alex, scopes) = (w.pid("alex"), all_scopes());
    let day: chrono::NaiveDate = BEFORE.parse()?;
    let mut c = w.conn().await?;
    let asked = past_sources(&mut c, alex, "warfarin", &scopes, day).await?;
    add_medicine(&w, ENTERED).await?;
    add_inr(&w, "2.4", ENTERED).await?;
    let asked_again = past_sources(&mut c, alex, "warfarin", &scopes, day).await?;
    let mut read = Vec::new();
    for sources in [asked, asked_again] {
        let sources: HashSet<String> = sources.into_iter().collect();
        let on = DrugDay::Past(day, &sources);
        let data = check_drug(&mut c, alex, "warfarin", &scopes, "en", on).await?;
        let labs = data["relevant_labs"].as_array().context("the labs")?;
        let inr = labs.iter().find(|l| l["alias_group"] == "inr").context("the INR")?;
        read.push(json!([data["drug"]["currently_taking"], inr["value"]]));
    }
    assert_eq!(read, [json!([false, null]), json!([true, "2.4"])]);
    Ok(())
}

/// A past day is one that the caller names. A call without `as_of` can still work with the day before today: on a later
/// page after midnight, or when the clock of the database is behind.
#[tokio::test]
async fn a_call_that_names_no_day_reads_the_record_as_it_is() -> R {
    let w = world().await?;
    add_medicine(&w, &chrono::Utc::now().to_rfc3339()).await?;
    let day = today().pred_opt().context("the day before today")?;
    let token = w.tok().await?;
    let mut c = w.conn().await?;
    let principal = ownhealth_auth::tokens::verify_token(&mut c, &token)
        .await?
        .context("synthetic token")?;
    let perm = effective_permission(&mut c, &principal, w.pid("alex")).await?;
    for named in [false, true] {
        let mut args = Map::from_iter([("drug".to_string(), json!("warfarin"))]);
        if named {
            args.insert("as_of".into(), json!(day.to_string()));
        }
        let mut call = Call {
            conn: &mut c,
            rt: &w.rt,
            svc: &Lanes,
            principal: &principal,
            perm: Some(perm.clone()),
            args,
            as_of: AsOf {
                day,
                at: Some(end_of_day(day)),
                label: day.to_string(),
            },
            lang: "en".into(),
            units: "si".into(),
            mode: "full".into(),
            offset: 0,
            inner_cursor: None,
            usage: Default::default(),
            limits: Default::default(),
            tool: "check_drug".into(),
            majority: 18,
            family_history: None,
            state: None,
        };
        let answer = drug::check_drug(&mut call).await;
        let answer = answer.map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let says = json!(answer.limitations).to_string().contains(SAYS);
        let taking = answer.data["drug"]["currently_taking"].clone();
        assert_eq!((taking, says), (json!(!named), named), "named: {named}");
    }
    Ok(())
}
