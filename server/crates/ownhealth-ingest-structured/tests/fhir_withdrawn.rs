//! An entry that a person withdrew, when a source sends it again (issue 684): unchanged it stays withdrawn, and a new
//! version of it waits for a person. An entry that left with its file comes back with a file that holds it.
//! Synthetic data only.

mod common;

use std::slice::from_ref;

use common::{Env, JSON, R, family, fhir_file, store_doc};
use ownhealth_core::access::{all_scopes, set_grant};
use ownhealth_core::demo::Family;
use ownhealth_core::documents::{
    MOVED_WITH_DOCUMENT, RETRACTED_WITH_DOCUMENT, document_is_sensitive, mark_reviewed_ingest,
};
use ownhealth_core::family::{self, LinkChange, MemberIn};
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::observations::{correct_observation, get_observation_for_profile, retract_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{
    list_records, prepare_record_patch, retract_record, supersede_record_with_decision, table_of,
};
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_ingest_structured::fhir::import_fhir;
use ownhealth_ingest_structured::manual::{ManualBuildIn, prepare_manual_observation};
use ownhealth_ingest_structured::retract::retract_document_facts_as_system;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

const ISSUER: &str = "urn:synthetic-issuer-withdrawn";
const OTHER_ISSUER: &str = "urn:synthetic-issuer-other";
const LABEL: &str = "mental_health";

/// What a person corrects by hand.
enum Correction {
    /// A field of a clinical record of this kind.
    Record(&'static str, &'static str, &'static str),
    /// The value of a result in percent.
    Result(&'static str),
    /// The name of a relative.
    Relative(&'static str),
}

impl Correction {
    fn table(&self) -> anyhow::Result<&'static str> {
        Ok(match self {
            Correction::Record(kind, ..) => table_of(kind)?,
            Correction::Result(_) => "observation",
            Correction::Relative(_) => family::TABLE,
        })
    }
}

/// The resource `id` of the synthetic patient summary.
fn resource(id: &str) -> anyhow::Result<Value> {
    let summary: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    summary["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| &entry["resource"])
        .find(|resource| resource["id"] == id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no resource {id} in the fixture"))
}

/// The file `export` of `issuer` that holds `resources`.
fn file_of(issuer: &str, export: &str, resources: &[Value]) -> anyhow::Result<Vec<u8>> {
    let mut patient = resource("alex-rivera")?;
    patient["identifier"] = json!([{"system": issuer, "value": "synthetic-alex"}]);
    let entries: Vec<Value> = std::iter::once(&patient)
        .chain(resources)
        .map(|resource| json!({"resource": resource}))
        .collect();
    let bundle = json!({"resourceType": "Bundle", "id": export, "type": "collection", "entry": entries});
    Ok(serde_json::to_vec(&bundle)?)
}

/// Import `resources` as the file `export` of `issuer`.
async fn import_from(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    issuer: &str,
    export: &str,
    resources: &[Value],
) -> anyhow::Result<(Uuid, ImportSummary)> {
    let data = file_of(issuer, export, resources)?;
    let doc = store_doc(&mut *conn, &env.blobs, fam, "alex", &data, "export.json", JSON).await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

async fn import(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    export: &str,
    resources: &[Value],
) -> anyhow::Result<(Uuid, ImportSummary)> {
    import_from(conn, env, fam, ISSUER, export, resources).await
}

async fn waiting(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<ReviewItem>> {
    let query = ItemQuery {
        document_id: Some(doc),
        status: Some("open".into()),
        ..ItemQuery::default()
    };
    Ok(review::list_items(conn, &query).await?)
}

/// The versions of `table` a reader of Alex's profile sees now, each with the one it replaced.
async fn shown(conn: &mut PgConnection, fam: &Family, table: &str) -> anyhow::Result<Vec<(Uuid, Option<Uuid>)>> {
    let sql = format!(
        "select id, supersedes from {table} where profile_id = $1 and status in ('current', 'provisional') order by id"
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(fam.profile("alex"))
        .fetch_all(conn)
        .await?)
}

async fn correct(conn: &mut PgConnection, fam: &Family, old: Uuid, correction: &Correction) -> anyhow::Result<Uuid> {
    let (alex, user) = (fam.profile("alex"), fam.user("alex"));
    let src = SrcRef::New(SrcIn::manual(Some(user)));
    Ok(match correction {
        Correction::Record(kind, field, value) => {
            let stored = list_records(&mut *conn, kind, alex, None, true)
                .await?
                .into_iter()
                .find(|row| row["id"] == json!(old))
                .ok_or_else(|| anyhow::anyhow!("no current {kind}"))?;
            assert_ne!(stored[*field], json!(value), "the correction changes nothing");
            let patch = Map::from_iter([((*field).to_string(), json!(value))]);
            let record = prepare_record_patch(kind, alex, Some(&stored), &patch)?;
            supersede_record_with_decision(conn, old, &record, &src, "person", "corrected", true)
                .await?
                .id
        }
        Correction::Result(value) => {
            let previous = get_observation_for_profile(&mut *conn, alex, old)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no current result"))?;
            let timing = previous.timing();
            let prepared = prepare_manual_observation(
                &mut *conn,
                &ManualBuildIn {
                    profile_id: alex,
                    user_id: user,
                    name: &previous.printed_name,
                    value,
                    value_cmp: None,
                    unit: Some("%"),
                    ref_low: None,
                    ref_high: None,
                    ref_text: None,
                    timing,
                    category: None,
                    loinc: None,
                    value_code: None,
                    previous: Some(&previous),
                    reproductive_facts: true,
                    clear_range: false,
                },
            )
            .await?;
            correct_observation(conn, &previous, prepared.observation, &src, "corrected", user, &timing)
                .await?
                .id
        }
        Correction::Relative(name) => {
            let previous = family::get(&mut *conn, old)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no current relative"))?;
            let mut member = MemberIn::new(alex, &previous.relationship);
            member.display_name = Some((*name).into());
            member.conditions.clone_from(&previous.conditions.0);
            family::supersede(conn, old, &member, &src, "person", "corrected", LinkChange::Keep)
                .await?
                .id
        }
    })
}

/// Import `sent`, check that the same export again is skipped, then correct the stored version by hand.
async fn imported_and_corrected(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    sent: &[Value],
    correction: &Correction,
) -> anyhow::Result<Uuid> {
    let table = correction.table()?;
    assert!(
        shown(&mut *conn, fam, table).await?.is_empty(),
        "the profile starts empty"
    );
    let (first, summary) = import(&mut *conn, env, fam, "first", sent).await?;
    for item in waiting(&mut *conn, first).await? {
        review::accept(&mut *conn, item.id, fam.user("alex"), None).await?;
    }
    let stored = shown(&mut *conn, fam, table).await?;
    let [(original, None)] = stored[..] else {
        anyhow::bail!("expected one new row, got {stored:?} from {summary:?}");
    };
    // control: before the correction the match works
    let (_, again) = import(&mut *conn, env, fam, "first-again", sent).await?;
    assert_eq!(again.reasons.get("duplicate"), Some(&1), "{again:?}");
    assert_eq!(shown(&mut *conn, fam, table).await?, stored);

    let corrected = correct(&mut *conn, fam, original, correction).await?;
    assert_eq!(shown(&mut *conn, fam, table).await?, [(corrected, Some(original))]);
    Ok(corrected)
}

/// One entry of each kind as its issuer sends it, an update of it, and a correction by hand.
struct Entry {
    sent: Value,
    update: Value,
    correction: Correction,
}

fn entries() -> anyhow::Result<Vec<Entry>> {
    let mother = json!({"resourceType": "FamilyMemberHistory", "id": "synthetic-mother", "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"}, "name": "Synthetic Mother",
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "MTH"}]},
        "condition": [{"code": {"text": "Asthma"}}]});
    // the medicine by its name alone, so that one resource holds all of it
    let mut medicine = resource("alex-rivera-enalapril")?;
    if let Some(fields) = medicine.as_object_mut() {
        fields.shift_remove("medicationReference");
        fields.insert("medicationCodeableConcept".into(), json!({"text": "Enalapril"}));
    }
    let entry = |sent: Value, at: &str, value: Value, correction| -> anyhow::Result<Entry> {
        let mut update = sent.clone();
        let field = update
            .pointer_mut(at)
            .ok_or_else(|| anyhow::anyhow!("no {at} in the fixture"))?;
        anyhow::ensure!(*field != value, "{at}: the update changes nothing");
        *field = value;
        Ok(Entry {
            sent,
            update,
            correction,
        })
    };
    Ok(vec![
        entry(
            resource("alex-rivera-htn")?,
            "/onsetDateTime",
            json!("2014-03"),
            Correction::Record("condition", "text", "High blood pressure, corrected"),
        )?,
        entry(
            medicine,
            "/dosage/0/text",
            json!("20 mg once a day"),
            Correction::Record("medication", "name", "Enalapril, corrected"),
        )?,
        entry(
            resource("alex-rivera-pen")?,
            "/criticality",
            json!("low"),
            Correction::Record("allergy", "substance", "Penicillin, corrected"),
        )?,
        entry(
            resource("alex-rivera-flu-2025")?,
            "/lotNumber",
            json!("SYN-0426"),
            Correction::Record("immunization", "vaccine", "Influenza, corrected"),
        )?,
        entry(
            resource("alex-rivera-cataract")?,
            "/performedDateTime",
            json!("2022-09-13"),
            Correction::Record("procedure", "text", "Cataract surgery, corrected"),
        )?,
        entry(
            resource("alex-rivera-hba1c")?,
            "/valueQuantity/value",
            json!(6.1),
            Correction::Result("5.4"),
        )?,
        entry(
            mother,
            "/condition/0/code/text",
            json!("Hay fever"),
            Correction::Relative("Synthetic Mother, corrected"),
        )?,
        entry(
            resource("alex-enc-1")?,
            "/period/start",
            json!("2026-05-12T09:00:00+02:00"),
            Correction::Record("visit", "reason_text", "Check-up, corrected"),
        )?,
    ])
}

/// A person withdraws the stored version `id`.
async fn withdraw(conn: &mut PgConnection, id: Uuid, correction: &Correction) -> R {
    let reason = "entered by mistake";
    match correction {
        Correction::Record(kind, ..) => retract_record(conn, kind, id, reason).await?,
        Correction::Result(_) => retract_observation(conn, id, reason).await?,
        Correction::Relative(_) => family::retract(conn, id, reason).await?,
    }
    Ok(())
}

/// Import `sent` and approve what waits. The file and the stored version.
async fn imported(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    sent: &[Value],
    table: &str,
) -> anyhow::Result<(Uuid, Uuid)> {
    let (doc, summary) = import(&mut *conn, env, fam, "first", sent).await?;
    for item in waiting(&mut *conn, doc).await? {
        review::accept(&mut *conn, item.id, fam.user("alex"), None).await?;
    }
    let stored = shown(&mut *conn, fam, table).await?;
    let [(id, None)] = stored[..] else {
        anyhow::bail!("{table}: expected one new row, got {stored:?} from {summary:?}");
    };
    Ok((doc, id))
}

/// Label the stored version `id` as sensitive.
async fn label(conn: &mut PgConnection, table: &str, id: Uuid) -> R {
    // a stored version is never changed otherwise: a trigger refuses it
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *conn)
        .await?;
    let label = format!("update {table} set sensitivity = array[$2] where id = $1");
    sqlx::query(sqlx::AssertSqlSafe(label))
        .bind(id)
        .bind(LABEL)
        .execute(&mut *conn)
        .await?;
    sqlx::query("set local session_replication_role = origin")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Import `sent`, label the stored version as sensitive, and withdraw it by hand. The file and that version.
async fn imported_and_withdrawn(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    sent: &[Value],
    correction: &Correction,
) -> anyhow::Result<(Uuid, Uuid)> {
    let table = correction.table()?;
    let (doc, id) = imported(&mut *conn, env, fam, sent, table).await?;
    label(&mut *conn, table, id).await?;
    withdraw(&mut *conn, id, correction).await?;
    assert!(shown(&mut *conn, fam, table).await?.is_empty(), "{table}");
    Ok((doc, id))
}

async fn state(conn: &mut PgConnection, table: &str, id: Uuid) -> anyhow::Result<(String, Vec<String>)> {
    let sql = format!("select status, sensitivity from {table} where id = $1");
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(conn)
        .await?)
}

/// Import `sent` as `export` and expect that nothing of it is stored or asked.
async fn stays_quiet(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    table: &str,
    export: &str,
    sent: &[Value],
) -> anyhow::Result<Vec<String>> {
    let (doc, summary) = import(&mut *conn, env, fam, export, sent).await?;
    let items = waiting(&mut *conn, doc).await?.len();
    let known = summary.reasons.get("duplicate").copied().unwrap_or_default();
    Ok(if (summary.accepted, items, known) == (0, 0, 1) {
        Vec::new()
    } else {
        vec![format!("{table}, {export}: {items} waiting, {summary:?}")]
    })
}

/// The item that asks whether to store `update` after the version `withdrawn`, or what happened in its place.
async fn asked(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    table: &str,
    (export, update): (&str, &[Value]),
    withdrawn: Uuid,
) -> anyhow::Result<Result<Uuid, String>> {
    let (doc, summary) = import(&mut *conn, env, fam, export, update).await?;
    let items = waiting(&mut *conn, doc).await?;
    let now = shown(&mut *conn, fam, table).await?.len();
    let conflict = |check: &Value| check["name"] == "upstream_version" && check["reason"] == "conflict";
    Ok(match &items[..] {
        [item]
            if now == 0
                && item.payload["supersedes"] == json!(withdrawn)
                && item.payload["checks"]
                    .as_array()
                    .is_some_and(|checks| checks.iter().any(conflict)) =>
        {
            Ok(item.id)
        }
        _ => Err(format!(
            "{table}, {export}: {now} shown, {} waiting, none that names the withdrawn version, {summary:?}",
            items.len()
        )),
    })
}

/// What an update of a withdrawn entry does, from the first file that holds it to the answer. With `file_left` the file
/// of the entry was removed after the person withdrew the entry, so nothing says any more who issued it.
async fn assert_an_update_waits(file_left: bool) -> R {
    let env = Env::new().await?;
    let mut wrong: Vec<String> = Vec::new();
    for Entry {
        sent,
        update,
        correction,
    } in entries()?
    {
        let table = correction.table()?;
        for accepts in [true, false] {
            let mut tx = env.tx().await?;
            let fam = family(&mut tx).await?;
            let user = fam.user("alex");
            let first = from_ref(&sent);
            let (file, withdrawn) = imported_and_withdrawn(&mut tx, &env, &fam, first, &correction).await?;
            if file_left {
                let reason = format!("{RETRACTED_WITH_DOCUMENT}synthetic wrong file");
                retract_document_facts_as_system(&mut tx, file, &reason).await?;
            }
            let item = match asked(&mut tx, &env, &fam, table, ("update", from_ref(&update)), withdrawn).await? {
                Ok(item) => item,
                Err(what) => {
                    wrong.push(what);
                    tx.rollback().await?;
                    continue;
                }
            };
            // the question is open: another file with the same version does not ask it again
            wrong.extend(stays_quiet(&mut tx, &env, &fam, table, "update-again", from_ref(&update)).await?);
            let expected = if accepts {
                let stored = review::accept(&mut tx, item, user, None).await?;
                let [stored] = stored[..] else {
                    anyhow::bail!("{table}: {stored:?}");
                };
                let (_, labels) = state(&mut tx, table, stored).await?;
                if !labels.iter().any(|label| label == LABEL) {
                    wrong.push(format!("{table}: the new version lost its label, {labels:?}"));
                }
                vec![(stored, Some(withdrawn))]
            } else {
                review::dismiss(&mut tx, item, user, Some("keep it withdrawn")).await?;
                Vec::new()
            };
            // the answer stands, for this version and for the one the person withdrew
            wrong.extend(stays_quiet(&mut tx, &env, &fam, table, "update-after", from_ref(&update)).await?);
            wrong.extend(stays_quiet(&mut tx, &env, &fam, table, "sent-after", from_ref(&sent)).await?);
            let now = shown(&mut tx, &fam, table).await?;
            if now != expected {
                wrong.push(format!("{table}, accepts {accepts}: {now:?} shown, not {expected:?}"));
            }
            if state(&mut tx, table, withdrawn).await?.0 != "retracted" {
                wrong.push(format!("{table}: the withdrawn version did not stay withdrawn"));
            }
            if !accepts {
                // a further version is a new question
                let mut next = update.clone();
                next["language"] = json!("es");
                wrong.extend(
                    asked(&mut tx, &env, &fam, table, ("next", from_ref(&next)), withdrawn)
                        .await?
                        .err(),
                );
            }
            tx.rollback().await?;
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

#[tokio::test]
async fn an_entry_that_a_person_withdrew_does_not_come_back() -> R {
    let env = Env::new().await?;
    let mut wrong: Vec<String> = Vec::new();
    for Entry { sent, correction, .. } in entries()? {
        let table = correction.table()?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        imported_and_withdrawn(&mut tx, &env, &fam, from_ref(&sent), &correction).await?;
        wrong.extend(stays_quiet(&mut tx, &env, &fam, table, "again", from_ref(&sent)).await?);
        if !shown(&mut tx, &fam, table).await?.is_empty() {
            wrong.push(format!("{table}: it came back"));
        }
        tx.rollback().await?;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// A person corrected the entry and then withdrew it. The same export again neither stores it nor asks about it.
#[tokio::test]
async fn i653_a_corrected_entry_that_a_person_withdrew_does_not_come_back() -> R {
    let env = Env::new().await?;
    let mut wrong: Vec<String> = Vec::new();
    for Entry { sent, correction, .. } in entries()? {
        let table = correction.table()?;
        let sent = [sent];
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let corrected = imported_and_corrected(&mut tx, &env, &fam, &sent, &correction).await?;
        let reason = "entered by mistake";
        match &correction {
            Correction::Record(kind, ..) => retract_record(&mut tx, kind, corrected, reason).await?,
            Correction::Result(_) => retract_observation(&mut tx, corrected, reason).await?,
            Correction::Relative(_) => family::retract(&mut tx, corrected, reason).await?,
        }
        assert!(shown(&mut tx, &fam, table).await?.is_empty(), "{table}");

        let (doc, summary) = import(&mut tx, &env, &fam, "unchanged", &sent).await?;
        let items = waiting(&mut tx, doc).await?.len();
        let now = shown(&mut tx, &fam, table).await?.len();
        if (now, items) != (0, 0) {
            wrong.push(format!("{table}: {now} came back, {items} waiting, {summary:?}"));
        }
        tx.rollback().await?;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

#[tokio::test]
async fn an_update_of_a_withdrawn_entry_waits_for_a_person_and_is_asked_once() -> R {
    assert_an_update_waits(false).await
}

/// The file of the entry left after the person withdrew the entry. Nothing says any more who issued it, so the person
/// is asked as if it was the same issuer.
#[tokio::test]
async fn an_update_waits_when_the_issuer_of_the_withdrawn_entry_is_not_known() -> R {
    assert_an_update_waits(true).await
}

/// A request can name its medicine through another resource. A change of that one alone is an update too, asked once.
#[tokio::test]
async fn a_withdrawn_medicine_named_by_another_resource_stays_withdrawn() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let table = "medication_statement";
    let sent = [
        resource("alex-rivera-enalapril")?,
        resource("alex-rivera-med-enalapril")?,
    ];
    let mut renamed = sent.clone();
    renamed[1]["code"]["text"] = json!("Enalapril 20 mg");
    let correction = Correction::Record("medication", "name", "Enalapril, corrected");
    let (_, withdrawn) = imported_and_withdrawn(&mut tx, &env, &fam, &sent, &correction).await?;
    let mut wrong = stays_quiet(&mut tx, &env, &fam, table, "again", &sent).await?;
    match asked(&mut tx, &env, &fam, table, ("renamed", &renamed[..]), withdrawn).await? {
        Ok(item) => {
            wrong.extend(stays_quiet(&mut tx, &env, &fam, table, "renamed-again", &renamed).await?);
            review::dismiss(&mut tx, item, fam.user("alex"), Some("keep it withdrawn")).await?;
            wrong.extend(stays_quiet(&mut tx, &env, &fam, table, "renamed-after", &renamed).await?);
            let mut other = renamed.clone();
            other[1]["code"]["text"] = json!("Enalapril 5 mg");
            wrong.extend(
                asked(&mut tx, &env, &fam, table, ("other", &other[..]), withdrawn)
                    .await?
                    .err(),
            );
        }
        Err(what) => wrong.push(what),
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Import `sent` in a file that an assistant sent, and approve it as `user`. The new version.
async fn approved(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    table: &str,
    sent: &Value,
    user: Uuid,
) -> anyhow::Result<Uuid> {
    let data = file_of(ISSUER, "reviewed", from_ref(sent))?;
    let doc = store_doc(&mut *conn, &env.blobs, fam, "alex", &data, "export.json", JSON).await?;
    mark_reviewed_ingest(&mut *conn, doc).await?;
    import_fhir(&mut *conn, &env.blobs, doc).await?;
    let items = waiting(&mut *conn, doc).await?;
    let [item] = &items[..] else {
        anyhow::bail!("{table}: {} waiting", items.len());
    };
    assert!(item.payload["supersedes"].is_null(), "{table}: the item tells of it");
    let stored = review::accept(&mut *conn, item.id, user, None).await?;
    let [stored] = stored[..] else {
        anyhow::bail!("{table}: {stored:?}");
    };
    Ok(stored)
}

/// [`approved`] as Alex. The new version comes after `withdrawn` and keeps its label, or what happened in its place.
async fn approved_after(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    table: &str,
    sent: &Value,
    withdrawn: Uuid,
) -> anyhow::Result<Result<(), String>> {
    let stored = approved(&mut *conn, env, fam, table, sent, fam.user("alex")).await?;
    let now = shown(&mut *conn, fam, table).await?;
    let labels = state(&mut *conn, table, stored).await?.1;
    Ok(
        if now == [(stored, Some(withdrawn))] && labels.iter().any(|label| label == LABEL) {
            Ok(())
        } else {
            Err(format!("{table}: {now:?} shown, labels {labels:?}"))
        },
    )
}

/// Move `file` to Lucía's profile. An entry of it that a person withdrew before stays on Alex's. The move locks both
/// profiles before the file, so it has a transaction of its own, as in the app: the caller commits the import first.
async fn moved_to_lucia(env: &Env, fam: &Family, file: Uuid) -> R {
    let lucia = fam.profile("lucia");
    let mut tx = env.tx().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, file, lucia, fam.user("alex"), None).await?;
    let on: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(file)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(on, Some(lucia), "the file moved");
    tx.commit().await?;
    Ok(())
}

/// Every entry of a file that an assistant sent waits for a person, and the import tells nothing of what is stored. The
/// approval finds the withdrawn version, also when nothing says who issued it: the new one comes after it and keeps its
/// label.
#[tokio::test]
async fn an_approved_entry_of_a_reviewed_file_comes_after_the_withdrawn_one() -> R {
    let env = Env::new().await?;
    let mut wrong: Vec<String> = Vec::new();
    for Entry { sent, correction, .. } in entries()? {
        let table = correction.table()?;
        for file_left in [false, true] {
            let mut tx = env.tx().await?;
            let fam = family(&mut tx).await?;
            let (file, withdrawn) = imported_and_withdrawn(&mut tx, &env, &fam, from_ref(&sent), &correction).await?;
            if file_left {
                let reason = format!("{RETRACTED_WITH_DOCUMENT}synthetic wrong file");
                retract_document_facts_as_system(&mut tx, file, &reason).await?;
            }
            if let Err(what) = approved_after(&mut tx, &env, &fam, table, &sent, withdrawn).await? {
                wrong.push(format!("file left {file_left}, {what}"));
            }
            tx.rollback().await?;
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// The same when the file of the withdrawn entry is on another profile now: the entry stayed, and its label counts.
#[tokio::test]
async fn an_approved_entry_comes_after_the_withdrawn_one_whose_file_moved() -> R {
    let env = Env::new().await?;
    let mut wrong: Vec<String> = Vec::new();
    for Entry { sent, correction, .. } in entries()? {
        let table = correction.table()?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let (file, withdrawn) = imported_and_withdrawn(&mut tx, &env, &fam, from_ref(&sent), &correction).await?;
        tx.commit().await?;
        moved_to_lucia(&env, &fam, file).await?;
        let mut tx = env.tx().await?;
        wrong.extend(
            approved_after(&mut tx, &env, &fam, table, &sent, withdrawn)
                .await?
                .err(),
        );
        tx.rollback().await?;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// An update of a withdrawn visit waits, and then the file of that visit moves to another profile. The person can still
/// approve the update.
#[tokio::test]
async fn an_update_of_a_withdrawn_visit_can_be_approved_after_its_file_moved() -> R {
    let env = Env::new().await?;
    let visit = entries()?
        .into_iter()
        .find(|entry| matches!(entry.correction, Correction::Record("visit", ..)));
    let Entry {
        sent,
        update,
        correction,
    } = visit.expect("a visit");
    let table = correction.table()?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (file, withdrawn) = imported_and_withdrawn(&mut tx, &env, &fam, from_ref(&sent), &correction).await?;
    let item = asked(&mut tx, &env, &fam, table, ("update", from_ref(&update)), withdrawn)
        .await?
        .expect("the update waits");
    tx.commit().await?;
    moved_to_lucia(&env, &fam, file).await?;
    let mut tx = env.tx().await?;
    let stored = review::accept(&mut tx, item, fam.user("alex"), None).await?;
    assert_eq!(
        shown(&mut tx, &fam, table).await?,
        [(stored[0], Some(withdrawn))],
        "the update comes after the withdrawn visit"
    );
    assert_eq!(state(&mut tx, table, stored[0]).await?.1, [LABEL], "its label");
    Ok(())
}

/// Sam reviews Alex's records, with the right to the sensitive ones or without it.
async fn sam_reviews(conn: &mut PgConnection, fam: &Family, sensitive: bool) -> anyhow::Result<Uuid> {
    let (sam, all) = (fam.user("sam"), all_scopes());
    // a caregiver reads the records and not the sensitive ones
    let scopes = sensitive.then_some(&all);
    let (alex, by) = (fam.profile("alex"), Some(fam.user("alex")));
    set_grant(conn, sam, alex, "caregiver", scopes, by, None).await?;
    Ok(sam)
}

/// A condition with a sensitive label. It makes the file that holds it sensitive.
fn sensitive_condition() -> anyhow::Result<Value> {
    let mut condition = resource("alex-rivera-htn")?;
    condition["meta"]["security"] =
        json!([{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}]);
    Ok(condition)
}

/// A relative without a label can be restricted. A person withdrew it, and its file moved. The one that a reviewer
/// approves comes after it and stays restricted, also without the right to sensitive records (#644): the other way, this
/// reviewer would open what was closed to them.
#[tokio::test]
async fn an_approved_relative_stays_restricted_whoever_approves_it() -> R {
    let env = Env::new().await?;
    let mother = entries()?
        .into_iter()
        .find(|entry| matches!(entry.correction, Correction::Relative(_)));
    let Entry { sent, correction, .. } = mother.expect("a relative");
    let table = correction.table()?;
    let mut marked = sent.clone();
    family::mark_restricted(&mut marked);
    for sensitive in [false, true] {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let (file, withdrawn) = imported(&mut tx, &env, &fam, from_ref(&marked), table).await?;
        withdraw(&mut tx, withdrawn, &correction).await?;
        tx.commit().await?;
        moved_to_lucia(&env, &fam, file).await?;
        let mut tx = env.tx().await?;
        let user = sam_reviews(&mut tx, &fam, sensitive).await?;
        let stored = approved(&mut tx, &env, &fam, table, &sent, user).await?;
        let now = shown(&mut tx, &fam, table).await?;
        let labels = state(&mut tx, table, stored).await?.1;
        let restricted: bool = sqlx::query_scalar("select restricted from family_member where id = $1")
            .bind(stored)
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(
            (now, labels, restricted),
            (vec![(stored, Some(withdrawn))], Vec::new(), true),
            "may read it {sensitive}"
        );
        tx.rollback().await?;
    }
    Ok(())
}

/// An entry without a label, whose file is sensitive because of another entry in it. It was withdrawn, and its file moved.
/// Without the right to sensitive records the new entry is stored as if there was no earlier one.
#[tokio::test]
async fn an_approval_tells_of_an_entry_of_a_sensitive_file_only_who_may_read_it() -> R {
    let env = Env::new().await?;
    let correction = Correction::Record("allergy", "substance", "Penicillin, corrected");
    let table = correction.table()?;
    let sent = [resource("alex-rivera-pen")?, sensitive_condition()?];
    for sensitive in [false, true] {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let (file, withdrawn) = imported(&mut tx, &env, &fam, &sent, table).await?;
        withdraw(&mut tx, withdrawn, &correction).await?;
        tx.commit().await?;
        moved_to_lucia(&env, &fam, file).await?;
        let mut tx = env.tx().await?;
        assert!(document_is_sensitive(&mut tx, file).await?, "the file is sensitive");
        assert!(
            state(&mut tx, table, withdrawn).await?.1.is_empty(),
            "the entry has no label"
        );
        let user = sam_reviews(&mut tx, &fam, sensitive).await?;
        let stored = approved(&mut tx, &env, &fam, table, &sent[0], user).await?;
        assert_eq!(
            shown(&mut tx, &fam, table).await?,
            [(stored, sensitive.then_some(withdrawn))],
            "may read it {sensitive}"
        );
        tx.rollback().await?;
    }
    Ok(())
}

/// A labelled entry that a person withdrew, and its file moved. Sam may read the label, but not open a file of this
/// type. The new entry comes after the withdrawn one all the same, and keeps its label.
#[tokio::test]
async fn an_approved_entry_comes_after_a_labelled_one_whose_file_is_closed() -> R {
    let env = Env::new().await?;
    let correction = Correction::Record("allergy", "substance", "Penicillin, corrected");
    let table = correction.table()?;
    let sent = resource("alex-rivera-pen")?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (file, withdrawn) = imported_and_withdrawn(&mut tx, &env, &fam, from_ref(&sent), &correction).await?;
    assert_eq!(
        state(&mut tx, table, withdrawn).await?.1,
        [LABEL],
        "the entry has a label"
    );
    tx.commit().await?;
    moved_to_lucia(&env, &fam, file).await?;
    let mut tx = env.tx().await?;
    sqlx::query("update document set doc_type = 'lab_report' where id = $1")
        .bind(file)
        .execute(&mut *tx)
        .await?;
    let (sam, alex, by) = (fam.user("sam"), fam.profile("alex"), Some(fam.user("alex")));
    let mut scopes = all_scopes();
    scopes.remove("read:labs");
    set_grant(&mut tx, sam, alex, "caregiver", Some(&scopes), by, None).await?;
    let stored = approved(&mut tx, &env, &fam, table, &sent, sam).await?;
    assert_eq!(
        (
            shown(&mut tx, &fam, table).await?,
            state(&mut tx, table, stored).await?.1
        ),
        (vec![(stored, Some(withdrawn))], vec![LABEL.to_string()])
    );
    Ok(())
}

/// An update of a visit from a sensitive file. Without the right the refusal is the one of a visit that does not exist.
#[tokio::test]
async fn an_update_of_a_visit_of_a_sensitive_file_is_refused_as_if_there_was_none() -> R {
    let env = Env::new().await?;
    let visit = entries()?
        .into_iter()
        .find(|entry| matches!(entry.correction, Correction::Record("visit", ..)));
    let Entry {
        sent,
        update,
        correction,
    } = visit.expect("a visit");
    let table = correction.table()?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let sent = [sent, sensitive_condition()?];
    let (file, withdrawn) = imported(&mut tx, &env, &fam, &sent, table).await?;
    withdraw(&mut tx, withdrawn, &correction).await?;
    let item = asked(&mut tx, &env, &fam, table, ("update", from_ref(&update)), withdrawn)
        .await?
        .expect("the update waits");
    tx.commit().await?;
    moved_to_lucia(&env, &fam, file).await?;
    let mut tx = env.tx().await?;
    assert!(document_is_sensitive(&mut tx, file).await?, "the file is sensitive");
    let user = sam_reviews(&mut tx, &fam, false).await?;
    let mut refused = Vec::new();
    for target in [Uuid::new_v4(), withdrawn] {
        sqlx::query(
            "update review_item set payload = jsonb_set(payload, '{supersedes}', to_jsonb($2::text)) where id = $1",
        )
        .bind(item)
        .bind(target.to_string())
        .execute(&mut *tx)
        .await?;
        let answer = review::accept(&mut tx, item, user, None).await;
        refused.push(answer.map_err(|e| format!("{e:?}")));
    }
    assert!(refused[0].is_err(), "a visit that does not exist: {refused:?}");
    assert_eq!(refused[1], refused[0], "the visit of the sensitive file");
    let user = sam_reviews(&mut tx, &fam, true).await?;
    let stored = review::accept(&mut tx, item, user, None).await?;
    assert_eq!(shown(&mut tx, &fam, table).await?, [(stored[0], Some(withdrawn))]);
    Ok(())
}

/// A person decided to stop a medicine and then withdrew it. An update that they approve keeps the decision, its reason
/// and its day, unless they approve it with another decision.
#[tokio::test]
async fn an_update_of_a_withdrawn_medicine_keeps_the_decision() -> R {
    type Decision = (Option<String>, Option<String>, Option<String>);
    let env = Env::new().await?;
    let medicine = entries()?
        .into_iter()
        .find(|entry| matches!(entry.correction, Correction::Record("medication", ..)));
    let Entry {
        sent,
        update,
        correction,
    } = medicine.expect("a medicine");
    let table = correction.table()?;
    let stopped = json!({"decision": "stop", "decision_reason": "synthetic side effect", "decision_on": "2026-03-02"});
    for (edits, expected) in [
        (None, [Some("stop"), Some("synthetic side effect"), Some("2026-03-02")]),
        (Some(json!({"decision": "keep"})), [Some("keep"), None, None]),
    ] {
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let (alex, user) = (fam.profile("alex"), fam.user("alex"));
        let (_, first) = imported(&mut tx, &env, &fam, from_ref(&sent), table).await?;
        let row = list_records(&mut tx, "medication", alex, None, true).await?;
        let patch = stopped.as_object().expect("fields");
        let record = prepare_record_patch("medication", alex, row.first(), patch)?;
        let src = SrcRef::New(SrcIn::manual(Some(user)));
        let decided =
            supersede_record_with_decision(&mut tx, first, &record, &src, "person", "decision recorded", false)
                .await?
                .id;
        withdraw(&mut tx, decided, &correction).await?;
        let item = asked(&mut tx, &env, &fam, table, ("update", from_ref(&update)), decided)
            .await?
            .expect("the update waits");
        let stored = review::accept(&mut tx, item, user, edits.as_ref()).await?;
        assert_eq!(shown(&mut tx, &fam, table).await?, [(stored[0], Some(decided))]);
        let decision: Decision = sqlx::query_as(
            "select decision, decision_reason, decision_on::text from medication_statement where id = $1",
        )
        .bind(stored[0])
        .fetch_one(&mut *tx)
        .await?;
        let [code, reason, day] = expected.map(|text| text.map(str::to_owned));
        assert_eq!(decision, (code, reason, day), "approved with {edits:?}");
        tx.rollback().await?;
    }
    Ok(())
}

/// The file went, and nobody decided about the entry itself. Another file that holds it brings it back, changed or not,
/// without a question.
#[tokio::test]
async fn an_entry_that_left_with_its_file_comes_back() -> R {
    let env = Env::new().await?;
    let retracted = format!("{RETRACTED_WITH_DOCUMENT}synthetic wrong file");
    let mut wrong: Vec<String> = Vec::new();
    for Entry {
        sent,
        update,
        correction,
    } in entries()?
    {
        let table = correction.table()?;
        for reason in [retracted.as_str(), MOVED_WITH_DOCUMENT] {
            for (export, resource) in [("again", &sent), ("update", &update)] {
                let mut tx = env.tx().await?;
                let fam = family(&mut tx).await?;
                let (doc, _) = imported(&mut tx, &env, &fam, from_ref(&sent), table).await?;
                retract_document_facts_as_system(&mut tx, doc, reason).await?;
                assert!(shown(&mut tx, &fam, table).await?.is_empty(), "{table}, {reason}");
                let (doc, summary) = import(&mut tx, &env, &fam, export, from_ref(resource)).await?;
                let items = waiting(&mut tx, doc).await?;
                if summary.accepted + summary.queued != 1
                    || items.iter().any(|item| !item.payload["supersedes"].is_null())
                {
                    wrong.push(format!(
                        "{table}, {reason}, {export}: {summary:?}, {} waiting",
                        items.len()
                    ));
                }
                tx.rollback().await?;
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// An update waits for a person, and then the file of the stored version is removed. The question stays open, and the
/// person can still approve it: the update is stored after the version that left, and keeps its label.
#[tokio::test]
async fn an_update_that_waits_can_be_approved_after_the_earlier_file_left() -> R {
    let env = Env::new().await?;
    let reason = format!("{RETRACTED_WITH_DOCUMENT}synthetic wrong file");
    let mut wrong: Vec<String> = Vec::new();
    for Entry {
        sent,
        update,
        correction,
    } in entries()?
    {
        let table = correction.table()?;
        let mut tx = env.tx().await?;
        let fam = family(&mut tx).await?;
        let (file, earlier) = imported(&mut tx, &env, &fam, from_ref(&sent), table).await?;
        label(&mut tx, table, earlier).await?;
        let (doc, summary) = import(&mut tx, &env, &fam, "update", from_ref(&update)).await?;
        retract_document_facts_as_system(&mut tx, file, &reason).await?;
        assert!(shown(&mut tx, &fam, table).await?.is_empty(), "{table}");
        let items = waiting(&mut tx, doc).await?;
        let [item] = &items[..] else {
            anyhow::bail!("{table}: {} waiting, {summary:?}", items.len());
        };
        assert_eq!(item.payload["supersedes"], json!(earlier), "{table}");
        match review::accept(&mut tx, item.id, fam.user("alex"), None).await {
            Ok(stored) => {
                let now = shown(&mut tx, &fam, table).await?;
                let labels = state(&mut tx, table, stored[0]).await?.1;
                let before = state(&mut tx, table, earlier).await?.0;
                if now != [(stored[0], Some(earlier))]
                    || before != "retracted"
                    || !labels.iter().any(|label| label == LABEL)
                {
                    wrong.push(format!(
                        "{table}: {now:?} shown, the earlier one {before}, labels {labels:?}"
                    ));
                }
            }
            Err(refused) => wrong.push(format!("{table}: {refused}")),
        }
        tx.rollback().await?;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Two issuers can number different entries alike. What a person withdrew from one hides nothing from the other.
#[tokio::test]
async fn the_entry_of_another_issuer_stays_a_separate_fact() -> R {
    let env = Env::new().await?;
    let mut wrong: Vec<String> = Vec::new();
    for Entry {
        sent,
        update,
        correction,
    } in entries()?
    {
        let table = correction.table()?;
        for (export, resource) in [("same", &sent), ("changed", &update)] {
            let mut tx = env.tx().await?;
            let fam = family(&mut tx).await?;
            imported_and_withdrawn(&mut tx, &env, &fam, from_ref(&sent), &correction).await?;
            let resources = from_ref(resource);
            let (doc, summary) = import_from(&mut tx, &env, &fam, OTHER_ISSUER, export, resources).await?;
            let items = waiting(&mut tx, doc).await?;
            if summary.accepted + summary.queued != 1 || items.iter().any(|item| !item.payload["supersedes"].is_null())
            {
                wrong.push(format!("{table}, {export}: {summary:?}, {} waiting", items.len()));
            }
            tx.rollback().await?;
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}
