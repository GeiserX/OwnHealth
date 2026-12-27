//! Issue 618: a new version of a sensitive result came without its label when a person accepted an amendment of the
//! report or an update from the source, so the result and the file that prints it opened to everybody.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app};
use ownhealth_core::access::{Principal, effective_permission};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::jobs::{EnqueueOptions, drain, enqueue};
use ownhealth_core::lifecycle::VersionView;
use ownhealth_core::observations::{
    CommitOptions, ObservationQuery, commit_observation, get_observation, list_observation_versions, list_observations,
    retract_observation, supersede_observation,
};
use ownhealth_core::provenance::SrcRef;
use serde_json::json;
use uuid::Uuid;

const LAB_READER: [&str; 2] = ["read:summary", "read:labs"];
const SENSITIVE_READER: [&str; 3] = ["read:summary", "read:labs", "read:sensitive"];

/// Alex's categories on Carmen's profile, as her guardian.
async fn alex_on_carmen(a: &App, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// Imports a report of 5 May for Carmen with the sample id `LN-618`.
async fn report(a: &App, rows: Vec<LabRow>) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id: "LN-618",
        pages: vec![rows],
    });
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(carmen), &pdf)?;
    let mut tx = a.rt.pool.begin().await?;
    let new = NewDocument::upload(
        a.family.household_id,
        Some(carmen),
        &sha,
        "application/pdf",
        pdf.len() as i64,
    );
    let doc = create_document(&mut tx, &new).await?.id;
    ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, doc, false).await?;
    tx.commit().await?;
    Ok(doc)
}

/// A transaction that may edit stored results in place, to set up what a person left there.
async fn editing_stored(a: &App) -> anyhow::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Two editions of one report: ferritin 150, which a person labelled, then 160. Returns the second edition and
/// the item that asks for the amendment.
async fn amended(a: &App) -> anyhow::Result<(Uuid, Uuid)> {
    let row = |value: &str| vec![LabRow::new("Ferritina", value, "ng/mL", "10 - 291")];
    let first = report(a, row("150")).await?;
    let mut tx = editing_stored(a).await?;
    let labelled = sqlx::query("update observation set sensitivity = '{mental_health}' where document_id = $1")
        .bind(first)
        .execute(&mut *tx)
        .await?;
    assert_eq!(labelled.rows_affected(), 1);
    tx.commit().await?;
    let second = report(a, row("160")).await?;
    let item = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'amended_report' and status = 'open'",
    )
    .bind(second)
    .fetch_one(&a.rt.pool)
    .await?;
    Ok((second, item))
}

/// The value and the labels of each current result of Carmen's.
async fn current(a: &App) -> anyhow::Result<Vec<(String, Vec<String>)>> {
    Ok(sqlx::query_as(
        "select printed_value, sensitivity from observation where profile_id = $1 and status = 'current' order by 1",
    )
    .bind(a.family.profile("carmen"))
    .fetch_all(&a.rt.pool)
    .await?)
}

/// The accepted amendment keeps the label of the version it replaces.
#[tokio::test]
async fn i618_an_accepted_amendment_keeps_the_label() -> R {
    let a = app().await?;
    let (second, item) = amended(&a).await?;
    alex_on_carmen(&a, &SENSITIVE_READER).await?;
    let (status, body) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        current(&a).await?,
        [("160".to_string(), vec!["mental_health".to_string()])]
    );

    alex_on_carmen(&a, &LAB_READER).await?;
    let (status, body) = a.get("alex", &format!("/documents/{second}/file")).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (_, results) = a.get("alex", "/profiles/carmen/observations").await?;
    assert!(!results.to_string().contains("\"160\""), "{results}");
    Ok(())
}

/// An update from the source that comes without the label keeps it too, also when the version it replaces was
/// withdrawn meanwhile. A label the update brings joins the old one, and an ordinary result stays ordinary.
#[tokio::test]
async fn i618_an_accepted_update_from_the_source_keeps_the_label() -> R {
    let (mental, sexual) = ("mental_health", "sexual_health");
    for (old, new, withdrawn, expected) in [
        (&[mental][..], &[][..], false, vec![mental]),
        (&[mental][..], &[][..], true, vec![mental]),
        (&[mental][..], &[sexual][..], false, vec![mental, sexual]),
        (&[][..], &[][..], false, vec![]),
    ] {
        let case = format!("{old:?}, then {new:?}, withdrawn {withdrawn}");
        let a = app().await?;
        let carmen = a.family.profile("carmen");
        let mut c = a.conn().await?;
        let stored = lane_i::obs(carmen, "97", json!({"sensitivity": old}));
        let stored = commit_observation(
            &mut c,
            &stored,
            &SrcRef::New(lane_i::manual_src()),
            CommitOptions::new("person"),
        )
        .await?
        .id;
        let update = serde_json::to_value(lane_i::obs(carmen, "98", json!({"sensitivity": new})))?;
        let payload = json!({"observation": update, "supersedes": stored,
                             "src": {"kind": "manual", "profile_id": carmen}});
        let item = lane_i::item(&a, "carmen", "candidate_row", Some(payload), json!({})).await?;
        if withdrawn {
            retract_observation(&mut c, stored, "synthetic retraction").await?;
        }
        drop(c);
        alex_on_carmen(&a, &SENSITIVE_READER).await?;
        let (status, body) = a
            .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
            .await?;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let expected: Vec<String> = expected.iter().map(|label| label.to_string()).collect();
        assert_eq!(current(&a).await?, [("98".to_string(), expected)], "{case}");
    }
    Ok(())
}

/// A result of Carmen's on file.
async fn stored(a: &App, value: &str, labels: &[&str]) -> anyhow::Result<Uuid> {
    let mut c = a.conn().await?;
    let row = lane_i::obs(
        a.family.profile("carmen"),
        value,
        json!({"day": "2026-05-05", "sensitivity": labels}),
    );
    let src = SrcRef::New(lane_i::manual_src());
    Ok(commit_observation(&mut c, &row, &src, CommitOptions::new("person"))
        .await?
        .id)
}

/// The item of an update of `old` from its source.
async fn update_of(a: &App, old: Uuid, value: &str, labels: &[&str]) -> anyhow::Result<Uuid> {
    let carmen = a.family.profile("carmen");
    let row = lane_i::obs(carmen, value, json!({"day": "2026-05-05", "sensitivity": labels}));
    let payload = json!({"observation": row, "supersedes": old, "src": {"kind": "manual", "profile_id": carmen}});
    lane_i::item(a, "carmen", "candidate_row", Some(payload), json!({})).await
}

/// Where Alex, with these categories, finds the result `id`: among all versions, on the day it was on file, in the
/// archive.
async fn places(a: &App, categories: &[&str], id: Uuid) -> anyhow::Result<[bool; 3]> {
    use ownhealth_ops::export::{ExportReach, export_profile_for};
    use std::io::{Cursor, Read as _};
    alex_on_carmen(a, categories).await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let alex = Principal::session(a.family.user("alex"), a.family.household_id);
    let perm = effective_permission(&mut c, &alex, carmen).await?;
    let versions = list_observation_versions(&mut c, &perm, None, VersionView::All).await?;
    let then = ObservationQuery {
        as_of: get_observation(&mut c, id).await?.map(|row| row.recorded_at),
        exclude_sensitive: !perm.may_read_sensitive("read:labs"),
        ..Default::default()
    };
    let then = list_observations(&mut c, carmen, &then).await?;
    let mut archive = Cursor::new(Vec::new());
    export_profile_for(&mut c, &a.rt.blobs, carmen, &mut archive, "zip", ExportReach::of(&perm)).await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(archive.into_inner()))?;
    let mut exported = false;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        if file.name()?.ends_with("fhir/Observation.ndjson") {
            let mut rows = String::new();
            file.read_to_string(&mut rows)?;
            exported |= rows.contains(&id.to_string());
        }
    }
    Ok([
        versions.iter().any(|row| row.id == id),
        then.iter().any(|row| row.id == id),
        exported,
    ])
}

/// An update accepted after its result was withdrawn is a version of that result. When it is sensitive, or a later
/// version is, the withdrawn result is closed too, and stays withdrawn with its reason. Without a label it stays open.
#[tokio::test]
async fn a_sensitive_update_closes_the_withdrawn_result_before_it() -> R {
    let mental = "mental_health";
    for (labels, labelled_later) in [(&[mental][..], false), (&[][..], true), (&[][..], false)] {
        let case = format!("{labels:?}, labelled later {labelled_later}");
        let a = app().await?;
        let old = stored(&a, "97", &[]).await?;
        let item = update_of(&a, old, "98", labels).await?;
        let mut c = a.conn().await?;
        retract_observation(&mut c, old, "synthetic retraction").await?;
        let new = ownhealth_core::review::accept(&mut c, item, a.family.user("alex"), None).await?[0];
        if labelled_later {
            let carmen = a.family.profile("carmen");
            let row = lane_i::obs(carmen, "98", json!({"day": "2026-05-05", "sensitivity": [mental]}));
            let src = SrcRef::New(lane_i::manual_src());
            supersede_observation(&mut c, new, &row, &src, "person", "synthetic label", None).await?;
        }
        drop(c);
        let open = labels.is_empty() && !labelled_later;
        assert_eq!(places(&a, &SENSITIVE_READER, old).await?, [true; 3], "{case}");
        assert_eq!(places(&a, &LAB_READER, old).await?, [open; 3], "{case}");
        let withdrawn: (String, Option<String>) =
            sqlx::query_as("select status, status_reason from observation where id = $1")
                .bind(old)
                .fetch_one(&a.rt.pool)
                .await?;
        let expected = ("retracted".to_string(), Some("synthetic retraction".to_string()));
        assert_eq!(withdrawn, expected, "{case}");
    }
    Ok(())
}

/// Three updates wait for one result that is withdrawn. The first one takes its place. The second is refused while that
/// one is on file, as it is for a result that was not withdrawn, and comes after it once it is withdrawn too.
#[tokio::test]
async fn updates_of_a_withdrawn_result_follow_each_other() -> R {
    let a = app().await?;
    let old = stored(&a, "97", &["mental_health"]).await?;
    let mut items = Vec::new();
    for value in ["98", "99", "101"] {
        items.push(update_of(&a, old, value, &[]).await?);
    }
    let mut c = a.conn().await?;
    retract_observation(&mut c, old, "synthetic retraction").await?;
    alex_on_carmen(&a, &SENSITIVE_READER).await?;
    let label = vec!["mental_health".to_string()];
    let mut before = old;
    for (i, value) in ["98", "99", "101"].into_iter().enumerate() {
        let accept = format!("/review/{}/accept", items[i]);
        let (status, body) = a.post("alex", &accept, Some(json!({}))).await?;
        assert_eq!(status, StatusCode::OK, "{value}: {body}");
        let new: Uuid = serde_json::from_value(body["result_ids"][0].clone())?;
        let after: Option<Uuid> = sqlx::query_scalar("select supersedes from observation where id = $1")
            .bind(new)
            .fetch_one(&a.rt.pool)
            .await?;
        assert_eq!(after, Some(before), "{value}");
        if let Some(next) = items.get(i + 1) {
            let (status, body) = a
                .post("alex", &format!("/review/{next}/accept"), Some(json!({})))
                .await?;
            assert_eq!(status, StatusCode::CONFLICT, "after {value}: {body}");
        }
        assert_eq!(current(&a).await?, [(value.to_string(), label.clone())]);
        if i < 2 {
            retract_observation(&mut c, new, "synthetic retraction").await?;
        }
        before = new;
    }
    Ok(())
}

/// An update that names a withdrawn result of another profile is refused, and takes no label from it. No import
/// writes such an item, and its card would show to nobody, so the item is accepted without the route.
#[tokio::test]
async fn i618_an_update_of_a_withdrawn_result_of_another_profile_is_refused() -> R {
    let a = app().await?;
    let (carmen, lucia) = (a.family.profile("carmen"), a.family.profile("lucia"));
    let mut c = a.conn().await?;
    let other = lane_i::obs(lucia, "97", json!({"sensitivity": ["mental_health"]}));
    let src = SrcRef::New(lane_i::manual_src());
    let other = commit_observation(&mut c, &other, &src, CommitOptions::new("person"))
        .await?
        .id;
    retract_observation(&mut c, other, "synthetic retraction").await?;
    let update = serde_json::to_value(lane_i::obs(carmen, "98", json!({})))?;
    let payload = json!({"observation": update, "supersedes": other,
                         "src": {"kind": "manual", "profile_id": carmen}});
    let item = lane_i::item(&a, "carmen", "candidate_row", Some(payload), json!({})).await?;
    let accepted = ownhealth_core::review::accept(&mut c, item, a.family.user("alex"), None).await;
    assert!(
        matches!(accepted, Err(ownhealth_core::Error::Lifecycle(_))),
        "{accepted:?}"
    );
    assert!(current(&a).await?.is_empty());
    Ok(())
}

/// Stores a sensitive LDL result of 97 for Carmen, as a person entered it, with what `extra` says of it.
async fn labelled(a: &App, extra: serde_json::Value) -> anyhow::Result<Uuid> {
    let mut row = json!({"sensitivity": ["mental_health"]});
    if let (Some(row), serde_json::Value::Object(extra)) = (row.as_object_mut(), extra) {
        row.extend(extra);
    }
    let mut c = a.conn().await?;
    let row = lane_i::obs(a.family.profile("carmen"), "97", row);
    let src = SrcRef::New(lane_i::manual_src());
    Ok(commit_observation(&mut c, &row, &src, CommitOptions::new("person"))
        .await?
        .id)
}

/// The one current result is a new version of `old`, holds `value` and keeps the label, and a reader of ordinary
/// results is not shown it.
async fn assert_still_sensitive(a: &App, old: Uuid, value: &str) -> R {
    assert_eq!(
        current(a).await?,
        [(value.to_string(), vec!["mental_health".to_string()])]
    );
    let replaced: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(old)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(replaced, "superseded");
    for (reader, shown) in [(&LAB_READER[..], false), (&SENSITIVE_READER[..], true)] {
        alex_on_carmen(a, reader).await?;
        let (_, results) = a.get("alex", "/profiles/carmen/observations").await?;
        let listed = results["items"].as_array().map_or(0, Vec::len);
        assert_eq!(listed, usize::from(shown), "{reader:?}: {results}");
    }
    Ok(())
}

/// A correction by hand keeps the label.
#[tokio::test]
async fn i618_a_manual_correction_keeps_the_label() -> R {
    let a = app().await?;
    let old = labelled(&a, json!({})).await?;
    alex_on_carmen(&a, &SENSITIVE_READER).await?;
    let body = json!({"name": "Colesterol LDL", "value": "98", "unit": "mg/dL", "date": "2026-09-14",
                      "corrects": old, "reason": "typo"});
    let (status, body) = a
        .post("alex", "/profiles/carmen/manual-observations", Some(body))
        .await?;
    assert!(status.is_success(), "{status}: {body}");
    assert_still_sensitive(&a, old, "98").await
}

/// A re-derivation keeps the label.
#[tokio::test]
async fn i618_a_rederivation_keeps_the_label() -> R {
    let a = app().await?;
    // an older version filed the result in another group
    let old = labelled(&a, json!({"alias_group": "ldl_legacy"})).await?;
    let mut tx = a.rt.pool.begin().await?;
    let changed = ownhealth_normalize::rederive(&mut tx, Some(a.family.profile("carmen")), None).await?;
    tx.commit().await?;
    assert_eq!(changed, 1);
    assert_still_sensitive(&a, old, "97").await
}

/// Imports a FHIR file that holds one ferritin result of Carmen's, always under the same id, as its job does.
async fn fhir_file(a: &App, value: u32, meta: serde_json::Value) -> anyhow::Result<(i64, i64)> {
    ownhealth_ingest_structured::register();
    let carmen = a.family.profile("carmen");
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": [
        {"resource": {"resourceType": "Patient", "id": "person", "birthDate": "1955-01-30",
                      "name": [{"family": "Ortega", "given": ["Carmen"]}]}},
        {"resource": {"resourceType": "Observation", "id": "ferritin", "status": "final", "meta": meta,
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                      "code": "laboratory"}]}],
            "subject": {"reference": "Patient/person"},
            "code": {"coding": [{"system": "http://loinc.org", "code": "2276-4", "display": "Ferritin"}]},
            "effectiveDateTime": "2026-05-05T09:00:00Z",
            "valueQuantity": {"value": value, "unit": "ng/mL", "code": "ng/mL",
                              "system": "http://unitsofmeasure.org"}}},
    ]});
    let bytes = serde_json::to_vec(&bundle)?;
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(carmen), &bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let new = NewDocument::upload(
        a.family.household_id,
        Some(carmen),
        &sha,
        "application/fhir+json",
        bytes.len() as i64,
    );
    let doc = create_document(&mut tx, &new).await?.id;
    let payload = json!({"document_id": doc, "profile_id": carmen, "filename": "synthetic"});
    let job = enqueue(&mut tx, "import.fhir_bundle", &payload, EnqueueOptions::default()).await?;
    tx.commit().await?;
    drain(&a.rt.job_context(), "core", 5, Some(&["import.fhir_bundle".into()])).await?;
    let (state, result): (String, Option<serde_json::Value>) =
        sqlx::query_as("select state, result from job where id = $1")
            .bind(job)
            .fetch_one(&a.rt.pool)
            .await?;
    let result = result.unwrap_or_default();
    let counts = (result["accepted"].as_i64(), result["queued"].as_i64());
    let (Some(accepted), Some(queued)) = counts else {
        anyhow::bail!("the import is {state}: {result}");
    };
    Ok((accepted, queued))
}

/// A changed resource from the same issuer that comes without its security label keeps it once accepted.
#[tokio::test]
async fn i618_a_replaced_fhir_resource_keeps_the_label() -> R {
    let a = app().await?;
    let label = json!({"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}]});
    assert_eq!(fhir_file(&a, 150, label).await?, (1, 0));
    let old: Uuid = sqlx::query_scalar("select id from observation where status = 'current'")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(fhir_file(&a, 160, json!({})).await?, (0, 1));
    let item: Uuid = sqlx::query_scalar("select id from review_item where payload->>'supersedes' = $1")
        .bind(old.to_string())
        .fetch_one(&a.rt.pool)
        .await?;
    // the row came from a FHIR file, and who accepts it must be able to open that file
    alex_on_carmen(&a, &[&SENSITIVE_READER[..], &["read:records"]].concat()).await?;
    let (status, body) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_still_sensitive(&a, old, "160").await
}

/// #651: a changed resource from the same issuer waits while the normalizer derives the stored result again. The
/// accept replaces the new version.
#[tokio::test]
async fn i651_an_update_from_the_source_replaces_a_result_that_was_derived_again() -> R {
    let a = app().await?;
    assert_eq!(fhir_file(&a, 150, json!({})).await?, (1, 0));
    let old: Uuid = sqlx::query_scalar("select id from observation where status = 'current'")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(fhir_file(&a, 160, json!({})).await?, (0, 1));
    let item: Uuid = sqlx::query_scalar("select id from review_item where payload->>'supersedes' = $1")
        .bind(old.to_string())
        .fetch_one(&a.rt.pool)
        .await?;
    // an older version of the app converted the value another way
    let mut tx = editing_stored(&a).await?;
    sqlx::query("update observation set value_canonical = 151 where id = $1")
        .bind(old)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut tx = a.rt.pool.begin().await?;
    let changed = ownhealth_normalize::rederive(&mut tx, Some(a.family.profile("carmen")), None).await?;
    tx.commit().await?;
    assert_eq!(changed, 1);
    let derived: Uuid = sqlx::query_scalar("select id from observation where supersedes = $1")
        .bind(old)
        .fetch_one(&a.rt.pool)
        .await?;
    // the row came from a FHIR file, and who accepts it must be able to open that file
    alex_on_carmen(&a, &[&LAB_READER[..], &["read:records"]].concat()).await?;
    let (status, body) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(current(&a).await?, [("160".to_string(), vec![])]);
    let replaced: Option<Uuid> =
        sqlx::query_scalar("select supersedes from observation where status = 'current' and printed_value = '160'")
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(replaced, Some(derived));
    Ok(())
}

/// The value of the newest version of `result`, and whether its card calls it corrected by a person.
async fn stored_now(a: &App, result: Uuid) -> anyhow::Result<(String, bool)> {
    let mut c = a.conn().await?;
    let now = ownhealth_core::review::stored_now(&mut c, result, true).await?;
    let now = now.expect("the result is stored");
    Ok((now.value.printed_value, now.corrected))
}

/// Accepts the one waiting update from the source, with `edits`.
async fn accept_update(a: &App, edits: serde_json::Value) -> R {
    let item: Uuid =
        sqlx::query_scalar("select id from review_item where status = 'open' and payload->>'supersedes' is not null")
            .fetch_one(&a.rt.pool)
            .await?;
    let (status, body) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({"edits": edits})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

/// A person corrects the current result by hand, with `fields` in place of what is stored.
async fn correct_by_hand(a: &App, fields: serde_json::Value) -> R {
    let id: Uuid = sqlx::query_scalar("select id from observation where status = 'current'")
        .fetch_one(&a.rt.pool)
        .await?;
    let mut c = a.conn().await?;
    let old = get_observation(&mut c, id).await?.expect("the result");
    drop(c);
    let mut body = json!({"name": old.printed_name, "value": old.printed_value, "unit": old.printed_unit,
        "date": "2026-05-05", "corrects": id, "reason": "synthetic"});
    if let (Some(body), serde_json::Value::Object(fields)) = (body.as_object_mut(), fields) {
        body.extend(fields);
    }
    let (status, answer) = a
        .post("alex", "/profiles/carmen/manual-observations", Some(body))
        .await?;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    Ok(())
}

/// A result is corrected only when a person changed its value. An accepted update from the source is what was read
/// from then on, also after a new derivation and after an earlier correction that it replaced.
#[tokio::test]
async fn an_accepted_update_from_the_source_is_no_correction() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &[&LAB_READER[..], &["read:records"]].concat()).await?;
    assert_eq!(fhir_file(&a, 150, json!({})).await?, (1, 0));
    let first: Uuid = sqlx::query_scalar("select id from observation where status = 'current'")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(stored_now(&a, first).await?, ("150".to_string(), false));

    assert_eq!(fhir_file(&a, 160, json!({})).await?, (0, 1));
    accept_update(&a, json!({})).await?;
    assert_eq!(stored_now(&a, first).await?, ("160".to_string(), false));

    // an older version of the app converted the value another way
    let mut tx = editing_stored(&a).await?;
    sqlx::query("update observation set value_canonical = 161 where status = 'current'")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut tx = a.rt.pool.begin().await?;
    let changed = ownhealth_normalize::rederive(&mut tx, Some(a.family.profile("carmen")), None).await?;
    tx.commit().await?;
    assert_eq!(changed, 1);
    assert_eq!(stored_now(&a, first).await?, ("160".to_string(), false));

    correct_by_hand(&a, json!({"value": "165"})).await?;
    assert_eq!(stored_now(&a, first).await?, ("165".to_string(), true));

    assert_eq!(fhir_file(&a, 170, json!({})).await?, (0, 1));
    accept_update(&a, json!({})).await?;
    assert_eq!(stored_now(&a, first).await?, ("170".to_string(), false));

    // the person who accepts it can change the value too
    assert_eq!(fhir_file(&a, 180, json!({})).await?, (0, 1));
    accept_update(&a, json!({"printed_value": "185", "value_num": "185"})).await?;
    assert_eq!(stored_now(&a, first).await?, ("185".to_string(), true));
    Ok(())
}

/// A result stored before `ref_basis` does not name the code its source sent. A correction of only its date writes
/// that code down, and that is no correction of the value.
#[tokio::test]
async fn a_corrected_date_of_an_old_result_is_no_corrected_value() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &LAB_READER).await?;
    assert_eq!(fhir_file(&a, 150, json!({})).await?, (1, 0));
    // the source printed another unit than its code
    let mut tx = editing_stored(&a).await?;
    let first: Uuid = sqlx::query_scalar(
        "update observation set ref_basis = null, printed_unit = 'ug/L' where status = 'current' returning id",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    correct_by_hand(&a, json!({"date": "2026-05-06"})).await?;
    let (day, code): (String, Option<String>) = sqlx::query_as(
        "select effective_date::text, ref_basis->>'carried_ucum' from observation where status = 'current'",
    )
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!((day.as_str(), code.as_deref()), ("2026-05-06", Some("ng/mL")));
    assert_eq!(stored_now(&a, first).await?, ("150".to_string(), false));

    correct_by_hand(&a, json!({"date": "2026-05-06", "value": "151"})).await?;
    assert_eq!(stored_now(&a, first).await?, ("151".to_string(), true));
    Ok(())
}

/// The data an agent of Alex's gets from the tool `name`.
async fn agent(a: &App, token: &str, name: &str, arguments: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    use tower::ServiceExt as _;
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments,
                   "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                             "io.modelcontextprotocol/clientCapabilities": {}}}});
    let req = http::Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("authorization", format!("Bearer {token}"))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", name)
        .body(axum::body::Body::from(body.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let body: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 24).await?)?;
    anyhow::ensure!(body["result"]["isError"] == json!(false), "{name}: {body}");
    Ok(body["result"]["structuredContent"]["data"].clone())
}

/// A correction an agent proposes keeps the label once a person approves it.
#[tokio::test]
async fn i618_an_approved_proposal_of_an_agent_keeps_the_label() -> R {
    let a = app().await?;
    let old = labelled(&a, json!({})).await?;
    let scopes = [&SENSITIVE_READER[..], &["write:propose"]].concat();
    alex_on_carmen(&a, &scopes).await?;
    let mut c = a.conn().await?;
    let token = ownhealth_auth::tokens::create_token(
        &mut c,
        &ownhealth_auth::tokens::TokenIn {
            user_id: a.family.user("alex"),
            label: "synthetic-proposer",
            profile_ids: vec![a.family.profile("carmen")],
            scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?
    .plaintext;
    drop(c);
    let wanted = json!({"profile": "carmen", "kind": "observation", "id": old});
    let listed = agent(&a, &token, "list_records", wanted).await?;
    let proposal = json!({
        "profile": "carmen", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
        "target": {"id": old, "version": listed["records"][0]["version"]},
        "reason": "Synthetic correction", "fields": {"value": "98"},
    });
    let queued = agent(&a, &token, "propose_change", proposal).await?;
    let item: Uuid = serde_json::from_value(queued["proposal_id"].clone())?;
    let (status, body) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_still_sensitive(&a, old, "98").await
}
