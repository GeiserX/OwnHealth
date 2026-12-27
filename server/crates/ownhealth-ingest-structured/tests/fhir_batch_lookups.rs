//! What a FHIR import does with resources the profile already knows, and how many statements it asks the
//! database for. One file holds every case, so an answer read for many resources at once is compared
//! with the one each resource gets alone. Synthetic data only.

mod common;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Once;
use std::time::{Duration, Instant};

use chrono::{Days, NaiveDate};
use common::{Env, JSON, R, correct_lab, family, lab_result, store_doc, withdraw_lab};
use ownhealth_core::access::get_profile;
use ownhealth_core::demo::Family;
use ownhealth_core::error::Error;
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::review;
use ownhealth_ingest_structured::fhir::{FamilyNs, import_fhir, import_read_ns, read};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

const LABNORTE: &str = "urn:labnorte";
const OTHER_LAB: &str = "urn:synthetic-other-lab";

/// Store a file of `issuer` with `resources` as Alex's document, not imported yet.
async fn store(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    issuer: &str,
    export: &str,
    resources: &[Value],
) -> anyhow::Result<Uuid> {
    let mut entries = vec![json!({"resource": {
        "resourceType": "Patient", "id": "alex-rivera", "name": [{"family": "Rivera", "given": ["Alex"]}],
        "birthDate": "1979-05-14", "identifier": [{"system": issuer, "value": "synthetic-alex"}],
    }})];
    entries.extend(resources.iter().map(|resource| json!({"resource": resource})));
    let bundle = json!({"resourceType": "Bundle", "id": export, "type": "collection", "entry": entries});
    let (data, name) = (serde_json::to_vec(&bundle)?, format!("{export}.json"));
    store_doc(conn, &env.blobs, fam, "alex", &data, &name, JSON).await
}

async fn send(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    issuer: &str,
    export: &str,
    resources: &[Value],
) -> anyhow::Result<(Uuid, ImportSummary)> {
    let doc = store(&mut *conn, env, fam, issuer, export, resources).await?;
    let summary = import_fhir(conn, &env.blobs, doc).await?;
    Ok((doc, summary))
}

/// A glucose result taken on day `day`: two results of one day would be compared as one analyte.
fn lab(id: &str, day: u64, value: f64) -> Value {
    let date = NaiveDate::from_ymd_opt(1990, 1, 1).expect("a date") + Days::new(day);
    let mut result = lab_result(id, "2345-7", "Glucose", value, "mg/dL");
    result["effectiveDateTime"] = json!(format!("{date}T09:00:00+02:00"));
    result
}

fn pressure(id: &str, day: u64, systolic: f64, diastolic: f64) -> Value {
    let part = |code: &str, value: f64| {
        json!({"code": {"coding": [{"system": "http://loinc.org", "code": code}]},
            "valueQuantity": {"value": value, "unit": "mm[Hg]", "system": "http://unitsofmeasure.org", "code": "mm[Hg]"}})
    };
    let mut panel = lab(id, day, 0.5);
    panel.as_object_mut().expect("a resource").shift_remove("valueQuantity");
    panel["category"][0]["coding"][0]["code"] = json!("vital-signs");
    panel["code"] = json!({"coding": [{"system": "http://loinc.org", "code": "85354-9"}]});
    panel["component"] = json!([part("8480-6", systolic), part("8462-4", diastolic)]);
    panel
}

fn condition(id: &str, onset: &str) -> Value {
    json!({"resourceType": "Condition", "id": id, "subject": {"reference": "Patient/alex-rivera"},
        "code": {"coding": [{"system": "http://snomed.info/sct", "code": "38341003", "display": "Hypertensive disorder"}]},
        "onsetDateTime": onset})
}

/// A request that names its medicine only through the Medication `id`, and that Medication.
fn request(id: &str, medicine: &str) -> [Value; 2] {
    [
        json!({"resourceType": "Medication", "id": id, "code": {"text": medicine,
            "coding": [{"system": "http://www.whocc.no/atc", "code": "A10BA02", "display": "metformin"}]}}),
        json!({"resourceType": "MedicationRequest", "id": id, "status": "active", "intent": "order",
            "medicationReference": {"reference": format!("Medication/{id}")},
            "subject": {"reference": "Patient/alex-rivera"}, "authoredOn": "2026-01-10"}),
    ]
}

fn relative(id: &str, code: &str, born: &str) -> Value {
    json!({"resourceType": "FamilyMemberHistory", "id": id, "status": "completed",
        "patient": {"reference": "Patient/alex-rivera"}, "bornDate": born,
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": code}]}})
}

/// The row of `table` imported as `reference`.
async fn row(conn: &mut PgConnection, fam: &Family, table: &str, reference: &str) -> anyhow::Result<Uuid> {
    let sql = format!(
        "select f.id from {table} f join src s on s.id = f.src_id where f.profile_id = $1 and s.import_ref = $2"
    );
    let ids: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(fam.profile("alex"))
        .bind(reference)
        .fetch_all(conn)
        .await?;
    anyhow::ensure!(ids.len() == 1, "{reference}: {ids:?}");
    Ok(ids[0])
}

/// The open items `doc` left: what each holds and the row it would replace, sorted.
async fn held(conn: &mut PgConnection, doc: Uuid) -> anyhow::Result<Vec<(String, Option<Uuid>)>> {
    let mut items: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "select payload->'src'->>'import_ref', (payload->>'supersedes')::uuid from review_item
         where document_id = $1 and status = 'open'",
    )
    .bind(doc)
    .fetch_all(conn)
    .await?;
    items.sort();
    Ok(items)
}

/// Alex answers no to the item `doc` left for `reference`.
async fn decline(conn: &mut PgConnection, fam: &Family, doc: Uuid, reference: &str) -> R {
    let item: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and status = 'open' and payload->'src'->>'import_ref' = $2",
    )
    .bind(doc)
    .bind(reference)
    .fetch_one(&mut *conn)
    .await?;
    review::reject(conn, item, fam.user("alex"), "the stored result is right").await?;
    Ok(())
}

/// One version of a result, a record or a relative of Alex's, or one review item.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct Fact {
    id: Uuid,
    kind: String,
    status: String,
    /// Where it came from: the import reference, or the value a person typed.
    source: String,
    /// The printed value, the name, the relationship, or an item's reasons.
    what: String,
    supersedes: Option<Uuid>,
    /// Why it is no longer shown or open.
    why: Option<String>,
}

type State = BTreeMap<Uuid, Fact>;

/// Every version of everything the profile holds, and every review item.
async fn state(conn: &mut PgConnection, fam: &Family) -> anyhow::Result<State> {
    let facts: Vec<Fact> = sqlx::query_as(
        "select o.id, 'result' as kind, o.status, coalesce(s.import_ref, 'by hand ' || o.printed_value) as source,
            o.printed_value as what, o.supersedes, o.status_reason as why
         from observation o join src s on s.id = o.src_id where o.profile_id = $1
         union all
         select c.id, 'condition', c.status, coalesce(s.import_ref, 'by hand'), c.text, c.supersedes, c.status_reason
         from condition c join src s on s.id = c.src_id where c.profile_id = $1
         union all
         select m.id, 'medicine', m.status, coalesce(s.import_ref, 'by hand'), m.name, m.supersedes, m.status_reason
         from medication_statement m join src s on s.id = m.src_id where m.profile_id = $1
         union all
         select f.id, 'relative', f.status, coalesce(s.import_ref, 'by hand'), f.relationship, f.supersedes,
            f.status_reason
         from family_member f join src s on s.id = f.src_id where f.profile_id = $1
         union all
         select id, 'item', status, coalesce(payload->'src'->>'import_ref', kind), array_to_string(reasons, ','),
            (payload->>'supersedes')::uuid, decision_reason
         from review_item where profile_id = $1",
    )
    .bind(fam.profile("alex"))
    .fetch_all(conn)
    .await?;
    Ok(facts.into_iter().map(|fact| (fact.id, fact)).collect())
}

/// Kind, status, source, what it says, and the source of the fact it replaces or would replace.
type Line = (String, String, String, String, Option<String>);

/// The facts of `all` that `keep` picks, sorted, with the replaced fact by its source.
fn lines(all: &State, keep: impl Fn(&Fact) -> bool) -> Vec<Line> {
    let mut lines: Vec<Line> = all
        .values()
        .filter(|fact| keep(fact))
        .map(|fact| {
            let replaced = fact.supersedes.map(|id| {
                all.get(&id)
                    .map_or_else(|| format!("unknown {id}"), |old| old.source.clone())
            });
            let (kind, status) = (fact.kind.clone(), fact.status.clone());
            (kind, status, fact.source.clone(), fact.what.clone(), replaced)
        })
        .collect();
    lines.sort();
    lines
}

fn expected(rows: &[(&str, &str, &str, &str, Option<&str>)]) -> Vec<Line> {
    let mut lines: Vec<Line> = rows
        .iter()
        .map(|(kind, status, source, what, replaced)| {
            let own = |text: &str| text.to_string();
            (own(kind), own(status), own(source), own(what), replaced.map(own))
        })
        .collect();
    lines.sort();
    lines
}

/// How many facts an import stored, sent to review and skipped.
type Counts = (i64, i64, i64);

fn counts(summary: &ImportSummary) -> Counts {
    (summary.accepted, summary.queued, summary.skipped)
}

/// The whole answer of an import: its counts and every reason with its number.
#[track_caller]
fn assert_summary(summary: &ImportSummary, outcome: Counts, reasons: &[(&str, i64)]) {
    let reasons: BTreeMap<String, i64> = reasons.iter().map(|(code, n)| (code.to_string(), *n)).collect();
    assert_eq!((counts(summary), &summary.reasons), (outcome, &reasons));
}

/// A glucose whose code is not one we know, so it waits in review.
fn uncoded(id: &str, day: u64, value: f64) -> Value {
    let mut result = lab(id, day, value);
    result["code"]["coding"][0]["code"] = json!("99999-5");
    result
}

/// Every answer the import can give about a resource, in one file.
#[tokio::test]
async fn one_refresh_answers_every_resource_as_it_would_alone() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;

    let mut first = vec![
        lab("same", 1, 90.5),
        lab("changed", 2, 91.5),
        lab("corrected-same", 3, 92.5),
        lab("corrected-changed", 4, 93.5),
        lab("taken-back", 5, 94.5),
        lab("taken-back-changed", 6, 95.5),
        lab("declined", 7, 96.5),
        lab("waiting", 8, 97.5),
        pressure("panel-same", 15, 121.5, 79.5),
        pressure("panel-changed", 16, 122.5, 78.5),
        condition("same", "2015-03"),
        condition("changed", "2016-03"),
        relative("same", "MTH", "1950"),
        relative("changed", "FTH", "1948"),
    ];
    first.extend(request("same", "Synthetic tablets 5 mg"));
    first.extend(request("renamed", "Synthetic drops 5 mg"));
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "first", &first).await?;
    assert_summary(&s, (18, 0, 0), &[]);

    // what the person did since
    let id = row(&mut tx, &fam, "observation", "first/Observation/corrected-same").await?;
    correct_lab(&mut tx, &fam, id, "82.5").await?;
    let id = row(&mut tx, &fam, "observation", "first/Observation/corrected-changed").await?;
    correct_lab(&mut tx, &fam, id, "83.5").await?;
    for id in ["taken-back", "taken-back-changed"] {
        let id = row(&mut tx, &fam, "observation", &format!("first/Observation/{id}")).await?;
        withdraw_lab(&mut tx, id).await?;
    }
    let update = [lab("declined", 7, 106.5), lab("waiting", 8, 107.5)];
    let (doc, s) = send(&mut tx, &env, &fam, LABNORTE, "update", &update).await?;
    assert_summary(&s, (0, 2, 0), &[("conflict", 2)]);
    decline(&mut tx, &fam, doc, "update/Observation/declined").await?;
    let copied = lab("copied", 18, 111.5);
    let foreign = [lab("shared", 17, 112.5), copied.clone()];
    let (_, s) = send(&mut tx, &env, &fam, OTHER_LAB, "other", &foreign).await?;
    assert_summary(&s, (2, 0, 0), &[]);
    // an item an older version left for a result it could not read, which holds the result as sent
    let unread = lab("unread", 19, 145.5);
    let (old, s) = send(&mut tx, &env, &fam, LABNORTE, "older", &[valueless(&unread)]).await?;
    assert_summary(&s, (0, 1, 0), &[("unmapped", 1)]);
    sqlx::query("update review_item set payload = jsonb_set(payload, '{resource}', $2) where document_id = $1")
        .bind(old)
        .bind(&unread)
        .execute(&mut *tx)
        .await?;

    // the profile before the refresh
    let before = state(&mut tx, &fam).await?;
    let glucose = |status, id, value| ("result", status, id, value, None);
    assert_eq!(
        lines(&before, |_| true),
        expected(&[
            glucose("current", "first/Observation/same", "90.5"),
            glucose("current", "first/Observation/changed", "91.5"),
            glucose("superseded", "first/Observation/corrected-same", "92.5"),
            glucose("superseded", "first/Observation/corrected-changed", "93.5"),
            glucose("retracted", "first/Observation/taken-back", "94.5"),
            glucose("retracted", "first/Observation/taken-back-changed", "95.5"),
            glucose("current", "first/Observation/declined", "96.5"),
            glucose("current", "first/Observation/waiting", "97.5"),
            glucose("current", "first/Observation/panel-same#component0", "121.5"),
            glucose("current", "first/Observation/panel-same#component1", "79.5"),
            glucose("current", "first/Observation/panel-changed#component0", "122.5"),
            glucose("current", "first/Observation/panel-changed#component1", "78.5"),
            glucose("current", "other/Observation/shared", "112.5"),
            glucose("current", "other/Observation/copied", "111.5"),
            (
                "result",
                "current",
                "by hand 82.5",
                "82.5",
                Some("first/Observation/corrected-same")
            ),
            (
                "result",
                "current",
                "by hand 83.5",
                "83.5",
                Some("first/Observation/corrected-changed")
            ),
            (
                "condition",
                "current",
                "first/Condition/same",
                "Hypertensive disorder",
                None
            ),
            (
                "condition",
                "current",
                "first/Condition/changed",
                "Hypertensive disorder",
                None
            ),
            (
                "medicine",
                "current",
                "first/MedicationRequest/same",
                "Synthetic tablets 5 mg",
                None
            ),
            (
                "medicine",
                "current",
                "first/MedicationRequest/renamed",
                "Synthetic drops 5 mg",
                None
            ),
            ("relative", "current", "first/FamilyMemberHistory/same", "MTH", None),
            ("relative", "current", "first/FamilyMemberHistory/changed", "FTH", None),
            (
                "item",
                "rejected",
                "update/Observation/declined",
                "conflict",
                Some("first/Observation/declined")
            ),
            (
                "item",
                "open",
                "update/Observation/waiting",
                "conflict",
                Some("first/Observation/waiting")
            ),
            ("item", "open", "older/Observation/unread", "unmapped", None),
        ])
    );

    let meal = json!({"resourceType": "NutritionOrder", "id": "meal", "status": "active", "intent": "order",
        "patient": {"reference": "Patient/alex-rivera"}});
    let mut refresh = vec![
        lab("new", 20, 120.5),
        lab("same", 1, 90.5),
        lab("changed", 2, 131.5),
        lab("corrected-same", 3, 92.5),
        lab("corrected-changed", 4, 133.5),
        lab("taken-back", 5, 94.5),
        lab("taken-back-changed", 6, 135.5),
        lab("declined", 7, 106.5),
        lab("waiting", 8, 107.5),
        lab("shared", 26, 140.5),
        copied,
        pressure("panel-same", 15, 121.5, 79.5),
        pressure("panel-changed", 16, 127.5, 83.5),
        unread.clone(),
        unread,
        lab("twice", 21, 141.5),
        lab("twice", 21, 141.5),
        lab("twice-changed", 22, 142.5),
        lab("twice-changed", 22, 143.5),
        uncoded("twice-held", 23, 146.5),
        uncoded("twice-held", 23, 146.5),
        condition("same", "2015-03"),
        condition("changed", "2017-03"),
        condition("new", "2018-03"),
        relative("same", "MTH", "1950"),
        relative("changed", "FTH", "1949"),
        relative("new", "MGRMTH", "1925"),
        meal.clone(),
        meal,
    ];
    refresh.extend(request("same", "Synthetic tablets 5 mg"));
    // the request itself is unchanged: only the medicine it points at is another
    refresh.extend(request("renamed", "Synthetic drops 10 mg"));
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "refresh", &refresh).await?;
    assert_summary(
        &s,
        (6, 11, 16),
        &[
            ("conflict", 9),
            ("duplicate", 16),
            ("loinc_unknown", 1),
            ("unmapped", 1),
        ],
    );

    // nothing that was there changed: no id, status, link or value
    let after = state(&mut tx, &fam).await?;
    let still: State = after
        .iter()
        .filter(|(id, _)| before.contains_key(*id))
        .map(|(id, fact)| (*id, fact.clone()))
        .collect();
    assert_eq!(still, before);
    // and this is new
    let conflict = |source, replaced| ("item", "open", source, "conflict", Some(replaced));
    assert_eq!(
        lines(&after, |fact| !before.contains_key(&fact.id)),
        expected(&[
            glucose("current", "refresh/Observation/new", "120.5"),
            glucose("current", "refresh/Observation/shared", "140.5"),
            glucose("current", "refresh/Observation/twice", "141.5"),
            glucose("current", "refresh/Observation/twice-changed", "142.5"),
            (
                "condition",
                "current",
                "refresh/Condition/new",
                "Hypertensive disorder",
                None
            ),
            ("relative", "current", "refresh/FamilyMemberHistory/new", "MGRMTH", None),
            conflict("refresh/Observation/changed", "first/Observation/changed"),
            conflict("refresh/Observation/corrected-changed", "by hand 83.5"),
            conflict(
                "refresh/Observation/taken-back-changed",
                "first/Observation/taken-back-changed"
            ),
            conflict(
                "refresh/Observation/panel-changed#component0",
                "first/Observation/panel-changed#component0"
            ),
            conflict(
                "refresh/Observation/panel-changed#component1",
                "first/Observation/panel-changed#component1"
            ),
            // the second version in the file would replace the row the first one just made
            conflict("refresh/Observation/twice-changed", "refresh/Observation/twice-changed"),
            conflict("refresh/Condition/changed", "first/Condition/changed"),
            conflict("refresh/MedicationRequest/renamed", "first/MedicationRequest/renamed"),
            conflict(
                "refresh/FamilyMemberHistory/changed",
                "first/FamilyMemberHistory/changed"
            ),
            ("item", "open", "refresh/Observation/twice-held", "loinc_unknown", None),
            ("item", "open", "refresh/NutritionOrder/meal", "unmapped", None),
        ])
    );

    // the same file once more changes nothing
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "again", &refresh).await?;
    assert_summary(&s, (0, 0, 33), &[("duplicate", 33)]);
    assert_eq!(state(&mut tx, &fam).await?, after);
    Ok(())
}

/// `result` without the value, which an import cannot read.
fn valueless(result: &Value) -> Value {
    let mut result = result.clone();
    result
        .as_object_mut()
        .expect("a resource")
        .shift_remove("valueQuantity");
    result
}

/// A signed file recognizes a visit it left in review by the visit as stored, without the end nobody can
/// read, also when another resource of the file is looked up first.
#[tokio::test]
async fn a_signed_visit_that_waits_is_not_queued_again() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = get_profile(&mut tx, fam.profile("alex")).await?.expect("the profile");
    let doc = store(&mut tx, &env, &fam, LABNORTE, "cards", &[]).await?;
    let visit = json!({"resourceType": "Encounter", "id": "visit", "status": "finished", "class": {"code": "AMB"},
        "period": {"start": "2026-03-02T09:00:00+01:00", "end": "not a date"}});
    let mut other = condition("other", "2015-03");
    other.as_object_mut().expect("a resource").shift_remove("subject");
    // no Patient: only the document and the signer say that both cards are of one source
    for (card, resources, outcome) in [
        ("card-a", vec![&visit], (0, 1, 0)),
        ("card-b", vec![&other, &visit], (0, 1, 1)),
    ] {
        let entries: Vec<Value> = resources.iter().map(|resource| json!({"resource": resource})).collect();
        let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": entries});
        let file = read(&serde_json::to_vec(&bundle)?, false)?;
        let signer = FamilyNs::Signer("https://cards.synthetic.example".into());
        let (s, _) = import_read_ns(&mut tx, &file, &profile, doc, card, "Card", signer).await?;
        assert_eq!(counts(&s), outcome, "{card}: {s:?}");
    }
    Ok(())
}

/// A glucose with a note.
fn noted(id: &str, day: u64, text: &str) -> Value {
    let mut result = lab(id, day, 90.5);
    result["note"] = json!([{"text": text}]);
    result
}

/// The database cannot store a NUL character. A result that holds one and is skipped, as an item of it
/// waits, does not stop the file; one that would be stored does.
#[tokio::test]
async fn a_skipped_result_the_database_cannot_hold_does_not_stop_the_file() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (_, s) = send(
        &mut tx,
        &env,
        &fam,
        LABNORTE,
        "older",
        &[valueless(&lab("held", 1, 90.5))],
    )
    .await?;
    assert_summary(&s, (0, 1, 0), &[("unmapped", 1)]);
    // text that only spells the escape is ordinary text
    let spelled = noted("spelled", 2, "a\\u0000b");
    let file = [
        lab("new", 3, 90.5),
        noted("held", 1, "a\0b"),
        spelled.clone(),
        lab("more", 5, 90.5),
    ];
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "file", &file).await?;
    assert_summary(&s, (3, 0, 1), &[("duplicate", 1)]);
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "again", &[lab("new", 3, 90.5), spelled]).await?;
    assert_summary(&s, (0, 0, 2), &[("duplicate", 2)]);
    let refused = send(&mut tx, &env, &fam, LABNORTE, "refused", &[noted("reached", 4, "a\0b")]).await;
    assert!(refused.is_err(), "{refused:?}");
    Ok(())
}

fn labs(n: u64, value: f64) -> Vec<Value> {
    (0..n).map(|i| lab(&format!("lab-{i}"), i, value)).collect()
}

/// A resource repeated far below its first copy meets what the first copy left.
#[tokio::test]
async fn a_long_file_sees_what_its_first_resources_left() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let mut file = labs(450, 90.5);
    file.push(lab("lab-0", 0, 90.5));
    file.push(lab("lab-1", 1, 95.5));
    let (doc, s) = send(&mut tx, &env, &fam, LABNORTE, "long", &file).await?;
    assert_summary(&s, (450, 1, 1), &[("conflict", 1), ("duplicate", 1)]);
    let replaced = row(&mut tx, &fam, "observation", "long/Observation/lab-1").await?;
    assert_eq!(
        held(&mut tx, doc).await?,
        [("long/Observation/lab-1".to_string(), Some(replaced))]
    );
    Ok(())
}

/// A file an assistant sent holds each row once, and is told nothing about what is stored.
#[tokio::test]
async fn a_reviewed_file_holds_a_repeated_result_once() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let stored = lab("known", 1, 90.5);
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "first", std::slice::from_ref(&stored)).await?;
    assert_eq!(counts(&s), (1, 0, 0), "{s:?}");
    let file = [stored, lab("new", 2, 91.5), lab("new", 2, 91.5), lab("other", 3, 92.5)];
    let doc = store(&mut tx, &env, &fam, LABNORTE, "reviewed", &file).await?;
    ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc).await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!(counts(&s), (0, 3, 1), "{s:?}");
    Ok(())
}

/// The same for a request that waits in review, when only the code of its medicine holds the NUL: neither
/// the request nor the name of the medicine does.
#[tokio::test]
async fn a_skipped_request_with_a_code_the_database_cannot_hold_does_not_stop_the_file() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let [mut medicine, held] = request("held", "Metformin");
    // without its Medication nothing can be read from it
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "older", std::slice::from_ref(&held)).await?;
    assert_summary(&s, (0, 1, 0), &[("unmapped", 1)]);
    medicine["code"]["coding"][0]["code"] = json!("A\0B");
    let mut file = request("new", "Synthetic tablets 5 mg").to_vec();
    file.extend([medicine, held]);
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "file", &file).await?;
    assert_summary(&s, (1, 0, 1), &[("duplicate", 1)]);
    Ok(())
}

// ------------------------------------------------------------------ statements ----

thread_local! {
    /// The statements of the [`watched`] work of this thread; None when nobody watches.
    static SEEN: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// Hands the statements sqlx reports as run (its `sqlx::query` events) to the thread that ran them. One
/// subscriber serves the whole process: tests run side by side, and what one thread's own subscriber
/// answers about an event can be kept for all.
struct Statements;

struct Text(String);

impl tracing::field::Visit for Text {
    fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{value:?} "));
    }
}

impl tracing::Subscriber for Statements {
    fn register_callsite(&self, metadata: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
        if metadata.target() == "sqlx::query" {
            tracing::subscriber::Interest::sometimes() // `enabled` answers for each thread, each time
        } else {
            tracing::subscriber::Interest::never()
        }
    }
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "sqlx::query" && SEEN.with_borrow(Option::is_some)
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut text = Text(String::new());
        event.record(&mut text);
        SEEN.with_borrow_mut(|seen| {
            if let Some(statements) = seen {
                statements.push(text.0);
            }
        });
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// What `work` answers, and the statements it ran. A test's runtime has one thread, so all of them.
async fn watched<T>(work: impl Future<Output = T>) -> (T, Vec<String>) {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| tracing::subscriber::set_global_default(Statements).expect("the only subscriber"));
    SEEN.set(Some(Vec::new()));
    let out = work.await;
    (out, SEEN.take().unwrap_or_default())
}

/// A part of each statement that looks for what is known of a resource: what a whole file has stored, open
/// items and stored versions, and declined changes.
const LOOKUPS: [&str; 3] = [
    "split_part(split_part(",
    "join fhir_signed_bundle_issuer signed",
    "payload->>'supersedes' =",
];

/// How many statements an import ran.
#[derive(Debug)]
struct Ran {
    /// [`LOOKUPS`].
    lookups: usize,
    all: usize,
}

/// Import `resources` and answer its counts and its statements.
async fn measured(
    conn: &mut PgConnection,
    env: &Env,
    fam: &Family,
    export: &str,
    resources: &[Value],
) -> anyhow::Result<(Counts, Ran)> {
    let doc = store(&mut *conn, env, fam, LABNORTE, export, resources).await?;
    let (summary, statements) = watched(async {
        sqlx::query("select 'known statement one'").execute(&mut *conn).await?;
        let summary = import_fhir(&mut *conn, &env.blobs, doc).await?;
        sqlx::query("select 'known statement two'").execute(&mut *conn).await?;
        anyhow::Ok(summary)
    })
    .await;
    let summary = summary?;
    // the counter sees the first and the last statement, so it saw those between
    let [one, import @ .., two] = statements.as_slice() else {
        anyhow::bail!("the counter saw {statements:?}");
    };
    assert!(
        one.contains("known statement one") && two.contains("known statement two"),
        "{one} {two}"
    );
    let lookup = |sql: &&String| LOOKUPS.iter().any(|part| sql.contains(part));
    let ran = Ran {
        lookups: import.iter().filter(lookup).count(),
        all: import.len(),
    };
    Ok((counts(&summary), ran))
}

/// A new resource is not looked up by itself, and a known one is read by the ids found for the whole file:
/// once, and once more for a changed one, which a person may have declined.
#[tokio::test]
async fn a_hundred_results_are_looked_up_once_for_the_file_and_once_when_known() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (sent, changed) = (labs(100, 90.5), labs(100, 95.5));
    for (export, file, outcome, most) in [
        ("new", &sent, (100, 0, 0), 10),
        ("unchanged", &sent, (0, 0, 100), 110),
        ("changed", &changed, (0, 100, 0), 210),
        ("waiting", &changed, (0, 0, 100), 110),
    ] {
        let (counts, ran) = measured(&mut tx, &env, &fam, export, file).await?;
        assert_eq!(counts, outcome, "{export}");
        assert!((1..=most).contains(&ran.lookups), "{export}: {ran:?}");
    }
    Ok(())
}

/// Two resources of one file can share a name: another type with the same id, or an id that ends like
/// another. Each still meets its own earlier version, also the one that comes second.
#[tokio::test]
async fn resources_that_share_a_name_meet_their_own_versions() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let file = [
        lab("7", 1, 90.5),
        condition("7", "2015-03"),
        relative("7", "MTH", "1950"),
        pressure("8", 2, 121.5, 79.5),
        condition("8", "2016-03"),
    ];
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "first", &file).await?;
    assert_summary(&s, (6, 0, 0), &[]);
    let before = state(&mut tx, &fam).await?;
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "again", &file).await?;
    assert_summary(&s, (0, 0, 6), &[("duplicate", 6)]);
    let mut reversed = file.to_vec();
    reversed.reverse();
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "reversed", &reversed).await?;
    assert_summary(&s, (0, 0, 6), &[("duplicate", 6)]);
    assert_eq!(state(&mut tx, &fam).await?, before);
    Ok(())
}

/// An import finds the open items of the whole file once. A person cannot reopen one until it is done: a
/// result that has to wait is never stored because its item came back too late.
#[tokio::test]
async fn an_item_is_not_reopened_while_an_import_runs() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (doc, s) = send(&mut tx, &env, &fam, LABNORTE, "first", &[uncoded("held", 1, 90.5)]).await?;
    assert_eq!(counts(&s), (0, 1, 0), "{s:?}");
    decline(&mut tx, &fam, doc, "first/Observation/held").await?;
    let item: Uuid = sqlx::query_scalar("select id from review_item where document_id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut import = env.tx().await?;
    send(&mut import, &env, &fam, LABNORTE, "second", &labs(5, 91.5)).await?;
    let mut person = env.tx().await?;
    sqlx::query("set local lock_timeout = '300ms'")
        .execute(&mut *person)
        .await?;
    let waited = match review::reopen(&mut person, item, fam.user("alex")).await {
        Err(Error::Db(waited)) => waited,
        other => anyhow::bail!("reopened during the import: {other:?}"),
    };
    let code = waited.as_database_error().and_then(|error| error.code());
    assert_eq!(code.as_deref(), Some("55P03"), "{waited}");
    person.rollback().await?;
    import.commit().await?;

    let mut person = env.tx().await?;
    review::reopen(&mut person, item, fam.user("alex")).await?;
    Ok(())
}

// ------------------------------------------------------------------- benchmark ----

fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    sorted[(sorted.len() * percent).div_ceil(100).max(1) - 1]
}

/// Time the import of `file` into a profile that holds `stored` results. Each round is rolled back, and a
/// tenth as many before them are not timed. `ROUNDS` in the environment replaces `rounds`.
async fn time_import(case: &str, stored: u64, file: &[Value], outcome: Counts, rounds: usize) -> R {
    let rounds: usize = match std::env::var("ROUNDS") {
        Ok(rounds) => rounds.parse()?,
        Err(_) => rounds,
    };
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (_, s) = send(&mut tx, &env, &fam, LABNORTE, "first", &labs(stored, 90.5)).await?;
    assert_eq!(counts(&s), (stored as i64, 0, 0), "{s:?}");
    tx.commit().await?;
    sqlx::query("analyze").execute(&env.db.pool).await?;
    let warm_up = rounds.div_ceil(10);
    let mut times = Vec::new();
    for round in 0..warm_up + rounds {
        let mut tx = env.tx().await?;
        let doc = store(&mut tx, &env, &fam, LABNORTE, &format!("round-{round}"), file).await?;
        let start = Instant::now();
        let s = import_fhir(&mut tx, &env.blobs, doc).await?;
        let time = start.elapsed();
        assert_eq!(counts(&s), outcome, "round {round}: {s:?}");
        // printed outside the timed part, so that a run that is cut off still shows how far it came
        let kind = if round < warm_up { "warm-up" } else { "timed" };
        println!(
            "round {} of {}, {case}, {kind}: {} us",
            round + 1,
            warm_up + rounds,
            time.as_micros()
        );
        if round >= warm_up {
            times.push(time);
        }
        tx.rollback().await?;
    }
    // counted apart from the timed rounds, as the counter itself takes time
    let mut tx = env.tx().await?;
    let (counts, ran) = measured(&mut tx, &env, &fam, "counted", file).await?;
    assert_eq!(counts, outcome);
    times.sort();
    println!(
        "{case}, {rounds} rounds: Ran {{ lookups: {}, all: {} }}, p50 {:?}, p95 {:?}",
        ran.lookups,
        ran.all,
        percentile(&times, 50),
        percentile(&times, 95)
    );
    Ok(())
}

/// Every result is stored already and one in ten changed.
async fn time_refresh(case: &str, n: u64, rounds: usize) -> R {
    let mut file = labs(n, 90.5);
    for changed in file.iter_mut().step_by(10) {
        changed["valueQuantity"]["value"] = json!(95.5);
    }
    let changed = n.div_ceil(10) as i64;
    time_import(case, n, &file, (0, changed, n as i64 - changed), rounds).await
}

/// Run each case on the code before the change and on the change, alone on the machine:
/// `cargo test --release -p ownhealth-ingest-structured --test fhir_batch_lookups refresh_of_100 -- --exact --ignored --nocapture`
#[tokio::test]
#[ignore = "benchmark: measures wall time, run it alone"]
async fn refresh_of_100() -> R {
    time_refresh("refresh_of_100", 100, 40).await
}

/// A round at 10,000 resources is slow before the change, so it gets fewer.
#[tokio::test]
#[ignore = "benchmark: measures wall time, run it alone"]
async fn refresh_of_10000() -> R {
    time_refresh("refresh_of_10000", 10_000, 20).await
}

/// The usual refresh: 95 in 100 are known and unchanged, the rest is new.
#[tokio::test]
#[ignore = "benchmark: measures wall time, run it alone"]
async fn known_of_10000() -> R {
    time_import("known_of_10000", 9_500, &labs(10_000, 90.5), (500, 0, 9_500), 20).await
}

/// The first file of a profile.
#[tokio::test]
#[ignore = "benchmark: measures wall time, run it alone"]
async fn first_of_100() -> R {
    time_import("first_of_100", 0, &labs(100, 90.5), (100, 0, 0), 40).await
}

/// A small file for a profile that holds much: the search for the whole file has little to save.
#[tokio::test]
#[ignore = "benchmark: measures wall time, run it alone"]
async fn few_of_10000() -> R {
    time_import("few_of_10000", 10_000, &labs(5, 90.5), (0, 0, 5), 40).await
}
