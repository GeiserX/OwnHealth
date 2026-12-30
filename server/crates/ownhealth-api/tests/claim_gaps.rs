//! Visits that only an insurance claim shows (`rules::claims`), through the gaps and the Due list: off
//! until a person turns them on, one prompt that a decision hides, none for a claim the record covers
//! or one that was taken back, and no trace of them for a reader who may not open the claims.

mod lane_i;

use std::io::{Cursor, Read};

use axum::body::Body;
use http::{Request, StatusCode, header};
use lane_i::{App, R, app};
use ownhealth_api::routes::claim_gaps::ONE_FILE;
use ownhealth_auth::tokens::{TokenIn, create_token};
use ownhealth_core::access::{Principal, all_scopes, effective_permission};
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::blobs::BlobOwner;
use ownhealth_core::documents::{CLAIMS_ANSWERED, NewDocument, create_document};
use ownhealth_ops::export::{ExportReach, export_profile_for};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const KEY: &str = "gap:claim:2025-11-10";

fn claim(id: &str, changes: Value) -> Value {
    let mut e = json!({
        "resourceType": "ExplanationOfBenefit", "id": id, "status": "active", "use": "claim", "outcome": "complete",
        "type": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/claim-type", "code": "professional"}]},
        "billablePeriod": {"start": "2025-11-10", "end": "2025-11-10"}, "provider": {"display": "North Clinic"},
        "diagnosis": [{"diagnosisCodeableConcept": {"coding": [{"code": "Z00.00"}]}}],
        "payment": {"amount": {"value": 80, "currency": "USD"}},
    });
    for (k, v) in changes.as_object().into_iter().flatten() {
        e[k] = v.clone();
    }
    e
}

/// A Blue Button connection of alex.
async fn connection(a: &App) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into source (household_id, profile_id, kind, label) values ($1, $2, 'bluebutton', 'Medicare') \
         returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?)
}

/// What one pull leaves: its sealed bundle, flagged as holding what nothing projects.
async fn pull(a: &App, source: Uuid, claims: &[Value]) -> anyhow::Result<Uuid> {
    pull_marked(a, source, claims, Some(CLAIMS_ANSWERED)).await
}

/// [`pull`], with the mark of its arrival: None when the claim search failed.
async fn pull_marked(a: &App, source: Uuid, claims: &[Value], mark: Option<&str>) -> anyhow::Result<Uuid> {
    let entry: Vec<Value> = claims.iter().map(|c| json!({"resource": c})).collect();
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": entry});
    pull_file(a, source, &bundle.to_string(), mark).await
}

/// [`pull_marked`], with the file as it is.
async fn pull_file(a: &App, source: Uuid, bytes: &str, mark: Option<&str>) -> anyhow::Result<Uuid> {
    let pid = a.family.profile("alex");
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(pid), bytes.as_bytes())?;
    let mut c = a.conn().await?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("bluebutton.json"),
            channel: "bluebutton",
            source_ref: mark,
            source_id: Some(source),
            ..NewDocument::upload(
                a.family.household_id,
                Some(pid),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query("update document set flags = coalesce(flags, '{}') || '{\"unprojected\": 1}' where id = $1")
        .bind(doc.id)
        .execute(&mut *c)
        .await?;
    Ok(doc.id)
}

async fn turn(a: &App, who: &str, source: Uuid, on: bool) -> anyhow::Result<(StatusCode, Value)> {
    let req = Request::put(format!("/connectors/{source}/claim-prompts"))
        .header(header::COOKIE, a.cookie(who).await?)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"on": on}).to_string()))?;
    a.send(req).await
}

async fn gaps(a: &App, who: &str) -> anyhow::Result<Value> {
    let (s, v) = a.get(who, "/profiles/alex/gaps?lang=en").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    Ok(v)
}

async fn due(a: &App, who: &str) -> anyhow::Result<Value> {
    let (s, v) = a.get(who, "/profiles/alex/due?lang=en").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    Ok(v)
}

/// How many claim gaps each document lists: (gaps, due), under `list`.
async fn listed(a: &App, list: &str) -> anyhow::Result<(usize, usize)> {
    let count = |doc: &Value, field: &str, wanted: &str| {
        doc[list]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i[field] == wanted)
            .count()
    };
    Ok((
        count(&gaps(a, "alex").await?, "key", &KEY[4..]),
        count(&due(a, "alex").await?, "key", KEY),
    ))
}

async fn decide(a: &App, who: &str) -> anyhow::Result<StatusCode> {
    let body = json!({"kind": "dismiss", "reason": "I have it on paper"});
    Ok(a.post(who, &format!("/profiles/alex/due/{KEY}/decision"), Some(body))
        .await?
        .0)
}

async fn undo(a: &App, who: &str) -> anyhow::Result<StatusCode> {
    let req = Request::delete(format!("/profiles/alex/due/{KEY}/decision"))
        .header(header::COOKIE, a.cookie(who).await?)
        .body(Body::empty())?;
    Ok(a.send(req).await?.0)
}

async fn grant_sam(a: &App, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

async fn set(a: &App, sql: &'static str, id: Uuid) -> R {
    sqlx::query(sql).bind(id).execute(&a.rt.pool).await?;
    Ok(())
}

/// What the health row of the connection says to `who`.
async fn shown_switch(a: &App, who: &str, source: Uuid) -> anyhow::Result<Value> {
    let (_, v) = a.get(who, &format!("/inboxes/{source}/health")).await?;
    Ok(v["claim_prompts"].clone())
}

#[tokio::test]
async fn an_unmatched_claim_is_one_prompt_once_turned_on_and_a_decision_holds() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    pull(&a, source, &[claim("a", json!({}))]).await?;
    // off by default: nothing on either list, and nothing to decide about
    let (gaps_before, due_before) = (gaps(&a, "alex").await?, due(&a, "alex").await?);
    assert_eq!(listed(&a, "items").await?, (0, 0));
    assert_eq!(decide(&a, "alex").await?, StatusCode::NOT_FOUND);

    let (s, v) = turn(&a, "alex", source, true).await?;
    assert_eq!((s, v), (StatusCode::OK, json!({"id": source, "claim_prompts": true})));
    assert_eq!(listed(&a, "items").await?, (1, 1));
    let doc = gaps(&a, "alex").await?;
    let it = &doc["items"][0];
    assert_eq!(it["rule"], "claim_without_report", "{doc}");
    assert_eq!(it["provider"], "North Clinic");
    assert!(it["title"].as_str().is_some_and(|t| t.contains("2025-11-10")), "{it}");
    assert!(it.get("letter").is_none(), "{it}");
    let on_due = due(&a, "alex").await?;
    for (doc, before, hash) in [
        (&doc, &gaps_before, "gaps_hash"),
        (&on_due, &due_before, "prevention_hash"),
    ] {
        assert!(!doc.to_string().contains("Z00.00"), "a diagnosis code: {doc}");
        assert!(doc[hash].is_string());
        assert_eq!(doc[hash], before[hash], "the hash tells that a claim exists");
    }
    // the Due list keeps the provider's name out, as for the other gaps
    assert!(!on_due.to_string().contains("North Clinic"), "{on_due}");
    // a claim has no letter
    let (s, _) = a
        .get("alex", "/profiles/alex/gaps/claim:2025-11-10/letter.pdf?lang=en")
        .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // no clinical fact came of it
    assert_eq!(a.count("select count(*) from encounter").await?, 0);

    // one dismissal holds over a new pull with the claim beside a second copy
    assert_eq!(decide(&a, "alex").await?, StatusCode::CREATED);
    assert_eq!(
        (listed(&a, "items").await?, listed(&a, "hidden").await?),
        ((0, 0), (1, 1))
    );
    pull(&a, source, &[claim("a", json!({})), claim("b", json!({}))]).await?;
    assert_eq!(
        (listed(&a, "items").await?, listed(&a, "hidden").await?),
        ((0, 0), (1, 1))
    );
    assert_eq!(undo(&a, "alex").await?, StatusCode::OK);
    assert_eq!(listed(&a, "items").await?, (1, 1));
    // the audit log names neither the claim nor its day
    let named = a
        .count("select count(*) from audit_event where row_to_json(audit_event)::text like '%claim:2025%'")
        .await?;
    assert_eq!(named, 0);
    let audited = a
        .count("select count(*) from audit_event where args_summary in ('dismiss gap:claim', 'undo gap:claim')")
        .await?;
    assert_eq!(audited, 2);

    // off again: as before
    assert_eq!(turn(&a, "alex", source, false).await?.0, StatusCode::OK);
    assert_eq!(listed(&a, "items").await?, (0, 0));
    Ok(())
}

#[tokio::test]
async fn a_matched_a_duplicated_and_a_reversed_claim() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    let reversal = json!({"payment": {"amount": {"value": -80, "currency": "USD"}}});
    pull(&a, source, &[claim("a", json!({})), claim("r", reversal)]).await?;
    assert_eq!(listed(&a, "items").await?, (0, 0), "reversed");
    // the control: the same claim, sent twice and not reversed, is one prompt
    pull(&a, source, &[claim("a", json!({})), claim("a", json!({}))]).await?;
    assert_eq!(listed(&a, "items").await?, (1, 1), "duplicated");
    // the report arrives, with the provider's name and a later date
    let report: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type, \
         collected_at, provider_name) values ($1, $2, decode(repeat('ab', 32), 'hex'), 'visit.pdf', \
         'application/pdf', 10, 'other', '2025-11-20T00:00:00Z', 'North Clinic') returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(listed(&a, "items").await?, (0, 0), "a report on file");
    set(&a, "update document set status = 'retracted' where id = $1", report).await?;
    assert_eq!(listed(&a, "items").await?, (1, 1), "the report was removed");
    // the visit itself, typed by hand
    let visit = json!({"period_start": "2025-11-10T09:30:00Z", "reason_text": "Right knee pain",
                       "provider_name": "North Clinic"});
    let (s, v) = a.post("alex", "/profiles/alex/records/visit", Some(visit)).await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(listed(&a, "items").await?, (0, 0), "a visit on file");
    Ok(())
}

/// Sam may read and change alex's records, but not the sensitive ones, so not the file of the claims.
#[tokio::test]
async fn a_reader_who_may_not_open_the_claims_sees_no_trace_of_them() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    pull(&a, source, &[claim("a", json!({}))]).await?;
    let plain = ["read:summary", "read:labs", "read:records"];
    grant_sam(&a, &plain).await?;
    let before = (gaps(&a, "sam").await?, due(&a, "sam").await?);
    turn(&a, "alex", source, true).await?;
    assert_eq!(listed(&a, "items").await?, (1, 1), "the control: alex sees it");
    assert_eq!((gaps(&a, "sam").await?, due(&a, "sam").await?), before);
    // neither a decision nor an undo tells that alex has one
    assert_eq!(decide(&a, "sam").await?, StatusCode::NOT_FOUND);
    assert_eq!(undo(&a, "sam").await?, StatusCode::NOT_FOUND);
    assert_eq!(decide(&a, "alex").await?, StatusCode::CREATED);
    assert_eq!((gaps(&a, "sam").await?, due(&a, "sam").await?), before);
    assert_eq!(undo(&a, "sam").await?, StatusCode::NOT_FOUND);
    assert_eq!(listed(&a, "hidden").await?, (1, 1), "sam's undo changed nothing");
    // the reverse: with read:sensitive sam sees it, and the decision about it
    grant_sam(&a, &[&plain[..], &["read:sensitive"]].concat()).await?;
    assert_eq!(gaps(&a, "sam").await?["hidden"][0]["key"], KEY[4..]);
    assert_eq!(undo(&a, "sam").await?, StatusCode::OK);
    Ok(())
}

/// A claims file that cannot be read is told to who may open it. Everybody else gets the answer they had
/// before the switch, also when their right ends while the file is read.
#[tokio::test]
async fn a_claims_file_that_does_not_read_is_told_only_to_who_may_open_it() -> R {
    let mut a = app().await?;
    let source = connection(&a).await?;
    pull_file(&a, source, r#"{"entry": 3}"#, Some(CLAIMS_ANSWERED)).await?;
    let plain = ["read:summary", "read:labs", "read:records"];
    let all = [&plain[..], &["read:sensitive"]].concat();
    grant_sam(&a, &plain).await?;
    let sam_before = (gaps(&a, "sam").await?, due(&a, "sam").await?);
    let before = (gaps(&a, "alex").await?, due(&a, "alex").await?);
    assert!(before.0.get("claims_unread").is_none() && before.1.get("claims_unread").is_none());

    turn(&a, "alex", source, true).await?;
    for (mut doc, before) in [
        (gaps(&a, "alex").await?, &before.0),
        (due(&a, "alex").await?, &before.1),
    ] {
        assert_eq!(doc["claims_unread"], true, "{doc}");
        // it is all that differs
        if let Some(m) = doc.as_object_mut() {
            m.shift_remove("claims_unread");
        }
        assert_eq!(&doc, before);
    }
    assert_eq!((gaps(&a, "sam").await?, due(&a, "sam").await?), sam_before);
    grant_sam(&a, &all).await?;
    assert_eq!(gaps(&a, "sam").await?["claims_unread"], true, "the reverse");

    // a file that does read, and the switch off
    pull(&a, source, &[claim("a", json!({}))]).await?;
    assert!(gaps(&a, "alex").await?.get("claims_unread").is_none());
    assert_eq!(listed(&a, "items").await?, (1, 1));
    pull_file(&a, source, r#"{"entry": 3}"#, Some(CLAIMS_ANSWERED)).await?;
    assert_eq!(due(&a, "alex").await?["claims_unread"], true);
    turn(&a, "alex", source, false).await?;
    assert!(due(&a, "alex").await?.get("claims_unread").is_none());

    // the right ends while the file is read
    turn(&a, "alex", source, true).await?;
    a.on_one_connection().await?;
    for uri in ["/profiles/alex/gaps?lang=en", "/profiles/alex/due?lang=en"] {
        for (left, told) in [(&all[..], true), (&plain[..], false)] {
            grant_sam(&a, &all).await?;
            let turn = ONE_FILE.acquire().await?;
            let mut request = std::pin::pin!(a.get("sam", uri));
            let early = tokio::time::timeout(std::time::Duration::from_secs(2), request.as_mut()).await;
            assert!(early.is_err(), "{uri} did not wait for its turn");
            grant_sam(&a, left).await?;
            drop(turn);
            let (s, doc) = request.await?;
            assert_eq!(s, StatusCode::OK, "{doc}");
            assert_eq!(doc.get("claims_unread").is_some(), told, "{uri}: {doc}");
        }
    }
    Ok(())
}

/// The newest pull counts, and only while it is on file, on an enabled connection.
#[tokio::test]
async fn a_removed_pull_and_a_switched_off_connection_give_no_prompt() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    pull(&a, source, &[claim("a", json!({}))]).await?;
    assert_eq!(listed(&a, "items").await?, (1, 1));
    set(&a, "update source set enabled = false where id = $1", source).await?;
    assert_eq!(listed(&a, "items").await?, (0, 0), "switched off");
    set(&a, "update source set enabled = true where id = $1", source).await?;
    assert_eq!(listed(&a, "items").await?, (1, 1));
    let newest = pull(&a, source, &[claim("n", json!({}))]).await?;
    assert_eq!(listed(&a, "items").await?, (1, 1));
    set(&a, "update document set status = 'retracted' where id = $1", newest).await?;
    assert_eq!(
        listed(&a, "items").await?,
        (0, 0),
        "removed, and the older pull does not stand in"
    );
    Ok(())
}

/// A pull whose claim search failed leaves the prompts of the one before it. An empty answer clears them,
/// though its file has the same bytes as the file of the failed one.
#[tokio::test]
async fn a_pull_without_the_claims_answer_keeps_the_prompts_and_an_empty_answer_clears_them() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    pull(&a, source, &[claim("a", json!({}))]).await?;
    assert_eq!(listed(&a, "items").await?, (1, 1));
    let failed = pull_marked(&a, source, &[], None).await?;
    assert_eq!(listed(&a, "items").await?, (1, 1), "the claim search failed");
    let empty = pull(&a, source, &[]).await?;
    assert_eq!(empty, failed, "one file, two arrivals");
    assert_eq!(listed(&a, "items").await?, (0, 0), "no claims any more");
    pull(&a, source, &[claim("a", json!({}))]).await?;
    assert_eq!(listed(&a, "items").await?, (1, 1));
    pull_marked(&a, source, &[], None).await?;
    assert_eq!(
        listed(&a, "items").await?,
        (1, 1),
        "failed again, with a file that was once an answer"
    );
    Ok(())
}

/// Of two pulls that arrived at one moment the later file counts, whatever their ids are.
#[tokio::test]
async fn two_pulls_of_one_moment_have_a_fixed_order() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    let pharmacy = json!({"type": {"coding": [{"code": "pharmacy"}]}});
    // an order by id would pass one round by chance, and hardly all of them
    for i in 0..8 {
        let first = pull(&a, source, &[claim(&format!("a{i}"), json!({}))]).await?;
        assert_eq!(listed(&a, "items").await?, (1, 1), "the control of round {i}");
        let second = pull(&a, source, &[claim(&format!("p{i}"), pharmacy.clone())]).await?;
        sqlx::query(
            "update document_source set received_at = '2020-01-01T00:00:00Z'::timestamptz + make_interval(days => $2) \
             where document_id = any($1)",
        )
        .bind(vec![first, second])
        .bind(i)
        .execute(&a.rt.pool)
        .await?;
        assert_eq!(listed(&a, "items").await?, (0, 0), "round {i}");
    }
    Ok(())
}

/// The claim has the day as printed where the visit was, and a record an instant: an evening visit in
/// America is on the next day in UTC, a morning one in Asia on the day before.
#[tokio::test]
async fn a_record_counts_on_every_local_day_its_instant_can_have() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    pull(&a, source, &[claim("a", json!({}))]).await?;
    let pid = a.family.profile("alex");
    for (at, prompts) in [
        ("2025-11-10T09:30:00Z", 0),
        ("2025-11-11T03:30:00Z", 0),
        ("2025-11-09T23:00:00Z", 0),
        // no place on Earth had the 10th then
        ("2025-11-11T12:00:00Z", 1),
        ("2025-11-09T09:30:00Z", 1),
        ("2025-11-12T03:30:00Z", 1),
        ("2025-11-08T23:00:00Z", 1),
    ] {
        let visit = json!({"period_start": at, "reason_text": "Right knee pain", "provider_name": "North Clinic"});
        let (s, v) = a.post("alex", "/profiles/alex/records/visit", Some(visit)).await?;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        assert_eq!(listed(&a, "items").await?, (prompts, prompts), "a visit at {at}");
        // a stored visit never changes, so the next case has its own
        set(
            &a,
            "update encounter set status = 'retracted' where profile_id = $1 and status = 'current'",
            pid,
        )
        .await?;
        assert_eq!(listed(&a, "items").await?, (1, 1), "the visit at {at} was removed");
    }
    // a document that names no provider counts on the day itself only
    let report: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
         values ($1, $2, decode(repeat('ab', 32), 'hex'), 'visit.pdf', 'application/pdf', 10, 'other') returning id",
    )
    .bind(a.family.household_id)
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?;
    for (at, prompts) in [
        ("2025-11-11T03:30:00Z", 0),
        ("2025-11-09T23:00:00Z", 0),
        ("2025-11-12T03:30:00Z", 1),
        ("2025-11-08T23:00:00Z", 1),
    ] {
        sqlx::query("update document set collected_at = $2::text::timestamptz where id = $1")
            .bind(report)
            .bind(at)
            .execute(&a.rt.pool)
            .await?;
        assert_eq!(listed(&a, "items").await?, (prompts, prompts), "a document of {at}");
    }
    Ok(())
}

/// A request that waits for its turn to read a file holds no database connection, and a right that ends
/// meanwhile counts: the answer checks the access again.
#[tokio::test]
async fn a_waiting_read_holds_no_connection_and_the_access_is_checked_after_it() -> R {
    let mut a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    pull(&a, source, &[claim("a", json!({}))]).await?;
    a.on_one_connection().await?;
    let plain = ["read:summary", "read:labs", "read:records"];
    let all = [&plain[..], &["read:sensitive"]].concat();
    for uri in ["/profiles/alex/gaps?lang=en", "/profiles/alex/due?lang=en"] {
        for (left, shown) in [(&all[..], true), (&plain[..], false)] {
            grant_sam(&a, &all).await?;
            let turn = ONE_FILE.acquire().await?;
            let mut request = std::pin::pin!(a.get("sam", uri));
            let early = tokio::time::timeout(std::time::Duration::from_secs(2), request.as_mut()).await;
            assert!(early.is_err(), "{uri} did not wait for its turn");
            // the pool has one connection, so this fails while the request holds it
            grant_sam(&a, left).await?;
            drop(turn);
            let (s, doc) = request.await?;
            assert_eq!(s, StatusCode::OK, "{doc}");
            assert_eq!(doc.to_string().contains("claim:2025-11-10"), shown, "{uri}: {doc}");
        }
    }
    Ok(())
}

/// The log of alex's profile, and who is in it, as `who` sees them.
async fn log(a: &App, who: &str) -> anyhow::Result<(Value, Value)> {
    let (s, rows) = a.get(who, "/audit?profile=alex").await?;
    assert_eq!(s, StatusCode::OK, "{rows}");
    let (s, actors) = a.get(who, "/audit/who?profile=alex").await?;
    assert_eq!(s, StatusCode::OK, "{actors}");
    Ok((rows, actors))
}

fn log_rows(log: &(Value, Value), args: &str) -> usize {
    let rows = log.0["items"].as_array().into_iter().flatten();
    rows.filter(|r| r["args_summary"].as_str().is_some_and(|s| s.contains(args)))
        .count()
}

/// Sam manages alex's profile too. The log shows a decision about a claim gap to the managers who may
/// open the claims, and a decision about another gap to both.
#[tokio::test]
async fn the_log_shows_a_decision_about_a_claim_gap_to_who_may_open_the_claims() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    pull(&a, source, &[claim("a", json!({}))]).await?;
    let visit = json!({"period_start": "2025-08-05T09:30:00Z", "reason_text": "Right knee pain",
                       "provider_name": "Vega"});
    let (s, v) = a.post("alex", "/profiles/alex/records/visit", Some(visit)).await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let on_due = due(&a, "alex").await?;
    let other = on_due["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["key"].as_str())
        .find(|k| k.starts_with("gap:visit:"))
        .ok_or_else(|| anyhow::anyhow!("no gap of the visit: {on_due}"))?;
    let body = json!({"kind": "dismiss", "reason": "I have it on paper"});
    let (s, v) = a
        .post("alex", &format!("/profiles/alex/due/{other}/decision"), Some(body))
        .await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");

    let plain = ["read:summary", "read:labs", "read:records"];
    let all = [&plain[..], &["read:sensitive"]].concat();
    grant_sam(&a, &plain).await?;
    sqlx::query("update profile_grant set role = 'owner' where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let before = log(&a, "sam").await?;
    assert_eq!(log_rows(&before, "dismiss gap:visit:"), 1, "the control: {before:?}");
    assert_eq!(decide(&a, "alex").await?, StatusCode::CREATED);
    assert_eq!(undo(&a, "alex").await?, StatusCode::OK);
    // the rows, the counts and the times
    assert_eq!(log(&a, "sam").await?, before);
    let (_, page) = a.get("sam", "/audit?profile=alex&limit=1").await?;
    assert_eq!(page["items"][0], before.0["items"][0], "a page is as full as before");
    assert_eq!(page["next_before"], before.0["items"][0]["id"]);
    assert_eq!(log_rows(&log(&a, "alex").await?, " gap:claim"), 2);

    // with the right, sam sees them and decides too; without it again, not even sam's own row stays
    set_scopes(&a, &all).await?;
    assert_eq!(decide(&a, "sam").await?, StatusCode::CREATED);
    assert_eq!(log_rows(&log(&a, "sam").await?, " gap:claim"), 3);
    set_scopes(&a, &plain).await?;
    assert_eq!(log(&a, "sam").await?, before);
    Ok(())
}

/// Change what sam reads of alex and keep the role.
async fn set_scopes(a: &App, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn only_a_manager_turns_the_prompts_on_and_only_for_blue_button() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    assert_eq!(shown_switch(&a, "alex", source).await?, json!(false));
    assert_eq!(turn(&a, "sam", source, true).await?.0, StatusCode::FORBIDDEN);
    assert_eq!(
        shown_switch(&a, "alex", source).await?,
        json!(false),
        "a refused change"
    );
    assert_eq!(turn(&a, "alex", source, true).await?.0, StatusCode::OK);
    assert_eq!(shown_switch(&a, "alex", source).await?, json!(true));
    assert_eq!(
        shown_switch(&a, "sam", source).await?,
        Value::Null,
        "a viewer is not told"
    );
    let audited = a
        .count("select count(*) from audit_event where action = 'connector.claim_prompts' and args_summary = 'on=true'")
        .await?;
    assert_eq!(audited, 1);
    let smart: Uuid = sqlx::query_scalar(
        "insert into source (household_id, profile_id, kind, label) values ($1, $2, 'smart', 'LabNorte') returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(turn(&a, "alex", smart, true).await?.0, StatusCode::NOT_FOUND);
    assert_eq!(turn(&a, "alex", Uuid::nil(), true).await?.0, StatusCode::NOT_FOUND);
    Ok(())
}

/// Alex's prompts are on, and alex dismissed a gap of a visit, then a claim gap, and took the second one
/// back: one row of the log for any manager, and two for those who may open the claims.
async fn decided() -> anyhow::Result<App> {
    let a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    pull(&a, source, &[claim("a", json!({}))]).await?;
    let visit = json!({"period_start": "2025-08-05T09:30:00Z", "reason_text": "Right knee pain",
                       "provider_name": "Vega"});
    let (s, v) = a.post("alex", "/profiles/alex/records/visit", Some(visit)).await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let on_due = due(&a, "alex").await?;
    let items = on_due["items"].as_array().into_iter().flatten();
    let other = items
        .filter_map(|i| i["key"].as_str())
        .find(|k| k.starts_with("gap:visit:"))
        .ok_or_else(|| anyhow::anyhow!("no gap of the visit: {on_due}"))?;
    let uri = format!("/profiles/alex/due/{other}/decision");
    let body = json!({"kind": "dismiss", "reason": "I have it on paper"});
    let (s, v) = a.post("alex", &uri, Some(body)).await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(decide(&a, "alex").await?, StatusCode::CREATED);
    assert_eq!(undo(&a, "alex").await?, StatusCode::OK);
    Ok(a)
}

/// What a manager reads who may not open the claims.
const NO_CLAIMS: [&str; 3] = ["read:summary", "read:labs", "read:records"];

/// Give `who` the role of an owner of alex's profile, with these categories.
async fn own(a: &App, who: &str, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set role = 'owner', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user(who))
        .bind(a.family.profile("alex"))
        .bind(categories)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// The log inside the archive of alex's profile that `who` gets.
async fn archived_log(a: &App, who: &str) -> anyhow::Result<String> {
    let mut c = a.conn().await?;
    let pid = a.family.profile("alex");
    let principal = Principal::session(a.family.user(who), a.family.household_id);
    let reach = ExportReach::of(&effective_permission(&mut c, &principal, pid).await?);
    let mut out = Cursor::new(Vec::new());
    export_profile_for(&mut c, &a.rt.blobs, pid, &mut out, "zip", reach).await?;
    let mut log = String::new();
    zip::ZipArchive::new(out)?
        .by_name("ownhealth/audit_event.ndjson")?
        .read_to_string(&mut log)?;
    Ok(log)
}

#[tokio::test]
async fn the_log_in_an_export_leaves_out_a_decision_about_a_claim_gap() -> R {
    let a = decided().await?;
    own(&a, "sam", &NO_CLAIMS).await?;
    let narrow = archived_log(&a, "sam").await?;
    assert_eq!(narrow.matches("dismiss gap:visit:").count(), 1, "the control: {narrow}");
    assert_eq!(narrow.matches("gap:claim").count(), 0, "{narrow}");
    let full = archived_log(&a, "alex").await?;
    assert_eq!(full.matches(" gap:claim").count(), 2, "the control: {full}");
    Ok(())
}

/// How many decisions the access log over MCP lists for a token of `who` with every scope they have.
/// Its entries name the tool and no arguments, so a decision about a claim gap would show as one more.
async fn decisions_over_mcp(a: &App, who: &str) -> anyhow::Result<usize> {
    let uri = "ownhealth://profile/alex/access-log";
    let mut c = a.conn().await?;
    let token = create_token(
        &mut c,
        &TokenIn {
            user_id: a.family.user(who),
            label: "agent",
            profile_ids: vec![a.family.profile("alex")],
            scopes: all_scopes().into_iter().collect(),
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    drop(c);
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "resources/read", "params": {"uri": uri, "_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}}}});
    let req = Request::post("/mcp")
        .header(header::HOST, "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {}", token.plaintext))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "resources/read")
        .header("mcp-name", uri)
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let answer: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 24).await?)?;
    let text = answer["result"]["contents"][0]["text"].as_str();
    let log: Value = serde_json::from_str(text.ok_or_else(|| anyhow::anyhow!("no log: {answer}"))?)?;
    let entries = log["entries"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("no entries: {log}"))?;
    Ok(entries.iter().filter(|e| e["tool"] == "due").count())
}

#[tokio::test]
async fn the_access_log_over_mcp_leaves_out_a_decision_about_a_claim_gap() -> R {
    let a = decided().await?;
    assert_eq!(decisions_over_mcp(&a, "alex").await?, 3, "the control");
    own(&a, "sam", &NO_CLAIMS).await?;
    assert_eq!(decisions_over_mcp(&a, "sam").await?, 1, "the visit's decision only");
    Ok(())
}

/// How many calls of the tool `due` the session report counts for alex, who owns the household.
async fn reported(a: &App) -> anyhow::Result<i64> {
    let (s, report) = a.get("alex", "/mcp/session-report").await?;
    assert_eq!((s, &report["enabled"]), (StatusCode::OK, &json!(true)), "{report}");
    let sessions = report["sessions"].as_array().into_iter().flatten();
    let tools = sessions.flat_map(|s| s["tools"].as_array().into_iter().flatten());
    Ok(tools
        .filter(|t| t["tool"] == "due")
        .filter_map(|t| t["calls"].as_i64())
        .sum())
}

/// No tool decides about a gap today. The rows are what one would leave, so that the report does not
/// count such a call for a person who may not open the claims.
#[tokio::test]
async fn the_session_report_leaves_out_a_decision_about_a_claim_gap() -> R {
    let a = app().await?;
    sqlx::query(
        "insert into household_setting (household_id, key, value) values ($1, $2, 'true'::jsonb) \
         on conflict (household_id, key) do update set value = 'true'::jsonb",
    )
    .bind(a.family.household_id)
    .bind(ownhealth_mcp::tools::SESSION_REPORT_SETTING)
    .execute(&a.rt.pool)
    .await?;
    let mut c = a.conn().await?;
    let token_id = Some(Uuid::new_v4());
    for args in ["dismiss gap:visit:2025-08-05:vega", "dismiss gap:claim"] {
        let call = AuditEvent {
            actor_id: Some(a.family.user("alex")),
            token_id,
            tool: Some("due".into()),
            profile_id: Some(a.family.profile("alex")),
            resource_type: Some("prevention_decision".into()),
            args_summary: Some(args.into()),
            not_assessed_n: Some(0),
            arg_bytes: Some(40),
            ..AuditEvent::new("token", "mcp", "tools/call:due")
        };
        write_audit(&mut c, &call).await?;
    }
    drop(c);
    assert_eq!(reported(&a).await?, 2, "the control");
    own(&a, "alex", &NO_CLAIMS).await?;
    assert_eq!(reported(&a).await?, 1, "the visit's decision only");
    Ok(())
}

/// Emergency access never holds `read:sensitive`, and what it adds does not join the caller's own
/// `read:sensitive`. So it opens the gaps, and says nothing of a claim there or on the Due list.
#[tokio::test]
async fn emergency_access_opens_the_gaps_and_no_claim_prompt() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    pull(&a, source, &[claim("a", json!({}))]).await?;
    grant_sam(&a, &["read:summary", "read:sensitive"]).await?;
    let (s, v) = a.get("sam", "/profiles/alex/gaps?lang=en").await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "the control, without the request: {v}");
    sqlx::query(
        "insert into break_glass_request (profile_id, contact_user_id, categories, reason, requested_at, \
         activates_at, owner_feed_at, status, activated_at, expires_at) values ($1, $2, array['read:records'], \
         'Synthetic reason', now() - interval '3 days', now() - interval '1 day', now() - interval '2 days', \
         'active', now() - interval '1 day', now() + interval '13 days')",
    )
    .bind(a.family.profile("alex"))
    .bind(a.family.user("sam"))
    .execute(&a.rt.pool)
    .await?;
    for doc in [gaps(&a, "sam").await?, due(&a, "sam").await?] {
        assert!(!doc.to_string().contains(&KEY[4..]), "{doc}");
    }
    assert_eq!(listed(&a, "items").await?, (1, 1), "the control: alex sees it");
    let used = "select count(*) from audit_event where action = 'break_glass.use' and tool like '%/gaps'";
    assert_eq!(a.count(used).await?, 1, "the owner is told of the read");
    // it only reads: a decision needs sam's own grant
    assert_eq!(decide(&a, "sam").await?, StatusCode::FORBIDDEN);
    assert_eq!(a.count("select count(*) from prevention_decision").await?, 0);
    Ok(())
}

/// The time of one read of the gaps when the newest pull is as large as a pull can be. It has no limit
/// to fail at: `cargo test -p ownhealth-api --release --test claim_gaps -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "perf: reads a synthetic file of 128 MiB"]
async fn the_time_of_a_read_of_the_largest_pull() -> R {
    let a = app().await?;
    let source = connection(&a).await?;
    turn(&a, "alex", source, true).await?;
    let first = pull(&a, source, &[claim("a", json!({}))]).await?;
    // claims of about 16 KiB, most of it lines of the bill that the reader passes over
    let line = json!({"sequence": 1, "productOrService": {"coding": [{"system": "urn:example", "code": "X1"}]}});
    let mut file = String::from(r#"{"resourceType":"Bundle","type":"collection","entry":["#);
    for i in 0.. {
        let day = format!("20{:02}-{:02}-{:02}", 16 + i % 10, 1 + i / 10 % 12, 1 + i / 120 % 28);
        let period = json!({"start": day, "end": day});
        let changes = json!({"billablePeriod": period, "item": vec![&line; 160]});
        let entry = json!({"resource": claim(&format!("c{i}"), changes)}).to_string();
        if file.len() + entry.len() + 3 > 128 << 20 {
            break;
        }
        if i > 0 {
            file.push(',');
        }
        file.push_str(&entry);
    }
    file.push_str("]}");
    let owner = BlobOwner::Profile(a.family.profile("alex"));
    let sha = a.rt.blobs.put_bytes(owner, file.as_bytes())?;
    sqlx::query("update document set blob_sha256 = decode($2, 'hex'), size_bytes = $3 where id = $1")
        .bind(first)
        .bind(&sha)
        .bind(i64::try_from(file.len())?)
        .execute(&a.rt.pool)
        .await?;
    let start = std::time::Instant::now();
    let doc = gaps(&a, "alex").await?;
    let took = start.elapsed();
    let prompts = doc.to_string().matches("claim_without_report").count();
    println!(
        "MEASURED {:.1} s for one read of the gaps, a file of {} bytes, {prompts} prompts",
        took.as_secs_f64(),
        file.len()
    );
    assert!(prompts > 0, "the file was not read");
    Ok(())
}
