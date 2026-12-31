//! Connector pulls (connectors.md 6.2, "One bundle per pull"). Each pulled resource is looked up in
//! `source_item` by type, id, version and content, so a pull that comes again imports nothing, even
//! after a person dismissed what the first one queued, and a new version is imported once. Resource
//! types we do not project become one `fhir_unmapped_summary` item per pull and type, with their count.
//! A file import keeps one item per resource.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::routing::get;
use common::{Env, JSON, R, family, store_doc};
use ownhealth_core::Error;
use ownhealth_core::blobs::{BlobOwner, BlobStore, REMOVE_UPLOAD_JOB, sha256_of};
use ownhealth_core::connector_oauth::SourceHttp;
use ownhealth_core::dedup::record_pulled;
use ownhealth_core::demo::Family;
use ownhealth_core::documents::{DROP_MOVED_JOB, NewDocument, create_document};
use ownhealth_core::health_log::RECORD_KIND_SYSTEM;
use ownhealth_core::ingest::ImportSummary;
use ownhealth_core::jobs::{JobContext, drain};
use ownhealth_core::net::Egress;
use ownhealth_core::records::{list_records, retract_record};
use ownhealth_core::review::{self, ItemQuery, ReviewItem};
use ownhealth_core::sources::{NewSource, create_source};
use ownhealth_ingest_structured::fhir::{
    PullSummary, import_fhir, import_pull, import_pull_within, mark_imported, pull_key,
};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

const BASE: &str = "https://fhir.labnorte.example/r4";

fn patient() -> Value {
    json!({"resourceType": "Patient", "id": "alex-rivera", "meta": {"versionId": "1"},
           "name": [{"family": "Rivera", "given": ["Alex"]}], "birthDate": "1979-05-14"})
}

/// Hypertension, coded: auto-accepted.
fn htn(version: &str, onset: &str) -> Value {
    json!({"resourceType": "Condition", "id": "htn", "meta": {"versionId": version},
           "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
           "verificationStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
           "code": {"coding": [{"system": "http://snomed.info/sct", "code": "38341003", "display": "Hypertensive disorder"}]},
           "subject": {"reference": "Patient/alex-rivera"}, "onsetDateTime": onset})
}

/// A condition with text and no code: held in review.
fn back_pain() -> Value {
    json!({"resourceType": "Condition", "id": "lumbar", "meta": {"versionId": "1"},
           "code": {"text": "Dolor lumbar"}, "subject": {"reference": "Patient/alex-rivera"}, "recordedDate": "2026-02-03"})
}

/// A type with no table: stored, not projected. No versionId, so its JSON hash keys it.
fn care_plan() -> Value {
    json!({"resourceType": "CarePlan", "id": "cp-1", "status": "active", "intent": "plan",
           "subject": {"reference": "Patient/alex-rivera"}})
}

fn pregnancy() -> Value {
    json!({"resourceType": "EpisodeOfCare", "id": "preg-1", "meta": {"versionId": "1"},
           "status": "active",
           "type": [{"coding": [{"system": RECORD_KIND_SYSTEM, "code": "pregnancy_episode"}]}],
           "period": {"start": "2026-03"},
           "patient": {"reference": "Patient/alex-rivera"}})
}

fn eob(n: usize) -> Value {
    json!({"resourceType": "ExplanationOfBenefit", "id": format!("eob-{n:03}"), "meta": {"versionId": "1"},
           "status": "active", "use": "claim", "outcome": "complete",
           "type": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/claim-type", "code": "professional"}]},
           "patient": {"reference": "Patient/alex-rivera"}, "created": format!("2026-01-{:02}", n % 28 + 1),
           "insurer": {"display": "LabNorte Salud"}, "provider": {"display": "Clínica LabNorte"}})
}

fn coverage(n: usize) -> Value {
    json!({"resourceType": "Coverage", "id": format!("cov-{n}"), "meta": {"versionId": "1"}, "status": "active",
           "beneficiary": {"reference": "Patient/alex-rivera"}, "payor": [{"display": "LabNorte Salud"}]})
}

/// A searchset as a server answers it: the Patient first, every entry with its full URL. A new `page`
/// gives the same resources in another envelope (another Bundle.id and time), so other bytes.
fn searchset(page: &str, resources: Vec<Value>) -> Vec<u8> {
    let mut all = vec![patient()];
    all.extend(resources);
    let entries: Vec<Value> = all
        .into_iter()
        .map(|r| {
            let url = format!(
                "{BASE}/{}/{}",
                r["resourceType"].as_str().unwrap_or(""),
                r["id"].as_str().unwrap_or("")
            );
            json!({"fullUrl": url, "resource": r, "search": {"mode": "match"}})
        })
        .collect();
    serde_json::to_vec(&json!({"resourceType": "Bundle", "id": page, "type": "searchset",
        "total": entries.len(), "entry": entries}))
    .unwrap_or_default()
}

async fn smart_source(conn: &mut PgConnection, fam: &Family, slug: &str) -> anyhow::Result<Uuid> {
    Ok(create_source(
        conn,
        &NewSource {
            profile_id: Some(fam.profile(slug)),
            config: json!({"endpoints": {"issuer": BASE}}),
            ..NewSource::new(fam.household_id, "smart", "Hospital LabNorte")
        },
    )
    .await?)
}

/// What a poller does with one answer: the bytes become the profile's document first, then the import.
async fn store_pull(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    fam: &Family,
    source: Uuid,
    bytes: &[u8],
) -> anyhow::Result<Uuid> {
    let sha = blobs.put_bytes(ownhealth_core::blobs::BlobOwner::Profile(fam.profile("alex")), bytes)?;
    // The upload locks its profile, and `pull` then imports in the same transaction, where relatives
    // take the household's history head: take the head first, as the poller does.
    ownhealth_core::family::shared::lock_history(&mut *conn, fam.household_id).await?;
    let doc = create_document(
        conn,
        &NewDocument {
            filename: Some("Hospital LabNorte · pull.json"),
            channel: "smart",
            source_id: Some(source),
            ..NewDocument::upload(
                fam.household_id,
                Some(fam.profile("alex")),
                &sha,
                JSON,
                bytes.len() as i64,
            )
        },
    )
    .await?;
    Ok(doc.id)
}

async fn pull(
    conn: &mut PgConnection,
    blobs: &BlobStore,
    fam: &Family,
    source: Uuid,
    bytes: &[u8],
) -> anyhow::Result<(Uuid, PullSummary)> {
    let doc = store_pull(&mut *conn, blobs, fam, source, bytes).await?;
    Ok((doc, import_pull(conn, blobs, source, doc).await?))
}

async fn open_items(conn: &mut PgConnection, profile: Uuid) -> anyhow::Result<Vec<ReviewItem>> {
    let mut rows = review::list_items(
        conn,
        &ItemQuery {
            profile_ids: Some(vec![profile]),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
    )
    .await?;
    rows.retain(|r| r.profile_id == Some(profile));
    rows.sort_by_key(|r| {
        (
            r.kind.clone(),
            r.payload["resource_type"].as_str().unwrap_or_default().to_string(),
        )
    });
    Ok(rows)
}

async fn conditions(conn: &mut PgConnection, profile: Uuid) -> anyhow::Result<usize> {
    Ok(list_records(conn, "condition", profile, None, true).await?.len())
}

fn kinds(items: &[ReviewItem]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|i| {
            (
                i.kind.clone(),
                i.payload["resource_type"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn pair(kind: &str, rtype: &str) -> (String, String) {
    (kind.to_string(), rtype.to_string())
}

#[tokio::test]
async fn a_pull_that_comes_again_adds_nothing_after_a_person_dismissed_its_items() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let resources = || vec![htn("1", "2015-03"), back_pain(), care_plan(), eob(1), eob(2)];

    let (_, first) = pull(&mut tx, &env.blobs, &fam, source, &searchset("page-1", resources())).await?;
    assert_eq!((first.seen, first.new, first.duplicate, first.context), (6, 5, 0, 1));
    assert_eq!(first.summary.accepted, 1, "{first:?}");
    assert_eq!(conditions(&mut tx, p).await?, 1);
    let queued = open_items(&mut tx, p).await?;
    assert_eq!(
        kinds(&queued),
        [
            pair("fhir_unmapped", "Condition"),
            pair("fhir_unmapped_summary", "CarePlan"),
            pair("fhir_unmapped_summary", "ExplanationOfBenefit"),
        ]
    );
    for item in &queued {
        review::dismiss(&mut tx, item.id, fam.user("alex"), Some("seen")).await?;
    }

    // the same answer again (the same bytes), then the same resources in another envelope
    for page in ["page-1", "page-2"] {
        let (_, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset(page, resources())).await?;
        assert_eq!(
            (again.seen, again.new, again.duplicate, again.context),
            (6, 0, 5, 1),
            "{page}"
        );
        assert_eq!((again.summary.accepted, again.summary.queued), (0, 0), "{page}");
        assert!(
            open_items(&mut tx, p).await?.is_empty(),
            "{page}: the queue stays empty"
        );
        assert_eq!(conditions(&mut tx, p).await?, 1, "{page}");
    }
    let ledger: Vec<String> =
        sqlx::query_scalar("select external_id from source_item where source_id = $1 order by external_id")
            .bind(source)
            .fetch_all(&mut *tx)
            .await?;
    assert_eq!(ledger.len(), 5, "{ledger:?}");
    assert!(
        ledger.iter().any(|k| k.starts_with("Condition/htn@1!sha-")),
        "{ledger:?}"
    );
    assert!(
        ledger.contains(&"ExplanationOfBenefit/eob-001@1".to_string()),
        "{ledger:?}"
    );
    let plan = ledger
        .iter()
        .find(|k| k.starts_with("CarePlan/cp-1@sha-"))
        .expect("no versionId: keyed by its JSON");
    assert_eq!(plan.len(), "CarePlan/cp-1@sha-".len() + 16, "{plan}");
    Ok(())
}

/// Older importers stored these resources in one summary and wrote a raw receipt for each.
async fn replay_pregnancies(imported: bool, resources: Vec<Value>) -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let bytes = searchset("legacy-pregnancy", resources.clone());
    let doc = store_pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    if imported {
        let mut legacy = ImportSummary::new(doc.to_string());
        legacy.queued = 1;
        mark_imported(&mut tx, doc, &legacy, Some("matched")).await?;
    }
    let sha: String = sqlx::query_scalar("select encode(blob_sha256, 'hex') from document where id = $1")
        .bind(doc)
        .fetch_one(&mut *tx)
        .await?;
    for resource in &resources {
        ownhealth_core::dedup::record_pulled(&mut tx, source, &pull_key(resource), &sha, doc, profile).await?;
    }

    let n = resources.len() as i64;
    let first = import_pull(&mut tx, &env.blobs, source, doc).await?;
    assert_eq!((first.new, first.duplicate), (n, 0), "{first:?}");
    assert_eq!((first.summary.accepted, first.summary.queued), (n, 0), "{first:?}");

    // The receipt follows the resource across envelopes. Neither replay may insert another row.
    for page in ["legacy-pregnancy", "next-poll"] {
        let (_, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset(page, resources.clone())).await?;
        assert_eq!((again.new, again.duplicate), (0, n), "{again:?}");
        assert_eq!((again.summary.accepted, again.summary.queued), (0, 0), "{again:?}");
    }
    let ids: Vec<String> =
        sqlx::query_scalar("select fhir->>'id' from pregnancy_episode where profile_id = $1 order by fhir->>'id'")
            .bind(profile)
            .fetch_all(&mut *tx)
            .await?;
    let mut expected: Vec<_> = resources
        .iter()
        .map(|r| r["id"].as_str().expect("episode id"))
        .collect();
    expected.sort_unstable();
    assert_eq!(ids, expected);
    Ok(())
}

#[tokio::test]
async fn a_legacy_receipt_does_not_hide_the_new_pregnancy_projection() -> R {
    replay_pregnancies(true, vec![pregnancy()]).await
}

#[tokio::test]
async fn a_pregnancy_without_import_flag_is_projected() -> R {
    replay_pregnancies(false, vec![pregnancy()]).await
}

#[tokio::test]
async fn two_legacy_episodes_in_one_document_each_project_once() -> R {
    let mut earlier = pregnancy();
    earlier["id"] = json!("preg-2");
    earlier["period"] = json!({"start": "2023", "end": "2023-09-11"});
    earlier["status"] = json!("finished");
    replay_pregnancies(true, vec![pregnancy(), earlier]).await
}

#[tokio::test]
async fn a_changed_pregnancy_version_is_reviewed_once_even_after_dismissal() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let profile = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (_, first) = pull(&mut tx, &env.blobs, &fam, source, &searchset("v1", vec![pregnancy()])).await?;
    assert_eq!(first.summary.accepted, 1, "{first:?}");
    let mut changed = pregnancy();
    changed["meta"]["versionId"] = json!("2");
    changed["period"]["start"] = json!("2026-03-12");
    let (_, next) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("v2", vec![changed.clone()]),
    )
    .await?;
    assert_eq!((next.new, next.summary.queued), (1, 1), "{next:?}");
    let items = open_items(&mut tx, profile).await?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].payload["record_kind"], "pregnancy_episode");
    review::dismiss(&mut tx, items[0].id, fam.user("alex"), Some("seen")).await?;
    let (_, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset("again", vec![changed])).await?;
    assert_eq!((again.new, again.duplicate), (0, 1), "{again:?}");
    assert!(open_items(&mut tx, profile).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn an_episode_with_an_unrecognized_coding_system_is_only_stored_for_review() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let mut episode = pregnancy();
    episode["type"][0]["coding"][0]["system"] = json!("urn:ownhealth:record-kind");
    let (_, got) = pull(&mut tx, &env.blobs, &fam, source, &searchset("unknown", vec![episode])).await?;
    assert_eq!(
        (got.new, got.summary.accepted, got.summary.queued),
        (1, 0, 1),
        "{got:?}"
    );
    let items = open_items(&mut tx, fam.profile("alex")).await?;
    assert_eq!(kinds(&items), [pair("fhir_unmapped_summary", "EpisodeOfCare")]);
    Ok(())
}

#[tokio::test]
async fn three_hundred_claims_are_one_summary_item_with_their_count() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let mut resources: Vec<Value> = (1..=300).map(eob).collect();
    resources.extend([coverage(1), coverage(2)]);

    let (doc, got) = pull(&mut tx, &env.blobs, &fam, source, &searchset("claims", resources)).await?;
    // every entry is counted: served equals counted, so nothing is dropped in silence
    assert_eq!((got.seen, got.new, got.duplicate, got.context), (303, 302, 0, 1));
    let counted: BTreeMap<String, i64> = [("Coverage", 2), ("ExplanationOfBenefit", 300), ("Patient", 1)]
        .map(|(k, v)| (k.to_string(), v))
        .into();
    assert_eq!(got.counted, counted);
    assert_eq!((got.summary.accepted, got.summary.queued), (0, 2));
    assert_eq!(got.summary.reasons.get("unmapped"), Some(&302));

    let items = open_items(&mut tx, p).await?;
    assert_eq!(
        kinds(&items),
        [
            pair("fhir_unmapped_summary", "Coverage"),
            pair("fhir_unmapped_summary", "ExplanationOfBenefit")
        ]
    );
    let claims = &items[1];
    assert_eq!(claims.payload["count"], 300, "{}", claims.payload);
    assert_eq!(claims.payload["notes"], json!({"stored, not projected": 300}));
    assert_eq!(claims.document_id, Some(doc), "the item links to the stored bundle");
    assert_eq!(claims.reasons, ["unmapped"]);
    assert_eq!(
        claims.payload["source"],
        json!({"id": source.to_string(), "kind": "smart", "label": "Hospital LabNorte"})
    );
    let refs = claims.payload["import_refs"].as_array().cloned().unwrap_or_default();
    assert_eq!(refs.len(), 20, "a sample of the ids; the bundle holds them all");
    assert_eq!(refs[0], "claims/ExplanationOfBenefit/eob-001");
    assert!(
        claims.payload.get("resource").is_none(),
        "the resources stay in the bundle"
    );
    assert_eq!(items[0].payload["count"], 2);
    // review accepts no summary: it is information, dismissed once read
    let e = review::accept(&mut tx, claims.id, fam.user("alex"), None).await.err();
    assert!(matches!(e, Some(Error::Review(_))), "{e:?}");
    Ok(())
}

#[tokio::test]
async fn a_new_version_is_imported_once() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;

    let (_, v1) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![htn("1", "2015-03")]),
    )
    .await?;
    assert_eq!((v1.new, v1.summary.accepted), (1, 1));
    // version 2 changed the onset: one conflict item that names the version it would replace
    let (_, v2) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![htn("2", "2014-11")]),
    )
    .await?;
    assert_eq!((v2.new, v2.duplicate, v2.summary.queued), (1, 0, 1), "{v2:?}");
    let items = open_items(&mut tx, p).await?;
    assert_eq!(kinds(&items), [pair("fhir_unmapped", "Condition")]);
    assert!(
        items[0].reasons.contains(&"conflict".to_string()),
        "{:?}",
        items[0].reasons
    );
    review::dismiss(&mut tx, items[0].id, fam.user("alex"), Some("keep mine")).await?;
    // version 2 again: already pulled, so nothing comes back
    let (_, again) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("c", vec![htn("2", "2014-11")]),
    )
    .await?;
    assert_eq!(
        (again.new, again.duplicate, again.summary.queued),
        (0, 1, 0),
        "{again:?}"
    );
    assert!(open_items(&mut tx, p).await?.is_empty());
    assert_eq!(conditions(&mut tx, p).await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_retracted_pull_imports_again_when_it_comes_back() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let bytes = searchset("a", vec![htn("1", "2015-03"), care_plan()]);

    let (doc, _) = pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    // what the retract route does
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut tx, doc, "document retracted: test")
        .await?;
    for item in open_items(&mut tx, p).await? {
        review::dismiss(&mut tx, item.id, fam.user("alex"), Some("document retracted")).await?;
    }
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    assert_eq!(conditions(&mut tx, p).await?, 0);

    // the same bytes bring the document back, and its resources with it
    let (again_doc, again) = pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    assert_eq!(again_doc, doc);
    assert_eq!(
        (again.new, again.duplicate, again.summary.accepted, again.summary.queued),
        (2, 0, 1, 1)
    );
    assert_eq!(conditions(&mut tx, p).await?, 1);
    // and a later pull of them is a duplicate again
    let (_, later) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![htn("1", "2015-03"), care_plan()]),
    )
    .await?;
    assert_eq!((later.new, later.duplicate), (0, 2));
    Ok(())
}

#[tokio::test]
async fn a_pull_must_be_stored_on_the_profile_of_its_connection() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let sams = smart_source(&mut tx, &fam, "sam").await?;
    let alexs = smart_source(&mut tx, &fam, "alex").await?;
    let doc = store_pull(&mut tx, &env.blobs, &fam, alexs, &searchset("a", vec![care_plan()])).await?;
    let e = import_pull(&mut tx, &env.blobs, sams, doc).await.err();
    assert!(matches!(e, Some(Error::Invalid(_))), "{e:?}");
    Ok(())
}

#[tokio::test]
async fn a_file_import_still_queues_one_item_per_resource() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let bytes = searchset("file", vec![eob(1), eob(2), eob(3)]);
    let doc = store_doc(&mut tx, &env.blobs, &fam, "alex", &bytes, "claims.json", JSON).await?;
    let s = import_fhir(&mut tx, &env.blobs, doc).await?;
    assert_eq!(s.queued, 3);
    assert_eq!(
        kinds(&open_items(&mut tx, p).await?),
        vec![pair("fhir_unmapped", "ExplanationOfBenefit"); 3]
    );
    let ledger: i64 = sqlx::query_scalar("select count(*) from source_item")
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(ledger, 0, "a file has no source ledger");
    Ok(())
}

/// A FHIR server on loopback that answers one search with `bytes` and counts the requests.
async fn fake_server(bytes: Vec<u8>) -> anyhow::Result<(String, Arc<AtomicUsize>)> {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let app = Router::new().route(
        "/r4/ExplanationOfBenefit",
        get(move || {
            let bytes = bytes.clone();
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                ([("content-type", "application/fhir+json")], bytes)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let at = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await.ok() });
    Ok((format!("127.0.0.1:{}", at.port()), hits))
}

#[tokio::test]
async fn a_real_pull_twice_over_http_imports_once() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let mut resources: Vec<Value> = (1..=12).map(eob).collect();
    resources.extend([htn("1", "2015-03"), back_pain()]);
    let (host, hits) = fake_server(searchset("live", resources)).await?;
    // the client a poller builds: only the declared host, through the egress guard (loopback allowed here)
    let http = SourceHttp::new(
        vec![host.clone()],
        Egress {
            allow_private: true,
            https_only: false,
            max_bytes: 8 * 1024 * 1024,
            ..Egress::connector()
        },
    );
    let url = format!("http://{host}/r4/ExplanationOfBenefit?patient=alex-rivera");
    let mut runs = Vec::new();
    for _ in 0..2 {
        let answer = http.get(&url, &[("accept", "application/fhir+json")]).await?;
        assert_eq!(answer.status, 200);
        runs.push(pull(&mut tx, &env.blobs, &fam, source, &answer.body).await?.1);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!((runs[0].seen, runs[0].new, runs[0].duplicate), (15, 14, 0));
    assert_eq!(
        (runs[0].summary.accepted, runs[0].summary.queued),
        (1, 2),
        "{:?}",
        runs[0]
    );
    assert_eq!((runs[1].seen, runs[1].new, runs[1].duplicate), (15, 0, 14));
    assert_eq!(
        kinds(&open_items(&mut tx, p).await?),
        [
            pair("fhir_unmapped", "Condition"),
            pair("fhir_unmapped_summary", "ExplanationOfBenefit")
        ]
    );
    Ok(())
}

/// Issue 694: the server corrects a record and keeps its versionId. The correction is imported once, and a record that
/// the server only stamped again stays a duplicate.
#[tokio::test]
async fn i694_a_change_under_the_same_version_is_imported_once() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let first = htn("1", "2015-03");
    let mut stamped = first.clone();
    stamped["meta"]["lastUpdated"] = json!("2026-02-01T00:00:00Z");
    stamped["meta"]["source"] = json!("#reload");
    let corrected = htn("1", "2014-11");
    for (page, resource, new, accepted, queued) in [
        ("a", &first, 1, 1, 0),
        ("b", &stamped, 0, 0, 0),
        ("c", &corrected, 1, 0, 1),
    ] {
        let (_, got) = pull(
            &mut tx,
            &env.blobs,
            &fam,
            source,
            &searchset(page, vec![resource.clone()]),
        )
        .await?;
        assert_eq!(
            (got.new, got.duplicate, got.summary.accepted, got.summary.queued),
            (new, 1 - new, accepted, queued),
            "pull {page}: {got:?}"
        );
    }
    // it waits as a change of the stored one
    let held = open_items(&mut tx, p).await?;
    assert_eq!(kinds(&held), [pair("fhir_unmapped", "Condition")]);
    assert!(held[0].reasons.iter().any(|r| r == "conflict"), "{:?}", held[0].reasons);
    review::dismiss(&mut tx, held[0].id, fam.user("alex"), Some("keep mine")).await?;
    let (_, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset("d", vec![corrected])).await?;
    assert_eq!((again.new, again.duplicate), (0, 1), "{again:?}");
    assert!(open_items(&mut tx, p).await?.is_empty());
    assert_eq!(conditions(&mut tx, p).await?, 1);
    Ok(())
}

/// The keys that a source's ledger holds, sorted.
async fn ledger_keys(conn: &mut PgConnection, source: Uuid) -> anyhow::Result<Vec<String>> {
    let mut keys: Vec<String> = sqlx::query_scalar("select external_id from source_item where source_id = $1")
        .bind(source)
        .fetch_all(conn)
        .await?;
    keys.sort_unstable();
    Ok(keys)
}

/// The ledger as versions before issue 694 wrote it: a key with a versionId says nothing of the content.
async fn as_before_the_update(conn: &mut PgConnection, source: Uuid) -> R {
    sqlx::query(
        "update source_item set external_id = regexp_replace(external_id, '!sha-[0-9a-f]{16}', '') where source_id = $1",
    )
    .bind(source)
    .execute(conn)
    .await?;
    Ok(())
}

/// Issue 694: what came in before the update does not come in again: a fact, a dismissed item, a type with no table, a
/// panel, a medicine named by reference and a pregnancy. Each key then names the content, as a new one does.
#[tokio::test]
async fn i694_a_record_from_before_the_update_does_not_come_in_twice() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let resources = || {
        vec![
            htn("1", "2015-03"),
            back_pain(),
            eob(1),
            bp("1"),
            prescription(),
            medicine(),
            pregnancy(),
        ]
    };
    let (_, first) = pull(&mut tx, &env.blobs, &fam, source, &searchset("a", resources())).await?;
    assert_eq!((first.new, first.duplicate, first.context), (6, 0, 2), "{first:?}");
    for item in open_items(&mut tx, p).await? {
        review::dismiss(&mut tx, item.id, fam.user("alex"), Some("seen")).await?;
    }
    let keys = ledger_keys(&mut tx, source).await?;
    as_before_the_update(&mut tx, source).await?;
    let old = ledger_keys(&mut tx, source).await?;
    assert!(old.contains(&"Condition/htn@1".to_string()), "{old:?}");
    assert!(
        old.contains(&"EpisodeOfCare/preg-1@1#projection".to_string()),
        "{old:?}"
    );
    assert!(old.iter().all(|key| !key.contains('!')), "{old:?}");

    for page in ["b", "c"] {
        let (_, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset(page, resources())).await?;
        assert_eq!((again.new, again.duplicate), (0, 6), "pull {page}: {again:?}");
        assert_eq!((again.summary.accepted, again.summary.queued), (0, 0), "pull {page}");
        assert!(open_items(&mut tx, p).await?.is_empty(), "pull {page}");
        assert_eq!(ledger_keys(&mut tx, source).await?, keys, "pull {page}");
    }
    Ok(())
}

/// Issue 694: a correction that the old key hid comes in with the first pull after the update. The pull that brought
/// the record is still stored, and shows that its content was another one.
#[tokio::test]
async fn i694_a_change_that_an_old_key_hid_comes_in_after_the_update() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let before = || vec![htn("1", "2015-03"), bp("1")];
    pull(&mut tx, &env.blobs, &fam, source, &searchset("a", before())).await?;
    for item in open_items(&mut tx, p).await? {
        review::dismiss(&mut tx, item.id, fam.user("alex"), Some("seen")).await?;
    }
    as_before_the_update(&mut tx, source).await?;

    let now = || vec![htn("1", "2014-11"), bp("1")];
    let (_, after) = pull(&mut tx, &env.blobs, &fam, source, &searchset("b", now())).await?;
    assert_eq!(
        (after.new, after.duplicate, after.summary.queued),
        (1, 1, 1),
        "{after:?}"
    );
    assert_eq!(
        kinds(&open_items(&mut tx, p).await?),
        [pair("fhir_unmapped", "Condition")]
    );
    let (_, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset("c", now())).await?;
    assert_eq!((again.new, again.duplicate), (0, 2), "{again:?}");
    Ok(())
}

/// Issue 694: when the file of the earlier pull cannot be read, nothing tells whether the record changed. The old key
/// counts as it did, and stays as it is.
#[tokio::test]
async fn i694_an_old_key_counts_when_its_pull_cannot_be_read() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let bytes = searchset("a", vec![htn("1", "2015-03")]);
    pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    as_before_the_update(&mut tx, source).await?;
    let owner = BlobOwner::Profile(fam.profile("alex"));
    assert!(env.blobs.delete(owner, &sha256_of(&bytes))?);

    let (_, got) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![htn("1", "2014-11")]),
    )
    .await?;
    assert_eq!((got.new, got.duplicate, got.summary.queued), (0, 1, 0), "{got:?}");
    assert_eq!(ledger_keys(&mut tx, source).await?, ["Condition/htn@1"]);
    Ok(())
}

/// Issue 694: one run reads a limited number of bytes of earlier pulls. An old key that it does not reach counts as it
/// did, and the next run reads on: each of three pulls that brought one record is read in a run of its own.
#[tokio::test]
async fn i694_a_run_reads_a_limited_part_of_the_earlier_pulls() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let resources = [htn("1", "2015-03"), back_pain(), bp("1")];
    for (page, resource) in ["a", "b", "c"].into_iter().zip(&resources) {
        let (_, got) = pull(
            &mut tx,
            &env.blobs,
            &fam,
            source,
            &searchset(page, vec![resource.clone()]),
        )
        .await?;
        assert_eq!(got.new, 1, "pull {page}: {got:?}");
    }
    let keys = ledger_keys(&mut tx, source).await?;
    as_before_the_update(&mut tx, source).await?;

    // the panel has a key for each of its two parts, and one file for both
    for (page, renamed) in [("d", 1), ("e", 2), ("f", 4)] {
        let doc = store_pull(&mut tx, &env.blobs, &fam, source, &searchset(page, resources.to_vec())).await?;
        let got = import_pull_within(&mut tx, &env.blobs, source, doc, 1).await?;
        assert_eq!((got.new, got.duplicate), (0, 3), "pull {page}: {got:?}");
        let now = ledger_keys(&mut tx, source).await?;
        let with_content = now.iter().filter(|key| key.contains('!')).count();
        assert_eq!(with_content, renamed, "pull {page}: {now:?}");
    }
    assert_eq!(ledger_keys(&mut tx, source).await?, keys);
    Ok(())
}

/// Issue 694: a record that changes at every answer does not keep the run at its old file. The old key gets the content
/// that its file shows, so the next run reads the file behind it and finds the correction there.
#[tokio::test]
async fn i694_a_record_that_always_changes_does_not_hold_up_the_earlier_pulls() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    for (page, resource) in [("a", htn("1", "2015-03")), ("b", back_pain())] {
        pull(&mut tx, &env.blobs, &fam, source, &searchset(page, vec![resource])).await?;
    }
    let keys = ledger_keys(&mut tx, source).await?;
    as_before_the_update(&mut tx, source).await?;

    let mut corrected = back_pain();
    corrected["recordedDate"] = json!("2026-02-10");
    let mut runs = vec![];
    for (page, onset) in [("c", "2014-11"), ("d", "2014-12")] {
        for item in open_items(&mut tx, p).await? {
            review::dismiss(&mut tx, item.id, fam.user("alex"), Some("seen")).await?;
        }
        let bytes = searchset(page, vec![htn("1", onset), corrected.clone()]);
        let doc = store_pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
        let got = import_pull_within(&mut tx, &env.blobs, source, doc, 1).await?;
        runs.push((got.new, got.duplicate, got.summary.queued));
    }
    // the first run reads the file of the hypertension, the second one the file of the back pain
    assert_eq!(runs, [(1, 1, 1), (2, 0, 2)], "(new, duplicate, queued) of each run");
    let refs: Vec<Value> = open_items(&mut tx, p)
        .await?
        .into_iter()
        .map(|item| item.payload["src"]["import_ref"].clone())
        .collect();
    assert!(refs.contains(&json!("d/Condition/lumbar")), "{refs:?}");
    // each old key names the content of its own file
    let now = ledger_keys(&mut tx, source).await?;
    assert!(keys.iter().all(|key| now.contains(key)), "{keys:?} in {now:?}");
    assert!(now.iter().all(|key| key.contains('!')), "{now:?}");
    Ok(())
}

/// Issue 694: the app shows nothing of a type with no table, so a change of its content under the same versionId brings
/// nothing to review. A server can put a link that expires into each answer.
#[tokio::test]
async fn i694_a_type_with_no_table_is_known_by_its_version_alone() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let letter = |link: &str| {
        json!({"resourceType": "DocumentReference", "id": "letter-1", "meta": {"versionId": "1"}, "status": "current",
               "subject": {"reference": "Patient/alex-rivera"},
               "content": [{"attachment": {"contentType": "application/pdf",
                                           "url": format!("https://files.labnorte.example/letter-1?until={link}")}}]})
    };
    let (_, first) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![letter("monday")]),
    )
    .await?;
    assert_eq!((first.new, first.summary.queued), (1, 1), "{first:?}");
    let held = open_items(&mut tx, p).await?;
    assert_eq!(kinds(&held), [pair("fhir_unmapped_summary", "DocumentReference")]);
    review::dismiss(&mut tx, held[0].id, fam.user("alex"), Some("seen")).await?;

    let (_, again) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![letter("tuesday")]),
    )
    .await?;
    assert_eq!(
        (again.new, again.duplicate, again.summary.queued),
        (0, 1, 0),
        "{again:?}"
    );
    assert!(open_items(&mut tx, p).await?.is_empty());
    assert_eq!(ledger_keys(&mut tx, source).await?, ["DocumentReference/letter-1@1"]);
    Ok(())
}

/// Issue 694: a second correction under the same versionId is asked after a no to the first one, and names the stored
/// version. Neither of the two is asked again.
#[tokio::test]
async fn i694_a_second_change_is_asked_after_a_no_to_the_first() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![htn("1", "2015-03")]),
    )
    .await?;
    let stored: Uuid = sqlx::query_scalar("select id from condition where profile_id = $1")
        .bind(p)
        .fetch_one(&mut *tx)
        .await?;
    for (page, onset) in [("b", "2014-11"), ("c", "2014-08")] {
        let (_, got) = pull(
            &mut tx,
            &env.blobs,
            &fam,
            source,
            &searchset(page, vec![htn("1", onset)]),
        )
        .await?;
        assert_eq!(
            (got.new, got.duplicate, got.summary.queued),
            (1, 0, 1),
            "change {page}: {got:?}"
        );
        let held = open_items(&mut tx, p).await?;
        assert_eq!(kinds(&held), [pair("fhir_unmapped", "Condition")], "change {page}");
        assert!(
            held[0].reasons.iter().any(|r| r == "conflict"),
            "change {page}: {:?}",
            held[0].reasons
        );
        assert_eq!(
            held[0].payload["supersedes"],
            json!(stored.to_string()),
            "change {page}"
        );
        assert_eq!(
            held[0].payload["record"]["fhir"]["onsetDateTime"], onset,
            "change {page}"
        );
        review::dismiss(&mut tx, held[0].id, fam.user("alex"), Some("keep mine")).await?;
    }
    for (page, onset) in [("d", "2014-08"), ("e", "2014-11")] {
        let (_, got) = pull(
            &mut tx,
            &env.blobs,
            &fam,
            source,
            &searchset(page, vec![htn("1", onset)]),
        )
        .await?;
        assert_eq!(
            (got.new, got.duplicate, got.summary.queued),
            (0, 1, 0),
            "again {page}: {got:?}"
        );
    }
    assert!(open_items(&mut tx, p).await?.is_empty());
    assert_eq!(conditions(&mut tx, p).await?, 1);
    Ok(())
}

const LABEL: &str = "mental_health";

/// A stored version: its kind, its id, the version before it and its sensitive labels.
type Stored = (String, Uuid, Option<Uuid>, Vec<String>);

/// The conditions and medicines that a reader of the profile sees.
async fn on_file(conn: &mut PgConnection, profile: Uuid) -> anyhow::Result<Vec<Stored>> {
    Ok(sqlx::query_as(
        "select 'condition'::text as kind, id, supersedes, sensitivity from condition \
         where profile_id = $1 and status in ('current', 'provisional') \
         union all select 'medication'::text, id, supersedes, sensitivity from medication_statement \
         where profile_id = $1 and status in ('current', 'provisional') order by kind",
    )
    .bind(profile)
    .fetch_all(conn)
    .await?)
}

/// Approve the change that waits for each of `earlier`, the medicine with `decision`: kind and id of the new versions.
async fn approve_changes(
    conn: &mut PgConnection,
    fam: &Family,
    earlier: &[Stored],
    decision: Option<&Value>,
) -> anyhow::Result<Vec<(String, Uuid)>> {
    let items = open_items(&mut *conn, fam.profile("alex")).await?;
    assert_eq!(items.len(), earlier.len(), "one change for each");
    let mut stored = vec![];
    for (item, (kind, id, ..)) in items.iter().zip(earlier) {
        assert_eq!(item.payload["record_kind"], json!(kind));
        assert_eq!(item.payload["supersedes"], json!(id.to_string()), "{kind}");
        let edits = decision.filter(|_| kind == "medication");
        let ids = review::accept(&mut *conn, item.id, fam.user("alex"), edits)
            .await
            .expect("the approval of a change");
        assert_eq!(ids.len(), 1, "{kind}");
        stored.push((kind.clone(), ids[0]));
    }
    Ok(stored)
}

/// A server corrects a condition and a medicine twice under the same versionId, and the person approves both times. The
/// second correction comes after the first one, which has a label and, for the medicine, a decision. `withdrawn`: the
/// person withdrew the first one, and its file is on another profile since.
async fn corrected_twice_and_approved(withdrawn: bool) -> R {
    type Decision = (Option<String>, Option<String>, Option<String>);
    let env = Env::new().await?;
    ownhealth_auth::household::register();
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let sent = |onset: &str, written: &str| {
        let mut order = prescription();
        order["authoredOn"] = json!(written);
        vec![htn("1", onset), order, medicine()]
    };
    let bytes = searchset("a", sent("2015-03", "2026-01-10"));
    let (_, got) = pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    assert_eq!((got.new, got.summary.accepted), (2, 2), "{got:?}");
    let imported = on_file(&mut tx, p).await?;

    let bytes = searchset("b", sent("2014-11", "2026-01-11"));
    let (file, got) = pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    assert_eq!((got.new, got.summary.queued), (2, 2), "first correction: {got:?}");
    let stopped = json!({"decision": "stop", "decision_reason": "synthetic side effect", "decision_on": "2026-03-02"});
    approve_changes(&mut tx, &fam, &imported, Some(&stopped)).await?;
    // a stored version is never changed otherwise: a trigger refuses it
    sqlx::raw_sql("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    for label in [
        "update condition set sensitivity = array[$2] where profile_id = $1 and status = 'current'",
        "update medication_statement set sensitivity = array[$2] where profile_id = $1 and status = 'current'",
    ] {
        sqlx::query(label).bind(p).bind(LABEL).execute(&mut *tx).await?;
    }
    sqlx::raw_sql("set local session_replication_role = origin")
        .execute(&mut *tx)
        .await?;
    let first = on_file(&mut tx, p).await?;
    if withdrawn {
        for (kind, id, ..) in &first {
            retract_record(&mut tx, kind, *id, "entered by mistake").await?;
        }
        assert!(on_file(&mut tx, p).await?.is_empty(), "both are withdrawn");
        // the move locks both profiles before the file, so it has a transaction of its own, as in the app
        tx.commit().await?;
        let mut moving = env.tx().await?;
        let (lucia, user) = (fam.profile("lucia"), fam.user("alex"));
        ownhealth_ingest_pdf::assign_document_as_system(&mut moving, &env.blobs, file, lucia, user, None).await?;
        moving.commit().await?;
        tx = env.tx().await?;
        let on: Option<Uuid> = sqlx::query_scalar("select profile_id from document where id = $1")
            .bind(file)
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(on, Some(lucia), "the file moved");
    }

    let bytes = searchset("c", sent("2014-08", "2026-01-12"));
    let (_, got) = pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    assert_eq!((got.new, got.summary.queued), (2, 2), "second correction: {got:?}");
    let second = approve_changes(&mut tx, &fam, &first, None).await?;
    let expected: Vec<Stored> = second
        .iter()
        .zip(&first)
        .map(|((kind, id), (_, before, ..))| (kind.clone(), *id, Some(*before), vec![LABEL.to_string()]))
        .collect();
    assert_eq!(on_file(&mut tx, p).await?, expected, "the approved versions");
    let dates: (Option<String>, Option<String>) = sqlx::query_as(
        "select (select onset::text from condition where id = $1), \
         (select started::text from medication_statement where id = $2)",
    )
    .bind(second[0].1)
    .bind(second[1].1)
    .fetch_one(&mut *tx)
    .await?;
    let [onset, started] = ["2014-08-01", "2026-01-12"].map(|day| Some(day.to_string()));
    assert_eq!(dates, (onset, started), "the corrected dates");
    let decision: Decision =
        sqlx::query_as("select decision, decision_reason, decision_on::text from medication_statement where id = $1")
            .bind(second[1].1)
            .fetch_one(&mut *tx)
            .await?;
    let [code, reason, day] = ["stop", "synthetic side effect", "2026-03-02"].map(|text| Some(text.to_string()));
    assert_eq!(decision, (code, reason, day), "the decision on the medicine");

    let bytes = searchset("d", sent("2014-08", "2026-01-12"));
    let (_, got) = pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    assert_eq!(
        (got.new, got.duplicate, got.summary.queued),
        (0, 2, 0),
        "again: {got:?}"
    );
    Ok(())
}

/// Issue 694: an approved correction under the same versionId comes after the stored version, keeps its labels, and a
/// medicine keeps the decision that the person recorded.
#[tokio::test]
async fn i694_an_approved_change_keeps_the_labels_and_the_decision() -> R {
    corrected_twice_and_approved(false).await
}

/// Issue 694: the same when the person withdrew the stored version and its file moved to another profile.
#[tokio::test]
async fn i694_an_approved_change_comes_after_the_withdrawn_one_whose_file_moved() -> R {
    corrected_twice_and_approved(true).await
}

/// Issue 694: an old key can have more behind the version: the medicine that an order names, or a part of a panel. A
/// change that such a key hid comes in with the first pull after the update too.
#[tokio::test]
async fn i694_a_change_that_an_old_key_of_an_order_or_a_panel_hid_comes_in() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let before = searchset("a", vec![prescription(), medicine(), bp("1")]);
    let (_, first) = pull(&mut tx, &env.blobs, &fam, source, &before).await?;
    assert_eq!(
        (first.new, first.summary.accepted, first.summary.queued),
        (2, 1, 2),
        "{first:?}"
    );
    for item in open_items(&mut tx, p).await? {
        review::dismiss(&mut tx, item.id, fam.user("alex"), Some("seen")).await?;
    }
    as_before_the_update(&mut tx, source).await?;
    let old = ledger_keys(&mut tx, source).await?;
    assert!(old.len() == 3 && old.iter().all(|key| !key.contains('!')), "{old:?}");

    // the order names the same medicine, and only one part of the panel has another value
    let (mut order, mut panel) = (prescription(), bp("1"));
    order["authoredOn"] = json!("2026-01-11");
    panel["component"][1]["valueQuantity"]["value"] = json!(84);
    let now = || vec![order.clone(), medicine(), panel.clone()];
    let (_, after) = pull(&mut tx, &env.blobs, &fam, source, &searchset("b", now())).await?;
    assert_eq!(
        (after.new, after.duplicate, after.summary.queued),
        (2, 0, 3),
        "{after:?}"
    );
    let changed: Vec<String> = open_items(&mut tx, p)
        .await?
        .iter()
        .filter_map(|item| item.payload["src"]["import_ref"].as_str().map(str::to_string))
        .collect();
    for part in ["b/MedicationRequest/rx-1", "b/Observation/bp-1#component1"] {
        assert!(
            changed.iter().any(|reference| reference == part),
            "{part} in {changed:?}"
        );
    }
    let keys = ledger_keys(&mut tx, source).await?;
    assert!(keys.len() == 6 && keys.iter().all(|key| key.contains('!')), "{keys:?}");
    let (_, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset("c", now())).await?;
    assert_eq!(
        (again.new, again.duplicate, again.summary.queued),
        (0, 2, 0),
        "{again:?}"
    );
    Ok(())
}

/// Issue 694: a type with no table whose server sends no versionId is known by its content, as before: a changed one is
/// one more item to read, and its key names the content once.
#[tokio::test]
async fn i694_a_type_with_no_table_and_no_version_is_known_by_its_content() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let mut done = care_plan();
    done["status"] = json!("completed");
    for (page, plan, new) in [
        ("a", care_plan(), 1),
        ("b", care_plan(), 0),
        ("c", done.clone(), 1),
        ("d", done, 0),
    ] {
        let (_, got) = pull(&mut tx, &env.blobs, &fam, source, &searchset(page, vec![plan])).await?;
        assert_eq!(
            (got.new, got.duplicate, got.summary.queued),
            (new, 1 - new, new),
            "pull {page}: {got:?}"
        );
        for item in open_items(&mut tx, p).await? {
            review::dismiss(&mut tx, item.id, fam.user("alex"), Some("seen")).await?;
        }
    }
    let keys = ledger_keys(&mut tx, source).await?;
    let one = "CarePlan/cp-1@sha-".len() + 16;
    assert!(keys.len() == 2 && keys.iter().all(|key| key.len() == one), "{keys:?}");
    Ok(())
}

/// Issue 694: a pull that fails after it gave an old key its content leaves the old key, so the next pull still finds
/// the change.
#[tokio::test]
async fn i694_a_pull_that_fails_leaves_the_old_key() -> R {
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut c, &fam, "alex").await?;
    pull(
        &mut c,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![htn("1", "2015-03")]),
    )
    .await?;
    as_before_the_update(&mut c, source).await?;
    // the summary of the claims is written at the end of the pull, after the key of the condition
    sqlx::raw_sql(
        "create function fail_summary() returns trigger language plpgsql as $$ begin \
         if new.kind = 'fhir_unmapped_summary' then raise exception 'summary refused'; end if; return new; end $$; \
         create trigger fail_summary before insert on review_item for each row execute function fail_summary();",
    )
    .execute(&mut *c)
    .await?;
    let now = || vec![htn("1", "2014-11"), eob(1)];
    let failed = pull(&mut c, &env.blobs, &fam, source, &searchset("b", now())).await;
    let failed = format!("{:#}", failed.expect_err("a pull that cannot write the summary"));
    assert!(failed.contains("summary refused"), "{failed}");
    sqlx::raw_sql("drop trigger fail_summary on review_item; drop function fail_summary();")
        .execute(&mut *c)
        .await?;
    assert_eq!(
        ledger_keys(&mut c, source).await?,
        ["Condition/htn@1"],
        "after the failure"
    );
    assert!(
        open_items(&mut c, p).await?.is_empty(),
        "nothing of the failed pull stays"
    );

    let (_, got) = pull(&mut c, &env.blobs, &fam, source, &searchset("c", now())).await?;
    assert_eq!((got.new, got.duplicate, got.summary.queued), (2, 0, 2), "{got:?}");
    let keys = ledger_keys(&mut c, source).await?;
    let named = keys
        .iter()
        .filter(|key| key.starts_with("Condition/htn@1!sha-"))
        .count();
    assert_eq!(named, 2, "the old content and the new one: {keys:?}");
    Ok(())
}

/// `r` as a server that sends no versionId stamps it: `meta.lastUpdated` only.
fn restamped(mut r: Value, updated: &str) -> Value {
    r["meta"] = json!({"lastUpdated": updated});
    r
}

/// An LDL the lab could not measure: a mapped type that does not project.
fn ldl_pending() -> Value {
    json!({"resourceType": "Observation", "id": "ldl-pend", "meta": {"versionId": "1"}, "status": "final",
           "code": {"coding": [{"system": "http://loinc.org", "code": "13457-7", "display": "LDL"}]},
           "subject": {"reference": "Patient/alex-rivera"}, "effectiveDateTime": "2026-02-01",
           "dataAbsentReason": {"text": "Muestra hemolizada, repetir"}})
}

/// What the retract route does to a document: its facts withdrawn, its open items dismissed.
async fn retract(conn: &mut PgConnection, fam: &Family, doc: Uuid) -> R {
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut *conn, doc, "document retracted: test")
        .await?;
    let items: Vec<Uuid> = sqlx::query_scalar("select id from review_item where document_id = $1 and status = 'open'")
        .bind(doc)
        .fetch_all(&mut *conn)
        .await?;
    for id in items {
        review::dismiss(&mut *conn, id, fam.user("alex"), Some("document retracted")).await?;
    }
    sqlx::query("update document set status = 'retracted' where id = $1")
        .bind(doc)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_server_that_only_restamps_last_updated_brings_nothing_back() -> R {
    // Blue Button sends meta.lastUpdated and no versionId; a reload restamps it
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let at = |t: &str| {
        vec![
            restamped(htn("1", "2015-03"), t),
            restamped(back_pain(), t),
            restamped(eob(1), t),
        ]
    };

    let (_, first) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", at("2026-11-21T06:00:00Z")),
    )
    .await?;
    assert_eq!(
        (first.new, first.summary.accepted, first.summary.queued),
        (3, 1, 2),
        "{first:?}"
    );
    let queued = open_items(&mut tx, p).await?;
    review::reject(&mut tx, queued[0].id, fam.user("alex"), "not mine").await?;
    review::dismiss(&mut tx, queued[1].id, fam.user("alex"), Some("seen")).await?;

    let (_, again) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", at("2026-11-22T06:00:00Z")),
    )
    .await?;
    assert_eq!(
        (again.new, again.duplicate, again.summary.queued),
        (0, 3, 0),
        "{again:?}"
    );
    assert!(open_items(&mut tx, p).await?.is_empty(), "nothing comes back");
    assert_eq!(conditions(&mut tx, p).await?, 1);
    // the same resource with another meta.tag is another item: a tag carries meaning
    let mut tagged = restamped(eob(1), "2026-11-23T06:00:00Z");
    tagged["meta"]["tag"] =
        json!([{"system": "https://bluebutton.cms.gov/resources/codesystem/tag", "code": "Adjudicated"}]);
    let (_, tag) = pull(&mut tx, &env.blobs, &fam, source, &searchset("c", vec![tagged])).await?;
    assert_eq!((tag.new, tag.duplicate), (1, 0), "{tag:?}");
    Ok(())
}

#[tokio::test]
async fn a_new_version_held_back_by_an_open_older_one_arrives_after_the_dismiss() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let mut v2 = back_pain();
    v2["meta"]["versionId"] = json!("2");
    v2["recordedDate"] = json!("2026-02-10");

    pull(&mut tx, &env.blobs, &fam, source, &searchset("a", vec![back_pain()])).await?;
    let held = open_items(&mut tx, p).await?;
    assert_eq!(held.len(), 1);
    // version 2 while version 1 still waits: the open item holds the resource, nothing new
    let (_, waiting) = pull(&mut tx, &env.blobs, &fam, source, &searchset("b", vec![v2.clone()])).await?;
    assert_eq!(waiting.summary.queued, 0, "{waiting:?}");
    review::dismiss(&mut tx, held[0].id, fam.user("alex"), Some("old")).await?;
    // the person dismissed version 1: the next pull brings version 2, once
    let (_, after) = pull(&mut tx, &env.blobs, &fam, source, &searchset("c", vec![v2.clone()])).await?;
    assert_eq!((after.new, after.summary.queued), (1, 1), "{after:?}");
    let (_, later) = pull(&mut tx, &env.blobs, &fam, source, &searchset("d", vec![v2])).await?;
    assert_eq!(
        (later.new, later.duplicate, later.summary.queued),
        (0, 1, 0),
        "{later:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_fact_another_document_holds_comes_back_when_that_document_is_retracted() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    // the person uploaded the hospital's file first, then connected the hospital
    let file = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &searchset("file", vec![htn("1", "2015-03")]),
        "ips.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, file).await?;
    assert_eq!(conditions(&mut tx, p).await?, 1);
    let (_, first) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![htn("1", "2015-03")]),
    )
    .await?;
    assert_eq!(
        (first.summary.accepted, first.summary.queued),
        (0, 0),
        "the file holds it: {first:?}"
    );
    assert_eq!(conditions(&mut tx, p).await?, 1);
    // the file goes: the next pull brings the hypertension back from the hospital
    retract(&mut tx, &fam, file).await?;
    assert_eq!(conditions(&mut tx, p).await?, 0);
    let (_, again) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![htn("1", "2015-03")]),
    )
    .await?;
    assert_eq!((again.new, again.summary.accepted), (1, 1), "{again:?}");
    assert_eq!(conditions(&mut tx, p).await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_mapped_type_that_does_not_project_stays_one_item_with_its_note() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (_, got) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![ldl_pending(), care_plan()]),
    )
    .await?;
    assert_eq!(got.summary.queued, 2, "{got:?}");
    let items = open_items(&mut tx, p).await?;
    // OwnHealth shows Observations: the unmeasured LDL is its own item with its note, as from a file
    assert_eq!(
        kinds(&items),
        [
            pair("fhir_unmapped", "Observation"),
            pair("fhir_unmapped_summary", "CarePlan")
        ]
    );
    assert_eq!(
        items[0].payload["note"], "Observation without a value",
        "{}",
        items[0].payload
    );
    assert_eq!(items[0].payload["resource"]["id"], "ldl-pend");
    // and a later pull keeps it where the person left it
    review::dismiss(&mut tx, items[0].id, fam.user("alex"), Some("seen")).await?;
    let (_, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset("b", vec![ldl_pending()])).await?;
    assert_eq!(
        (again.new, again.duplicate, again.summary.queued),
        (0, 1, 0),
        "{again:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_retracted_pull_imports_again_from_a_new_envelope() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (doc, _) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![htn("1", "2015-03"), care_plan()]),
    )
    .await?;
    retract(&mut tx, &fam, doc).await?;
    // the next daily pull: the same resources in another Bundle
    let (other, again) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![htn("1", "2015-03"), care_plan()]),
    )
    .await?;
    assert_ne!(other, doc);
    assert_eq!(
        (again.new, again.duplicate, again.summary.accepted, again.summary.queued),
        (2, 0, 1, 1),
        "{again:?}"
    );
    assert_eq!(conditions(&mut tx, p).await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_pull_moved_to_another_profile_imports_again_for_its_own() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (doc, _) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![htn("1", "2015-03"), care_plan()]),
    )
    .await?;
    // what assign_document_as_system does when the person moves the pull to Sam
    retract(&mut tx, &fam, doc).await?;
    sqlx::query("update document set status = 'active', profile_id = $1 where id = $2")
        .bind(fam.profile("sam"))
        .bind(doc)
        .execute(&mut *tx)
        .await?;
    let (_, again) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![htn("1", "2015-03"), care_plan()]),
    )
    .await?;
    assert_eq!(
        (again.new, again.duplicate, again.summary.accepted, again.summary.queued),
        (2, 0, 1, 1),
        "{again:?}"
    );
    assert_eq!(conditions(&mut tx, p).await?, 1);
    Ok(())
}

/// The removals of old files that wait: `(profile, file)`.
async fn queued_removals(conn: &mut PgConnection) -> anyhow::Result<Vec<(Uuid, String)>> {
    Ok(sqlx::query_as(
        "select (payload->>'profile_id')::uuid, payload->>'blob' from job \
         where kind = $1 and state = 'queued' order by id",
    )
    .bind(REMOVE_UPLOAD_JOB)
    .fetch_all(conn)
    .await?)
}

/// A pull moves to Sam and the same resources come again for Alex: Alex's copy of the first pull goes
/// once no item names it, and the moved document keeps its own.
#[tokio::test]
async fn a_pull_after_a_move_lets_the_first_copy_go() -> R {
    let env = Env::new().await?;
    ownhealth_auth::household::register();
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let (alex, sam) = (fam.profile("alex"), fam.profile("sam"));
    let (alexs, sams) = (BlobOwner::Profile(alex), BlobOwner::Profile(sam));
    let source = smart_source(&mut c, &fam, "alex").await?;
    let first = searchset("a", vec![htn("1", "2015-03"), care_plan()]);
    let second = searchset("b", vec![htn("1", "2015-03"), care_plan()]);
    let (old, new) = (sha256_of(&first), sha256_of(&second));
    let (doc, _) = pull(&mut c, &env.blobs, &fam, source, &first).await?;
    let mut tx = env.db.pool.begin().await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &env.blobs, doc, sam, fam.user("alex"), None).await?;
    tx.commit().await?;
    let settings = Arc::new(env.db.settings(env.dir.path())?);
    let ctx = JobContext::new(env.db.pool.clone(), settings, env.blobs.clone());
    let kinds = [DROP_MOVED_JOB.to_string(), REMOVE_UPLOAD_JOB.to_string()];
    assert_eq!(
        drain(&ctx, "core", 10, Some(&kinds)).await?,
        1,
        "the move's own removal"
    );
    assert!(
        env.blobs.exists(alexs, &old),
        "the first copy went while the ledger names it"
    );
    assert!(env.blobs.exists(sams, &old), "the moved document has no copy");

    let (_, again) = pull(&mut c, &env.blobs, &fam, source, &second).await?;
    assert_eq!((again.new, again.duplicate), (2, 0), "{again:?}");
    assert_eq!(
        queued_removals(&mut c).await?,
        [(alex, old.clone())],
        "one removal for both items"
    );
    drain(&ctx, "core", 10, Some(&kinds)).await?;
    assert!(!env.blobs.exists(alexs, &old), "the first copy stayed");
    assert!(env.blobs.exists(sams, &old), "the moved document lost its copy");
    assert!(env.blobs.exists(alexs, &new), "the new pull lost its file");
    Ok(())
}

/// What an item that comes again lets go: the file it named before, for the profile whose copy it was.
#[tokio::test]
async fn an_item_that_comes_again_lets_go_only_the_copy_it_held() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let (alex, sam) = (fam.profile("alex"), fam.profile("sam"));
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let bytes = searchset("a", vec![care_plan()]);
    let doc = store_pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    let (old, new) = (sha256_of(&bytes), sha256_of(b"a later synthetic pull"));
    let held: Uuid = sqlx::query_scalar(
        "insert into quarantine_item (household_id, source_id, raw_blob, reason) \
         values ($1, $2, decode($3, 'hex'), 'no_profile') returning id",
    )
    .bind(fam.household_id)
    .bind(source)
    .bind(&old)
    .fetch_one(&mut *tx)
    .await?;
    let nothing: Vec<(Uuid, String)> = Vec::new();
    for (n, (row, profile, sha, goes)) in [
        // the same bytes for the same profile
        ("seen_at = seen_at", alex, &old, nothing.clone()),
        // other bytes, or another profile
        ("seen_at = seen_at", alex, &new, vec![(alex, old.clone())]),
        ("seen_at = seen_at", sam, &old, vec![(alex, old.clone())]),
        // a row from before the ledger named a profile: its document's profile
        ("profile_id = null", alex, &new, vec![(alex, old.clone())]),
        ("profile_id = null", alex, &old, nothing.clone()),
        // held mail has no owner yet, and a released file was let go before
        (
            "profile_id = null, document_id = null, quarantine_id = $3",
            alex,
            &new,
            nothing.clone(),
        ),
        ("raw_released_at = now()", alex, &new, nothing.clone()),
    ]
    .into_iter()
    .enumerate()
    {
        let item = format!("CarePlan/{n}");
        record_pulled(&mut tx, source, &item, &old, doc, alex).await?;
        assert_eq!(queued_removals(&mut tx).await?, nothing, "case {n}: a new item");
        let sql =
            format!("update source_item set {row} where source_id = $1 and external_id = $2 and $3::uuid is not null");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(source)
            .bind(&item)
            .bind(held)
            .execute(&mut *tx)
            .await?;
        record_pulled(&mut tx, source, &item, sha, doc, profile).await?;
        assert_eq!(queued_removals(&mut tx).await?, goes, "case {n}: {row}");
        sqlx::query("delete from job where kind = $1")
            .bind(REMOVE_UPLOAD_JOB)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_summary_write_drops_nothing_without_a_transaction() -> R {
    // a caller with no transaction of its own: the pull runs in one of its own, so a summary write that
    // fails leaves no ledger row for the grouped resources
    let env = Env::new().await?;
    let mut c = env.db.pool.acquire().await?;
    let fam = family(&mut c).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut c, &fam, "alex").await?;
    sqlx::raw_sql(
        "create function fail_summary() returns trigger language plpgsql as $$ begin \
         if new.kind = 'fhir_unmapped_summary' then raise exception 'summary refused'; end if; return new; end $$; \
         create trigger fail_summary before insert on review_item for each row execute function fail_summary();",
    )
    .execute(&mut *c)
    .await?;
    let failed = pull(&mut c, &env.blobs, &fam, source, &searchset("a", vec![eob(1), eob(2)])).await;
    assert!(failed.is_err());
    sqlx::raw_sql("drop trigger fail_summary on review_item; drop function fail_summary();")
        .execute(&mut *c)
        .await?;
    let ledger: i64 = sqlx::query_scalar("select count(*) from source_item where source_id = $1")
        .bind(source)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(ledger, 0);
    let (_, again) = pull(&mut c, &env.blobs, &fam, source, &searchset("b", vec![eob(1), eob(2)])).await?;
    assert_eq!((again.new, again.summary.queued), (2, 1), "{again:?}");
    assert_eq!(
        kinds(&open_items(&mut c, p).await?),
        [pair("fhir_unmapped_summary", "ExplanationOfBenefit")]
    );
    Ok(())
}

#[tokio::test]
async fn a_pull_that_holds_resources_we_do_not_project_is_sensitive() -> R {
    // their content was never read for sensitivity, so the file stays closed without read:sensitive
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (claims, _) = pull(&mut tx, &env.blobs, &fam, source, &searchset("a", vec![eob(1)])).await?;
    let (plain, _) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![htn("1", "2015-03")]),
    )
    .await?;
    // the same claim again in a new envelope: a duplicate, and the new file still holds it
    let (again, _) = pull(&mut tx, &env.blobs, &fam, source, &searchset("c", vec![eob(1)])).await?;
    use ownhealth_core::documents::document_is_sensitive;
    assert!(document_is_sensitive(&mut tx, claims).await?);
    assert!(document_is_sensitive(&mut tx, again).await?);
    assert!(!document_is_sensitive(&mut tx, plain).await?);
    Ok(())
}

#[tokio::test]
async fn a_claim_twice_in_one_bundle_is_counted_once() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (_, got) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![eob(1), eob(1), eob(2)]),
    )
    .await?;
    assert_eq!((got.seen, got.new, got.duplicate, got.context), (4, 2, 1, 1), "{got:?}");
    let items = open_items(&mut tx, p).await?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].payload["count"], 2, "{}", items[0].payload);
    Ok(())
}

/// HIV, coded and labelled sensitive: auto-accepted as a sensitive condition.
fn hiv() -> Value {
    json!({"resourceType": "Condition", "id": "hiv",
           "meta": {"versionId": "1", "security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}]},
           "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
           "verificationStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
           "code": {"coding": [{"system": "http://snomed.info/sct", "code": "86406008", "display": "Human immunodeficiency virus infection"}]},
           "subject": {"reference": "Patient/alex-rivera"}, "onsetDateTime": "2019-04"})
}

#[tokio::test]
async fn a_daily_pull_of_a_sensitive_fact_stays_sensitive() -> R {
    // day 2 brings the same condition in a new envelope: the ledger skips it, and the file still holds it
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (first, day1) = pull(&mut tx, &env.blobs, &fam, source, &searchset("a", vec![hiv()])).await?;
    let (second, day2) = pull(&mut tx, &env.blobs, &fam, source, &searchset("b", vec![hiv()])).await?;
    assert_eq!((day1.new, day2.new, day2.duplicate), (1, 0, 1), "{day1:?} {day2:?}");
    use ownhealth_core::documents::document_is_sensitive;
    assert!(document_is_sensitive(&mut tx, first).await?);
    assert!(
        document_is_sensitive(&mut tx, second).await?,
        "the second bundle holds the HIV condition too"
    );
    Ok(())
}

#[tokio::test]
async fn a_pull_of_a_sensitive_fact_a_file_holds_is_sensitive() -> R {
    // the file's fact holds the condition, so the pull imports nothing; its bundle holds it all the same
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let file = store_doc(
        &mut tx,
        &env.blobs,
        &fam,
        "alex",
        &searchset("file", vec![hiv()]),
        "ips.json",
        JSON,
    )
    .await?;
    import_fhir(&mut tx, &env.blobs, file).await?;
    let (doc, got) = pull(&mut tx, &env.blobs, &fam, source, &searchset("a", vec![hiv()])).await?;
    assert_eq!((got.new, got.duplicate), (0, 1), "{got:?}");
    use ownhealth_core::documents::document_is_sensitive;
    assert!(document_is_sensitive(&mut tx, file).await?);
    assert!(
        document_is_sensitive(&mut tx, doc).await?,
        "the pull bundle holds the HIV condition"
    );
    Ok(())
}

#[tokio::test]
async fn a_context_resource_labelled_sensitive_makes_the_pull_sensitive() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let report = json!({"resourceType": "DiagnosticReport", "id": "dr-1", "status": "final",
        "meta": {"versionId": "1", "security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}]},
        "code": {"text": "Carga viral VIH"}, "subject": {"reference": "Patient/alex-rivera"},
        "conclusion": "VIH positivo, carga viral detectable"});
    let (doc, got) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![report, htn("1", "2015-03")]),
    )
    .await?;
    assert_eq!((got.new, got.context), (1, 2), "{got:?}");
    use ownhealth_core::documents::document_is_sensitive;
    assert!(document_is_sensitive(&mut tx, doc).await?, "the report is labelled HIV");
    Ok(())
}

#[tokio::test]
async fn a_pull_of_plain_facts_stays_readable_day_after_day() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (first, _) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![htn("1", "2015-03")]),
    )
    .await?;
    let (second, day2) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![htn("1", "2015-03")]),
    )
    .await?;
    assert_eq!(day2.duplicate, 1, "{day2:?}");
    use ownhealth_core::documents::document_is_sensitive;
    assert!(!document_is_sensitive(&mut tx, first).await?);
    assert!(!document_is_sensitive(&mut tx, second).await?);
    Ok(())
}

#[tokio::test]
async fn an_unprojected_new_version_held_back_by_an_open_older_one_arrives_after_the_dismiss() -> R {
    // a mapped type that does not project goes through the pending() check of import_one, not through
    // record()'s dedupe
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let mut v2 = ldl_pending();
    v2["meta"]["versionId"] = json!("2");
    v2["dataAbsentReason"] = json!({"text": "Muestra insuficiente"});
    pull(&mut tx, &env.blobs, &fam, source, &searchset("a", vec![ldl_pending()])).await?;
    let held = open_items(&mut tx, p).await?;
    assert_eq!(kinds(&held), [pair("fhir_unmapped", "Observation")]);
    let (_, waiting) = pull(&mut tx, &env.blobs, &fam, source, &searchset("b", vec![v2.clone()])).await?;
    assert_eq!(waiting.summary.queued, 0, "{waiting:?}");
    review::dismiss(&mut tx, held[0].id, fam.user("alex"), Some("old")).await?;
    let (_, after) = pull(&mut tx, &env.blobs, &fam, source, &searchset("c", vec![v2.clone()])).await?;
    assert_eq!((after.new, after.summary.queued), (1, 1), "{after:?}");
    let (_, later) = pull(&mut tx, &env.blobs, &fam, source, &searchset("d", vec![v2])).await?;
    assert_eq!((later.new, later.duplicate), (0, 1), "{later:?}");
    Ok(())
}

/// A blood pressure panel in a unit nobody knows: both components wait in review.
fn bp(version: &str) -> Value {
    json!({"resourceType": "Observation", "id": "bp-1", "meta": {"versionId": version}, "status": "final",
    "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "vital-signs"}]}],
    "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9", "display": "Blood pressure panel"}]},
    "subject": {"reference": "Patient/alex-rivera"}, "effectiveDateTime": "2026-02-01T09:00:00Z",
    "component": [
      {"code": {"coding": [{"system": "http://loinc.org", "code": "8480-6", "display": "Systolic"}]}, "valueQuantity": {"value": 128, "unit": "zorks", "code": "zorks"}},
      {"code": {"coding": [{"system": "http://loinc.org", "code": "8462-4", "display": "Diastolic"}]}, "valueQuantity": {"value": 82, "unit": "zorks", "code": "zorks"}}
    ]})
}

fn diastolic(items: &[ReviewItem]) -> Vec<Uuid> {
    items
        .iter()
        .filter(|i| {
            i.payload["src"]["import_ref"]
                .as_str()
                .unwrap_or("")
                .contains("#component1")
        })
        .map(|i| i.id)
        .collect()
}

#[tokio::test]
async fn a_dismissed_component_stays_gone_while_its_sibling_waits() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (_, first) = pull(&mut tx, &env.blobs, &fam, source, &searchset("a", vec![bp("1")])).await?;
    assert_eq!(first.summary.queued, 2, "{first:?}");
    // the person keeps the systolic open and dismisses the diastolic
    for id in diastolic(&open_items(&mut tx, p).await?) {
        review::dismiss(&mut tx, id, fam.user("alex"), Some("seen")).await?;
    }
    // version 2 brings the diastolic once (a new version); the next pulls bring nothing
    let mut queued = vec![];
    for page in ["b", "c", "d"] {
        let (_, got) = pull(&mut tx, &env.blobs, &fam, source, &searchset(page, vec![bp("2")])).await?;
        queued.push(got.summary.queued);
        for id in diastolic(&open_items(&mut tx, p).await?) {
            review::dismiss(&mut tx, id, fam.user("alex"), Some("seen")).await?;
        }
    }
    assert_eq!(queued, [1, 0, 0], "a dismissed component comes back every pull");
    // the person dismisses the old systolic: its version 2, held back until now, comes in once
    for i in open_items(&mut tx, p).await? {
        review::dismiss(&mut tx, i.id, fam.user("alex"), Some("old")).await?;
    }
    let (_, freed) = pull(&mut tx, &env.blobs, &fam, source, &searchset("e", vec![bp("2")])).await?;
    let open = open_items(&mut tx, p).await?;
    assert_eq!((freed.new, freed.summary.queued, open.len()), (1, 1, 1), "{freed:?}");
    assert!(
        open[0].payload["src"]["import_ref"]
            .as_str()
            .unwrap_or("")
            .ends_with("bp-1#component0")
    );
    let (_, later) = pull(&mut tx, &env.blobs, &fam, source, &searchset("f", vec![bp("2")])).await?;
    assert_eq!(
        (later.new, later.duplicate, later.summary.queued),
        (0, 1, 0),
        "{later:?}"
    );
    Ok(())
}

/// A prescription that names its medicine through a Medication resource.
fn prescription() -> Value {
    json!({"resourceType": "MedicationRequest", "id": "rx-1", "meta": {"versionId": "1"}, "status": "active",
           "intent": "order", "medicationReference": {"reference": "Medication/med-1"},
           "subject": {"reference": "Patient/alex-rivera"}, "authoredOn": "2026-01-10"})
}

fn medicine() -> Value {
    json!({"resourceType": "Medication", "id": "med-1",
           "code": {"coding": [{"system": "http://www.nlm.nih.gov/research/umls/rxnorm", "code": "314076", "display": "Lisinopril 10 MG Oral Tablet"}]}})
}

#[tokio::test]
async fn a_prescription_whose_medicine_was_missing_imports_once_the_medicine_comes() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    // the server left the Medication out: nothing names the medicine, the request waits as unmapped
    let (_, first) = pull(&mut tx, &env.blobs, &fam, source, &searchset("a", vec![prescription()])).await?;
    assert_eq!((first.new, first.summary.queued), (1, 1), "{first:?}");
    let held = open_items(&mut tx, p).await?;
    assert_eq!(kinds(&held), [pair("fhir_unmapped", "MedicationRequest")]);
    review::dismiss(&mut tx, held[0].id, fam.user("alex"), Some("no medicine named")).await?;
    // the same request, still without its Medication: nothing new
    let (_, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset("b", vec![prescription()])).await?;
    assert_eq!(
        (again.new, again.duplicate, again.summary.queued),
        (0, 1, 0),
        "{again:?}"
    );
    // the same request with its Medication: it maps now, and imports once
    let (_, resolved) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("c", vec![prescription(), medicine()]),
    )
    .await?;
    assert_eq!(resolved.new, 1, "{resolved:?}");
    let meds = list_records(&mut tx, "medication", p, None, true).await?.len() + open_items(&mut tx, p).await?.len();
    assert_eq!(meds, 1, "one medication, accepted or held");
    let (_, later) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("d", vec![prescription(), medicine()]),
    )
    .await?;
    assert_eq!((later.new, later.duplicate), (0, 1), "{later:?}");
    Ok(())
}

#[tokio::test]
async fn a_relative_tagged_sensitive_by_our_own_export_keeps_every_pull_of_it_sensitive() -> R {
    // our export writes the exact tag in meta.tag, with no HL7 label: only the mapped relative says it
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let mother = json!({"resourceType": "FamilyMemberHistory", "id": "mth", "meta": {"versionId": "1",
            "tag": [{"system": "urn:ownhealth:sensitivity", "code": "reproductive"}]},
        "status": "completed", "patient": {"reference": "Patient/alex-rivera"},
        "relationship": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-RoleCode", "code": "MTH"}]},
        "condition": [{"code": {"text": "Endometriosis"}}]});
    let (first, _) = pull(&mut tx, &env.blobs, &fam, source, &searchset("a", vec![mother.clone()])).await?;
    let (second, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset("b", vec![mother])).await?;
    assert_eq!(again.duplicate, 1, "{again:?}");
    use ownhealth_core::documents::document_is_sensitive;
    assert!(document_is_sensitive(&mut tx, first).await?);
    assert!(
        document_is_sensitive(&mut tx, second).await?,
        "the second bundle holds the relative too"
    );
    Ok(())
}

#[tokio::test]
async fn a_daily_pull_of_a_labelled_result_stays_sensitive() -> R {
    // an Observation's tags are its meta.security labels: the ledger skips it on day 2
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let load = json!({"resourceType": "Observation", "id": "vl-1", "status": "final",
        "meta": {"versionId": "1", "security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}]},
        "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
        "code": {"coding": [{"system": "http://loinc.org", "code": "20447-9", "display": "HIV 1 RNA [#/volume] (viral load)"}]},
        "subject": {"reference": "Patient/alex-rivera"}, "effectiveDateTime": "2026-02-01T09:00:00Z",
        "valueQuantity": {"value": 40, "unit": "copies/mL", "system": "http://unitsofmeasure.org", "code": "{copies}/mL"}});
    let (first, _) = pull(&mut tx, &env.blobs, &fam, source, &searchset("a", vec![load.clone()])).await?;
    let (second, again) = pull(&mut tx, &env.blobs, &fam, source, &searchset("b", vec![load])).await?;
    assert_eq!(again.duplicate, 1, "{again:?}");
    use ownhealth_core::documents::document_is_sensitive;
    assert!(document_is_sensitive(&mut tx, first).await?);
    assert!(
        document_is_sensitive(&mut tx, second).await?,
        "the second bundle holds the result too"
    );
    Ok(())
}

#[tokio::test]
async fn a_changed_medicine_behind_an_unchanged_prescription_is_a_change() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let p = fam.profile("alex");
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let (_, first) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("a", vec![prescription(), medicine()]),
    )
    .await?;
    assert_eq!((first.new, first.summary.accepted), (1, 1), "{first:?}");
    // the server corrects the Medication; the request itself is the same JSON
    let mut stronger = medicine();
    stronger["code"] = json!({"coding": [{"system": "http://www.nlm.nih.gov/research/umls/rxnorm", "code": "314077", "display": "Lisinopril 20 MG Oral Tablet"}]});
    let (_, changed) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("b", vec![prescription(), stronger.clone()]),
    )
    .await?;
    assert_eq!((changed.new, changed.summary.queued), (1, 1), "{changed:?}");
    let held = open_items(&mut tx, p).await?;
    assert_eq!(held.len(), 1);
    assert!(held[0].reasons.iter().any(|r| r == "conflict"), "{:?}", held[0].reasons);
    assert_eq!(held[0].payload["record"]["name"], "Lisinopril 20 MG Oral Tablet");
    // the same corrected Medication again: nothing new
    let (_, again) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("c", vec![prescription(), stronger]),
    )
    .await?;
    assert_eq!(
        (again.new, again.duplicate, again.summary.queued),
        (0, 1, 0),
        "{again:?}"
    );
    Ok(())
}

/// R7-L1: a pulled Bundle labelled sensitive is a sensitive document even when it holds no entry: the
/// stored file keeps the label. The same empty Bundle without the label is not.
#[tokio::test]
async fn an_empty_pull_labelled_sensitive_is_a_sensitive_document() -> R {
    use ownhealth_core::documents::document_is_sensitive;
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let empty = |page: &str, labelled: bool| {
        let mut b = json!({"resourceType": "Bundle", "id": page, "type": "searchset", "total": 0, "entry": []});
        if labelled {
            b["meta"] =
                json!({"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "PSY"}]});
        }
        serde_json::to_vec(&b).unwrap_or_default()
    };
    let (labelled, _) = pull(&mut tx, &env.blobs, &fam, source, &empty("a", true)).await?;
    let (plain, _) = pull(&mut tx, &env.blobs, &fam, source, &empty("b", false)).await?;
    assert!(
        document_is_sensitive(&mut tx, labelled).await?,
        "the labelled empty Bundle"
    );
    assert!(
        !document_is_sensitive(&mut tx, plain).await?,
        "the same Bundle without the label"
    );
    Ok(())
}

/// The reported longitudinal pressure readings are separate measurements, not revisions.
#[tokio::test]
async fn blood_pressure_pulls_keep_distinct_times_and_replay_nothing() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let start = chrono::DateTime::parse_from_rfc3339("2026-02-01T09:00:00Z")?;
    let mut resources = vec![];
    for (index, (first, second, seconds)) in [
        (77, 83, 3 * 3600 + 50 * 60),
        (77, 79, 16 * 3600 + 46 * 60),
        (89, 78, 4 * 60),
        (81, 86, 23 * 3600 + 52 * 60),
        (92, 100, 53),
    ]
    .into_iter()
    .enumerate()
    {
        for (side, value, delta) in [(0, first, 0), (1, second, seconds)] {
            let mut pressure = bp("1");
            pressure["id"] = json!(format!("pressure-{index}-{side}"));
            pressure["effectiveDateTime"] = json!(
                (start + chrono::Duration::days(index as i64 * 3) + chrono::Duration::seconds(delta)).to_rfc3339()
            );
            for component in pressure["component"].as_array_mut().expect("pressure components") {
                component["valueQuantity"]["unit"] = json!("mmHg");
                component["valueQuantity"]["code"] = json!("mm[Hg]");
                component["valueQuantity"]["system"] = json!("http://unitsofmeasure.org");
            }
            pressure["component"][1]["valueQuantity"]["value"] = json!(value);
            resources.push(pressure);
        }
    }
    let bytes = searchset("pressures", resources.clone());
    let (_, first) = pull(&mut tx, &env.blobs, &fam, source, &bytes).await?;
    assert_eq!(
        (first.new, first.summary.accepted, first.summary.queued),
        (10, 20, 0),
        "{first:?}"
    );
    let (_, replay) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("again", resources.clone()),
    )
    .await?;
    assert_eq!(
        (replay.new, replay.summary.accepted, replay.summary.queued),
        (0, 0, 0),
        "{replay:?}"
    );
    let stored: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "select o.effective_precision, s.import_ref, s.kind from observation o join src s on s.id = o.src_id where o.profile_id = $1"
    ).bind(fam.profile("alex")).fetch_all(&mut *tx).await?;
    assert_eq!(stored.len(), 20);
    assert!(stored.iter().all(|(precision, reference, kind)| {
        precision == "exact"
            && kind == "fhir_import"
            && reference
                .as_ref()
                .is_some_and(|reference| reference.contains("#component"))
    }));
    // A changed value under the same ID stays a revision, even if its time also changes.
    let mut changed = resources[0].clone();
    changed["meta"]["versionId"] = json!("2");
    changed["effectiveDateTime"] = json!("2026-02-01T10:00:00Z");
    changed["component"][1]["valueQuantity"]["value"] = json!(84);
    let (_, revision) = pull(&mut tx, &env.blobs, &fam, source, &searchset("changed", vec![changed])).await?;
    assert_eq!(revision.summary.queued, 2, "{revision:?}");
    let held = open_items(&mut tx, fam.profile("alex")).await?;
    assert!(held.iter().all(|item| item.reasons.contains(&"conflict".into())));
    let permission = ownhealth_core::access::effective_permission(
        &mut tx,
        &ownhealth_core::access::Principal::session(fam.user("alex"), fam.household_id),
        fam.profile("alex"),
    )
    .await?;
    for item in held {
        let checked = ownhealth_ingest_structured::fhir::recheck_observation(&mut tx, &item, &permission).await?;
        assert!(
            checked["reasons"]
                .as_array()
                .expect("reasons")
                .contains(&json!("conflict")),
            "{checked}"
        );
        assert_eq!(checked["effective_precision"], "exact");
        review::accept(&mut tx, item.id, fam.user("alex"), None).await?;
    }
    let current: i64 =
        sqlx::query_scalar("select count(*) from observation where profile_id = $1 and superseded_at is null")
            .bind(fam.profile("alex"))
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(current, 20);
    Ok(())
}

#[tokio::test]
async fn rechecking_a_pressure_panel_uses_the_selected_component() -> R {
    let env = Env::new().await?;
    let mut tx = env.tx().await?;
    let fam = family(&mut tx).await?;
    let source = smart_source(&mut tx, &fam, "alex").await?;
    let mut pressure = bp("1");
    for component in pressure["component"].as_array_mut().expect("components") {
        component["valueQuantity"]["unit"] = json!("mmHg");
        component["valueQuantity"]["code"] = json!("mm[Hg]");
        component["valueQuantity"]["system"] = json!("http://unitsofmeasure.org");
    }
    pressure["component"][1]["valueQuantity"]["value"] = json!(1);
    let (_, summary) = pull(
        &mut tx,
        &env.blobs,
        &fam,
        source,
        &searchset("bad-pressure", vec![pressure]),
    )
    .await?;
    assert_eq!(
        (summary.summary.accepted, summary.summary.queued),
        (1, 1),
        "{summary:?}"
    );
    let held = open_items(&mut tx, fam.profile("alex")).await?;
    assert_eq!(held.len(), 1);
    assert!(
        held[0].payload["src"]["import_ref"]
            .as_str()
            .expect("reference")
            .ends_with("#component1")
    );
    let before = serde_json::to_value(&held[0])?;
    let permission = ownhealth_core::access::effective_permission(
        &mut tx,
        &ownhealth_core::access::Principal::session(fam.user("alex"), fam.household_id),
        fam.profile("alex"),
    )
    .await?;
    let checked = ownhealth_ingest_structured::fhir::recheck_observation(&mut tx, &held[0], &permission).await?;
    assert!(
        checked["reasons"]
            .as_array()
            .expect("reasons")
            .contains(&json!("implausible")),
        "{checked}"
    );
    let after = review::get_item(&mut tx, held[0].id).await?.expect("item");
    assert_eq!(before, serde_json::to_value(after)?);
    Ok(())
}
