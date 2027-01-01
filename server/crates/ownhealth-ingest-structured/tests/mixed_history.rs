//! Issue 644: an entry was stored more than once, and a person approves an update of it from an assistant's file. Some
//! of the stored versions are labelled, or their file is closed to that person. What is stored, what it replaces and its
//! label are the same for every reviewer who may read the same categories, as Sam and Alex do here, with two exceptions.
//! An exact copy of a version on file stores nothing for who sees that version, unless another result that they see has
//! the very reference of the update. And a withdrawn version without a label whose file is closed to the reviewer is
//! never replaced, so an older one can be replaced instead. The answer is the one that the versions they see give.
//! Synthetic data only.

mod common;

use common::{Env, JSON, R, family, fhir_file, store_doc};
use ownhealth_core::access::set_grant;
use ownhealth_core::demo::Family;
use ownhealth_core::documents::mark_reviewed_ingest;
use ownhealth_core::review::{self, ItemQuery};
use ownhealth_ingest_structured::fhir::import_fhir;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

const LABEL: &str = "mental_health";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Result,
    Condition,
    Relative,
    Dose,
}

use Kind::{Condition, Dose, Relative};

const ALL: &[Kind] = &[Kind::Result, Condition, Relative, Dose];
const RESULT: &[Kind] = &[Kind::Result];
const NO_RESULT: &[Kind] = &[Condition, Relative, Dose];
const NO_DOSE: &[Kind] = &[Kind::Result, Condition, Relative];
const DOSE: &[Kind] = &[Dose];
const RECORD: &[Kind] = &[Condition, Relative];

impl Kind {
    fn table(self) -> &'static str {
        match self {
            Kind::Result => "observation",
            Condition => "condition",
            Relative => "family_member",
            Dose => "dose_event",
        }
    }

    /// The resource in its content number `n`.
    fn sent(self, n: usize) -> Value {
        let patient = json!({"reference": "Patient/alex-rivera"});
        match self {
            Kind::Result => json!({
                "resourceType": "Observation", "id": "synthetic-a1c", "status": "final", "subject": patient,
                "category": [{"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
                "code": {"coding": [{"system": "http://loinc.org", "code": "4548-4", "display": "Hemoglobin A1c"}]},
                "effectiveDateTime": "2026-05-12T09:00:00+02:00",
                "valueQuantity": {"value": 5.0 + n as f64 / 10.0, "unit": "%",
                    "system": "http://unitsofmeasure.org", "code": "%"},
            }),
            Condition => json!({
                "resourceType": "Condition", "id": "synthetic-condition", "subject": patient,
                "clinicalStatus": {"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
                "verificationStatus": {"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
                "code": {"coding": [{
                    "system": "http://snomed.info/sct", "code": "38341003", "display": "Hypertensive disorder"}]},
                "onsetDateTime": format!("2015-0{}", n + 1),
            }),
            Relative => json!({
                "resourceType": "FamilyMemberHistory", "id": "synthetic-mother", "status": "completed",
                "patient": patient,
                "relationship": {"coding": [{
                    "system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
                "bornDate": format!("196{n}"),
            }),
            Dose => json!({
                "resourceType": "MedicationAdministration", "id": "synthetic-dose", "status": "completed",
                "subject": patient, "medicationCodeableConcept": {"text": "Synthetic medicine"},
                "effectiveDateTime": "2026-03-02T08:20:00Z",
                "dosage": {"dose": {"value": n + 1, "unit": "tablet"}},
            }),
        }
    }
}

/// A stored version. On file, without a label, from an open file, from another export, and with other content than the
/// update, unless it says otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Past {
    /// A person withdrew it.
    withdrawn: bool,
    labelled: bool,
    /// Its file is closed to Sam.
    closed: bool,
    /// It has the very reference of the update. That tells results apart, and nothing else.
    exact: bool,
    /// It holds what the update holds.
    same: bool,
}

const PLAIN: Past = Past {
    withdrawn: false,
    labelled: false,
    closed: false,
    exact: false,
    same: false,
};
const LABELLED: Past = Past {
    labelled: true,
    ..PLAIN
};
const CLOSED: Past = Past { closed: true, ..PLAIN };

fn withdrawn(past: Past) -> Past {
    Past {
        withdrawn: true,
        ..past
    }
}

fn exact(past: Past) -> Past {
    Past { exact: true, ..past }
}

fn same(past: Past) -> Past {
    Past { same: true, ..past }
}

/// What an approval stores. The flag says whether it is labelled.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stored {
    Nothing,
    /// A version after the one with this number.
    After(usize, bool),
    Beside(bool),
}

use Stored::{After, Beside, Nothing};

/// The stored versions, newest first, and what the approval of an update stores.
struct History {
    kinds: &'static [Kind],
    past: Vec<Past>,
    sam: Stored,
    alex: Stored,
}

fn both(kinds: &'static [Kind], past: &[Past], stored: Stored) -> History {
    each(kinds, past, stored, stored)
}

fn each(kinds: &'static [Kind], past: &[Past], sam: Stored, alex: Stored) -> History {
    let past = past.to_vec();
    History { kinds, past, sam, alex }
}

fn histories() -> Vec<History> {
    vec![
        // one version
        both(ALL, &[PLAIN], After(0, false)),
        both(ALL, &[LABELLED], After(0, true)),
        both(ALL, &[CLOSED], After(0, false)),
        both(ALL, &[same(PLAIN)], Nothing),
        // a copy of one that Sam does not see is stored beside it
        each(ALL, &[same(LABELLED)], Beside(true), Nothing),
        each(ALL, &[same(CLOSED)], Beside(false), Nothing),
        both(NO_DOSE, &[withdrawn(LABELLED)], After(0, true)),
        both(NO_DOSE, &[withdrawn(same(LABELLED))], After(0, true)),
        both(DOSE, &[withdrawn(LABELLED)], Beside(true)),
        each(NO_DOSE, &[withdrawn(CLOSED)], Beside(false), After(0, false)),
        both(DOSE, &[withdrawn(CLOSED)], Beside(false)),
        // two on file, one of them labelled
        both(ALL, &[PLAIN, LABELLED], Beside(true)),
        both(ALL, &[LABELLED, PLAIN], Beside(true)),
        both(RESULT, &[exact(PLAIN), exact(LABELLED)], Beside(true)),
        both(RESULT, &[exact(LABELLED), exact(PLAIN)], Beside(true)),
        both(RESULT, &[exact(LABELLED), PLAIN], After(0, true)),
        both(RESULT, &[LABELLED, exact(PLAIN)], After(1, false)),
        // two on file without a label: the newest, also when its file is closed
        both(NO_RESULT, &[PLAIN, PLAIN], After(0, false)),
        both(NO_RESULT, &[CLOSED, PLAIN], After(0, false)),
        both(RESULT, &[PLAIN, PLAIN], Beside(false)),
        both(RESULT, &[CLOSED, PLAIN], Beside(false)),
        // two results with the very reference of the update
        both(RESULT, &[exact(PLAIN), exact(PLAIN)], After(0, false)),
        both(RESULT, &[exact(CLOSED), exact(PLAIN)], After(0, false)),
        // the content is on file already: nothing is stored when the person who approves sees it
        both(ALL, &[same(PLAIN), LABELLED], Nothing),
        both(ALL, &[LABELLED, same(PLAIN)], Nothing),
        each(ALL, &[PLAIN, same(LABELLED)], Beside(true), Nothing),
        each(RESULT, &[same(PLAIN), exact(LABELLED)], Nothing, After(1, true)),
        both(RESULT, &[same(PLAIN), exact(PLAIN)], After(1, false)),
        each(ALL, &[CLOSED, same(CLOSED)], Beside(false), Nothing),
        each(NO_RESULT, &[PLAIN, same(CLOSED)], After(0, false), Nothing),
        // a withdrawn one beside one on file
        both(DOSE, &[withdrawn(LABELLED), PLAIN], Beside(true)),
        both(DOSE, &[withdrawn(PLAIN), PLAIN], Beside(false)),
        // the record on file is replaced as if there was no other, a stated limit
        both(NO_DOSE, &[withdrawn(LABELLED), PLAIN], After(1, false)),
        // a labelled withdrawn one that was recorded before the one on file does not count
        both(ALL, &[PLAIN, withdrawn(LABELLED)], After(0, false)),
        // two that a person withdrew: one whose file is closed counts, and is not replaced
        both(RESULT, &[withdrawn(CLOSED), withdrawn(PLAIN)], Beside(false)),
        both(ALL, &[withdrawn(CLOSED), withdrawn(LABELLED)], Beside(true)),
        both(ALL, &[withdrawn(LABELLED), withdrawn(CLOSED)], Beside(true)),
        both(ALL, &[withdrawn(LABELLED), withdrawn(PLAIN)], Beside(true)),
        // no result: Sam replaces the older one, and Alex the newest
        each(
            RECORD,
            &[withdrawn(CLOSED), withdrawn(PLAIN)],
            After(1, false),
            After(0, false),
        ),
    ]
}

/// A file of one issuer that holds `resource`. The blanks at its end make two files of one export differ.
fn file_of(export: &str, resource: &Value, blanks: usize) -> anyhow::Result<Vec<u8>> {
    let summary: Value = serde_json::from_slice(&fhir_file("ips-alex.json"))?;
    let entries = summary["entry"].as_array().expect("fixture entries");
    let patient = entries.iter().find(|e| e["resource"]["id"] == "alex-rivera");
    let mut patient = patient.expect("the patient")["resource"].clone();
    patient["identifier"] = json!([{"system": "urn:synthetic-issuer-x", "value": "synthetic-alex"}]);
    let mut file = serde_json::to_vec(&json!({
        "resourceType": "Bundle", "id": export, "type": "collection",
        "entry": [{"resource": patient}, {"resource": resource}],
    }))?;
    file.resize(file.len() + blanks, b' ');
    Ok(file)
}

/// An assistant sends the file, and its one entry waits: the file, the card and the reference of the entry.
async fn send(conn: &mut PgConnection, env: &Env, fam: &Family, file: &[u8]) -> anyhow::Result<(Uuid, Uuid, String)> {
    let doc = store_doc(&mut *conn, &env.blobs, fam, "alex", file, "export.json", JSON).await?;
    mark_reviewed_ingest(&mut *conn, doc).await?;
    import_fhir(&mut *conn, &env.blobs, doc).await?;
    let query = ItemQuery {
        document_id: Some(doc),
        status: Some("open".into()),
        ..ItemQuery::default()
    };
    let items = review::list_items(&mut *conn, &query).await?;
    let [item] = &items[..] else {
        anyhow::bail!("{} waiting", items.len());
    };
    assert!(item.payload["supersedes"].is_null(), "the item tells of a version");
    let reference = item.payload["src"]["import_ref"].as_str().expect("a reference");
    Ok((doc, item.id, reference.to_owned()))
}

/// Change a stored row past the triggers that keep it unchanged.
async fn set(conn: &mut PgConnection, table: &str, id: Uuid, change: &str) -> R {
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *conn)
        .await?;
    let sql = format!("update {table} set {change} where id = $1");
    let changed = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .execute(&mut *conn)
        .await?;
    assert_eq!(changed.rows_affected(), 1, "{table}: {change}");
    sqlx::query("set local session_replication_role = origin")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Store `past`, newest first, and send the update `sent` of it. The stored versions, and the card of the update.
async fn stored(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    kind: Kind,
    past: &[Past],
    sent: &Value,
) -> anyhow::Result<(Vec<Uuid>, Uuid)> {
    let mut versions = Vec::new();
    for (n, one) in past.iter().enumerate().rev() {
        let export = if one.exact {
            "update".to_owned()
        } else {
            format!("export-{n}")
        };
        let content = if one.same { sent.clone() } else { kind.sent(n + 1) };
        let (doc, card, reference) = send(&mut *conn, env, fam, &file_of(&export, &content, n + 1)?).await?;
        let new = review::accept(&mut *conn, card, fam.user("alex"), None).await?;
        let [id] = new[..] else {
            anyhow::bail!("{kind:?}: version {n} stored {new:?}");
        };
        // out of the way until every version is stored, so that each is a record of its own
        set(&mut *conn, kind.table(), id, "status = 'superseded'").await?;
        versions.push((id, doc, reference));
    }
    versions.reverse();
    for (n, (one, (id, doc, _))) in past.iter().zip(&versions).enumerate() {
        let status = if one.withdrawn {
            "status = 'retracted', status_reason = 'entered by mistake', superseded_at = now()"
        } else {
            "status = 'current', superseded_at = null"
        };
        let labels = if one.labelled { LABEL } else { "" };
        let change = format!(
            "{status}, sensitivity = '{{{labels}}}', recorded_at = now() - interval '{} minutes'",
            n + 1
        );
        set(&mut *conn, kind.table(), *id, &change).await?;
        if one.closed {
            set(&mut *conn, "document", *doc, "flags = flags || '{\"sensitive\": 1}'").await?;
        }
    }
    let (_, card, update) = send(&mut *conn, env, fam, &file_of("update", sent, 0)?).await?;
    for (one, (_, _, reference)) in past.iter().zip(&versions) {
        assert_eq!(*reference == update, one.exact, "{reference} and {update}");
    }
    Ok((versions.into_iter().map(|(id, ..)| id).collect(), card))
}

/// What the approval of the update as `user` stores.
async fn approved(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    kind: Kind,
    past: &[Past],
    user: Uuid,
) -> anyhow::Result<Stored> {
    let (versions, card) = stored(&mut *conn, env, fam, kind, past, &kind.sent(0)).await?;
    let new = review::accept(&mut *conn, card, user, None).await?;
    let id = match new[..] {
        [] => return Ok(Nothing),
        [id] => id,
        _ => anyhow::bail!("{kind:?}: stored {new:?}"),
    };
    let sql = format!("select supersedes, sensitivity from {} where id = $1", kind.table());
    let (old, labels): (Option<Uuid>, Vec<String>) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    let labelled = labels == [LABEL];
    assert!(labelled || labels.is_empty(), "{labels:?}");
    Ok(match old {
        Some(old) => {
            let at = versions.iter().position(|version| *version == old);
            After(at.expect("one of the stored versions"), labelled)
        }
        None => Beside(labelled),
    })
}

/// A household in which Sam reviews for Alex without the right to sensitive records.
async fn household(conn: &mut PgConnection) -> anyhow::Result<Family> {
    let fam = family(&mut *conn).await?;
    // One transaction runs what the app runs in several: every row it locks is its own.
    ownhealth_core::lock_set::own_rows_only(&mut *conn).await?;
    let (sam, alex, by) = (fam.user("sam"), fam.profile("alex"), Some(fam.user("alex")));
    set_grant(&mut *conn, sam, alex, "caregiver", None, by, None).await?;
    Ok(fam)
}

/// The versions that Sam sees.
fn seen(past: &[Past]) -> Vec<Past> {
    past.iter()
        .filter(|one| !one.labelled && !one.closed)
        .copied()
        .collect()
}

/// Each case is undone afterwards, so one failure names them all.
#[tokio::test]
async fn an_update_of_an_entry_stored_twice_follows_one_rule_for_every_reviewer() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = household(&mut tx).await?;
    let mut wrong = Vec::new();
    for history in histories() {
        for kind in history.kinds {
            let (past, visible) = (&history.past[..], seen(&history.past));
            for (who, expected) in [("sam", history.sam), ("alex", history.alex)] {
                let mut sp = sqlx::Connection::begin(&mut *tx).await?;
                let now = approved(&mut sp, &env, &fam, *kind, past, fam.user(who)).await?;
                sp.rollback().await?;
                if now != expected {
                    wrong.push(format!("{kind:?}, {who}: {now:?}, not {expected:?}: {past:?}"));
                }
                if who == "alex" || visible.len() == past.len() {
                    continue;
                }
                // without the versions that Sam does not see, as much is stored
                let mut sp = sqlx::Connection::begin(&mut *tx).await?;
                let without = approved(&mut sp, &env, &fam, *kind, &visible, fam.user(who)).await?;
                sp.rollback().await?;
                if (now == Nothing) != (without == Nothing) {
                    wrong.push(format!("{kind:?}: the answer tells of a hidden version: {past:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}
