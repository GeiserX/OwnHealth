//! Lane I: `api/review.py` (tests/security/test_review_scoping.py and the review parts of
//! tests/test_app.py): accept never writes outside the item's profile, held payloads follow the
//! read scopes, and the request validation answers as FastAPI did.

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app, item, lab_document};
use ownhealth_core::documents::{DigestKey, NewDocument, create_document};
use ownhealth_core::review::{ItemQuery, ReviewItemIn, create_item};
use ownhealth_core::sources::{NewSource, create_source};
use ownhealth_ingest_structured::fhir::import_pull;
use ownhealth_mcp::review_shown::Scan;
use serde_json::{Value, json};
use uuid::Uuid;

async fn count(a: &App, table: &str, pid: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select count(*) from {table} where profile_id = $1"
    )))
    .bind(pid)
    .fetch_one(&a.rt.pool)
    .await?)
}

async fn status_of(a: &App, id: Uuid) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar("select status from review_item where id = $1")
        .bind(id)
        .fetch_one(&a.rt.pool)
        .await?)
}

#[tokio::test]
async fn test_accept_edits_cannot_move_a_fact_to_another_profile() -> R {
    let a = app().await?;
    let f = &a.family;
    let sam = f.profile("sam"); // alex is only a viewer on sam
    let cand = item(&a, "alex", "candidate_row", None, json!({})).await?;
    let alex = f.profile("alex").to_string();
    let fhir = item(
        &a,
        "alex",
        "fhir_unmapped",
        Some(json!({
            "projection": "record",
            "record_kind": "condition",
            "record": {"profile_id": alex, "text": "Planted condition"},
            "src": {"kind": "fhir_import", "profile_id": alex, "import_ref": "bundle#1"},
        })),
        json!({}),
    )
    .await?;
    for id in [cand, fhir] {
        let (s, v) = a
            .post(
                "alex",
                &format!("/review/{id}/accept"),
                Some(json!({"edits": {"profile_id": sam}})),
            )
            .await?;
        assert_eq!(s, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["detail"]["code"], "conflict");
    }
    assert_eq!(count(&a, "observation", sam).await?, 0);
    assert_eq!(count(&a, "condition", sam).await?, 0);
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{cand}/accept"),
            Some(json!({"edits": {"value_num": "98"}})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(count(&a, "observation", f.profile("alex")).await?, 1);
    Ok(())
}

/// A page that never saw the answer to an edit can send it again. An item is accepted only while it is open, so two
/// requests side by side store one result, a later one with another value does not change it, and the item then
/// names who decided it. The two requests need not overlap, so this says nothing about how they wait for each other.
#[tokio::test]
async fn an_edit_that_is_sent_again_is_stored_once() -> R {
    let a = app().await?;
    let id = item(&a, "alex", "candidate_row", None, json!({})).await?;
    let path = format!("/review/{id}/accept");
    let edit = Some(json!({"edits": {"value_num": "98"}}));
    let (first, second) = tokio::try_join!(a.post("alex", &path, edit.clone()), a.post("alex", &path, edit))?;
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT], "{first:?} {second:?}");
    let other = Some(json!({"edits": {"value_num": "97"}}));
    let (s, v) = a.post("alex", &path, other).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["detail"]["code"], "conflict");

    let values: Vec<String> =
        sqlx::query_scalar("select trim_scale(value_num)::text from observation where profile_id = $1")
            .bind(a.family.profile("alex"))
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(values, ["98"]);
    let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "accepted");
    assert_eq!(v["decided_by"], json!(a.family.user("alex")));
    Ok(())
}

/// An import without an id of its own is keyed by the start of its file's digest. A held result repeats that key, and
/// the card shows it to nobody (#599).
#[tokio::test]
async fn a_held_result_does_not_name_its_file_by_the_digest() -> R {
    const START: &str = "0123456789ab";
    let a = app().await?;
    let mut held = Vec::new();
    let digest = START.repeat(6)[..64].to_string();
    let mut bundles = DigestKey::ALL.map(|key| key.of(&digest)).to_vec();
    bundles.push("urn:labnorte".to_string());
    for bundle in bundles {
        let id = item(&a, "alex", "candidate_row", None, json!({})).await?;
        let (cited, report) = (
            format!("{bundle}/Observation/1"),
            format!("{bundle}/DiagnosticReport/1"),
        );
        sqlx::query(
            "update review_item set payload = payload || jsonb_build_object( \
             'src', payload->'src' || jsonb_build_object('import_ref', $2::text, 'fhir_bundle_key', $3::text), \
             'observation', payload->'observation' || jsonb_build_object('report_key', $4::text)) where id = $1",
        )
        .bind(id)
        .bind(&cited)
        .bind(&bundle)
        .bind(&report)
        .execute(&a.rt.pool)
        .await?;
        held.push((id, cited, report));
    }
    let (status, list) = a.get("alex", "/review?profile=alex&status=open").await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    let listed = list["items"].as_array().cloned().unwrap_or_default();
    for (n, (id, cited, report)) in held.iter().enumerate() {
        let (status, one) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(status, StatusCode::OK, "{one}");
        let in_list = listed
            .iter()
            .find(|i| i["id"] == json!(id))
            .cloned()
            .unwrap_or_default();
        // an id that the sender gave stays
        let shown = |v: &String| if n + 1 == held.len() { json!(v) } else { Value::Null };
        for (place, card) in [("list", in_list), ("item", one)] {
            assert_eq!(card["id"], json!(id), "{place}");
            assert_eq!(
                card["payload"]["observation"]["report_key"],
                shown(report),
                "{place}: {card}"
            );
            assert_eq!(card["payload"]["src"]["import_ref"], shown(cited), "{place}: {card}");
            assert!(!card.to_string().contains(START), "{place}: {card}");
        }
    }
    // the accepted result keeps its key: the draws are grouped by it
    let (status, done) = a
        .post("alex", &format!("/review/{}/accept", held[0].0), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{done}");
    let keys: Vec<Option<String>> = sqlx::query_scalar("select report_key from observation where profile_id = $1")
        .bind(a.family.profile("alex"))
        .fetch_all(&a.rt.pool)
        .await?;
    assert_eq!(keys, [Some(held[0].2.clone())]);
    Ok(())
}

#[tokio::test]
async fn cr287_ungranted_proposal_accept_returns_404_without_waiting_for_the_row() -> R {
    let a = app().await?;
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let proposal = item(
        &a,
        "alex",
        "agent_proposal",
        Some(json!({"kind": "observations"})),
        json!({}),
    )
    .await?;
    let unknown = a
        .post("sam", &format!("/review/{}/accept", Uuid::new_v4()), Some(json!({})))
        .await?;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{unknown:?}");

    let mut refresh = a.rt.pool.begin().await?;
    sqlx::query("update review_item set payload = $2 where id = $1")
        .bind(proposal)
        .bind(json!({"kind": "observations", "rows": []}))
        .execute(&mut *refresh)
        .await?;
    let path = format!("/review/{proposal}/accept");
    let denied = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        a.post("sam", &path, Some(json!({}))),
    )
    .await;
    refresh.rollback().await?;

    assert_eq!(denied.expect("ungranted caller waited for the proposal lock")?, unknown);
    Ok(())
}

#[tokio::test]
async fn test_document_identity_target_needs_import() -> R {
    let a = app().await?;
    let payload = json!({"suggested_profile_id": a.family.profile("sam").to_string()});
    let id = item(&a, "alex", "document_identity", Some(payload), json!({})).await?;
    let (s, v) = a.post("alex", &format!("/review/{id}/accept"), Some(json!({}))).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(status_of(&a, id).await?, "open");
    Ok(())
}

#[tokio::test]
async fn test_document_identity_rejects_non_string_destination_edits() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let lucia = a.family.profile("lucia");
    let mut tx = a.rt.pool.begin().await?;
    let (doc, _) = lab_document(&mut tx, &a, "alex").await?;
    let id = create_item(
        &mut tx,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(alex),
            document_id: Some(doc),
            kind: "document_identity".into(),
            payload: json!({"suggested_profile_id": lucia}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    tx.commit().await?;
    let uri = format!("/review/{id}/accept");
    let (status, body) = a.post("alex", &uri, Some(json!({"edits": {"profile_id": 42}}))).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"]["code"], "invalid");
    assert_eq!(status_of(&a, id).await?, "open");
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, alex);
    let (status, body) = a
        .post("alex", &uri, Some(json!({"edits": {"profile_id": null}})))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, lucia);
    Ok(())
}

#[tokio::test]
async fn test_caregiver_without_read_sensitive_cannot_see_a_sensitive_held_value() -> R {
    let a = app().await?;
    let hidden = item(
        &a,
        "carmen",
        "candidate_row",
        None,
        json!({"value_num": "1", "printed_value": "1", "value_canonical": "1", "printed_name": "VIH Ac",
               "sensitivity": ["sexual_health"]}),
    )
    .await?;
    let plain = item(&a, "carmen", "candidate_row", None, json!({})).await?;
    // alex is a caregiver on carmen: no read:sensitive
    let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    let ids: Vec<Value> = listed["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|i| i["id"].clone())
        .collect();
    assert!(ids.contains(&json!(plain)) && !ids.contains(&json!(hidden)), "{ids:?}");
    // nor how many items it hides from him
    assert!(listed.get("withheld").is_none(), "{listed}");
    // the count holds what the list shows: the hidden item is not one Alex can review
    assert_eq!(listed["open"], json!(1));
    let (s, v) = a.get("alex", &format!("/review/{hidden}")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        v,
        json!({"detail": {"code": "not_found", "message": "No such review item."}})
    );
    assert_eq!(
        a.post("alex", &format!("/review/{hidden}/accept"), Some(json!({})))
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    let (s, one) = a.get("alex", &format!("/review/{plain}")).await?;
    assert_eq!(s, StatusCode::OK);
    // FastAPI: the list (`-> dict`) went through pydantic (`Z`), the single item through
    // jsonable_encoder (`+00:00`)
    let listed_at = listed["items"][0]["created_at"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let one_at = one["created_at"].as_str().unwrap_or_default().to_string();
    assert!(
        listed_at.ends_with('Z') && one_at.ends_with("+00:00"),
        "{listed_at} {one_at}"
    );
    assert_eq!(listed_at.trim_end_matches('Z'), one_at.trim_end_matches("+00:00"));
    let keys: Vec<&String> = one.as_object().map(|m| m.keys().collect()).unwrap_or_default();
    assert_eq!(
        keys,
        [
            "id",
            "kind",
            "profile_id",
            "status",
            "reasons",
            "document_id",
            "candidate_row_id",
            "observation_id",
            "payload",
            "row_conf",
            "proposed_by_token",
            "context_src_ids",
            "decided_by",
            "decided_at",
            "decision_reason",
            "result_ids",
            "created_at",
            "seen"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn test_viewer_cannot_review_and_others_see_nothing() -> R {
    let a = app().await?;
    let id = item(&a, "alex", "candidate_row", None, json!({})).await?;
    // sam is a viewer on alex: the item is not listed, and deciding it is refused
    let (_, listed) = a.get("sam", "/review").await?;
    assert!(!listed.to_string().contains(&id.to_string()));
    let (s, v) = a.get("sam", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["detail"]["code"], "forbidden");
    assert_eq!(v["detail"]["message"], "The role viewer cannot review on this profile.");
    let (s, _) = a.get("alex", &format!("/review/{}", Uuid::new_v4())).await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    Ok(())
}

/// An accept says what it accepts: a request with no body is no accept, and `{}` is one with no edits.
#[tokio::test]
async fn an_accept_with_no_body_is_refused_and_stores_nothing() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let id = item(&a, "alex", "candidate_row", None, json!({})).await?;
    let path = format!("/review/{id}/accept");
    let stored = count(&a, "observation", alex).await?;

    let (s, v) = a.post("alex", &path, None).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(
        v,
        json!({"detail": [{"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}]})
    );
    assert_eq!(status_of(&a, id).await?, "open");
    assert_eq!(count(&a, "observation", alex).await?, stored);

    let (s, v) = a.post("alex", &path, Some(json!({}))).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(status_of(&a, id).await?, "accepted");
    assert_eq!(count(&a, "observation", alex).await?, stored + 1);
    Ok(())
}

#[tokio::test]
async fn test_reject_reopen_dismiss_and_audit() -> R {
    let a = app().await?;
    let id = item(&a, "alex", "candidate_row", None, json!({})).await?;
    let (s, v) = a.post("alex", &format!("/review/{id}/reject"), Some(json!({}))).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        v,
        json!({"detail": [{"type": "missing", "loc": ["body", "reason"], "msg": "Field required", "input": {}}]})
    );
    let (s, v) = a.post("alex", &format!("/review/{id}/reject"), None).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        v,
        json!({"detail": [{"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}]})
    );
    let (s, v) = a
        .post("alex", &format!("/review/{id}/reject"), Some(json!({"reason": 5})))
        .await?;
    assert_eq!(
        (s, v["detail"][0]["type"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("string_type"))
    );
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{id}/reject"),
            Some(json!({"reason": "misread"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"id": id, "status": "rejected"}));
    let (s, v) = a.post("alex", &format!("/review/{id}/reopen"), None).await?;
    assert_eq!((s, v), (StatusCode::OK, json!({"id": id, "status": "open"})));
    // dismiss takes an optional body
    let (s, v) = a.post("alex", &format!("/review/{id}/dismiss"), None).await?;
    assert_eq!((s, v), (StatusCode::OK, json!({"id": id, "status": "dismissed"})));
    let (s, _) = a.post("alex", &format!("/review/{id}/dismiss"), None).await?;
    assert_eq!(s, StatusCode::CONFLICT);
    let actions: Vec<String> = sqlx::query_scalar(
        "select action from audit_event where resource_type = 'review_item' and resource_ids = array[$1] order by id",
    )
    .bind(id.to_string())
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(actions, ["review_reject", "review_reopen", "review_dismiss"]);
    Ok(())
}

#[tokio::test]
async fn test_validation_answers_like_fastapi() -> R {
    let a = app().await?;
    let (s, v) = a.get("alex", "/review/x").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["detail"][0]["type"], "uuid_parsing");
    assert_eq!(v["detail"][0]["loc"], json!(["path", "item_id"]));
    assert_eq!(v["detail"][0]["input"], "x");
    let (s, v) = a.get("alex", "/review?limit=501&document_id=nope").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let types: Vec<Value> = v["detail"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|e| e["type"].clone())
        .collect();
    assert_eq!(types, [json!("less_than_equal"), json!("uuid_parsing")]);
    assert_eq!(v["detail"][0]["ctx"], json!({"le": 500}));
    // a negative limit or offset is a 422, not a database error (500)
    let (s, v) = a.get("alex", "/review?limit=-1&offset=-5").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["detail"][0]["type"], "greater_than_equal");
    assert_eq!(v["detail"][1]["loc"], json!(["query", "offset"]));
    let (s, v) = a
        .post(
            "alex",
            "/review/00000000-0000-0000-0000-000000000000/accept",
            Some(json!({"edits": [1]})),
        )
        .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        v,
        json!({"detail": [{"type": "dict_type", "loc": ["body", "edits"], "msg": "Input should be a valid dictionary",
                           "input": [1]}]})
    );
    let (s, v) = a
        .post("alex", "/review/bulk-accept", Some(json!({"document_id": "nope"})))
        .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["detail"][0]["loc"], json!(["body", "document_id"]));
    Ok(())
}

#[tokio::test]
async fn test_bulk_accept_with_a_picked_date_takes_rows_held_for_their_dates() -> R {
    use ownhealth_core::acceptance::Check;
    use ownhealth_core::review::{self, CandidateIn};
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let (doc, boxes) = lab_document(&mut tx, &a, "alex").await?;
    sqlx::query(
        "update document set flags = flags || '{\"dates\": {\"problems\": [\"date_order_unclear\"]}}' where id = $1",
    )
    .bind(doc)
    .execute(&mut *tx)
    .await?;
    let run = review::create_extraction_run(&mut tx, doc, "rules:test", "1", b"x", None, None).await?;
    let mut queued = Vec::new();
    for (value, checks) in [
        ("97", vec![Check::pass("loinc"), Check::fail("dates", "date_invalid")]),
        (
            "98",
            vec![
                Check::fail("loinc", "loinc_unknown"),
                Check::fail("dates", "date_invalid"),
            ],
        ),
    ] {
        let r = review::submit_candidate(
            &mut tx,
            run,
            &CandidateIn {
                page_no: 1,
                bbox: boxes[0],
                cells: json!({}),
                row_conf: 0.95,
                observation: lane_i::obs(a.family.profile("alex"), value, json!({})),
                effective_precision: ownhealth_core::observations::EffectivePrecision::Unspecified,
                checks,
            },
            "rules_text",
            "matched",
            0.95,
            false,
        )
        .await?;
        queued.push(r.review_item_id);
    }
    tx.commit().await?;
    // without a date, a row held for its dates stays in review
    let (s, v) = a
        .post("alex", "/review/bulk-accept", Some(json!({"document_id": doc})))
        .await?;
    assert_eq!((s, v), (StatusCode::OK, json!({"accepted": []})));
    // a date in the future, or not a date, is refused
    for bad in [json!("2999-01-01"), json!("03/09/2026"), json!(20260903)] {
        let (s, v) = a
            .post(
                "alex",
                "/review/bulk-accept",
                Some(json!({"document_id": doc, "collected_on": bad})),
            )
            .await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert_eq!(v["detail"][0]["loc"], json!(["body", "collected_on"]), "{v}");
    }
    // the picked reading takes the date-held row; a row held for something else stays
    let (s, v) = a
        .post(
            "alex",
            "/review/bulk-accept",
            Some(json!({"document_id": doc, "collected_on": "2026-09-03"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"accepted": [queued[0]]}));
    let at: String = sqlx::query_scalar(
        "select to_char(effective_at at time zone 'UTC', 'YYYY-MM-DD HH24:MI') from observation \
         where profile_id = $1 and printed_value = '97'",
    )
    .bind(a.family.profile("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(at, "2026-09-03 08:00");
    let (on, flags): (String, Value) = sqlx::query_as(
        "select to_char(collected_at at time zone 'UTC', 'YYYY-MM-DD'), flags from document where id = $1",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(on, "2026-09-03");
    assert_eq!(flags["dates"]["chosen"], json!("2026-09-03"));
    assert_eq!(flags["dates"]["problems"], json!(["date_order_unclear"]));
    // a date with no row left to take it changes nothing on the document
    let (s, v) = a
        .post(
            "alex",
            "/review/bulk-accept",
            Some(json!({"document_id": doc, "collected_on": "2026-03-09"})),
        )
        .await?;
    assert_eq!((s, v), (StatusCode::OK, json!({"accepted": []})));
    let (on, chosen): (String, Value) = sqlx::query_as(
        "select to_char(collected_at at time zone 'UTC', 'YYYY-MM-DD'), flags->'dates'->'chosen' from document \
         where id = $1",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!((on.as_str(), chosen), ("2026-09-03", json!("2026-09-03")));
    Ok(())
}

#[tokio::test]
async fn test_bulk_accept_takes_only_clean_rows_of_a_document() -> R {
    use ownhealth_core::acceptance::Check;
    use ownhealth_core::review::{self, CandidateIn};
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let (doc, boxes) = lab_document(&mut tx, &a, "alex").await?;
    let run = review::create_extraction_run(&mut tx, doc, "rules:test", "1", b"x", None, None).await?;
    let mut queued = Vec::new();
    for (value, checks) in [
        ("97", vec![Check::pass("loinc")]),
        ("98", vec![Check::fail("loinc", "loinc_unknown")]),
    ] {
        let r = review::submit_candidate(
            &mut tx,
            run,
            &CandidateIn {
                page_no: 1,
                bbox: boxes[0],
                cells: json!({}),
                row_conf: 0.5,
                observation: lane_i::obs(a.family.profile("alex"), value, json!({})),
                effective_precision: ownhealth_core::observations::EffectivePrecision::Unspecified,
                checks,
            },
            "rules_text",
            "matched",
            0.95,
            false,
        )
        .await?;
        queued.push(r.review_item_id);
    }
    tx.commit().await?;
    let (s, v) = a
        .post("sam", "/review/bulk-accept", Some(json!({"document_id": doc})))
        .await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = a
        .post(
            "alex",
            "/review/bulk-accept",
            Some(json!({"document_id": doc, "min_row_conf": 0.9})),
        )
        .await?;
    assert_eq!((s, v), (StatusCode::OK, json!({"accepted": []})));
    let (s, v) = a
        .post("alex", "/review/bulk-accept", Some(json!({"document_id": doc})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"accepted": [queued[0]]}));
    let (s, v) = a
        .post(
            "alex",
            "/review/bulk-accept",
            Some(json!({"document_id": Uuid::new_v4()})),
        )
        .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        v,
        json!({"detail": {"code": "not_found", "message": "No such document."}})
    );
    let rows: i32 = sqlx::query_scalar(
        "select rows_out from audit_event where action = 'review_bulk_accept' order by id desc limit 1",
    )
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(rows, 1);
    Ok(())
}

#[tokio::test]
async fn bulk_approval_retries_when_the_document_moves_to_another_profile() -> R {
    let a = app().await?;
    let alex = a.family.profile("alex");
    let lucia = a.family.profile("lucia");
    let mut setup = a.rt.pool.begin().await?;
    let (doc, _) = lab_document(&mut setup, &a, "alex").await?;
    setup.commit().await?;
    let mut mover = a.rt.pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for no key update")
        .bind(alex)
        .fetch_one(&mut *mover)
        .await?;
    let approve = a.post("alex", "/review/bulk-accept", Some(json!({"document_id": doc})));
    let move_document = async {
        wait_for_review_lock(&a.rt.pool, holder, None).await?;
        ownhealth_ingest_pdf::assign_document_as_system(
            &mut mover,
            &a.rt.blobs,
            doc,
            lucia,
            a.family.user("alex"),
            None,
        )
        .await?;
        mover.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, moved) = tokio::join!(approve, move_document);
    moved?;
    let (status, answer) = result?;
    assert_eq!((status, answer), (StatusCode::OK, json!({"accepted": []})));
    // The answer looks the same for either owner; the audit row tells which one the retry used.
    let audited: Option<Uuid> = sqlx::query_scalar(
        "select profile_id from audit_event where action = 'review_bulk_accept' and resource_ids = array[$1] \
         order by id desc limit 1",
    )
    .bind(doc.to_string())
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(
        audited,
        Some(lucia),
        "bulk approval ran against the owner before the move"
    );
    Ok(())
}

/// Bulk approval locks every eligible candidate before it decides the first. A single decision that
/// holds a later candidate then waits for nothing bulk holds: an accept takes locks of its own (a FHIR
/// bundle's version lock), and holding those while waiting for the later candidate closes a cycle.
#[tokio::test]
async fn bulk_approval_locks_every_candidate_before_deciding_any() -> R {
    use ownhealth_core::acceptance::Check;
    use ownhealth_core::review::{self, CandidateIn};
    let a = app().await?;
    let mut tx = a.rt.pool.begin().await?;
    let (doc, boxes) = lab_document(&mut tx, &a, "alex").await?;
    let run = review::create_extraction_run(&mut tx, doc, "rules:test", "1", b"x", None, None).await?;
    let mut queued = Vec::new();
    for value in ["97", "98", "99"] {
        let r = review::submit_candidate(
            &mut tx,
            run,
            &CandidateIn {
                page_no: 1,
                bbox: boxes[0],
                cells: json!({}),
                row_conf: 0.5,
                observation: lane_i::obs(a.family.profile("alex"), value, json!({})),
                effective_precision: ownhealth_core::observations::EffectivePrecision::Unspecified,
                checks: vec![Check::pass("loinc")],
            },
            "rules_text",
            "matched",
            0.95,
            false,
        )
        .await?;
        queued.push(r.review_item_id);
    }
    tx.commit().await?;
    // Bulk locks candidates by id and answers in queue order. The queue runs [mid, high, low] against the
    // lock order [low, mid, high], and a single decision holds high: bulk that decided as it went, in
    // queue order, would write mid and then wait for high. Bulk that locks all first writes nothing
    // while it waits.
    let mut queued: Vec<Uuid> = queued.into_iter().map(|id| id.expect("a queued candidate")).collect();
    queued.sort();
    let [low, mid, high] = queued[..] else {
        anyhow::bail!("three candidates, got {queued:?}");
    };
    sqlx::query(
        "update review_item set created_at = now() - interval '1 minute' * \
         case id when $1 then 3 when $2 then 2 else 1 end where id = any($3)",
    )
    .bind(mid)
    .bind(high)
    .bind(&queued)
    .execute(&a.rt.pool)
    .await?;
    let queue: Vec<Uuid> = sqlx::query_scalar("select id from review_item where id = any($1) order by created_at, id")
        .bind(&queued)
        .fetch_all(&a.rt.pool)
        .await?;
    assert_eq!(queue, [mid, high, low], "the queue order differs from the lock order");
    let last_locked = high;
    // A single decision holds the candidate bulk locks last.
    let mut single = a.rt.pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid() from review_item where id = $1 for update")
        .bind(last_locked)
        .fetch_one(&mut *single)
        .await?;
    let approve = a.post("alex", "/review/bulk-accept", Some(json!({"document_id": doc})));
    let check = async {
        wait_for_review_lock(&a.rt.pool, holder, None).await?;
        let decided: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_locks l join pg_stat_activity w on w.pid = l.pid \
             where $1 = any(pg_blocking_pids(w.pid)) and l.locktype = 'relation' \
             and l.relation = 'review_item'::regclass and l.mode = 'RowExclusiveLock')",
        )
        .bind(holder)
        .fetch_one(&a.rt.pool)
        .await?;
        single.commit().await?;
        Ok::<_, anyhow::Error>(decided)
    };
    let (result, decided) = tokio::join!(approve, check);
    assert!(!decided?, "bulk decided a candidate while it waited for another");
    let (status, answer) = result?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({"accepted": queue}));
    Ok(())
}

/// #438: a LabNorte report whose every numeric date reads two ways, imported for Alex with a birth
/// date that reads the same either way and no country: nothing settles the order, so the rows wait.
async fn unclear_order_report(a: &App) -> anyhow::Result<Uuid> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    let alex = a.family.profile("alex");
    sqlx::query("update profile set birth_date = '1979-05-05', country = null where id = $1")
        .bind(alex)
        .execute(&a.rt.pool)
        .await?;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "RIVERA, ALEX",
        birth: "05/05/1979",
        collected: "11/03/2025",
        report_id: "LN-T",
        pages: vec![vec![
            LabRow::new("Glucosa", "92", "mg/dL", "70 - 110"),
            LabRow::new("Creatinina", "0,95", "mg/dL", "0,70 - 1,30"),
            LabRow::new("Colesterol total", "182", "mg/dL", "< 200"),
        ]],
    });
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), &pdf)?;
    let mut tx = a.rt.pool.begin().await?;
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("labnorte-us.pdf"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "application/pdf",
                pdf.len() as i64,
            )
        },
    )
    .await?
    .id;
    ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, doc, false).await?;
    tx.commit().await?;
    Ok(doc)
}

/// The document's candidate rows as (id, status, reasons, payload), oldest first.
async fn candidate_rows(a: &App, doc: Uuid) -> anyhow::Result<Vec<(Uuid, String, Vec<String>, Value)>> {
    Ok(sqlx::query_as(
        "select id, status, reasons, payload from review_item where document_id = $1 and kind = 'candidate_row' \
         order by created_at, id",
    )
    .bind(doc)
    .fetch_all(&a.rt.pool)
    .await?)
}

async fn date_order_flag(a: &App, doc: Uuid) -> anyhow::Result<Value> {
    Ok(
        sqlx::query_scalar("select coalesce(flags->'date_order', 'null'::jsonb) from document where id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

#[tokio::test]
async fn test_a_chosen_date_order_dates_the_held_rows_again_and_releases_them() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let doc = unclear_order_report(&a).await?;
    let rows = candidate_rows(&a, doc).await?;
    assert!(rows.len() >= 2, "{rows:?}");
    for (_, status, reasons, payload) in &rows {
        assert_eq!(status, "open");
        assert!(reasons.contains(&"date_invalid".to_string()), "{reasons:?}");
        // read day first while unclear: 11 March
        let at = payload["observation"]["effective_at"].as_str().unwrap_or_default();
        assert!(at.starts_with("2025-03-11"), "{at}");
    }
    let flag = date_order_flag(&a, doc).await?;
    assert_eq!(flag["unclear"], true, "{flag}");
    assert_eq!(flag["chosen"], Value::Null, "{flag}");
    assert_eq!(flag["printed"]["collected"], "11/03/2025", "{flag}");
    assert_eq!(flag["readings"]["day_first"]["collected"], "2025-03-11", "{flag}");
    assert_eq!(flag["readings"]["month_first"]["collected"], "2025-11-03", "{flag}");

    // a row a person already rejected stays as it is
    let rejected = rows[rows.len() - 1].0;
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{rejected}/reject"),
            Some(json!({"reason": "misread"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");

    // a value that is not an order, a missing order, a reader who cannot review, an unknown document
    let path = "/review/date-order";
    let (s, v) = a
        .post("alex", path, Some(json!({"document_id": doc, "order": "MONTH_FIRST"})))
        .await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["detail"][0]["type"], "literal_error");
    assert_eq!(v["detail"][0]["loc"], json!(["body", "order"]));
    let (s, v) = a.post("alex", path, Some(json!({"document_id": doc}))).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["detail"][0]["type"], "missing");
    let (s, v) = a
        .post("sam", path, Some(json!({"document_id": doc, "order": "month_first"})))
        .await?;
    // sam only views alex's profile: the document's own scope check refuses before the review check
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["detail"]["code"], "insufficient_scope");
    let (s, _) = a
        .post(
            "alex",
            path,
            Some(json!({"document_id": Uuid::new_v4(), "order": "month_first"})),
        )
        .await?;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(date_order_flag(&a, doc).await?["chosen"], Value::Null);

    let before = count(&a, "observation", alex).await?;
    let (s, v) = a
        .post("alex", path, Some(json!({"document_id": doc, "order": "month_first"})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["order"], "month_first");
    assert_eq!(v["changed"], true);
    assert_eq!(v["collected_at"], "2025-11-03T00:00:00Z");
    assert_eq!(v["dates"]["ok"], true, "{v}");
    let released = v["released"].as_array().cloned().unwrap_or_default();
    assert!(
        !released.is_empty(),
        "rows that waited only for their dates are accepted: {v}"
    );
    assert!(
        !released.contains(&json!(rejected)) && !v["held"].as_array().is_some_and(|h| h.contains(&json!(rejected)))
    );
    assert_eq!(count(&a, "observation", alex).await? - before, released.len() as i64);
    let dates: Vec<chrono::NaiveDate> = sqlx::query_scalar(
        "select distinct (effective_at at time zone 'UTC')::date from observation where document_id = $1",
    )
    .bind(doc)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(dates, [chrono::NaiveDate::from_ymd_opt(2025, 11, 3).expect("date")]);
    for (id, status, reasons, payload) in candidate_rows(&a, doc).await? {
        if id == rejected {
            assert_eq!(status, "rejected");
            let at = payload["observation"]["effective_at"].as_str().unwrap_or_default();
            assert!(at.starts_with("2025-03-11"), "a decided row is left alone: {at}");
            continue;
        }
        // the rows left open wait for another reason now, with the month-first date
        assert!(!reasons.contains(&"date_invalid".to_string()), "{reasons:?}");
        let at = payload["observation"]["effective_at"].as_str().unwrap_or_default();
        assert!(at.starts_with("2025-11-03"), "{at}");
        assert_eq!(status == "accepted", released.contains(&json!(id)), "{id} {status}");
    }
    let flag = date_order_flag(&a, doc).await?;
    assert_eq!(
        (flag["chosen"].clone(), flag["read_as"].clone()),
        (json!("month_first"), json!("month_first"))
    );
    let collected: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("select collected_at from document where id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(
        collected.map(|c| c.date_naive().to_string()).as_deref(),
        Some("2025-11-03")
    );

    // the same order again changes nothing
    let observations = count(&a, "observation", alex).await?;
    let (s, v) = a
        .post("alex", path, Some(json!({"document_id": doc, "order": "month_first"})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!((v["changed"].clone(), v["released"].clone()), (json!(false), json!([])));
    assert_eq!(count(&a, "observation", alex).await?, observations);
    let audits: i64 = sqlx::query_scalar(
        "select count(*) from audit_event where action = 'review_date_order' and resource_ids = array[$1]",
    )
    .bind(doc.to_string())
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(audits, 1);

    // a later import of the same document keeps the choice
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, doc, true).await?;
    tx.commit().await?;
    let flag = date_order_flag(&a, doc).await?;
    assert_eq!(
        (flag["chosen"].clone(), flag["read_as"].clone()),
        (json!("month_first"), json!("month_first"))
    );
    assert_eq!(
        flag["unclear"], true,
        "the page itself still leaves the order open: {flag}"
    );
    let collected: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("select collected_at from document where id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(
        collected.map(|c| c.date_naive().to_string()).as_deref(),
        Some("2025-11-03")
    );
    let held_for_dates: i64 = sqlx::query_scalar(
        "select count(*) from review_item where document_id = $1 and status = 'open' and 'date_invalid' = any(reasons)",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(held_for_dates, 0);
    Ok(())
}

/// A row queued by an earlier release while a pregnancy was recorded: its `checks` say the pregnancy
/// left it unjudged, and its `routing_checks` hold nothing but the dates. Choosing the date order
/// releases it, as it releases a row queued now.
#[tokio::test]
async fn a_chosen_date_order_releases_a_row_an_earlier_release_judged_with_a_pregnancy() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let doc = unclear_order_report(&a).await?;
    let range = json!([{"name": "range", "ok": false, "reason": "range_parse", "detail": "synthetic"}]);
    sqlx::query(
        "update review_item set payload = payload || jsonb_build_object('routing_checks', payload->'checks', \
           'checks', (payload->'checks') || $2) where document_id = $1 and kind = 'candidate_row'",
    )
    .bind(doc)
    .bind(range)
    .execute(&a.rt.pool)
    .await?;
    let order = json!({"document_id": doc, "order": "month_first"});
    let (s, v) = a.post("alex", "/review/date-order", Some(order)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["released"].as_array().is_some_and(|released| !released.is_empty()),
        "rows that waited only for their dates stay held: {v}"
    );
    for (_, _, _, payload) in candidate_rows(&a, doc).await? {
        assert!(payload.get("routing_checks").is_none(), "{payload}");
        assert!(!payload["checks"].to_string().contains("synthetic"), "{payload}");
    }
    Ok(())
}

async fn dates_flag(a: &App, doc: Uuid) -> anyhow::Result<Value> {
    Ok(
        sqlx::query_scalar("select coalesce(flags->'dates', 'null'::jsonb) from document where id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

/// #453: a document held because its date order is unclear names `date_order_unclear` in
/// `flags.dates.problems`, and the two readings live only in `flags.date_order`. Choosing the order
/// settles it: `flags.dates` goes, as the import drops it once the dates pass, and a later import
/// keeps it gone.
#[tokio::test]
async fn test_a_chosen_date_order_clears_the_unclear_order_problem() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let doc = unclear_order_report(&a).await?;
    let dates = dates_flag(&a, doc).await?;
    assert!(
        dates["problems"]
            .as_array()
            .is_some_and(|p| p.contains(&json!("date_order_unclear"))),
        "{dates}"
    );
    assert_eq!(
        dates.get("readings"),
        None,
        "the readings are kept in flags.date_order only: {dates}"
    );
    let flag = date_order_flag(&a, doc).await?;
    assert_eq!(flag["readings"]["month_first"]["collected"], "2025-11-03", "{flag}");

    let (s, v) = a
        .post(
            "alex",
            "/review/date-order",
            Some(json!({"document_id": doc, "order": "month_first"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["dates"]["ok"], true, "{v}");
    assert_eq!(dates_flag(&a, doc).await?, Value::Null);

    let mut tx = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, doc, true).await?;
    tx.commit().await?;
    assert_eq!(dates_flag(&a, doc).await?, Value::Null);
    Ok(())
}

/// A document on `who`'s profile whose printed dates read two ways, kept in `flags.date_order` as the
/// import keeps them (`birth` printed under the birth label, `11/03/2025 08:15` under the collection
/// label, read day first), and one candidate row per `(value, observation fields, more checks)`,
/// dated 11 March, matched to the profile and held for its dates. Returns the document and the rows.
async fn two_way_document(
    a: &App,
    who: &str,
    birth: Option<&str>,
    rows: Vec<(&str, Value, Vec<ownhealth_core::acceptance::Check>)>,
) -> anyhow::Result<(Uuid, Vec<Uuid>)> {
    use ownhealth_core::acceptance::Check;
    use ownhealth_core::review::{self, CandidateIn};
    let mut tx = a.rt.pool.begin().await?;
    let (doc, boxes) = lab_document(&mut tx, a, who).await?;
    sqlx::query("update document set flags = flags || $2 where id = $1")
        .bind(doc)
        .bind(json!({"date_order": {
            "printed": {"birth": birth, "collected": "11/03/2025 08:15", "reported": null},
            "short_year": false,
            "read_as": "day_first",
            "unclear": true,
            "chosen": null,
        }}))
        .execute(&mut *tx)
        .await?;
    let run = review::create_extraction_run(&mut tx, doc, "rules:test", "1", b"x", None, None).await?;
    let mut ids = Vec::new();
    for (value, mut extra, more) in rows {
        if let Some(m) = extra.as_object_mut() {
            m.insert("day".into(), json!("2025-03-11"));
        }
        let mut checks = vec![Check::pass("loinc"), Check::fail("dates", "date_invalid")];
        checks.extend(more);
        let r = review::submit_candidate(
            &mut tx,
            run,
            &CandidateIn {
                page_no: 1,
                bbox: boxes[0],
                cells: json!({}),
                row_conf: 0.95,
                observation: lane_i::obs(a.family.profile(who), value, extra),
                effective_precision: ownhealth_core::observations::EffectivePrecision::Unspecified,
                checks,
            },
            "rules_text",
            "matched",
            0.95,
            false,
        )
        .await?;
        ids.push(r.review_item_id.ok_or_else(|| anyhow::anyhow!("the row is held"))?);
    }
    tx.commit().await?;
    Ok((doc, ids))
}

/// #438: the import matched the profile on the birth date as it read it. When the chosen order reads
/// the printed birth date as another day than the profile's, the rows are not this person's until a
/// person says so: they stay held. The order that reads the birth date as the profile's releases them.
#[tokio::test]
async fn test_a_date_order_that_misreads_the_birth_date_holds_the_rows() -> R {
    let a = app().await?;
    sqlx::query("update profile set birth_date = '1979-05-04' where id = $1")
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    // `04/05/1979` is 4 May day first (the profile's birth date) and 5 April month first
    let (doc, rows) = two_way_document(&a, "alex", Some("04/05/1979"), vec![("97", json!({}), vec![])]).await?;
    let path = "/review/date-order";
    let (s, v) = a
        .post("alex", path, Some(json!({"document_id": doc, "order": "month_first"})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["dates"]["ok"], true, "the dates pass in this order: {v}");
    assert_eq!(
        (v["released"].clone(), v["held"].clone()),
        (json!([]), json!([rows[0]])),
        "a row whose birth date no longer matches the profile is never accepted: {v}"
    );
    assert_eq!(status_of(&a, rows[0]).await?, "open");
    let reasons: Vec<String> = sqlx::query_scalar("select reasons from review_item where id = $1")
        .bind(rows[0])
        .fetch_one(&a.rt.pool)
        .await?;
    assert!(reasons.contains(&"identity_mismatch".to_string()), "{reasons:?}");
    // the order that reads the profile's birth date releases the row
    let (s, v) = a
        .post("alex", path, Some(json!({"document_id": doc, "order": "day_first"})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["released"], json!([rows[0]]), "{v}");
    Ok(())
}

/// #438: a duplicate or conflict check the import made on the old date says nothing about the new
/// one. A row held for a result stored on 11 March is released on 3 November when nothing is stored
/// for that day.
#[tokio::test]
async fn test_a_date_order_checks_duplicates_on_the_new_date_only() -> R {
    use ownhealth_core::acceptance::Check;
    let a = app().await?;
    let (doc, rows) = two_way_document(
        &a,
        "alex",
        None,
        vec![("97", json!({}), vec![Check::fail("duplicate", "duplicate")])],
    )
    .await?;
    let (s, v) = a
        .post(
            "alex",
            "/review/date-order",
            Some(json!({"document_id": doc, "order": "month_first"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["released"],
        json!([rows[0]]),
        "a duplicate found on the old date holds nothing on the new one: {v}"
    );
    Ok(())
}

/// #438 (CWE-200): the answer to a date-order choice names only the rows the caller may see. Alex is a
/// caregiver on Carmen without read:sensitive: a sensitive row is dated again, but never accepted and
/// never listed, whether the order changes or stays.
#[tokio::test]
async fn test_a_date_order_names_no_row_the_caller_cannot_see() -> R {
    let a = app().await?;
    let (doc, rows) = two_way_document(
        &a,
        "carmen",
        None,
        vec![
            ("97", json!({}), vec![]),
            ("98", json!({"sensitivity": ["sexual_health"]}), vec![]),
        ],
    )
    .await?;
    let (plain, hidden) = (rows[0], rows[1]);
    let path = "/review/date-order";
    for changed in [true, false] {
        let (s, v) = a
            .post("alex", path, Some(json!({"document_id": doc, "order": "month_first"})))
            .await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["changed"], changed, "{v}");
        assert_eq!(v["held"], json!([]), "no hidden row is named: {v}");
        let released = if changed { json!([plain]) } else { json!([]) };
        assert_eq!(v["released"], released, "{v}");
    }
    assert_eq!(status_of(&a, hidden).await?, "open");
    Ok(())
}

/// #453: the day a person picked for a report stays with it. A later import of the same report keeps
/// `flags.dates.chosen` and the collection date the accepted rows took, where it read the extraction's
/// date again before.
#[tokio::test]
async fn test_a_later_import_keeps_the_day_picked_for_the_report() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let doc = unclear_order_report(&a).await?;
    let (s, v) = a
        .post(
            "alex",
            "/review/bulk-accept",
            Some(json!({"document_id": doc, "collected_on": "2025-03-12"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["accepted"].as_array().is_some_and(|r| !r.is_empty()),
        "a row held only for its dates takes the day: {v}"
    );
    let picked = || async {
        let (on, chosen): (String, Value) = sqlx::query_as(
            "select to_char(collected_at at time zone 'UTC', 'YYYY-MM-DD'), \
             coalesce(flags->'dates'->'chosen', 'null'::jsonb) from document where id = $1",
        )
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
        anyhow::Ok((on, chosen))
    };
    assert_eq!(picked().await?, ("2025-03-12".to_string(), json!("2025-03-12")));
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, doc, true).await?;
    tx.commit().await?;
    assert_eq!(
        picked().await?,
        ("2025-03-12".to_string(), json!("2025-03-12")),
        "the import read 11 March from the page again"
    );
    let dates = dates_flag(&a, doc).await?;
    assert!(
        dates["problems"]
            .as_array()
            .is_some_and(|p| p.contains(&json!("date_order_unclear"))),
        "the problems are read again: {dates}"
    );
    Ok(())
}

/// The refusal of an accept that would store a guessed date: its code, and no day in its words.
fn assert_asks_for_the_order(status: StatusCode, answer: &Value) {
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["detail"]["code"], "date_order_unanswered", "{answer}");
    assert!(!answer.to_string().contains("2025"), "it names a day: {answer}");
}

/// The days of the current results of `doc`, oldest first.
async fn stored_days(a: &App, doc: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "select to_char(effective_at at time zone 'UTC', 'YYYY-MM-DD') from observation \
         where document_id = $1 and status = 'current' order by effective_at, id",
    )
    .bind(doc)
    .fetch_all(&a.rt.pool)
    .await?)
}

/// #647: a report prints `11/03/2025` and nothing says which order it uses. Its rows are shown with
/// 11 March, which is a guess, so no accept stores that day until a person answers or names the day.
#[tokio::test]
async fn an_accept_stores_no_guessed_date() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let doc = unclear_order_report(&a).await?;
    let rows = candidate_rows(&a, doc).await?;
    assert_eq!(rows.len(), 3, "{rows:?}");
    let accept = |id: Uuid| format!("/review/{id}/accept");
    let first = rows[0].0;
    // alone, with a change of another field, with an empty date, and after it was rejected and reopened
    let edits = [json!({}), json!({"printed_flag": "H"}), json!({"effective_at": ""})];
    for edits in edits {
        let (s, v) = a.post("alex", &accept(first), Some(json!({"edits": edits}))).await?;
        assert_asks_for_the_order(s, &v);
    }
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{first}/reject"),
            Some(json!({"reason": "misread"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = a.post("alex", &format!("/review/{first}/reopen"), None).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = a.post("alex", &accept(first), Some(json!({}))).await?;
    assert_asks_for_the_order(s, &v);
    assert_eq!(status_of(&a, first).await?, "open");
    assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());

    // a person who names the day is not asked, for the other day and for the day shown
    for (row, day) in [(first, "2025-11-03"), (rows[1].0, "2025-03-11")] {
        let edits = json!({"edits": {"effective_at": format!("{day}T00:00:00+00:00")}});
        let (s, v) = a.post("alex", &accept(row), Some(edits)).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    assert_eq!(stored_days(&a, doc).await?, ["2025-03-11", "2025-11-03"]);
    Ok(())
}

/// #647: a page read later (OCR) settles the order before anybody answers. The rows read before it keep the
/// first reading, so an accept still asks, and the answer dates them.
#[tokio::test]
async fn an_order_that_a_later_page_settles_stores_no_guessed_date() -> R {
    // the later page proves the order, or prints the collection date in a clear format too
    for clear_date in [false, true] {
        let a = app().await?;
        let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), vec![])]).await?;
        keep_both_readings(&a, doc, "2025-11-03").await?;
        let settled = if clear_date {
            let read = |reported: &str| json!({"birth": null, "collected": "2025-11-03", "reported": reported});
            json!({
                "unclear": false, "read_as": "month_first",
                "printed": {"birth": null, "collected": "2025-11-03", "reported": "11/04/2025"},
                "readings": {"day_first": read("2025-04-11"), "month_first": read("2025-11-04")},
            })
        } else {
            json!({"unclear": false, "read_as": "month_first"})
        };
        sqlx::query(
            "update document set flags = jsonb_set(flags, '{date_order}', flags->'date_order' || $2) where id = $1",
        )
        .bind(doc)
        .bind(settled)
        .execute(&a.rt.pool)
        .await?;
        let (s, v) = a
            .post("alex", &format!("/review/{}/accept", rows[0]), Some(json!({})))
            .await?;
        assert_asks_for_the_order(s, &v);
        let answer = json!({"document_id": doc, "order": "month_first"});
        let (s, v) = a.post("alex", "/review/date-order", Some(answer)).await?;
        assert_eq!((s, v["released"].clone()), (StatusCode::OK, json!([rows[0]])), "{v}");
        assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"], "clear date: {clear_date}");
    }
    Ok(())
}

/// #647: the approval of a row in the preview of an archive stores its date too.
#[tokio::test]
async fn an_archive_approval_stores_no_guessed_date() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let doc = unclear_order_report(&a).await?;
    sqlx::query("update review_item set payload = payload || '{\"archive_pdf\": true}' where document_id = $1")
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    let row = candidate_rows(&a, doc).await?[0].0;
    let mut c = a.conn().await?;
    let accepted = ownhealth_core::review::accept_archive_pdf(&mut c, row, a.family.user("alex"), None, None).await;
    let code = accepted.as_ref().err().and_then(ownhealth_core::Error::coded_code);
    assert_eq!(code, Some("date_order_unanswered"), "{accepted:?}");
    assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());
    Ok(())
}

/// The readings of `11/03/2025 08:15` in both orders, as the import keeps them for [`two_way_document`].
async fn keep_both_readings(a: &App, doc: Uuid, month_first: &str) -> R {
    let read = |day: &str| json!({"birth": null, "collected": day, "reported": null});
    sqlx::query("update document set flags = jsonb_set(flags, '{date_order,readings}', $2) where id = $1")
        .bind(doc)
        .bind(json!({"day_first": read("2025-03-11"), "month_first": read(month_first)}))
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// #647: nobody is asked for an order that changes nothing.
#[tokio::test]
async fn an_accept_of_a_date_that_is_the_same_in_both_orders_is_not_refused() -> R {
    let a = app().await?;
    let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), vec![])]).await?;
    keep_both_readings(&a, doc, "2025-03-11").await?;
    let (s, v) = a
        .post("alex", &format!("/review/{}/accept", rows[0]), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-03-11"]);
    Ok(())
}

/// #647: a row that was rejected before the answer keeps its guessed day, as the answer leaves rejected rows
/// alone. When a person reopens it, no accept stores that day. The same answer, given once more, dates the row.
#[tokio::test]
async fn a_rejected_row_that_is_reopened_waits_for_the_same_answer() -> R {
    use ownhealth_core::acceptance::Check;
    let a = app().await?;
    // the range holds the row, so that no answer accepts it
    let held = vec![Check::fail("range", "range_parse")];
    let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), held)]).await?;
    keep_both_readings(&a, doc, "2025-11-03").await?;
    let row = rows[0];
    let payload = || {
        sqlx::query_scalar::<_, Value>("select payload from review_item where id = $1")
            .bind(row)
            .fetch_one(&a.rt.pool)
    };
    let reason = json!({"reason": "misread"});
    let (s, v) = a.post("alex", &format!("/review/{row}/reject"), Some(reason)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let before = payload().await?;
    let answer = json!({"document_id": doc, "order": "month_first"});
    let (s, v) = a.post("alex", "/review/date-order", Some(answer.clone())).await?;
    assert_eq!(
        (s, &v["released"], &v["held"]),
        (StatusCode::OK, &json!([]), &json!([])),
        "{v}"
    );
    assert_eq!(status_of(&a, row).await?, "rejected");
    assert_eq!(payload().await?, before);

    let (s, v) = a.post("alex", &format!("/review/{row}/reopen"), None).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let accept = format!("/review/{row}/accept");
    let (s, v) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_asks_for_the_order(s, &v);
    assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());
    let (s, v) = a.post("alex", "/review/date-order", Some(answer)).await?;
    assert_eq!(
        (s, &v["changed"], &v["held"]),
        (StatusCode::OK, &json!(true), &json!([row])),
        "{v}"
    );
    let (s, v) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"]);
    Ok(())
}

/// #647: an earlier version took the answer and left a rejected row on the misread day. After the upgrade a
/// person reopens it, and no accept stores that day. The same answer, given once more, dates the row again,
/// and a third one changes nothing. It is the same when a page read later prints the date in a clear format
/// only, so that both orders read one day and the row has another.
#[tokio::test]
async fn a_row_an_earlier_version_left_on_the_misread_day_is_dated_again() -> R {
    ownhealth_ingest_pdf::register();
    for clear_date in [false, true] {
        let a = app().await?;
        let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), vec![])]).await?;
        keep_both_readings(&a, doc, "2025-11-03").await?;
        let row = rows[0];
        let reason = json!({"reason": "misread"});
        let (s, v) = a.post("alex", &format!("/review/{row}/reject"), Some(reason)).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        // the document as the earlier version left it: the order is chosen, the row is not touched
        let mut left = json!({"chosen": "month_first", "read_as": "month_first"});
        if clear_date {
            let read = json!({"birth": null, "collected": "2025-11-03", "reported": null});
            left["unclear"] = json!(false);
            left["printed"] = read.clone();
            left["readings"] = json!({"day_first": read, "month_first": read});
        }
        sqlx::query(
            "update document set flags = jsonb_set(flags, '{date_order}', flags->'date_order' || $2) where id = $1",
        )
        .bind(doc)
        .bind(left)
        .execute(&a.rt.pool)
        .await?;
        let (s, v) = a.post("alex", &format!("/review/{row}/reopen"), None).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let (s, v) = a
            .post("alex", &format!("/review/{row}/accept"), Some(json!({})))
            .await?;
        assert_asks_for_the_order(s, &v);
        assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());

        let answer = json!({"document_id": doc, "order": "month_first"});
        let (s, v) = a.post("alex", "/review/date-order", Some(answer.clone())).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(
            (&v["changed"], &v["released"], &v["held"]),
            (&json!(true), &json!([row]), &json!([])),
            "{v}"
        );
        assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"], "clear date: {clear_date}");
        let (s, v) = a.post("alex", "/review/date-order", Some(answer)).await?;
        assert_eq!((s, v["changed"].clone()), (StatusCode::OK, json!(false)), "{v}");
    }
    Ok(())
}

/// #647: the same answer, given once more, dates only the rows that are on the misread day. A row whose date
/// passed on a day that neither order reads came from another page, and keeps that day.
#[tokio::test]
async fn the_same_answer_again_dates_only_the_rows_on_the_misread_day() -> R {
    let a = app().await?;
    let two = vec![("97", json!({}), vec![]), ("98", json!({}), vec![])];
    let (doc, rows) = two_way_document(&a, "alex", None, two).await?;
    keep_both_readings(&a, doc, "2025-11-03").await?;
    let (misread, other) = (rows[0], rows[1]);
    sqlx::query(
        "update review_item set reasons = array['range_parse'], payload = jsonb_set(jsonb_set(payload, \
         '{observation,effective_at}', '\"2025-05-05T00:00:00+00:00\"'), '{checks}', $2) where id = $1",
    )
    .bind(other)
    .bind(json!([
        {"name": "dates", "ok": true, "reason": null, "detail": null},
        {"name": "range", "ok": false, "reason": "range_parse", "detail": null},
    ]))
    .execute(&a.rt.pool)
    .await?;
    // the order was chosen before, and one row was left on the other day
    sqlx::query("update document set flags = jsonb_set(flags, '{date_order,chosen}', '\"month_first\"') where id = $1")
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    let payload = || {
        sqlx::query_scalar::<_, Value>("select payload from review_item where id = $1")
            .bind(other)
            .fetch_one(&a.rt.pool)
    };
    let before = payload().await?;
    let answer = json!({"document_id": doc, "order": "month_first"});
    for (changed, released) in [(true, json!([misread])), (false, json!([]))] {
        let (s, v) = a.post("alex", "/review/date-order", Some(answer.clone())).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(
            (&v["changed"], &v["released"], &v["held"]),
            (&json!(changed), &released, &json!([other])),
            "{v}"
        );
        assert_eq!(payload().await?, before);
    }
    assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"]);
    Ok(())
}

/// #647: a page read later can print the same date in a clear format. Both orders then read that day, and
/// neither reads the day of the first answer. A changed answer still corrects the row that the first one dated.
#[tokio::test]
async fn a_changed_answer_corrects_a_row_after_a_page_was_read_later() -> R {
    use ownhealth_core::acceptance::Check;
    let a = app().await?;
    let held = vec![Check::fail("range", "range_parse")];
    let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), held)]).await?;
    keep_both_readings(&a, doc, "2025-11-03").await?;
    let answer = |order: &str| Some(json!({"document_id": doc, "order": order}));
    let (s, v) = a.post("alex", "/review/date-order", answer("day_first")).await?;
    assert_eq!((s, v["held"].clone()), (StatusCode::OK, json!([rows[0]])), "{v}");
    sqlx::query(
        "update document set flags = jsonb_set(flags, '{date_order,printed}', \
         '{\"birth\": null, \"collected\": \"2025-11-03\", \"reported\": \"11/04/2025\"}') where id = $1",
    )
    .bind(doc)
    .execute(&a.rt.pool)
    .await?;
    let read = |reported: &str| json!({"birth": null, "collected": "2025-11-03", "reported": reported});
    sqlx::query("update document set flags = jsonb_set(flags, '{date_order,readings}', $2) where id = $1")
        .bind(doc)
        .bind(json!({"day_first": read("2025-04-11"), "month_first": read("2025-11-04")}))
        .execute(&a.rt.pool)
        .await?;
    let (s, v) = a.post("alex", "/review/date-order", answer("month_first")).await?;
    assert_eq!((s, v["held"].clone()), (StatusCode::OK, json!([rows[0]])), "{v}");
    let (s, v) = a
        .post("alex", &format!("/review/{}/accept", rows[0]), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"]);
    Ok(())
}

/// #647: a row whose date passed in the first answer, and that was rejected before an earlier version took
/// the other answer. It is still on the day of the first one when a person reopens it after the upgrade.
#[tokio::test]
async fn a_row_dated_by_an_earlier_answer_is_dated_again() -> R {
    use ownhealth_core::acceptance::Check;
    let a = app().await?;
    // the range holds the row, so that no answer accepts it
    let held = vec![Check::fail("range", "range_parse")];
    let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), held)]).await?;
    keep_both_readings(&a, doc, "2025-11-03").await?;
    let row = rows[0];
    let answer = |order: &str| Some(json!({"document_id": doc, "order": order}));
    let (s, v) = a.post("alex", "/review/date-order", answer("day_first")).await?;
    assert_eq!((s, v["held"].clone()), (StatusCode::OK, json!([row])), "{v}");
    let reason = json!({"reason": "misread"});
    let (s, v) = a.post("alex", &format!("/review/{row}/reject"), Some(reason)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    // the other answer, as the earlier version took it: it left the rejected row alone
    sqlx::query("update document set flags = jsonb_set(flags, '{date_order,chosen}', '\"month_first\"') where id = $1")
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    let (s, v) = a.post("alex", &format!("/review/{row}/reopen"), None).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let accept = format!("/review/{row}/accept");
    let (s, v) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_asks_for_the_order(s, &v);

    for changed in [true, false] {
        let (s, v) = a.post("alex", "/review/date-order", answer("month_first")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(
            (v["changed"].clone(), v["held"].clone()),
            (json!(changed), json!([row])),
            "{v}"
        );
    }
    let (s, v) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"]);
    Ok(())
}

/// #647: the page prints only a report date, so the date check of the row still fails after the answer. A page
/// read later prints the collection date. The row then waits again, and the same answer gives it that date.
#[tokio::test]
async fn a_row_with_a_date_problem_left_takes_the_collection_date_of_a_later_page() -> R {
    let a = app().await?;
    let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), vec![])]).await?;
    let row = rows[0];
    let print = async |printed: Value, day_first: Value, month_first: Value| -> R {
        sqlx::query(
            "update document set flags = jsonb_set(flags, '{date_order}', flags->'date_order' || $2) where id = $1",
        )
        .bind(doc)
        .bind(json!({"printed": printed, "readings": {"day_first": day_first, "month_first": month_first}}))
        .execute(&a.rt.pool)
        .await?;
        Ok(())
    };
    let reported = |day: &str| json!({"birth": null, "collected": null, "reported": day});
    print(reported("11/03/2025"), reported("2025-03-11"), reported("2025-11-03")).await?;
    let answer = Some(json!({"document_id": doc, "order": "day_first"}));
    let (s, v) = a.post("alex", "/review/date-order", answer.clone()).await?;
    assert_eq!((s, v["held"].clone()), (StatusCode::OK, json!([row])), "{v}");
    assert_eq!(v["released"], json!([]), "a report date alone settles no row: {v}");

    let collected = json!({"birth": null, "collected": "2025-05-05", "reported": null});
    print(collected.clone(), collected.clone(), collected).await?;
    let (s, v) = a
        .post("alex", &format!("/review/{row}/accept"), Some(json!({})))
        .await?;
    assert_asks_for_the_order(s, &v);
    let (s, v) = a.post("alex", "/review/date-order", answer).await?;
    assert_eq!((s, v["released"].clone()), (StatusCode::OK, json!([row])), "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-05-05"]);
    Ok(())
}

/// One page of a scan with one result.
struct ScanPage<'a> {
    page_no: i32,
    collected: &'a str,
    /// A line of its own, such as a report date.
    title: &'a str,
    birth: &'a str,
    /// Whether a failed range check holds the row, so that no answer accepts it.
    held: bool,
}

fn scan_page(page_no: i32, collected: &str) -> ScanPage<'_> {
    ScanPage {
        page_no,
        collected,
        title: "Informe",
        birth: "05/05/1979",
        held: true,
    }
}

async fn read_scan_page(a: &App, doc: Uuid, page_no: i32, collected: &str) -> anyhow::Result<Uuid> {
    read_scan(a, doc, scan_page(page_no, collected)).await
}

/// Reads a page of the scan `doc` in a run of its own, as OCR does with the pages it has not read yet. Each run
/// classifies the page it reads, so the printed dates of the document are those of the last page.
async fn read_scan(a: &App, doc: Uuid, page: ScanPage<'_>) -> anyhow::Result<Uuid> {
    use ownhealth_core::acceptance::Check;
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    use ownhealth_ingest_pdf::{OcrPages, extract::extract, import_ocr};
    let ScanPage { page_no, held, .. } = page;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: page.title,
        patient: "RIVERA, ALEX",
        birth: page.birth,
        collected: page.collected,
        report_id: "LN-T",
        pages: vec![vec![LabRow::new(
            "Glucosa",
            &format!("9{page_no}"),
            "mg/dL",
            "70 - 110",
        )]],
    });
    let mut pages = extract(&pdf)?.pdf.pages;
    pages[0].page_no = page_no;
    let ocr = OcrPages {
        pages,
        engine: "test".into(),
        engine_version: "1".into(),
        check: Box::new(move |_, _| {
            if held {
                (vec![Check::fail("range", "range_parse")], 0.95)
            } else {
                (Vec::new(), 1.0)
            }
        }),
    };
    let mut tx = a.rt.pool.begin().await?;
    import_ocr(&mut tx, &a.rt.blobs, doc, &ocr, 0.95).await?;
    tx.commit().await?;
    Ok(sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'candidate_row' and payload->'page_no' = $2",
    )
    .bind(doc)
    .bind(json!(page_no))
    .fetch_one(&a.rt.pool)
    .await?)
}

/// A scan of Alex's that no page was read of yet. Neither the birth date nor a country settles an order.
async fn unread_scan(a: &App) -> anyhow::Result<Uuid> {
    unread_scan_of(a, b"synthetic scan").await
}

async fn unread_scan_of(a: &App, bytes: &[u8]) -> anyhow::Result<Uuid> {
    use ownhealth_core::blobs::BlobOwner;
    ownhealth_ingest_pdf::register();
    let alex = a.family.profile("alex");
    sqlx::query("update profile set birth_date = '1979-05-05', country = null where id = $1")
        .bind(alex)
        .execute(&a.rt.pool)
        .await?;
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let upload = NewDocument::upload(a.family.household_id, Some(alex), &sha, "image/png", bytes.len() as i64);
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("scan.png"),
            ..upload
        },
    )
    .await?
    .id;
    tx.commit().await?;
    Ok(doc)
}

/// The day of a held row, how its printed date was read, and whether its date check passed.
async fn held_day(a: &App, row: Uuid) -> anyhow::Result<(String, Value, Value)> {
    let payload = payload_of(a, row).await?;
    let day = payload["observation"]["effective_at"].as_str().unwrap_or_default();
    let dates = payload["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|c| c["name"] == "dates"));
    Ok((
        day.chars().take(10).collect(),
        payload["date_read_in"].clone(),
        dates.map_or(Value::Null, |c| c["ok"].clone()),
    ))
}

async fn payload_of(a: &App, row: Uuid) -> anyhow::Result<Value> {
    Ok(sqlx::query_scalar("select payload from review_item where id = $1")
        .bind(row)
        .fetch_one(&a.rt.pool)
        .await?)
}

/// Answers the question about the date order. The rows it lists as held, sorted, and whether it changed anything.
async fn answer_order(a: &App, doc: Uuid, order: &str) -> anyhow::Result<(Vec<Uuid>, bool)> {
    let body = json!({"document_id": doc, "order": order});
    let (s, v) = a.post("alex", "/review/date-order", Some(body)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["released"], json!([]), "no row is released: {v}");
    let mut held: Vec<Uuid> = serde_json::from_value(v["held"].clone())?;
    held.sort();
    Ok((held, v["changed"] == true))
}

fn sorted<const N: usize>(mut rows: [Uuid; N]) -> Vec<Uuid> {
    rows.sort();
    rows.to_vec()
}

/// Rejects, reopens or accepts a row, which must succeed.
async fn decide(a: &App, row: Uuid, what: &str) -> R {
    let body = match what {
        "accept" => Some(json!({})),
        "reject" => Some(json!({"reason": "misread"})),
        _ => None,
    };
    let (s, v) = a.post("alex", &format!("/review/{row}/{what}"), body).await?;
    assert_eq!(s, StatusCode::OK, "{what}: {v}");
    Ok(())
}

/// #655: one page prints a clear date, and a page read later prints `11/03/2025`. The answer dates the row of the
/// second page. The row of the first one keeps its day, on a first and on a changed answer, also when that day is
/// the one the other order reads.
#[tokio::test]
async fn a_row_another_page_dated_clearly_keeps_its_day_in_every_answer() -> R {
    for clear in ["2025-05-20", "2025-11-03"] {
        let a = app().await?;
        let doc = unread_scan(&a).await?;
        let dated = read_scan_page(&a, doc, 2, clear).await?;
        let waiting = read_scan_page(&a, doc, 1, "11/03/2025").await?;
        assert_eq!(
            held_day(&a, dated).await?,
            (clear.to_string(), json!("clear"), json!(true))
        );
        let before = payload_of(&a, dated).await?;
        assert_eq!(
            held_day(&a, waiting).await?,
            ("2025-03-11".to_string(), json!("day_first"), json!(false))
        );
        for (order, day) in [("month_first", "2025-11-03"), ("day_first", "2025-03-11")] {
            assert_eq!(answer_order(&a, doc, order).await?, (sorted([dated, waiting]), true));
            assert_eq!(payload_of(&a, dated).await?, before, "{clear}, {order}");
            assert_eq!(
                held_day(&a, waiting).await?,
                (day.to_string(), json!(order), json!(true))
            );
        }
        // the date is no guess, so nobody is asked for it
        decide(&a, dated, "accept").await?;
        assert_eq!(stored_days(&a, doc).await?, [clear]);
    }
    Ok(())
}

/// #655: the collection date is clear, and the report date beside it reads two ways. No answer changes the day of
/// the row, but each one checks it again: day first, the report is older than its sample.
#[tokio::test]
async fn an_answer_checks_a_clear_date_again_beside_an_unclear_report_date() -> R {
    let a = app().await?;
    let doc = unread_scan(&a).await?;
    let row = read_scan(
        &a,
        doc,
        ScanPage {
            title: "Fecha de informe: 11/04/2025",
            ..scan_page(1, "2025-05-20")
        },
    )
    .await?;
    let on = |passed: bool| ("2025-05-20".to_string(), json!("clear"), json!(passed));
    assert_eq!(held_day(&a, row).await?, on(false));
    for (order, passed) in [("month_first", true), ("day_first", false), ("month_first", true)] {
        assert_eq!(answer_order(&a, doc, order).await?, (vec![row], true));
        assert_eq!(held_day(&a, row).await?, on(passed), "{order}");
        let reasons = candidate_rows(&a, doc).await?.remove(0).2;
        assert_eq!(reasons.contains(&"date_invalid".to_string()), !passed, "{reasons:?}");
    }
    Ok(())
}

/// #656: a report of the day of its sample prints no time, and its rows do not wait for that. A report of the day
/// before still marks them, and so does one of the same day with an earlier time.
#[tokio::test]
async fn a_report_of_the_day_of_its_sample_passes_the_date_check() -> R {
    let a = app().await?;
    let doc = unread_scan(&a).await?;
    for (page_no, reported, passed) in [
        (1, "2025-05-20", true),
        (2, "2025-05-19", false),
        (3, "2025-05-20 09:00", false),
    ] {
        let title = format!("Fecha de informe: {reported}");
        let page = ScanPage {
            title: &title,
            ..scan_page(page_no, "2025-05-20 10:00")
        };
        let row = read_scan(&a, doc, page).await?;
        let (_, _, dates) = held_day(&a, row).await?;
        assert_eq!(dates, json!(passed), "{reported}");
    }
    Ok(())
}

/// #648: no date is printed, or it has a two-digit year. The row holds the moment of its import, and no accept stores
/// that: neither the one of a row, which several picked rows use too, nor the one of a changed value. With the day a
/// person gives, the result is on that day, also in the accept of the whole document, and never at the import's clock.
#[tokio::test]
async fn a_result_without_a_date_is_stored_only_on_a_day_that_a_person_gives() -> R {
    for printed in ["pendiente", "20/05/25"] {
        let a = app().await?;
        let doc = unread_scan(&a).await?;
        let row = read_scan_page(&a, doc, 1, printed).await?;
        let changed = read_scan_page(&a, doc, 2, printed).await?;
        let clean = ScanPage {
            held: false,
            ..scan_page(3, printed)
        };
        let clean = read_scan(&a, doc, clean).await?;
        let accept = async |row: Uuid, edits: Value| {
            let body = json!({"edits": edits, "kind": if row == changed { "amended_report" } else { "candidate_row" }});
            a.post("alex", &format!("/review/{row}/accept"), Some(body)).await
        };
        let refused = async |row: Uuid| -> R {
            let (s, v) = accept(row, Value::Null).await?;
            assert_eq!(
                (s, v["detail"]["code"].as_str()),
                (StatusCode::CONFLICT, Some("collection_date_missing")),
                "{printed}: {v}"
            );
            Ok(())
        };
        let given = json!({"effective_at": "2025-05-20T00:00:00+00:00"});

        refused(row).await?;
        // the item can outlive its file
        let file = async |of: Option<Uuid>| {
            sqlx::query("update review_item set document_id = $2 where id = $1")
                .bind(row)
                .bind(of)
                .execute(&a.rt.pool)
                .await
        };
        file(None).await?;
        refused(row).await?;
        file(Some(doc)).await?;
        // an earlier version did not say in the check of a page of mixed formats that it has no date
        sqlx::query(
            "update review_item set payload = jsonb_set(payload, '{checks}', (select jsonb_agg(\
             case when c->>'name' = 'dates' then c || '{\"detail\": \"the page mixes day-first and month-first dates\"}' else c end) \
             from jsonb_array_elements(payload->'checks') c)) where id = $1",
        )
        .bind(row)
        .execute(&a.rt.pool)
        .await?;
        refused(row).await?;
        assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());
        let (s, v) = accept(row, given.clone()).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let earlier: Uuid = sqlx::query_scalar("select id from observation where document_id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;

        sqlx::query("update review_item set kind = 'amended_report', payload = payload || $2 where id = $1")
            .bind(changed)
            .bind(json!({"old_observation_id": earlier, "old_printed_value": "91"}))
            .execute(&a.rt.pool)
            .await?;
        refused(changed).await?;
        let (s, v) = accept(changed, given).await?;
        assert_eq!(s, StatusCode::OK, "{v}");

        let whole = json!({"document_id": doc, "collected_on": "2025-05-21"});
        let (s, v) = a.post("alex", "/review/bulk-accept", Some(whole)).await?;
        assert_eq!((s, v), (StatusCode::OK, json!({"accepted": [clean]})), "{printed}");
        let stored: Vec<(String, String)> = sqlx::query_as(
            "select printed_value, to_char(effective_at at time zone 'UTC', 'YYYY-MM-DD HH24:MI:SS.US') \
             from observation where document_id = $1 and status = 'current' order by printed_value",
        )
        .bind(doc)
        .fetch_all(&a.rt.pool)
        .await?;
        let on = |value: &str, day: &str| (value.to_string(), format!("{day} 00:00:00.000000"));
        assert_eq!(stored, [on("92", "2025-05-20"), on("93", "2025-05-21")], "{printed}");
    }
    Ok(())
}

/// #655: the birth date reads two ways, and the profile settled it day first. The answer month first reads another
/// birth date, so the row is checked again and its person is no longer sure. The second page prints a collection date
/// that does not read month first: the report date counts then, on the same day with another time.
#[tokio::test]
async fn an_answer_checks_a_clear_date_again_beside_an_unclear_birth_date() -> R {
    for (collected, title, times, passed) in [
        ("2025-05-20", "Informe", ["2025-05-20T00:00", "2025-05-20T00:00"], true),
        (
            "25/03/2025 10:00",
            "Fecha de informe: 2025-03-25 12:00",
            ["2025-03-25T10:00", "2025-03-25T12:00"],
            false,
        ),
    ] {
        let a = app().await?;
        let doc = unread_scan(&a).await?;
        sqlx::query("update profile set birth_date = '1979-05-04' where id = $1")
            .bind(a.family.profile("alex"))
            .execute(&a.rt.pool)
            .await?;
        let page = ScanPage {
            title,
            birth: "04/05/1979",
            ..scan_page(1, collected)
        };
        let row = read_scan(&a, doc, page).await?;
        let day = times[0][..10].to_string();
        let checked = async |time: &str, sure: bool, passed: bool| -> R {
            assert_eq!(held_day(&a, row).await?, (day.clone(), json!("clear"), json!(passed)));
            let payload = payload_of(&a, row).await?;
            let at = payload["observation"]["effective_at"].as_str().unwrap_or_default();
            assert!(at.starts_with(time), "{payload}");
            let reasons = candidate_rows(&a, doc).await?.remove(0).2;
            assert_eq!(!reasons.contains(&"identity_mismatch".to_string()), sure, "{reasons:?}");
            Ok(())
        };
        checked(times[0], true, true).await?;
        assert_eq!(answer_order(&a, doc, "month_first").await?, (vec![row], true));
        // a report date alone does not pass the check
        checked(times[1], false, passed).await?;
    }
    Ok(())
}

/// #655: a result is saved at 08:00, and a row that prints the same day without a clock waits, as it may be that
/// result. A page read later prints the day with another clock, or with 00:00, which is a time and not a day without
/// one. An answer leaves the row alone: with that clock it would match no saved result, and nothing would hold it.
#[tokio::test]
async fn an_answer_does_not_give_a_clear_date_the_clock_of_another_page() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, EffectiveTiming, ObservationIn, commit_observation,
    };
    for clock in ["09:00", "00:00"] {
        let a = app().await?;
        // the same result as the import reads it, saved by hand
        let sample = unread_scan_of(&a, b"another synthetic scan").await?;
        let sample = read_scan_page(&a, sample, 2, "2025-05-20").await?;
        let read = ObservationIn::from_json(payload_of(&a, sample).await?["observation"].clone())?;
        let saved = ObservationIn {
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            effective_at: "2025-05-20T08:00:00+00:00".parse()?,
            ..read
        };
        let timing = EffectiveTiming::new(saved.effective_at, EffectivePrecision::Exact);
        let mut c = a.conn().await?;
        commit_observation(
            &mut c,
            &saved,
            &ownhealth_core::provenance::SrcRef::New(lane_i::manual_src()),
            CommitOptions::new("person").with_timing(&timing),
        )
        .await?;
        drop(c);

        let doc = unread_scan(&a).await?;
        let clean = ScanPage {
            held: false,
            ..scan_page(2, "2025-05-20")
        };
        let row = read_scan(&a, doc, clean).await?;
        let before = payload_of(&a, row).await?;
        let failed = |payload: &Value| -> Vec<Value> {
            let checks = payload["checks"].as_array().cloned().unwrap_or_default();
            let failed = checks.into_iter().filter(|c| c["ok"] == false);
            failed.map(|c| c["name"].clone()).collect()
        };
        let holds = failed(&before);
        assert!(
            !holds.is_empty() && holds.iter().all(|name| name == "duplicate"),
            "{before}"
        );
        let printed = format!("2025-05-20 {clock} UTC");
        let timed = ScanPage {
            title: "Fecha de informe: 11/04/2025",
            ..scan_page(1, &printed)
        };
        let later = read_scan(&a, doc, timed).await?;
        for order in ["month_first", "day_first", "month_first"] {
            assert_eq!(answer_order(&a, doc, order).await?, (sorted([row, later]), true));
            assert_eq!(payload_of(&a, row).await?, before, "{clock}, {order}");
            assert_eq!(status_of(&a, row).await?, "open");
        }
        assert_eq!(a.count("select count(*) from observation").await?, 1);
    }
    Ok(())
}

/// #655: a row is collected at 12:00. A page read later prints the same day at 09:00 and a report of 10:00. The dates
/// of that page pass day first. They say nothing about the first row, so no answer touches it.
#[tokio::test]
async fn an_answer_does_not_check_a_clear_date_with_the_report_date_of_another_page() -> R {
    let a = app().await?;
    let doc = unread_scan(&a).await?;
    let row = read_scan_page(&a, doc, 2, "2025-05-06 12:00 UTC").await?;
    let on = |passed: bool| ("2025-05-06".to_string(), json!("clear"), json!(passed));
    assert_eq!(held_day(&a, row).await?, on(true));
    let before = payload_of(&a, row).await?;
    let page = ScanPage {
        title: "Fecha de informe: 06/05/2025 10:00",
        ..scan_page(1, "2025-05-06 09:00 UTC")
    };
    let later = read_scan(&a, doc, page).await?;
    assert_eq!(held_day(&a, later).await?, on(false));
    for order in ["day_first", "month_first", "day_first"] {
        assert_eq!(answer_order(&a, doc, order).await?, (sorted([row, later]), true));
        assert_eq!(held_day(&a, later).await?, on(true), "{order}");
        assert_eq!(payload_of(&a, row).await?, before, "{order}");
    }
    Ok(())
}

/// #655: a row that only the answer dated follows a changed answer, also when a page read later prints other dates
/// and neither order reads the day of the row any more.
#[tokio::test]
async fn a_row_only_the_answer_dated_follows_a_changed_answer() -> R {
    for later_page in [false, true] {
        let a = app().await?;
        let doc = unread_scan(&a).await?;
        let row = read_scan_page(&a, doc, 3, "11/03/2025").await?;
        assert_eq!(answer_order(&a, doc, "day_first").await?, (vec![row], true));
        assert_eq!(
            held_day(&a, row).await?,
            ("2025-03-11".to_string(), json!("day_first"), json!(true))
        );
        let day = if later_page {
            read_scan_page(&a, doc, 1, "06/05/2025").await?;
            "2025-06-05"
        } else {
            "2025-11-03"
        };
        assert!(answer_order(&a, doc, "month_first").await?.1);
        assert_eq!(
            held_day(&a, row).await?,
            (day.to_string(), json!("month_first"), json!(true))
        );
        decide(&a, row, "accept").await?;
        assert_eq!(stored_days(&a, doc).await?, [day]);
    }
    Ok(())
}

/// #655: a first answer dates a row, and a person rejects it. The answer changes, and a page read later prints other
/// dates, so neither order reads the day of the row. When a person reopens the row, no accept stores that day. The
/// same answer, given once more, dates this row and no other one.
#[tokio::test]
async fn a_reopened_row_dated_by_an_earlier_answer_asks_after_the_printed_dates_changed() -> R {
    let a = app().await?;
    let doc = unread_scan(&a).await?;
    let row = read_scan_page(&a, doc, 3, "11/03/2025").await?;
    assert_eq!(answer_order(&a, doc, "day_first").await?, (vec![row], true));
    decide(&a, row, "reject").await?;
    assert_eq!(answer_order(&a, doc, "month_first").await?, (vec![], true));
    let clear = read_scan_page(&a, doc, 2, "2025-05-20").await?;
    // read in the chosen order: 6 May, which is also what the other order reads on the page after it
    let sibling = read_scan_page(&a, doc, 4, "05/06/2025").await?;
    let later = read_scan_page(&a, doc, 1, "06/05/2025").await?;
    assert_eq!(
        held_day(&a, sibling).await?,
        ("2025-05-06".to_string(), json!("month_first"), json!(true))
    );
    decide(&a, row, "reopen").await?;
    assert_eq!(
        held_day(&a, row).await?,
        ("2025-03-11".to_string(), json!("day_first"), json!(true))
    );
    let accept = format!("/review/{row}/accept");
    let (s, v) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_asks_for_the_order(s, &v);
    assert_eq!(status_of(&a, row).await?, "open");
    assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());

    let others = async || -> anyhow::Result<[Value; 3]> {
        Ok([
            payload_of(&a, clear).await?,
            payload_of(&a, sibling).await?,
            payload_of(&a, later).await?,
        ])
    };
    let before = others().await?;
    for changed in [true, false] {
        let answer = answer_order(&a, doc, "month_first").await?;
        assert_eq!(answer, (sorted([row, clear, sibling, later]), changed));
        assert_eq!(
            held_day(&a, row).await?,
            ("2025-06-05".to_string(), json!("month_first"), json!(true))
        );
        assert_eq!(others().await?, before);
    }
    for waiting in [row, sibling] {
        decide(&a, waiting, "accept").await?;
    }
    assert_eq!(stored_days(&a, doc).await?, ["2025-05-06", "2025-06-05"]);
    Ok(())
}

/// #655: a reopened row is decided as before while the answer that dated it stands. When the answer changed and the
/// printed dates did not, the accept asks as it did before.
#[tokio::test]
async fn a_reopened_row_with_unchanged_printed_dates_is_decided_as_before() -> R {
    for changed_answer in [false, true] {
        let a = app().await?;
        let doc = unread_scan(&a).await?;
        let row = read_scan_page(&a, doc, 3, "11/03/2025").await?;
        assert!(answer_order(&a, doc, "day_first").await?.1);
        decide(&a, row, "reject").await?;
        if changed_answer {
            assert!(answer_order(&a, doc, "month_first").await?.1);
        }
        decide(&a, row, "reopen").await?;
        let day = if changed_answer {
            let (s, v) = a
                .post("alex", &format!("/review/{row}/accept"), Some(json!({})))
                .await?;
            assert_asks_for_the_order(s, &v);
            assert!(answer_order(&a, doc, "month_first").await?.1);
            "2025-11-03"
        } else {
            "2025-03-11"
        };
        decide(&a, row, "accept").await?;
        assert_eq!(stored_days(&a, doc).await?, [day]);
    }
    Ok(())
}

/// #655: a person who is asked can name the day in the accept. The row is closed then: it still says how the page
/// was read, it cannot be reopened, and an answer leaves it alone, so nobody is asked about that day again.
#[tokio::test]
async fn a_day_a_person_named_is_not_asked_about_again() -> R {
    let a = app().await?;
    let doc = unread_scan(&a).await?;
    let row = read_scan_page(&a, doc, 3, "11/03/2025").await?;
    assert!(answer_order(&a, doc, "day_first").await?.1);
    decide(&a, row, "reject").await?;
    assert!(answer_order(&a, doc, "month_first").await?.1);
    let later = read_scan_page(&a, doc, 1, "06/05/2025").await?;
    decide(&a, row, "reopen").await?;
    let accept = format!("/review/{row}/accept");
    let (s, v) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_asks_for_the_order(s, &v);
    let named = json!({"edits": {"effective_at": "2025-03-11T00:00:00+00:00"}});
    let (s, v) = a.post("alex", &accept, Some(named)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(payload_of(&a, row).await?["date_read_in"], "day_first");

    let (s, v) = a.post("alex", &format!("/review/{row}/reopen"), None).await?;
    assert!(!s.is_success(), "{v}");
    assert_ne!(v["detail"]["code"], "date_order_unanswered", "{v}");
    assert_eq!(answer_order(&a, doc, "month_first").await?, (vec![later], false));
    assert_eq!(status_of(&a, row).await?, "accepted");
    assert_eq!(stored_days(&a, doc).await?, ["2025-03-11"]);
    Ok(())
}

/// #655: how a printed date was read decides whether a person is asked, so only the import and the answer say it.
/// An accept that names it is refused, and so is a proposal of an agent.
#[tokio::test]
async fn no_edit_or_proposal_says_how_a_printed_date_was_read() -> R {
    let a = app().await?;
    let doc = unread_scan(&a).await?;
    let row = read_scan_page(&a, doc, 3, "11/03/2025").await?;
    assert!(answer_order(&a, doc, "day_first").await?.1);
    decide(&a, row, "reject").await?;
    assert!(answer_order(&a, doc, "month_first").await?.1);
    decide(&a, row, "reopen").await?;
    let before = payload_of(&a, row).await?;
    let accept = format!("/review/{row}/accept");
    // the accept names the day, so that only the unknown field can refuse it
    for read in ["clear", "month_first"] {
        let edits = json!({"date_read_in": read, "effective_at": "2025-11-03T00:00:00+00:00"});
        let (s, v) = a.post("alex", &accept, Some(json!({"edits": edits}))).await?;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(payload_of(&a, row).await?, before);
    }
    // beside the edits it says nothing: the question is still asked
    let (s, v) = a.post("alex", &accept, Some(json!({"date_read_in": "clear"}))).await?;
    assert_asks_for_the_order(s, &v);
    assert_eq!(payload_of(&a, row).await?, before);
    assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());

    let token = a.pat().await?;
    let mut tx = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut tx, &a, "alex").await?;
    let profile = a.family.profile("alex");
    let held = ReviewItemIn {
        kind: "candidate_row".into(),
        household_id: Some(a.family.household_id),
        profile_id: Some(profile),
        document_id: Some(document),
        payload: json!({"page_no": 1, "observation": lane_i::obs(profile, "97", json!({}))}),
        ..ReviewItemIn::default()
    };
    create_item(&mut tx, &held).await?;
    tx.commit().await?;
    let proposals = "select count(*) from review_item where kind = 'agent_proposal'";
    let before = a.count(proposals).await?;
    let body = propose_row(&a, &token, document, json!({"date_read_in": "clear"})).await?;
    assert_eq!(body["result"]["isError"], true, "{body}");
    assert_eq!(a.count(proposals).await?, before);
    // the same proposal without it is taken
    lock_order_propose(&a, &token, document).await?;
    assert_eq!(a.count(proposals).await?, before + 1);
    Ok(())
}

/// #647: an accept that arrives while the answer is being saved waits for it, and stores the day chosen.
#[tokio::test]
async fn an_accept_during_the_answer_stores_the_chosen_day() -> R {
    use ownhealth_core::acceptance::Check;
    use ownhealth_ingest_pdf::{classify::DateOrder, date_order::set_date_order};
    let a = app().await?;
    // the range holds the row after the answer, so the answer does not accept it
    let held = vec![Check::fail("range", "range_parse")];
    let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), held)]).await?;
    keep_both_readings(&a, doc, "2025-11-03").await?;
    let mut answer = a.rt.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *answer)
        .await?;
    ownhealth_core::review_locks::lock_document_for_change(&mut answer, doc, None).await?;
    let user = a.family.user("alex");
    set_date_order(&mut answer, doc, DateOrder::MonthFirst, user, 0.95, &|_| true).await?;
    let path = format!("/review/{}/accept", rows[0]);
    let save = async {
        wait_for_review_lock(&a.rt.pool, pid, None).await?;
        answer.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (accepted, saved) = tokio::join!(a.post("alex", &path, Some(json!({}))), save);
    saved?;
    let (s, v) = accepted?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"]);
    Ok(())
}

/// The same accept, from a caller who says which day the row had on their page. An answer that gives the row another
/// day leaves its kind, so only the day tells the two apart, before the answer is saved and after it.
#[tokio::test]
async fn an_accept_stores_no_other_day_than_the_one_its_caller_saw() -> R {
    use ownhealth_core::acceptance::Check;
    use ownhealth_ingest_pdf::{classify::DateOrder, date_order::set_date_order};
    let a = app().await?;
    let held = vec![Check::fail("range", "range_parse")];
    let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), held)]).await?;
    keep_both_readings(&a, doc, "2025-11-03").await?;
    let path = format!("/review/{}", rows[0]);
    let seen = async || -> anyhow::Result<(Value, String)> {
        let (s, card) = a.get("alex", &path).await?;
        assert_eq!(s, StatusCode::OK, "{card}");
        let at = card["payload"]["observation"]["effective_at"]
            .as_str()
            .unwrap_or_default();
        Ok((card["kind"].clone(), at.get(..10).unwrap_or_default().to_string()))
    };
    let accept = async |body: Value| a.post("alex", &format!("{path}/accept"), Some(body)).await;
    let (kind, day) = seen().await?;
    assert_eq!((&kind, day.as_str()), (&json!("candidate_row"), "2025-03-11"));

    let mut answer = a.rt.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *answer)
        .await?;
    ownhealth_core::review_locks::lock_document_for_change(&mut answer, doc, None).await?;
    let user = a.family.user("alex");
    set_date_order(&mut answer, doc, DateOrder::MonthFirst, user, 0.95, &|_| true).await?;
    let save = async {
        let waits = wait_for_review_lock(&a.rt.pool, pid, None).await;
        answer.commit().await?;
        waits
    };
    let (waited, saved) = tokio::join!(accept(json!({"kind": kind, "day": day})), save);
    saved?;
    for refused in [waited?, accept(json!({"kind": kind, "day": day})).await?] {
        let (s, v) = refused;
        assert_eq!(s, StatusCode::CONFLICT, "{v}");
        assert_eq!(v["detail"]["code"], "review_item_changed", "{v}");
        assert_eq!(status_of(&a, rows[0]).await?, "open");
        assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());
    }
    for wrong in [json!("11/03/2025"), json!(20250311)] {
        let (s, v) = accept(json!({"kind": kind, "day": wrong})).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    }

    let (now, day) = seen().await?;
    assert_eq!((&now, day.as_str()), (&kind, "2025-11-03"));
    let (s, v) = accept(json!({"kind": now, "day": day})).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"]);

    // the day of an item that no answer can date is not compared
    let proposal = json!({"kind": "observations", "rows": []});
    let proposal = item(&a, "alex", "agent_proposal", Some(proposal), json!({})).await?;
    let path = format!("/review/{proposal}/accept");
    let (s, v) = a.post("alex", &path, Some(json!({"day": "2025-03-11"}))).await?;
    assert_eq!(
        (s, &v["detail"]["code"]),
        (StatusCode::CONFLICT, &json!("conflict")),
        "{v}"
    );
    Ok(())
}

/// A report and its one row, dated 2025-03-11 until the answer gave it 2025-11-03. Its range still holds it.
async fn redated_row(a: &App) -> anyhow::Result<(Uuid, String)> {
    use ownhealth_core::acceptance::Check;
    let held = vec![Check::fail("range", "range_parse")];
    let (doc, rows) = two_way_document(a, "alex", None, vec![("97", json!({}), held)]).await?;
    keep_both_readings(a, doc, "2025-11-03").await?;
    let order = json!({"document_id": doc, "order": "month_first"});
    let (s, v) = a.post("alex", "/review/date-order", Some(order)).await?;
    assert_eq!((s, &v["held"]), (StatusCode::OK, &json!([rows[0]])), "{v}");
    Ok((doc, format!("/review/{}/accept", rows[0])))
}

/// A card that showed no day sends null, and the row has one now.
#[tokio::test]
async fn an_accept_from_a_card_without_a_day_stores_no_dated_row() -> R {
    let a = app().await?;
    let (doc, accept) = redated_row(&a).await?;
    let (s, v) = a.post("alex", &accept, Some(json!({"day": null}))).await?;
    assert_eq!(
        (s, &v["detail"]["code"]),
        (StatusCode::CONFLICT, &json!("review_item_changed")),
        "{v}"
    );
    assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());
    Ok(())
}

/// A caller that says no day accepts the row as it is.
#[tokio::test]
async fn an_accept_that_says_no_day_stores_the_day_of_the_row() -> R {
    let a = app().await?;
    let (doc, accept) = redated_row(&a).await?;
    let (s, v) = a.post("alex", &accept, Some(json!({"kind": "candidate_row"}))).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"]);
    Ok(())
}

/// The date that an accept names is stored, and `day` still means what the card showed.
#[tokio::test]
async fn an_accept_that_names_a_date_is_refused_for_the_day_its_card_showed() -> R {
    let a = app().await?;
    let (doc, accept) = redated_row(&a).await?;
    let edits = json!({"effective_at": "2025-03-12T08:15:00+00:00"});
    let body = |day: &str| Some(json!({"edits": edits, "day": day}));
    // neither the day before the answer nor the named date is the day of the row
    for stale in ["2025-03-11", "2025-03-12"] {
        let (s, v) = a.post("alex", &accept, body(stale)).await?;
        assert_eq!(
            (s, &v["detail"]["code"]),
            (StatusCode::CONFLICT, &json!("review_item_changed")),
            "{v}"
        );
        assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());
    }
    let (s, v) = a.post("alex", &accept, body("2025-11-03")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-03-12"]);
    Ok(())
}

/// #647: an answer that arrives while an accept with its own day is being saved waits for it, and leaves
/// the accepted row as the person decided it.
#[tokio::test]
async fn an_answer_during_an_accept_leaves_the_accepted_day() -> R {
    let a = app().await?;
    let (doc, rows) = two_way_document(&a, "alex", None, vec![("97", json!({}), vec![])]).await?;
    keep_both_readings(&a, doc, "2025-11-03").await?;
    let mut accept = a.rt.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *accept)
        .await?;
    let day = json!({"effective_at": "2025-03-12T08:15:00+00:00"});
    ownhealth_core::review::accept(&mut accept, rows[0], a.family.user("alex"), Some(&day)).await?;
    let order = json!({"document_id": doc, "order": "month_first"});
    let save = async {
        wait_for_review_lock(&a.rt.pool, pid, None).await?;
        accept.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (answered, saved) = tokio::join!(a.post("alex", "/review/date-order", Some(order)), save);
    saved?;
    let (s, v) = answered?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["released"].clone(), v["held"].clone()),
        (json!([]), json!([])),
        "{v}"
    );
    assert_eq!(stored_days(&a, doc).await?, ["2025-03-12"]);
    Ok(())
}

/// Carmen's connection to her hospital.
async fn carmen_source(a: &App) -> anyhow::Result<Uuid> {
    let fam = &a.family;
    let mut c = a.conn().await?;
    Ok(create_source(
        &mut c,
        &NewSource {
            profile_id: Some(fam.profile("carmen")),
            ..NewSource::new(fam.household_id, "smart", "Hospital LabNorte")
        },
    )
    .await?)
}

/// What a connector poller does for Carmen: the answer stored as her document, then the import.
async fn carmen_pull(a: &App, resources: Vec<Value>) -> anyhow::Result<Uuid> {
    let source = carmen_source(a).await?;
    carmen_pull_from(a, source, "pull-1", resources).await
}

/// One pull of `source` whose Bundle.id is `page`.
async fn carmen_pull_from(a: &App, source: Uuid, page: &str, resources: Vec<Value>) -> anyhow::Result<Uuid> {
    let fam = &a.family;
    let carmen = fam.profile("carmen");
    let mut c = a.conn().await?;
    let entries: Vec<Value> = resources
        .into_iter()
        .map(|r| {
            let url = format!(
                "https://fhir.labnorte.example/r4/{}/{}",
                r["resourceType"].as_str().unwrap_or_default(),
                r["id"].as_str().unwrap_or_default()
            );
            json!({"fullUrl": url, "resource": r})
        })
        .collect();
    let bytes =
        serde_json::to_vec(&json!({"resourceType": "Bundle", "id": page, "type": "searchset", "entry": entries}))?;
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(carmen), &bytes)?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("Hospital LabNorte · pull.json"),
            channel: "smart",
            source_id: Some(source),
            ..NewDocument::upload(
                fam.household_id,
                Some(carmen),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    import_pull(&mut c, &a.rt.blobs, source, doc.id).await?;
    Ok(doc.id)
}

/// Alex's categories on Carmen's profile (alex is her caregiver).
async fn alex_on_carmen(a: &App, categories: &[&str]) -> R {
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .bind(categories.iter().map(|c| c.to_string()).collect::<Vec<_>>())
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn test_a_pull_summary_shows_only_to_who_can_open_its_bundle() -> R {
    let a = app().await?;
    // a claim: OwnHealth projects no claims, so nothing read its diagnosis for sensitivity
    let claim = json!({"resourceType": "ExplanationOfBenefit", "id": "eob-1", "status": "active", "use": "claim",
        "patient": {"reference": "Patient/carmen"},
        "diagnosis": [{"sequence": 1, "diagnosisCodeableConcept": {"text": "VIH, control"}}]});
    let doc = carmen_pull(&a, vec![claim]).await?;
    let summary: Uuid =
        sqlx::query_scalar("select id from review_item where document_id = $1 and kind = 'fhir_unmapped_summary'")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    let file = format!("/documents/{doc}/file");
    let listed = |v: &Value| {
        v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|i| i["id"] == json!(summary))
    };
    // a caregiver with read:records and no read:sensitive: the bundle and its item stay closed
    let (s, v) = a.get("alex", &file).await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["detail"]["code"], "insufficient_scope");
    let (_, queue) = a.get("alex", "/review?profile=carmen").await?;
    assert!(!listed(&queue), "{queue}");
    assert!(queue.get("withheld").is_none(), "{queue}");
    assert_eq!(
        a.get("alex", &format!("/review/{summary}")).await?.0,
        StatusCode::NOT_FOUND
    );
    // read:sensitive without read:records (the scope of the bundle): still closed
    alex_on_carmen(&a, &["read:summary", "read:labs", "read:sensitive"]).await?;
    assert_eq!(a.get("alex", &file).await?.0, StatusCode::FORBIDDEN);
    assert!(!listed(&a.get("alex", "/review?profile=carmen").await?.1));
    // both: the bundle opens, and the item shows and can be dismissed
    alex_on_carmen(&a, &["read:summary", "read:records", "read:sensitive"]).await?;
    let (s, v) = a.get("alex", &file).await?;
    assert_eq!((s, &v["id"]), (StatusCode::OK, &json!("pull-1")), "{v}");
    assert!(listed(&a.get("alex", "/review?profile=carmen").await?.1));
    let (s, v) = a.post("alex", &format!("/review/{summary}/dismiss"), None).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    Ok(())
}

#[tokio::test]
async fn test_a_daily_pull_of_a_sensitive_fact_stays_closed_without_read_sensitive() -> R {
    let a = app().await?;
    let hiv = json!({"resourceType": "Condition", "id": "hiv",
        "meta": {"versionId": "1", "security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}]},
        "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
        "verificationStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
        "code": {"coding": [{"system": "http://snomed.info/sct", "code": "86406008", "display": "Human immunodeficiency virus infection"}]},
        "subject": {"reference": "Patient/carmen"}, "onsetDateTime": "2019-04"});
    let patient = json!({"resourceType": "Patient", "id": "carmen", "name": [{"family": "Ortega", "given": ["Carmen"]}],
        "birthDate": "1955-01-30", "gender": "female"});
    let source = carmen_source(&a).await?;
    let day1 = carmen_pull_from(&a, source, "day-1", vec![patient.clone(), hiv.clone()]).await?;
    let day2 = carmen_pull_from(&a, source, "day-2", vec![patient, hiv]).await?;
    // alex, her caregiver, has no read:sensitive: neither day's bundle opens
    for doc in [day1, day2] {
        let (s, v) = a.get("alex", &format!("/documents/{doc}/file")).await?;
        assert_eq!(s, StatusCode::FORBIDDEN, "{doc}: {v}");
    }
    alex_on_carmen(&a, &["read:summary", "read:records", "read:sensitive"]).await?;
    assert_eq!(
        a.get("alex", &format!("/documents/{day2}/file")).await?.0,
        StatusCode::OK
    );
    Ok(())
}

#[tokio::test]
async fn test_the_newest_fhir_import_is_named_however_many_dated_documents_come_first() -> R {
    let a = app().await?;
    let fam = &a.family;
    let carmen = fam.profile("carmen");
    let source = carmen_source(&a).await?;
    let first = carmen_pull_from(&a, source, "day-1", vec![]).await?;
    let second = carmen_pull_from(&a, source, "day-2", vec![]).await?;
    // a dated report, stored after the pulls: the list puts it first, and pulls carry no date
    let mut c = a.conn().await?;
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(carmen), b"%PDF-1.7 report")?;
    let report = create_document(
        &mut c,
        &NewDocument::upload(fam.household_id, Some(carmen), &sha, "application/pdf", 15),
    )
    .await?;
    sqlx::query("update document set collected_at = now() where id = $1")
        .bind(report.id)
        .execute(&mut *c)
        .await?;
    drop(c);
    let ids = |v: &Value| -> Vec<Value> {
        v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| i["id"].clone())
            .collect()
    };
    let (s, v) = a.get("alex", "/profiles/carmen/documents?limit=1").await?;
    assert_eq!((s, ids(&v)), (StatusCode::OK, vec![json!(report.id)]), "{v}");
    // latest=fhir: FHIR imports only, the newest stored first
    let (s, v) = a.get("alex", "/profiles/carmen/documents?latest=fhir&limit=1").await?;
    assert_eq!((s, ids(&v)), (StatusCode::OK, vec![json!(second)]), "{v}");
    let (_, v) = a.get("alex", "/profiles/carmen/documents?latest=fhir").await?;
    assert_eq!(ids(&v), [json!(second), json!(first)], "{v}");
    let (s, v) = a.get("alex", "/profiles/carmen/documents?latest=pdf").await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    Ok(())
}

/// A sync-gap alert names the vendor (a Dexcom alert says the person wears a CGM) and is closed for the
/// whole household by a dismissal. Only who manages the profile, and so its connections, sees it.
#[tokio::test]
async fn test_a_sync_gap_alert_shows_only_to_who_manages_the_connection() -> R {
    let a = app().await?;
    let message = json!({"message": {"en": "Sync has stopped for Dexcom.", "es": "Se ha interrumpido la sincronización de Dexcom."}});
    // alex is a caregiver on carmen: reads and reviews, never manages
    let carmen = item(&a, "carmen", "source_gap", Some(message.clone()), json!({})).await?;
    // alex guards lucía, who has no login: alex manages her connections
    let lucia = item(&a, "lucia", "source_gap", Some(message), json!({})).await?;
    let listed = |v: &Value, id: Uuid| {
        v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|i| i["id"] == json!(id))
    };
    let (s, v) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!listed(&v, carmen), "{v}");
    // the list gives no count of hidden items, so it does not reveal that the alert exists
    let (s, v) = a.get("alex", "/review?profile=carmen&kind=source_gap").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"], json!([]), "{v}");
    assert!(v.get("withheld").is_none(), "{v}");
    // nor does it take a page slot from an item Alex reviews
    let row = item(&a, "carmen", "candidate_row", None, json!({})).await?;
    let (s, v) = a.get("alex", "/review?profile=carmen&limit=1").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(listed(&v, row), "{v}");
    assert!(v.get("withheld").is_none(), "{v}");
    assert_eq!(
        a.get("alex", &format!("/review/{carmen}")).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        a.post("alex", &format!("/review/{carmen}/dismiss"), None).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(status_of(&a, carmen).await?, "open");
    let (s, v) = a.get("alex", "/review?profile=lucia").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(listed(&v, lucia), "{v}");
    let (s, v) = a.post("alex", &format!("/review/{lucia}/dismiss"), None).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    Ok(())
}

/// The dashboard's `review_open` counts only what the review list shows the reader. Alex is Carmen's
/// caregiver without read:records: a sync-gap alert (only who manages the profile sees it), a held
/// imaging study and a proposed relative (both read:records) are not counted, a lab row is. Alex's
/// own profile still counts all three, since Alex manages it with every scope; Sam, who only views
/// it, is shown none. A household item counts as the list for the profile shows it.
#[tokio::test]
async fn test_the_dashboard_counts_only_the_review_items_the_reader_sees() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &["read:summary", "read:labs"]).await?;
    let read = |reader: &'static str, who: &'static str| {
        let a = &a;
        async move {
            let (s, v) = a
                .get(reader, &format!("/profiles/{who}/dashboard?as_of=2026-11-07&lang=en"))
                .await?;
            assert_eq!(s, StatusCode::OK, "{v}");
            anyhow::Ok(v["review_open"].clone())
        }
    };
    let dashboard = |who: &'static str| read("alex", who);
    let message = json!({"message": {"en": "Sync has stopped for Dexcom.", "es": "Se ha interrumpido la sincronización de Dexcom."}});
    let study = json!({"patient_name": "ORTEGA^CARMEN", "study_description": "CT HEAD"});
    let relative = json!({"name": "Rosa Ortega", "relationship": "mother"});
    for (kind, payload) in [
        ("source_gap", message),
        (ownhealth_imaging::import::REVIEW_KIND, study),
        (ownhealth_core::gedcom::KIND, relative),
    ] {
        item(&a, "carmen", kind, Some(payload.clone()), json!({})).await?;
        assert_eq!(
            dashboard("carmen").await?,
            json!(0),
            "{kind} counted for a reader who cannot see it"
        );
        item(&a, "alex", kind, Some(payload), json!({})).await?;
    }
    assert_eq!(dashboard("alex").await?, json!(3), "the owner sees every kind");
    // sam only views Alex's profile and reviews nothing there, not even an item her scopes would show
    let note = json!({"kind": "note", "text": "Ask about the LDL trend"});
    item(&a, "alex", "agent_proposal", Some(note), json!({})).await?;
    assert_eq!(read("sam", "alex").await?, json!(0));
    assert_eq!(dashboard("alex").await?, json!(4));
    // a household item counts where the review list for the profile shows it: for who reviews there
    household_item(&a).await?;
    assert_eq!(read("sam", "alex").await?, json!(0));
    let (s, listed) = a.get("alex", "/review?profile=alex").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert_eq!(listed["open"], json!(5));
    assert_eq!(
        dashboard("alex").await?,
        listed["open"],
        "the dashboard and the list disagree"
    );
    // positive control: a lab row Alex may read on Carmen counts
    item(&a, "carmen", "candidate_row", None, json!({})).await?;
    assert_eq!(dashboard("carmen").await?, json!(2));
    Ok(())
}

/// An open item of the household itself, as a failed job with no profile files it.
async fn household_item(a: &App) -> anyhow::Result<Uuid> {
    let mut c = a.conn().await?;
    Ok(create_item(
        &mut c,
        &ReviewItemIn {
            kind: "job_failed".into(),
            household_id: Some(a.family.household_id),
            profile_id: None,
            payload: json!({"kind": "extract", "error": "The file did not read."}),
            reasons: vec!["x".into()],
            ..Default::default()
        },
    )
    .await?)
}

/// A household item shows only to who can review on some profile. Sam, left with her viewer grant on
/// Alex's profile alone, is not shown it, cannot open or dismiss it, and does not count it.
#[tokio::test]
async fn test_a_household_item_shows_only_to_who_reviews_somewhere() -> R {
    let a = app().await?;
    let id = household_item(&a).await?;
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id <> $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let (s, listed) = a.get("sam", "/review").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert!(!listed.to_string().contains(&id.to_string()), "{listed}");
    assert_eq!(listed["open"], json!(0));
    let (s, me) = a.get("sam", "/me").await?;
    assert_eq!(s, StatusCode::OK, "{me}");
    assert_eq!(me["review_open"], json!(0));
    assert_eq!(a.get("sam", &format!("/review/{id}")).await?.0, StatusCode::NOT_FOUND);
    let (s, v) = a.post("sam", &format!("/review/{id}/dismiss"), None).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(status_of(&a, id).await?, "open");
    // positive control: Alex reviews on his profiles and is shown it
    let (_, listed) = a.get("alex", "/review").await?;
    assert!(listed.to_string().contains(&id.to_string()), "{listed}");
    assert_eq!(a.get("alex", &format!("/review/{id}")).await?.0, StatusCode::OK);
    Ok(())
}

/// Two documents without a profile that look alike, and the item that says so: (the earlier document, the later one,
/// the item).
async fn household_look_alikes(a: &App) -> anyhow::Result<(Uuid, Uuid, Uuid)> {
    let earlier = carmen_document(a, "earlier.pdf", json!({})).await?;
    let later = carmen_document(a, "later.pdf", json!({})).await?;
    sqlx::query("update document set profile_id = null where id = any($1)")
        .bind(vec![earlier, later])
        .execute(&a.rt.pool)
        .await?;
    let near = ownhealth_core::dedup::NearDuplicate {
        document_id: earlier,
        pages: 1,
        max_phash_distance: Some(0),
        max_simhash_distance: None,
    };
    let id = {
        let mut c = a.conn().await?;
        ownhealth_core::dedup::flag_near_duplicate(&mut c, later, &near).await?
    };
    Ok((earlier, later, id))
}

/// Puts `document` on the profile of `who` in the database, which closes no item as the app's own move does.
async fn put_on(a: &App, document: Uuid, who: &str) -> R {
    sqlx::query("update document set profile_id = $2 where id = $1")
        .bind(document)
        .bind(a.family.profile(who))
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

async fn label_document_sensitive(a: &App, document: Uuid) -> R {
    sqlx::query("update document set flags = flags || '{\"sensitive\": 1}' where id = $1")
        .bind(document)
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// Issue 615: two documents without a profile look alike, so the item that says so has no profile either.
/// Everybody who reviews in the household is shown it, until the earlier document is assigned to Carmen. From
/// then on it shows only to who may open that document there: not to Sam, who has no grant on Carmen, and to
/// Alex as long as his grant opens it. Each place that lists, counts, opens or decides the item answers alike.
/// Once the earlier document is gone it shows to nobody.
#[tokio::test]
async fn i615_a_household_near_duplicate_shows_only_to_who_may_open_the_earlier_document() -> R {
    let a = app().await?;
    let (earlier, _, id) = household_look_alikes(&a).await?;
    let on: Option<Uuid> = sqlx::query_scalar("select profile_id from review_item where id = $1")
        .bind(id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(on, None, "the item is the household's");
    // an item of the household that is about no document: it shows all along
    let failed = household_item(&a).await?;

    const NO_PROFILE: &str = "both without a profile";
    let told = async |who: &str, sees: bool, when: &str| -> R {
        let open = 1 + i64::from(sees);
        for uri in ["/review".to_string(), format!("/review?profile={who}")] {
            let (s, v) = a.get(who, &uri).await?;
            assert_eq!(s, StatusCode::OK, "{when}: {who}: {uri}: {v}");
            let text = v.to_string();
            assert!(text.contains(&failed.to_string()), "{when}: {who}: {uri}: {v}");
            assert_eq!(text.contains(&id.to_string()), sees, "{when}: {who}: {uri}: {v}");
            assert_eq!(text.contains(&earlier.to_string()), sees, "{when}: {who}: {uri}: {v}");
            assert_eq!(v["open"], json!(open), "{when}: {who}: {uri}: {v}");
            assert_eq!(
                v["open_by_kind"].get("near_duplicate").is_some(),
                sees,
                "{when}: {who}: {uri}: {v}"
            );
        }
        let (s, me) = a.get(who, "/me").await?;
        assert_eq!(s, StatusCode::OK, "{when}: {who}: {me}");
        assert_eq!(me["review_open"], json!(open), "{when}: {who}: {me}");
        let agents = mcp_review_open(&a, who, who).await?;
        // the agent's token reaches that person's own profile only, so never a document on Carmen's
        let agents_see = sees && when == NO_PROFILE;
        assert_eq!(
            agents,
            json!(1 + i64::from(agents_see)),
            "{when}: {who}: an agent's count"
        );
        let (s, one) = a.get(who, &format!("/review/{id}")).await?;
        let expected = if sees { StatusCode::OK } else { StatusCode::NOT_FOUND };
        assert_eq!(s, expected, "{when}: {who}: {one}");
        if !sees {
            let missing = a.get(who, &format!("/review/{}", Uuid::new_v4())).await?.1;
            assert_eq!(one, missing, "{when}: {who}: a hidden item answers as a missing one");
            for decision in ["accept", "reject", "dismiss"] {
                let uri = format!("/review/{id}/{decision}");
                let (s, v) = a.post(who, &uri, Some(json!({"reason": "Not the same"}))).await?;
                assert_eq!(s, StatusCode::NOT_FOUND, "{when}: {who}: {decision}: {v}");
            }
            assert_eq!(status_of(&a, id).await?, "open", "{when}: {who}");
        }
        Ok(())
    };
    for who in ["alex", "sam"] {
        told(who, true, NO_PROFILE).await?;
    }

    put_on(&a, earlier, "carmen").await?;
    alex_on_carmen(&a, &["read:summary", "read:records"]).await?;
    told("sam", false, "the earlier one is Carmen's").await?;
    told("alex", true, "the earlier one is Carmen's").await?;

    label_document_sensitive(&a, earlier).await?;
    told("alex", false, "the earlier one is sensitive").await?;
    alex_on_carmen(&a, &["read:summary", "read:records", "read:sensitive"]).await?;
    told("alex", true, "Alex reads sensitive records of Carmen").await?;

    // the database deletes no document that another one still names
    sqlx::query("update document set near_duplicate_of = null where near_duplicate_of = $1")
        .bind(earlier)
        .execute(&a.rt.pool)
        .await?;
    sqlx::query("delete from document where id = $1")
        .bind(earlier)
        .execute(&a.rt.pool)
        .await?;
    for who in ["alex", "sam"] {
        told(who, false, "the earlier one is gone").await?;
    }
    Ok(())
}

/// Issue 615: emergency access opens the earlier document to Alex, and an item that only asks for that document shows
/// to him. The household's item does not: his own grant decides there, whichever profile he asks for.
#[tokio::test]
async fn i615_emergency_access_shows_no_household_near_duplicate() -> R {
    let a = app().await?;
    let (earlier, _, id) = household_look_alikes(&a).await?;
    put_on(&a, earlier, "carmen").await?;
    // his own grant does not open the document: emergency access never adds read:sensitive, so it is read:records here
    alex_on_carmen(&a, &["read:summary", "read:labs"]).await?;
    // an item on Carmen's profile that shows to who may open the earlier document
    let pointer = item(
        &a,
        "carmen",
        "fhir_unmapped_summary",
        Some(json!({"resource_type": "ExplanationOfBenefit", "count": 1})),
        json!({}),
    )
    .await?;
    sqlx::query("update review_item set document_id = $1 where id = $2")
        .bind(earlier)
        .bind(pointer)
        .execute(&a.rt.pool)
        .await?;
    let (s, v) = a.get("alex", &format!("/review/{pointer}")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "without emergency access: {v}");

    sqlx::query(
        "insert into break_glass_request \
         (profile_id, contact_user_id, categories, reason, requested_at, activates_at, owner_feed_at, activated_at, expires_at, status) \
         values ($1, $2, array['read:records'], 'Emergency review', now() - interval '2 minutes', \
                 now() - interval '1 minute', now() - interval '1 minute', now() - interval '1 minute', \
                 now() + interval '1 day', 'active')",
    )
    .bind(a.family.profile("carmen"))
    .bind(a.family.user("alex"))
    .execute(&a.rt.pool)
    .await?;
    for uri in ["/review?profile=carmen", "/review"] {
        let (s, v) = a.get("alex", uri).await?;
        assert_eq!(s, StatusCode::OK, "{uri}: {v}");
        let text = v.to_string();
        assert!(
            text.contains(&pointer.to_string()),
            "{uri}: emergency access is on: {v}"
        );
        assert!(
            !text.contains(&id.to_string()),
            "{uri}: the household's item shows: {v}"
        );
        assert!(
            v["open_by_kind"].get("near_duplicate").is_none(),
            "{uri}: it is counted: {v}"
        );
    }
    let (s, v) = a.get("alex", &format!("/review/{pointer}")).await?;
    assert_eq!(s, StatusCode::OK, "emergency access is on: {v}");
    let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "the household's item opens: {v}");
    Ok(())
}

/// Issue 615: how many open items a document has follows the list, for the household's item too. The app closes the item
/// when it moves the later document, so the database puts that one on Alex's profile here.
#[tokio::test]
async fn i615_a_document_counts_a_household_near_duplicate_only_when_the_list_shows_it() -> R {
    let a = app().await?;
    let (earlier, later, id) = household_look_alikes(&a).await?;
    put_on(&a, later, "alex").await?;
    put_on(&a, earlier, "carmen").await?;
    alex_on_carmen(&a, &["read:summary", "read:records"]).await?;
    for (when, open) in [("he may open the earlier one", 1), ("the earlier one is sensitive", 0)] {
        if open == 0 {
            label_document_sensitive(&a, earlier).await?;
        }
        let (s, one) = a.get("alex", &format!("/documents/{later}")).await?;
        assert_eq!(s, StatusCode::OK, "{when}: {one}");
        assert_eq!(one["open_review"], json!(open), "{when}: the document: {one}");
        let (s, list) = a.get("alex", "/profiles/alex/documents").await?;
        assert_eq!(s, StatusCode::OK, "{when}: {list}");
        let row = list["items"]
            .as_array()
            .and_then(|rows| rows.iter().find(|d| d["id"] == json!(later)))
            .ok_or_else(|| anyhow::anyhow!("the list leaves the document out: {list}"))?;
        assert_eq!(row["open_review"], json!(open), "{when}: the document list: {row}");
        let (s, queue) = a
            .get("alex", &format!("/review?profile=alex&document_id={later}"))
            .await?;
        assert_eq!(s, StatusCode::OK, "{when}: {queue}");
        assert_eq!(
            queue["items"].to_string().contains(&id.to_string()),
            open == 1,
            "{when}: the review list: {queue}"
        );
    }
    Ok(())
}

/// A C-CDA document of Carmen's whose import held a sensitive value and a plain one, with the flags
/// the import writes: the section titles, how many resources were sensitive or not projected, and how
/// many items it queued for review.
async fn carmen_ccda_with_held_values(a: &App) -> anyhow::Result<Uuid> {
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, flags) \
         values ($1, $2, decode($3, 'hex'), 'resumen.xml', 'application/hl7-cda+xml', 3, $4) returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("carmen"))
    .bind(ownhealth_core::ids::token_hex(32))
    .bind(json!({
        "ccda": {"title": "Resumen", "sections": [{"title": "Salud sexual", "kind": "social_history", "entries": 1}]},
        "sensitive": 2,
        "unprojected": 1,
        "import": {"queued": 2, "reasons": {"unmapped": 2}},
    }))
    .fetch_one(&a.rt.pool)
    .await?;
    let hidden = item(
        a,
        "carmen",
        "candidate_row",
        None,
        json!({"value_num": "1", "printed_value": "1", "value_canonical": "1", "printed_name": "VIH Ac",
               "sensitivity": ["sexual_health"]}),
    )
    .await?;
    let plain = item(a, "carmen", "candidate_row", None, json!({})).await?;
    sqlx::query("update review_item set document_id = $1 where id = any($2)")
        .bind(doc)
        .bind(vec![hidden, plain])
        .execute(&a.rt.pool)
        .await?;
    Ok(doc)
}

/// Alex's view of Carmen's document `doc`: its detail, its row in the document list, and how many of its
/// items the review list shows him.
async fn read_carmen_document(a: &App, doc: Uuid) -> anyhow::Result<(Value, Value, usize)> {
    let (s, one) = a.get("alex", &format!("/documents/{doc}")).await?;
    assert_eq!(s, StatusCode::OK, "{one}");
    let (s, list) = a.get("alex", "/profiles/carmen/documents").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let listed = list["items"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["id"] == json!(doc)))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("the list leaves the document out: {list}"))?;
    let (s, queue) = a
        .get("alex", &format!("/review?profile=carmen&document_id={doc}"))
        .await?;
    assert_eq!(s, StatusCode::OK, "{queue}");
    Ok((one, listed, queue["items"].as_array().map_or(0, Vec::len)))
}

/// U-L4: a document's C-CDA section titles and its sensitive and unprojected counts reach only a reader
/// with read:sensitive, and its pending-review count holds only the items the review list shows the
/// reader, in the document detail and in the document list alike. Alex is Carmen's caregiver, first
/// without read:sensitive, then with it.
#[tokio::test]
async fn test_a_documents_review_flags_and_count_follow_what_the_reader_sees() -> R {
    let a = app().await?;
    let doc = carmen_ccda_with_held_values(&a).await?;
    let flags = |v: &Value| -> Vec<String> {
        let mut keys: Vec<String> = v["flags"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort();
        keys
    };
    let (one, listed, shown) = read_carmen_document(&a, doc).await?;
    assert_eq!(shown, 1, "the review list hides the sensitive item from a caregiver");
    for v in [&one, &listed] {
        assert!(flags(v).is_empty(), "flags without read:sensitive: {v}");
        assert_eq!(
            v["open_review"],
            json!(shown),
            "the count holds an item the list hides: {v}"
        );
    }
    // a SMART Health Card's rows are the file's content: from a sensitive card they show only with
    // read:sensitive, as the file does; a plain card shows them to every reader of the document. An
    // Apple Health export's record types it did not import (sexual activity here) need read:sensitive.
    let shc = |text: &str| {
        json!({"shc": [{"iss": "https://issuer.labnorte.example", "host": "issuer.labnorte.example",
            "kid": "k", "issued": "2026-10-22T12:00:00Z", "expires": null, "jws": "ab",
            "entries": [{"type": "Observation", "date": "2026-03-02", "text": text}]}]})
    };
    let sensitive_card = carmen_document(&a, "tarjeta-vih.json", shc("VIH 1+2 Ac: Positivo")).await?;
    let held = item(
        &a,
        "carmen",
        "candidate_row",
        None,
        json!({"printed_name": "VIH Ac", "sensitivity": ["sexual_health"]}),
    )
    .await?;
    sqlx::query("update review_item set document_id = $1 where id = $2")
        .bind(sensitive_card)
        .bind(held)
        .execute(&a.rt.pool)
        .await?;
    let plain_card = carmen_document(&a, "tarjeta-gripe.json", shc("Gripe 2026")).await?;
    let apple = carmen_document(
        &a,
        "export.zip",
        json!({"apple_health": {"samples": 3, "duplicates": 1, "not_imported": {"skipped:HKCategoryTypeIdentifierSexualActivity": 2}}}),
    )
    .await?;
    let (card, card_listed) = carmen_flags(&a, sensitive_card).await?;
    for f in [&card, &card_listed] {
        assert!(f.get("shc").is_none(), "card rows of a sensitive card: {f}");
        // F-SHCPHOTO: the card is still a card, so the page shows that its rows are withheld and never
        // renders (or requests) its photo as a plain scan
        assert_eq!(f["shc_withheld"], json!(true), "{f}");
    }
    let (card, card_listed) = carmen_flags(&a, plain_card).await?;
    for f in [&card, &card_listed] {
        assert_eq!(f["shc"][0]["entries"][0]["text"], "Gripe 2026", "{f}");
        assert!(f.get("shc_withheld").is_none(), "{f}");
    }
    let (export, export_listed) = carmen_flags(&a, apple).await?;
    for f in [&export, &export_listed] {
        assert_eq!(f["apple_health"], json!({"total": 4}), "{f}");
    }

    alex_on_carmen(&a, &["read:summary", "read:labs", "read:records", "read:sensitive"]).await?;
    let (one, listed, shown) = read_carmen_document(&a, doc).await?;
    assert_eq!(shown, 2);
    for v in [&one, &listed] {
        assert_eq!(flags(v), ["ccda", "import", "sensitive", "unprojected"], "{v}");
        assert_eq!(v["open_review"], json!(2), "{v}");
    }
    let (card, card_listed) = carmen_flags(&a, sensitive_card).await?;
    for f in [&card, &card_listed] {
        assert_eq!(f["shc"][0]["entries"][0]["text"], "VIH 1+2 Ac: Positivo", "{f}");
        assert!(f.get("shc_withheld").is_none(), "{f}");
    }
    let (export, export_listed) = carmen_flags(&a, apple).await?;
    for f in [&export, &export_listed] {
        assert_eq!(
            f["apple_health"]["not_imported"]["skipped:HKCategoryTypeIdentifierSexualActivity"], 2,
            "{f}"
        );
    }
    // read:sensitive goes with the document's own scope: a C-CDA document is read with read:records,
    // so read:labs plays no part
    alex_on_carmen(&a, &["read:summary", "read:records", "read:sensitive"]).await?;
    let (one, listed) = carmen_flags(&a, doc).await?;
    for f in [&one, &listed] {
        assert!(f.get("ccda").is_some() && f.get("import").is_some(), "{f}");
    }
    Ok(())
}

/// A document of Carmen's (no type: read with read:records) with these flags.
async fn carmen_document(a: &App, filename: &str, flags: Value) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, flags) \
         values ($1, $2, decode($3, 'hex'), $4, 'application/octet-stream', 3, $5) returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("carmen"))
    .bind(ownhealth_core::ids::token_hex(32))
    .bind(filename)
    .bind(flags)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// The flags Alex is shown of Carmen's document `doc`: in its detail, and in its row of the list.
async fn carmen_flags(a: &App, doc: Uuid) -> anyhow::Result<(Value, Value)> {
    let (s, one) = a.get("alex", &format!("/documents/{doc}")).await?;
    assert_eq!(s, StatusCode::OK, "{one}");
    let (s, list) = a.get("alex", "/profiles/carmen/documents").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let listed = list["items"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["id"] == json!(doc)))
        .map(|i| i["flags"].clone())
        .ok_or_else(|| anyhow::anyhow!("the list leaves the document out: {list}"))?;
    Ok((one["flags"].clone(), listed))
}

/// An open item of the household itself (no profile) on document `doc`.
async fn household_item_on(a: &App, kind: &str, doc: Uuid, payload: Value) -> anyhow::Result<Uuid> {
    let mut c = a.conn().await?;
    Ok(create_item(
        &mut c,
        &ReviewItemIn {
            kind: kind.into(),
            household_id: Some(a.family.household_id),
            profile_id: None,
            document_id: Some(doc),
            payload,
            ..ReviewItemIn::default()
        },
    )
    .await?)
}

/// `open_review` of each document holds what the review list shows the reader for that document: its
/// own items the reader may see, plus the household's own items on it (a failed job, not a sync alert,
/// which the list takes only on a profile it names). A pull's grouped item on a sensitive bundle stays
/// out for a reader the bundle would not open for. Two documents with different counts keep their
/// own. A member who cannot review on the profile is shown 0.
#[tokio::test]
async fn test_open_review_counts_per_document_what_the_list_shows() -> R {
    let a = app().await?;
    let first = carmen_document(&a, "informe.xml", json!({})).await?;
    let bundle = carmen_document(&a, "bundle.json", json!({"sensitive": 1})).await?;
    for doc in [first, first, bundle] {
        let id = item(&a, "carmen", "candidate_row", None, json!({})).await?;
        sqlx::query("update review_item set document_id = $1 where id = $2")
            .bind(doc)
            .bind(id)
            .execute(&a.rt.pool)
            .await?;
    }
    household_item_on(
        &a,
        "job_failed",
        first,
        json!({"kind": "import.pdf", "error": "unreadable"}),
    )
    .await?;
    household_item_on(&a, "source_gap", first, json!({})).await?;
    let grouped = item(
        &a,
        "carmen",
        "fhir_unmapped_summary",
        Some(json!({"resource_type": "ExplanationOfBenefit", "count": 1})),
        json!({}),
    )
    .await?;
    sqlx::query("update review_item set document_id = $1 where id = $2")
        .bind(bundle)
        .bind(grouped)
        .execute(&a.rt.pool)
        .await?;
    let counts = |list: &Value| -> Vec<(Value, Value)> {
        let mut out: Vec<(Value, Value)> = list["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["id"] == json!(first) || d["id"] == json!(bundle))
            .map(|d| (d["filename"]["text"].clone(), d["open_review"].clone()))
            .collect();
        out.sort_by_key(|(name, _)| name.to_string());
        out
    };
    // Alex is Carmen's caregiver: he reviews, without read:sensitive
    let (s, list) = a.get("alex", "/profiles/carmen/documents").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(
        counts(&list),
        [(json!("bundle.json"), json!(1)), (json!("informe.xml"), json!(3))],
        "{list}"
    );
    for (doc, n) in [(first, 3), (bundle, 1)] {
        let (s, queue) = a
            .get("alex", &format!("/review?profile=carmen&document_id={doc}"))
            .await?;
        assert_eq!(s, StatusCode::OK, "{queue}");
        assert_eq!(queue["items"].as_array().map(Vec::len), Some(n), "{queue}");
        let (s, one) = a.get("alex", &format!("/documents/{doc}")).await?;
        assert_eq!(s, StatusCode::OK, "{one}");
        assert_eq!(one["open_review"], json!(n), "{one}");
    }
    // as a viewer he reads the same documents and reviews none of them
    sqlx::query("update profile_grant set role = 'viewer' where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .execute(&a.rt.pool)
        .await?;
    let (s, list) = a.get("alex", "/profiles/carmen/documents").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(
        counts(&list),
        [(json!("bundle.json"), json!(0)), (json!("informe.xml"), json!(0))],
        "{list}"
    );
    Ok(())
}

/// U-F1: a FHIR resource a file import held unmapped (`fhir_unmapped` with the whole `resource`) shows
/// on the terms of the fact it would be: an Observation with the scope of its category, any other type
/// with read:records, and a sensitive one (a security label) with read:sensitive too. The same rule
/// holds for the document's count.
#[tokio::test]
async fn test_a_held_fhir_resource_shows_only_with_its_scope_and_read_sensitive() -> R {
    let a = app().await?;
    let doc = carmen_document(&a, "vacunas.json", json!({})).await?;
    let held = |resource: Value| {
        json!({"projection": null, "note": "not-done", "resource_type": resource["resourceType"],
               "json_pointer": "/entry/0/resource", "src": {"import_ref": "vacunas#1"}, "resource": resource})
    };
    let mut ids = Vec::new();
    for resource in [
        json!({"resourceType": "Immunization", "status": "not-done",
               "vaccineCode": {"text": "HIV vaccine trial dose (synthetic)"},
               "meta": {"security": [{"code": "R"}, {"code": "HIV"}]}}),
        json!({"resourceType": "Immunization", "status": "not-done", "vaccineCode": {"text": "Influenza"}}),
        json!({"resourceType": "Observation", "status": "cancelled",
               "category": [{"coding": [{"code": "laboratory"}]}], "code": {"text": "Glucosa"}}),
        json!({"resourceType": "Observation", "status": "cancelled",
               "category": [{"coding": [{"code": "vital-signs"}]}], "code": {"text": "Tension arterial"}}),
    ] {
        let id = item(&a, "carmen", "fhir_unmapped", Some(held(resource)), json!({})).await?;
        sqlx::query("update review_item set document_id = $1 where id = $2")
            .bind(doc)
            .bind(id)
            .execute(&a.rt.pool)
            .await?;
        ids.push(id);
    }
    let (hiv, flu, glucose, pressure) = (ids[0], ids[1], ids[2], ids[3]);
    let shown = |grant: &'static [&'static str]| {
        let a = &a;
        async move {
            alex_on_carmen(a, grant).await?;
            let (s, queue) = a.get("alex", "/review?profile=carmen").await?;
            assert_eq!(s, StatusCode::OK, "{queue}");
            let mut listed: Vec<Uuid> = Vec::new();
            for id in [hiv, flu, glucose, pressure] {
                let in_list = queue["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|i| i["id"] == json!(id));
                let one = a.get("alex", &format!("/review/{id}")).await?.0;
                assert_eq!(
                    in_list,
                    one == StatusCode::OK,
                    "{grant:?}: list and item disagree on {id}"
                );
                if in_list {
                    listed.push(id);
                }
            }
            if grant.contains(&"read:records") {
                let (s, one) = a.get("alex", &format!("/documents/{doc}")).await?;
                assert_eq!(s, StatusCode::OK, "{one}");
                assert_eq!(one["open_review"], json!(listed.len()), "{grant:?}: {one}");
            }
            anyhow::Ok(listed)
        }
    };
    assert_eq!(shown(&["read:summary", "read:labs"]).await?, [glucose], "labs only");
    assert_eq!(
        shown(&["read:summary", "read:records"]).await?,
        [flu],
        "records, no read:sensitive"
    );
    assert_eq!(
        shown(&["read:summary", "read:labs", "read:records", "read:sensitive"]).await?,
        [hiv, flu, glucose],
        "every scope but read:vitals"
    );
    assert_eq!(
        shown(&["read:summary", "read:vitals"]).await?,
        [pressure],
        "a vital-signs Observation needs read:vitals, not read:labs"
    );
    Ok(())
}

/// #499: a held row names the connection or lab that sent it, in its source label and its alias
/// group. A reviewer who may not see that issuer sees neither, as on the row once it is accepted; a
/// reader of the issuer sees both as stored.
#[tokio::test]
async fn test_a_held_row_shows_its_issuer_only_to_a_reader_of_it() -> R {
    let a = app().await?;
    let pid = a.family.profile("carmen");
    let observation = serde_json::to_value(lane_i::obs(
        pid,
        "72",
        json!({"category": "vital-signs", "printed_name": "Pulso", "printed_unit": "/min", "unit_ucum": "/min",
               "unit_canonical": "/min", "loinc": "8867-4", "alias_group": "pulso@labnorte",
               "printed_ref_range": null, "ref_high": null}),
    ))?;
    let payload = json!({"observation": observation, "src": {"kind": "fhir_import", "profile_id": pid.to_string(),
                         "label": "Hospital LabNorte · Observation · 2026-09-14"}});
    let id = item(&a, "carmen", "candidate_row", Some(payload), json!({})).await?;
    let seen = |grant: &'static [&'static str]| {
        let a = &a;
        async move {
            alex_on_carmen(a, grant).await?;
            let (s, one) = a.get("alex", &format!("/review/{id}")).await?;
            assert_eq!(s, StatusCode::OK, "{grant:?}: {one}");
            let (s, queue) = a.get("alex", "/review?profile=carmen").await?;
            assert_eq!(s, StatusCode::OK, "{queue}");
            let listed = queue["items"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|i| i["id"] == json!(id))
                .cloned()
                .unwrap_or(Value::Null);
            assert_eq!(
                listed["payload"], one["payload"],
                "{grant:?}: the list and the item agree"
            );
            anyhow::Ok((
                one["payload"]["src"]["label"].clone(),
                one["payload"]["observation"]["alias_group"].clone(),
            ))
        }
    };
    assert_eq!(
        seen(&["read:summary", "read:vitals"]).await?,
        (json!("FHIR import · Observation · 2026-09-14"), json!("pulso@provider")),
        "a reviewer of vitals who may not read lab reports"
    );
    assert_eq!(
        seen(&["read:summary", "read:vitals", "read:labs"]).await?,
        (
            json!("Hospital LabNorte · Observation · 2026-09-14"),
            json!("pulso@labnorte")
        ),
        "a reader of lab reports sees the issuer as stored"
    );
    Ok(())
}

/// The first held row of a group is judged by its own document, as its accepted row will be: a reader of
/// that document sees the lab, with no lab-report right. Once a lab report stands behind the group too,
/// that reader needs the right for it as well.
#[tokio::test]
async fn test_the_first_held_row_of_a_group_is_judged_by_its_own_document() -> R {
    let a = app().await?;
    let pid = a.family.profile("carmen");
    let vitals = |day: &str| {
        lane_i::obs(
            pid,
            "72",
            json!({"category": "vital-signs", "printed_name": "Pulso", "printed_unit": "/min", "unit_ucum": "/min",
                   "unit_canonical": "/min", "loinc": "8867-4", "alias_group": "pulso@labnorte",
                   "printed_ref_range": null, "ref_high": null, "day": day}),
        )
    };
    // a document of no lab type: it needs read:records
    let doc = carmen_document(&a, "visita.pdf", json!({})).await?;
    let payload = json!({"observation": serde_json::to_value(vitals("2026-09-14"))?,
                         "src": {"kind": "fhir_import", "profile_id": pid.to_string(), "document_id": doc,
                                 "label": "Hospital LabNorte · Observation · 2026-09-14"}});
    let id = item(&a, "carmen", "candidate_row", Some(payload), json!({})).await?;
    let group = async |grant: &[&str]| -> anyhow::Result<Value> {
        alex_on_carmen(&a, grant).await?;
        let (s, one) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{grant:?}: {one}");
        Ok(one["payload"]["observation"]["alias_group"].clone())
    };
    let reads_document = ["read:summary", "read:vitals", "read:records"];
    assert_eq!(
        group(&reads_document).await?,
        "pulso@labnorte",
        "no row is accepted yet"
    );

    let lab = carmen_document(&a, "analitica.pdf", json!({})).await?;
    sqlx::query("update document set doc_type = 'lab_report' where id = $1")
        .bind(lab)
        .execute(&a.rt.pool)
        .await?;
    let mut accepted = vitals("2026-03-02");
    accepted.document_id = Some(lab);
    let mut c = a.conn().await?;
    ownhealth_core::observations::commit_observation(
        &mut c,
        &accepted,
        &ownhealth_core::provenance::SrcRef::New(lane_i::manual_src()),
        ownhealth_core::observations::CommitOptions::new("person"),
    )
    .await?;
    drop(c);
    assert_eq!(
        group(&reads_document).await?,
        "pulso@provider",
        "a lab report the reader may not read"
    );
    assert_eq!(
        group(&["read:summary", "read:vitals", "read:records", "read:labs"]).await?,
        "pulso@labnorte"
    );
    Ok(())
}

/// #499 with #432: one held row can name its issuer and carry a range a pregnancy decides. Each rule
/// hides its own part for the reader who lacks its right, and neither undoes the other: a reviewer of
/// vitals alone sees neither the issuer nor the assessment.
#[tokio::test]
async fn test_a_held_row_hides_its_issuer_and_its_pregnancy_assessment_together() -> R {
    let a = app().await?;
    let pid = a.family.profile("carmen");
    let mut observation = serde_json::to_value(lane_i::obs(
        pid,
        "72",
        json!({"category": "vital-signs", "printed_name": "Pulso", "printed_unit": "/min", "unit_ucum": "/min",
               "unit_canonical": "/min", "loinc": "8867-4", "alias_group": "pulso@labnorte",
               "printed_ref_range": "60 - 100", "ref_low": "60", "ref_high": "100"}),
    ))?;
    observation["ref_basis"] =
        json!({"source": "received", "unit": "/min", "lang": "en", "pregnancy_range_sent": true});
    let range_check = json!({"name": "range", "ok": false, "reason": "range_parse"});
    let payload = json!({"observation": observation, "checks": [range_check],
                         "src": {"kind": "fhir_import", "profile_id": pid.to_string(),
                                 "label": "Hospital LabNorte · Observation · 2026-09-14"}});
    let id = item(&a, "carmen", "candidate_row", Some(payload), json!({})).await?;
    let hidden_issuer = (json!("FHIR import · Observation · 2026-09-14"), json!("pulso@provider"));
    let issuer = (
        json!("Hospital LabNorte · Observation · 2026-09-14"),
        json!("pulso@labnorte"),
    );
    let readers: [(&[&str], bool, bool); 4] = [
        (&["read:summary", "read:vitals"], false, false),
        (&["read:summary", "read:vitals", "read:labs"], true, false),
        (&["read:summary", "read:vitals", "read:sensitive"], false, true),
        (
            &["read:summary", "read:vitals", "read:labs", "read:sensitive"],
            true,
            true,
        ),
    ];
    for (grant, reads_issuer, reads_sensitive) in readers {
        alex_on_carmen(&a, grant).await?;
        let (s, one) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{grant:?}: {one}");
        let (s, queue) = a.get("alex", "/review?profile=carmen").await?;
        assert_eq!(s, StatusCode::OK, "{grant:?}: {queue}");
        let listed = queue["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["id"] == json!(id))
            .cloned()
            .unwrap_or(Value::Null);
        assert_eq!(
            listed["payload"], one["payload"],
            "{grant:?}: the list and the item agree"
        );
        let shown = &one["payload"]["observation"];
        assert_eq!(
            &(one["payload"]["src"]["label"].clone(), shown["alias_group"].clone()),
            if reads_issuer { &issuer } else { &hidden_issuer },
            "{grant:?}: the issuer"
        );
        for key in ["ref_low", "ref_high", "printed_ref_range"] {
            assert_eq!(!shown[key].is_null(), reads_sensitive, "{grant:?}: {key}: {one}");
        }
        assert_eq!(
            one["payload"]["checks"],
            if reads_sensitive {
                json!([range_check])
            } else {
                json!([])
            },
            "{grant:?}: the range check"
        );
    }
    Ok(())
}

/// #328 review round 4: a relative an export marked restricted (the generic restriction, no category
/// label) is as sensitive in review as a labelled one. A `FamilyMemberHistory` a file import held
/// unmapped shows its resource only with read:sensitive, a held relative (`member`) that carries the
/// restriction does too, and its document counts as sensitive (`oh_held_is_sensitive`). The same
/// relative without the restriction shows with read:records alone.
#[tokio::test]
async fn test_a_restricted_relative_held_in_review_needs_read_sensitive() -> R {
    use ownhealth_core::family;
    let a = app().await?;
    let relative = |restricted: bool| {
        let mut r = json!({"resourceType": "FamilyMemberHistory", "status": "completed",
            "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "XGRFTH"}]},
            "name": "Synthetic relative"});
        if restricted {
            family::mark_restricted(&mut r);
            // our tag alone: no HL7 confidentiality code, no category label
            r["meta"]["security"] = json!([]);
        }
        r
    };
    let held_resource = |resource: Value| {
        json!({"projection": null, "note": "relationship not mapped", "resource_type": "FamilyMemberHistory",
               "json_pointer": "/entry/1/resource", "src": {"import_ref": "familia#1"}, "resource": resource})
    };
    let held_member = |restricted: bool| json!({"projection": null, "member": {"relationship": "PGRFTH", "sensitivity": [], "restricted": restricted}});
    let mut ids = Vec::new();
    let mut docs = Vec::new();
    for (name, payload) in [
        ("restricted.json", held_resource(relative(true))),
        ("plain.json", held_resource(relative(false))),
        ("restricted-member.json", held_member(true)),
        ("plain-member.json", held_member(false)),
    ] {
        let doc = carmen_document(&a, name, json!({})).await?;
        let id = item(&a, "carmen", "fhir_unmapped", Some(payload), json!({})).await?;
        sqlx::query("update review_item set document_id = $1 where id = $2")
            .bind(doc)
            .bind(id)
            .execute(&a.rt.pool)
            .await?;
        ids.push(id);
        docs.push(doc);
    }
    let shown = |grant: &'static [&'static str]| {
        let a = &a;
        let ids = ids.clone();
        async move {
            alex_on_carmen(a, grant).await?;
            let (s, queue) = a.get("alex", "/review?profile=carmen").await?;
            assert_eq!(s, StatusCode::OK, "{queue}");
            let mut listed = Vec::new();
            for (i, id) in ids.iter().enumerate() {
                let in_list = queue["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|item| item["id"] == json!(id));
                let one = a.get("alex", &format!("/review/{id}")).await?.0;
                assert_eq!(
                    in_list,
                    one == StatusCode::OK,
                    "{grant:?}: list and item disagree on {i}"
                );
                if in_list {
                    listed.push(i);
                }
            }
            anyhow::Ok(listed)
        }
    };
    assert_eq!(
        shown(&["read:summary", "read:records"]).await?,
        [1, 3],
        "a restricted relative held in review showed without read:sensitive"
    );
    assert_eq!(
        shown(&["read:summary", "read:records", "read:sensitive"]).await?,
        [0, 1, 2, 3],
        "control: read:sensitive shows every one"
    );
    // the document of a held restricted relative is sensitive; the plain one's is not
    let sensitive = |doc: Uuid| {
        let pool = a.rt.pool.clone();
        async move {
            anyhow::Ok(
                sqlx::query_scalar::<_, bool>("select oh_document_is_sensitive($1)")
                    .bind(doc)
                    .fetch_one(&pool)
                    .await?,
            )
        }
    };
    assert!(
        sensitive(docs[2]).await?,
        "the document of a restricted held relative is not sensitive"
    );
    assert!(
        !sensitive(docs[3]).await?,
        "control: the plain held relative's document"
    );
    // A raw held resource counts through its document's `sensitive` flag, which the importer
    // writes from every entry before any routes (fhir `Run::scan`); the SQL rule does not read
    // `payload->'resource'`. Flag both documents of raw relatives as the importer does: the
    // restricted one is sensitive, the plain one is not (#328 review round 5, Gemini 8).
    for (i, restricted) in [(0, true), (1, false)] {
        let flagged = ownhealth_ingest_structured::fhir::mapping::is_sensitive(&relative(restricted));
        if flagged {
            sqlx::query("update document set flags = flags || '{\"sensitive\": 1}' where id = $1")
                .bind(docs[i])
                .execute(&a.rt.pool)
                .await?;
        }
        assert_eq!(
            sensitive(docs[i]).await?,
            restricted,
            "the document of a held raw relative (restricted {restricted}) as the importer flags it"
        );
    }
    Ok(())
}

/// CR-REVIEWPAGE: a page holds only items the reader may see. With 450 older held activity values a
/// labs-only reviewer may not see and one newer lab value they may, the first page shows the lab value
/// and `open` counts it. 450 is more than two read batches (review_shown::SCAN_BATCH, 200), so the lab
/// value is found only if the list reads on past every batch that held nothing visible. `offset` skips
/// visible items only, and `limit` counts visible items.
#[tokio::test]
async fn test_a_review_page_holds_the_visible_items_past_any_number_of_hidden_ones() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &["read:summary", "read:labs"]).await?;
    let hidden = item(&a, "carmen", "candidate_row", None, json!({"category": "activity"})).await?;
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, payload, reasons, created_at) \
         select household_id, profile_id, kind, payload, reasons, created_at - make_interval(secs => g) \
         from review_item, generate_series(1, 449) g where id = $1",
    )
    .bind(hidden)
    .execute(&a.rt.pool)
    .await?;
    let lab = item(&a, "carmen", "candidate_row", None, json!({})).await?;
    let page = |query: &'static str| {
        let a = &a;
        async move {
            let (s, v) = a.get("alex", &format!("/review?profile=carmen{query}")).await?;
            assert_eq!(s, StatusCode::OK, "{v}");
            let ids: Vec<Value> = v["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|i| i["id"].clone())
                .collect();
            anyhow::Ok((ids, v["open"].clone()))
        }
    };
    assert_eq!(page("").await?, (vec![json!(lab)], json!(1)));
    assert_eq!(page("&limit=1").await?, (vec![json!(lab)], json!(1)));
    assert_eq!(page("&offset=1").await?, (vec![], json!(1)));
    // positive control: with read:wearables he sees all 451, oldest first, a page at a time
    sqlx::query("update profile_grant set categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .bind(vec![
            "read:summary".to_string(),
            "read:labs".to_string(),
            "read:wearables".to_string(),
        ])
        .execute(&a.rt.pool)
        .await?;
    let (ids, open) = page("&limit=100").await?;
    assert_eq!((ids.len(), open), (100, json!(451)));
    assert_ne!(ids[0], json!(lab));
    let (ids, open) = page("&offset=400").await?;
    assert_eq!((ids.len(), ids.last(), open), (51, Some(&json!(lab)), json!(451)));
    assert_eq!(page("&offset=450").await?, (vec![json!(lab)], json!(451)));
    Ok(())
}

/// CR-FHIRALIAS: a held FHIR Observation shows on the terms of the category the importer would give
/// it. The importer reads `social-history` as `survey` and `imaging` or `procedure` as `exam`, which
/// need read:vitals; an Observation with no category is a lab value.
#[tokio::test]
async fn test_a_held_fhir_observation_takes_the_scope_of_its_imported_category() -> R {
    let a = app().await?;
    let doc = carmen_document(&a, "observaciones.json", json!({})).await?;
    let held = |code: Option<&str>| {
        let mut resource = json!({"resourceType": "Observation", "status": "cancelled", "code": {"text": "Peso"}});
        if let Some(code) = code {
            resource["category"] = json!([{"coding": [{"code": code}]}]);
        }
        json!({"projection": null, "note": "not-done", "resource_type": "Observation",
               "json_pointer": "/entry/0/resource", "src": {"import_ref": "obs#1"}, "resource": resource})
    };
    let mut ids = Vec::new();
    for code in [Some("social-history"), Some("imaging"), Some("procedure"), None] {
        let id = item(&a, "carmen", "fhir_unmapped", Some(held(code)), json!({})).await?;
        sqlx::query("update review_item set document_id = $1 where id = $2")
            .bind(doc)
            .bind(id)
            .execute(&a.rt.pool)
            .await?;
        ids.push(id);
    }
    let shown = |grant: &'static [&'static str]| {
        let a = &a;
        let ids = ids.clone();
        async move {
            alex_on_carmen(a, grant).await?;
            let mut listed = Vec::new();
            for id in ids {
                let one = a.get("alex", &format!("/review/{id}")).await?.0;
                if one == StatusCode::OK {
                    listed.push(id);
                }
            }
            anyhow::Ok(listed)
        }
    };
    assert_eq!(shown(&["read:summary", "read:labs"]).await?, [ids[3]], "labs only");
    assert_eq!(shown(&["read:summary", "read:vitals"]).await?, ids[..3], "vitals only");
    Ok(())
}

/// L-JOBFAILDOC: a failed job of the household itself can name a document of a profile the reviewing
/// reader cannot read. Sam reviews on her own profile, so she sees the household's item, but not the
/// document of Carmen's it names, nor the error its import wrote. Alex, who reads Carmen's documents,
/// gets both.
#[tokio::test]
async fn test_a_household_item_names_its_document_only_to_a_reader_of_that_document() -> R {
    let a = app().await?;
    let doc = carmen_document(&a, "informe_carmen.pdf", json!({})).await?;
    let id = household_item_on(
        &a,
        "job_failed",
        doc,
        json!({"kind": "import.pdf", "error": "informe_carmen.pdf: unreadable"}),
    )
    .await?;
    for (who, sees) in [("sam", false), ("alex", true)] {
        let (s, listed) = a.get(who, "/review").await?;
        assert_eq!(s, StatusCode::OK, "{listed}");
        let row = listed["items"]
            .as_array()
            .and_then(|items| items.iter().find(|i| i["id"] == json!(id)).cloned())
            .ok_or_else(|| anyhow::anyhow!("{who}: the household item is not listed: {listed}"))?;
        let (s, one) = a.get(who, &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{one}");
        for got in [&row, &one] {
            assert_eq!(got["document_id"] == json!(doc), sees, "{who}: {got}");
            assert_eq!(
                got.to_string().contains("informe_carmen"),
                sees,
                "{who}: the error quotes the document: {got}"
            );
            assert_eq!(got["payload"]["kind"], json!("import.pdf"), "{who}: {got}");
        }
    }
    Ok(())
}

/// F-FAILEDJOBDOC: a failed job on a profile can name a document the reviewing reader cannot read: a
/// lab report needs read:labs. Alex reviews on Carmen's profile with read:records alone, so he sees the
/// failed job but not the document it names nor the error its import wrote, in the list and in the
/// detail. With read:labs he gets both.
#[tokio::test]
async fn test_a_failed_job_on_a_profile_names_its_document_only_to_a_reader_of_that_document() -> R {
    let a = app().await?;
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
         values ($1, $2, decode($3, 'hex'), 'analitica_carmen.pdf', 'application/pdf', 3, 'lab_report') returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("carmen"))
    .bind(ownhealth_core::ids::token_hex(32))
    .fetch_one(&a.rt.pool)
    .await?;
    let id = {
        let mut c = a.conn().await?;
        create_item(
            &mut c,
            &ReviewItemIn {
                kind: "job_failed".into(),
                household_id: Some(a.family.household_id),
                profile_id: Some(a.family.profile("carmen")),
                document_id: Some(doc),
                payload: json!({"kind": "import.pdf", "error": "analitica_carmen.pdf: unreadable"}),
                reasons: vec!["x".into()],
                ..ReviewItemIn::default()
            },
        )
        .await?
    };
    for (grant, sees) in [
        (&["read:summary", "read:records"][..], false),
        (&["read:summary", "read:records", "read:labs"][..], true),
    ] {
        alex_on_carmen(&a, grant).await?;
        let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
        assert_eq!(s, StatusCode::OK, "{listed}");
        let row = listed["items"]
            .as_array()
            .and_then(|items| items.iter().find(|i| i["id"] == json!(id)).cloned())
            .ok_or_else(|| anyhow::anyhow!("{grant:?}: the failed job is not listed: {listed}"))?;
        let (s, one) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{one}");
        for got in [&row, &one] {
            assert_eq!(got["document_id"] == json!(doc), sees, "{grant:?}: {got}");
            assert_eq!(
                got.to_string().contains("analitica_carmen"),
                sees,
                "{grant:?}: the error quotes the document: {got}"
            );
            assert_eq!(got["payload"]["kind"], json!("import.pdf"), "{grant:?}: {got}");
        }
    }
    Ok(())
}

/// F-DOCFILTER: a `document_id` filter on a document the reader cannot read answers as one on a
/// document that does not exist: no items. Sam reviews on her own profile, so the household's failed
/// job shows to her, but filtering on Carmen's document it names must not tell her that it does.
/// Alex, who reads Carmen's documents, gets the item through the same filter.
#[tokio::test]
async fn test_a_document_filter_on_an_unreadable_document_finds_nothing() -> R {
    let a = app().await?;
    let doc = carmen_document(&a, "informe_carmen.pdf", json!({})).await?;
    let id = household_item_on(
        &a,
        "job_failed",
        doc,
        json!({"kind": "import.pdf", "error": "unreadable"}),
    )
    .await?;
    let filtered = |who: &'static str, doc: Uuid| {
        let a = &a;
        async move {
            let (s, v) = a.get(who, &format!("/review?document_id={doc}")).await?;
            assert_eq!(s, StatusCode::OK, "{v}");
            anyhow::Ok(
                v["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|i| i["id"].clone())
                    .collect::<Vec<_>>(),
            )
        }
    };
    assert_eq!(
        filtered("sam", doc).await?,
        Vec::<Value>::new(),
        "sam cannot read the document"
    );
    assert_eq!(
        filtered("sam", Uuid::new_v4()).await?,
        Vec::<Value>::new(),
        "no such document"
    );
    assert_eq!(filtered("alex", doc).await?, [json!(id)], "a reader of the document");
    // without the filter Sam still sees the household's item, its document left out
    let (_, listed) = a.get("sam", "/review").await?;
    assert!(listed.to_string().contains(&id.to_string()), "{listed}");
    Ok(())
}

/// F-GROUPEDPROFILE: a pull's grouped item shows to whoever the file route would serve its bundle. A
/// move leaves the item, dismissed, on the profile the bundle came from, so the check reads the
/// profile the bundle is on now: once Carmen's bundle moves to Sam's profile, Alex's dismissed list
/// on Carmen no longer shows the item, and its detail answers 404.
#[tokio::test]
async fn test_a_grouped_item_follows_the_profile_its_bundle_is_on_now() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &["read:summary", "read:records"]).await?;
    let doc = carmen_document(&a, "Hospital LabNorte · pull.json", json!({})).await?;
    let summary = json!({"projection": null, "resource_type": "Coverage", "count": 1});
    let id = item(&a, "carmen", "fhir_unmapped_summary", Some(summary), json!({})).await?;
    sqlx::query("update review_item set document_id = $1, status = 'dismissed' where id = $2")
        .bind(doc)
        .bind(id)
        .execute(&a.rt.pool)
        .await?;
    let shown = || async {
        let (s, v) = a.get("alex", "/review?profile=carmen&status=dismissed").await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let listed = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|i| i["id"] == json!(id));
        anyhow::Ok((listed, a.get("alex", &format!("/review/{id}")).await?.0))
    };
    assert_eq!(shown().await?, (true, StatusCode::OK), "on Carmen's profile");
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(a.family.profile("sam"))
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(shown().await?, (false, StatusCode::NOT_FOUND), "moved to Sam's profile");
    Ok(())
}

/// F-BATCHSNAP: the review list and its counts read the queue a batch at a time, each batch in its own
/// statement. A row closed between two batches must not move an open row out of reach: with 201 open
/// rows, the first batch reads 200; one of them closes; the next batch still reads the 201st.
#[tokio::test]
async fn test_a_review_scan_reaches_every_open_row_when_one_closes_between_batches() -> R {
    let a = app().await?;
    let older = item(&a, "carmen", "candidate_row", None, json!({})).await?;
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, payload, reasons, created_at) \
         select household_id, profile_id, kind, payload, reasons, created_at - make_interval(secs => g) \
         from review_item, generate_series(1, 199) g where id = $1",
    )
    .bind(older)
    .execute(&a.rt.pool)
    .await?;
    let newest = item(&a, "carmen", "candidate_row", None, json!({})).await?;
    let mut conn = a.conn().await?;
    let mut scan = Scan::new(
        ItemQuery {
            household_id: Some(a.family.household_id),
            profile_ids: Some(vec![a.family.profile("carmen")]),
            status: Some("open".into()),
            ..ItemQuery::default()
        },
        &[],
    );
    let first = scan.next(&mut conn).await?;
    assert_eq!(first.len(), 200);
    assert!(first.iter().all(|i| i.id != newest));
    sqlx::query("update review_item set status = 'dismissed' where id = $1")
        .bind(first[0].id)
        .execute(&a.rt.pool)
        .await?;
    let second: Vec<Uuid> = scan.next(&mut conn).await?.iter().map(|i| i.id).collect();
    assert_eq!(second, [newest], "the 201st open row");
    assert!(scan.next(&mut conn).await?.is_empty());
    Ok(())
}

/// Which of `ids` Alex may open on Carmen's profile with `grant`, by `GET /review/{id}`, and the
/// review list's `open` total for Carmen.
async fn alex_opens(a: &App, grant: &[&str], ids: &[Uuid]) -> anyhow::Result<(Vec<Uuid>, Value)> {
    alex_on_carmen(a, grant).await?;
    let mut opened = Vec::new();
    for id in ids {
        if a.get("alex", &format!("/review/{id}")).await?.0 == StatusCode::OK {
            opened.push(*id);
        }
    }
    let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    let in_list: Vec<Uuid> = listed["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["id"].as_str().and_then(|id| Uuid::parse_str(id).ok()))
        .filter(|id| ids.contains(id))
        .collect();
    assert_eq!(in_list, opened, "the list shows what the item route opens");
    Ok((opened, listed["open"].clone()))
}

/// U7-IMPORTFAIL: a structured import that failed before its document existed keeps the upload's name
/// in its error. `GET /api/jobs` shows that error only with read:records on the job's profile, so the
/// review item shows on the same terms, in the list, its `open` total and the item route.
#[tokio::test]
async fn test_a_structured_import_that_failed_before_its_document_needs_read_records() -> R {
    let a = app().await?;
    let mut ids = Vec::new();
    for kind in ["import.fhir_bundle", "import.apple_health", "import.ccda"] {
        let payload = json!({"job_id": 1, "kind": kind, "attempts": 3, "payload_document_id": null,
                             "error": "historia_carmen.json: the uploaded file is not in the blob store"});
        ids.push(item(&a, "carmen", "job_failed", Some(payload), json!({})).await?);
    }
    let (opened, labs_open) = alex_opens(&a, &["read:summary", "read:labs"], &ids).await?;
    assert_eq!(opened, Vec::<Uuid>::new(), "labs only");
    let (opened, records_open) = alex_opens(&a, &["read:summary", "read:labs", "read:records"], &ids).await?;
    assert_eq!(opened, ids, "with read:records");
    assert_eq!(
        records_open.as_i64(),
        labs_open.as_i64().map(|n| n + 3),
        "the open total follows"
    );
    Ok(())
}

/// U7-FAMILYMEMBER: a held relative (a FamilyMemberHistory under `payload.member`) shows on the family
/// list's terms: read:records, and read:sensitive too for a relative with a sensitivity tag.
#[tokio::test]
async fn test_a_held_relative_shows_only_with_read_records_and_read_sensitive() -> R {
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let held = |sensitivity: &[&str]| {
        json!({"projection": "family_member", "resource_type": "FamilyMemberHistory",
               "json_pointer": "/entry/0/resource", "src": {"import_ref": "familia#1"},
               "member": {"profile_id": carmen, "relationship": "mother", "display_name": "Madre de Carmen",
                          "deceased": false, "conditions": [], "sensitivity": sensitivity}})
    };
    let plain = item(&a, "carmen", "fhir_unmapped", Some(held(&[])), json!({})).await?;
    let tagged = item(&a, "carmen", "fhir_unmapped", Some(held(&["mental_health"])), json!({})).await?;
    let ids = [plain, tagged];
    assert_eq!(
        alex_opens(&a, &["read:summary", "read:labs"], &ids).await?.0,
        Vec::<Uuid>::new(),
        "labs only"
    );
    assert_eq!(
        alex_opens(&a, &["read:summary", "read:records"], &ids).await?.0,
        [plain],
        "records"
    );
    assert_eq!(
        alex_opens(&a, &["read:summary", "read:records", "read:sensitive"], &ids)
            .await?
            .0,
        ids,
        "records and read:sensitive"
    );
    Ok(())
}

/// U7-CATCODE: a held Observation takes the importer's category: the first `category` whose first code
/// the importer knows, else laboratory. `local-vitals` comes first in its coding, so the importer reads
/// the whole category as unknown and the Observation as a lab value, whatever codes follow; a second
/// category that is `vital-signs` makes it a vital sign.
#[tokio::test]
async fn test_a_held_observation_takes_the_category_the_importer_chooses() -> R {
    let a = app().await?;
    let held = |category: Value| {
        json!({"projection": null, "note": "no-value", "resource_type": "Observation",
               "json_pointer": "/entry/0/resource", "src": {"import_ref": "obs#2"},
               "resource": {"resourceType": "Observation", "status": "final", "code": {"text": "Tensión"},
                            "category": category}})
    };
    let one_coding = item(
        &a,
        "carmen",
        "fhir_unmapped",
        Some(held(
            json!([{"coding": [{"code": "local-vitals"}, {"code": "vital-signs"}]}]),
        )),
        json!({}),
    )
    .await?;
    let second_category = item(
        &a,
        "carmen",
        "fhir_unmapped",
        Some(held(
            json!([{"coding": [{"code": "local-vitals"}]}, {"coding": [{"code": "vital-signs"}]}]),
        )),
        json!({}),
    )
    .await?;
    let ids = [one_coding, second_category];
    assert_eq!(
        alex_opens(&a, &["read:summary", "read:labs"], &ids).await?.0,
        [one_coding],
        "labs"
    );
    assert_eq!(
        alex_opens(&a, &["read:summary", "read:vitals", "read:sensitive"], &ids)
            .await?
            .0,
        [second_category],
        "vitals"
    );
    Ok(())
}

/// R7-L2: a failed job's review item shows on the terms `GET /api/jobs` shows that job's error
/// (`ownhealth_mcp::review_shown::job_reader`): a wearables import needs read:wearables on its
/// profile, and a PDF import that names no document shows to nobody. The list, the item route, the
/// list's `open` total and the dashboard's `review_open` (MCP get_health_status reads the same count)
/// agree.
#[tokio::test]
async fn test_a_failed_wearables_or_pdf_import_shows_on_the_terms_of_its_job() -> R {
    let a = app().await?;
    let failed = |kind: &str, error: &str| json!({"job_id": 1, "kind": kind, "attempts": 3, "payload_document_id": null, "error": error});
    let mut wearables = Vec::new();
    for kind in [
        "import.fit",
        "import.gadgetbridge",
        "import.cgm_csv",
        "import.garmin_zip",
        "import.strava_zip",
        "import.fitbit_takeout",
    ] {
        let payload = failed(
            kind,
            "glucosa_carmen.csv: 12 readings below 54 mg/dL could not be stored",
        );
        wearables.push(item(&a, "carmen", "job_failed", Some(payload), json!({})).await?);
    }
    let pdf = failed(
        "import.pdf",
        "analitica_carmen.pdf: the uploaded file is not in the blob store",
    );
    let pdf = item(&a, "carmen", "job_failed", Some(pdf), json!({})).await?;
    let ids: Vec<Uuid> = wearables.iter().copied().chain([pdf]).collect();
    let dashboard = || async {
        let (s, v) = a
            .get("alex", "/profiles/carmen/dashboard?as_of=2026-11-07&lang=en")
            .await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        anyhow::Ok(v["review_open"].clone())
    };
    let records = ["read:summary", "read:labs", "read:vitals", "read:records"];
    let (opened, without) = alex_opens(&a, &records, &ids).await?;
    assert_eq!(opened, Vec::<Uuid>::new(), "without read:wearables");
    assert_eq!(dashboard().await?, without, "the dashboard and the list agree");
    let all = [
        "read:summary",
        "read:labs",
        "read:vitals",
        "read:records",
        "read:wearables",
    ];
    let (opened, with) = alex_opens(&a, &all, &ids).await?;
    assert_eq!(
        opened, wearables,
        "with read:wearables; never the PDF import that names no document"
    );
    assert_eq!(with.as_i64(), without.as_i64().map(|n| n + 6), "the open total follows");
    assert_eq!(dashboard().await?, with, "the dashboard and the list agree");
    Ok(())
}

/// The Import & review cards count each kind from `open_by_kind`, not from the list's page. With 120
/// older lab rows, more than the default page of 100, and one newer genome item, the first page holds
/// no genome item, and `open_by_kind` still counts it and every lab row.
#[tokio::test]
async fn test_open_by_kind_counts_the_whole_queue_past_the_first_page() -> R {
    let a = app().await?;
    let row = item(&a, "alex", "candidate_row", None, json!({})).await?;
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, payload, reasons, created_at) \
         select household_id, profile_id, kind, payload, reasons, created_at - make_interval(secs => g) \
         from review_item, generate_series(1, 119) g where id = $1",
    )
    .bind(row)
    .execute(&a.rt.pool)
    .await?;
    let genome = item(
        &a,
        "alex",
        "genome_reinterpretation",
        Some(json!({"gene": "TEST1"})),
        json!({}),
    )
    .await?;
    let (s, v) = a.get("alex", "/review?profile=alex").await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let page = v["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(page.len(), 100);
    assert!(
        page.iter().all(|i| i["id"] != json!(genome)),
        "the genome item is past the page"
    );
    assert_eq!(
        v["open_by_kind"],
        json!({"candidate_row": 120, "genome_reinterpretation": 1})
    );
    assert_eq!(v["open"], json!(121));
    // a kind filter narrows the page, never the counts the cards read
    let (s, v) = a
        .get("alex", "/review?profile=alex&kind=genome_reinterpretation")
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(v["open_by_kind"]["candidate_row"], json!(120));
    Ok(())
}

/// Wait until a backend in this test's database is blocked by the given transaction.
async fn wait_for_review_lock(pool: &sqlx::PgPool, blocker: i32, waiter: Option<i32>) -> R {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "select exists (
                select 1 from pg_stat_activity
                where datname = current_database() and wait_event_type = 'Lock'
                  and ($2::int is null or pid = $2) and $1 = any(pg_blocking_pids(pid))
            )",
        )
        .bind(blocker)
        .bind(waiter)
        .fetch_one(pool)
        .await?;
        if waiting {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "no lock wait behind backend {blocker}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

/// Accepting a `document_identity` item filed on a profile locks the profile before locking the
/// document, matching `delete_profile`, so concurrent profile deletion never deadlocks (40P01).
#[tokio::test]
async fn test_document_identity_accept_and_profile_delete_do_not_deadlock() -> R {
    let a = app().await?;
    let f = &a.family;
    let alex = f.profile("alex");
    let lucia = f.profile("lucia");
    let mut tx = a.rt.pool.begin().await?;
    let (doc, _) = lab_document(&mut tx, &a, "alex").await?;
    let id = create_item(
        &mut tx,
        &ReviewItemIn {
            household_id: Some(f.household_id),
            profile_id: Some(alex),
            document_id: Some(doc),
            kind: "document_identity".into(),
            payload: json!({
                "document_id": doc.to_string(),
                "uploaded_to": alex.to_string(),
                "suggested_profile_id": lucia.to_string(),
            }),
            reasons: vec!["identity_mismatch".into()],
            ..ReviewItemIn::default()
        },
    )
    .await?;
    tx.commit().await?;

    // Hold the document so the real deletion pauses after locking Alex. Approval must
    // wait on the deletion's profile lock, even though the document is locked elsewhere.
    let mut hold = a.rt.pool.begin().await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(doc)
        .fetch_one(&mut *hold)
        .await?;
    let mut del_tx = a.rt.pool.begin().await?;
    let deleter: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *del_tx)
        .await?;
    let uri = format!("/review/{id}/accept");
    let delete_fut = async {
        ownhealth_auth::household::delete_profile(&mut del_tx, alex).await?;
        del_tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let accept_fut = async {
        wait_for_review_lock(&a.rt.pool, holder, Some(deleter)).await?;
        a.post("alex", &uri, Some(json!({}))).await
    };
    let release_fut = async {
        let blocked = wait_for_review_lock(&a.rt.pool, deleter, None).await;
        hold.commit().await?;
        blocked
    };
    let (accept_res, delete_res, released) = tokio::join!(accept_fut, delete_fut, release_fut);
    released?;
    delete_res?;
    let (status, body) = accept_res?;
    assert_ne!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "accept hit internal error (likely deadlock): {body}"
    );
    assert!(
        matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
        "expected 404 or 403 after profile deletion, got {status}: {body}"
    );
    Ok(())
}

#[tokio::test]
async fn profile_delete_does_not_upgrade_its_profile_lock() -> R {
    use ownhealth_core::access::{lock_profile_for_key_share, lock_profile_for_share};

    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut fk = a.rt.pool.begin().await?;
    assert!(lock_profile_for_key_share(&mut fk, profile).await?);
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *fk)
        .await?;
    let mut del_tx = a.rt.pool.begin().await?;
    let deleter: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *del_tx)
        .await?;
    let delete = async {
        ownhealth_auth::household::delete_profile(&mut del_tx, profile).await?;
        del_tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let share = async {
        wait_for_review_lock(&a.rt.pool, holder, Some(deleter)).await?;
        // PostgreSQL deadlock detection reports 40P01 on either side if delete
        // already holds NO KEY UPDATE and is now waiting to upgrade it.
        assert!(lock_profile_for_share(&mut fk, profile).await?);
        fk.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (deleted, shared) = tokio::join!(delete, share);
    shared?;
    deleted
}

/// Rejecting an Alex `document_identity` item, moving its PDF to Lucía, and reopening the item:
/// approval must lock the document's current owner (Lucía) before locking the document row,
/// rather than only locking the item's previous profile (Alex).
#[tokio::test]
async fn test_document_identity_reopened_after_move_locks_current_owner() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let f = &a.family;
    let alex = f.profile("alex");
    let lucia = f.profile("lucia");
    let mut tx = a.rt.pool.begin().await?;
    let (doc, _) = lab_document(&mut tx, &a, "alex").await?;
    let id = create_item(
        &mut tx,
        &ReviewItemIn {
            household_id: Some(f.household_id),
            profile_id: Some(alex),
            document_id: Some(doc),
            kind: "document_identity".into(),
            payload: json!({
                "document_id": doc.to_string(),
                "uploaded_to": alex.to_string(),
                "suggested_profile_id": alex.to_string(),
            }),
            reasons: vec!["identity_mismatch".into()],
            ..ReviewItemIn::default()
        },
    )
    .await?;
    tx.commit().await?;

    // 1. Reject the Alex identity item.
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{id}/reject"),
            Some(json!({"reason": "will move manually"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");

    // 2. Move its PDF from Alex to Lucía.
    let (s, v) = a
        .post(
            "alex",
            &format!("/documents/{doc}/assign"),
            Some(json!({"profile": "lucia"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");

    // 3. Reopen the identity item.
    let (s, v) = a.post("alex", &format!("/review/{id}/reopen"), None).await?;
    assert_eq!(s, StatusCode::OK, "{v}");

    // 4. Hold Lucía's profile FOR NO KEY UPDATE (e.g., concurrent import).
    let mut hold_tx = a.rt.pool.begin().await?;
    sqlx::query("select 1 from profile where id = $1 for no key update")
        .bind(lucia)
        .execute(&mut *hold_tx)
        .await?;

    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *hold_tx)
        .await?;
    let uri = format!("/review/{id}/accept");
    let accept_fut = a.post("alex", &uri, Some(json!({})));
    let hold_fut = async {
        wait_for_review_lock(&a.rt.pool, holder, None).await?;
        // Because accept must lock Lucía before locking the document, the document row is still
        // unlocked and NOWAIT succeeds immediately without deadlocking.
        sqlx::query("select 1 from document where id = $1 for update nowait")
            .bind(doc)
            .execute(&mut *hold_tx)
            .await?;
        hold_tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };

    let (accept_res, hold_res) = tokio::join!(accept_fut, hold_fut);
    hold_res?;
    let (s, v) = accept_res?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, alex);
    Ok(())
}

#[tokio::test]
async fn test_document_identity_locks_destination_profile_and_grant_before_document() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let f = &a.family;
    let alex = f.profile("alex");
    let lucia = f.profile("lucia");
    let mut tx = a.rt.pool.begin().await?;
    let (doc, _) = lab_document(&mut tx, &a, "alex").await?;
    let id = create_item(
        &mut tx,
        &ReviewItemIn {
            household_id: Some(f.household_id),
            profile_id: Some(alex),
            document_id: Some(doc),
            kind: "document_identity".into(),
            payload: json!({
                "document_id": doc.to_string(),
                "uploaded_to": alex.to_string(),
                "suggested_profile_id": lucia.to_string(),
            }),
            reasons: vec!["identity_mismatch".into()],
            ..ReviewItemIn::default()
        },
    )
    .await?;
    tx.commit().await?;

    // Concurrently revoke Alex's import authority on the destination profile (Lucía).
    let mut revoke_tx = a.rt.pool.begin().await?;
    sqlx::query("update profile_grant set role = 'viewer' where profile_id = $1 and user_id = $2")
        .bind(lucia)
        .bind(f.user("alex"))
        .execute(&mut *revoke_tx)
        .await?;

    let uri = format!("/review/{id}/accept");
    let accept_fut = a.post("alex", &uri, Some(json!({})));
    let revoke_fut = async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_locks l join pg_stat_activity act on act.pid = l.pid \
                 where not l.granted and act.datname = current_database()",
            )
            .fetch_one(&a.rt.pool)
            .await?;
            if waiting > 0 {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                // On unfixed code, accept never waits on the destination grant and already finished.
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        let mut probe = a.rt.pool.begin().await?;
        let destination_lock = sqlx::query("select 1 from profile where id = $1 for no key update nowait")
            .bind(lucia)
            .execute(&mut *probe)
            .await;
        probe.rollback().await?;
        let destination_locked = match destination_lock {
            Ok(_) => false,
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03") => true,
            Err(e) => return Err(e.into()),
        };
        // If accept locked the destination grant before the document, the document is still unlocked.
        let doc_free = sqlx::query("select 1 from document where id = $1 for update nowait")
            .bind(doc)
            .execute(&mut *revoke_tx)
            .await
            .is_ok();
        revoke_tx.commit().await?;
        Ok::<_, anyhow::Error>((doc_free, destination_locked))
    };

    let (accept_res, doc_free_res) = tokio::join!(accept_fut, revoke_fut);
    let (doc_free, destination_locked) = doc_free_res?;
    let (status, body) = accept_res?;
    assert!(
        doc_free,
        "accept must lock destination grant before locking the document"
    );
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "accept must reject after destination import grant is revoked: {body}"
    );
    assert!(
        destination_locked,
        "accept must hold the destination profile while waiting on its grant"
    );
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(
        owner, alex,
        "document must stay on Alex when destination grant was revoked"
    );
    Ok(())
}

#[tokio::test]
async fn assignment_retries_when_the_old_source_grant_disappears() -> R {
    assignment_retries_after_owner_and_grant_change(false).await
}

#[tokio::test]
async fn assignment_retries_when_the_owner_changes_during_the_initial_grant_check() -> R {
    assignment_retries_after_owner_and_grant_change(true).await
}

async fn assignment_retries_after_owner_and_grant_change(pause_initial_grant_check: bool) -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let actor = a.family.user("alex");
    let source = a.family.profile("alex");
    let middle = a.family.profile("lucia");
    let destination = a.family.profile("sam");
    let mut setup = a.rt.pool.begin().await?;
    sqlx::query("update profile_grant set role = 'guardian' where profile_id = $1 and user_id = $2")
        .bind(destination)
        .bind(actor)
        .execute(&mut *setup)
        .await?;
    let (doc, _) = lab_document(&mut setup, &a, "alex").await?;
    setup.commit().await?;

    let mut competing = a.rt.pool.begin().await?;
    if pause_initial_grant_check {
        // The first grant check reaches this table after reading the committed owner.
        sqlx::query("lock table profile_grant in access exclusive mode")
            .execute(&mut *competing)
            .await?;
    }
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(source)
        .fetch_one(&mut *competing)
        .await?;
    ownhealth_ingest_pdf::assign_document_as_system(&mut competing, &a.rt.blobs, doc, middle, actor, None).await?;
    sqlx::query("delete from profile_grant where profile_id = $1 and user_id = $2")
        .bind(source)
        .bind(actor)
        .execute(&mut *competing)
        .await?;

    let uri = format!("/documents/{doc}/assign");
    let assign = a.post("alex", &uri, Some(json!({"profile": "sam"})));
    let release = async {
        let waiting = wait_for_review_lock(&a.rt.pool, blocker, None).await;
        competing.commit().await?;
        waiting
    };
    let (result, released) = tokio::join!(assign, release);
    released?;
    let (status, body) = result?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, destination);
    Ok(())
}

fn grounded_proposal(profile: Uuid, document: Uuid) -> Value {
    json!({
        "kind": "observations",
        "rows": [{
            "input": {"page": 1},
            "bbox": [70.0, 120.0, 105.0, 134.0],
            "observation": lane_i::obs(profile, "97", json!({"document_id": document})),
        }],
    })
}

#[tokio::test]
async fn review_lock_order_agent_accept_and_document_move() -> R {
    ownhealth_mcp::register();
    let a = app().await?;
    let profile = a.family.profile("alex");
    let destination = a.family.profile("lucia");
    let actor = a.family.user("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, "alex").await?;
    let proposal = create_item(
        &mut setup,
        &ReviewItemIn {
            kind: "agent_proposal".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            document_id: Some(document),
            payload: grounded_proposal(profile, document),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    setup.commit().await?;

    let mut moving = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *moving)
        .await?;
    // Pause the move after locking both profiles and the document, before dismissing the proposal.
    sqlx::query("select id from profile where id = any($1) order by id for share")
        .bind(&[profile, destination][..])
        .execute(&mut *moving)
        .await?;
    let mover: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(document)
        .fetch_one(&mut *moving)
        .await?;
    let uri = format!("/review/{proposal}/accept");
    let approving = a.post("alex", &uri, Some(json!({})));
    let moving = async {
        wait_for_review_lock(&a.rt.pool, mover, None).await?;
        ownhealth_ingest_pdf::assign_document_as_system(&mut moving, &a.rt.blobs, document, destination, actor, None)
            .await
            .map_err(|e| anyhow::anyhow!("document move failed: {e:?}"))?;
        moving.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (approved, moved) = tokio::join!(approving, moving);
    moved?;
    let (status, body) = approved?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "conflict");
    assert_eq!(status_of(&a, proposal).await?, "dismissed");
    let owner: Uuid = sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(document)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(owner, destination);
    assert_eq!(count(&a, "observation", profile).await?, 0);
    Ok(())
}

/// Issue 571: a hand correction of a result and a move of its document both finish. The move is paused
/// with its locks on both profiles and the document, before it withdraws the result.
#[tokio::test]
async fn review_lock_order_manual_correction_and_document_move() -> R {
    let a = app().await?;
    let (source, destination) = (a.family.profile("alex"), a.family.profile("lucia"));
    let actor = a.family.user("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, "alex").await?;
    setup.commit().await?;
    let stored = stored_from(&a, source, document).await?;
    let body = json!({"name": "Colesterol LDL", "value": "79", "unit": "mg/dL", "date": "2026-09-14",
                      "corrects": stored, "reason": "typo"});

    let mut moving = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *moving)
        .await?;
    sqlx::query("select id from profile where id = any($1) order by id for share")
        .bind(&[source, destination][..])
        .execute(&mut *moving)
        .await?;
    let mover: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(document)
        .fetch_one(&mut *moving)
        .await?;
    let correcting = a.post("alex", "/profiles/alex/manual-observations", Some(body));
    let moving = async {
        wait_for_review_lock(&a.rt.pool, mover, None).await?;
        let moved = ownhealth_ingest_pdf::assign_document_as_system(
            &mut moving,
            &a.rt.blobs,
            document,
            destination,
            actor,
            None,
        )
        .await;
        if moved.is_ok() {
            moving.commit().await?;
        } else {
            moving.rollback().await?;
        }
        Ok::<_, anyhow::Error>(moved)
    };
    let (corrected, moved) = tokio::join!(correcting, moving);
    let (moved, (status, body)) = (moved?, corrected?);
    assert!(
        moved.is_ok(),
        "the move failed: {moved:?}; the correction answered {status}: {body}"
    );
    // the move withdrew the result, so there is nothing left to correct
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(live_results(&a, document).await?, 0);
    assert_eq!(owner_of(&a, document).await?, destination);
    Ok(())
}

/// A result of `profile` that came from `document`.
async fn stored_from(a: &App, profile: Uuid, document: Uuid) -> anyhow::Result<Uuid> {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::SrcRef;
    let mut c = a.conn().await?;
    let row = lane_i::obs(profile, "97", json!({"document_id": document}));
    let src = SrcRef::New(lane_i::manual_src());
    Ok(commit_observation(&mut c, &row, &src, CommitOptions::new("person"))
        .await?
        .id)
}

async fn live_results(a: &App, document: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from observation where document_id = $1 and status in ('current', 'provisional')",
    )
    .bind(document)
    .fetch_one(&a.rt.pool)
    .await?)
}

async fn owner_of(a: &App, document: Uuid) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar("select profile_id from document where id = $1")
        .bind(document)
        .fetch_one(&a.rt.pool)
        .await?)
}

/// Issue 571, the other order: the move waits for a correction that came first, then withdraws the
/// corrected result as well.
#[tokio::test]
async fn review_lock_order_document_move_waits_for_a_correction() -> R {
    use ownhealth_ingest_structured::manual::{ManualObservation, add_manual_observation};
    let a = app().await?;
    let (source, destination) = (a.family.profile("alex"), a.family.profile("lucia"));
    let actor = a.family.user("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, "alex").await?;
    setup.commit().await?;
    let stored = stored_from(&a, source, document).await?;

    let mut correcting = a.rt.pool.begin().await?;
    let corrector: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *correcting)
        .await?;
    let typed = ManualObservation {
        profile_id: source,
        user_id: actor,
        name: "Colesterol LDL",
        value: "79",
        unit: Some("mg/dL"),
        effective_at: chrono::DateTime::parse_from_rfc3339("2026-09-14T08:00:00+00:00")?,
        note: None,
        category: None,
        loinc: None,
        value_code: None,
        corrects: Some(stored),
        reason: Some("typo"),
    };
    let corrected = add_manual_observation(&mut correcting, &typed).await?;
    let moving = async {
        let mut c = a.conn().await?;
        let moved =
            ownhealth_ingest_pdf::assign_document_as_system(&mut c, &a.rt.blobs, document, destination, actor, None)
                .await;
        Ok::<_, anyhow::Error>(moved)
    };
    let committing = async {
        let waited = wait_for_review_lock(&a.rt.pool, corrector, None).await;
        correcting.commit().await?;
        waited
    };
    let (moved, committed) = tokio::join!(moving, committing);
    committed?;
    let moved = moved?;
    assert!(moved.is_ok(), "the move failed: {moved:?}");
    let status: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(corrected.id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(status, "retracted");
    assert_eq!(live_results(&a, document).await?, 0);
    assert_eq!(owner_of(&a, document).await?, destination);
    Ok(())
}

/// Issue 592: a re-derivation and a move of the document of a result it replaces both finish. The move
/// is paused with its locks on both profiles and the document, before it withdraws the result.
#[tokio::test]
async fn review_lock_order_rederivation_and_document_move() -> R {
    let a = app().await?;
    let (source, destination) = (a.family.profile("alex"), a.family.profile("lucia"));
    let actor = a.family.user("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, "alex").await?;
    setup.commit().await?;
    stored_from(&a, source, document).await?;

    let mut moving = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *moving)
        .await?;
    sqlx::query("select id from profile where id = any($1) order by id for share")
        .bind(&[source, destination][..])
        .execute(&mut *moving)
        .await?;
    let mover: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(document)
        .fetch_one(&mut *moving)
        .await?;
    let rederiving = async {
        let mut tx = a.rt.pool.begin().await?;
        let changed = ownhealth_normalize::rederive(&mut tx, Some(source), None).await;
        if changed.is_ok() {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok::<_, anyhow::Error>(changed)
    };
    let moving = async {
        wait_for_review_lock(&a.rt.pool, mover, None).await?;
        let moved = ownhealth_ingest_pdf::assign_document_as_system(
            &mut moving,
            &a.rt.blobs,
            document,
            destination,
            actor,
            None,
        )
        .await;
        if moved.is_ok() {
            moving.commit().await?;
        } else {
            moving.rollback().await?;
        }
        Ok::<_, anyhow::Error>(moved)
    };
    let (changed, moved) = tokio::join!(rederiving, moving);
    let (moved, changed) = (moved?, changed?);
    assert!(
        moved.is_ok() && changed.is_ok(),
        "one of the two failed; the move: {moved:?}; the re-derivation: {changed:?}"
    );
    // the move withdrew the result, so there is nothing left to derive again
    assert_eq!(changed?, 0);
    assert_eq!(live_results(&a, document).await?, 0);
    assert_eq!(owner_of(&a, document).await?, destination);
    Ok(())
}

/// Issue 592, the other order: the move waits for a re-derivation that came first, then withdraws the
/// result it stored as well.
#[tokio::test]
async fn review_lock_order_document_move_waits_for_a_rederivation() -> R {
    let a = app().await?;
    let (source, destination) = (a.family.profile("alex"), a.family.profile("lucia"));
    let actor = a.family.user("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, "alex").await?;
    setup.commit().await?;
    stored_from(&a, source, document).await?;

    let mut rederiving = a.rt.pool.begin().await?;
    let rederiver: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *rederiving)
        .await?;
    // the stored result is replaced, so a re-derivation needs its document
    assert_eq!(
        ownhealth_normalize::rederive(&mut rederiving, Some(source), None).await?,
        1
    );
    let moving = async {
        let mut c = a.conn().await?;
        let moved =
            ownhealth_ingest_pdf::assign_document_as_system(&mut c, &a.rt.blobs, document, destination, actor, None)
                .await;
        Ok::<_, anyhow::Error>(moved)
    };
    let committing = async {
        let waited = wait_for_review_lock(&a.rt.pool, rederiver, None).await;
        rederiving.commit().await?;
        waited
    };
    let (moved, committed) = tokio::join!(moving, committing);
    committed?;
    let moved = moved?;
    assert!(moved.is_ok(), "the move failed: {moved:?}");
    assert_eq!(live_results(&a, document).await?, 0);
    assert_eq!(owner_of(&a, document).await?, destination);
    Ok(())
}

/// A move of a document that only cites a result does not wait for that result, so a correction and a
/// re-derivation that wait for the document's lock get it when the move ends.
async fn cited_document_moves_while_a_result_is_replaced(rederive: bool) -> R {
    let a = app().await?;
    let (source, destination) = (a.family.profile("alex"), a.family.profile("lucia"));
    let actor = a.family.user("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, "alex").await?;
    let pdf = lane_i::glucose_pdf("LN-CITED");
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    let cited = create_document(
        &mut setup,
        &NewDocument::upload(
            a.family.household_id,
            Some(source),
            &sha,
            "application/pdf",
            pdf.len() as i64,
        ),
    )
    .await?
    .id;
    setup.commit().await?;
    let stored = stored_from(&a, source, document).await?;
    let mut c = a.conn().await?;
    let src: String = sqlx::query_scalar("select src_id from observation where id = $1")
        .bind(stored)
        .fetch_one(&mut *c)
        .await?;
    ownhealth_core::dedup::link_observation(&mut c, stored, &src, Some(cited)).await?;
    drop(c);

    let mut moving = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *moving)
        .await?;
    sqlx::query("select id from profile where id = any($1) order by id for share")
        .bind(&[source, destination][..])
        .execute(&mut *moving)
        .await?;
    let mover: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(cited)
        .fetch_one(&mut *moving)
        .await?;
    let replacing = async {
        if rederive {
            let mut tx = a.rt.pool.begin().await?;
            let changed = ownhealth_normalize::rederive(&mut tx, Some(source), None).await?;
            tx.commit().await?;
            assert_eq!(changed, 1);
        } else {
            let body = json!({"name": "Colesterol LDL", "value": "79", "unit": "mg/dL", "date": "2026-09-14",
                              "corrects": stored, "reason": "typo"});
            let (status, body) = a.post("alex", "/profiles/alex/manual-observations", Some(body)).await?;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }
        Ok::<_, anyhow::Error>(())
    };
    let moving = async {
        wait_for_review_lock(&a.rt.pool, mover, None).await?;
        let moved =
            ownhealth_ingest_pdf::assign_document_as_system(&mut moving, &a.rt.blobs, cited, destination, actor, None)
                .await;
        if moved.is_ok() {
            moving.commit().await?;
        } else {
            moving.rollback().await?;
        }
        Ok::<_, anyhow::Error>(moved)
    };
    let (replaced, moved) = tokio::join!(replacing, moving);
    let moved = moved?;
    assert!(moved.is_ok(), "the move failed: {moved:?}");
    replaced?;
    assert_eq!(live_results(&a, document).await?, 1);
    assert_eq!(owner_of(&a, cited).await?, destination);
    Ok(())
}

#[tokio::test]
async fn review_lock_order_correction_and_move_of_a_cited_document() -> R {
    cited_document_moves_while_a_result_is_replaced(false).await
}

#[tokio::test]
async fn review_lock_order_rederivation_and_move_of_a_cited_document() -> R {
    cited_document_moves_while_a_result_is_replaced(true).await
}

/// Issue 592: an alias saved for the household derives several profiles again in one transaction, and
/// waits for a move of a document of one of them before it takes a result of any.
#[tokio::test]
async fn review_lock_order_household_alias_and_document_move() -> R {
    let a = app().await?;
    // profiles are derived in id order: the document is on the second of the two, so a run that locked
    // one profile at a time would hold the first one's result by then
    let mut order = [("alex", a.family.profile("alex")), ("lucia", a.family.profile("lucia"))];
    order.sort_by_key(|(_, id)| *id);
    let [(_, first), (slug, second)] = order;
    let actor = a.family.user("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, slug).await?;
    // sharing an alias needs review access to every profile of the household
    sqlx::query("update profile_grant set role = 'caregiver' where user_id = $1 and profile_id = $2")
        .bind(actor)
        .bind(a.family.profile("sam"))
        .execute(&mut *setup)
        .await?;
    let kept = lane_i::obs(first, "101", json!({}));
    let kept = ownhealth_core::observations::commit_observation(
        &mut setup,
        &kept,
        &ownhealth_core::provenance::SrcRef::New(lane_i::manual_src()),
        ownhealth_core::observations::CommitOptions::new("person"),
    )
    .await?
    .id;
    setup.commit().await?;
    stored_from(&a, second, document).await?;

    let mut moving = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *moving)
        .await?;
    sqlx::query("select id from profile where id = any($1) order by id for share")
        .bind(&[first, second][..])
        .execute(&mut *moving)
        .await?;
    let mover: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(document)
        .fetch_one(&mut *moving)
        .await?;
    let alias = json!({"profile": "alex", "alias": "Synth KDX", "alias_group": "glucose", "lang": "es",
                       "scope": "household"});
    let sharing = a.post("alex", "/aliases", Some(alias));
    let moving = async {
        wait_for_review_lock(&a.rt.pool, mover, None).await?;
        let free: Option<Uuid> = sqlx::query_scalar("select id from observation where id = $1 for update skip locked")
            .bind(kept)
            .fetch_optional(&a.rt.pool)
            .await?;
        let moved =
            ownhealth_ingest_pdf::assign_document_as_system(&mut moving, &a.rt.blobs, document, first, actor, None)
                .await;
        if moved.is_ok() {
            moving.commit().await?;
        } else {
            moving.rollback().await?;
        }
        Ok::<_, anyhow::Error>((moved, free))
    };
    let (shared, moved) = tokio::join!(sharing, moving);
    let ((moved, free), (status, body)) = (moved?, shared?);
    assert!(
        moved.is_ok() && status == StatusCode::OK,
        "one of the two failed; the move: {moved:?}; the alias answered {status}: {body}"
    );
    assert_eq!(
        free,
        Some(kept),
        "the alias held a result while it waited for a document"
    );
    // the move withdrew the second profile's result; the first one's was derived again
    assert_eq!(body["rederived"], 1, "{body}");
    assert_eq!(live_results(&a, document).await?, 0);
    Ok(())
}

/// Issue 592: a re-derivation takes the profile before its results, as a deletion of the profile does.
#[tokio::test]
async fn review_lock_order_rederivation_and_profile_delete() -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, "alex").await?;
    setup.commit().await?;
    stored_from(&a, profile, document).await?;

    let mut deleting = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *deleting)
        .await?;
    let deleter: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(profile)
        .fetch_one(&mut *deleting)
        .await?;
    let rederiving = async {
        let mut tx = a.rt.pool.begin().await?;
        let changed = ownhealth_normalize::rederive(&mut tx, Some(profile), None).await;
        if changed.is_ok() {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok::<_, anyhow::Error>(changed)
    };
    let deleting = async {
        wait_for_review_lock(&a.rt.pool, deleter, None).await?;
        let deleted = ownhealth_auth::household::delete_profile(&mut deleting, profile)
            .await
            .map(|_| ())
            .map_err(|e| format!("{e:?}"));
        if deleted.is_ok() {
            deleting.commit().await?;
        } else {
            deleting.rollback().await?;
        }
        Ok::<_, anyhow::Error>(deleted)
    };
    let (changed, deleted) = tokio::join!(rederiving, deleting);
    let (changed, deleted) = (changed?, deleted?);
    assert!(
        deleted.is_ok() && changed.is_ok(),
        "one of the two failed; the deletion: {deleted:?}; the re-derivation: {changed:?}"
    );
    assert_eq!(changed?, 0);
    assert_eq!(count(&a, "observation", profile).await?, 0);
    Ok(())
}

/// Issue 592: a result stored after a re-derivation locked its documents can name one it does not hold.
/// The run stops and stores nothing, and the next one derives both results.
#[tokio::test]
async fn review_lock_order_rederivation_stops_at_a_result_with_a_new_document() -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut setup = a.rt.pool.begin().await?;
    let queued = create_item(
        &mut setup,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            kind: "candidate_row".into(),
            payload: json!({"archive_pdf": true}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    let kept = lane_i::obs(profile, "101", json!({"day": "2026-08-03"}));
    ownhealth_core::observations::commit_observation(
        &mut setup,
        &kept,
        &ownhealth_core::provenance::SrcRef::New(lane_i::manual_src()),
        ownhealth_core::observations::CommitOptions::new("person"),
    )
    .await?;
    setup.commit().await?;

    // the run waits for a queued archive row, which it takes after its documents
    let mut deciding = a.rt.pool.begin().await?;
    let decider: i32 = sqlx::query_scalar("select pg_backend_pid() from review_item where id = $1 for update")
        .bind(queued)
        .fetch_one(&mut *deciding)
        .await?;
    let rederiving = async {
        let mut tx = a.rt.pool.begin().await?;
        let changed = ownhealth_normalize::rederive(&mut tx, Some(profile), None).await;
        tx.rollback().await?;
        Ok::<_, anyhow::Error>(changed)
    };
    let arriving = async {
        wait_for_review_lock(&a.rt.pool, decider, None).await?;
        let mut tx = a.rt.pool.begin().await?;
        let (document, _) = lab_document(&mut tx, &a, "alex").await?;
        tx.commit().await?;
        stored_from(&a, profile, document).await?;
        sqlx::query("update review_item set status = 'rejected' where id = $1")
            .bind(queued)
            .execute(&mut *deciding)
            .await?;
        deciding.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (changed, arrived) = tokio::join!(rederiving, arriving);
    arrived?;
    let changed = changed?;
    assert!(
        matches!(&changed, Err(ownhealth_core::Error::Lifecycle(why)) if why.contains("new results arrived")),
        "{changed:?}"
    );
    let mut tx = a.rt.pool.begin().await?;
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(profile), None).await?, 2);
    tx.commit().await?;
    Ok(())
}

/// Issue 592: a run over every profile locks those with results. A result typed later for another profile
/// stops it as well: storing the replacement would wait for a deletion of that profile.
#[tokio::test]
async fn review_lock_order_rederivation_of_every_profile_stops_at_a_new_profile() -> R {
    let a = app().await?;
    let (alex, lucia) = (a.family.profile("alex"), a.family.profile("lucia"));
    let mut setup = a.rt.pool.begin().await?;
    let queued = create_item(
        &mut setup,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(alex),
            kind: "candidate_row".into(),
            payload: json!({"archive_pdf": true}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    setup.commit().await?;

    let mut deciding = a.rt.pool.begin().await?;
    let decider: i32 = sqlx::query_scalar("select pg_backend_pid() from review_item where id = $1 for update")
        .bind(queued)
        .fetch_one(&mut *deciding)
        .await?;
    let rederiving = async {
        let mut tx = a.rt.pool.begin().await?;
        let changed = ownhealth_normalize::rederive(&mut tx, None, None).await;
        tx.rollback().await?;
        Ok::<_, anyhow::Error>(changed)
    };
    let typing = async {
        wait_for_review_lock(&a.rt.pool, decider, None).await?;
        let mut tx = a.rt.pool.begin().await?;
        ownhealth_core::observations::commit_observation(
            &mut tx,
            &lane_i::obs(lucia, "101", json!({})),
            &ownhealth_core::provenance::SrcRef::New(lane_i::manual_src()),
            ownhealth_core::observations::CommitOptions::new("person"),
        )
        .await?;
        tx.commit().await?;
        sqlx::query("update review_item set status = 'rejected' where id = $1")
            .bind(queued)
            .execute(&mut *deciding)
            .await?;
        deciding.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (changed, typed) = tokio::join!(rederiving, typing);
    typed?;
    let changed = changed?;
    assert!(
        matches!(&changed, Err(ownhealth_core::Error::Lifecycle(why)) if why.contains("new results arrived")),
        "{changed:?}"
    );
    Ok(())
}

async fn delete_profile_during_review_change(action: &str, imaging: bool, direct: bool) -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut setup = a.rt.pool.begin().await?;
    let mut review = ReviewItemIn {
        household_id: Some(a.family.household_id),
        profile_id: Some(profile),
        payload: json!({}),
        ..ReviewItemIn::default()
    };
    let (dependent_lock, dependent) = if imaging {
        let upload: Uuid = sqlx::query_scalar(
            "insert into imaging_import (profile_id, zip_blob, size_bytes, files)
             values ($1, decode(repeat('18', 32), 'hex'), 1, 1) returning id",
        )
        .bind(profile)
        .fetch_one(&mut *setup)
        .await?;
        review.kind = ownhealth_imaging::import::REVIEW_KIND.into();
        review.ref_table = Some("imaging_import".into());
        review.ref_id = Some(upload);
        ("select id from imaging_import where id = $1 for update", upload)
    } else {
        let (document, _) = lab_document(&mut setup, &a, "alex").await?;
        let run: Uuid = sqlx::query_scalar(
            "insert into extraction_run (document_id, extractor, extractor_version, config_hash)
             values ($1, 'rules', 'test', decode('18', 'hex')) returning id",
        )
        .bind(document)
        .fetch_one(&mut *setup)
        .await?;
        let candidate: Uuid = sqlx::query_scalar(
            "insert into candidate_row (extraction_run_id, page_no, bbox, cells, row_conf, state)
             values ($1, 1, array[70,120,105,134]::real[], '{}', 0.5, $2) returning id",
        )
        .bind(run)
        .bind(if action == "reopen" { "rejected" } else { "in_review" })
        .fetch_one(&mut *setup)
        .await?;
        review.kind = "candidate_row".into();
        review.document_id = Some(document);
        review.candidate_row_id = Some(candidate);
        ("select id from candidate_row where id = $1 for update", candidate)
    };
    let item = create_item(&mut setup, &review).await?;
    if action == "reopen" {
        sqlx::query("update review_item set status = 'rejected' where id = $1")
            .bind(item)
            .execute(&mut *setup)
            .await?;
    }
    setup.commit().await?;

    let mut deleting = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *deleting)
        .await?;
    // Pause deletion after it has the profile and its candidate or upload, before it deletes the item.
    let deleter: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(profile)
        .fetch_one(&mut *deleting)
        .await?;
    sqlx::query(dependent_lock)
        .bind(dependent)
        .execute(&mut *deleting)
        .await?;
    let uri = format!("/review/{item}/{action}");
    let changing = async {
        if direct {
            let mut conn = a.conn().await?;
            let result = ownhealth_core::review::reject(&mut conn, item, a.family.user("alex"), "wrong person").await;
            assert!(
                matches!(&result, Err(ownhealth_core::Error::Review(message)) if message.contains("not found")),
                "core reject after deletion: {result:?}"
            );
        } else {
            let (status, body) = a
                .post(
                    "alex",
                    &uri,
                    (action == "reject").then(|| json!({"reason": "wrong person"})),
                )
                .await?;
            assert_eq!(status, StatusCode::NOT_FOUND, "{action}: {body}");
        }
        Ok::<_, anyhow::Error>(())
    };
    let deleting = async {
        wait_for_review_lock(&a.rt.pool, deleter, None).await?;
        ownhealth_auth::household::delete_profile(&mut deleting, profile)
            .await
            .map_err(|e| anyhow::anyhow!("profile deletion failed during {action}: {e:?}"))?;
        deleting.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (changed, deleted) = tokio::join!(changing, deleting);
    deleted?;
    changed?;
    assert_eq!(count(&a, "review_item", profile).await?, 0);
    Ok(())
}

#[tokio::test]
async fn review_lock_order_reject_candidate_and_profile_delete() -> R {
    delete_profile_during_review_change("reject", false, false).await
}

#[tokio::test]
async fn review_lock_order_reopen_candidate_and_profile_delete() -> R {
    delete_profile_during_review_change("reopen", false, false).await
}

#[tokio::test]
async fn review_lock_order_dismiss_imaging_and_profile_delete() -> R {
    delete_profile_during_review_change("dismiss", true, false).await
}

#[tokio::test]
async fn review_lock_order_reject_imaging_and_profile_delete() -> R {
    delete_profile_during_review_change("reject", true, false).await
}

#[tokio::test]
async fn review_lock_order_core_reject_and_profile_delete() -> R {
    delete_profile_during_review_change("reject", false, true).await
}

#[tokio::test]
async fn review_lock_order_agent_accept_retries_with_the_refreshed_document() -> R {
    ownhealth_mcp::register();
    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (original, _) = lab_document(&mut setup, &a, "alex").await?;
    let pdf = lane_i::glucose_pdf("LN-REFRESH");
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    let refreshed = create_document(
        &mut setup,
        &NewDocument::upload(
            a.family.household_id,
            Some(profile),
            &sha,
            "application/pdf",
            pdf.len() as i64,
        ),
    )
    .await?
    .id;
    let proposal = create_item(
        &mut setup,
        &ReviewItemIn {
            kind: "agent_proposal".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            document_id: Some(original),
            payload: grounded_proposal(profile, original),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    setup.commit().await?;

    let mut old = a.rt.pool.begin().await?;
    let old_holder: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(original)
        .fetch_one(&mut *old)
        .await?;
    let uri = format!("/review/{proposal}/accept");
    let approving = a.post("alex", &uri, Some(json!({})));
    let refreshing = async {
        wait_for_review_lock(&a.rt.pool, old_holder, None).await?;
        let mut refresh = a.rt.pool.begin().await?;
        sqlx::query("set local lock_timeout = '2s'")
            .execute(&mut *refresh)
            .await?;
        sqlx::query("update review_item set document_id = $2, payload = $3 where id = $1")
            .bind(proposal)
            .bind(refreshed)
            .bind(grounded_proposal(profile, refreshed))
            .execute(&mut *refresh)
            .await?;
        refresh.commit().await?;

        let mut hold = a.rt.pool.begin().await?;
        let new_holder: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
            .bind(refreshed)
            .fetch_one(&mut *hold)
            .await?;
        old.commit().await?;
        wait_for_review_lock(&a.rt.pool, new_holder, None).await?;
        // Acceptance must release the proposal lock from its first attempt before locking the new document.
        sqlx::query("select 1 from review_item where id = $1 for update nowait")
            .bind(proposal)
            .execute(&mut *hold)
            .await?;
        hold.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (approved, refreshed_proposal) = tokio::join!(approving, refreshing);
    refreshed_proposal?;
    let (status, body) = approved?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result = Uuid::parse_str(body["result_ids"][0].as_str().expect("accepted observation id"))?;
    let evidence: Uuid =
        sqlx::query_scalar("select s.document_id from src s join observation o on o.src_id = s.id where o.id = $1")
            .bind(result)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(evidence, refreshed);
    Ok(())
}

async fn accept_while_document_changes(kind: &str, retract: bool) -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};

    ownhealth_ingest_pdf::register();
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let profile = a.family.profile("alex");
    let destination = a.family.profile("lucia");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, "alex").await?;
    let observation = lane_i::obs(profile, "97", json!({"document_id": document}));
    let src = json!({"kind": "document_region", "profile_id": profile, "document_id": document,
                     "page_no": 1, "bbox": [70.0, 120.0, 105.0, 134.0]});
    let payload = match kind {
        "amended_report" => {
            let old = commit_observation(
                &mut setup,
                &lane_i::obs(profile, "95", json!({})),
                &SrcRef::New(SrcIn::manual(None)),
                CommitOptions::new("person"),
            )
            .await?;
            json!({"observation": observation, "src": src, "old_observation_id": old.id})
        }
        "fhir_unmapped" => json!({
            "projection": "record",
            "record_kind": "condition",
            "record": {"profile_id": profile, "text": "Synthetic condition"},
            "src": {"kind": "fhir_import", "profile_id": profile, "document_id": document,
                    "import_ref": "bundle#1"},
        }),
        _ => json!({"observation": observation, "src": src}),
    };
    let proposal = create_item(
        &mut setup,
        &ReviewItemIn {
            kind: kind.into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            document_id: Some(document),
            payload,
            ..ReviewItemIn::default()
        },
    )
    .await?;
    setup.commit().await?;

    let mut writer = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *writer)
        .await?;
    sqlx::query("select id from profile where id = any($1) order by id for share")
        .bind(&[profile, destination][..])
        .execute(&mut *writer)
        .await?;
    let blocker: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(document)
        .fetch_one(&mut *writer)
        .await?;
    let uri = format!("/review/{proposal}/accept");
    let approving = a.post("alex", &uri, Some(json!({})));
    let writing = async {
        wait_for_review_lock(&a.rt.pool, blocker, None).await?;
        if retract {
            let principal = ownhealth_core::access::Principal::session(a.family.user("alex"), a.family.household_id);
            ownhealth_api::routes::documents::retract_document(&mut writer, &principal, document, "Wrong file")
                .await
                .map_err(|e| anyhow::anyhow!("document retraction failed: {e:?}"))?;
        } else {
            ownhealth_ingest_pdf::assign_document_as_system(
                &mut writer,
                &a.rt.blobs,
                document,
                destination,
                a.family.user("alex"),
                None,
            )
            .await
            .map_err(|e| anyhow::anyhow!("document move failed: {e:?}"))?;
        }
        writer.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (approved, written) = tokio::join!(approving, writing);
    written?;
    let (status, body) = approved?;
    assert_eq!(status, StatusCode::CONFLICT, "{kind}: {body}");
    assert_eq!(status_of(&a, proposal).await?, "dismissed");
    assert_eq!(
        count(&a, "observation", profile).await?,
        i64::from(kind == "amended_report")
    );
    assert_eq!(count(&a, "condition", profile).await?, 0);
    Ok(())
}

#[tokio::test]
async fn review_lock_order_candidate_accept_and_document_move() -> R {
    accept_while_document_changes("candidate_row", false).await
}

#[tokio::test]
async fn review_lock_order_candidate_accept_and_document_retract() -> R {
    accept_while_document_changes("candidate_row", true).await
}

#[tokio::test]
async fn review_lock_order_amended_accept_and_document_move() -> R {
    accept_while_document_changes("amended_report", false).await
}

#[tokio::test]
async fn review_lock_order_fhir_accept_and_document_move() -> R {
    accept_while_document_changes("fhir_unmapped", false).await
}

/// Issue 592: two editions of one report. The stored result of the first one is what the amended report
/// replaces; a `corrected` one was corrected by hand before, so it also cites the document it came from.
/// Returns (the first document, the stored result, the amended item).
async fn amended_edition(a: &App, corrected: bool) -> anyhow::Result<(Uuid, Uuid, Uuid)> {
    let profile = a.family.profile("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (first, _) = lab_document(&mut setup, a, "alex").await?;
    let second = second_document(&mut setup, a, "LN-AMENDED").await?;
    setup.commit().await?;
    let mut stored = stored_from(a, profile, first).await?;
    if corrected {
        let body = json!({"name": "Colesterol LDL", "value": "79", "unit": "mg/dL", "date": "2026-09-14",
                          "corrects": stored, "reason": "typo"});
        let (status, body) = a.post("alex", "/profiles/alex/manual-observations", Some(body)).await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        stored = sqlx::query_scalar("select id from observation where supersedes = $1")
            .bind(stored)
            .fetch_one(&a.rt.pool)
            .await?;
        let own: bool = sqlx::query_scalar(
            "select exists (select 1 from observation_link where observation_id = $1 and document_id = $2)",
        )
        .bind(stored)
        .bind(first)
        .fetch_one(&a.rt.pool)
        .await?;
        assert!(own, "a hand correction cites the document of the result it corrects");
    }
    let item = amended_item_of(a, second, stored).await?;
    Ok((first, stored, item))
}

/// One more PDF of alex.
async fn second_document(conn: &mut sqlx::PgConnection, a: &App, report: &str) -> anyhow::Result<Uuid> {
    let pdf = lane_i::glucose_pdf(report);
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    let new = NewDocument::upload(
        a.family.household_id,
        Some(a.family.profile("alex")),
        &sha,
        "application/pdf",
        pdf.len() as i64,
    );
    Ok(create_document(conn, &new).await?.id)
}

/// The item of an amended report in `document` that replaces `stored`.
async fn amended_item_of(a: &App, document: Uuid, stored: Uuid) -> anyhow::Result<Uuid> {
    let profile = a.family.profile("alex");
    let payload = json!({
        "observation": lane_i::obs(profile, "95", json!({"document_id": document})),
        "src": {"kind": "document_region", "profile_id": profile, "document_id": document,
                "page_no": 1, "bbox": [70.0, 120.0, 105.0, 134.0]},
        "old_observation_id": stored,
    });
    let mut c = a.conn().await?;
    // the import files the row of the page with its item, and an accept locks that row before the item
    let run: Uuid = sqlx::query_scalar(
        "insert into extraction_run (document_id, extractor, extractor_version, config_hash, status)
         values ($1, 'rules', 'test', decode('18', 'hex'), 'done') returning id",
    )
    .bind(document)
    .fetch_one(&mut *c)
    .await?;
    let row: Uuid = sqlx::query_scalar(
        "insert into candidate_row (extraction_run_id, page_no, bbox, cells, row_conf, state)
         values ($1, 1, array[70, 120, 105, 134]::real[], '{}'::jsonb, 0.9, 'in_review') returning id",
    )
    .bind(run)
    .fetch_one(&mut *c)
    .await?;
    let new = ReviewItemIn {
        kind: "amended_report".into(),
        household_id: Some(a.family.household_id),
        profile_id: Some(profile),
        document_id: Some(document),
        candidate_row_id: Some(row),
        payload,
        ..ReviewItemIn::default()
    };
    Ok(create_item(&mut c, &new).await?)
}

/// What came of an accept that met a change of `document` halfway.
struct Met {
    /// The accept's answer.
    accepted: (StatusCode, Value),
    /// The move's or the retraction's.
    changed: Result<(), String>,
    /// Whether the old result was free while the accept waited for the change.
    old_was_free: bool,
}

/// A move to lucia (or a retraction) of `document` takes its locks, then `item` is accepted, and once the
/// accept waits for those locks the change goes on: it withdraws the document's results.
async fn accept_meets_document_change(
    a: &App,
    item: Uuid,
    old: Uuid,
    document: Uuid,
    retract: bool,
) -> anyhow::Result<Met> {
    let (destination, actor) = (a.family.profile("lucia"), a.family.user("alex"));
    let mut changing = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *changing)
        .await?;
    let to = (!retract).then_some(destination);
    ownhealth_core::review_locks::lock_document_for_change(&mut changing, document, to).await?;
    let changer: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *changing)
        .await?;
    let uri = format!("/review/{item}/accept");
    let accepting = a.post("alex", &uri, Some(json!({})));
    let changing = async {
        wait_for_review_lock(&a.rt.pool, changer, None).await?;
        let mut probe = a.rt.pool.begin().await?;
        let free = sqlx::query("select 1 from observation where id = $1 for update nowait")
            .bind(old)
            .execute(&mut *probe)
            .await
            .is_ok();
        probe.rollback().await?;
        let changed = if retract {
            let principal = ownhealth_core::access::Principal::session(actor, a.family.household_id);
            ownhealth_api::routes::documents::retract_document(&mut changing, &principal, document, "Wrong file")
                .await
                .map(|_| ())
                .map_err(|e| format!("{e:?}"))
        } else {
            ownhealth_ingest_pdf::assign_document_as_system(
                &mut changing,
                &a.rt.blobs,
                document,
                destination,
                actor,
                None,
            )
            .await
            .map(|_| ())
            .map_err(|e| format!("{e:?}"))
        };
        if changed.is_ok() {
            changing.commit().await?;
        } else {
            changing.rollback().await?;
        }
        Ok::<_, anyhow::Error>((changed, free))
    };
    let (accepted, changed) = tokio::join!(accepting, changing);
    let (changed, old_was_free) = changed?;
    Ok(Met {
        accepted: accepted?,
        changed,
        old_was_free,
    })
}

/// Issue 592: a hand-corrected result cites its own document, so an amended report that replaces it needs
/// that document while a move or a retraction of the document withdraws the result. Both finish.
async fn amended_accept_meets_a_change_of_the_replaced_document(retract: bool) -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let (document, old, item) = amended_edition(&a, true).await?;
    let met = accept_meets_document_change(&a, item, old, document, retract).await?;
    let (status, body) = &met.accepted;
    assert!(
        met.changed.is_ok(),
        "the change failed: {:?}; the accept answered {status}: {body}",
        met.changed
    );
    assert!(
        met.old_was_free,
        "the accept held the result while it waited for its document"
    );
    // the change withdrew the result, so there is nothing left to replace
    assert_eq!(*status, StatusCode::CONFLICT, "{body}");
    assert_eq!(status_of(&a, item).await?, "open");
    assert_eq!(live_results(&a, document).await?, 0);
    Ok(())
}

#[tokio::test]
async fn i592_amended_accept_and_move_of_the_replaced_document() -> R {
    amended_accept_meets_a_change_of_the_replaced_document(false).await
}

#[tokio::test]
async fn i592_amended_accept_and_retraction_of_the_replaced_document() -> R {
    amended_accept_meets_a_change_of_the_replaced_document(true).await
}

/// Issue 592: a document that only cites the replaced result withdraws nothing of it, so the accept waits
/// for its move and then stores the amended value with the citation.
#[tokio::test]
async fn i592_amended_accept_and_move_of_a_cited_document() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let (_, old, item) = amended_edition(&a, false).await?;
    let mut c = a.conn().await?;
    let cited = second_document(&mut c, &a, "LN-CITED").await?;
    let src: String = sqlx::query_scalar("select src_id from observation where id = $1")
        .bind(old)
        .fetch_one(&mut *c)
        .await?;
    ownhealth_core::dedup::link_observation(&mut c, old, &src, Some(cited)).await?;
    drop(c);
    let met = accept_meets_document_change(&a, item, old, cited, false).await?;
    let (status, body) = &met.accepted;
    assert!(met.changed.is_ok(), "the move failed: {:?}", met.changed);
    assert!(
        met.old_was_free,
        "the accept held the result while it waited for a document that cites it"
    );
    assert_eq!(*status, StatusCode::OK, "{body}");
    assert_eq!(owner_of(&a, cited).await?, a.family.profile("lucia"));
    let carried: i64 = sqlx::query_scalar(
        "select count(*) from observation_link l join observation o on o.id = l.observation_id
         where o.supersedes = $1 and l.document_id = $2",
    )
    .bind(old)
    .bind(cited)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(carried, 1);
    Ok(())
}

/// Issue 592: the accept route locks its decision, and the accept locks it again. A document linked to the
/// result between the two was not locked with the others, and the accept holds the page row and the item by
/// then: it must not wait for a move of that document, which may wait for the result. It answers busy, and
/// the same request succeeds once the move is done.
#[tokio::test]
async fn i592_a_document_linked_between_the_locks_of_an_accept_is_not_waited_for() -> R {
    use ownhealth_core::review_locks::{Decision, lock_document_for_change, lock_review_item};
    ownhealth_ingest_pdf::register();
    for received in [false, true] {
        let a = app().await?;
        let (old, item) = if received {
            let (_, old, item) = changed_export(&a, Format::Ccda, false).await?;
            (old, item)
        } else {
            let (_, old, item) = amended_edition(&a, false).await?;
            (old, item)
        };
        let (destination, actor) = (a.family.profile("lucia"), a.family.user("alex"));
        let mut accepting = a.rt.pool.begin().await?;
        sqlx::query("set local lock_timeout = '3s'")
            .execute(&mut *accepting)
            .await?;
        let hint = ownhealth_core::review::get_item(&mut accepting, item)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no item"))?;
        let locked = lock_review_item(&mut accepting, hint, Decision::Accept(None)).await?;
        assert!(locked.is_some());

        let mut c = a.conn().await?;
        let cited = second_document(&mut c, &a, "LN-LINKED-LATE").await?;
        let src = ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(None));
        let src = ownhealth_core::provenance::ensure_src(&mut c, &src, Some(a.family.profile("alex"))).await?;
        ownhealth_core::dedup::link_observation(&mut c, old, &src, Some(cited)).await?;
        drop(c);
        let mut moving = a.rt.pool.begin().await?;
        lock_document_for_change(&mut moving, cited, Some(destination)).await?;

        let refused = ownhealth_core::review::accept(&mut accepting, item, actor, None).await;
        accepting.rollback().await?;
        let Err(ownhealth_core::Error::Db(sqlx::Error::Database(error))) = &refused else {
            anyhow::bail!("received {received}: {refused:?}");
        };
        // a wait that ran into the time limit has the same code and another message
        assert_eq!(error.code().as_deref(), Some("55P03"), "received {received}: {error:?}");
        assert!(
            error.message().contains("could not obtain lock"),
            "received {received}: the accept waited for the document: {error:?}"
        );
        ownhealth_ingest_pdf::assign_document_as_system(&mut moving, &a.rt.blobs, cited, destination, actor, None)
            .await?;
        moving.commit().await?;

        assert_eq!(status_of(&a, item).await?, "open", "received {received}");
        let (status, body) = a
            .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
            .await?;
        assert_eq!(status, StatusCode::OK, "received {received}: {body}");
        let carried: i64 = sqlx::query_scalar(
            "select count(*) from observation_link l join observation o on o.id = l.observation_id
             where o.supersedes = $1 and l.document_id = $2",
        )
        .bind(old)
        .bind(cited)
        .fetch_one(&a.rt.pool)
        .await?;
        assert_eq!(carried, 1, "received {received}");
    }
    Ok(())
}

/// `item` is accepted first, and a move of `document` starts before the accept commits. Returns the move's
/// answer: it must wait at the accept's locks and then find the replaced result gone.
async fn move_after_accept(a: &App, item: Uuid, document: Uuid) -> anyhow::Result<Result<(), String>> {
    let (destination, actor) = (a.family.profile("lucia"), a.family.user("alex"));
    let mut accepting = a.rt.pool.begin().await?;
    let accepter: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *accepting)
        .await?;
    let stored = ownhealth_core::review::accept(&mut accepting, item, actor, None).await?;
    assert_eq!(stored.len(), 1);
    let moving = async {
        let mut c = a.conn().await?;
        let moved =
            ownhealth_ingest_pdf::assign_document_as_system(&mut c, &a.rt.blobs, document, destination, actor, None)
                .await;
        Ok::<_, anyhow::Error>(moved.map(|_| ()).map_err(|e| format!("{e:?}")))
    };
    let committing = async {
        let waited = wait_for_review_lock(&a.rt.pool, accepter, None).await;
        accepting.commit().await?;
        waited
    };
    let (moved, committed) = tokio::join!(moving, committing);
    committed?;
    moved
}

/// Issue 592, the other order: the replaced document's move waits for the accept that came first, and does
/// not fail on the result the accept replaced.
#[tokio::test]
async fn i592_move_of_the_replaced_document_waits_for_an_amended_accept() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let (document, _, item) = amended_edition(&a, false).await?;
    let moved = move_after_accept(&a, item, document).await?;
    assert!(moved.is_ok(), "the move failed: {moved:?}");
    assert_eq!(status_of(&a, item).await?, "accepted");
    assert_eq!(live_results(&a, document).await?, 0);
    assert_eq!(count(&a, "observation", a.family.profile("alex")).await?, 2);
    assert_eq!(owner_of(&a, document).await?, a.family.profile("lucia"));
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Format {
    Fhir,
    Ccda,
}

/// Alex's glucose in a C-CDA file: the ids of the patient and of the result are the source's own, so a
/// changed value in a later file is a new version of the same result.
fn glucose_ccda(value: f64) -> String {
    format!(
        r#"<ClinicalDocument xmlns="urn:hl7-org:v3" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
          <recordTarget><patientRole><id root="1.2.3.4" extension="synthetic-alex"/>
            <patient><name><given>Alex</given><family>Rivera</family></name>
            <birthTime value="19790514"/></patient></patientRole></recordTarget>
          <component><structuredBody>
            <component><section><templateId root="2.16.840.1.113883.10.20.22.2.3.1"/><title>Results</title>
              <entry><organizer classCode="BATTERY" moodCode="EVN"><id root="1.2.3" extension="lab"/>
                <statusCode code="completed"/>
                <component><observation classCode="OBS" moodCode="EVN">
                  <id root="1.2.3" extension="synthetic-glucose"/>
                  <code code="2345-7" codeSystem="2.16.840.1.113883.6.1"/>
                  <statusCode code="completed"/><effectiveTime value="20260512090000+0200"/>
                  <value xsi:type="PQ" value="{value}" unit="mg/dL"/>
                </observation></component>
              </organizer></entry>
            </section></component>
          </structuredBody></component></ClinicalDocument>"#
    )
}

/// Alex's glucose in one export of a source: the same resource id each time, so a changed value is a
/// new version of the same result.
async fn glucose_export(a: &App, format: Format, export: &str, value: f64, reviewed: bool) -> anyhow::Result<Uuid> {
    ownhealth_ingest_structured::register();
    let profile = a.family.profile("alex");
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "id": export, "entry": [
        {"resource": {"resourceType": "Patient", "id": "synthetic-alex", "gender": "male",
                      "name": [{"family": "Rivera", "given": ["Alex"]}], "birthDate": "1979-05-14"}},
        {"resource": {"resourceType": "Observation", "id": "synthetic-glucose", "status": "final",
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                      "code": "laboratory"}]}],
            "subject": {"reference": "Patient/synthetic-alex"},
            "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
            "effectiveDateTime": "2026-05-12T09:00:00+02:00",
            "valueQuantity": {"value": value, "unit": "mg/dL", "code": "mg/dL",
                              "system": "http://unitsofmeasure.org"}}}
    ]});
    let (bytes, mime) = match format {
        Format::Fhir => (serde_json::to_vec(&bundle)?, "application/fhir+json"),
        Format::Ccda => (
            glucose_ccda(value).into_bytes(),
            ownhealth_ingest_structured::ccda::MIME,
        ),
    };
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile), &bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_core::family::shared::lock_history(&mut tx, a.family.household_id).await?;
    let new = NewDocument::upload(a.family.household_id, Some(profile), &sha, mime, bytes.len() as i64);
    let document = create_document(&mut tx, &new).await?.id;
    if reviewed {
        ownhealth_core::documents::mark_reviewed_ingest(&mut tx, document).await?;
    }
    match format {
        Format::Fhir => ownhealth_ingest_structured::fhir::import_fhir(&mut tx, &a.rt.blobs, document).await?,
        Format::Ccda => ownhealth_ingest_structured::ccda::import_ccda(&mut tx, &a.rt.blobs, document).await?,
    };
    tx.commit().await?;
    Ok(document)
}

/// Two exports of one source with a changed glucose. Returns (the first document, its stored result, the
/// held item of the second one). A `reviewed` export finds the old result at the accept only; another one
/// names it in the item. The old result cites its own document as well, the worst case for the locks.
async fn changed_export(a: &App, format: Format, reviewed: bool) -> anyhow::Result<(Uuid, Uuid, Uuid)> {
    let first = glucose_export(a, format, "synthetic-first", 95.0, false).await?;
    let second = glucose_export(a, format, "synthetic-second", 97.0, reviewed).await?;
    let mut c = a.conn().await?;
    let (old, src): (Uuid, String) =
        sqlx::query_as("select id, src_id from observation where profile_id = $1 and status = 'current'")
            .bind(a.family.profile("alex"))
            .fetch_one(&mut *c)
            .await?;
    ownhealth_core::dedup::link_observation(&mut c, old, &src, Some(first)).await?;
    let (item, named): (Uuid, Option<String>) = sqlx::query_as(
        "select id, payload->>'supersedes' from review_item
         where document_id = $1 and kind = 'candidate_row' and status = 'open'",
    )
    .bind(second)
    .fetch_one(&mut *c)
    .await?;
    assert_eq!(named, (!reviewed).then(|| old.to_string()));
    Ok((first, old, item))
}

/// Issue 592: an accept that replaces a result of a received file, while that file moves or is retracted.
/// A FHIR file's move writes its owner's profile, which an accept holds in share mode from its first lock
/// on, so the accept waits there. A C-CDA file's move holds the profile in share mode too: only the lock on
/// the file itself, before the result, keeps the two from waiting for each other.
async fn accept_meets_a_change_of_the_replaced_file(format: Format, reviewed: bool, retract: bool) -> R {
    let a = app().await?;
    let (document, old, item) = changed_export(&a, format, reviewed).await?;
    let met = accept_meets_document_change(&a, item, old, document, retract).await?;
    let (status, body) = &met.accepted;
    assert!(
        met.changed.is_ok(),
        "the change failed: {:?}; the accept answered {status}: {body}",
        met.changed
    );
    assert!(
        met.old_was_free,
        "the accept held the result while it waited for its file"
    );
    // the accepted one comes after the version its item names, which is withdrawn now; an item of a reviewed file names
    // none, and then finds none on file
    assert_eq!(*status, StatusCode::OK, "{body}");
    let live: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "select printed_value, supersedes from observation where profile_id = $1 and status = 'current'",
    )
    .bind(a.family.profile("alex"))
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!(live[0].1, (!reviewed).then_some(old));
    Ok(())
}

#[tokio::test]
async fn i592_fhir_accept_and_move_of_the_replaced_file() -> R {
    accept_meets_a_change_of_the_replaced_file(Format::Fhir, false, false).await
}

#[tokio::test]
async fn i592_fhir_accept_and_retraction_of_the_replaced_file() -> R {
    accept_meets_a_change_of_the_replaced_file(Format::Fhir, false, true).await
}

#[tokio::test]
async fn i592_reviewed_fhir_accept_and_move_of_the_replaced_file() -> R {
    accept_meets_a_change_of_the_replaced_file(Format::Fhir, true, false).await
}

#[tokio::test]
async fn i592_ccda_accept_and_move_of_the_replaced_file() -> R {
    accept_meets_a_change_of_the_replaced_file(Format::Ccda, false, false).await
}

#[tokio::test]
async fn i592_ccda_accept_and_retraction_of_the_replaced_file() -> R {
    accept_meets_a_change_of_the_replaced_file(Format::Ccda, false, true).await
}

/// The item of a reviewed file does not name the result it replaces: the route reads which it may be.
#[tokio::test]
async fn i592_reviewed_ccda_accept_and_move_of_the_replaced_file() -> R {
    accept_meets_a_change_of_the_replaced_file(Format::Ccda, true, false).await
}

/// Issue 592, the other order: the file's move waits for the accept that came first.
#[tokio::test]
async fn i592_move_of_the_replaced_file_waits_for_the_accept() -> R {
    for (format, reviewed) in [
        (Format::Fhir, false),
        (Format::Fhir, true),
        (Format::Ccda, false),
        (Format::Ccda, true),
    ] {
        let a = app().await?;
        let (document, _, item) = changed_export(&a, format, reviewed).await?;
        let moved = move_after_accept(&a, item, document).await?;
        assert!(
            moved.is_ok(),
            "{format:?}, reviewed {reviewed}: the move failed: {moved:?}"
        );
        assert_eq!(status_of(&a, item).await?, "accepted");
        assert_eq!(owner_of(&a, document).await?, a.family.profile("lucia"));
    }
    Ok(())
}

/// Issue 592: a PDF that only cites a FHIR result moves while the result is replaced. Its move holds the
/// profile in share mode as the accept does, and waits for no result of another file.
#[tokio::test]
async fn i592_fhir_accept_and_move_of_a_cited_document() -> R {
    use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};
    for reviewed in [false, true] {
        let a = app().await?;
        let (_, old, item) = changed_export(&a, Format::Fhir, reviewed).await?;
        let mut c = a.conn().await?;
        let cited = second_document(&mut c, &a, "LN-CITED").await?;
        // a source of its own: the result's own source already cites its file
        let src = SrcRef::New(SrcIn::manual(None));
        let src = ensure_src(&mut c, &src, Some(a.family.profile("alex"))).await?;
        ownhealth_core::dedup::link_observation(&mut c, old, &src, Some(cited)).await?;
        drop(c);
        let met = accept_meets_document_change(&a, item, old, cited, false).await?;
        assert!(met.changed.is_ok(), "the move failed: {:?}", met.changed);
        let (status, body) = &met.accepted;
        assert_eq!(*status, StatusCode::OK, "reviewed {reviewed}: {body}");
        assert_eq!(owner_of(&a, cited).await?, a.family.profile("lucia"));
        let carried: i64 = sqlx::query_scalar(
            "select count(*) from observation_link l join observation o on o.id = l.observation_id
             where o.supersedes = $1 and l.document_id = $2",
        )
        .bind(old)
        .bind(cited)
        .fetch_one(&a.rt.pool)
        .await?;
        assert_eq!(carried, 1, "reviewed {reviewed}");
    }
    Ok(())
}

#[tokio::test]
async fn review_lock_order_plain_pdf_retract_and_profile_delete() -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut tx, &a, "alex").await?;
    let item = create_item(
        &mut tx,
        &ReviewItemIn {
            kind: "candidate_row".into(),
            profile_id: Some(profile),
            document_id: Some(document),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    tx.commit().await?;
    let mut deleting = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *deleting)
        .await?;
    let deleter: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(profile)
        .fetch_one(&mut *deleting)
        .await?;
    sqlx::query("select id from review_item where id = $1 for update")
        .bind(item)
        .execute(&mut *deleting)
        .await?;
    let uri = format!("/documents/{document}/retract");
    let retracting = a.post("alex", &uri, Some(json!({"reason": "Wrong file"})));
    let deleting = async {
        wait_for_review_lock(&a.rt.pool, deleter, None).await?;
        ownhealth_auth::household::delete_profile(&mut deleting, profile).await?;
        deleting.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (retracted, deleted) = tokio::join!(retracting, deleting);
    deleted?;
    let (status, body) = retracted?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(count(&a, "review_item", profile).await?, 0);
    Ok(())
}

#[tokio::test]
async fn review_lock_order_imaging_remove_and_profile_delete() -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    let upload: Uuid = sqlx::query_scalar(
        "insert into imaging_import (profile_id, zip_blob, size_bytes, files)
         values ($1, decode(repeat('18', 32), 'hex'), 1, 1) returning id",
    )
    .bind(profile)
    .fetch_one(&mut *tx)
    .await?;
    create_item(
        &mut tx,
        &ReviewItemIn {
            kind: ownhealth_imaging::import::REVIEW_KIND.into(),
            profile_id: Some(profile),
            ref_table: Some("imaging_import".into()),
            ref_id: Some(upload),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    tx.commit().await?;
    let mut deleting = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *deleting)
        .await?;
    let deleter: i32 = sqlx::query_scalar("select pg_backend_pid() from profile where id = $1 for update")
        .bind(profile)
        .fetch_one(&mut *deleting)
        .await?;
    sqlx::query("select id from imaging_import where id = $1 for update")
        .bind(upload)
        .execute(&mut *deleting)
        .await?;
    let uri = format!("/imaging/imports/{upload}");
    let req = http::Request::delete(uri)
        .header("cookie", a.cookie("alex").await?)
        .body(axum::body::Body::empty())?;
    let deleting = async {
        wait_for_review_lock(&a.rt.pool, deleter, None).await?;
        ownhealth_auth::household::delete_profile(&mut deleting, profile).await?;
        deleting.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (removed, deleted) = tokio::join!(a.send(req), deleting);
    deleted?;
    let (status, body) = removed?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(count(&a, "review_item", profile).await?, 0);
    Ok(())
}

async fn lock_order_propose(a: &App, token: &str, document: Uuid) -> anyhow::Result<Value> {
    let body = propose_row(a, token, document, json!({})).await?;
    assert_eq!(body["result"]["isError"], false, "{body}");
    Ok(body)
}

/// What the agent is told of a proposal of one result, with the fields of `extra` in its row.
async fn propose_row(a: &App, token: &str, document: Uuid, extra: Value) -> anyhow::Result<Value> {
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;

    let doc_id = format!("doc_undated_{}", &document.simple().to_string()[..8]);
    let mut row = json!({"page": 1, "name": "Colesterol LDL", "value": "97", "unit": "mg/dL", "date": "2026-09-14"});
    for (field, value) in lane_i::obj(&extra) {
        row[field] = value;
    }
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "propose", "arguments": {
            "profile": "alex", "kind": "observations", "payload": {"doc_id": doc_id, "rows": [row]}},
            "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
                      "io.modelcontextprotocol/clientCapabilities": {}}}});
    let req = http::Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("authorization", format!("Bearer {token}"))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", "propose")
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    Ok(serde_json::from_slice(&to_bytes(res.into_body(), 1 << 20).await?)?)
}

#[tokio::test]
async fn review_lock_order_mcp_refresh_waits_on_the_document_before_the_item() -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    let token = a.pat().await?;
    let mut tx = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut tx, &a, "alex").await?;
    // A page with an extracted row is readable under the ordinary lab scopes.
    create_item(
        &mut tx,
        &ReviewItemIn {
            kind: "candidate_row".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            document_id: Some(document),
            payload: json!({"page_no": 1, "observation": lane_i::obs(profile, "97", json!({}))}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    tx.commit().await?;
    lock_order_propose(&a, &token, document).await?;
    // Reproduce an earlier ungrounded proposal of the same request.
    let item: Uuid = sqlx::query_scalar(
        "update review_item set document_id = null, payload = payload - 'rows'
         where profile_id = $1 and kind = 'agent_proposal' and document_id = $2 returning id",
    )
    .bind(profile)
    .bind(document)
    .fetch_one(&a.rt.pool)
    .await?;
    let mut holding = a.rt.pool.begin().await?;
    sqlx::query("set local deadlock_timeout = '10ms'")
        .execute(&mut *holding)
        .await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(document)
        .fetch_one(&mut *holding)
        .await?;
    let probing = async {
        wait_for_review_lock(&a.rt.pool, holder, None).await?;
        // This is the row a document writer must be free to lock while the refresh waits.
        let result = sqlx::query("select id from review_item where id = $1 for update nowait")
            .bind(item)
            .execute(&mut *holding)
            .await;
        holding.rollback().await?;
        result?;
        Ok::<_, anyhow::Error>(())
    };
    let (refreshed, probed) = tokio::join!(lock_order_propose(&a, &token, document), probing);
    probed?;
    refreshed?;
    let attached: Option<Uuid> = sqlx::query_scalar("select document_id from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(attached, Some(document));
    let proposals: i64 =
        sqlx::query_scalar("select count(*) from review_item where profile_id = $1 and kind = 'agent_proposal'")
            .bind(profile)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(proposals, 1);
    Ok(())
}

async fn another_lock_order_pdf(a: &App, profile: Uuid, name: &str) -> anyhow::Result<Uuid> {
    let pdf = lane_i::glucose_pdf(name);
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Reference, &pdf)?;
    Ok(create_document(
        &mut *a.conn().await?,
        &NewDocument::upload(
            a.family.household_id,
            Some(profile),
            &sha,
            "application/pdf",
            pdf.len() as i64,
        ),
    )
    .await?
    .id)
}

#[tokio::test]
async fn review_lock_order_agent_accept_refuses_mismatched_payload_document() -> R {
    ownhealth_mcp::register();
    let a = app().await?;
    let profile = a.family.profile("alex");
    let document = another_lock_order_pdf(&a, profile, "LN-EXPECTED").await?;
    let wrong = another_lock_order_pdf(&a, profile, "LN-MISMATCH").await?;
    let item = create_item(
        &mut *a.conn().await?,
        &ReviewItemIn {
            kind: "agent_proposal".into(),
            profile_id: Some(profile),
            document_id: Some(document),
            payload: grounded_proposal(profile, wrong),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    let (status, body) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "conflict");
    assert_eq!(status_of(&a, item).await?, "open");
    assert_eq!(count(&a, "observation", profile).await?, 0);
    Ok(())
}

#[tokio::test]
async fn review_lock_order_agent_accept_exhausted_retries_returns_conflict() -> R {
    ownhealth_mcp::register();
    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut documents = Vec::new();
    for i in 0..4 {
        documents.push(another_lock_order_pdf(&a, profile, &format!("LN-RETRY-{i}")).await?);
    }
    let item = create_item(
        &mut *a.conn().await?,
        &ReviewItemIn {
            kind: "agent_proposal".into(),
            profile_id: Some(profile),
            document_id: Some(documents[0]),
            payload: grounded_proposal(profile, documents[0]),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    let lock = async |document| {
        let mut tx = a.rt.pool.begin().await?;
        let holder: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
            .bind(document)
            .fetch_one(&mut *tx)
            .await?;
        Ok::<_, anyhow::Error>((tx, holder))
    };
    let held = Some(lock(documents[0]).await?);
    let uri = format!("/review/{item}/accept");
    let refreshing = async {
        // The future owns every blocker: when it fails, it drops the one it holds before `join!` waits
        // for the approval that blocker would hold up.
        let mut held = held;
        for (index, next) in documents[1..].iter().enumerate() {
            let (tx, holder) = held.take().expect("the current document is locked");
            wait_for_review_lock(&a.rt.pool, holder, None).await?;
            // Acceptance must not hold the proposal while it waits for the document. A bounded
            // update fails the test if it does, instead of waiting on a cycle PostgreSQL cannot see.
            let mut refresh = a.rt.pool.begin().await?;
            sqlx::query("set local lock_timeout = '2s'")
                .execute(&mut *refresh)
                .await?;
            sqlx::query("update review_item set document_id = $2, payload = $3 where id = $1")
                .bind(item)
                .bind(next)
                .bind(grounded_proposal(profile, *next))
                .execute(&mut *refresh)
                .await?;
            refresh.commit().await?;
            if index < 2 {
                held = Some(lock(*next).await?);
            }
            tx.commit().await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let (approved, refreshed) = tokio::join!(a.post("alex", &uri, Some(json!({}))), refreshing);
    refreshed?;
    let (status, body) = approved?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "conflict");
    assert_eq!(status_of(&a, item).await?, "open");
    assert_eq!(count(&a, "observation", profile).await?, 0);
    Ok(())
}

/// A shared relative Alex's caregiver grant on Carmen reads only when `sensitive` is false: an
/// ancestor written by a person, manually linked to Carmen, with a free-text condition.
async fn carmen_relative(a: &App, sensitive: bool) -> anyhow::Result<Uuid> {
    use ownhealth_core::family::{FamilyCondition, MemberIn, ancestors};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let mut m = MemberIn::new(a.family.profile("carmen"), "MGRMTH");
    m.display_name = Some("Synthetic grandmother".into());
    m.deceased = true;
    m.conditions.push(FamilyCondition {
        kind: "other".into(),
        text: Some("synthetic private wording".into()),
        ..FamilyCondition::default()
    });
    if sensitive {
        m.sensitivity = vec!["mental_health".into()];
    }
    let mut c = a.conn().await?;
    let user = a.family.user("alex");
    let made = ancestors::create(
        &mut c,
        &m,
        &SrcRef::New(SrcIn::manual(Some(user))),
        "person",
        Some(user),
    )
    .await?;
    Ok(
        sqlx::query_scalar("select ancestor_id from family_member where id = $1")
            .bind(made.id)
            .fetch_one(&mut *c)
            .await?,
    )
}

/// A conflict about a shared relative shows only to who sees the relative: a reader without
/// read:sensitive is not listed it, does not count it, gets 404 on its detail and its dismiss, and the
/// item that does show carries no field key, which may hold a condition's own words (#305 review
/// round 2, finding 2).
#[tokio::test]
async fn test_a_family_conflict_shows_only_to_who_sees_its_relative() -> R {
    let a = app().await?;
    alex_on_carmen(&a, &["read:records", "read:summary"]).await?;
    let mut ids = Vec::new();
    for sensitive in [true, false] {
        let ancestor = carmen_relative(&a, sensitive).await?;
        let payload = json!({"ancestor_id": ancestor, "fields": ["condition:text:synthetic private wording"],
                             "digest_seen": Uuid::new_v4()});
        ids.push(
            item(
                &a,
                "carmen",
                ownhealth_core::family::intake::CONFLICT,
                Some(payload),
                json!({}),
            )
            .await?,
        );
    }
    let (hidden, shown) = (ids[0], ids[1]);
    let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    let text = listed.to_string();
    assert!(text.contains(&shown.to_string()), "positive control: {listed}");
    assert!(!text.contains(&hidden.to_string()), "{listed}");
    assert!(!text.contains("private wording"), "a field key leaks: {listed}");
    assert_eq!(listed["open"], json!(1), "{listed}");
    let (s, v) = a.get("alex", &format!("/review/{hidden}")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let (s, v) = a.post("alex", &format!("/review/{hidden}/dismiss"), None).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(status_of(&a, hidden).await?, "open");
    let (s, v) = a.get("alex", &format!("/review/{shown}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["payload"].get("fields").is_none(), "{v}");
    let (s, me) = a.get("alex", "/me").await?;
    assert_eq!(s, StatusCode::OK, "{me}");
    assert_eq!(me["review_open"], json!(1), "the count holds the hidden conflict: {me}");
    Ok(())
}

/// A caller with a grant on the profile but no right to review there gets the answer a missing item
/// gets for a family item hidden from them, and 403 only for one they would see (#305 review round 2,
/// finding 8).
#[tokio::test]
async fn test_a_hidden_family_item_answers_as_a_missing_one_whatever_the_role() -> R {
    let a = app().await?;
    // Sam views Alex's profile only: no review role, no read:sensitive
    let ancestor = {
        use ownhealth_core::family::{MemberIn, ancestors};
        use ownhealth_core::provenance::{SrcIn, SrcRef};
        let mut m = MemberIn::new(a.family.profile("alex"), "MGRMTH");
        m.display_name = Some("Synthetic grandmother".into());
        m.deceased = true;
        m.sensitivity = vec!["mental_health".into()];
        let mut c = a.conn().await?;
        let user = a.family.user("alex");
        let made = ancestors::create(
            &mut c,
            &m,
            &SrcRef::New(SrcIn::manual(Some(user))),
            "person",
            Some(user),
        )
        .await?;
        sqlx::query_scalar::<_, Uuid>("select ancestor_id from family_member where id = $1")
            .bind(made.id)
            .fetch_one(&mut *c)
            .await?
    };
    let payload = json!({"ancestor_id": ancestor, "fields": [], "digest_seen": Uuid::new_v4()});
    let hidden = item(
        &a,
        "alex",
        ownhealth_core::family::intake::CONFLICT,
        Some(payload),
        json!({}),
    )
    .await?;
    let missing = Uuid::new_v4();
    for path in ["", "/family-preview"] {
        let (s, v) = a.get("sam", &format!("/review/{hidden}{path}")).await?;
        let (s_missing, v_missing) = a.get("sam", &format!("/review/{missing}{path}")).await?;
        assert_eq!((s, &v), (s_missing, &v_missing), "{path}");
    }
    let (s, v) = a
        .post("sam", &format!("/review/{hidden}/accept"), Some(json!({})))
        .await?;
    let (s_missing, v_missing) = a
        .post("sam", &format!("/review/{missing}/accept"), Some(json!({})))
        .await?;
    assert_eq!((s, v), (s_missing, v_missing));
    Ok(())
}

/// A relative a FHIR file holds on the local path (its patient does not match the profile) shows only
/// while its file shows: another entry that makes the file sensitive hides it from a reader without
/// read:sensitive, though the relative itself carries no tag (#305 review round 2, finding 2).
#[tokio::test]
async fn test_a_held_relative_from_a_sensitive_file_stays_closed_without_read_sensitive() -> R {
    use ownhealth_core::documents::{NewDocument, create_document};
    let a = app().await?;
    alex_on_carmen(&a, &["read:summary", "read:records"]).await?;
    let carmen = a.family.profile("carmen");
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "id": "synthetic-held", "entry": [
        {"resource": {"resourceType": "Patient", "id": "subject", "name": [{"text": "Someone Unrelated"}],
                      "birthDate": "1971-03-04"}},
        {"resource": {"resourceType": "Condition", "id": "c1",
            "meta": {"security": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ActCode", "code": "HIV"}]},
            "code": {"coding": [{"system": "http://snomed.info/sct", "code": "86406008"}]},
            "subject": {"reference": "Patient/subject"}}},
        {"resource": {"resourceType": "FamilyMemberHistory", "id": "r1", "status": "completed",
            "patient": {"reference": "Patient/subject"}, "name": "Synthetic Relative", "deceasedDate": "1951",
            "relationship": {"coding": [{"system": ownhealth_core::family::ROLE_CODE, "code": "GGRFTH"}]}}},
    ]});
    let data = serde_json::to_vec(&bundle)?;
    let mut c = a.conn().await?;
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(carmen), &data)?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("relatives.json"),
            ..NewDocument::upload(
                a.family.household_id,
                Some(carmen),
                &sha,
                "application/fhir+json",
                data.len() as i64,
            )
        },
    )
    .await?
    .id;
    ownhealth_ingest_structured::register();
    ownhealth_ingest_structured::fhir::import_fhir(&mut c, &a.rt.blobs, doc).await?;
    let held: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'fhir_unmapped'
         and payload->>'projection' = 'family_member'",
    )
    .bind(doc)
    .fetch_one(&mut *c)
    .await?;
    drop(c);
    let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert!(!listed.to_string().contains(&held.to_string()), "{listed}");
    assert!(!listed.to_string().contains("Synthetic Relative"), "{listed}");
    assert_eq!(
        a.get("alex", &format!("/review/{held}")).await?.0,
        StatusCode::NOT_FOUND
    );
    // positive control: with read:sensitive the held relative shows
    alex_on_carmen(&a, &["read:summary", "read:records", "read:sensitive"]).await?;
    let (_, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert!(listed.to_string().contains(&held.to_string()), "{listed}");
    Ok(())
}

/// An Apple Health export whose birth date is one day before `slug`'s, uploaded by alex and imported:
/// (its document, its open birth-date item).
async fn held_apple_export(a: &App, slug: &str, born: chrono::NaiveDate, days: i64) -> anyhow::Result<(Uuid, Uuid)> {
    use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
    let spec = ExportSpec {
        days,
        birth_date: born - chrono::Duration::days(1),
        ..ExportSpec::default()
    };
    let mut buf = std::io::Cursor::new(Vec::new());
    write_export_to(&mut buf, &spec)?;
    let name = format!("export-{slug}-{days}.zip");
    let bytes = buf.into_inner();
    let (s, v) = a
        .upload("alex", &[("profile", slug)], &[(name.as_str(), bytes.as_slice())])
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let kinds = ["import.apple_health".to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    let (doc, item): (Uuid, Uuid) = sqlx::query_as(
        "select d.id, r.id from document d join review_item r on r.document_id = d.id \
         where d.filename = $1 and r.kind = 'document_identity' and r.status = 'open' \
         and 'birth_date_one_day' = any(r.reasons)",
    )
    .bind(&name)
    .fetch_one(&a.rt.pool)
    .await?;
    Ok((doc, item))
}

/// The accept body of a reviewer who was shown these two birth dates.
fn shown(export: &str, profile: &str) -> serde_json::Value {
    json!({"edits": {"birth_dates": {"export": export, "profile": profile}}})
}

async fn confirm_audits(a: &App) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "select coalesce(args_summary, '') from audit_event where action = 'apple_health_birth_date_confirm' order by id",
    )
    .fetch_all(&a.rt.pool)
    .await?)
}

async fn confirmed_flag(a: &App, doc: Uuid) -> anyhow::Result<bool> {
    Ok(
        sqlx::query_scalar("select flags ? 'birth_date_confirmed' from document where id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

async fn samples_of(a: &App, slug: &str) -> anyhow::Result<i64> {
    count(a, "wearable_sample", a.family.profile(slug)).await
}

#[tokio::test]
async fn an_apple_export_one_day_off_is_confirmed_by_who_may_import_and_audited() -> R {
    ownhealth_ingest_structured::register();
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex_born = chrono::NaiveDate::from_ymd_opt(1979, 5, 14).unwrap_or_default();
    let (doc, item) = held_apple_export(&a, "alex", alex_born, 3).await?;
    assert_eq!(samples_of(&a, "alex").await?, 0);
    let (s, listed) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert_eq!(listed["payload"]["export_birth_date"], "1979-05-13");
    assert_eq!(listed["payload"]["profile_birth_date"], "1979-05-14");

    // sam only reads alex's profile: no confirming
    let (s, v) = a
        .post("sam", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(status_of(&a, item).await?, "open");

    // alex owns the profile: the same stored export imports, on the same profile
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{item}/accept"),
            Some(shown("1979-05-13", "1979-05-14")),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"id": item, "status": "accepted", "result_ids": []}));
    let kinds = ["import.apple_health".to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    assert!(samples_of(&a, "alex").await? > 0);
    let (owner, born): (Uuid, Option<chrono::NaiveDate>) = sqlx::query_as(
        "select d.profile_id, p.birth_date from document d join profile p on p.id = d.profile_id where d.id = $1",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!((owner, born), (a.family.profile("alex"), Some(alex_born)));
    let audit: (Option<Uuid>, Option<Uuid>, Vec<String>, Option<String>) = sqlx::query_as(
        "select actor_id, profile_id, resource_ids, args_summary from audit_event \
         where action = 'apple_health_birth_date_confirm'",
    )
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(
        audit,
        (
            Some(a.family.user("alex")),
            Some(a.family.profile("alex")),
            vec![doc.to_string(), item.to_string()],
            Some("export birth date 1979-05-13; profile birth date 1979-05-14".into()),
        )
    );

    // alex is carmen's caregiver, with write rights: confirming carmen's export works the same way
    let carmen_born = chrono::NaiveDate::from_ymd_opt(1955, 1, 30).unwrap_or_default();
    let (_, carmen_item) = held_apple_export(&a, "carmen", carmen_born, 2).await?;
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{carmen_item}/accept"),
            Some(shown("1955-01-29", "1955-01-30")),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    assert!(samples_of(&a, "carmen").await? > 0);
    Ok(())
}

#[tokio::test]
async fn discarding_an_apple_export_one_day_off_retracts_it_and_closes_its_item() -> R {
    ownhealth_ingest_structured::register();
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex_born = chrono::NaiveDate::from_ymd_opt(1979, 5, 14).unwrap_or_default();
    let (doc, item) = held_apple_export(&a, "alex", alex_born, 2).await?;
    let (s, v) = a
        .post(
            "alex",
            &format!("/documents/{doc}/retract"),
            Some(json!({"reason": "not this person's export"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(status_of(&a, item).await?, "dismissed");
    let status: String = sqlx::query_scalar("select status from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(status, "retracted");
    assert_eq!(samples_of(&a, "alex").await?, 0);
    let confirms = a
        .count("select count(*) from audit_event where action = 'apple_health_birth_date_confirm'")
        .await?;
    assert_eq!(confirms, 0);
    Ok(())
}

#[tokio::test]
async fn confirming_an_apple_export_after_the_profile_birth_date_changed_asks_again() -> R {
    ownhealth_ingest_structured::register();
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let born = chrono::NaiveDate::from_ymd_opt(1979, 5, 14).unwrap_or_default();
    // the export says 1979-05-13; the item is filed against 1979-05-14
    let (doc, item) = held_apple_export(&a, "alex", born, 2).await?;
    // while the item is open, the profile's birth date moves to the other side of the export's
    sqlx::query("update profile set birth_date = '1979-05-12' where id = $1")
        .bind(alex)
        .execute(&a.rt.pool)
        .await?;
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{item}/accept"),
            Some(shown("1979-05-13", "1979-05-14")),
        )
        .await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["detail"]["code"], "birth_date_changed", "{v}");
    // nothing of the confirmation is kept: the item stays open and now names the current dates
    assert_eq!(status_of(&a, item).await?, "open");
    let (_, listed) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(listed["payload"]["export_birth_date"], "1979-05-13");
    assert_eq!(listed["payload"]["profile_birth_date"], "1979-05-12");
    let flagged: bool = sqlx::query_scalar("select flags ? 'birth_date_confirmed' from document where id = $1")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert!(!flagged);
    let confirms = a
        .count("select count(*) from audit_event where action = 'apple_health_birth_date_confirm'")
        .await?;
    assert_eq!(confirms, 0);
    let kinds = ["import.apple_health".to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    assert_eq!(samples_of(&a, "alex").await?, 0);

    // the owner confirms the current pair: the export imports and no second item is filed
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{item}/accept"),
            Some(shown("1979-05-13", "1979-05-12")),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        confirm_audits(&a).await?,
        vec!["export birth date 1979-05-13; profile birth date 1979-05-12".to_string()]
    );
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    assert!(samples_of(&a, "alex").await? > 0);
    let open: i64 = sqlx::query_scalar("select count(*) from review_item where document_id = $1 and status = 'open'")
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(open, 0);
    Ok(())
}

/// Two review pages show the same held export with 1979-05-13 against 1979-05-14. The profile's birth
/// date then moves to 1979-05-12. The first page's accept is refused and the item now names
/// 1979-05-12. The second page still shows 1979-05-14: its accept must not confirm the new pair, which
/// it never displayed.
#[tokio::test]
async fn a_stale_review_page_cannot_confirm_dates_it_never_showed() -> R {
    ownhealth_ingest_structured::register();
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let born = chrono::NaiveDate::from_ymd_opt(1979, 5, 14).unwrap_or_default();
    let (doc, item) = held_apple_export(&a, "alex", born, 2).await?;
    sqlx::query("update profile set birth_date = '1979-05-12' where id = $1")
        .bind(alex)
        .execute(&a.rt.pool)
        .await?;
    let accept = format!("/review/{item}/accept");
    // the first page: refused, and the item is refreshed to the current dates
    let (s, v) = a.post("alex", &accept, Some(shown("1979-05-13", "1979-05-14"))).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let (_, listed) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(listed["payload"]["profile_birth_date"], "1979-05-12");
    // the second, stale page sends what it showed: refused too, before anything is recorded
    let (s, v) = a.post("alex", &accept, Some(shown("1979-05-13", "1979-05-14"))).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["detail"]["code"], "birth_date_changed", "{v}");
    // an accept that names no dates is refused: it could only act on what the item says by then
    for body in [json!({}), json!({"edits": {"birth_dates": {"export": "1979-05-13"}}})] {
        let (s, v) = a.post("alex", &accept, Some(body)).await?;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert!(v.to_string().contains("edits.birth_dates"), "{v}");
    }
    // so is one about another export date
    let (s, v) = a.post("alex", &accept, Some(shown("1979-05-11", "1979-05-12"))).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(status_of(&a, item).await?, "open");
    assert!(!confirmed_flag(&a, doc).await?);
    assert!(confirm_audits(&a).await?.is_empty());
    let kinds = ["import.apple_health".to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    assert_eq!(samples_of(&a, "alex").await?, 0);

    // a page showing the current dates confirms them, and the record and audit name exactly those
    let (s, v) = a.post("alex", &accept, Some(shown("1979-05-13", "1979-05-12"))).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let flag: serde_json::Value =
        sqlx::query_scalar("select flags -> 'birth_date_confirmed' from document where id = $1")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(
        (&flag["export"], &flag["profile"]),
        (&json!("1979-05-13"), &json!("1979-05-12"))
    );
    assert_eq!(
        confirm_audits(&a).await?,
        vec!["export birth date 1979-05-13; profile birth date 1979-05-12".to_string()]
    );
    Ok(())
}

/// A held export says 1979-05-13 against a profile date of 1979-05-14. The profile then moves to
/// 1979-05-16, two days from the export. The refused confirmation refreshes the item to the new pair
/// and marks it as no longer confirmable, so the page stops offering a confirmation that can only be
/// refused. If the profile comes back to one day off, the next refusal makes it confirmable again.
#[tokio::test]
async fn an_apple_export_two_days_off_after_a_refresh_is_no_longer_confirmable() -> R {
    ownhealth_ingest_structured::register();
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let born = chrono::NaiveDate::from_ymd_opt(1979, 5, 14).unwrap_or_default();
    let (doc, item) = held_apple_export(&a, "alex", born, 2).await?;
    let set_born = |date: &'static str| {
        sqlx::query("update profile set birth_date = $2::date where id = $1")
            .bind(alex)
            .bind(date)
            .execute(&a.rt.pool)
    };
    let accept = format!("/review/{item}/accept");
    let reasons = |listed: &serde_json::Value| listed["reasons"].clone();

    set_born("1979-05-16").await?;
    let (s, v) = a.post("alex", &accept, Some(shown("1979-05-13", "1979-05-14"))).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["detail"]["code"], "birth_date_changed", "{v}");
    let (_, listed) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(listed["payload"]["profile_birth_date"], "1979-05-16");
    // two days apart: the item no longer says one day, so the page offers no confirmation
    assert_eq!(reasons(&listed), json!(["birth_date_mismatch"]), "{listed}");
    // an accept of the pair it now names is refused too, and leaves it as it is
    let (s, v) = a.post("alex", &accept, Some(shown("1979-05-13", "1979-05-16"))).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let (_, listed) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(reasons(&listed), json!(["birth_date_mismatch"]), "{listed}");
    assert_eq!(status_of(&a, item).await?, "open");
    assert!(!confirmed_flag(&a, doc).await?);
    assert!(confirm_audits(&a).await?.is_empty());

    // the profile comes back to one day off: the next refusal makes the item confirmable again
    set_born("1979-05-14").await?;
    let (s, v) = a.post("alex", &accept, Some(shown("1979-05-13", "1979-05-16"))).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let (_, listed) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(listed["payload"]["profile_birth_date"], "1979-05-14");
    assert_eq!(reasons(&listed), json!(["birth_date_one_day"]), "{listed}");
    let (s, v) = a.post("alex", &accept, Some(shown("1979-05-13", "1979-05-14"))).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        confirm_audits(&a).await?,
        vec!["export birth date 1979-05-13; profile birth date 1979-05-14".to_string()]
    );
    Ok(())
}

/// Discarding a held export that is no longer confirmable closes its item: no dead end.
#[tokio::test]
async fn discarding_an_apple_export_two_days_off_closes_its_item() -> R {
    ownhealth_ingest_structured::register();
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let born = chrono::NaiveDate::from_ymd_opt(1979, 5, 14).unwrap_or_default();
    let (doc, item) = held_apple_export(&a, "alex", born, 2).await?;
    sqlx::query("update profile set birth_date = '1979-05-16' where id = $1")
        .bind(alex)
        .execute(&a.rt.pool)
        .await?;
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{item}/accept"),
            Some(shown("1979-05-13", "1979-05-14")),
        )
        .await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let (s, v) = a
        .post(
            "alex",
            &format!("/documents/{doc}/retract"),
            Some(json!({"reason": "not this person's export"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(status_of(&a, item).await?, "dismissed");
    assert_eq!(samples_of(&a, "alex").await?, 0);
    Ok(())
}

/// The profile's birth date meanwhile became the export's: nothing is left to confirm. The accept keeps
/// the export and imports it, and the audit says only that the item was accepted, never that a pair of
/// dates one day apart was confirmed.
#[tokio::test]
async fn accepting_once_the_profile_carries_the_export_date_confirms_nothing() -> R {
    ownhealth_ingest_structured::register();
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let born = chrono::NaiveDate::from_ymd_opt(1979, 5, 14).unwrap_or_default();
    let (doc, item) = held_apple_export(&a, "alex", born, 2).await?;
    sqlx::query("update profile set birth_date = '1979-05-13' where id = $1")
        .bind(alex)
        .execute(&a.rt.pool)
        .await?;
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{item}/accept"),
            Some(shown("1979-05-13", "1979-05-14")),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(status_of(&a, item).await?, "accepted");
    assert!(!confirmed_flag(&a, doc).await?);
    assert!(confirm_audits(&a).await?.is_empty());
    let accepts = a
        .count("select count(*) from audit_event where action = 'review_accept'")
        .await?;
    assert_eq!(accepts, 1);
    let kinds = ["import.apple_health".to_string()];
    ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
    assert!(samples_of(&a, "alex").await? > 0);
    Ok(())
}

#[tokio::test]
async fn mcp_change_result_filter_fails_closed_without_perm_or_record_kind() -> R {
    use chrono::Utc;
    use ownhealth_api::routes::review::{mcp_change_result_filter, render_review_item_for_test};
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::review::ReviewItem;
    use uuid::Uuid;

    let a = app().await?;
    let mut conn = a.rt.pool.acquire().await?;
    let alex = a.family.profile("alex");
    let perm = effective_permission(
        &mut conn,
        &Principal::session(a.family.user("alex"), a.family.household_id),
        alex,
    )
    .await?;

    let make_item = |payload: Value, result_id: Uuid| ReviewItem {
        id: Uuid::new_v4(),
        household_id: None,
        profile_id: Some(alex),
        kind: ownhealth_core::review::MCP_CHANGE_KIND.into(),
        reasons: Vec::new(),
        document_id: None,
        candidate_row_id: None,
        observation_id: None,
        ref_table: None,
        ref_id: None,
        payload,
        row_conf: None,
        proposed_by_token: None,
        context_documents: None,
        context_src_ids: None,
        status: "accepted".into(),
        decided_by: None,
        decided_at: None,
        decision_reason: None,
        result_ids: Some(vec![result_id]),
        created_at: Utc::now(),
    };

    let result_id = Uuid::new_v4();
    let with_kind = make_item(json!({"draft": {"record_kind": "condition"}}), result_id);
    assert!(mcp_change_result_filter(&[], &with_kind).is_none());
    assert_eq!(
        mcp_change_result_filter(std::slice::from_ref(&perm), &with_kind).map(|(_, kind)| kind),
        Some("condition")
    );

    let without_kind = make_item(json!({"draft": {}}), result_id);
    assert!(mcp_change_result_filter(std::slice::from_ref(&perm), &without_kind).is_none());

    let no_perm_out = render_review_item_for_test(&mut conn, &[], &with_kind)
        .await?
        .expect("accepted item renders");
    assert_eq!(
        no_perm_out["result_ids"],
        json!([]),
        "accepted mcp_change with no matching permission must fail closed to []: {no_perm_out}"
    );
    let no_kind_out = render_review_item_for_test(&mut conn, std::slice::from_ref(&perm), &without_kind)
        .await?
        .expect("accepted item without record_kind renders");
    assert_eq!(
        no_kind_out["result_ids"],
        json!([]),
        "accepted mcp_change without record_kind must fail closed to []: {no_kind_out}"
    );
    let ok_out = render_review_item_for_test(&mut conn, std::slice::from_ref(&perm), &with_kind)
        .await?
        .expect("accepted item with permission and record_kind renders");
    assert_eq!(ok_out["result_ids"], json!([result_id]), "{ok_out}");
    Ok(())
}

/// A synthetic item from the old importer: it has saved FHIR but no timing precision.
async fn held_pressure(a: &App, id: &str, value: i32, at: &str) -> anyhow::Result<Uuid> {
    use ownhealth_core::acceptance::Check;
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::observations::EffectivePrecision;
    use ownhealth_core::provenance::SrcIn;
    let profile = a.family.profile("alex");
    let resource = json!({"resourceType": "Observation", "id": id, "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "8462-4", "display": "Diastolic"}]},
        "effectiveDateTime": at,
        "valueQuantity": {"value": value, "unit": "mmHg", "code": "mm[Hg]", "system": "http://unitsofmeasure.org"}});
    let bytes = serde_json::to_vec(&resource)?;
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(profile), &bytes)?;
    let mut conn = a.conn().await?;
    let doc = create_document(
        &mut conn,
        &NewDocument::upload(
            a.family.household_id,
            Some(profile),
            &sha,
            "application/fhir+json",
            bytes.len() as i64,
        ),
    )
    .await?;
    let printed = value.to_string();
    let normalized = ownhealth_normalize::normalize_row(
        &mut conn,
        &ownhealth_normalize::RowIn {
            profile_id: profile,
            printed_name: "Diastolic",
            printed_value: &printed,
            printed_unit: Some("mm[Hg]"),
            printed_range: None,
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::new(
                chrono::DateTime::parse_from_rfc3339(at)?,
                EffectivePrecision::Exact,
            ),
            lang: "en",
            specimen: None,
            provider: None,
            loinc: Some("8462-4"),
            method: None,
            document_id: Some(doc.id),
        },
    )
    .await?;
    let mut observation = normalized.observation;
    // The FHIR importer keeps the received code even without a local mapping.
    observation.loinc = Some("8462-4".into());
    observation.fhir = Some(ownhealth_core::fhir::Received::new(resource));
    observation.document_id = Some(doc.id);
    let src = SrcIn {
        profile_id: Some(profile),
        document_id: Some(doc.id),
        import_ref: Some(format!("old/Observation/{id}")),
        ..SrcIn::new("fhir_import")
    };
    Ok(create_item(
        &mut conn,
        &ReviewItemIn {
            kind: "candidate_row".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            document_id: Some(doc.id),
            reasons: vec!["conflict".into()],
            payload: json!({"observation": observation, "src": src, "checks": [
                Check::fail("conflict", "conflict"),
                Check::fail("factor_1000", "suspect_separator"),
                Check::fail("plausibility", "implausible")
            ]}),
            ..Default::default()
        },
    )
    .await?)
}

#[tokio::test]
async fn fhir_recheck_is_a_preview_and_manual_accept_recovers_legacy_timing() -> R {
    let a = app().await?;
    let first = held_pressure(&a, "first", 77, "2026-02-01T09:00:00Z").await?;
    let accepted = a
        .post("alex", &format!("/review/{first}/accept"), Some(json!({})))
        .await?;
    assert_eq!(accepted.0, StatusCode::OK, "{accepted:?}");
    let id = held_pressure(&a, "second", 83, "2026-02-01T09:00:53Z").await?;
    let before = ownhealth_core::review::get_item(&mut *a.conn().await?, id)
        .await?
        .expect("item");
    let ledger: i64 = sqlx::query_scalar("select count(*) from source_item")
        .fetch_one(&a.rt.pool)
        .await?;
    for _ in 0..2 {
        let (status, checked) = a.post("alex", &format!("/review/{id}/recheck"), None).await?;
        assert_eq!(status, StatusCode::OK, "{checked}");
        assert_eq!(checked["reasons"], json!([]), "{checked}");
        assert_eq!(checked["effective_precision"], "exact");
        assert_eq!(
            chrono::DateTime::parse_from_rfc3339(checked["effective_at"].as_str().expect("time"))?,
            chrono::DateTime::parse_from_rfc3339("2026-02-01T09:00:53Z")?
        );
    }
    let after = ownhealth_core::review::get_item(&mut *a.conn().await?, id)
        .await?
        .expect("item");
    assert_eq!(serde_json::to_value(&before)?, serde_json::to_value(&after)?);
    assert_eq!(count(&a, "observation", a.family.profile("alex")).await?, 1);
    let after_ledger: i64 = sqlx::query_scalar("select count(*) from source_item")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(ledger, after_ledger);
    // Another measurement can arrive after the preview. The next check must see it.
    let other = held_pressure(&a, "other", 89, "2026-02-01T09:00:53Z").await?;
    assert_eq!(
        a.post("alex", &format!("/review/{other}/accept"), Some(json!({})))
            .await?
            .0,
        StatusCode::OK
    );
    let (_, checked) = a.post("alex", &format!("/review/{id}/recheck"), None).await?;
    assert!(
        checked["reasons"]
            .as_array()
            .expect("reasons")
            .contains(&json!("conflict")),
        "{checked}"
    );
    assert!(
        checked["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .filter(|check| check["name"] == "conflict")
            .all(|check| check["detail"].is_null())
    );
    // Manual edits remain possible; approval uses the saved resource's measurement time.
    let (status, result) = a
        .post(
            "alex",
            &format!("/review/{id}/accept"),
            Some(json!({"edits": {"printed_value": "84", "value_num": "84"}})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    let stored: (String, String, chrono::DateTime<chrono::Utc>, Option<i16>) = sqlx::query_as(
        "select printed_value, effective_precision, effective_at, effective_offset_minutes from observation where id = $1")
        .bind(Uuid::parse_str(result["result_ids"][0].as_str().expect("result id"))?).fetch_one(&a.rt.pool).await?;
    assert_eq!(
        (&stored.0, stored.1.as_str(), stored.3),
        (&"84".to_string(), "exact", Some(0))
    );
    assert_eq!(
        stored.2,
        chrono::DateTime::parse_from_rfc3339("2026-02-01T09:00:53Z")?.to_utc()
    );
    let audit: Vec<String> =
        sqlx::query_scalar("select coalesce(args_summary, '') from audit_event where resource_type = 'review_item'")
            .fetch_all(&a.rt.pool)
            .await?;
    assert!(
        audit
            .iter()
            .all(|entry| !entry.contains("Diastolic") && !entry.contains("09:00:53"))
    );
    Ok(())
}

#[tokio::test]
async fn fhir_recheck_keeps_revisions_implausibility_and_unrelated_checks() -> R {
    let a = app().await?;
    let id = held_pressure(&a, "implausible", 1, "2026-02-01T10:00:00Z").await?;
    let alex = a.family.profile("alex");
    let mut c = a.conn().await?;
    let revised = accepted_result(&mut c, alex, ("Glucosa", "92"), "2026-02-01", false).await?;
    drop(c);
    sqlx::query("update review_item set payload = payload || $2::jsonb where id = $1")
        .bind(id)
        .bind(json!({"supersedes": revised, "checks": [
            {"name": "conflict", "ok": false, "reason": "conflict"},
            {"name": "upstream_version", "ok": false, "reason": "conflict"},
            {"name": "identity", "ok": false, "reason": "identity_mismatch"}
        ]}))
        .execute(&a.rt.pool)
        .await?;
    let (status, result) = a.post("alex", &format!("/review/{id}/recheck"), None).await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    for reason in ["conflict", "implausible", "identity_mismatch"] {
        assert!(
            result["reasons"].as_array().expect("reasons").contains(&json!(reason)),
            "{result}"
        );
    }
    assert_eq!(status_of(&a, id).await?, "open");
    assert_eq!(count(&a, "observation", alex).await?, 1);
    Ok(())
}

#[tokio::test]
async fn fhir_recheck_refuses_denied_closed_unsupported_and_incomplete_items() -> R {
    let a = app().await?;
    let id = held_pressure(&a, "held", 83, "2026-02-01T10:00:00Z").await?;
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(
        a.post("sam", &format!("/review/{id}/recheck"), None).await?.0,
        StatusCode::NOT_FOUND
    );
    let unsupported = item(&a, "alex", "candidate_row", None, json!({})).await?;
    assert_eq!(
        a.post("alex", &format!("/review/{unsupported}/recheck"), None).await?.0,
        StatusCode::CONFLICT
    );
    sqlx::query("update review_item set payload = payload #- '{observation,fhir}' where id = $1")
        .bind(id)
        .execute(&a.rt.pool)
        .await?;
    let (status, result) = a.post("alex", &format!("/review/{id}/recheck"), None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{result}");
    assert_eq!(
        result["detail"]["message"],
        ownhealth_ingest_structured::fhir::RECHECK_UNAVAILABLE
    );
    let closed = held_pressure(&a, "closed", 84, "2026-02-01T11:00:00Z").await?;
    assert_eq!(
        a.post("alex", &format!("/review/{closed}/dismiss"), None).await?.0,
        StatusCode::OK
    );
    assert_eq!(
        a.post("alex", &format!("/review/{closed}/recheck"), None).await?.0,
        StatusCode::CONFLICT
    );
    Ok(())
}

#[tokio::test]
async fn fhir_recheck_preserves_identity_failures_from_real_imports() -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    for identity in ["missing", "mismatch"] {
        let mut patient = json!({"resourceType": "Patient", "id": "person"});
        if identity == "mismatch" {
            patient["name"] = json!([{"family": "Rivera", "given": ["Sam"]}]);
            patient["birthDate"] = json!("1981-03-22");
        }
        let bundle = json!({"resourceType": "Bundle", "type": "collection", "id": identity, "entry": [
            {"resource": patient}, {"resource": {"resourceType": "Observation", "id": identity, "status": "final",
                "subject": {"reference": "Patient/person"},
                "code": {"coding": [{"system": "http://loinc.org", "code": "8462-4", "display": "Diastolic"}]},
                "effectiveDateTime": "2026-02-01T09:00:00Z",
                "valueQuantity": {"value": 83, "code": "mm[Hg]", "system": "http://unitsofmeasure.org"}}}
        ]});
        let bytes = serde_json::to_vec(&bundle)?;
        let sha =
            a.rt.blobs
                .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(profile), &bytes)?;
        let mut conn = a.conn().await?;
        let doc = create_document(
            &mut conn,
            &NewDocument::upload(
                a.family.household_id,
                Some(profile),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            ),
        )
        .await?;
        let imported = ownhealth_ingest_structured::fhir::import_fhir(&mut conn, &a.rt.blobs, doc.id).await?;
        let reason = format!("identity_{identity}");
        assert_eq!((imported.accepted, imported.queued), (0, 1), "{imported:?}");
        let held = ownhealth_core::review::list_items(
            &mut conn,
            &ItemQuery {
                document_id: Some(doc.id),
                status: Some("open".into()),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(held.len(), 1);
        assert!(held[0].reasons.contains(&reason));
        assert!(
            !held[0].payload["checks"]
                .as_array()
                .expect("checks")
                .iter()
                .any(|check| check["reason"] == reason)
        );
        let id = held[0].id;
        drop(conn);
        let (status, result) = a.post("alex", &format!("/review/{id}/recheck"), None).await?;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert!(
            result["reasons"].as_array().expect("reasons").contains(&json!(reason)),
            "{result}"
        );
        assert!(
            result["checks"]
                .as_array()
                .expect("checks")
                .iter()
                .any(|check| check["name"] == "identity" && check["ok"] == false)
        );
        assert_eq!(status_of(&a, id).await?, "open");
    }
    Ok(())
}

#[tokio::test]
async fn fhir_recheck_hides_demographic_changes_from_caregivers() -> R {
    let a = app().await?;
    let profile = a.family.profile("alex");
    ownhealth_core::access::set_grant(
        &mut *a.conn().await?,
        a.family.user("sam"),
        profile,
        "caregiver",
        None,
        Some(a.family.user("alex")),
        None,
    )
    .await?;
    for (id, mut range) in [
        (
            "age",
            json!({"age":{"low":{"value":18,"system":"http://unitsofmeasure.org","code":"a"}}}),
        ),
        ("sex", json!({"appliesTo":[{"text":"male"}]})),
    ] {
        let held = held_pressure(&a, id, 83, "2026-02-01T09:00:00Z").await?;
        range["high"] = json!({"value":90,"system":"http://unitsofmeasure.org","code":"mm[Hg]"});
        sqlx::query("update review_item set payload = jsonb_set(payload, '{observation,fhir,referenceRange}', $2) where id = $1")
            .bind(held).bind(json!([range])).execute(&a.rt.pool).await?;
        let path = format!("/review/{held}/recheck");
        let mut previews = Vec::new();
        for (birth, sex) in [("1980-01-01", "male"), ("2015-01-01", "female")] {
            sqlx::query("update profile set birth_date = $2::text::date, sex_at_birth = $3 where id = $1")
                .bind(profile)
                .bind(birth)
                .bind(sex)
                .execute(&a.rt.pool)
                .await?;
            for user in ["alex", "sam"] {
                let (status, result) = a.post(user, &path, None).await?;
                assert_eq!(status, StatusCode::OK, "{result}");
                previews.push(result);
            }
        }
        assert_ne!(previews[0], previews[2], "owner should see the {id} range change");
        assert_eq!(previews[1], previews[3], "caregiver saw the {id} range change");
    }
    Ok(())
}

#[tokio::test]
async fn fhir_recheck_compares_only_observations_the_reviewer_can_read() -> R {
    for (category, sensitive, added_scope) in [
        ("vital-signs", false, "read:vitals"),
        ("laboratory", true, "read:sensitive"),
    ] {
        for value in [83, 89] {
            let a = app().await?;
            let profile = a.family.profile("alex");
            let scopes: ownhealth_core::access::Scopes = ["read:summary", "read:labs", "read:records"]
                .into_iter()
                .map(String::from)
                .collect();
            ownhealth_core::access::set_grant(
                &mut *a.conn().await?,
                a.family.user("sam"),
                profile,
                "caregiver",
                Some(&scopes),
                Some(a.family.user("alex")),
                None,
            )
            .await?;
            let held = held_pressure(&a, "visible", 83, "2026-02-01T09:00:00Z").await?;
            let path = format!("/review/{held}/recheck");
            let (status, before) = a.post("sam", &path, None).await?;
            assert_eq!(status, StatusCode::OK, "{before}");
            assert_eq!(before["reasons"], json!([]), "{before}");
            // A new accepted measurement must not change the preview for a reader who cannot see it.
            let hidden = held_pressure(&a, "hidden", value, "2026-02-01T09:00:00Z").await?;
            let mut conn = a.conn().await?;
            let item = ownhealth_core::review::get_item(&mut conn, hidden)
                .await?
                .expect("hidden item");
            let mut observation = item.payload["observation"].clone();
            observation["category"] = json!(category);
            observation["sensitivity"] = if sensitive { json!(["mental_health"]) } else { json!([]) };
            observation["fhir"]["category"] = json!([{"coding": [{"code": category}]}]);
            sqlx::query("update review_item set payload = jsonb_set(payload, '{observation}', $2) where id = $1")
                .bind(hidden)
                .bind(observation)
                .execute(&mut *conn)
                .await?;
            drop(conn);
            let accepted = a
                .post("alex", &format!("/review/{hidden}/accept"), Some(json!({})))
                .await?;
            assert_eq!(accepted.0, StatusCode::OK, "{accepted:?}");
            let (status, after) = a.post("sam", &path, None).await?;
            assert_eq!(status, StatusCode::OK, "{after}");
            assert_eq!(before, after, "{category} sensitive={sensitive} value={value}");
            // Granting the missing scope makes the same comparison visible, including its classification.
            let mut scopes = scopes;
            scopes.insert(added_scope.into());
            ownhealth_core::access::set_grant(
                &mut *a.conn().await?,
                a.family.user("sam"),
                profile,
                "caregiver",
                Some(&scopes),
                Some(a.family.user("alex")),
                None,
            )
            .await?;
            let (status, shown) = a.post("sam", &path, None).await?;
            assert_eq!(status, StatusCode::OK, "{shown}");
            let reason = if value == 83 { "duplicate" } else { "conflict" };
            assert!(
                shown["reasons"].as_array().expect("reasons").contains(&json!(reason)),
                "{shown}"
            );
            assert_eq!(status_of(&a, held).await?, "open");
        }
    }
    Ok(())
}

#[tokio::test]
async fn cycle_373_review_list_batches_accepted_cycle_results_and_shares_visibility_rule() -> R {
    use anyhow::Context;
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::cycle_history::{CycleIntervalIn, add_interval};
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};
    use ownhealth_core::private_records::{CycleEntryIn, add_cycle_entry};
    use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let alex_user = a.family.user("alex");

    let cgm_bytes = b"date,glucose\n2026-09-01,105\n";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), cgm_bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-373-batch.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "text/csv",
                cgm_bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query(
        "update document set flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ensure_src(
        &mut tx,
        &SrcRef::New(SrcIn {
            profile_id: Some(alex),
            document_id: Some(cgm_doc.id),
            ..SrcIn::manual(Some(alex_user))
        }),
        Some(alex),
    )
    .await?;
    let manual_src = ensure_src(
        &mut tx,
        &SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(alex_user))
        }),
        Some(alex),
    )
    .await?;
    tx.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let perm = effective_permission(&mut tx, &Principal::session(alex_user, a.family.household_id), alex).await?;
    let vis_e1 = add_cycle_entry(
        &mut tx,
        &perm,
        &CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 9, 1).context("d1")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::Id(manual_src.clone()),
        "person",
    )
    .await?;
    let hid_e2 = add_cycle_entry(
        &mut tx,
        &perm,
        &CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 9, 2).context("d2")?,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::Id(cgm_src.clone()),
        "person",
    )
    .await?;
    let vis_i1 = add_interval(
        &mut tx,
        &perm,
        &CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 9, 1).context("s1")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 9, 3).context("e1")?),
            start_precision: Some("day".into()),
            end_precision: Some("day".into()),
            classification: Some("recorded".into()),
            sensitivity: vec![],
        },
        &SrcRef::Id(manual_src),
        "person",
    )
    .await?;
    let hid_i2 = add_interval(
        &mut tx,
        &perm,
        &CycleIntervalIn {
            profile_id: alex,
            start_on: chrono::NaiveDate::from_ymd_opt(2026, 9, 10).context("s2")?,
            end_on: Some(chrono::NaiveDate::from_ymd_opt(2026, 9, 13).context("e2")?),
            start_precision: Some("day".into()),
            end_precision: Some("day".into()),
            classification: Some("recorded".into()),
            sensitivity: vec![],
        },
        &SrcRef::Id(cgm_src),
        "person",
    )
    .await?;

    let mut accepted_items = Vec::new();
    for (record_kind, result_id) in [
        ("cycle_entry", vis_e1.id),
        ("cycle_entry", hid_e2.id),
        ("cycle_interval", vis_i1.id),
        ("cycle_interval", hid_i2.id),
    ] {
        let payload = serde_json::to_value(ownhealth_core::review::McpChange {
            draft: ownhealth_core::review::ChangeDraft {
                record_kind: record_kind.into(),
                op: ownhealth_core::review::ChangeOp::Add,
                target: None,
                reason: None,
                fields: None,
                based_on: Vec::new(),
            },
            category: "read:records".into(),
            sensitive: true,
            manage: false,
            checks: Vec::new(),
            previous_fields: serde_json::Map::new(),
            next_fields: None,
            required_documents: Vec::new(),
            replaces_note: None,
            unassessed_checks: None,
        })?;
        let item_id = create_item(
            &mut tx,
            &ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(alex),
                kind: ownhealth_core::review::MCP_CHANGE_KIND.into(),
                payload,
                ..ReviewItemIn::default()
            },
        )
        .await?;
        sqlx::query(
            "update review_item set status = 'accepted', decided_by = $1, decided_at = now(), result_ids = $2 where id = $3",
        )
        .bind(alex_user)
        .bind(vec![result_id])
        .bind(item_id)
        .execute(&mut *tx)
        .await?;
        accepted_items.push((item_id, result_id));
    }
    tx.commit().await?;

    // Grant sam Cycle read access (`read:records` + `read:sensitive`), WITHOUT `read:wearables`.
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories, granted_by) \
         values ($1, $2, 'caregiver', $3, $4) \
         on conflict (profile_id, user_id) do update set role = excluded.role, categories = excluded.categories",
    )
    .bind(alex)
    .bind(a.family.user("sam"))
    .bind(&["read:records", "read:sensitive"][..])
    .bind(alex_user)
    .execute(&a.rt.pool)
    .await?;

    // Sam sees only the visible cycle entry and interval result_ids; CGM-backed ones are omitted.
    let (s, sam_list) = a.get("sam", "/review?status=accepted&limit=50").await?;
    assert_eq!(s, StatusCode::OK, "{sam_list}");
    let sam_items = sam_list["items"].as_array().context("sam items")?;
    let sam_by_id: std::collections::HashMap<String, Value> = sam_items
        .iter()
        .filter_map(|v| Some((v["id"].as_str()?.to_string(), v.clone())))
        .collect();
    assert_eq!(
        sam_by_id[&accepted_items[0].0.to_string()]["result_ids"],
        json!([vis_e1.id])
    );
    assert_eq!(sam_by_id[&accepted_items[1].0.to_string()]["result_ids"], json!([]));
    assert_eq!(
        sam_by_id[&accepted_items[2].0.to_string()]["result_ids"],
        json!([vis_i1.id])
    );
    assert_eq!(sam_by_id[&accepted_items[3].0.to_string()]["result_ids"], json!([]));

    // Alex sees all four result_ids.
    let (s, alex_list) = a.get("alex", "/review?status=accepted&limit=50").await?;
    assert_eq!(s, StatusCode::OK, "{alex_list}");
    let alex_items = alex_list["items"].as_array().context("alex items")?;
    let alex_by_id: std::collections::HashMap<String, Value> = alex_items
        .iter()
        .filter_map(|v| Some((v["id"].as_str()?.to_string(), v.clone())))
        .collect();
    for (item_id, result_id) in &accepted_items {
        assert_eq!(alex_by_id[&item_id.to_string()]["result_ids"], json!([result_id]));
    }

    // Verify #373 architectural invariants:
    // (1) All three cycle visibility callers share `ownhealth_core::cycle_history`'s visibility helper.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("crates dir")?;
    let change_src = std::fs::read_to_string(root.join("ownhealth-mcp/src/tools/change.rs"))?;
    let cycle_src = std::fs::read_to_string(root.join("ownhealth-api/src/routes/cycle.rs"))?;
    let review_src = std::fs::read_to_string(root.join("ownhealth-api/src/routes/review.rs"))?;
    assert!(
        change_src.contains("CycleRecordSources::load"),
        "visible_cycle_result_ids must use shared ownhealth_core::cycle_history::CycleRecordSources::load"
    );
    assert!(
        cycle_src.contains("record_sources_visible") && cycle_src.contains("CycleRecordSources::load"),
        "routes/cycle.rs must use shared ownhealth_core::cycle_history visibility helpers"
    );
    // (2) Review list batches accepted cycle result_ids in one pass per (profile, kind) via CycleResultBatch.
    assert!(
        review_src.contains("CycleResultBatch::read"),
        "routes/review.rs list must batch accepted cycle result_ids via CycleResultBatch::read"
    );
    Ok(())
}

#[tokio::test]
async fn cycle_373_review_list_batches_only_returned_page_without_off_page_break_glass() -> R {
    use anyhow::Context;
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, WEARABLES_DOC_TYPE, create_document};
    use ownhealth_core::private_records::{CycleEntryIn, add_cycle_entry};
    use ownhealth_core::provenance::{SrcIn, SrcRef, ensure_src};

    let a = app().await?;
    let alex = a.family.profile("alex");
    let alex_user = a.family.user("alex");
    let sam_user = a.family.user("sam");

    let cgm_bytes = b"date,glucose\n2026-09-05,108\n";
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(alex), cgm_bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let cgm_doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some("cgm-373-offpage.csv"),
            doc_type: Some(WEARABLES_DOC_TYPE),
            ..NewDocument::upload(
                a.family.household_id,
                Some(alex),
                &sha,
                "text/csv",
                cgm_bytes.len() as i64,
            )
        },
    )
    .await?;
    sqlx::query(
        "update document set flags = flags || '{\"cgm_csv\": {\"vendor\": \"libreview\", \"readings\": 1}}' where id = $1",
    )
    .bind(cgm_doc.id)
    .execute(&mut *tx)
    .await?;
    let cgm_src = ensure_src(
        &mut tx,
        &SrcRef::New(SrcIn {
            profile_id: Some(alex),
            label: Some("cgm-373-offpage".into()),
            ..SrcIn::manual(Some(alex_user))
        }),
        Some(alex),
    )
    .await?;
    let cgm_obs = lane_i::obs(alex, "108", json!({"document_id": cgm_doc.id}));
    ownhealth_core::observations::commit_observation(
        &mut tx,
        &cgm_obs,
        &SrcRef::Id(cgm_src.clone()),
        ownhealth_core::observations::CommitOptions::new("person"),
    )
    .await?;
    let manual_src = ensure_src(
        &mut tx,
        &SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(alex_user))
        }),
        Some(alex),
    )
    .await?;
    tx.commit().await?;

    let mut tx = a.rt.pool.begin().await?;
    let perm = effective_permission(&mut tx, &Principal::session(alex_user, a.family.household_id), alex).await?;
    let cgm_old = add_cycle_entry(
        &mut tx,
        &perm,
        &CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 9, 5).context("d1")?,
            flow: Some("light".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::Id(cgm_src.clone()),
        "person",
    )
    .await?;
    let manual_mid = add_cycle_entry(
        &mut tx,
        &perm,
        &CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 9, 6).context("d2")?,
            flow: Some("medium".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::Id(manual_src),
        "person",
    )
    .await?;
    let cgm_new = add_cycle_entry(
        &mut tx,
        &perm,
        &CycleEntryIn {
            profile_id: alex,
            date: chrono::NaiveDate::from_ymd_opt(2026, 9, 7).context("d3")?,
            flow: Some("heavy".into()),
            pain: None,
            symptoms: vec![],
            note: None,
            sensitivity: vec![],
        },
        &SrcRef::Id(cgm_src),
        "person",
    )
    .await?;

    let mut item_ids = Vec::new();
    for (mins_ago, result_id) in [(3_i32, cgm_old.id), (2_i32, manual_mid.id), (1_i32, cgm_new.id)] {
        let payload = serde_json::to_value(ownhealth_core::review::McpChange {
            draft: ownhealth_core::review::ChangeDraft {
                record_kind: "cycle_entry".into(),
                op: ownhealth_core::review::ChangeOp::Add,
                target: None,
                reason: None,
                fields: None,
                based_on: Vec::new(),
            },
            category: "read:records".into(),
            sensitive: true,
            manage: false,
            checks: Vec::new(),
            previous_fields: serde_json::Map::new(),
            next_fields: None,
            required_documents: Vec::new(),
            replaces_note: None,
            unassessed_checks: None,
        })?;
        let item_id = create_item(
            &mut tx,
            &ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(alex),
                kind: ownhealth_core::review::MCP_CHANGE_KIND.into(),
                payload,
                ..ReviewItemIn::default()
            },
        )
        .await?;
        sqlx::query(
            "update review_item \
             set status = 'accepted', decided_by = $1, decided_at = now(), \
                 created_at = now() - ($4::int * interval '1 minute'), result_ids = $2 \
             where id = $3",
        )
        .bind(alex_user)
        .bind(vec![result_id])
        .bind(item_id)
        .bind(mins_ago)
        .execute(&mut *tx)
        .await?;
        item_ids.push(item_id);
    }
    tx.commit().await?;

    // Sam has Cycle review + labs access, and `read:wearables` ONLY via break-glass.
    sqlx::query(
        "insert into profile_grant (profile_id, user_id, role, categories, granted_by) \
         values ($1, $2, 'caregiver', $3, $4) \
         on conflict (profile_id, user_id) do update set role = excluded.role, categories = excluded.categories",
    )
    .bind(alex)
    .bind(sam_user)
    .bind(&["read:records", "read:sensitive", "read:labs"][..])
    .bind(alex_user)
    .execute(&a.rt.pool)
    .await?;
    let bg_id: Uuid = sqlx::query_scalar(
        "insert into break_glass_request \
         (profile_id, contact_user_id, categories, reason, requested_at, activates_at, owner_feed_at, activated_at, expires_at, status) \
         values ($1, $2, array['read:wearables'], 'Emergency review', now() - interval '2 minutes', \
                 now() - interval '1 minute', now() - interval '1 minute', now() - interval '1 minute', \
                 now() + interval '1 day', 'active') \
         returning id",
    )
    .bind(alex)
    .bind(sam_user)
    .fetch_one(&a.rt.pool)
    .await?;

    // Page returns only the middle manual item; cgm_new (skipped by offset) and cgm_old (past limit) are off-page.
    let (s, page) = a.get("sam", "/review?status=accepted&offset=1&limit=1").await?;
    assert_eq!(s, StatusCode::OK, "{page}");
    let items = page["items"].as_array().context("page items")?;
    assert_eq!(items.len(), 1, "{page}");
    assert_eq!(items[0]["id"], item_ids[1].to_string());
    assert_eq!(items[0]["result_ids"], json!([manual_mid.id]));

    let bg_audit: i64 = sqlx::query_scalar(
        "select count(*) from audit_event where action = 'break_glass.use' and resource_ids = array[$1::text]",
    )
    .bind(bg_id)
    .fetch_one(&a.rt.pool)
    .await?;
    let bg_notice: i64 = sqlx::query_scalar(
        "select count(*) from notification_outbox where kind = 'break_glass.use' and request_id = $1",
    )
    .bind(bg_id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(bg_audit, 0, "off-page CGM items must not record break_glass.use audit");
    assert_eq!(
        bg_notice, 0,
        "off-page CGM items must not record break_glass.use notice"
    );

    // Positive control: returning all 3 items includes the CGM-backed result_ids and records break_glass.use.
    let (s, full) = a.get("sam", "/review?status=accepted&limit=3").await?;
    assert_eq!(s, StatusCode::OK, "{full}");
    let full_items = full["items"].as_array().context("full items")?;
    assert_eq!(full_items.len(), 3, "{full}");
    assert_eq!(full_items[0]["result_ids"], json!([cgm_old.id]));
    assert_eq!(full_items[1]["result_ids"], json!([manual_mid.id]));
    assert_eq!(full_items[2]["result_ids"], json!([cgm_new.id]));

    let bg_audit_after: i64 = sqlx::query_scalar(
        "select count(*) from audit_event where action = 'break_glass.use' and resource_ids = array[$1::text]",
    )
    .bind(bg_id)
    .fetch_one(&a.rt.pool)
    .await?;
    let bg_notice_after: i64 = sqlx::query_scalar(
        "select count(*) from notification_outbox where kind = 'break_glass.use' and request_id = $1",
    )
    .bind(bg_id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(
        bg_audit_after, 1,
        "returned CGM items must record break_glass.use audit"
    );
    assert_eq!(
        bg_notice_after, 1,
        "returned CGM items must record break_glass.use notice"
    );
    Ok(())
}

/// Issue 378: the rows rederive held for review (`payload.held`) are lab results like the rows it
/// rewrote. A reader with read:labs sees each held row with the value it keeps, read now: a value an
/// older item saved (here a refused `97000`) never shows. A reviewer without read:labs keeps the item
/// but is told of no held row at all.
#[tokio::test]
async fn rederive_held_values_show_only_with_the_scopes_of_the_row() -> R {
    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    let src = ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")));
    let stored = ownhealth_core::observations::commit_observation(
        &mut tx,
        &lane_i::obs(profile_id, "97", json!({})),
        &ownhealth_core::provenance::SrcRef::New(src),
        ownhealth_core::observations::CommitOptions::new("person"),
    )
    .await?;
    tx.commit().await?;
    let held = json!({"old": stored.id.to_string(), "src": stored.src_id, "reason": "implausible",
                      "changed": {"value_canonical": ["97", "97000"]}});
    let id = item(
        &a,
        "alex",
        "rederive_diff",
        Some(json!({"rows": [], "held": [held]})),
        json!({}),
    )
    .await?;
    let (s, full) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::OK, "{full}");
    assert_eq!(
        full["payload"]["held"][0]["changed"]["value_canonical"],
        json!(["97", null]),
        "{full}"
    );
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(profile_id)
        .bind(&["read:summary"][..])
        .execute(&a.rt.pool)
        .await?;
    let (s, limited) = a.get("sam", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::OK, "{limited}");
    assert_eq!(
        limited["payload"]["held"],
        json!([]),
        "held rows named without read:labs: {limited}"
    );
    Ok(())
}

/// Issue 378 (CWE-200): a held row is named only to a reader who may read it. Alex is a caregiver on
/// Carmen, with read:labs and without read:sensitive: of Carmen's two held rows he is told of the
/// plain one, with its value, and of nothing about the sensitive one.
#[tokio::test]
async fn rederive_held_rows_name_only_what_the_reader_may_read() -> R {
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut tx = a.rt.pool.begin().await?;
    let mut stored = Vec::new();
    for (value, extra) in [("97", json!({})), ("98", json!({"sensitivity": ["sexual_health"]}))] {
        let src = ownhealth_core::provenance::SrcIn::manual(None);
        stored.push(
            ownhealth_core::observations::commit_observation(
                &mut tx,
                &lane_i::obs(carmen, value, extra),
                &ownhealth_core::provenance::SrcRef::New(src),
                ownhealth_core::observations::CommitOptions::new("person"),
            )
            .await?
            .id,
        );
    }
    tx.commit().await?;
    let held: Vec<Value> = stored
        .iter()
        .map(|id| json!({"old": id.to_string(), "reason": "implausible"}))
        .collect();
    let id = item(
        &a,
        "carmen",
        "rederive_diff",
        Some(json!({"rows": [], "held": held})),
        json!({}),
    )
    .await?;
    let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let shown: Vec<Value> = v["payload"]["held"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| h["old"].clone())
        .collect();
    assert_eq!(shown, [json!(stored[0].to_string())], "{v}");
    assert_eq!(
        v["payload"]["held"][0]["changed"]["value_canonical"],
        json!(["97", null]),
        "{v}"
    );
    assert!(!v.to_string().contains(&stored[1].to_string()), "{v}");
    Ok(())
}

/// Store a count of white or red cells for `who`, and give its id.
async fn cells(a: &App, who: &str, code: &str, labels: Value) -> anyhow::Result<Uuid> {
    let (name, group) = match code {
        "6690-2" => ("Leucocitos", "wbc"),
        "789-8" => ("Hematíes", "rbc"),
        _ => ("Leucocitos", "urine_wbc_hpf"),
    };
    let row = json!({"printed_name": name, "loinc": code, "alias_group": group, "sensitivity": labels,
                     "printed_unit": "/campo", "unit_ucum": "/[HPF]", "printed_ref_range": null, "ref_high": null,
                     "unit_canonical": null});
    let mut tx = a.rt.pool.begin().await?;
    let stored = ownhealth_core::observations::commit_observation(
        &mut tx,
        &lane_i::obs(a.family.profile(who), "12", row),
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(None)),
        ownhealth_core::observations::CommitOptions::new("person"),
    )
    .await?;
    tx.commit().await?;
    Ok(stored.id)
}

/// A result named because it may be of urine shows to who may read it: another reader sees no id, no name and no
/// group of it, and the test names tell of the other entry alone.
#[tokio::test]
async fn a_result_named_for_its_specimen_shows_only_to_who_may_read_it() -> R {
    use anyhow::Context;
    let a = app().await?;
    let plain = cells(&a, "carmen", "6690-2", json!([])).await?;
    let hidden = cells(&a, "carmen", "789-8", json!(["sexual_health"])).await?;
    let held = json!([{"old": plain, "reason": "specimen"}, {"old": hidden, "reason": "specimen"}]);
    let payload = json!({"rows": [], "held": held});
    let id = item(&a, "carmen", "rederive_diff", Some(payload), json!({})).await?;
    let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let held = v["payload"]["held"].as_array().context("held")?;
    assert_eq!(held.len(), 1, "{v}");
    assert_eq!(
        (&held[0]["old"], &held[0]["loinc"]),
        (&json!(plain), &json!("6690-2")),
        "{v}"
    );
    let named: Vec<&String> = v["payload"]["group_names"]
        .as_object()
        .context("names")?
        .keys()
        .collect();
    assert_eq!(named, ["wbc"], "{v}");
    for trace in [hidden.to_string().as_str(), "Hematíes", "Erythrocytes"] {
        assert!(!v.to_string().contains(trace), "{trace}: {v}");
    }
    Ok(())
}

/// One notice with a changed result, one whose new value was refused, one that may be of urine, and one that is both.
/// Each has its own name, code and test. Only a refused value leaves a pair of values.
#[tokio::test]
async fn a_notice_keeps_the_reason_of_each_result() -> R {
    use anyhow::Context;
    let a = app().await?;
    let mut ids = Vec::new();
    for code in ["6690-2", "5821-4", "789-8", "6690-2", "6690-2"] {
        ids.push(cells(&a, "alex", code, json!([])).await?);
    }
    let changed = json!({"loinc": ["6690-2", "5821-4"], "alias_group": ["wbc", "urine_wbc_hpf"]});
    let payload = json!({
        "rows": [{"old": ids[0], "new": ids[1], "changed": changed.clone()}],
        "held": [{"old": ids[2], "reason": "implausible"}, {"old": ids[3], "reason": "specimen"},
                 {"old": ids[4], "reason": "implausible"}, {"old": ids[4], "reason": "specimen"}]
    });
    let id = item(&a, "alex", "rederive_diff", Some(payload), json!({})).await?;
    let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (rows, held) = (&v["payload"]["rows"], &v["payload"]["held"]);
    assert_eq!(
        (&rows[0]["changed"], &rows[0]["loinc"]),
        (&changed, &json!("5821-4")),
        "{v}"
    );
    let told: Vec<Value> = held
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| {
            json!([
                h["old"],
                h["reason"],
                h["loinc"],
                h["alias_group"],
                h["printed_name"],
                h.get("changed").is_some()
            ])
        })
        .collect();
    assert_eq!(
        told,
        [
            json!([ids[2], "implausible", "789-8", "rbc", "Hematíes", true]),
            json!([ids[3], "specimen", "6690-2", "wbc", "Leucocitos", false]),
            json!([ids[4], "implausible", "6690-2", "wbc", "Leucocitos", true]),
            json!([ids[4], "specimen", "6690-2", "wbc", "Leucocitos", false]),
        ],
        "{v}"
    );
    let names = &v["payload"]["group_names"];
    assert_eq!(names["urine_wbc_hpf"]["en"], "Urine leukocytes per HPF", "{v}");
    for group in ["wbc", "rbc", "urine_wbc_hpf"] {
        let langs = names[group].as_object().context("languages")?;
        assert!(
            langs.len() == 7 && langs.values().all(|n| n.as_str().is_some_and(|n| !n.is_empty())),
            "{group}: {v}"
        );
    }
    let no_list = json!({"rows": [], "held": {"old": ids[3], "reason": "specimen"}});
    let id = item(&a, "alex", "rederive_diff", Some(no_list), json!({})).await?;
    let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!((s, v["payload"].get("held")), (StatusCode::OK, None), "{v}");
    Ok(())
}

/// Issue 432: a re-derivation that replaced a result with a version a reader of lab values may not
/// read (a recorded pregnancy left it unjudged and labelled) lists no entry for it: the link from
/// the result the reader saw to the labelled version would tell that a sensitive fact changed it.
/// A pair the reader can read in full is listed as before.
#[tokio::test]
async fn a_rederive_entry_never_links_a_result_to_a_version_the_reader_may_not_read() -> R {
    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let mut tx = a.rt.pool.begin().await?;
    let mut stored = Vec::new();
    for (value, extra) in [
        ("97", json!({"day": "2026-09-10"})),
        ("97", json!({"day": "2026-09-11", "sensitivity": ["reproductive"]})),
        ("98", json!({"day": "2026-09-12"})),
        ("98", json!({"day": "2026-09-13"})),
    ] {
        let src = ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")));
        stored.push(
            ownhealth_core::observations::commit_observation(
                &mut tx,
                &lane_i::obs(profile_id, value, extra),
                &ownhealth_core::provenance::SrcRef::New(src),
                ownhealth_core::observations::CommitOptions::new("person"),
            )
            .await?,
        );
    }
    tx.commit().await?;
    let [seen, labelled, before, after] = &stored[..] else {
        panic!("four rows");
    };
    let rows = json!([
        {"old": seen.id.to_string(), "new": labelled.id.to_string(), "src": seen.src_id,
         "changed": {"interpretation": ["N", null]}},
        {"old": before.id.to_string(), "new": after.id.to_string(), "src": before.src_id,
         "changed": {"loinc": [null, "13457-7"]}},
    ]);
    let id = item(
        &a,
        "alex",
        "rederive_diff",
        Some(json!({"rows": rows, "derivation_version": "synthetic"})),
        json!({}),
    )
    .await?;
    // a reader of lab values without read:sensitive
    sqlx::query("update profile_grant set role = 'caregiver', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(profile_id)
        .bind(&["read:summary", "read:labs"][..])
        .execute(&a.rt.pool)
        .await?;
    let (s, limited) = a.get("sam", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::OK, "{limited}");
    let text = limited["payload"].to_string();
    assert!(
        !text.contains(&seen.id.to_string()) && !text.contains(&labelled.id.to_string()),
        "the replacement link shows: {limited}"
    );
    // the control: the pair sam may read stays, with its change
    let listed = limited["payload"]["rows"].as_array().cloned().unwrap_or_default();
    assert_eq!(listed.len(), 1, "{limited}");
    assert_eq!(listed[0]["new"], after.id.to_string(), "{limited}");
    assert_eq!(listed[0]["changed"]["loinc"], json!([null, "13457-7"]), "{limited}");
    // the owner still sees both
    let (_, full) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(full["payload"]["rows"].as_array().map(Vec::len), Some(2), "{full}");
    Ok(())
}

#[tokio::test]
async fn rederive_diff_items_include_observation_and_document_detail() -> R {
    let a = app().await?;
    let profile_id = a.family.profile("alex");
    let doc_id = Uuid::new_v4();
    let blob_hash: Vec<u8> = vec![0x42; 32];
    sqlx::query(
        "insert into document (id, household_id, profile_id, blob_sha256, filename, mime, size_bytes, doc_type) \
         select $1, household_id, id, $2, 'synthetic_panel_alpha.pdf', 'application/pdf', 128, 'lab_report' \
         from profile where id = $3",
    )
    .bind(doc_id)
    .bind(&blob_hash)
    .bind(profile_id)
    .execute(&a.rt.pool)
    .await?;

    let mut tx = a.rt.pool.begin().await?;
    let obs = ownhealth_core::observations::ObservationIn {
        profile_id,
        category: "laboratory".into(),
        source_kind: "clinical".into(),
        printed_name: "Colesterol LDL sintético".into(),
        printed_value: "112".into(),
        printed_unit: Some("mg/dL".into()),
        printed_ref_range: Some("0 - 130".into()),
        printed_flag: None,
        value_num: Some(rust_decimal::Decimal::from(112)),
        value_cmp: None,
        value_text: None,
        value_code: None,
        method: None,
        ref_low: Some(rust_decimal::Decimal::ZERO),
        ref_high: Some(rust_decimal::Decimal::from(130)),
        ref_applies: None,
        ref_basis: None,
        specimen: None,
        loinc: None,
        alias_group: "unmapped:colesterol_ldl_sintetico".into(),
        unit_ucum: Some("mg/dL".into()),
        value_canonical: None,
        unit_canonical: None,
        interpretation: None,
        derivation_version: "test@0".into(),
        effective_at: chrono::DateTime::parse_from_rfc3339("2025-02-10T09:00:00Z")?,
        document_id: Some(doc_id),
        candidate_row_id: None,
        report_key: None,
        sensitivity: vec![],
        fhir: None,
    };
    let src = ownhealth_core::provenance::SrcIn::manual(Some(a.family.user("alex")));
    let mut opts = ownhealth_core::observations::CommitOptions::new("person");
    opts.reviewed_by = Some(a.family.user("alex"));
    ownhealth_core::observations::commit_observation(
        &mut tx,
        &obs,
        &ownhealth_core::provenance::SrcRef::New(src),
        opts,
    )
    .await?;
    tx.commit().await?;

    let (s, r) = a
        .post(
            "alex",
            "/aliases",
            Some(json!({
                "profile": "alex",
                "alias": "Colesterol LDL sintético",
                "alias_group": "ldl_c",
                "loinc": "13457-7",
            })),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["rederived"], 1, "{r}");

    let (s, listed) = a
        .get("alex", "/review?status=open&profile=alex&kind=rederive_diff")
        .await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    let items = listed["items"].as_array().expect("items array");
    assert_eq!(items.len(), 1, "{listed}");
    let rows = items[0]["payload"]["rows"].as_array().expect("rows array");
    assert_eq!(rows.len(), 1, "{listed}");
    let row = &rows[0];
    assert_eq!(row["printed_name"], "Colesterol LDL sintético", "{row}");
    assert_eq!(row["alias_group"], "ldl_c", "{row}");
    assert_eq!(row["document_id"], doc_id.to_string(), "{row}");
    assert_eq!(row["document_name"], "synthetic_panel_alpha.pdf", "{row}");
    assert_eq!(row["effective_at"], "2025-02-10T09:00:00Z", "{row}");
    assert_eq!(
        row["changed"]["alias_group"],
        json!(["unmapped:colesterol_ldl_sintetico", "ldl_c"]),
        "{row}"
    );
    assert_eq!(row["changed"]["loinc"], json!([null, "13457-7"]), "{row}");

    // GET /review/{id} must return the same enriched detail
    let item_id = items[0]["id"].as_str().expect("item id");
    let (s, single) = a.get("alex", &format!("/review/{item_id}")).await?;
    assert_eq!(s, StatusCode::OK, "{single}");
    assert_eq!(
        single["payload"]["rows"][0]["printed_name"], "Colesterol LDL sintético",
        "{single}"
    );
    assert_eq!(
        single["payload"]["rows"][0]["document_name"], "synthetic_panel_alpha.pdf",
        "{single}"
    );

    // a reviewer without read:labs keeps the item and its Dismiss, but not the saved lab values
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("sam"))
        .bind(profile_id)
        .bind(&["read:summary"][..])
        .execute(&a.rt.pool)
        .await?;
    let (s, limited) = a.get("sam", &format!("/review/{item_id}")).await?;
    assert_eq!(s, StatusCode::OK, "{limited}");
    let row = &limited["payload"]["rows"][0];
    assert!(row.is_object(), "{limited}");
    assert!(
        row.get("changed").is_none(),
        "saved lab values shown without read:labs: {row}"
    );
    assert!(row.get("printed_name").is_none(), "{row}");
    assert!(row.get("document_id").is_none(), "{row}");

    Ok(())
}

/// Carmen's glucose of 2026-05-12, sent with a range for women beside one for pregnancy (issue
/// 432), imported with or without `reviewed_ingest`: returns the document id.
async fn carmen_banded_glucose_doc(a: &App, tag: &str, reviewed_ingest: bool) -> anyhow::Result<Uuid> {
    let fam = &a.family;
    let carmen = fam.profile("carmen");
    let mgdl =
        |value: f64| json!({"value": value, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"});
    let glucose = json!({
        "resourceType": "Observation", "id": format!("synthetic-banded-glucose-{tag}"), "status": "final",
        "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category",
                                  "code": "laboratory"}]}],
        "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}]},
        "subject": {"reference": "Patient/carmen"},
        "effectiveDateTime": "2026-05-12T09:00:00+02:00",
        "valueQuantity": mgdl(95.0),
        "referenceRange": [
            {"low": mgdl(70.0), "high": mgdl(100.0),
             "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": "248152002"}]}]},
            {"high": mgdl(92.0),
             "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": "77386006"}],
                            "text": "Pregnancy"}]},
        ],
    });
    let patient = json!({"resourceType": "Patient", "id": "carmen", "name": [{"family": "Ortega", "given": ["Carmen"]}],
        "birthDate": "1955-01-30", "gender": "female"});
    let bytes = serde_json::to_vec(
        &json!({"resourceType": "Bundle", "id": format!("synthetic-banded-{tag}"), "type": "collection",
        "entry": [{"resource": patient}, {"resource": glucose}]}),
    )?;
    let sha =
        a.rt.blobs
            .put_bytes(ownhealth_core::blobs::BlobOwner::Profile(carmen), &bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_core::family::shared::lock_history(&mut tx, fam.household_id).await?;
    let filename = format!("synthetic-banded-{tag}.json");
    let doc = create_document(
        &mut tx,
        &NewDocument {
            filename: Some(&filename),
            ..NewDocument::upload(
                fam.household_id,
                Some(carmen),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    if reviewed_ingest {
        ownhealth_core::documents::mark_reviewed_ingest(&mut tx, doc.id).await?;
    }
    ownhealth_ingest_structured::fhir::import_fhir(&mut tx, &a.rt.blobs, doc.id).await?;
    tx.commit().await?;
    Ok(doc.id)
}

/// Carmen's glucose of 2026-05-12, sent with a range for women beside one for pregnancy (issue
/// 432), imported from a file held for review: the id of the item that holds it.
async fn carmen_held_glucose(a: &App) -> anyhow::Result<Uuid> {
    let doc_id = carmen_banded_glucose_doc(a, "held", true).await?;
    Ok(
        sqlx::query_scalar("select id from review_item where document_id = $1 and kind = 'candidate_row'")
            .bind(doc_id)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

/// A pregnancy on Carmen's profile from 2026-03-01: it covers [`carmen_held_glucose`]'s date.
async fn carmen_pregnancy(a: &App) -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let raw = json!({"start_on": "2026-03-01", "estimated_due_on": "2026-12-06"});
    let mut tx = a.rt.pool.begin().await?;
    log::add(
        &mut tx,
        kinds::PREGNANCY_EPISODE,
        a.family.profile("carmen"),
        raw.as_object().expect("object"),
        &[],
        &SrcRef::New(SrcIn::manual(None)),
        &WriteOptions::new("person", true),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Whether Alex may open every profile of the household with full rights of their own, or has the family's own grants
/// (Sam's profile with a summary only, Carmen's without sensitive records).
async fn alex_opens_every_profile(a: &App, all: bool) -> R {
    use ownhealth_core::access::{all_scopes, set_grant};
    let alex = a.family.user("alex");
    let every = all_scopes();
    let mut conn = a.rt.pool.acquire().await?;
    for (slug, role) in [("sam", "viewer"), ("carmen", "caregiver")] {
        let categories = all.then_some(&every);
        set_grant(&mut conn, alex, a.family.profile(slug), role, categories, None, None).await?;
    }
    Ok(())
}

/// The result of the job, the document and its row in the document list, as Alex reads them.
async fn import_as_alex_reads_it(a: &App, job: i64, document: Uuid) -> anyhow::Result<[Value; 3]> {
    let (s, jobs) = a.get("alex", &format!("/jobs?ids={job}")).await?;
    assert_eq!(s, StatusCode::OK, "{jobs}");
    let result = jobs["jobs"][0]["result"].clone();
    assert_eq!(result["document_id"], json!(document), "{jobs}");
    let (s, one) = a.get("alex", &format!("/documents/{document}")).await?;
    assert_eq!(s, StatusCode::OK, "{one}");
    let (s, list) = a.get("alex", "/profiles/alex/documents").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let row = list["items"]
        .as_array()
        .and_then(|rows| rows.iter().find(|d| d["id"] == json!(document)))
        .ok_or_else(|| anyhow::anyhow!("the list leaves the document out: {list}"))?
        .clone();
    Ok([result, one, row])
}

/// The job, the document and the document list: what each tells Alex of an import that owes no second reading.
async fn told_of_an_import(a: &App, job: i64, document: Uuid) -> anyhow::Result<[Value; 3]> {
    let [result, one, row] = import_as_alex_reads_it(a, job, document).await?;
    for (place, shown) in [("the document", &one), ("the document list", &row)] {
        assert_eq!(shown.get("reading"), None, "{place} owes a reading: {shown}");
        assert!(shown["flags"].get("import").is_some(), "{place}: {shown}");
    }
    Ok([result, one["flags"].clone(), row["flags"].clone()])
}

/// Who opens every profile reads how many entries were skipped: `by_job` in the job, and `by_document` in the document
/// and in the document list. The two differ once the document was read a second time. The number of entries that were
/// read stays the same.
async fn assert_shows_the_breakdown(a: &App, job: i64, document: Uuid, by_job: i64, by_document: i64) -> R {
    let [result, one, row] = told_of_an_import(a, job, document).await?;
    let read = |told: &Value| -> Option<i64> {
        ["accepted", "queued", "skipped"]
            .iter()
            .map(|count| told[*count].as_i64())
            .sum()
    };
    for (place, told, skipped) in [
        ("the job", &result, by_job),
        ("the document", &one["import"], by_document),
        ("the document list", &row["import"], by_document),
    ] {
        assert!(told["accepted"].is_i64() && told["queued"].is_i64(), "{place}: {told}");
        assert_eq!(
            read(told),
            read(&result),
            "{place} counts other entries: {told} {result}"
        );
        assert_eq!(told["skipped"], json!(skipped), "{place}: {told}");
        let reason = (skipped > 0).then_some(skipped);
        assert_eq!(told["reasons"]["duplicate"].as_i64(), reason, "{place}: {told}");
    }
    Ok(())
}

/// Issue 631: what the import of `later` tells Alex, who may not open every profile, before and after `earlier` moves
/// to Lucía's profile and Alex loses that one. Without `earlier` nothing moves.
/// The move makes OwnHealth read `later` a second time when `read_again` is there (#683). It holds how many entries the
/// import skipped, and how many the second reading skips. Then the answers while that reading waits come too.
async fn told_of_a_structured_import(
    kind: &str,
    name: &str,
    earlier: Option<&[u8]>,
    later: &[u8],
    read_again: Option<(i64, i64)>,
) -> anyhow::Result<(Vec<String>, Option<[Value; 3]>)> {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    // the person the C-CDA sample is about; the other files are made for the same one
    sqlx::query("update profile set display_name = 'Isabella Jones', birth_date = '2005-05-01' where id = $1")
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let import = async |filename: String, bytes: &[u8]| -> anyhow::Result<(i64, Uuid)> {
        let (s, v) = a
            .upload("alex", &[("profile", "alex")], &[(filename.as_str(), bytes)])
            .await?;
        assert_eq!(s, StatusCode::OK, "{kind}: {v}");
        let job = v["items"][0]["job_id"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("{kind}: no job: {v}"))?;
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&[kind.to_string()])).await?;
        let (state, document): (String, Option<Uuid>) =
            sqlx::query_as("select state, (result->>'document_id')::uuid from job where id = $1 and kind = $2")
                .bind(job)
                .bind(kind)
                .fetch_one(&a.rt.pool)
                .await?;
        assert_eq!(state, "done", "{kind}: {filename}");
        Ok((job, document.ok_or_else(|| anyhow::anyhow!("{kind}: no document"))?))
    };
    let moved = match earlier {
        Some(bytes) => Some(import(format!("earlier-{name}"), bytes).await?.1),
        None => None,
    };
    let (job, document) = import(name.to_string(), later).await?;
    let skipped: i64 = sqlx::query_scalar("select (result->>'skipped')::bigint from job where id = $1")
        .bind(job)
        .fetch_one(&a.rt.pool)
        .await?;
    // positive control: only the earlier file makes the import skip something
    assert_eq!(skipped > 0, moved.is_some(), "{kind}: {skipped} skipped");
    let mut told = Vec::from(told_of_an_import(&a, job, document).await?);
    alex_opens_every_profile(&a, true).await?;
    assert_shows_the_breakdown(&a, job, document, skipped, skipped).await?;
    let mut waiting = None;
    if let Some(moved) = moved {
        let to = Some(json!({"profile": "lucia"}));
        let (s, v) = a.post("alex", &format!("/documents/{moved}/assign"), to).await?;
        assert_eq!(s, StatusCode::OK, "{kind}: {v}");
        let mut by_document = skipped;
        if let Some((by_job, again)) = read_again {
            assert_eq!(skipped, by_job, "{kind}: the import");
            alex_opens_every_profile(&a, false).await?;
            waiting = Some(import_as_alex_reads_it(&a, job, document).await?);
            ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&[kind.to_string()])).await?;
            alex_opens_every_profile(&a, true).await?;
            by_document = again;
        }
        // the earlier file still opens to Alex, on Lucía's profile
        assert_shows_the_breakdown(&a, job, document, skipped, by_document).await?;
    }
    alex_opens_every_profile(&a, false).await?;
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("lucia"))
        .execute(&a.rt.pool)
        .await?;
    if let Some(moved) = moved {
        let (s, v) = a.get("alex", &format!("/documents/{moved}")).await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "{kind}: {v}");
    }
    told.extend(told_of_an_import(&a, job, document).await?);
    let told = told
        .iter()
        .map(ids_and_instants_normalized)
        .collect::<Result<Vec<_>, _>>()?;
    Ok((told, waiting))
}

/// The breakdown needs a profile that the reader manages and their own full rights on every profile: a reader who
/// manages none, and one whose rights on a profile are for an emergency, read the total alone.
#[tokio::test]
async fn i631_the_breakdown_needs_a_managed_profile_and_own_rights() -> R {
    use ownhealth_core::access::all_scopes;
    let a = app().await?;
    let counts = |document: &str| json!({"document_id": document, "accepted": 1, "queued": 2, "skipped": 40, "reasons": {"duplicate": 40}});
    let document: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, filename, mime, size_bytes, flags) \
         values ($1, $2, decode($3, 'hex'), 'bundle.json', 'application/fhir+json', 3, $4) returning id",
    )
    .bind(a.family.household_id)
    .bind(a.family.profile("alex"))
    .bind(ownhealth_core::ids::token_hex(32))
    .bind(json!({"import": counts("d")}))
    .fetch_one(&a.rt.pool)
    .await?;
    let job: i64 = sqlx::query_scalar(
        "insert into job (kind, state, payload, result) values ('import.fhir_bundle', 'done', $1, $2) returning id",
    )
    .bind(json!({"profile_id": a.family.profile("alex"), "filename": "bundle.json"}))
    .bind(counts(&document.to_string()))
    .fetch_one(&a.rt.pool)
    .await?;
    let every = Vec::from_iter(all_scopes());
    // every right on every profile: (role on Alex's own, role on Lucía's, Carmen's only in an emergency)
    for (own, lucia, emergency, breakdown) in [
        ("owner", "guardian", false, true),
        ("viewer", "guardian", false, true),
        ("viewer", "viewer", false, false),
        ("owner", "guardian", true, false),
    ] {
        alex_opens_every_profile(&a, true).await?;
        for (slug, role, break_glass) in [
            ("alex", own, false),
            ("lucia", lucia, false),
            ("carmen", "caregiver", emergency),
        ] {
            sqlx::query(
                "update profile_grant set role = $3, categories = $4, break_glass = $5, \
                 expires_at = case when $5 then now() + interval '14 days' end where user_id = $1 and profile_id = $2",
            )
            .bind(a.family.user("alex"))
            .bind(a.family.profile(slug))
            .bind(role)
            .bind(&every)
            .bind(break_glass)
            .execute(&a.rt.pool)
            .await?;
        }
        let case = format!("{own} of Alex, {lucia} of Lucía, emergency on Carmen: {emergency}");
        let [result, one, row] = told_of_an_import(&a, job, document).await?;
        for (place, told) in [
            ("the job", &result),
            ("the document", &one["import"]),
            ("the document list", &row["import"]),
        ] {
            if breakdown {
                assert_eq!(told["skipped"], json!(40), "{case}: {place}: {told}");
            } else {
                let told = (&told["total"], told.get("skipped"), &told["reasons"]);
                assert_eq!(told, (&json!(43), None, &json!({})), "{case}: {place}");
            }
        }
    }
    Ok(())
}

/// To who may not open every profile the file reads the same with an earlier one as without any, before that one
/// leaves the profile and after. While a second reading waits (`read_again`), the file says so and tells no count but
/// its total.
async fn assert_tells_of_no_earlier_file(
    kind: &str,
    name: &str,
    earlier: &[u8],
    later: &[u8],
    read_again: Option<(i64, i64)>,
) -> R {
    let (with, waiting) = told_of_a_structured_import(kind, name, Some(earlier), later, read_again).await?;
    let (without, _) = told_of_a_structured_import(kind, name, None, later, read_again).await?;
    let places = [
        "the job, before the move",
        "the document, before the move",
        "the document list, before the move",
        "the job, after the move",
        "the document, after the move",
        "the document list, after the move",
    ];
    assert_eq!((with.len(), without.len()), (places.len(), places.len()), "{kind}");
    // every place that differs, not only the first
    let tell: Vec<&str> = places
        .into_iter()
        .zip(with.iter().zip(&without))
        .filter(|(_, (with, without))| with != without)
        .map(|(place, _)| place)
        .collect();
    assert!(
        tell.is_empty(),
        "{kind}: an earlier file shows in {tell:?}: {with:#?} without it: {without:#?}"
    );
    assert_eq!(waiting.is_some(), read_again.is_some(), "{kind}");
    if let (Some([result, one, row]), Some((by_job, again))) = (waiting, read_again) {
        // the import stored what the second reading skips
        let total = by_job + again;
        let alone = json!({"document_id": result["document_id"], "total": total, "reasons": {}});
        assert_eq!(result, alone, "{kind}: the job, while the reading waits");
        for (place, shown) in [("the document", &one), ("the document list", &row)] {
            assert_eq!(
                shown["reading"], "queued",
                "{kind}: {place}, while the reading waits: {shown}"
            );
            assert_eq!(
                shown["flags"].get("import"),
                None,
                "{kind}: {place}, while the reading waits"
            );
            let apple = &shown["flags"]["apple_health"];
            // the details count the samples and the clinical records apart
            let read = apple["total"].as_i64().zip(apple["clinical_records"].as_i64());
            let read = read.map(|(samples, records)| samples + records);
            assert_eq!(
                (read, apple.get("samples"), apple.get("duplicates")),
                (Some(total), None, None),
                "{kind}: {place}, while the reading waits"
            );
        }
    }
    Ok(())
}

/// One of the repeated resources is saved and the other waits for review: the second import skips both.
#[tokio::test]
async fn i631_a_fhir_import_tells_nothing_of_a_file_that_left_the_profile() -> R {
    let condition = |id: &str, code: &str, text: &str| {
        json!({"resource": {"resourceType": "Condition", "id": id,
            "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
            "verificationStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
            "code": {"coding": [{"system": "http://snomed.info/sct", "code": code, "display": text}]},
            "subject": {"reference": "Patient/alex"}, "onsetDateTime": "2019-04"}})
    };
    // names the person the file is about and the system that sent it, so both files have one issuer
    let patient = json!({"resource": {"resourceType": "Patient", "id": "alex",
        "identifier": [{"system": "urn:example:records", "value": "synthetic-631"}],
        "name": [{"text": "Isabella Jones"}], "birthDate": "2005-05-01"}});
    let claim = json!({"resource": {"resourceType": "ExplanationOfBenefit", "id": "eob-1", "status": "active", "use": "claim"}});
    let bundle = |entry: &Value| json!({"resourceType": "Bundle", "type": "collection", "entry": entry}).to_string();
    let asthma = condition("asthma", "195967001", "Asthma");
    let earlier = bundle(&json!([patient, asthma, claim]));
    let later = bundle(&json!([
        patient,
        asthma,
        claim,
        condition("migraine", "37796009", "Migraine")
    ]));
    assert_tells_of_no_earlier_file(
        "import.fhir_bundle",
        "bundle.json",
        earlier.as_bytes(),
        later.as_bytes(),
        None,
    )
    .await
}

/// What the import of `sent` tells Alex, who may not open every file, and its stored counts (accepted, queued, skipped).
/// `earlier` is an entry that another file brought before, and whether a person withdrew it since.
async fn told_after_a_withdrawal(
    sent: &str,
    earlier: Option<(&str, bool)>,
) -> anyhow::Result<(Vec<String>, (i64, i64, i64))> {
    ownhealth_ingest_structured::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    sqlx::query("update profile set display_name = 'Isabella Jones', birth_date = '2005-05-01' where id = $1")
        .bind(alex)
        .execute(&a.rt.pool)
        .await?;
    let import = async |filename: &str, bytes: &str| -> anyhow::Result<i64> {
        let files = [(filename, bytes.as_bytes())];
        let (s, v) = a.upload("alex", &[("profile", "alex")], &files).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        let kinds = ["import.fhir_bundle".to_string()];
        ownhealth_core::jobs::drain(&a.rt.job_context(), "core", 5, Some(&kinds)).await?;
        v["items"][0]["job_id"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("no job: {v}"))
    };
    if let Some((bytes, withdrawn)) = earlier {
        import("earlier.json", bytes).await?;
        let stored: Uuid = sqlx::query_scalar("select id from condition where profile_id = $1 and status = 'current'")
            .bind(alex)
            .fetch_one(&a.rt.pool)
            .await?;
        if withdrawn {
            let mut c = a.conn().await?;
            ownhealth_core::records::retract_record(&mut c, "condition", stored, "entered by mistake").await?;
        }
    }
    let job = import("later.json", sent).await?;
    let (document, accepted, queued, skipped): (Uuid, i64, i64, i64) = sqlx::query_as(
        "select (result->>'document_id')::uuid, (result->>'accepted')::bigint, (result->>'queued')::bigint, \
         (result->>'skipped')::bigint from job where id = $1 and state = 'done'",
    )
    .bind(job)
    .fetch_one(&a.rt.pool)
    .await?;
    let told = told_of_an_import(&a, job, document).await?;
    assert!(told[0]["total"].is_i64(), "{told:?}");
    let told: anyhow::Result<Vec<String>> = told.iter().map(ids_and_instants_normalized).collect();
    Ok((told?, (accepted, queued, skipped)))
}

/// Issue 684: a file reads the same to who may not open every file, whether its entry is new, on file or withdrawn by
/// a person: one total, and no reason that tells the three apart.
#[tokio::test]
async fn i684_an_import_tells_nothing_of_a_withdrawn_entry() -> R {
    let bundle = |onset: &str| {
        json!({"resourceType": "Bundle", "type": "collection", "entry": [
            {"resource": {"resourceType": "Patient", "id": "alex",
                "identifier": [{"system": "urn:example:records", "value": "synthetic-684"}],
                "name": [{"text": "Isabella Jones"}], "birthDate": "2005-05-01"}},
            {"resource": {"resourceType": "Condition", "id": "asthma",
                "clinicalStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-clinical", "code": "active"}]},
                "verificationStatus": {"coding": [{"system": "http://terminology.hl7.org/CodeSystem/condition-ver-status", "code": "confirmed"}]},
                "code": {"coding": [{"system": "http://snomed.info/sct", "code": "195967001", "display": "Asthma"}]},
                "subject": {"reference": "Patient/alex"}, "onsetDateTime": onset}},
        ]})
    };
    let first = bundle("2019-04").to_string();
    // the same entry in a file of its own
    let mut again = bundle("2019-04");
    again["id"] = json!("again");
    for (sent, met) in [(again, (0, 0, 1)), (bundle("2019-05"), (0, 1, 0))] {
        let sent = sent.to_string();
        let (new, counts) = told_after_a_withdrawal(&sent, None).await?;
        assert_eq!(counts, (1, 0, 0), "positive control: a new entry is stored");
        for withdrawn in [false, true] {
            let (told, counts) = told_after_a_withdrawal(&sent, Some((first.as_str(), withdrawn))).await?;
            assert_eq!(counts, met, "withdrawn: {withdrawn}: the stored counts");
            assert_eq!(
                told, new,
                "withdrawn: {withdrawn}: the import tells of the earlier entry"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn i631_a_ccda_import_tells_nothing_of_a_file_that_left_the_profile() -> R {
    let path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/ccda/history-and-physical.xml");
    let earlier = std::fs::read(&path)?;
    let mut later = earlier.clone();
    later.extend_from_slice(b"\n<!-- exported again -->\n");
    assert_tells_of_no_earlier_file(ownhealth_ingest_structured::ccda::JOB, "hp.xml", &earlier, &later, None).await
}

/// An Apple Health export of `days` days and these clinical records, for the person of [`told_of_a_structured_import`].
fn apple_health_export(days: i64, clinical: &[Value]) -> anyhow::Result<Vec<u8>> {
    use ownhealth_ingest_structured::apple_health::synthetic::{ExportSpec, write_export_to};
    let mut buf = std::io::Cursor::new(Vec::new());
    let spec = ExportSpec {
        days,
        birth_date: chrono::NaiveDate::from_ymd_opt(2005, 5, 1).unwrap_or_default(),
        clinical: clinical.to_vec(),
        ..ExportSpec::default()
    };
    write_export_to(&mut buf, &spec)?;
    Ok(buf.into_inner())
}

/// The later export holds the days of the earlier one and two more. Its import stores 73 samples and skips 108. When the
/// earlier export leaves, the second reading stores those 108 and skips the 73.
#[tokio::test]
async fn i631_an_apple_health_import_tells_nothing_of_a_file_that_left_the_profile() -> R {
    assert_tells_of_no_earlier_file(
        "import.apple_health",
        "export.zip",
        &apple_health_export(3, &[])?,
        &apple_health_export(5, &[])?,
        Some((108, 73)),
    )
    .await
}

/// The same exports with clinical records: two that both hold, and one that only the later export has. The second
/// reading counts all three again, so the document keeps the total of 184 entries that its import had. The import skips
/// the two shared records with the 108 samples. The second reading skips the third one with the 73.
#[tokio::test]
async fn i685_the_total_of_an_apple_health_export_stays_when_it_is_read_again() -> R {
    let shared = ownhealth_ingest_structured::apple_health::synthetic::demo_clinical("Alex");
    let mut later = shared.clone();
    let mut result = shared[0].clone();
    result["id"] = json!("ah-alex-ferritin-july");
    result["effectiveDateTime"] = json!("2026-07-02T08:15:00+02:00");
    later.push(result);
    assert_tells_of_no_earlier_file(
        "import.apple_health",
        "export.zip",
        &apple_health_export(3, &shared)?,
        &apple_health_export(5, &later)?,
        Some((110, 74)),
    )
    .await
}

/// An answer as text with every id (a uuid, a source id) and instant replaced: two scenarios on two
/// databases differ in nothing else. The `seen` of a card goes with them, as a check it covers can name an id.
fn ids_and_instants_normalized(v: &Value) -> anyhow::Result<String> {
    let uuid = regex::Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")?;
    let src = regex::Regex::new(r#""src_[^"]*""#)?;
    let instant = regex::Regex::new(
        r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?(Z|[+-][0-9]{2}:[0-9]{2})",
    )?;
    let text = uuid.replace_all(&v.to_string(), "<uuid>").into_owned();
    let text = src.replace_all(&text, "\"<src>\"").into_owned();
    let text = instant.replace_all(&text, "<instant>").into_owned();
    let seen = regex::Regex::new(r#""v1:[0-9a-f]{64}""#)?;
    Ok(seen.replace_all(&text, "\"<seen>\"").into_owned())
}

/// Carmen's glucose of 2026-05-12, accepted and judged on the range for women: its id.
async fn carmen_stored_glucose(a: &App) -> anyhow::Result<Uuid> {
    let held = carmen_held_glucose(a).await?;
    let mut tx = a.rt.pool.begin().await?;
    let ids = ownhealth_core::review::accept(&mut tx, held, a.family.user("alex"), None).await?;
    tx.commit().await?;
    Ok(ids[0])
}

/// Every answer about Carmen's results that Alex reads, exactly as sent: ids, times and order
/// included.
async fn carmen_as_alex_reads(a: &App, group: &str) -> anyhow::Result<Vec<(String, Value)>> {
    let mut out = Vec::new();
    for uri in [
        "/profiles/carmen/observations".to_string(),
        format!("/profiles/carmen/trend?code={group}&window=all"),
        "/profiles/carmen/timeline?types=lab".to_string(),
        "/review?profile=carmen".to_string(),
    ] {
        let (s, v) = a.get("alex", &uri).await?;
        assert_eq!(s, StatusCode::OK, "{uri}: {v}");
        out.push((uri, v));
    }
    Ok(out)
}

/// Issue 517: Alex, Carmen's caregiver without read:sensitive, reads her results before a pregnancy
/// is recorded, while it is, and once it is retracted, each time after every queued re-derivation
/// has run. The answers are identical with their ids and times left in: a result that changed its id
/// would tell him that something private did. With read:sensitive the same result, under the same
/// id, reads unassessed while the pregnancy covers it.
#[tokio::test]
async fn a_pregnancy_gives_no_result_a_new_id_a_lab_reader_could_see() -> R {
    use ownhealth_core::health_log::{self as log, kinds};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let lab = ["read:summary", "read:labs"];
    let full = ["read:summary", "read:labs", "read:sensitive"];
    alex_on_carmen(&a, &lab).await?;
    let id = carmen_stored_glucose(&a).await?;
    let group: String = sqlx::query_scalar("select alias_group from observation where id = $1")
        .bind(id)
        .fetch_one(&a.rt.pool)
        .await?;
    let settle = async || -> R {
        let mut tx = a.rt.pool.begin().await?;
        ownhealth_normalize::rederive(&mut tx, Some(carmen), None).await?;
        tx.commit().await?;
        Ok(())
    };
    // the flag of the result as a reader with read:sensitive is shown it, under its first id
    let sensitive_flag = async || -> anyhow::Result<Value> {
        alex_on_carmen(&a, &full).await?;
        let (s, v) = a.get("alex", "/profiles/carmen/observations").await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        alex_on_carmen(&a, &lab).await?;
        let row = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["id"] == json!(id))
            .unwrap_or_else(|| panic!("the result kept its id: {v}"));
        Ok(row["interpretation"].clone())
    };
    settle().await?;
    let before = carmen_as_alex_reads(&a, &group).await?;
    assert_eq!(before[0].1["items"][0]["id"], json!(id), "{}", before[0].1);
    assert_eq!(sensitive_flag().await?, json!("N"));

    carmen_pregnancy(&a).await?;
    settle().await?;
    assert_eq!(
        carmen_as_alex_reads(&a, &group).await?,
        before,
        "recording the pregnancy changed what a lab reader sees"
    );
    assert_eq!(sensitive_flag().await?, Value::Null, "judged although pregnant");

    let mut tx = a.rt.pool.begin().await?;
    let episode: Uuid =
        sqlx::query_scalar("select id from pregnancy_episode where profile_id = $1 and status = 'current'")
            .bind(carmen)
            .fetch_one(&mut *tx)
            .await?;
    log::retract(&mut tx, kinds::PREGNANCY_EPISODE, carmen, episode, "synthetic").await?;
    tx.commit().await?;
    settle().await?;
    assert_eq!(
        carmen_as_alex_reads(&a, &group).await?,
        before,
        "retracting the pregnancy changed what a lab reader sees"
    );
    assert_eq!(sensitive_flag().await?, json!("N"));
    Ok(())
}

/// Issue 517: the timeline counts a flagged result for a reader with read:sensitive, but not while a
/// recorded pregnancy leaves it unassessed.
#[tokio::test]
async fn the_timeline_counts_no_flag_a_recorded_pregnancy_leaves_unassessed() -> R {
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    alex_on_carmen(&a, &["read:summary", "read:labs", "read:sensitive"]).await?;
    let mut tx = a.rt.pool.begin().await?;
    let n = ownhealth_normalize::normalize_row(
        &mut tx,
        &ownhealth_normalize::RowIn {
            profile_id: carmen,
            printed_name: "Hemoglobina",
            printed_value: "11,5",
            printed_unit: Some("g/dL"),
            printed_range: Some("Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0"),
            printed_flag: None,
            timing: EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339("2026-05-12T09:00:00+02:00")?),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    assert_eq!(n.observation.interpretation.as_deref(), Some("L"));
    commit_observation(
        &mut tx,
        &n.observation,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    tx.commit().await?;
    let uri = "/profiles/carmen/timeline?types=lab";
    let (s, before) = a.get("alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{before}");
    carmen_pregnancy(&a).await?;
    let (s, during) = a.get("alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{during}");
    // the one draw says "1 flagged" before, and nothing during
    assert_ne!(before, during, "the pregnancy left the flag counted: {during}");
    // the control: a reader who sees no judgement of it is shown what the pregnancy's reader is
    alex_on_carmen(&a, &["read:summary", "read:labs"]).await?;
    let (s, lab) = a.get("alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{lab}");
    assert_eq!(during, lab);
    Ok(())
}

/// Issue 517: a flag the source sent stands where a pregnancy leaves a result unassessed, even when
/// the general range stored another one: the timeline counts it then, as the results list shows it.
#[tokio::test]
async fn the_timeline_counts_the_flag_a_source_sent_for_a_result_a_pregnancy_covers() -> R {
    use ownhealth_core::observations::{BoundsSource, CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    alex_on_carmen(&a, &["read:summary", "read:labs", "read:sensitive"]).await?;
    let mut tx = a.rt.pool.begin().await?;
    let mut n = ownhealth_normalize::normalize_row(
        &mut tx,
        &ownhealth_normalize::RowIn {
            profile_id: carmen,
            printed_name: "Hemoglobina",
            printed_value: "13,0",
            printed_unit: Some("g/dL"),
            printed_range: Some("Mujeres: 12,0-16,0; 3er trimestre: 9,0-12,5"),
            printed_flag: None,
            timing: EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339("2026-05-12T09:00:00+02:00")?),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    // stored as a FHIR result is whose source flagged it for her pregnancy
    n.observation.printed_flag = Some("H".into());
    let basis = n.observation.ref_basis.as_mut().expect("a lab row has a basis");
    basis.source = BoundsSource::Received;
    basis.pregnancy_range_sent = true;
    assert_eq!(n.observation.interpretation.as_deref(), Some("N"));
    commit_observation(
        &mut tx,
        &n.observation,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    tx.commit().await?;
    let uri = "/profiles/carmen/timeline?types=lab";
    let (s, before) = a.get("alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{before}");
    carmen_pregnancy(&a).await?;
    let (s, during) = a.get("alex", uri).await?;
    assert_eq!(s, StatusCode::OK, "{during}");
    assert_ne!(before, during, "the sent flag is not counted: {during}");
    let (s, list) = a.get("alex", "/profiles/carmen/observations").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list["items"][0]["interpretation"], json!("H"), "{list}");
    Ok(())
}

/// Issue 517: the rows an agent proposes are shown by the rule of every held result. Without
/// read:sensitive a row a band for pregnancy could judge reads unassessed, the same with and without
/// a recorded pregnancy. With it, the row reads unassessed only where the pregnancy covers its date.
#[tokio::test]
async fn a_proposed_row_is_shown_with_the_pregnancy_applied() -> R {
    use ownhealth_core::observations::EffectiveTiming;
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let mut rows = Vec::new();
    for at in ["2026-05-12T00:00:00Z", "2025-05-12T00:00:00Z"] {
        let n = ownhealth_normalize::normalize_row(
            &mut c,
            &ownhealth_normalize::RowIn {
                profile_id: carmen,
                printed_name: "Hemoglobina",
                printed_value: "11,5",
                printed_unit: Some("g/dL"),
                printed_range: Some("Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0"),
                printed_flag: None,
                timing: EffectiveTiming::unspecified(chrono::DateTime::parse_from_rfc3339(at)?),
                lang: "es",
                specimen: None,
                provider: None,
                loinc: None,
                method: None,
                document_id: None,
            },
        )
        .await?;
        assert_eq!(n.observation.interpretation.as_deref(), Some("L"));
        rows.push(json!({"observation": serde_json::to_value(&n.observation)?,
            "checks": serde_json::to_value(&n.checks)?}));
    }
    let id = create_item(
        &mut c,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(carmen),
            kind: "agent_proposal".into(),
            payload: json!({"kind": "observations", "rows": rows}),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    drop(c);
    let shown = async |scopes: &[&str]| -> anyhow::Result<Value> {
        alex_on_carmen(&a, scopes).await?;
        let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        Ok(v)
    };
    let flags = |v: &Value| [0, 1].map(|i| v["payload"]["rows"][i]["observation"]["interpretation"].clone());
    let lab = ["read:summary", "read:labs"];
    let full = ["read:summary", "read:labs", "read:sensitive"];
    let lab_before = shown(&lab).await?;
    assert_eq!(flags(&lab_before), [Value::Null, Value::Null], "{lab_before}");
    assert!(!lab_before.to_string().contains("assumed_not_pregnant"), "{lab_before}");
    assert_eq!(flags(&shown(&full).await?), [json!("L"), json!("L")]);
    carmen_pregnancy(&a).await?;
    assert_eq!(shown(&lab).await?, lab_before, "the proposal tells the pregnancy apart");
    let during = shown(&full).await?;
    assert_eq!(flags(&during), [Value::Null, json!("L")], "{during}");
    let covered = &during["payload"]["rows"][0];
    assert_eq!(covered["observation"]["ref_low"], Value::Null, "{covered}");
    let range: Vec<&Value> = covered["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|check| check["name"] == "range")
        .map(|check| &check["reason"])
        .collect();
    assert_eq!(range, [&json!("range_parse")], "{covered}");
    Ok(())
}

/// Issue 550: the card of a proposed result names a matching accepted one only to a reviewer who may read
/// it, also when the proposal is from before the match was kept apart, or the match became sensitive since.
#[tokio::test]
async fn a_proposed_row_names_a_match_only_to_who_may_read_it() -> R {
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let n = ownhealth_normalize::normalize_row(
        &mut c,
        &ownhealth_normalize::RowIn {
            profile_id: carmen,
            printed_name: "Ferritina",
            printed_value: "120",
            printed_unit: Some("ng/mL"),
            printed_range: None,
            printed_flag: None,
            timing: EffectiveTiming::unspecified(chrono::DateTime::parse_from_rfc3339("2026-05-05T00:00:00Z")?),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    let src = SrcRef::New(SrcIn::manual(None));
    let store = async |c: &mut sqlx::PgConnection, sensitive: bool| -> anyhow::Result<Uuid> {
        let mut o = n.observation.clone();
        if sensitive {
            o.sensitivity = vec!["mental_health".into()];
        }
        Ok(commit_observation(c, &o, &src, CommitOptions::new("person")).await?.id)
    };
    let sensitive = store(&mut c, true).await?;
    let ordinary = store(&mut c, false).await?;
    // the same analyte stored as a vital sign: read:labs does not show it
    let mut vital = n.observation.clone();
    vital.category = "vital-signs".into();
    let vital = commit_observation(&mut c, &vital, &src, CommitOptions::new("person"))
        .await?
        .id;
    let observation = serde_json::to_value(&n.observation)?;
    let ungrounded = json!({"name": "grounding", "ok": false, "reason": "not_grounded"});
    let found = |name: &str, id: Uuid| json!({"name": name, "ok": false, "reason": name, "detail": format!("accepted as observation {id}")});
    let mut items = Vec::new();
    for (row, reasons) in [
        (
            json!({"observation": observation, "checks": [ungrounded], "hidden_checks": [found("conflict", sensitive)]}),
            vec!["not_grounded"],
        ),
        (
            json!({"observation": observation, "checks": [ungrounded, found("conflict", sensitive)]}),
            vec!["conflict", "not_grounded"],
        ),
        (
            json!({"observation": observation, "checks": [ungrounded, found("duplicate", ordinary)]}),
            vec!["duplicate", "not_grounded"],
        ),
        // two matches: the agent was told of the sensitive one, or only of the other
        (
            json!({"observation": observation, "checks": [found("duplicate", sensitive), ungrounded],
                   "hidden_checks": [found("duplicate", sensitive), found("conflict", ordinary)]}),
            vec!["duplicate", "not_grounded"],
        ),
        (
            json!({"observation": observation, "checks": [found("conflict", ordinary), ungrounded],
                   "hidden_checks": [found("duplicate", sensitive), found("conflict", ordinary)]}),
            vec!["conflict", "not_grounded"],
        ),
        // the same row when no sensitive result is on file
        (
            json!({"observation": observation, "checks": [found("conflict", ordinary), ungrounded]}),
            vec!["conflict", "not_grounded"],
        ),
        // the agent was told of neither match, or there is only the one it was not told of
        (
            json!({"observation": observation, "checks": [ungrounded],
                   "hidden_checks": [found("duplicate", sensitive), found("conflict", ordinary)]}),
            vec!["not_grounded"],
        ),
        (
            json!({"observation": observation, "checks": [ungrounded], "hidden_checks": [found("conflict", ordinary)]}),
            vec!["not_grounded"],
        ),
        (
            json!({"observation": observation, "checks": [ungrounded], "hidden_checks": [found("conflict", vital)]}),
            vec!["not_grounded"],
        ),
    ] {
        let item = ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(carmen),
            kind: "agent_proposal".into(),
            reasons: reasons.into_iter().map(String::from).collect(),
            payload: json!({"kind": "observations", "rows": [row]}),
            ..ReviewItemIn::default()
        };
        items.push(create_item(&mut c, &item).await?);
    }
    drop(c);
    // the names of the checks on the card, and its reasons
    let shown = async |scopes: &[&str], id: Uuid| -> anyhow::Result<[Vec<String>; 2]> {
        alex_on_carmen(&a, scopes).await?;
        let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(!v.to_string().contains("hidden_checks"), "{v}");
        let names = |v: &Value, key: Option<&str>| {
            let mut names: Vec<String> = v
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| key.map_or(c, |key| &c[key]).as_str().map(String::from))
                .collect();
            names.sort();
            names
        };
        Ok([
            names(&v["payload"]["rows"][0]["checks"], Some("name")),
            names(&v["reasons"], None),
        ])
    };
    let lab = ["read:summary", "read:labs"];
    let full = ["read:summary", "read:labs", "read:sensitive"];
    let card = |name: Option<&str>| {
        let list = |rest: &str| -> Vec<String> { name.into_iter().chain([rest]).map(String::from).collect() };
        [list("grounding"), list("not_grounded")]
    };
    for id in &items[..2] {
        assert_eq!(shown(&full, *id).await?, card(Some("conflict")));
        assert_eq!(
            shown(&lab, *id).await?,
            card(None),
            "the card tells of a sensitive result"
        );
    }
    assert_eq!(shown(&full, items[2]).await?, card(Some("duplicate")));
    assert_eq!(shown(&lab, items[2]).await?, card(Some("duplicate")));

    // the whole row and the reasons, in the order they are sent
    let whole = async |scopes: &[&str], id: Uuid| -> anyhow::Result<(String, String)> {
        alex_on_carmen(&a, scopes).await?;
        let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        Ok((v["payload"]["rows"].to_string(), v["reasons"].to_string()))
    };
    let ordinary_only = whole(&lab, items[5]).await?;
    assert!(ordinary_only.0.contains(&ordinary.to_string()), "{ordinary_only:?}");
    let with_both = whole(&full, items[3]).await?;
    assert!(with_both.0.contains(&sensitive.to_string()), "{with_both:?}");
    for id in [items[3], items[4]] {
        assert_eq!(
            whole(&lab, id).await?,
            ordinary_only,
            "the card tells of a sensitive result"
        );
        assert_eq!(whole(&full, id).await?, with_both);
    }
    // the place of the check does not tell what the agent was told either
    for id in [items[6], items[7]] {
        assert_eq!(whole(&lab, id).await?, ordinary_only);
    }

    // a match that only emergency access shows is a use of it; a card that needs none is not
    assert_eq!(shown(&lab, items[8]).await?, card(None));
    let request: Uuid = sqlx::query_scalar(
        "insert into break_glass_request (profile_id, contact_user_id, categories, reason, requested_at, \
           activates_at, owner_feed_at, activated_at, expires_at, status) \
         values ($1, $2, array['read:vitals'], 'Synthetic', now() - interval '2 minutes', \
           now() - interval '1 minute', now() - interval '1 minute', now() - interval '1 minute', \
           now() + interval '1 day', 'active') returning id",
    )
    .bind(carmen)
    .bind(a.family.user("alex"))
    .fetch_one(&a.rt.pool)
    .await?;
    for (id, name, uses) in [(items[2], "duplicate", 0), (items[8], "conflict", 1)] {
        let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(v["reasons"].to_string().contains(name), "{v}");
        let recorded: i64 = sqlx::query_scalar(
            "select count(*) from audit_event where action = 'break_glass.use' and resource_ids = array[$1::text]",
        )
        .bind(request)
        .fetch_one(&a.rt.pool)
        .await?;
        assert_eq!(recorded, uses, "{name}");
    }
    Ok(())
}

/// Issue 551: an ordinary or a sensitive result of `profile`, as a person accepted it on `date`.
async fn accepted_result(
    c: &mut sqlx::PgConnection,
    profile: Uuid,
    (name, value): (&str, &str),
    date: &str,
    sensitive: bool,
) -> anyhow::Result<Uuid> {
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let at = chrono::DateTime::parse_from_rfc3339(&format!("{date}T00:00:00Z"))?;
    let mut o = ownhealth_normalize::normalize_row(
        c,
        &ownhealth_normalize::RowIn {
            profile_id: profile,
            printed_name: name,
            printed_value: value,
            printed_unit: Some(if name == "Ferritina" { "ng/mL" } else { "mg/dL" }),
            printed_range: None,
            printed_flag: None,
            timing: EffectiveTiming::unspecified(at),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?
    .observation;
    if sensitive {
        o.sensitivity = vec!["mental_health".into()];
    }
    let src = SrcRef::New(SrcIn::manual(None));
    Ok(commit_observation(c, &o, &src, CommitOptions::new("person")).await?.id)
}

/// The checks of a review card that tell of a stored result.
fn told_matches(card: &Value) -> Vec<Value> {
    let checks = card["payload"]["checks"].as_array().into_iter().flatten();
    checks
        .filter(|check| {
            ["duplicate", "conflict", "edition"]
                .iter()
                .any(|name| check["name"] == *name)
        })
        .cloned()
        .collect()
}

/// Issue 551: a report of 5 May for Carmen, imported as it is or as the original of an archive.
async fn carmen_report(a: &App, glucose: &str, archive: bool) -> anyhow::Result<Uuid> {
    use ownhealth_core::demo_pdf::LabRow;
    let rows = vec![
        LabRow::new("Ferritina", "150", "ng/mL", "10 - 291"),
        LabRow::new("Glucosa", glucose, "mg/dL", "70 - 110"),
        LabRow::new("Creatinina", "0,95", "mg/dL", "0,70 - 1,30"),
    ];
    carmen_report_of(a, "LN-551", rows, archive).await
}

/// A report of 5 May for Carmen that holds `rows`.
async fn carmen_report_of(
    a: &App,
    report_id: &str,
    rows: Vec<ownhealth_core::demo_pdf::LabRow>,
    archive: bool,
) -> anyhow::Result<Uuid> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::demo_pdf::{LabReport, lab_report_pdf};
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id,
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
    if archive {
        sqlx::query("update document set flags = flags || '{\"archive_source\": true}' where id = $1")
            .bind(doc)
            .execute(&mut *tx)
            .await?;
    }
    ownhealth_ingest_pdf::import_pdf(&mut tx, &a.rt.blobs, doc, false).await?;
    tx.commit().await?;
    Ok(doc)
}

/// Issue 551: the card of a row a PDF import held told every reviewer the value of the result it contradicts.
/// It tells only of a result the reviewer may read, and reads the same as if no other were on file.
#[tokio::test]
async fn an_imported_row_tells_of_a_match_only_to_who_may_read_it() -> R {
    use anyhow::Context;
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let day = "2026-05-05";
    // ferritin has a sensitive result only, glucose an ordinary one too, creatinine an ordinary one only
    let ferritin = accepted_result(&mut c, carmen, ("Ferritina", "123.45"), day, true).await?;
    let glucose = accepted_result(&mut c, carmen, ("Glucosa", "87.65"), day, false).await?;
    let hidden_glucose = accepted_result(&mut c, carmen, ("Glucosa", "123.45"), day, true).await?;
    let creatinine = accepted_result(&mut c, carmen, ("Creatinina", "0.77"), day, false).await?;
    drop(c);
    let doc = carmen_report(&a, "92", false).await?;

    let rows = candidate_rows(&a, doc).await?;
    let row = |name: &str| -> anyhow::Result<Uuid> {
        let found = rows
            .iter()
            .find(|(.., payload)| payload["observation"]["printed_name"] == name);
        Ok(found.with_context(|| format!("no held row for {name}: {rows:?}"))?.0)
    };
    let (ferritin_row, glucose_row, creatinine_row) = (row("Ferritina")?, row("Glucosa")?, row("Creatinina")?);
    let shown = async |scopes: &[&str], id: Uuid| -> anyhow::Result<Value> {
        alex_on_carmen(&a, scopes).await?;
        let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(!v.to_string().contains("stored_matches"), "{v}");
        Ok(v)
    };
    let lab = ["read:summary", "read:labs"];
    let full = ["read:summary", "read:labs", "read:sensitive"];
    let conflict = json!("conflict");
    let reasons = |v: &Value| v["reasons"].as_array().cloned().unwrap_or_default();

    // who may read the sensitive result is told of it and its value, as before, once for each result
    for (id, stored) in [(ferritin_row, ferritin), (glucose_row, hidden_glucose)] {
        let card = shown(&full, id).await?;
        let told = json!(told_matches(&card)).to_string();
        assert!(told.contains("another document holds 123.45 for this date"), "{card}");
        assert!(told.contains(&stored.to_string()), "{card}");
        assert!(reasons(&card).contains(&conflict), "{card}");
        let count = if id == glucose_row { 2 } else { 1 };
        assert_eq!(told_matches(&card).len(), count, "{card}");
    }
    // anyone else is not: nothing of the ferritin, and of the glucose only the ordinary result
    let card = shown(&lab, ferritin_row).await?;
    assert_eq!(
        told_matches(&card),
        Vec::<Value>::new(),
        "the card tells of a sensitive result"
    );
    assert!(!reasons(&card).contains(&conflict), "{card}");
    assert!(!card.to_string().contains("123.45"), "{card}");
    let card = shown(&lab, glucose_row).await?;
    let told = told_matches(&card);
    let conflict_with = |value: &str, id: Uuid| {
        json!([{"name": "conflict", "ok": false, "reason": "conflict",
                "detail": format!("another document holds {value} for this date ({id})")}])
    };
    assert_eq!(json!(told), conflict_with("87.65", glucose), "{card}");
    assert!(reasons(&card).contains(&conflict), "{card}");
    assert!(
        !card.to_string().contains("123.45") && !card.to_string().contains(&hidden_glucose.to_string()),
        "{card}"
    );
    // the control has no hidden result: its card tells of the ordinary one in the very same way, to both alike
    let card = shown(&lab, creatinine_row).await?;
    assert_eq!(json!(told_matches(&card)), conflict_with("0.77", creatinine), "{card}");
    assert_eq!(card, shown(&full, creatinine_row).await?);

    // a row queued before the checks named the result: judged by the results of the day
    for (id, value) in [(ferritin_row, "123.45"), (creatinine_row, "0.77")] {
        sqlx::query(
            "update review_item set reasons = '{conflict}', payload = (payload - 'stored_matches') || $2 where id = $1",
        )
        .bind(id)
        .bind(
            json!({"checks": [{"name": "conflict", "ok": false, "reason": "conflict",
                                "detail": format!("another document holds {value} for this date")}]}),
        )
        .execute(&a.rt.pool)
        .await?;
    }
    let card = shown(&lab, ferritin_row).await?;
    assert_eq!(told_matches(&card), Vec::<Value>::new(), "{card}");
    assert_eq!(card["reasons"], json!([]), "{card}");
    // a value it quotes is no name of a result, also when it holds the id of one the reviewer may read
    let quoted = format!("another document holds positive ({creatinine}) for this date");
    sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{checks,0,detail}', to_jsonb($2::text)) where id = $1",
    )
    .bind(ferritin_row)
    .bind(quoted)
    .execute(&a.rt.pool)
    .await?;
    let card = shown(&lab, ferritin_row).await?;
    assert_eq!(told_matches(&card), Vec::<Value>::new(), "{card}");
    for (scopes, id) in [
        (&full[..], ferritin_row),
        (&full[..], creatinine_row),
        (&lab[..], creatinine_row),
    ] {
        let card = shown(scopes, id).await?;
        assert_eq!(told_matches(&card).len(), 1, "{card}");
        assert_eq!(card["reasons"], json!(["conflict"]), "{card}");
    }

    // an older check about an earlier report names nothing to judge it by, whatever is stored for the row's day
    sqlx::query("update review_item set payload = payload || $2 where id = $1")
        .bind(creatinine_row)
        .bind(json!({"checks": [{"name": "edition", "ok": false, "reason": "conflict",
                                 "detail": "the earlier edition holds another result"}]}))
        .execute(&a.rt.pool)
        .await?;
    for (scopes, told) in [(&lab[..], 0), (&full[..], 1)] {
        let card = shown(scopes, creatinine_row).await?;
        assert_eq!(told_matches(&card).len(), told, "{card}");
    }
    Ok(())
}

/// A transaction that may edit stored results in place, to set up what an import or a person left there.
async fn editing_stored(a: &App) -> anyhow::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// What Alex may see of the second of two reports of 5 May for Carmen (issue 560).
struct SecondReport {
    app: App,
    doc: Uuid,
    /// The results of the first report by printed name.
    stored: Vec<(String, Uuid)>,
}

/// The rows of a report of 5 May. Every test has another value in the second report (`at` 1), so each row
/// it shares with an earlier one is held.
fn day_rows(names: &[&str], at: usize) -> Vec<ownhealth_core::demo_pdf::LabRow> {
    use ownhealth_core::demo_pdf::LabRow;
    let row = |name: &&str| match *name {
        "Ferritina" => LabRow::new(name, ["150", "160"][at], "ng/mL", "10 - 291"),
        "Glucosa" => LabRow::new(name, ["92", "95"][at], "mg/dL", "70 - 110"),
        "Creatinina" => LabRow::new(name, ["0,95", "0,85"][at], "mg/dL", "0,70 - 1,30"),
        "Sodio" => LabRow::new(name, ["141", "139"][at], "mmol/L", "136 - 145"),
        "Triglicéridos" => LabRow::new(name, ["88", "91"][at], "mg/dL", "< 150"),
        _ => LabRow::new(name, ["182", "175"][at], "mg/dL", "< 200"),
    };
    names.iter().map(row).collect()
}

/// Imports an earlier report, marks `sensitive` of its results, and drops its sample id unless `has_sample`.
async fn earlier_report(
    a: &App,
    report_id: &str,
    names: &[&str],
    sensitive: &[&str],
    has_sample: bool,
) -> anyhow::Result<Uuid> {
    ownhealth_ingest_pdf::register();
    let doc = carmen_report_of(a, report_id, day_rows(names, 0), false).await?;
    let stored: i64 =
        sqlx::query_scalar("select count(*) from observation where document_id = $1 and status = 'current'")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(stored, names.len() as i64, "the earlier report is stored whole");
    let mut tx = editing_stored(a).await?;
    sqlx::query(
        "update observation set sensitivity = '{mental_health}' where document_id = $1 and printed_name = any($2)",
    )
    .bind(doc)
    .bind(sensitive.iter().map(|name| name.to_string()).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if !has_sample {
        sqlx::query("update document set flags = flags - 'sample_hash' where id = $1")
            .bind(doc)
            .execute(&a.rt.pool)
            .await?;
    }
    Ok(doc)
}

impl SecondReport {
    /// Imports the two reports. They print different sample ids, or the first is stored without one.
    async fn import(
        first: &[&str],
        sensitive: &[&str],
        second: &[&str],
        first_has_sample: bool,
    ) -> anyhow::Result<SecondReport> {
        let a = app().await?;
        let earlier = earlier_report(&a, "LN-560-1", first, sensitive, first_has_sample).await?;
        SecondReport::after(a, earlier, second).await
    }

    /// Imports the second report after `earlier`.
    async fn after(a: App, earlier: Uuid, names: &[&str]) -> anyhow::Result<SecondReport> {
        let stored =
            sqlx::query_as("select printed_name, id from observation where document_id = $1 order by recorded_at, id")
                .bind(earlier)
                .fetch_all(&a.rt.pool)
                .await?;
        let doc = carmen_report_of(&a, "LN-560-2", day_rows(names, 1), false).await?;
        let sample = async |id: Uuid| -> anyhow::Result<Option<String>> {
            Ok(
                sqlx::query_scalar("select flags->>'sample_hash' from document where id = $1")
                    .bind(id)
                    .fetch_one(&a.rt.pool)
                    .await?,
            )
        };
        let own = sample(doc).await?;
        assert!(own.is_some() && own != sample(earlier).await?, "the samples differ");
        Ok(SecondReport { app: a, doc, stored })
    }

    /// The card of the second report's row for `name`: its kind, and the stored results it tells of.
    /// None when Alex is shown no such card.
    async fn card(&self, scopes: &[&str], name: &str) -> anyhow::Result<Option<(String, Vec<Value>)>> {
        alex_on_carmen(&self.app, scopes).await?;
        let items: Vec<(Uuid, String)> = sqlx::query_as(
            "select id, kind from review_item where document_id = $1 and kind in ('candidate_row', 'amended_report') \
             and payload->'observation'->>'printed_name' = $2",
        )
        .bind(self.doc)
        .bind(name)
        .fetch_all(&self.app.rt.pool)
        .await?;
        assert_eq!(items.len(), 1, "one held row for {name}: {items:?}");
        let (id, kind) = items[0].clone();
        let (s, v) = self.app.get("alex", &format!("/review/{id}")).await?;
        if s == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        assert_eq!(s, StatusCode::OK, "{v}");
        Ok(Some((kind, told_matches(&v))))
    }

    /// The names of the checks on the card of `name` that tell of its stored result, in order.
    async fn told(&self, scopes: &[&str], name: &str) -> anyhow::Result<Vec<String>> {
        let (kind, told) = self.card(scopes, name).await?.unwrap_or_default();
        assert_eq!(kind, "candidate_row", "{name}");
        let id = self.stored.iter().find(|(stored, _)| stored == name).map(|(_, id)| *id);
        for check in &told {
            assert_eq!(ownhealth_normalize::matched_observation(check), id, "{check}");
        }
        let mut names: Vec<String> = told
            .iter()
            .filter_map(|check| Some(check["name"].as_str()?.to_string()))
            .collect();
        names.sort();
        Ok(names)
    }

    async fn supersedes(&self) -> anyhow::Result<bool> {
        Ok(
            sqlx::query_scalar("select supersedes_document is not null from document where id = $1")
                .bind(self.doc)
                .fetch_one(&self.app.rt.pool)
                .await?,
        )
    }
}

/// Issue 560: whether a card tells of an earlier report must not depend on results its reader may not read.
#[tokio::test]
async fn a_sensitive_result_does_not_make_an_ordinary_row_tell_of_an_earlier_report() -> R {
    let lab = ["read:summary", "read:labs"];
    let full = ["read:summary", "read:labs", "read:sensitive"];
    let second = ["Ferritina", "Glucosa", "Creatinina"];

    // two of three tests are shared, and glucose is the only ordinary one: alone it is one of three
    let with = SecondReport::import(&["Ferritina", "Glucosa"], &["Ferritina"], &second, true).await?;
    let without = SecondReport::import(&["Glucosa"], &[], &second, true).await?;
    assert_eq!(without.told(&lab, "Glucosa").await?, ["conflict"]);
    assert_eq!(
        with.told(&lab, "Glucosa").await?,
        ["conflict"],
        "the card tells of an earlier report"
    );
    // who may read the sensitive result is told of the earlier report on the row it is about
    assert_eq!(with.told(&full, "Glucosa").await?, ["conflict"]);
    assert_eq!(with.told(&full, "Ferritina").await?, ["conflict", "edition"]);
    assert_eq!(with.told(&lab, "Ferritina").await?, Vec::<String>::new());

    // the control: two ordinary results do identify the report, for both readers alike
    let ordinary = SecondReport::import(&["Ferritina", "Glucosa"], &[], &second, true).await?;
    for scopes in [&lab[..], &full[..]] {
        for name in ["Ferritina", "Glucosa"] {
            assert_eq!(ordinary.told(scopes, name).await?, ["conflict", "edition"], "{name}");
        }
    }
    Ok(())
}

/// Issue 560, the other way round: sensitive results the second report does not hold must not take the
/// earlier report off the card of an ordinary row.
#[tokio::test]
async fn sensitive_results_do_not_hide_the_earlier_report_of_ordinary_rows() -> R {
    let lab = ["read:summary", "read:labs"];
    let extra = ["Sodio", "Triglicéridos", "Colesterol total"];
    let first = ["Ferritina", "Glucosa", "Sodio", "Triglicéridos", "Colesterol total"];
    let second = ["Ferritina", "Glucosa", "Creatinina"];
    let with = SecondReport::import(&first, &extra, &second, true).await?;
    for name in ["Ferritina", "Glucosa"] {
        assert_eq!(with.told(&lab, name).await?, ["conflict", "edition"], "{name}");
    }
    Ok(())
}

/// Issue 560 without a sample id on the first report: the second one may amend it, and the kind of the
/// card and the link between the documents must not tell of a sensitive result either.
#[tokio::test]
async fn a_sensitive_result_does_not_make_an_ordinary_row_an_amendment() -> R {
    let lab = ["read:summary", "read:labs"];
    let full = ["read:summary", "read:labs", "read:sensitive"];
    let first = ["Ferritina", "Glucosa"];
    let second = ["Ferritina", "Glucosa", "Creatinina"];
    let with = SecondReport::import(&first, &["Ferritina"], &second, false).await?;
    assert_eq!(with.told(&lab, "Glucosa").await?, ["conflict"]);
    assert!(!with.supersedes().await?);
    // the sensitive result still gets its amendment, for who may read it
    assert_eq!(with.card(&lab, "Ferritina").await?, None);
    let kind = with.card(&full, "Ferritina").await?.map(|(kind, _)| kind);
    assert_eq!(kind.as_deref(), Some("amended_report"));

    // the control: ordinary results alone identify the report
    let ordinary = SecondReport::import(&first, &[], &second, false).await?;
    for name in first {
        let kind = ordinary.card(&lab, name).await?.map(|(kind, _)| kind);
        assert_eq!(kind.as_deref(), Some("amended_report"), "{name}");
    }
    assert!(ordinary.supersedes().await?);
    Ok(())
}

/// Gives `result` the printed range, flag and reading of `like`, as if one report had printed both.
async fn print_like(a: &App, result: Uuid, like: Uuid) -> R {
    let mut tx = editing_stored(a).await?;
    let done = sqlx::query(
        "update observation o set printed_ref_range = l.printed_ref_range, printed_flag = l.printed_flag, \
           interpretation = l.interpretation, unit_ucum = l.unit_ucum \
         from observation l where o.id = $1 and l.id = $2 and l.printed_ref_range is not null",
    )
    .bind(result)
    .bind(like)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    assert_eq!(done.rows_affected(), 1);
    Ok(())
}

/// Issue 560, with one sample id on both reports: a final row equal to an ordinary result is linked to it,
/// whatever else is on file, and a sensitive provisional result it may confirm waits for who may read it.
#[tokio::test]
async fn a_final_row_asks_about_an_equal_sensitive_result_only_who_may_read_it() -> R {
    let a = app().await?;
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let earlier = carmen_report_of(&a, "LN-560-2", day_rows(&["Glucosa", "Creatinina"], 1), false).await?;
    let ordinary: Uuid =
        sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Glucosa'")
            .bind(earlier)
            .fetch_one(&a.rt.pool)
            .await?;
    // stored with a value of its own first, so that it is not taken for the ordinary one
    let mut c = a.conn().await?;
    let hidden = accepted_result(&mut c, carmen, ("Glucosa", "99"), "2026-05-05", true).await?;
    drop(c);
    let mut tx = editing_stored(&a).await?;
    sqlx::query(
        "update observation o set document_id = $2, status = 'provisional', value_num = l.value_num, \
           printed_value = l.printed_value from observation l where o.id = $1 and l.id = $3",
    )
    .bind(hidden)
    .bind(earlier)
    .bind(ordinary)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    print_like(&a, hidden, ordinary).await?;

    let names = ["Ferritina", "Glucosa", "Creatinina"];
    let doc = carmen_report_of(&a, "LN-560-2", day_rows(&names, 1), false).await?;
    let linked: Vec<Uuid> = sqlx::query_scalar(
        "select l.observation_id from observation_link l join observation o on o.id = l.observation_id \
         where l.document_id = $1 and o.printed_name = 'Glucosa'",
    )
    .bind(doc)
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(linked, [ordinary], "the row is linked to the ordinary result alone");
    // the one item of that row is about the sensitive result, and `card` finds no other
    let report = SecondReport {
        app: a,
        doc,
        stored: Vec::new(),
    };
    let old: Vec<Option<Uuid>> =
        sqlx::query_scalar("select observation_id from review_item where document_id = $1 and kind = 'amended_report'")
            .bind(doc)
            .fetch_all(&report.app.rt.pool)
            .await?;
    assert_eq!(
        old,
        [Some(hidden)],
        "the sensitive provisional result waits for a person"
    );
    assert_eq!(report.card(&["read:summary", "read:labs"], "Glucosa").await?, None);
    let card = report
        .card(&["read:summary", "read:labs", "read:sensitive"], "Glucosa")
        .await?;
    assert_eq!(card.map(|(kind, _)| kind).as_deref(), Some("amended_report"));
    Ok(())
}

/// Issue 560: a sensitive result of the same test, in the same earlier report or in another one of that day,
/// must not turn the amendment of an ordinary result into another card, or take it away.
#[tokio::test]
async fn a_sensitive_result_of_the_same_test_leaves_the_amendment_of_an_ordinary_one() -> R {
    let lab = ["read:summary", "read:labs"];
    let full = ["read:summary", "read:labs", "read:sensitive"];
    let first = ["Glucosa", "Creatinina"];
    let second = ["Ferritina", "Glucosa", "Creatinina"];
    let names = |told: &[Value]| -> Vec<Value> { told.iter().map(|check| check["name"].clone()).collect() };
    let control = SecondReport::import(&first, &[], &second, false).await?;
    let (kind, told) = control.card(&lab, "Glucosa").await?.unwrap_or_default();
    assert_eq!(kind, "amended_report");
    let expected = names(&told);

    // the second report prints 95
    for (value, status) in [("99", "current"), ("95", "current"), ("95", "provisional")] {
        for same_report in [true, false] {
            let case = format!("{value} {status}, same report: {same_report}");
            let a = app().await?;
            let earlier = earlier_report(&a, "LN-560-1", &first, &[], false).await?;
            let holder = if same_report {
                earlier
            } else {
                earlier_report(&a, "LN-560-3", &["Ferritina"], &["Ferritina"], false).await?
            };
            let ordinary: Uuid =
                sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Glucosa'")
                    .bind(earlier)
                    .fetch_one(&a.rt.pool)
                    .await?;
            let mut c = a.conn().await?;
            let carmen = a.family.profile("carmen");
            let hidden = accepted_result(&mut c, carmen, ("Glucosa", value), "2026-05-05", true).await?;
            drop(c);
            let mut tx = editing_stored(&a).await?;
            sqlx::query("update observation set document_id = $2, status = $3 where id = $1")
                .bind(hidden)
                .bind(holder)
                .bind(status)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            print_like(&a, hidden, ordinary).await?;
            let report = SecondReport::after(a, earlier, &second).await?;

            let (kind, told) = report.card(&lab, "Glucosa").await?.unwrap_or_default();
            assert_eq!(kind, "amended_report", "{case}");
            assert_eq!(names(&told), expected, "{case}");
            for check in &told {
                assert_eq!(
                    ownhealth_normalize::matched_observation(check),
                    Some(ordinary),
                    "{case}"
                );
            }
            // who may read it is told of the sensitive result on the same card
            let (_, told) = report.card(&full, "Glucosa").await?.unwrap_or_default();
            let edition = told.iter().find(|check| {
                check["name"] == "edition" && ownhealth_normalize::matched_observation(check) == Some(hidden)
            });
            let reason = if value == "95" { "duplicate" } else { "conflict" };
            assert_eq!(
                edition.map(|check| &check["reason"]),
                Some(&json!(reason)),
                "{case}: {told:?}"
            );
        }
    }
    Ok(())
}

/// Every place that shows Alex what waits on Carmen's document `doc`, and the review `item`: the list, the
/// item, the documents and their counts, the agents' list of waiting documents, and the review items of a full
/// export. `scopes` are Alex's on Carmen, as her guardian (an export needs that).
async fn review_places(a: &App, scopes: &[&str], doc: Uuid, item: Uuid) -> anyhow::Result<Vec<(String, Value)>> {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_ops::export::{ExportReach, export_profile_for};
    use std::io::{Cursor, Read};
    let carmen = a.family.profile("carmen");
    sqlx::query("update profile_grant set role = 'guardian' where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(carmen)
        .execute(&a.rt.pool)
        .await?;
    alex_on_carmen(a, scopes).await?;
    let mut out = Vec::new();
    for (place, uri) in [
        ("list", "/review?profile=carmen".to_string()),
        (
            "list of a document",
            format!("/review?profile=carmen&document_id={doc}"),
        ),
        ("item", format!("/review/{item}")),
        ("document", format!("/documents/{doc}")),
        ("documents", "/profiles/carmen/documents".to_string()),
        ("me", "/me".to_string()),
    ] {
        let (status, mut v) = a.get("alex", &uri).await?;
        // items stored in one transaction are listed by id, which differs from run to run
        if let Some(items) = v.get_mut("items").and_then(Value::as_array_mut) {
            items.sort_by_key(|item| {
                (
                    item["kind"].to_string(),
                    item["payload"]["observation"]["printed_name"].to_string(),
                )
            });
        }
        // each test household has a name of its own
        if let Some(name) = v.pointer_mut("/household/name") {
            *name = json!("synthetic household");
        }
        out.push((place.to_string(), json!({"status": status.as_u16(), "body": v})));
    }
    out.push(("agents".into(), mcp_list_pending_documents(a, "alex", "carmen").await?));

    let mut c = a.conn().await?;
    let alex = Principal::session(a.family.user("alex"), a.family.household_id);
    let reach = ExportReach::of(&effective_permission(&mut c, &alex, carmen).await?);
    let mut archive = Cursor::new(Vec::new());
    export_profile_for(&mut c, &a.rt.blobs, carmen, &mut archive, "zip", reach).await?;
    let mut zip = zip::ZipArchive::new(Cursor::new(archive.into_inner()))?;
    let mut exported = Vec::new();
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        if file.is_file() && file.name()?.ends_with("review_item.ndjson") {
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            for line in text.lines() {
                exported.push(serde_json::from_str::<Value>(line)?);
            }
        }
    }
    exported.sort_by_key(|item| item["id"].to_string());
    out.push(("export".into(), Value::Array(exported)));
    Ok(out)
}

const LAB_READER: [&str; 2] = ["read:summary", "read:labs"];
const SENSITIVE_READER: [&str; 3] = ["read:summary", "read:labs", "read:sensitive"];
const SIX_TESTS: [&str; 6] = [
    "Ferritina",
    "Glucosa",
    "Creatinina",
    "Sodio",
    "Triglicéridos",
    "Colesterol total",
];

/// Two reports of Carmen with the same words but their sample id. With `sensitive`, every result of the
/// first one is. With `same_day` false the first is of another day, so it is no edition of the second.
/// Returns (the first, the second, the `near_duplicate` item of the second).
async fn two_alike(a: &App, sensitive: bool, same_day: bool) -> anyhow::Result<(Uuid, Uuid, Uuid)> {
    let labels: &[&str] = if sensitive { &SIX_TESTS } else { &[] };
    let first = earlier_report(a, "LN-560-1", &SIX_TESTS, labels, true).await?;
    if !same_day {
        sqlx::query("update document set collected_at = collected_at - interval '1 day' where id = $1")
            .bind(first)
            .execute(&a.rt.pool)
            .await?;
    }
    let second = carmen_report_of(a, "LN-560-2", day_rows(&SIX_TESTS, 0), false).await?;
    let filed: Vec<(Uuid, Option<Uuid>)> =
        sqlx::query_as("select id, ref_id from review_item where document_id = $1 and kind = 'near_duplicate'")
            .bind(second)
            .fetch_all(&a.rt.pool)
            .await?;
    assert_eq!(filed.len(), 1, "sensitive {sensitive}, same day {same_day}: {filed:?}");
    assert_eq!(filed[0].1, Some(first));
    Ok((first, second, filed[0].0))
}

/// Issue 560: "probably the same as an earlier document" tells what the earlier document holds. When that one
/// holds sensitive results its file is closed to a reader without read:sensitive, and so is the item, in every
/// place. It is filed all the same, so nothing that reader is shown changes with it.
#[tokio::test]
async fn i560_a_document_like_a_closed_one_is_told_only_to_who_may_open_that_one() -> R {
    for same_day in [true, false] {
        let a = app().await?;
        let (first, second, item) = two_alike(&a, true, same_day).await?;
        let with = review_places(&a, &LAB_READER, second, item).await?;
        assert_eq!(
            a.get("alex", &format!("/documents/{first}/file")).await?.0,
            StatusCode::FORBIDDEN
        );
        for (place, shown) in &with {
            assert!(
                !shown.to_string().contains("near_duplicate"),
                "same day {same_day}: {place} tells that the document is like a closed one: {shown}"
            );
        }
        let missing = json!({"status": 404, "body": a.get("alex", &format!("/review/{}", Uuid::new_v4())).await?.1});
        assert_eq!(with[2].1, missing, "a hidden item answers as a missing one");
        for decision in ["accept", "reject", "dismiss"] {
            let uri = format!("/review/{item}/{decision}");
            let (status, body) = a.post("alex", &uri, Some(json!({"reason": "Not the same"}))).await?;
            assert_eq!(status, StatusCode::NOT_FOUND, "{decision}: {body}");
        }
        assert_eq!(status_of(&a, item).await?, "open");

        // the same reader, once they may open the earlier file, is told in every place that lists the item
        let told = review_places(&a, &SENSITIVE_READER, second, item).await?;
        for (place, shown) in &told {
            if ["list", "list of a document", "item", "export"].contains(&place.as_str()) {
                let shown = shown.to_string();
                assert!(
                    shown.contains("near_duplicate") && shown.contains(&first.to_string()),
                    "same day {same_day}: {place}: {shown}"
                );
            }
        }
        let (_, list) = a.get("alex", "/review?profile=carmen").await?;
        assert_eq!(list["open_by_kind"]["near_duplicate"], json!(1), "{list}");

        // the reader who is not told is shown the very same without the item
        sqlx::query("delete from review_item where id = $1")
            .bind(item)
            .execute(&a.rt.pool)
            .await?;
        sqlx::query("update document set near_duplicate_of = null where id = $1")
            .bind(second)
            .execute(&a.rt.pool)
            .await?;
        let without = review_places(&a, &LAB_READER, second, item).await?;
        for ((place, with), (_, without)) in with.iter().zip(&without) {
            assert_eq!(
                ids_and_instants_normalized(with)?,
                ids_and_instants_normalized(without)?,
                "same day {same_day}: {place} tells of a hidden item"
            );
        }
    }

    // the control: an earlier document that reader may open
    let a = app().await?;
    let (first, second, item) = two_alike(&a, false, false).await?;
    for (place, shown) in review_places(&a, &LAB_READER, second, item).await? {
        if ["list", "list of a document", "item", "export"].contains(&place.as_str()) {
            assert!(shown.to_string().contains(&first.to_string()), "{place}: {shown}");
        }
    }
    let (status, body) = a.post("alex", &format!("/review/{item}/dismiss"), None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

/// Issue 560: the item tells what each of its two documents holds. With the earlier one closed, the later one
/// or both, it shows only to who may open both.
#[tokio::test]
async fn i560_a_near_duplicate_is_told_only_to_who_may_open_both_documents() -> R {
    for (first_closed, second_closed) in [(true, false), (false, true), (true, true)] {
        let case = format!("earlier closed {first_closed}, later closed {second_closed}");
        let a = app().await?;
        let (first, second, item) = two_alike(&a, false, false).await?;
        for (document, closed) in [(first, first_closed), (second, second_closed)] {
            if closed {
                sqlx::query("update document set flags = flags || '{\"sensitive\": 1}' where id = $1")
                    .bind(document)
                    .execute(&a.rt.pool)
                    .await?;
            }
        }
        let with = review_places(&a, &LAB_READER, second, item).await?;
        for (document, closed) in [(first, first_closed), (second, second_closed)] {
            let expected = if closed { StatusCode::FORBIDDEN } else { StatusCode::OK };
            let file = format!("/documents/{document}/file");
            assert_eq!(a.get("alex", &file).await?.0, expected, "{case}");
        }
        for (place, shown) in &with {
            assert!(
                !shown.to_string().contains("near_duplicate"),
                "{case}: {place} tells that the two documents are alike: {shown}"
            );
        }
        let agents = mcp_review_open(&a, "alex", "carmen").await?;
        assert_eq!(
            agents, with[0].1["body"]["open"],
            "{case}: an agent's count tells of the item"
        );
        for decision in ["accept", "reject", "dismiss"] {
            let uri = format!("/review/{item}/{decision}");
            let (status, body) = a.post("alex", &uri, Some(json!({"reason": "Not the same"}))).await?;
            assert_eq!(status, StatusCode::NOT_FOUND, "{case}: {decision}: {body}");
        }
        for (place, shown) in review_places(&a, &SENSITIVE_READER, second, item).await? {
            if ["list", "list of a document", "item", "export"].contains(&place.as_str()) {
                assert!(shown.to_string().contains("near_duplicate"), "{case}: {place}: {shown}");
            }
        }
        let (status, body) = a.post("alex", &format!("/review/{item}/dismiss"), None).await?;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");

        // the reader who is not told is shown the very same without the item
        sqlx::query("delete from review_item where id = $1")
            .bind(item)
            .execute(&a.rt.pool)
            .await?;
        for ((place, with), (_, without)) in with.iter().zip(&review_places(&a, &LAB_READER, second, item).await?) {
            assert_eq!(
                ids_and_instants_normalized(with)?,
                ids_and_instants_normalized(without)?,
                "{case}: {place} tells of a hidden item"
            );
        }
    }
    Ok(())
}

/// Issue 560: when the earlier document leaves the profile, the item that names it shows to nobody and counts
/// nowhere. When it is retracted its file still opens, so the item shows and can be closed.
#[tokio::test]
async fn i560_a_near_duplicate_of_a_document_that_left_waits_for_nobody() -> R {
    for moved in [true, false] {
        let a = app().await?;
        let (first, second, item) = two_alike(&a, false, false).await?;
        let (_, before) = a.get("alex", "/review?profile=carmen").await?;
        assert_eq!(before["open_by_kind"]["near_duplicate"], json!(1), "{before}");
        let mut tx = a.rt.pool.begin().await?;
        if moved {
            let (to, by) = (a.family.profile("lucia"), a.family.user("alex"));
            ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &a.rt.blobs, first, to, by, None).await?;
        } else {
            let by = ownhealth_core::access::Principal::session(a.family.user("alex"), a.family.household_id);
            ownhealth_api::routes::documents::retract_document(&mut tx, &by, first, "Wrong file")
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        }
        tx.commit().await?;
        let places = review_places(&a, &SENSITIVE_READER, second, item).await?;
        let agents = mcp_review_open(&a, "alex", "carmen").await?;
        assert_eq!(agents, places[0].1["body"]["open"], "moved {moved}: an agent's count");
        let dismissing = a.post("alex", &format!("/review/{item}/dismiss"), None).await?;
        for (place, shown) in &places {
            if ["list", "list of a document", "item"].contains(&place.as_str()) {
                let told = shown.to_string().contains("near_duplicate");
                assert_eq!(told, !moved, "moved {moved}: {place}: {shown}");
            }
        }
        let expected = if moved { StatusCode::NOT_FOUND } else { StatusCode::OK };
        assert_eq!(dismissing.0, expected, "moved {moved}: {}", dismissing.1);
        if moved {
            // the counts are those of a profile without the item
            sqlx::query("delete from review_item where id = $1")
                .bind(item)
                .execute(&a.rt.pool)
                .await?;
            let without = review_places(&a, &SENSITIVE_READER, second, item).await?;
            for ((place, with), (_, without)) in places.iter().zip(&without) {
                if place != "export" {
                    assert_eq!(
                        ids_and_instants_normalized(with)?,
                        ids_and_instants_normalized(without)?,
                        "{place} counts an item nobody can close"
                    );
                }
            }
        }
    }
    Ok(())
}

/// The amendment of Carmen's glucose by a second report of the day, with a sensitive glucose result (value,
/// status) in the first report or without one. Returns the app, the second report, the item and that result.
async fn glucose_amendment(hidden: Option<(&str, &str)>) -> anyhow::Result<(App, Uuid, Uuid, Option<Uuid>)> {
    let a = app().await?;
    let first = earlier_report(&a, "LN-560-1", &["Glucosa", "Creatinina"], &[], false).await?;
    let mut stored = None;
    if let Some((value, status)) = hidden {
        let ordinary: Uuid =
            sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Glucosa'")
                .bind(first)
                .fetch_one(&a.rt.pool)
                .await?;
        let mut c = a.conn().await?;
        let carmen = a.family.profile("carmen");
        let id = accepted_result(&mut c, carmen, ("Glucosa", value), "2026-05-05", true).await?;
        drop(c);
        let mut tx = editing_stored(&a).await?;
        sqlx::query("update observation set document_id = $2, status = $3 where id = $1")
            .bind(id)
            .bind(first)
            .bind(status)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        print_like(&a, id, ordinary).await?;
        stored = Some(id);
    }
    let names = ["Ferritina", "Glucosa", "Creatinina"];
    let second = carmen_report_of(&a, "LN-560-2", day_rows(&names, 1), false).await?;
    let item: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'amended_report' \
         and payload->'observation'->>'printed_name' = 'Glucosa'",
    )
    .bind(second)
    .fetch_one(&a.rt.pool)
    .await?;
    Ok((a, second, item, stored))
}

/// Issue 560: the card of an amended ordinary result keeps a check for each sensitive result of the same test
/// too. A reader without read:sensitive is shown the very card, list, counts and export of a report that
/// has none; who may read the sensitive one is told of it.
#[tokio::test]
async fn i560_an_amendment_reads_the_same_with_and_without_a_sensitive_result() -> R {
    // what an export shows of the item
    let exported = |places: &[(String, Value)], item: Uuid| -> Value {
        let items = places.last().and_then(|(_, items)| items.as_array());
        let row = items.into_iter().flatten().find(|row| row["id"] == json!(item));
        row.cloned().unwrap_or(Value::Null)
    };
    // the link to the earlier report is empty when that file is closed
    fn without_earlier_file(shown: &mut Value) {
        match shown {
            Value::Object(fields) => {
                fields.shift_remove("old_document_id");
                fields.values_mut().for_each(without_earlier_file);
            }
            Value::Array(items) => items.iter_mut().for_each(without_earlier_file),
            _ => {}
        }
    }
    let handle = regex::Regex::new(r"doc_[0-9]{4}-[0-9]{2}-[0-9]{2}_[0-9a-f]{8}")?;
    let normalized = |places: &[(String, Value)], item: Uuid| -> anyhow::Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        for (place, shown) in places {
            let mut shown = if place == "export" {
                exported(places, item)
            } else {
                shown.clone()
            };
            without_earlier_file(&mut shown);
            // agents get a handle made of the document's id
            let shown = ids_and_instants_normalized(&shown)?;
            out.push((place.clone(), handle.replace_all(&shown, "<document>").into_owned()));
        }
        Ok(out)
    };
    let (a, doc, item, _) = glucose_amendment(None).await?;
    let control = review_places(&a, &LAB_READER, doc, item).await?;
    let control = normalized(&control, item)?;
    let shown = |place: &str, of: &[(String, String)]| -> String {
        of.iter()
            .find(|(name, _)| name == place)
            .map(|(_, text)| text.clone())
            .unwrap_or_default()
    };
    assert!(shown("item", &control).contains("amended_report"), "{control:?}");
    assert!(shown("export", &control).contains("amended_report"), "{control:?}");

    // the second report prints 95
    for (value, status) in [("99", "current"), ("95", "current"), ("95", "provisional")] {
        let case = format!("{value} {status}");
        let (a, doc, item, hidden) = glucose_amendment(Some((value, status))).await?;
        let hidden = hidden.map(|id| id.to_string()).unwrap_or_default();
        let stored: Value = sqlx::query_scalar("select payload->'stored_matches' from review_item where id = $1")
            .bind(item)
            .fetch_one(&a.rt.pool)
            .await?;
        assert!(
            stored.to_string().contains(&hidden),
            "{case}: the import keeps the check: {stored}"
        );

        let places = review_places(&a, &LAB_READER, doc, item).await?;
        for (place, shown) in &places {
            assert!(
                !shown.to_string().contains(&hidden),
                "{case}: {place} names the sensitive result: {shown}"
            );
        }
        let told: Vec<_> = normalized(&places, item)?
            .into_iter()
            .zip(&control)
            .filter(|(with, without)| with != *without)
            .collect();
        assert!(told.is_empty(), "{case}: these tell of a sensitive result: {told:#?}");
        for (place, shown) in review_places(&a, &SENSITIVE_READER, doc, item).await? {
            if ["list", "list of a document", "item", "export"].contains(&place.as_str()) {
                assert!(shown.to_string().contains(&hidden), "{case}: {place}: {shown}");
            }
        }
    }
    Ok(())
}

/// Issue 551: the rows dated again by a chosen date order name the results they match, as the import does.
#[tokio::test]
async fn a_row_dated_again_names_every_result_it_matches() -> R {
    use anyhow::Context;
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let alex = a.family.profile("alex");
    let doc = unclear_order_report(&a).await?;
    let mut c = a.conn().await?;
    let day = "2025-11-03";
    let earlier = accepted_result(&mut c, alex, ("Glucosa", "87.65"), day, false).await?;
    let latest = accepted_result(&mut c, alex, ("Glucosa", "123.45"), day, true).await?;
    drop(c);
    let (s, v) = a
        .post(
            "alex",
            "/review/date-order",
            Some(json!({"document_id": doc, "order": "month_first"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let rows = candidate_rows(&a, doc).await?;
    let (_, status, reasons, payload) = rows
        .iter()
        .find(|(.., payload)| payload["observation"]["printed_name"] == "Glucosa")
        .context("the glucose row")?;
    assert_eq!((status.as_str(), &reasons[..]), ("open", &["conflict".to_string()][..]));
    let named = |checks: &Value| -> Vec<Uuid> {
        let checks = checks.as_array().into_iter().flatten();
        checks.filter_map(ownhealth_normalize::matched_observation).collect()
    };
    assert_eq!(named(&payload["checks"]), [latest], "{payload}");
    assert_eq!(named(&payload["stored_matches"]), [latest, earlier], "{payload}");
    Ok(())
}

/// Issue 551: the archive preview lists why a row is held on the terms of its card.
#[tokio::test]
async fn an_archive_preview_gives_no_reason_of_a_result_the_reviewer_may_not_read() -> R {
    use anyhow::Context;
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let day = "2026-05-05";
    // of the two glucose results the sensitive one counts first, as it holds the same value as the row
    accepted_result(&mut c, carmen, ("Ferritina", "123.45"), day, true).await?;
    accepted_result(&mut c, carmen, ("Glucosa", "92"), day, true).await?;
    let glucose = accepted_result(&mut c, carmen, ("Glucosa", "87.65"), day, false).await?;
    drop(c);
    let doc = carmen_report(&a, "92", true).await?;
    let rows = candidate_rows(&a, doc).await?;
    for (scopes, sees_hidden) in [
        (&["read:summary", "read:labs"][..], false),
        (&["read:summary", "read:labs", "read:sensitive"][..], true),
    ] {
        alex_on_carmen(&a, scopes).await?;
        let (s, v) = a.get("alex", &format!("/documents/{doc}/archive")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        for (name, conflict, duplicate) in [("Ferritina", sees_hidden, false), ("Glucosa", true, sees_hidden)] {
            let (id, ..) = rows
                .iter()
                .find(|(.., payload)| payload["observation"]["printed_name"] == name)
                .context(name)?;
            let mut listed = v["rows"].as_array().into_iter().flatten();
            let row = listed.find(|row| row["key"] == json!(id)).context("the row")?;
            let (_, card) = a.get("alex", &format!("/review/{id}")).await?;
            for shown in [&row["reasons"], &card["reasons"]] {
                let has = |reason: &str| shown.as_array().is_some_and(|all| all.contains(&json!(reason)));
                assert_eq!(
                    (has("conflict"), has("duplicate")),
                    (conflict, duplicate),
                    "{name}: {shown}"
                );
            }
            if name == "Glucosa" && !sees_hidden {
                let told = told_matches(&card);
                assert_eq!(told.len(), 1, "{card}");
                assert!(told[0].to_string().contains(&glucose.to_string()), "{card}");
            }
        }
    }
    Ok(())
}

/// Issue 551: a changed row of an amended report keeps every match too. The hidden one counts first, and the
/// reviewer is still told that the earlier report holds another value.
#[tokio::test]
async fn an_amended_row_tells_of_the_earlier_result_when_another_match_is_hidden() -> R {
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    carmen_report(&a, "87", false).await?;
    let mut c = a.conn().await?;
    let hidden = accepted_result(&mut c, carmen, ("Glucosa", "92"), "2026-05-05", true).await?;
    drop(c);
    let doc = carmen_report(&a, "92", false).await?;
    let (id, old): (Uuid, Uuid) =
        sqlx::query_as("select id, observation_id from review_item where document_id = $1 and kind = 'amended_report'")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
    for (scopes, results, duplicate) in [
        (&["read:summary", "read:labs"][..], vec![old], false),
        (
            &["read:summary", "read:labs", "read:sensitive"][..],
            vec![hidden, old],
            true,
        ),
    ] {
        alex_on_carmen(&a, scopes).await?;
        let (s, card) = a.get("alex", &format!("/review/{id}")).await?;
        assert_eq!(s, StatusCode::OK, "{card}");
        let told: Vec<Uuid> = told_matches(&card)
            .iter()
            .filter_map(ownhealth_normalize::matched_observation)
            .collect();
        assert_eq!(told, results, "{card}");
        let has = |reason: &str| {
            card["reasons"]
                .as_array()
                .is_some_and(|all| all.contains(&json!(reason)))
        };
        assert!(has("amended_value") && has("conflict"), "{card}");
        assert_eq!(has("duplicate"), duplicate, "{card}");
    }
    Ok(())
}

/// Issue 551: a stored result can match a row in two ways, and the card tells of both.
#[tokio::test]
async fn a_result_with_another_comparator_is_told_as_a_maybe_and_as_a_conflict() -> R {
    use anyhow::Context;
    ownhealth_ingest_pdf::register();
    let a = app().await?;
    let mut c = a.conn().await?;
    let carmen = a.family.profile("carmen");
    accepted_result(&mut c, carmen, ("Creatinina", "<0.95"), "2026-05-05", false).await?;
    drop(c);
    let doc = carmen_report(&a, "92", false).await?;
    let rows = candidate_rows(&a, doc).await?;
    let (id, ..) = rows
        .iter()
        .find(|(.., payload)| payload["observation"]["printed_name"] == "Creatinina")
        .context("the row")?;
    alex_on_carmen(&a, &["read:summary", "read:labs"]).await?;
    let (_, card) = a.get("alex", &format!("/review/{id}")).await?;
    let told: Vec<Value> = told_matches(&card)
        .iter()
        .map(|check| check["reason"].clone())
        .collect();
    assert_eq!(json!(told), json!(["comparator_differs", "conflict"]), "{card}");
    Ok(())
}

/// Issue 551: an update of a record or a relative shows only to a reviewer who may read the one it would
/// replace, though the update itself carries no label.
#[tokio::test]
async fn an_update_shows_only_to_who_may_read_the_record_it_replaces() -> R {
    use ownhealth_core::family::{self, MemberIn};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let (doc, _) = lab_document(&mut c, &a, "carmen").await?;
    let (mut hidden, mut ordinary) = (Vec::new(), Vec::new());
    for labels in [vec!["mental_health".to_string()], Vec::new()] {
        let mut input = SrcIn::manual(None);
        input.profile_id = Some(carmen);
        let condition = json!({"profile_id": carmen, "text": "Synthetic", "sensitivity": labels});
        let condition = RecordIn::from_json("condition", condition)?;
        let src = SrcRef::New(input.clone());
        let condition = add_record(&mut c, &condition, &src, RecordOptions::new("person"))
            .await?
            .id;
        let mut member = MemberIn::new(carmen, "MGRMTH");
        member.display_name = Some("Synthetic relative".into());
        member.sensitivity = labels.clone();
        let relative = family::add(&mut c, &member, &SrcRef::New(input), "person", None, None)
            .await?
            .id;
        for payload in [
            json!({"projection": "record", "record_kind": "condition", "supersedes": condition,
                   "record": {"profile_id": carmen, "text": "Synthetic update"}}),
            json!({"projection": "family_member", "supersedes": relative,
                   "member": {"profile_id": carmen, "relationship": "MGRMTH", "sensitivity": []}}),
        ] {
            let item = ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(carmen),
                document_id: Some(doc),
                kind: "fhir_unmapped".into(),
                payload,
                ..ReviewItemIn::default()
            };
            let id = create_item(&mut c, &item).await?;
            if labels.is_empty() { &mut ordinary } else { &mut hidden }.push(id);
        }
    }
    drop(c);
    let ids = [hidden, ordinary.clone()].concat();
    let records = ["read:summary", "read:labs", "read:records"];
    let (opened, open) = alex_opens(&a, &records, &ids).await?;
    assert_eq!(
        opened, ordinary,
        "an update tells of a record the reviewer may not read"
    );
    assert_eq!(open, json!(2), "the open total follows");
    let all = [&records[..], &["read:sensitive"]].concat();
    let (opened, open) = alex_opens(&a, &all, &ids).await?;
    assert_eq!(opened, ids);
    assert_eq!(open, json!(4));
    // an item outlives its file when that moved to a profile that was deleted: it still names the record
    sqlx::query("update review_item set document_id = null where id = any($1)")
        .bind(&ids)
        .execute(&a.rt.pool)
        .await?;
    let (opened, _) = alex_opens(&a, &records, &ids).await?;
    assert_eq!(opened, ordinary, "an update without its file tells of a record");
    Ok(())
}

/// Issue 684: an update of an entry that a person withdrew names that entry. The question shows only to a reviewer
/// who may read the withdrawn one, though the update itself carries no label.
#[tokio::test]
async fn an_update_of_a_withdrawn_entry_shows_only_to_who_may_read_that_entry() -> R {
    use ownhealth_core::family::{self, MemberIn};
    use ownhealth_core::observations::retract_observation;
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record, retract_record};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let (doc, _) = lab_document(&mut c, &a, "carmen").await?;
    let (mut hidden, mut ordinary) = (Vec::new(), Vec::new());
    for (labels, day) in [
        (vec!["mental_health".to_string()], "2026-05-05"),
        (Vec::new(), "2026-05-06"),
    ] {
        let mut input = SrcIn::manual(None);
        input.profile_id = Some(carmen);
        let src = SrcRef::New(input);
        let reason = "entered by mistake";
        let condition = json!({"profile_id": carmen, "text": "Synthetic", "sensitivity": labels});
        let condition = RecordIn::from_json("condition", condition)?;
        let condition = add_record(&mut c, &condition, &src, RecordOptions::new("person"))
            .await?
            .id;
        retract_record(&mut c, "condition", condition, reason).await?;
        let mut member = MemberIn::new(carmen, "MGRMTH");
        member.display_name = Some("Synthetic relative".into());
        member.sensitivity = labels.clone();
        let relative = family::add(&mut c, &member, &src, "person", None, None).await?.id;
        family::retract(&mut c, relative, reason).await?;
        let result = accepted_result(&mut c, carmen, ("Ferritina", "87.65"), day, !labels.is_empty()).await?;
        retract_observation(&mut c, result, reason).await?;
        for (kind, payload) in [
            (
                "fhir_unmapped",
                json!({"projection": "record", "record_kind": "condition", "supersedes": condition,
                       "record": {"profile_id": carmen, "text": "Synthetic update"}}),
            ),
            (
                "fhir_unmapped",
                json!({"projection": "family_member", "supersedes": relative,
                       "member": {"profile_id": carmen, "relationship": "MGRMTH", "sensitivity": []}}),
            ),
            (
                "candidate_row",
                json!({"supersedes": result, "observation": lane_i::obs(carmen, "97", json!({})), "checks": []}),
            ),
        ] {
            let item = ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(carmen),
                document_id: Some(doc),
                kind: kind.into(),
                payload,
                ..ReviewItemIn::default()
            };
            let id = create_item(&mut c, &item).await?;
            if labels.is_empty() { &mut ordinary } else { &mut hidden }.push(id);
        }
    }
    drop(c);
    let ids = [hidden, ordinary.clone()].concat();
    let records = ["read:summary", "read:labs", "read:records"];
    let (opened, open) = alex_opens(&a, &records, &ids).await?;
    assert_eq!(
        opened, ordinary,
        "a question tells of an entry the reviewer may not read"
    );
    assert_eq!(open, json!(3), "the open total follows");
    let all = [&records[..], &["read:sensitive"]].concat();
    let (opened, open) = alex_opens(&a, &all, &ids).await?;
    assert_eq!(opened, ids);
    assert_eq!(open, json!(6));
    Ok(())
}

/// Issue 551: an item that would replace a stored result tells of it, and the card of an amended report holds
/// its value. A reviewer who may not read that result is shown neither the item nor its count.
#[tokio::test]
async fn an_item_that_replaces_a_result_shows_only_to_who_may_read_that_result() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let hidden = accepted_result(&mut c, carmen, ("Ferritina", "123.45"), "2026-05-05", true).await?;
    let ordinary = accepted_result(&mut c, carmen, ("Ferritina", "87.65"), "2026-05-06", false).await?;
    let mut items = Vec::new();
    for old in [hidden, ordinary] {
        for (kind, payload) in [
            (
                "amended_report",
                json!({"old_observation_id": old, "old_printed_value": "123.45"}),
            ),
            ("candidate_row", json!({"supersedes": old})),
        ] {
            let mut payload = payload;
            payload["observation"] = json!(lane_i::obs(carmen, "97", json!({})));
            payload["checks"] = json!([]);
            let item = ReviewItemIn {
                household_id: Some(a.family.household_id),
                profile_id: Some(carmen),
                kind: kind.into(),
                payload,
                ..ReviewItemIn::default()
            };
            items.push((kind, old, create_item(&mut c, &item).await?));
        }
    }
    drop(c);
    for (scopes, sees_hidden) in [
        (&["read:summary", "read:labs"][..], false),
        (&["read:summary", "read:labs", "read:sensitive"][..], true),
    ] {
        alex_on_carmen(&a, scopes).await?;
        let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
        assert_eq!(s, StatusCode::OK, "{listed}");
        for (kind, old, id) in &items {
            let shows = sees_hidden || *old == ordinary;
            let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
            let expected = if shows { StatusCode::OK } else { StatusCode::NOT_FOUND };
            assert_eq!(s, expected, "{kind}: {v}");
            assert_eq!(
                listed["items"].to_string().contains(&id.to_string()),
                shows,
                "{kind}: {listed}"
            );
            if !shows {
                let (s, v) = a
                    .post(
                        "alex",
                        &format!("/review/{id}/reject"),
                        Some(json!({"reason": "misread"})),
                    )
                    .await?;
                assert_eq!(s, StatusCode::NOT_FOUND, "{kind}: {v}");
            }
        }
        let count = if sees_hidden { 2 } else { 1 };
        assert_eq!(
            listed["open_by_kind"],
            json!({"amended_report": count, "candidate_row": count}),
            "{listed}"
        );
    }
    // the item's own category does not open a stored result of another one
    let vital = lane_i::obs(carmen, "80", json!({"category": "vital-signs"}));
    let mut c = a.conn().await?;
    let src = SrcRef::New(SrcIn::manual(None));
    let vital = commit_observation(&mut c, &vital, &src, CommitOptions::new("person"))
        .await?
        .id;
    let mut ids = Vec::new();
    for (kind, field) in [
        ("amended_report", "old_observation_id"),
        ("candidate_row", "supersedes"),
    ] {
        let mut payload = json!({"observation": lane_i::obs(carmen, "97", json!({})), "checks": []});
        payload[field] = json!(vital);
        let item = ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(carmen),
            kind: kind.into(),
            payload,
            ..ReviewItemIn::default()
        };
        ids.push(create_item(&mut c, &item).await?);
    }
    drop(c);
    for (vitals, expected) in [(false, StatusCode::NOT_FOUND), (true, StatusCode::OK)] {
        let mut scopes = vec!["read:summary", "read:labs", "read:sensitive"];
        scopes.extend(vitals.then_some("read:vitals"));
        alex_on_carmen(&a, &scopes).await?;
        for id in &ids {
            let (s, v) = a.get("alex", &format!("/review/{id}")).await?;
            assert_eq!(s, expected, "{v}");
        }
    }
    Ok(())
}

/// Issue 432: a re-derivation item of a result a band for pregnancy could judge has nothing to show a
/// reader without read:sensitive, who reads that result unassessed: it is not listed, not counted,
/// and answers as an unknown id does. Once granted read:sensitive the reader is shown it.
#[tokio::test]
async fn a_rederivation_of_a_result_a_pregnancy_band_could_judge_needs_read_sensitive() -> R {
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    alex_on_carmen(&a, &["read:summary", "read:labs"]).await?;
    let id = carmen_stored_glucose(&a).await?;
    // as an earlier version stored it (rows are immutable: bypass the trigger)
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("set local session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query("update observation set ref_basis = ref_basis - 'assumed_not_pregnant' where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("set local session_replication_role = origin")
        .execute(&mut *tx)
        .await?;
    assert_eq!(ownhealth_normalize::rederive(&mut tx, Some(carmen), None).await?, 1);
    tx.commit().await?;
    let item: Uuid = sqlx::query_scalar(
        "select id from review_item where profile_id = $1 and kind = 'rederive_diff' and status = 'open'",
    )
    .bind(carmen)
    .fetch_one(&a.rt.pool)
    .await?;
    let (s, list) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert!(!list.to_string().contains("rederive_diff"), "{list}");
    let (s, opened) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{opened}");
    let (s, dismissed) = a.post("alex", &format!("/review/{item}/dismiss"), None).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{dismissed}");
    assert_eq!(status_of(&a, item).await?, "open");
    // a reader with read:sensitive is shown it, and counts it
    alex_on_carmen(&a, &["read:summary", "read:labs", "read:sensitive"]).await?;
    let (s, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert_eq!(listed["open_by_kind"]["rederive_diff"], json!(1), "{listed}");
    let (s, one) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(s, StatusCode::OK, "{one}");
    Ok(())
}

/// Store `check` as the one `flag` check of a held item, with its reason.
async fn hold_flag_check(a: &App, item: Uuid, detail: &str) -> R {
    let check = json!([{"name": "flag", "ok": false, "reason": "flag_mismatch", "detail": detail}]);
    sqlx::query(
        "update review_item set reasons = array['flag_mismatch'], payload = jsonb_set(payload, '{checks}', \
           (select coalesce(jsonb_agg(c), '[]'::jsonb) from jsonb_array_elements(payload->'checks') c \
             where c->>'name' <> 'flag') || $2) where id = $1",
    )
    .bind(item)
    .bind(check)
    .execute(&a.rt.pool)
    .await?;
    Ok(())
}

/// A held result shown unassessed does not say what the range gave: the check that sets the sent flag
/// beside it goes with the range checks, and so does its reason. A check that reads no range stays.
#[tokio::test]
async fn a_withheld_held_result_does_not_say_what_the_range_gave() -> R {
    let a = app().await?;
    let item = carmen_held_glucose(&a).await?;
    let shown = async |scopes: &[&str]| -> anyhow::Result<Value> {
        alex_on_carmen(&a, scopes).await?;
        let (s, v) = a.get("alex", &format!("/review/{item}")).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        Ok(v)
    };
    let lab = ["read:summary", "read:labs"];
    let full = ["read:summary", "read:labs", "read:sensitive"];
    hold_flag_check(&a, item, "printed flag 'H' but the printed range gives N").await?;
    // the control: a reviewer who is shown the judgement is shown the check
    assert!(shown(&full).await?.to_string().contains("range gives N"));
    let withheld = shown(&lab).await?.to_string();
    assert!(!withheld.contains("range gives"), "{withheld}");
    assert!(!withheld.contains("flag_mismatch"), "{withheld}");
    carmen_pregnancy(&a).await?;
    let covered = shown(&full).await?.to_string();
    assert!(!covered.contains("range gives"), "{covered}");
    assert!(covered.contains("range_parse"), "{covered}");

    let pattern = "the printed pattern disagrees with the result in '1/80 homogeneous'";
    hold_flag_check(&a, item, pattern).await?;
    for scopes in [&lab[..], &full[..]] {
        let v = shown(scopes).await?;
        assert_eq!(v["reasons"], json!(["flag_mismatch"]), "{v}");
        assert!(v.to_string().contains(pattern), "{v}");
    }
    Ok(())
}

/// An item queued by an earlier release holds a second list of checks, made without the recorded
/// pregnancy, beside the ones made with it. It is shown as an item queued now is: only the first list
/// counts, under the one name, so a reader without read:sensitive cannot compare the two.
#[tokio::test]
async fn an_older_held_item_shows_one_list_of_checks() -> R {
    let a = app().await?;
    let item = carmen_held_glucose(&a).await?;
    let lab = ["read:summary", "read:labs"];
    alex_on_carmen(&a, &lab).await?;
    let (s, now) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(s, StatusCode::OK, "{now}");
    sqlx::query(
        "update review_item set payload = payload || jsonb_build_object('routing_checks', payload->'checks', \
           'checks', (payload->'checks') || $2) where id = $1",
    )
    .bind(item)
    .bind(json!([{"name": "synthetic_with_the_pregnancy", "ok": false, "reason": "range_parse", "detail": null}]))
    .execute(&a.rt.pool)
    .await?;
    let (s, older) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(s, StatusCode::OK, "{older}");
    assert_eq!(older, now);
    Ok(())
}

/// Issue 517: a recheck of a held result answers a reviewer without read:sensitive the same before and
/// after a pregnancy is recorded, whether they manage the profile or not, also when the source sent a
/// flag that the general range contradicts. A reviewer with it is told that no range judges.
#[tokio::test]
async fn a_recheck_tells_of_a_pregnancy_only_with_read_sensitive() -> R {
    let a = app().await?;
    let item = carmen_held_glucose(&a).await?;
    let high = json!([{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/v3-ObservationInterpretation",
        "code": "H"}]}]);
    sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{observation,fhir,interpretation}', $2) where id = $1",
    )
    .bind(item)
    .bind(high)
    .execute(&a.rt.pool)
    .await?;
    let recheck = async |role: &str, scopes: &[&str]| -> anyhow::Result<Value> {
        sqlx::query("update profile_grant set role = $3 where user_id = $1 and profile_id = $2")
            .bind(a.family.user("alex"))
            .bind(a.family.profile("carmen"))
            .bind(role)
            .execute(&a.rt.pool)
            .await?;
        alex_on_carmen(&a, scopes).await?;
        let (s, v) = a.post("alex", &format!("/review/{item}/recheck"), None).await?;
        assert_eq!(s, StatusCode::OK, "{role}: {v}");
        Ok(v)
    };
    let lab = ["read:summary", "read:labs"];
    let full = ["read:summary", "read:labs", "read:sensitive"];
    let roles = ["guardian", "caregiver"];
    let mut before = Vec::new();
    for role in roles {
        before.push(recheck(role, &lab).await?);
    }
    // the general range contradicts the sent flag: a check only a picked range gives
    assert!(
        before[0]["reasons"].to_string().contains("flag_mismatch"),
        "{}",
        before[0]
    );
    carmen_pregnancy(&a).await?;
    for (role, before) in roles.into_iter().zip(&before) {
        assert_eq!(
            &recheck(role, &lab).await?,
            before,
            "{role}: the recheck tells the pregnancy apart"
        );
        let told = recheck(role, &full).await?;
        let range: Vec<&Value> = told["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|check| check["name"] == "range")
            .map(|check| &check["reason"])
            .collect();
        assert_eq!(range, [&json!("range_parse")], "{role}: {told}");
    }
    Ok(())
}

/// What Alex, who manages Carmen's profile without read:sensitive, is shown in one scenario of
/// [`a_held_result_judged_in_a_pregnancy_reads_the_same_without_read_sensitive`]: the review list,
/// the held item and a recheck of it, the checks the item stores, and Carmen's results once the
/// item is accepted.
struct HeldShown {
    app: App,
    item: Uuid,
    stored_checks: Value,
    list: String,
    one: String,
    recheck: (StatusCode, String),
    results: String,
}

/// Carmen's glucose held for review from a file, imported once a pregnancy covers its date when
/// `pregnant`. The same data in both scenarios, inserted in the same order.
async fn held_in_pregnancy(pregnant: bool) -> anyhow::Result<HeldShown> {
    let a = app().await?;
    // Carmen has no login: Alex manages her profile, and reads her lab results without read:sensitive
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .bind(&["read:summary", "read:labs"][..])
        .execute(&a.rt.pool)
        .await?;
    if pregnant {
        carmen_pregnancy(&a).await?;
    }
    let item = carmen_held_glucose(&a).await?;
    let stored_checks: Value = sqlx::query_scalar("select payload->'checks' from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.rt.pool)
        .await?;
    let (s, list) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let (s, one) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(s, StatusCode::OK, "{one}");
    let (s, recheck) = a.post("alex", &format!("/review/{item}/recheck"), None).await?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_core::review::accept(&mut tx, item, a.family.user("alex"), None).await?;
    tx.commit().await?;
    let (rs, results) = a.get("alex", "/profiles/carmen/observations").await?;
    assert_eq!(rs, StatusCode::OK, "{results}");
    Ok(HeldShown {
        list: ids_and_instants_normalized(&list)?,
        one: ids_and_instants_normalized(&one)?,
        recheck: (s, ids_and_instants_normalized(&recheck)?),
        results: ids_and_instants_normalized(&results)?,
        app: a,
        item,
        stored_checks,
    })
}

/// Issues 432 and 517: a result held for review is judged on the range for women and says it assumed no
/// pregnancy, whether or not one is recorded. A reviewer without read:sensitive is shown it
/// unassessed in both: no flag, bounds, basis or picked range, no range check, and no reason only a
/// range check gave. The list, the item, a recheck and, once accepted, the results read the same,
/// byte for byte once ids and instants are normalized. With read:sensitive the item reads unassessed
/// where the pregnancy covers it, with the check that says why.
#[tokio::test]
async fn a_held_result_judged_in_a_pregnancy_reads_the_same_without_read_sensitive() -> R {
    let pregnant = held_in_pregnancy(true).await?;
    let control = held_in_pregnancy(false).await?;
    let range_reasons = |checks: &Value| -> Vec<Value> {
        checks
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["name"] == "range")
            .map(|c| c["reason"].clone())
            .collect()
    };
    // the pregnancy changes nothing the item stores
    assert_eq!(pregnant.stored_checks, control.stored_checks);
    assert_eq!(
        range_reasons(&control.stored_checks),
        [json!("assumed_not_pregnant")],
        "{}",
        control.stored_checks
    );
    // what the reviewer is shown does not depend on the pregnancy
    assert_eq!(pregnant.list, control.list, "the review list tells the pregnancy apart");
    assert_eq!(pregnant.one, control.one, "the held item tells the pregnancy apart");
    assert_eq!(pregnant.recheck.0, StatusCode::OK, "{}", pregnant.recheck.1);
    assert_eq!(
        pregnant.recheck, control.recheck,
        "the recheck tells the pregnancy apart"
    );
    // accepted, the result reads the same too: a range picked from those sent beside one for
    // pregnancy is a judgement, and a recorded pregnancy picks none
    assert_eq!(
        pregnant.results, control.results,
        "the results tell the pregnancy apart"
    );
    // and it shows the result unassessed, with no range check
    let one: Value = serde_json::from_str(&pregnant.one)?;
    assert_eq!(range_reasons(&one["payload"]["checks"]), Vec::<Value>::new(), "{one}");
    for key in ["interpretation", "ref_low", "ref_high", "ref_basis"] {
        assert_eq!(one["payload"]["observation"][key], Value::Null, "{key}: {one}");
    }
    assert!(
        !one["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|r| r == "range_parse"),
        "{one}"
    );
    // a reviewer with read:sensitive is shown it unassessed, and why
    let a = &pregnant.app;
    alex_on_carmen(a, &["read:summary", "read:labs", "read:sensitive"]).await?;
    let (s, full) = a.get("alex", &format!("/review/{}", pregnant.item)).await?;
    assert_eq!(s, StatusCode::OK, "{full}");
    assert_eq!(
        range_reasons(&full["payload"]["checks"]),
        [json!("range_parse")],
        "{full}"
    );
    assert_eq!(full["payload"]["observation"]["interpretation"], Value::Null, "{full}");
    // where no pregnancy is recorded that reviewer is shown the judgement as stored
    let a = &control.app;
    alex_on_carmen(a, &["read:summary", "read:labs", "read:sensitive"]).await?;
    let (s, full) = a.get("alex", &format!("/review/{}", control.item)).await?;
    assert_eq!(s, StatusCode::OK, "{full}");
    assert_eq!(full["payload"]["checks"], control.stored_checks, "{full}");
    assert_eq!(full["payload"]["observation"]["interpretation"], json!("N"), "{full}");
    Ok(())
}

type StoredJudgement = (Option<String>, Option<f64>, Option<f64>, Value);

/// What Alex, managing Carmen's profile without read:sensitive, sees after importing a lab row
/// whose range check fails only under a pregnancy band.
struct RoutedShown {
    app: App,
    held_count: i64,
    stored: Option<StoredJudgement>,
    list: String,
    me_open: Value,
    pending_docs: String,
    observations: String,
    held_bulk: (StatusCode, String),
}

async fn mcp_list_pending_documents(a: &App, user: &str, profile: &str) -> anyhow::Result<Value> {
    mcp_read(a, user, profile, "list_pending_documents").await
}

/// How many open review items get_health_status tells an agent of `user` without read:sensitive.
async fn mcp_review_open(a: &App, user: &str, profile: &str) -> anyhow::Result<Value> {
    let status = mcp_read(a, user, profile, "get_health_status").await?;
    let open = status["structuredContent"]["data"]["review_open"].clone();
    anyhow::ensure!(open.is_i64(), "no count: {status}");
    Ok(open)
}

/// What `tool` answers about `profile` to an agent of `user` without read:sensitive.
async fn mcp_read(a: &App, user: &str, profile: &str, tool: &str) -> anyhow::Result<Value> {
    mcp_call(a, user, profile, tool, json!({"profile": profile})).await
}

/// What `tool` answers to an agent of `user` without read:sensitive, for these arguments.
async fn mcp_call(a: &App, user: &str, profile: &str, tool: &str, arguments: Value) -> anyhow::Result<Value> {
    use axum::body::Body;
    use http::{Request, header};
    use tower::ServiceExt as _;

    let mut c = a.rt.pool.acquire().await?;
    let tok = ownhealth_auth::tokens::create_token(
        &mut c,
        &ownhealth_auth::tokens::TokenIn {
            user_id: a.family.user(user),
            label: "synthetic-pending-check",
            profile_ids: vec![a.family.profile(profile)],
            scopes: vec!["read:summary".into(), "read:labs".into(), "write:propose".into()],
            default_profile: None,
            days: 30,
            identity_mode: "full",
            lang: "en",
            units: "si",
        },
    )
    .await?;
    drop(c);
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": arguments,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let req = Request::post("/mcp")
        .header("host", "127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {}", tok.plaintext))
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "tools/call")
        .header("mcp-name", tool)
        .body(Body::from(call.to_string()))?;
    let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 24).await?;
    let v: Value = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(v.get("error").is_none(), "MCP error: {v}");
    Ok(v["result"].clone())
}

async fn imported_in_pregnancy(pregnant: bool) -> anyhow::Result<RoutedShown> {
    let a = app().await?;
    sqlx::query("update profile_grant set role = 'guardian', categories = $3 where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .bind(&["read:summary", "read:labs", "read:records"][..])
        .execute(&a.rt.pool)
        .await?;
    if pregnant {
        carmen_pregnancy(&a).await?;
    }
    let doc_id = carmen_banded_glucose_doc(&a, "auto", false).await?;
    let held_count: i64 = sqlx::query_scalar(
        "select count(*) from review_item where document_id = $1 and kind = 'candidate_row' and status = 'open'",
    )
    .bind(doc_id)
    .fetch_one(&a.rt.pool)
    .await?;
    let stored: Option<StoredJudgement> = sqlx::query_as(
        "select interpretation, ref_low::double precision, ref_high::double precision, ref_basis \
         from observation where document_id = $1 and status = 'current'",
    )
    .bind(doc_id)
    .fetch_optional(&a.rt.pool)
    .await?;
    let (s, list) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let (s, me) = a.get("alex", "/me").await?;
    assert_eq!(s, StatusCode::OK, "{me}");
    let pending = mcp_list_pending_documents(&a, "alex", "carmen").await?;
    let (s, observations) = a.get("alex", "/profiles/carmen/observations").await?;
    assert_eq!(s, StatusCode::OK, "{observations}");
    // Also check bulk_accept on a held document with the same pregnancy-banded row.
    let held_doc = carmen_banded_glucose_doc(&a, "bulk", true).await?;
    let (bs, bulk) = a
        .post("alex", "/review/bulk-accept", Some(json!({"document_id": held_doc})))
        .await?;
    Ok(RoutedShown {
        app: a,
        held_count,
        stored,
        list: ids_and_instants_normalized(&list)?,
        me_open: me["review_open"].clone(),
        pending_docs: ids_and_instants_normalized(&pending)?,
        observations: ids_and_instants_normalized(&observations)?,
        held_bulk: (bs, ids_and_instants_normalized(&bulk)?),
    })
}

/// Issue 432: auto-accept, bulk_accept and pending-document counts route on the judgement made
/// without a recorded pregnancy. Importing the same lab row whose range check fails only under a
/// pregnancy band auto-accepts for both pregnant and non-pregnant profiles; a reader without
/// read:sensitive sees identical review lists, counts, bulk_accept results, pending documents and
/// observations. The stored row is the same too (issue 517), and a reader with read:sensitive reads
/// it unassessed where the pregnancy covers it.
#[tokio::test]
async fn an_imported_result_with_a_pregnancy_range_routes_the_same_without_read_sensitive() -> R {
    let pregnant = imported_in_pregnancy(true).await?;
    let control = imported_in_pregnancy(false).await?;
    // both profiles route identically: both auto-accepted, neither held
    assert_eq!(pregnant.held_count, 0, "pregnancy caused row to be held for review");
    assert_eq!(control.held_count, 0, "control row should auto-accept");
    assert_eq!(pregnant.list, control.list, "review list tells the pregnancy apart");
    assert_eq!(
        pregnant.me_open, control.me_open,
        "review_open count tells the pregnancy apart"
    );
    assert_eq!(
        pregnant.pending_docs, control.pending_docs,
        "MCP list_pending_documents tells the pregnancy apart"
    );
    assert_eq!(
        pregnant.observations, control.observations,
        "observations tell the pregnancy apart"
    );
    assert_eq!(pregnant.held_bulk.0, StatusCode::OK, "{}", pregnant.held_bulk.1);
    assert_eq!(
        pregnant.held_bulk, control.held_bulk,
        "bulk_accept tells the pregnancy apart"
    );
    let bulk_val: Value = serde_json::from_str(&pregnant.held_bulk.1)?;
    assert_eq!(
        bulk_val["accepted"].as_array().map(Vec::len),
        Some(1),
        "bulk_accept should accept the held row: {}",
        pregnant.held_bulk.1
    );
    // the pregnancy changes nothing that is stored: the general range, with the assumption said
    assert_eq!(
        pregnant.stored, control.stored,
        "the stored row depends on the pregnancy"
    );
    let (c_flag, c_low, c_high, c_basis) = control.stored.expect("control row auto-accepted");
    assert_eq!(
        (c_flag.as_deref(), c_low, c_high),
        (Some("N"), Some(70.0), Some(100.0)),
        "{c_basis}"
    );
    assert_eq!(c_basis["pregnancy_range_sent"], json!(true), "{c_basis}");
    assert_eq!(c_basis["assumed_not_pregnant"], json!(true), "{c_basis}");
    // a reader with read:sensitive is shown it with the pregnancy applied
    let a = &pregnant.app;
    alex_on_carmen(a, &["read:summary", "read:labs", "read:sensitive"]).await?;
    let (s, sensitive_obs) = a.get("alex", "/profiles/carmen/observations").await?;
    assert_eq!(s, StatusCode::OK, "{sensitive_obs}");
    let row = &sensitive_obs["items"][0];
    assert_eq!(row["interpretation"], Value::Null, "{row}");
    assert_eq!(row["ref_low"], Value::Null, "{row}");
    assert_eq!(row["ref_high"], Value::Null, "{row}");
    Ok(())
}

/// Issue 432: an agent's proposed change to a result keeps the checks for a date a pregnancy covers
/// and, where they differ, those for any other date (`unassessed_checks`). The review card shows a
/// reviewer without read:sensitive the second in place of `checks`. This proposal does not say its
/// date, so a reviewer with it is shown the first. Nobody is shown `unassessed_checks` itself.
#[tokio::test]
async fn a_change_card_shows_the_unassessed_checks_to_a_reviewer_without_read_sensitive() -> R {
    use ownhealth_core::review::{ChangeCheck, ChangeDraft, ChangeOp, MCP_CHANGE_KIND, McpChange};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let check = |code: &str, severity: &str| ChangeCheck {
        code: code.into(),
        severity: severity.into(),
    };
    let mut fields = serde_json::Map::new();
    fields.insert("value".into(), json!("22"));
    let payload = serde_json::to_value(McpChange {
        draft: ChangeDraft {
            record_kind: "observation".into(),
            op: ChangeOp::Add,
            target: None,
            reason: None,
            fields: Some(fields),
            based_on: Vec::new(),
        },
        category: "read:labs".into(),
        sensitive: false,
        manage: false,
        checks: vec![check("synthetic_judged_in_pregnancy", "warning")],
        previous_fields: serde_json::Map::new(),
        next_fields: None,
        required_documents: Vec::new(),
        replaces_note: None,
        unassessed_checks: Some(vec![check("synthetic_judged_as_not_pregnant", "info")]),
    })?;
    let mut c = a.conn().await?;
    let id = create_item(
        &mut c,
        &ReviewItemIn {
            household_id: Some(a.family.household_id),
            profile_id: Some(carmen),
            kind: MCP_CHANGE_KIND.into(),
            payload,
            ..ReviewItemIn::default()
        },
    )
    .await?;
    drop(c);
    let listed_payload = |listed: &Value| {
        listed["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["id"] == json!(id))
            .map(|i| i["payload"].clone())
            .unwrap_or(Value::Null)
    };
    // without read:sensitive: the unassessed checks, in the item and in the list alike
    alex_on_carmen(&a, &["read:summary", "read:labs"]).await?;
    let (s, without) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::OK, "{without}");
    assert_eq!(
        without["payload"]["checks"],
        json!([{"code": "synthetic_judged_as_not_pregnant", "severity": "info"}]),
        "{without}"
    );
    assert!(without["payload"].get("unassessed_checks").is_none(), "{without}");
    let (_, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(listed_payload(&listed), without["payload"], "{listed}");
    // with read:sensitive: the checks as judged
    alex_on_carmen(&a, &["read:summary", "read:labs", "read:sensitive"]).await?;
    let (s, with) = a.get("alex", &format!("/review/{id}")).await?;
    assert_eq!(s, StatusCode::OK, "{with}");
    assert_eq!(
        with["payload"]["checks"],
        json!([{"code": "synthetic_judged_in_pregnancy", "severity": "warning"}]),
        "{with}"
    );
    assert!(with["payload"].get("unassessed_checks").is_none(), "{with}");
    let (_, listed) = a.get("alex", "/review?profile=carmen").await?;
    assert_eq!(listed_payload(&listed), with["payload"], "{listed}");
    Ok(())
}

/// One correction of a result on Carmen's profile that an agent of Alex's, with every scope the
/// checks need, sends through `propose_change`: the id of its review item and the checks the agent
/// was answered with. The result is new for each call: 18 on 2026-04-10 with a range for women beside
/// one for pregnancy, and what `row` says of it.
async fn propose_on_carmen(a: &App, row: Value, fields: Value) -> anyhow::Result<(Uuid, Value)> {
    use axum::body::Body;
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use tower::ServiceExt as _;

    let scopes = [&CARD_FULL[..], &["write:propose"]].concat();
    alex_on_carmen(a, &scopes).await?;
    let (alex, carmen) = (a.family.user("alex"), a.family.profile("carmen"));
    let mut c = a.conn().await?;
    let group = format!("synthetic_banded_{}", Uuid::new_v4().simple());
    let mut seeded = json!({
        "profile_id": carmen, "category": "laboratory", "source_kind": "clinical",
        "printed_name": group, "printed_value": "18", "printed_unit": "mg/dL",
        "printed_ref_range": "Women: 15 - 25; Pregnancy: 12 - 20",
        "alias_group": group, "derivation_version": "test",
        "effective_at": "2026-04-10T12:00:00Z"
    });
    if let (Value::Object(seeded), Value::Object(row)) = (&mut seeded, row) {
        seeded.extend(row);
    }
    let row = ObservationIn::from_json(seeded)?;
    let src = SrcRef::New(SrcIn::manual(Some(alex)));
    let stored = commit_observation(&mut c, &row, &src, CommitOptions::new("person"))
        .await?
        .id;
    let token = ownhealth_auth::tokens::create_token(
        &mut c,
        &ownhealth_auth::tokens::TokenIn {
            user_id: alex,
            label: "synthetic-proposer",
            profile_ids: vec![carmen],
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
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
    let call = async |name: &str, arguments: Value| -> anyhow::Result<Value> {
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
            .body(Body::from(body.to_string()))?;
        let res = ownhealth_mcp::router(a.rt.clone()).oneshot(req).await?;
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1 << 24).await?)?;
        anyhow::ensure!(body["result"]["isError"] == json!(false), "{name}: {body}");
        Ok(body["result"]["structuredContent"]["data"].clone())
    };
    let listed = call(
        "list_records",
        json!({"profile": "carmen", "kind": "observation", "id": stored}),
    )
    .await?;
    let queued = call(
        "propose_change",
        json!({
            "profile": "carmen", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
            "target": {"id": stored, "version": listed["records"][0]["version"]},
            "reason": "Synthetic correction", "fields": fields,
        }),
    )
    .await?;
    Ok((
        serde_json::from_value(queued["proposal_id"].clone())?,
        queued["checks"].clone(),
    ))
}

/// The checks on the card of `item`, the same in the item and in the list, as Alex is shown them
/// with `scopes` on Carmen's profile.
async fn card_checks(a: &App, item: Uuid, scopes: &[&str]) -> anyhow::Result<Value> {
    alex_on_carmen(a, scopes).await?;
    let (s, card) = a.get("alex", &format!("/review/{item}")).await?;
    anyhow::ensure!(s == StatusCode::OK, "{card}");
    anyhow::ensure!(card["payload"].get("unassessed_checks").is_none(), "{card}");
    let (_, listed) = a.get("alex", "/review?profile=carmen").await?;
    let in_list = listed["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|i| i["id"] == json!(item))
        .ok_or_else(|| anyhow::anyhow!("not listed: {listed}"))?;
    anyhow::ensure!(in_list["payload"] == card["payload"], "{listed}");
    Ok(card["payload"]["checks"].clone())
}

const CARD_LAB: [&str; 3] = ["read:summary", "read:labs", "read:vitals"];
const CARD_FULL: [&str; 4] = ["read:summary", "read:labs", "read:vitals", "read:sensitive"];

/// Issue 522: a pregnancy recorded after a correction was proposed puts the warning on its card, for a
/// reviewer with read:sensitive only. A proposal that moves the result to a date the pregnancy does
/// not cover never has it, and neither has a male profile.
#[tokio::test]
async fn a_change_card_warns_of_a_pregnancy_recorded_after_the_proposal() -> R {
    let a = app().await?;
    let warning = json!([{"code": "range_parse", "severity": "warning"}]);
    let (covered, told) = propose_on_carmen(&a, json!({}), json!({"value": "22"})).await?;
    assert_eq!(told, json!([]), "no pregnancy is recorded yet");
    let (moved, _) = propose_on_carmen(&a, json!({}), json!({"value": "22", "timing": {"date": "2025-06-20"}})).await?;
    assert_eq!(card_checks(&a, covered, &CARD_FULL).await?, json!([]));
    assert_eq!(card_checks(&a, covered, &CARD_LAB).await?, json!([]));

    carmen_pregnancy(&a).await?;
    assert_eq!(card_checks(&a, covered, &CARD_FULL).await?, warning);
    assert_eq!(card_checks(&a, moved, &CARD_FULL).await?, json!([]));
    assert_eq!(
        card_checks(&a, covered, &CARD_LAB).await?,
        json!([]),
        "the card tells a lab reader of the pregnancy"
    );

    sqlx::query("update profile set sex_at_birth = 'male' where id = $1")
        .bind(a.family.profile("carmen"))
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(card_checks(&a, covered, &CARD_FULL).await?, json!([]));
    Ok(())
}

/// Issue 522: the warning of a correction proposed during a recorded pregnancy leaves its card once
/// that pregnancy is retracted.
#[tokio::test]
async fn a_change_card_drops_the_warning_of_a_retracted_pregnancy() -> R {
    use ownhealth_core::health_log::{self as log, kinds};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    carmen_pregnancy(&a).await?;
    let warning = json!([{"code": "range_parse", "severity": "warning"}]);
    let (item, told) = propose_on_carmen(&a, json!({}), json!({"value": "22"})).await?;
    assert_eq!(told, warning);
    assert_eq!(card_checks(&a, item, &CARD_FULL).await?, warning);
    assert_eq!(card_checks(&a, item, &CARD_LAB).await?, json!([]));

    let mut tx = a.rt.pool.begin().await?;
    let episode: Uuid =
        sqlx::query_scalar("select id from pregnancy_episode where profile_id = $1 and status = 'current'")
            .bind(carmen)
            .fetch_one(&mut *tx)
            .await?;
    log::retract(&mut tx, kinds::PREGNANCY_EPISODE, carmen, episode, "synthetic").await?;
    tx.commit().await?;
    assert_eq!(card_checks(&a, item, &CARD_FULL).await?, json!([]));
    assert_eq!(card_checks(&a, item, &CARD_LAB).await?, json!([]));
    Ok(())
}

/// A correction that moves a result to a category of another scope does not quote its previous
/// fields, its date included. Its card keeps the checks it was proposed with: no warning where no
/// pregnancy was recorded.
#[tokio::test]
async fn a_change_card_without_a_date_does_not_warn_of_a_pregnancy_nobody_recorded() -> R {
    let a = app().await?;
    let (item, told) = propose_on_carmen(
        &a,
        json!({"source_kind": "self_reported"}),
        json!({"value": "22", "category": "vital", "range": "Women: 15 - 26; Pregnancy: 12 - 20"}),
    )
    .await?;
    assert_eq!(told, json!([]));
    assert_eq!(card_checks(&a, item, &CARD_FULL).await?, json!([]));
    Ok(())
}

/// A range kept as evidence only (its bounds and its text are on different scales) judges nothing, so
/// a recorded pregnancy adds no warning to the card of a correction that keeps it.
#[tokio::test]
async fn a_change_card_does_not_warn_about_a_range_that_judges_nothing() -> R {
    let a = app().await?;
    carmen_pregnancy(&a).await?;
    let inactive = json!({"ref_basis": {"source": "printed", "unit": "mg/dL", "lang": "en", "inactive": true}});
    let (item, told) = propose_on_carmen(&a, inactive, json!({"value": "22"})).await?;
    assert_eq!(told, json!([]));
    assert_eq!(card_checks(&a, item, &CARD_FULL).await?, json!([]));
    Ok(())
}

/// Issue 432: a reader without read:sensitive is shown a man's results as judged, so a pregnancy
/// recorded on his profile must not change them: the results list is the same before and after a
/// re-derivation.
#[tokio::test]
async fn a_pregnancy_recorded_on_a_male_profile_changes_nothing_without_read_sensitive() -> R {
    use ownhealth_core::observations::{CommitOptions, EffectiveTiming, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    alex_on_carmen(&a, &["read:summary", "read:labs"]).await?;
    let mut tx = a.rt.pool.begin().await?;
    sqlx::query("update profile set sex_at_birth = 'male' where id = $1")
        .bind(carmen)
        .execute(&mut *tx)
        .await?;
    let n = ownhealth_normalize::normalize_row(
        &mut tx,
        &ownhealth_normalize::RowIn {
            profile_id: carmen,
            printed_name: "Hemoglobina",
            printed_value: "13,0",
            printed_unit: Some("g/dL"),
            printed_range: Some("Mujeres: 12,0-16,0; Hombres: 13,5-17,5; 3er trimestre: 11,0-14,0"),
            printed_flag: None,
            timing: EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339("2026-05-12T09:00:00+02:00")?),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
    )
    .await?;
    commit_observation(
        &mut tx,
        &n.observation,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    tx.commit().await?;
    let (s, before) = a.get("alex", "/profiles/carmen/observations").await?;
    assert_eq!(s, StatusCode::OK, "{before}");
    assert_eq!(before["items"][0]["interpretation"], json!("L"), "{before}");
    carmen_pregnancy(&a).await?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(carmen), None).await?;
    tx.commit().await?;
    let (s, after) = a.get("alex", "/profiles/carmen/observations").await?;
    assert_eq!(s, StatusCode::OK, "{after}");
    assert_eq!(after["items"], before["items"], "the results tell the pregnancy apart");
    Ok(())
}

/// Issue 432: the summary's engine reads a result a band for pregnancy could judge unassessed. The
/// range picked from those its source sent is part of that judgement (a recorded pregnancy picks
/// none), so the engine reads no range text either.
#[tokio::test]
async fn the_summary_reads_no_picked_range_of_a_result_a_pregnancy_could_judge() -> R {
    let a = app().await?;
    let held = carmen_held_glucose(&a).await?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_core::review::accept(&mut tx, held, a.family.user("alex"), None).await?;
    let pack = ownhealth_rules::load_pack()?;
    let day = chrono::NaiveDate::from_ymd_opt(2026, 5, 13).expect("date");
    let carmen = a.family.profile("carmen");
    let ev = ownhealth_rules::engine::evaluate(&mut tx, carmen, day, &pack, None, None).await?;
    let point = ev
        .series
        .get("glucose")
        .and_then(|p| p.last())
        .expect("the glucose result");
    assert!(point.value.is_some(), "the value itself stays");
    assert_eq!(
        (point.ref_text.as_deref(), point.ref_low, point.ref_high),
        (None, None, None)
    );
    Ok(())
}

/// Imports a report of Carmen, collected on `day`, with the job an upload queues. Returns the document and the job.
async fn imported_by_a_job(
    a: &App,
    report_id: &str,
    day: &str,
    rows: Vec<ownhealth_core::demo_pdf::LabRow>,
) -> anyhow::Result<(Uuid, i64)> {
    use ownhealth_core::demo_pdf::{LabReport, lab_report_pdf};
    ownhealth_ingest_pdf::register();
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: day,
        report_id,
        pages: vec![rows],
    });
    file_imported_by(a, "import.pdf", "application/pdf", &pdf).await
}

/// Stores a file of Carmen's and runs its import as a job of `kind`. Returns the document and the job.
async fn file_imported_by(a: &App, kind: &str, mime: &str, bytes: &[u8]) -> anyhow::Result<(Uuid, i64)> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::jobs::{EnqueueOptions, drain, enqueue};
    let carmen = a.family.profile("carmen");
    let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(carmen), bytes)?;
    let mut tx = a.rt.pool.begin().await?;
    let new = NewDocument::upload(a.family.household_id, Some(carmen), &sha, mime, bytes.len() as i64);
    let doc = create_document(&mut tx, &new).await?.id;
    let payload = json!({"document_id": doc, "profile_id": carmen, "filename": "report"});
    let job = enqueue(&mut tx, kind, &payload, EnqueueOptions::default()).await?;
    tx.commit().await?;
    let job = job.ok_or_else(|| anyhow::anyhow!("no job was queued"))?;
    drain(&a.rt.job_context(), "core", 5, Some(&[kind.to_string()])).await?;
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(job)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done");
    Ok((doc, job))
}

/// The result of `job` as Alex reads it with `scopes`, by its id and in the list, without the document's id.
async fn job_result(a: &App, scopes: &[&str], job: i64) -> anyhow::Result<Value> {
    alex_on_carmen(a, scopes).await?;
    let mut shown = Vec::new();
    for uri in [format!("/jobs?ids={job}"), "/jobs?limit=200".to_string()] {
        let (status, body) = a.get("alex", &uri).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let jobs = body["jobs"].as_array().into_iter().flatten();
        let mut result = jobs
            .filter(|j| j["id"] == json!(job))
            .map(|j| j["result"].clone())
            .next()
            .unwrap_or_default();
        if let Some(fields) = result.as_object_mut() {
            fields.shift_remove("document_id");
        }
        shown.push(result);
    }
    assert_eq!(shown[0], shown[1], "by id and in the list");
    Ok(shown.remove(0))
}

/// Moves `document` to Lucia's profile, as its assign route does.
async fn move_to_lucia(a: &App, document: Uuid) -> R {
    let mut tx = a.rt.pool.begin().await?;
    let (to, by) = (a.family.profile("lucia"), a.family.user("alex"));
    ownhealth_ingest_pdf::assign_document_as_system(&mut tx, &a.rt.blobs, document, to, by, None).await?;
    tx.commit().await?;
    Ok(())
}

/// Alex reaches Carmen's profile and no longer Lucia's.
async fn alex_leaves_lucia(a: &App) -> R {
    sqlx::query("delete from profile_grant where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("lucia"))
        .execute(&a.rt.pool)
        .await?;
    Ok(())
}

/// Issue 621: a finished import counted its matches with an earlier file, and kept telling of them once that file
/// had moved to another profile. It then reads as the import of the same file with no earlier one.
#[tokio::test]
async fn i621_a_finished_import_tells_of_no_match_with_a_file_that_left() -> R {
    let (names, day) = (SIX_TESTS, "05/05/2026");
    // (the reason, the sample id of the earlier file)
    for (reason, sample) in [
        ("near_duplicate", "LN-621-1"),
        ("identical_in_earlier_edition", "LN-621-2"),
    ] {
        let twin = app().await?;
        let (_, job) = imported_by_a_job(&twin, "LN-621-2", day, day_rows(&names, 0)).await?;
        let expected = job_result(&twin, &SENSITIVE_READER, job).await?;
        assert_eq!(expected["accepted"], json!(names.len()), "{reason}: {expected}");

        let a = app().await?;
        // the same rows on the page, in another order, so that the bytes differ
        let mut rows = day_rows(&names, 0);
        if reason == "identical_in_earlier_edition" {
            rows.reverse();
        }
        let (earlier, _) = imported_by_a_job(&a, sample, day, rows).await?;
        if reason == "near_duplicate" {
            // the same words, of ten days before: no edition of the second file, and no result near its day
            sqlx::query("update document set collected_at = collected_at - interval '10 days' where id = $1")
                .bind(earlier)
                .execute(&a.rt.pool)
                .await?;
            let mut tx = editing_stored(&a).await?;
            sqlx::query(
                "update observation set effective_at = effective_at - interval '10 days', \
                 effective_date = effective_date - 10 where document_id = $1",
            )
            .bind(earlier)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        let (_, job) = imported_by_a_job(&a, "LN-621-2", day, day_rows(&names, 0)).await?;
        let before = job_result(&a, &SENSITIVE_READER, job).await?;
        assert!(before["reasons"][reason].is_i64(), "{reason}: {before}");
        assert_eq!(job_result(&a, &LAB_READER, job).await?, Value::Null, "{reason}");
        if reason == "near_duplicate" {
            // on the same profile, the earlier file is one this reader has no scope for
            for (kind, shown) in [("discharge", &expected), ("lab_report", &before)] {
                sqlx::query("update document set doc_type = $2 where id = $1")
                    .bind(earlier)
                    .bind(kind)
                    .execute(&a.rt.pool)
                    .await?;
                let counts = job_result(&a, &SENSITIVE_READER, job).await?;
                assert_eq!(&counts, shown, "{reason}: the earlier file is a {kind}");
            }
        }
        move_to_lucia(&a, earlier).await?;
        let both = job_result(&a, &SENSITIVE_READER, job).await?;
        if reason == "near_duplicate" {
            // its item shows only while both files are on the profile
            assert_eq!(both, expected, "{reason}: opens both");
        } else {
            assert_eq!(both, before, "{reason}: opens both");
        }
        alex_leaves_lucia(&a).await?;
        assert_eq!(job_result(&a, &SENSITIVE_READER, job).await?, expected, "{reason}");
        assert_eq!(job_result(&a, &LAB_READER, job).await?, Value::Null, "{reason}");
    }
    Ok(())
}

/// Issue 621: the rows of a report that amend an earlier one show to nobody once that one has moved. The finished
/// import counts none of them as waiting, and reads as the import of the same file with no earlier one. The same
/// holds for rows that the chosen date order has moved to another day (#647).
#[tokio::test]
async fn i621_a_finished_import_counts_no_amendment_of_a_file_that_left() -> R {
    let (names, day) = (["Glucosa", "Creatinina"], "05/05/2026");
    let twin = app().await?;
    let (_, job) = imported_by_a_job(&twin, "LN-621-2", day, day_rows(&names, 1)).await?;
    let expected = job_result(&twin, &SENSITIVE_READER, job).await?;
    for moved in [false, true] {
        an_amendment_counts_while_its_file_opens(moved, &expected).await?;
    }
    Ok(())
}

async fn an_amendment_counts_while_its_file_opens(moved: bool, expected: &Value) -> R {
    let (names, day) = (["Glucosa", "Creatinina"], "05/05/2026");
    let a = app().await?;
    let (earlier, _) = imported_by_a_job(&a, "LN-621-1", day, day_rows(&names, 0)).await?;
    sqlx::query("update document set flags = flags - 'sample_hash' where id = $1")
        .bind(earlier)
        .execute(&a.rt.pool)
        .await?;
    let (doc, job) = imported_by_a_job(&a, "LN-621-2", day, day_rows(&names, 1)).await?;
    if moved {
        // as an answer to the date order writes them
        let rows = sqlx::query(
            "update review_item set kind = 'candidate_row', observation_id = null, \
             payload = payload - '{old_observation_id,old_printed_value,old_document_id}'::text[] \
               || jsonb_build_object('moved_from_result', payload->'old_observation_id') \
             where document_id = $1 and kind = 'amended_report'",
        )
        .bind(doc)
        .execute(&a.rt.pool)
        .await?;
        assert_eq!(rows.rows_affected(), 2);
    }
    let cards = async || -> anyhow::Result<usize> {
        let (_, list) = a
            .get("alex", &format!("/review?profile=carmen&document_id={doc}"))
            .await?;
        Ok(list["items"].as_array().map_or(0, Vec::len))
    };
    let before = job_result(&a, &SENSITIVE_READER, job).await?;
    assert_eq!(before["reasons"]["amended_value"], json!(2), "{before}");
    assert_eq!((&before["queued"], cards().await?), (&json!(2), 2), "{before}");
    move_to_lucia(&a, earlier).await?;
    // who opens the file on its new profile keeps the cards and the counts
    let both = job_result(&a, &SENSITIVE_READER, job).await?;
    assert_eq!((&both, cards().await?), (&before, 2), "opens both");
    alex_leaves_lucia(&a).await?;
    let after = job_result(&a, &SENSITIVE_READER, job).await?;
    assert_eq!(
        (&after["queued"], cards().await?),
        (&json!(0), 0),
        "moved {moved}: {after}"
    );
    assert_eq!(&after, expected, "moved {moved}");
    Ok(())
}

/// Issue 621: one amendment that names no result that can be read hides the matches of its own import, and no more:
/// the list and every other job still answer.
#[tokio::test]
async fn i621_an_amendment_with_an_unreadable_id_hides_only_its_own_matches() -> R {
    let (names, day) = (["Glucosa", "Creatinina"], "05/05/2026");
    let a = app().await?;
    let (earlier, _) = imported_by_a_job(&a, "LN-621-1", day, day_rows(&names, 0)).await?;
    sqlx::query("update document set flags = flags - 'sample_hash' where id = $1")
        .bind(earlier)
        .execute(&a.rt.pool)
        .await?;
    let (doc, job) = imported_by_a_job(&a, "LN-621-2", day, day_rows(&names, 1)).await?;
    let (_, other) = imported_by_a_job(&a, "LN-621-3", "20/06/2026", day_rows(&names, 1)).await?;
    let untouched = job_result(&a, &SENSITIVE_READER, other).await?;
    for id in [json!("synthetic"), json!(""), json!(7), Value::Null] {
        sqlx::query(
            "update review_item set payload = payload || jsonb_build_object('old_observation_id', $2::jsonb) \
             where id = (select id from review_item where document_id = $1 and kind = 'amended_report' \
                         order by id limit 1)",
        )
        .bind(doc)
        .bind(&id)
        .execute(&a.rt.pool)
        .await?;
        let shown = job_result(&a, &SENSITIVE_READER, job).await?;
        assert_eq!(shown["reasons"].get("amended_value"), None, "{id}: {shown}");
        assert_eq!(job_result(&a, &SENSITIVE_READER, other).await?, untouched, "{id}");
    }
    Ok(())
}

/// Issue 621: rows held because another sample's report holds the same results are counted for who may open that
/// report. Each check names its result, and the count is settled by those names: a check that names none, as the
/// imports before issue 551 wrote them, or that has no detail at all, hides the count.
#[tokio::test]
async fn i621_a_finished_import_counts_matches_only_while_every_check_names_its_result() -> R {
    // what one check becomes, or nothing: the earlier file moves then
    for edit in [
        None,
        Some((r#" \([0-9a-f-]{36}\)""#, "\"")),
        Some((r#""detail": "[^"]*[0-9a-f-]{36}\)?""#, r#""detail": null"#)),
        Some((r#""detail": "[^"]*[0-9a-f-]{36}\)?", "#, "")),
    ] {
        let a = app().await?;
        let day = "05/05/2026";
        let (earlier, _) = imported_by_a_job(&a, "LN-621-1", day, day_rows(&SIX_TESTS, 0)).await?;
        let (doc, job) = imported_by_a_job(&a, "LN-621-2", day, day_rows(&SIX_TESTS, 0)).await?;
        let checks = "select c from review_item i, jsonb_path_query(i.payload, '$.*[*] ? (@.ok == false && @.reason == \"duplicate\")') c \
                      where i.document_id = $1";
        let checks: Vec<Value> = sqlx::query_scalar(checks).bind(doc).fetch_all(&a.rt.pool).await?;
        assert!(checks.len() >= SIX_TESTS.len(), "{checks:?}");
        for check in &checks {
            assert!(
                ownhealth_normalize::matched_observation(check).is_some(),
                "names no result: {check}"
            );
        }
        let before = job_result(&a, &SENSITIVE_READER, job).await?;
        assert_eq!(before["reasons"]["duplicate"], json!(SIX_TESTS.len()), "{before}");
        if let Some((detail, instead)) = edit {
            let edited = sqlx::query(
                "update review_item set payload = \
                 regexp_replace(payload::text, $2, $3, 'g')::jsonb \
                 where id = (select id from review_item where document_id = $1 and kind = 'candidate_row' limit 1) \
                   and payload::text ~ $2",
            )
            .bind(doc)
            .bind(detail)
            .bind(instead)
            .execute(&a.rt.pool)
            .await?;
            assert_eq!(edited.rows_affected(), 1, "{detail}");
        } else {
            move_to_lucia(&a, earlier).await?;
            let both = job_result(&a, &SENSITIVE_READER, job).await?;
            assert_eq!(
                both["reasons"]["duplicate"],
                json!(SIX_TESTS.len()),
                "opens both: {both}"
            );
            alex_leaves_lucia(&a).await?;
        }
        let after = job_result(&a, &SENSITIVE_READER, job).await?;
        assert_eq!(after["reasons"].get("duplicate"), None, "{edit:?}: {after}");
        let (_, list) = a
            .get("alex", &format!("/review?profile=carmen&document_id={doc}"))
            .await?;
        let cards = list["items"].as_array().map_or(0, Vec::len);
        // the rows still wait for a person, and tell of no match
        assert_eq!(
            (&after["queued"], cards),
            (&json!(SIX_TESTS.len()), SIX_TESTS.len()),
            "{edit:?}: {after} beside {list}"
        );
        if edit.is_none() {
            for item in list["items"].as_array().into_iter().flatten() {
                let id = item["id"].as_str().unwrap_or_default();
                let (status, card) = a.get("alex", &format!("/review/{id}")).await?;
                assert_eq!(status, StatusCode::OK, "{card}");
                for shown in [item, &card] {
                    let reasons = shown["reasons"].as_array().cloned();
                    let reasons = reasons.ok_or_else(|| anyhow::anyhow!("no reasons: {shown}"))?;
                    assert!(!reasons.contains(&json!("duplicate")), "tells of a match: {shown}");
                    assert_eq!(told_matches(shown), Vec::<Value>::new(), "tells of a match: {shown}");
                }
            }
            for check in &checks {
                let result = ownhealth_normalize::matched_observation(check).unwrap_or_default();
                assert!(
                    !list.to_string().contains(&result.to_string()),
                    "names a result that left: {list}"
                );
            }
        }
    }
    Ok(())
}

/// The result of `job` as its import wrote it, without the document's id.
async fn stored_result(a: &App, job: i64) -> anyhow::Result<Value> {
    let mut stored: Value = sqlx::query_scalar("select result from job where id = $1")
        .bind(job)
        .fetch_one(&a.rt.pool)
        .await?;
    if let Some(fields) = stored.as_object_mut() {
        fields.shift_remove("document_id");
    }
    Ok(stored)
}

/// Reads `document` again, as a new job. Returns the job.
async fn read_again(a: &App, document: Uuid) -> anyhow::Result<i64> {
    use ownhealth_core::jobs::{EnqueueOptions, drain, enqueue};
    let payload = json!({"document_id": document, "profile_id": a.family.profile("carmen"), "force": true});
    let mut c = a.conn().await?;
    let job = enqueue(&mut c, "import.pdf", &payload, EnqueueOptions::default()).await?;
    drop(c);
    let job = job.ok_or_else(|| anyhow::anyhow!("no job was queued"))?;
    drain(&a.rt.job_context(), "core", 5, Some(&["import.pdf".into()])).await?;
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(job)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done");
    Ok(job)
}

/// Issue 621: a report that prints one test twice, or is read again, matches its own results. That tells of no earlier
/// file, so everybody who reads the result gets the counts as the import wrote them.
#[tokio::test]
async fn i621_a_report_that_repeats_its_own_row_keeps_its_counts() -> R {
    // the row is linked when the page prints the hour, and waits for a person when it prints the day alone
    for (collected, counted, reason) in [
        ("05/05/2026 08:15", "skipped", "duplicate"),
        ("05/05/2026", "queued", "collection_time_unknown"),
    ] {
        let a = app().await?;
        let rows = day_rows(&["Glucosa", "Creatinina", "Glucosa"], 0);
        let (doc, job) = imported_by_a_job(&a, "LN-621-6", collected, rows).await?;
        let stored = stored_result(&a, job).await?;
        assert_eq!(
            (&stored["accepted"], &stored[counted], &stored["reasons"][reason]),
            (&json!(2), &json!(1), &json!(1)),
            "{collected}: {stored}"
        );
        let again = read_again(&a, doc).await?;
        let stored_again = stored_result(&a, again).await?;
        assert_eq!(
            (&stored_again["accepted"], &stored_again["reasons"][reason]),
            (&json!(0), &json!(3)),
            "{collected}, read again: {stored_again}"
        );
        for role in ["guardian", "owner"] {
            sqlx::query("update profile_grant set role = $3 where user_id = $1 and profile_id = $2")
                .bind(a.family.user("alex"))
                .bind(a.family.profile("carmen"))
                .bind(role)
                .execute(&a.rt.pool)
                .await?;
            for (job, expected) in [(job, &stored), (again, &stored_again)] {
                let shown = job_result(&a, &SENSITIVE_READER, job).await?;
                assert_eq!(&shown, expected, "{collected}, {role}");
            }
        }
    }
    Ok(())
}

/// Issue 621: a report repeats one of its own rows and also matches an earlier file. Once that file has moved, the
/// counts tell of no match at all: its own one does not keep the others.
#[tokio::test]
async fn i621_a_row_repeated_in_its_own_report_shows_no_match_with_a_file_that_left() -> R {
    let collected = "05/05/2026 08:15";
    // the earlier file holds another sample, so its row waits, or the same one, so its row is linked
    for sample in ["LN-621-1", "LN-621-2"] {
        let a = app().await?;
        let (earlier, _) = imported_by_a_job(&a, sample, collected, day_rows(&["Creatinina"], 0)).await?;
        let rows = day_rows(&["Glucosa", "Creatinina", "Glucosa"], 0);
        let (doc, job) = imported_by_a_job(&a, "LN-621-2", collected, rows).await?;
        let stored = stored_result(&a, job).await?;
        assert_eq!(stored["accepted"], json!(1), "{sample}: {stored}");
        assert_eq!(job_result(&a, &SENSITIVE_READER, job).await?, stored, "{sample}");

        move_to_lucia(&a, earlier).await?;
        assert_eq!(
            job_result(&a, &SENSITIVE_READER, job).await?,
            stored,
            "{sample}: opens both"
        );
        alex_leaves_lucia(&a).await?;
        let after = job_result(&a, &SENSITIVE_READER, job).await?;
        for reason in ["duplicate", "identical_in_earlier_edition", "amended_value"] {
            assert_eq!(after["reasons"].get(reason), None, "{sample}: {after}");
        }
        let (_, list) = a
            .get("alex", &format!("/review?profile=carmen&document_id={doc}"))
            .await?;
        let cards = list["items"].as_array().map_or(0, Vec::len);
        assert_eq!(
            (&after["queued"], &after["skipped"]),
            (&json!(cards), &json!(0)),
            "{sample}: {after}"
        );
    }
    Ok(())
}

/// Issue 621: an accepted amendment is a result of the second report, and a person corrects it afterwards. Both follow
/// from the first report's result, so the counts show only while that report opens, also when nothing but the
/// chain of versions is left to tell of it.
#[tokio::test]
async fn i621_an_accepted_amendment_tells_of_no_file_that_left() -> R {
    let day = "05/05/2026";
    for card_is_gone in [false, true] {
        let case = format!("card gone {card_is_gone}");
        let a = app().await?;
        let (earlier, _) = imported_by_a_job(&a, "LN-621-1", day, day_rows(&["Glucosa"], 0)).await?;
        sqlx::query("update document set flags = flags - 'sample_hash' where id = $1")
            .bind(earlier)
            .execute(&a.rt.pool)
            .await?;
        let (doc, job) = imported_by_a_job(&a, "LN-621-2", day, day_rows(&["Glucosa"], 1)).await?;
        let stored = stored_result(&a, job).await?;
        assert_eq!(stored["reasons"]["amended_value"], json!(1), "{case}: {stored}");
        let item: Uuid =
            sqlx::query_scalar("select id from review_item where document_id = $1 and kind = 'amended_report'")
                .bind(doc)
                .fetch_one(&a.rt.pool)
                .await?;
        let alex = a.family.user("alex");
        let mut c = a.conn().await?;
        let accepted = ownhealth_core::review::accept(&mut c, item, alex, None).await?;
        let [amended] = accepted[..] else {
            anyhow::bail!("{case}: one result expected, got {accepted:?}");
        };
        // the correction by hand: the first report's result is two versions back
        let previous = ownhealth_core::observations::get_observation(&mut c, amended)
            .await?
            .ok_or_else(|| anyhow::anyhow!("the amended result is gone"))?;
        let mut replacement = lane_i::obs(a.family.profile("carmen"), "96", json!({}));
        replacement.printed_name.clone_from(&previous.printed_name);
        replacement.alias_group.clone_from(&previous.alias_group);
        replacement.loinc.clone_from(&previous.loinc);
        ownhealth_core::observations::correct_observation(
            &mut c,
            &previous,
            replacement,
            &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::manual(Some(alex))),
            "typo",
            alex,
            &previous.timing(),
        )
        .await?;
        drop(c);
        let own: bool = sqlx::query_scalar(
            "select exists (select 1 from observation o join observation_link l on l.observation_id = o.id \
                            where o.document_id = $1 and l.document_id = $1 and o.printed_value = '96')",
        )
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
        assert!(
            own,
            "{case}: the corrected result belongs to the second report and cites it"
        );
        if card_is_gone {
            let gone = sqlx::query("delete from review_item where document_id = $1")
                .bind(doc)
                .execute(&a.rt.pool)
                .await?;
            assert_eq!(gone.rows_affected(), 1, "{case}");
            sqlx::query("update document set supersedes_document = null where id = $1")
                .bind(doc)
                .execute(&a.rt.pool)
                .await?;
        }
        assert_eq!(job_result(&a, &SENSITIVE_READER, job).await?, stored, "{case}");

        move_to_lucia(&a, earlier).await?;
        alex_leaves_lucia(&a).await?;
        let after = job_result(&a, &SENSITIVE_READER, job).await?;
        assert_eq!(after["reasons"].get("amended_value"), None, "{case}: {after}");
    }
    Ok(())
}

/// Issue 621: a copy of a report has a row whose result the original no longer holds. The check on it names no result,
/// so the counts are settled by the original itself: who may open both files gets them as the import wrote them.
#[tokio::test]
async fn i621_a_finished_import_of_a_copy_counts_its_matches_while_the_original_opens() -> R {
    use ownhealth_core::demo_pdf::{LabReport, lab_report_pdf};
    ownhealth_ingest_pdf::register();
    let names = ["Glucosa", "Creatinina", "Sodio"];
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id: "LN-621-4",
        pages: vec![day_rows(&names, 0)],
    });
    let copy = [pdf.as_slice(), b"\n%copy"].concat();
    // with every result withdrawn no row of the copy is linked, and only its pages tell of the original
    for withdrawn in [1, names.len()] {
        let a = app().await?;
        let (original, _) = file_imported_by(&a, "import.pdf", "application/pdf", &pdf).await?;
        let results: Vec<Uuid> = sqlx::query_scalar("select id from observation where document_id = $1 order by id")
            .bind(original)
            .fetch_all(&a.rt.pool)
            .await?;
        assert_eq!(results.len(), names.len());
        let mut c = a.conn().await?;
        for result in &results[..withdrawn] {
            ownhealth_core::observations::retract_observation(&mut c, *result, "Synthetic withdrawal").await?;
        }
        drop(c);
        let (doc, job) = file_imported_by(&a, "import.pdf", "application/pdf", &copy).await?;
        let mut stored: Value = sqlx::query_scalar("select result from job where id = $1")
            .bind(job)
            .fetch_one(&a.rt.pool)
            .await?;
        if let Some(fields) = stored.as_object_mut() {
            fields.shift_remove("document_id");
        }
        assert_eq!(stored["reasons"]["copy_row_unmatched"], json!(withdrawn), "{stored}");
        assert_eq!(stored["skipped"], json!(names.len() - withdrawn), "{stored}");
        assert_eq!(job_result(&a, &SENSITIVE_READER, job).await?, stored);

        move_to_lucia(&a, original).await?;
        assert_eq!(job_result(&a, &SENSITIVE_READER, job).await?, stored, "opens both");
        alex_leaves_lucia(&a).await?;
        let after = job_result(&a, &SENSITIVE_READER, job).await?;
        for reason in ["copy_row_unmatched", "duplicate", "identical_in_earlier_edition"] {
            assert_eq!(after["reasons"].get(reason), None, "{withdrawn}: {after}");
        }
        let (_, list) = a
            .get("alex", &format!("/review?profile=carmen&document_id={doc}"))
            .await?;
        let cards = list["items"].as_array().map_or(0, Vec::len);
        assert_eq!(
            (&after["queued"], &after["skipped"]),
            (&json!(cards), &json!(0)),
            "{after}"
        );
    }
    Ok(())
}

/// Issue 621: a third file with the same pages went to a profile the reader does not reach. While the original opens
/// to them, the counts of a copy are those of an import that never had a third file beside it.
#[tokio::test]
async fn i621_a_closed_third_copy_changes_no_count_while_the_original_opens() -> R {
    use ownhealth_core::demo_pdf::{LabReport, lab_report_pdf};
    ownhealth_ingest_pdf::register();
    let names = ["Glucosa", "Creatinina", "Sodio"];
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id: "LN-621-5",
        pages: vec![day_rows(&names, 0)],
    });
    let mut shown = Vec::new();
    for third in [false, true] {
        let a = app().await?;
        let (original, _) = file_imported_by(&a, "import.pdf", "application/pdf", &pdf).await?;
        let mut closed = None;
        if third {
            let bytes = [pdf.as_slice(), b"\n%third"].concat();
            let (file, _) = file_imported_by(&a, "import.pdf", "application/pdf", &bytes).await?;
            move_to_lucia(&a, file).await?;
            alex_leaves_lucia(&a).await?;
            closed = Some(file);
        }
        let result: Uuid =
            sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Glucosa'")
                .bind(original)
                .fetch_one(&a.rt.pool)
                .await?;
        let mut c = a.conn().await?;
        ownhealth_core::observations::retract_observation(&mut c, result, "Synthetic withdrawal").await?;
        let copy = [pdf.as_slice(), b"\n%copy"].concat();
        let (doc, job) = file_imported_by(&a, "import.pdf", "application/pdf", &copy).await?;
        let mut same_pages: Vec<Uuid> = ownhealth_ingest_pdf::copied_files(&mut c, &[doc])
            .await?
            .into_iter()
            .map(|(_, file)| file)
            .collect();
        let mut expected: Vec<Uuid> = closed.into_iter().chain([original]).collect();
        same_pages.sort();
        expected.sort();
        assert_eq!(same_pages, expected, "third file {third}");
        drop(c);
        let counts = job_result(&a, &SENSITIVE_READER, job).await?;
        assert_eq!(
            counts["reasons"]["copy_row_unmatched"],
            json!(1),
            "third file {third}: {counts}"
        );
        shown.push(counts);

        // with the original closed as well, nothing with these pages opens
        move_to_lucia(&a, original).await?;
        alex_leaves_lucia(&a).await?;
        let counts = job_result(&a, &SENSITIVE_READER, job).await?;
        assert_eq!(
            counts["reasons"].get("copy_row_unmatched"),
            None,
            "third file {third}: {counts}"
        );
    }
    assert_eq!(shown[0], shown[1], "the counts tell of the third file");
    Ok(())
}

/// Every review place that shows the amendment `item` of `doc` to Alex with `scopes`, as text.
async fn amendment_places(a: &App, scopes: &[&str], doc: Uuid, item: Uuid) -> anyhow::Result<Vec<(String, String)>> {
    let places = review_places(a, scopes, doc, item).await?;
    let review = ["list", "list of a document", "item", "export", "agents"];
    Ok(places
        .into_iter()
        .filter(|(place, _)| review.contains(&place.as_str()))
        .map(|(place, shown)| (place, shown.to_string()))
        .collect())
}

/// Issue 621: the card of an amended ordinary result named the earlier file also to a reader who may not open it.
/// The card stays, without that id, wherever it shows. Who may open both files still gets it. Once the earlier file
/// has moved, its result was withdrawn and nobody reads it here: the card, which quotes that result, shows nowhere.
#[tokio::test]
async fn i621_an_amendment_names_the_earlier_file_only_to_who_may_open_it() -> R {
    for (hidden, moved) in [(false, false), (true, false), (false, true)] {
        let case = format!("earlier file closed {hidden}, moved {moved}");
        let (a, doc, item, _) = glucose_amendment(hidden.then_some(("99", "current"))).await?;
        let earlier: Uuid =
            sqlx::query_scalar("select (payload->>'old_document_id')::uuid from review_item where id = $1")
                .bind(item)
                .fetch_one(&a.rt.pool)
                .await?;
        if moved {
            let (_, card) = a.get("alex", &format!("/review/{item}")).await?;
            let quoted = card["payload"]["old_printed_value"].clone();
            assert!(quoted.is_string(), "{case}: {card}");
            move_to_lucia(&a, earlier).await?;
            // who opens the file on its new profile keeps the card, and is told why it cannot be accepted
            for scopes in [&LAB_READER[..], &SENSITIVE_READER[..]] {
                for (place, shown) in amendment_places(&a, scopes, doc, item).await? {
                    if ["list", "list of a document", "item"].contains(&place.as_str()) {
                        for told in [item, earlier] {
                            assert!(
                                shown.contains(&told.to_string()),
                                "{case}: opens both: {place}: {shown}"
                            );
                        }
                    } else if place == "export" {
                        // an export is of one profile
                        assert!(!shown.contains(&item.to_string()), "{case}: opens both: {shown}");
                    }
                }
            }
            let (_, counted) = a.get("alex", "/review?profile=carmen").await?;
            // the glucose and the creatinine
            assert_eq!(counted["open_by_kind"]["amended_report"], json!(2), "{case}: {counted}");
            let uri = format!("/review/{item}/accept");
            let (status, body) = a.post("alex", &uri, Some(json!({}))).await?;
            assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
            assert!(body.to_string().contains("was withdrawn"), "{case}: {body}");
            alex_leaves_lucia(&a).await?;
            for (reader, scopes) in [("ordinary", &LAB_READER[..]), ("sensitive", &SENSITIVE_READER[..])] {
                for (place, shown) in amendment_places(&a, scopes, doc, item).await? {
                    for told in [item, earlier] {
                        assert!(!shown.contains(&told.to_string()), "{case}: {reader}: {place}: {shown}");
                    }
                }
                let (_, counted) = a.get("alex", "/review?profile=carmen").await?;
                assert_eq!(counted["open_by_kind"].get("amended_report"), None, "{case}: {counted}");
                let agents = mcp_review_open(&a, "alex", "carmen").await?;
                assert_eq!(agents, counted["open"], "{case}: {reader}: an agent's count");
                for decision in ["accept", "reject", "dismiss"] {
                    let uri = format!("/review/{item}/{decision}");
                    let (status, body) = a.post("alex", &uri, Some(json!({"reason": "Not the same"}))).await?;
                    assert_eq!(status, StatusCode::NOT_FOUND, "{case}: {reader}: {decision}: {body}");
                }
            }
            continue;
        }
        for (reader, scopes) in [("ordinary", &LAB_READER[..]), ("sensitive", &SENSITIVE_READER[..])] {
            let opens = !hidden || reader == "sensitive";
            for (place, shown) in amendment_places(&a, scopes, doc, item).await? {
                if place == "agents" {
                    assert!(!shown.contains("old_document_id"), "{case}: {reader}: {place}: {shown}");
                    continue;
                }
                assert!(shown.contains(&item.to_string()), "{case}: {reader}: {place}: {shown}");
                assert_eq!(
                    shown.contains(&earlier.to_string()),
                    opens,
                    "{case}: {reader}: {place}: {shown}"
                );
            }
        }
        alex_on_carmen(&a, &LAB_READER).await?;
        let (status, body) = a
            .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
            .await?;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        assert!(!body.to_string().contains(&earlier.to_string()), "{case}: {body}");
        let (_, accepted) = a.get("alex", &format!("/review/{item}")).await?;
        assert_eq!(
            accepted.to_string().contains(&earlier.to_string()),
            !hidden,
            "{case}: {accepted}"
        );
    }
    Ok(())
}

/// A final report of one sample after a preliminary one whose glucose waits, provisional, for it. With `twin` the
/// preliminary report also holds an equal sensitive result, provisional too. Returns the app, the final report,
/// the ordinary result and the sensitive one.
async fn final_after_preliminary(twin: bool) -> anyhow::Result<(App, Uuid, Uuid, Option<Uuid>)> {
    let a = app().await?;
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let earlier = carmen_report_of(&a, "LN-621-3", day_rows(&["Glucosa", "Creatinina"], 1), false).await?;
    let ordinary: Uuid =
        sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Glucosa'")
            .bind(earlier)
            .fetch_one(&a.rt.pool)
            .await?;
    let mut hidden = None;
    if twin {
        // stored with a value of its own first, so that it is not taken for the ordinary one
        let mut c = a.conn().await?;
        let id = accepted_result(&mut c, carmen, ("Glucosa", "99"), "2026-05-05", true).await?;
        drop(c);
        let mut tx = editing_stored(&a).await?;
        sqlx::query(
            "update observation o set document_id = $2, status = 'provisional', value_num = l.value_num, \
               printed_value = l.printed_value from observation l where o.id = $1 and l.id = $3",
        )
        .bind(id)
        .bind(earlier)
        .bind(ordinary)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        print_like(&a, id, ordinary).await?;
        hidden = Some(id);
    }
    let mut tx = editing_stored(&a).await?;
    sqlx::query("update observation set status = 'provisional' where id = $1")
        .bind(ordinary)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let names = ["Ferritina", "Glucosa", "Creatinina"];
    let doc = carmen_report_of(&a, "LN-621-3", day_rows(&names, 1), false).await?;
    Ok((a, doc, ordinary, hidden))
}

/// The status, the printed value and the labels of a stored result.
async fn stored_as(a: &App, result: Uuid) -> anyhow::Result<(String, String, Vec<String>)> {
    Ok(
        sqlx::query_as("select status, printed_value, sensitivity from observation where id = $1")
            .bind(result)
            .fetch_one(&a.rt.pool)
            .await?,
    )
}

/// A report of Carmen that prints `11/03/2025` and does not show its date order (#647).
async fn two_way_report(a: &App, sample: &str, rows: &[(&str, &str, &str, &str)]) -> anyhow::Result<Uuid> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::demo_pdf::{LabReport, LabRow, lab_report_pdf};
    ownhealth_ingest_pdf::register();
    let carmen = a.family.profile("carmen");
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "05/05/1955",
        collected: "11/03/2025",
        report_id: sample,
        pages: vec![
            rows.iter()
                .map(|(name, value, unit, range)| LabRow::new(name, value, unit, range))
                .collect(),
        ],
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

const CREATININE: (&str, &str, &str, &str) = ("Creatinina", "0,95", "mg/dL", "0,70 - 1,30");

/// A stored glucose result of 11 March, and a newer edition of its report that waits with its own value.
struct ChangedValue {
    app: App,
    doc: Uuid,
    item: Uuid,
    /// The result the newer edition would replace.
    old: Uuid,
}

impl ChangedValue {
    /// `value` is the glucose of the newer edition; the stored one is 92.
    async fn waiting(value: &str) -> anyhow::Result<ChangedValue> {
        ChangedValue::after(value, "current").await
    }

    /// The stored result has `status` when the newer edition arrives.
    async fn after(value: &str, status: &str) -> anyhow::Result<ChangedValue> {
        let a = app().await?;
        sqlx::query("update profile set birth_date = '1955-05-05', country = null where id = $1")
            .bind(a.family.profile("carmen"))
            .execute(&a.rt.pool)
            .await?;
        sqlx::query("update profile_grant set role = 'guardian' where user_id = $1 and profile_id = $2")
            .bind(a.family.user("alex"))
            .bind(a.family.profile("carmen"))
            .execute(&a.rt.pool)
            .await?;
        alex_on_carmen(&a, &SENSITIVE_READER).await?;
        let glucose = |value| ("Glucosa", value, "mg/dL", "70 - 110");
        let first = two_way_report(&a, "LN-647", &[glucose("92"), CREATININE]).await?;
        let answer = json!({"document_id": first, "order": "day_first"});
        let (s, v) = a.post("alex", "/review/date-order", Some(answer)).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(stored_days(&a, first).await?, ["2025-03-11", "2025-03-11"], "{v}");
        let old: Uuid =
            sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Glucosa'")
                .bind(first)
                .fetch_one(&a.rt.pool)
                .await?;
        let mut tx = editing_stored(&a).await?;
        sqlx::query("update observation set status = $2 where id = $1")
            .bind(old)
            .bind(status)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        // the ferritin makes it another file, also when it repeats the glucose
        let ferritin = ("Ferritina", "120", "ng/mL", "30 - 400");
        let doc = two_way_report(&a, "LN-647", &[glucose(value), CREATININE, ferritin]).await?;
        let item: Uuid = sqlx::query_scalar(
            "select id from review_item where document_id = $1 and kind = 'amended_report' and status = 'open'",
        )
        .bind(doc)
        .fetch_one(&a.rt.pool)
        .await?;
        let waiting = ChangedValue { app: a, doc, item, old };
        assert_eq!(waiting.row().await?.1, Some(old));
        Ok(waiting)
    }

    /// The kind of the row, the result it replaces, its payload and its day.
    async fn row(&self) -> anyhow::Result<(String, Option<Uuid>, Value, String)> {
        let (kind, old, payload): (String, Option<Uuid>, Value) =
            sqlx::query_as("select kind, observation_id, payload from review_item where id = $1")
                .bind(self.item)
                .fetch_one(&self.app.rt.pool)
                .await?;
        let at = payload["observation"]["effective_at"].as_str().unwrap_or_default();
        let day = at.get(..10).unwrap_or_default().to_string();
        Ok((kind, old, payload, day))
    }

    async fn answer(&self, order: &str) -> anyhow::Result<Value> {
        let answer = json!({"document_id": self.doc, "order": order});
        let (s, v) = self.app.post("alex", "/review/date-order", Some(answer)).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        Ok(v)
    }

    /// An accept by somebody who saw the row as it is now.
    async fn accept(&self, edits: Value) -> anyhow::Result<(StatusCode, Value)> {
        let (kind, ..) = self.row().await?;
        self.accept_as("alex", json!({"edits": edits, "kind": kind})).await
    }

    async fn accept_as(&self, who: &str, body: Value) -> anyhow::Result<(StatusCode, Value)> {
        let path = format!("/review/{}/accept", self.item);
        self.app.post(who, &path, Some(body)).await
    }

    /// The live glucose results of the two reports as (day, value), oldest first.
    async fn stored(&self) -> anyhow::Result<Vec<(String, String)>> {
        Ok(sqlx::query_as(
            "select to_char(o.effective_at at time zone 'UTC', 'YYYY-MM-DD'), o.printed_value from observation o \
             where (o.id = $1 or o.document_id = $2) and o.printed_name = 'Glucosa' \
               and o.status in ('current', 'provisional') order by o.effective_at, o.printed_value",
        )
        .bind(self.old)
        .bind(self.doc)
        .fetch_all(&self.app.rt.pool)
        .await?)
    }

    /// Whether the row as the import wrote it is kept.
    async fn kept(&self) -> anyhow::Result<bool> {
        Ok(
            sqlx::query_scalar("select exists (select 1 from amended_row_original where review_item_id = $1)")
                .bind(self.item)
                .fetch_one(&self.app.rt.pool)
                .await?,
        )
    }
}

fn dated(day: &str, value: &str) -> (String, String) {
    (day.to_string(), value.to_string())
}

/// Whether the answer lists `item` as one that waits, and accepts nothing of it.
fn still_waits(answer: &Value, item: Uuid) -> bool {
    let listed = |key: &str| answer[key].as_array().is_some_and(|ids| ids.contains(&json!(item)));
    assert!(!listed("released"), "an answer accepts no changed value: {answer}");
    listed("held")
}

/// #647: a changed value takes the guessed day like any other row, so its accept waits for the answer too. The
/// answer that reads the day of the earlier result leaves the row as it is, and a person then replaces the result.
#[tokio::test]
async fn a_changed_value_waits_for_the_date_order() -> R {
    let c = ChangedValue::waiting("99").await?;
    let (s, v) = c.accept(json!({})).await?;
    assert_asks_for_the_order(s, &v);
    assert_eq!(c.stored().await?, [dated("2025-03-11", "92")]);

    let v = c.answer("day_first").await?;
    assert!(still_waits(&v, c.item), "{v}");
    let (kind, old, _, day) = c.row().await?;
    assert_eq!(
        (kind.as_str(), old, day.as_str()),
        ("amended_report", Some(c.old), "2025-03-11")
    );
    assert!(!c.kept().await?, "a row that did not move needs no copy");
    assert_eq!(c.stored().await?, [dated("2025-03-11", "92")]);

    let (s, v) = c.accept(json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(c.stored().await?, [dated("2025-03-11", "99")]);
    Ok(())
}

/// #647: a changed value replaces a result of its own day. An accept that names another day is refused, and the
/// answer says what to do; the day of the earlier result is accepted, also before the order is chosen.
#[tokio::test]
async fn a_changed_value_is_not_accepted_on_another_day() -> R {
    let c = ChangedValue::waiting("99").await?;
    let on = |day: &str| json!({"effective_at": format!("{day}T00:00:00+00:00")});
    let (s, v) = c.accept(on("2025-11-03")).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v.to_string().contains(ownhealth_ingest_pdf::AMENDED_CHOOSE_ORDER),
        "{v}"
    );
    c.answer("day_first").await?;
    let (s, v) = c.accept(on("2025-11-03")).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v.to_string().contains(ownhealth_ingest_pdf::AMENDED_ANOTHER_DAY), "{v}");
    // the day is the one where the sample was taken: this instant is 11 March in UTC, and 12 March there
    let (s, v) = c.accept(json!({"effective_at": "2025-03-12T00:30:00+02:00"})).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    // and this one is the very instant of the row, named as 10 March
    let (s, v) = c.accept(json!({"effective_at": "2025-03-10T19:00:00-05:00"})).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(c.stored().await?, [dated("2025-03-11", "92")]);

    // 10 March in UTC, and 11 March there
    for at in ["2025-03-11T00:00:00+00:00", "2025-03-11T00:30:00+02:00"] {
        let c = ChangedValue::waiting("99").await?;
        let (s, v) = c.accept(json!({"effective_at": at})).await?;
        assert_eq!(s, StatusCode::OK, "{at}: {v}");
        assert_eq!(stored_as(&c.app, c.old).await?.0, "superseded", "{at}");
    }

    // the earlier result was stored on a day that a person named: the day the card shows is another one. The second
    // accept names that day at the very instant of the row, which would still store the value on 11 March
    for (day, at) in [
        ("2025-11-03", "2025-03-11T00:00:00+00:00"),
        ("2025-03-10", "2025-03-10T19:00:00-05:00"),
    ] {
        let c = ChangedValue::waiting("99").await?;
        let mut tx = editing_stored(&c.app).await?;
        sqlx::query(
            "update observation set effective_at = $2::date::timestamp at time zone 'UTC', \
             effective_date = case when effective_date is not null then $2::date end where id = $1",
        )
        .bind(c.old)
        .bind(day.parse::<chrono::NaiveDate>()?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let (s, v) = c.accept(json!({"effective_at": at})).await?;
        assert_eq!(s, StatusCode::CONFLICT, "{at}: {v}");
        assert_eq!(c.stored().await?, [dated(day, "92")], "{at}");
    }
    Ok(())
}

/// #647: a person can have dated the earlier result on another day than its report. The card shows that day, and an
/// accept with no date replaces nothing. One that names the day of the earlier result does.
#[tokio::test]
async fn a_changed_value_does_not_replace_a_result_of_another_day() -> R {
    let (a, _, item, _) = glucose_amendment(None).await?;
    let old: Uuid = sqlx::query_scalar("select observation_id from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.rt.pool)
        .await?;
    alex_on_carmen(&a, &LAB_READER).await?;
    let path = format!("/review/{item}");
    let (s, card) = a.get("alex", &path).await?;
    assert_eq!(s, StatusCode::OK, "{card}");
    assert_eq!(card["payload"]["old_effective_date"], json!("2026-05-05"), "{card}");
    assert_eq!(card["payload"]["old_printed_unit"], json!("mg/dL"), "{card}");
    let mut tx = editing_stored(&a).await?;
    sqlx::query(
        "update observation set effective_at = '2026-06-01T00:00:00Z', \
         effective_date = case when effective_date is not null then date '2026-06-01' end where id = $1",
    )
    .bind(old)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let (_, card) = a.get("alex", &path).await?;
    assert_eq!(card["payload"]["old_effective_date"], json!("2026-06-01"), "{card}");

    let accept = format!("{path}/accept");
    let (s, v) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v.to_string().contains(ownhealth_ingest_pdf::AMENDED_ANOTHER_DAY), "{v}");
    assert_eq!(stored_as(&a, old).await?.0, "current");
    let named = json!({"edits": {"effective_at": "2026-06-01T00:00:00+00:00"}});
    let (s, v) = a.post("alex", &accept, Some(named)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_as(&a, old).await?.0, "superseded");
    Ok(())
}

/// #650: the card of a changed value shows the earlier result as it is stored now, and says when a person gave it
/// another value than its report prints: in its review, or in a later correction. It shows to a reader of that
/// version only.
#[tokio::test]
async fn a_changed_value_shows_the_stored_value_and_its_correction() -> R {
    use ownhealth_api::routes::review::render_review_item_for_test;
    use ownhealth_core::access::{Principal, effective_permission};
    let earlier = async |a: &App, item: Uuid| -> anyhow::Result<Uuid> {
        Ok(
            sqlx::query_scalar("select observation_id from review_item where id = $1")
                .bind(item)
                .fetch_one(&a.rt.pool)
                .await?,
        )
    };
    let shown = async |a: &App, item: Uuid| -> anyhow::Result<Value> {
        let (s, card) = a.get("alex", &format!("/review/{item}")).await?;
        assert_eq!(s, StatusCode::OK, "{card}");
        let value = &card["payload"]["old_value"];
        Ok(json!([
            value["printed_value"],
            value["value_num"],
            card["payload"]["old_corrected"]
        ]))
    };

    // the first report needed no review
    let (a, _, item, _) = glucose_amendment(None).await?;
    let old = earlier(&a, item).await?;
    alex_on_carmen(&a, &LAB_READER).await?;
    assert_eq!(shown(&a, item).await?, json!(["92", 92, false]));

    // it was reviewed: the accepted item keeps what was read
    let mut tx = editing_stored(&a).await?;
    let filed = sqlx::query(
        "insert into review_item (household_id, profile_id, kind, document_id, candidate_row_id, payload, status, \
           decided_at) \
         select r.household_id, r.profile_id, 'candidate_row', o.document_id, o.candidate_row_id, \
           jsonb_set(jsonb_set(r.payload, '{observation,printed_value}', '\"92\"'), '{observation,value_num}', '\"92\"'), \
           'accepted', now() \
         from review_item r, observation o where r.id = $1 and o.id = $2 and o.candidate_row_id is not null",
    )
    .bind(item)
    .bind(old)
    .execute(&mut *tx)
    .await?;
    assert_eq!(filed.rows_affected(), 1);
    tx.commit().await?;
    assert_eq!(shown(&a, item).await?, json!(["92", 92, false]));
    // and the reviewer stored another number than the one printed
    let mut tx = editing_stored(&a).await?;
    sqlx::query("update observation set value_num = 89 where id = $1")
        .bind(old)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert_eq!(shown(&a, item).await?, json!(["92", 89, true]));
    // once accepted, the card still names the result that was replaced, not the one that replaced it
    let (s, v) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_as(&a, old).await?.0, "superseded");
    assert_eq!(shown(&a, item).await?, json!(["92", 89, true]));

    // a later correction is a new version of the result
    let (a, _, item, _) = glucose_amendment(None).await?;
    let old = earlier(&a, item).await?;
    alex_on_carmen(&a, &LAB_READER).await?;
    let body = json!({"name": "Glucosa", "value": "89", "unit": "mg/dL", "date": "2026-05-05", "corrects": old,
                      "reason": "typo"});
    let (s, v) = a
        .post("alex", "/profiles/carmen/manual-observations", Some(body))
        .await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(stored_as(&a, old).await?.0, "superseded");
    assert_eq!(shown(&a, item).await?, json!(["89", 89, true]));

    // an accept would drop the correction, so it is refused and says what to do
    let (s, v) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["detail"]["code"], ownhealth_ingest_pdf::EARLIER_RESULT_CHANGED, "{v}");
    assert_eq!(status_of(&a, item).await?, "open");
    assert_eq!(shown(&a, item).await?, json!(["89", 89, true]));

    // who may not read that version is not shown the card
    let mut tx = editing_stored(&a).await?;
    sqlx::query("update observation set sensitivity = '{mental_health}' where supersedes = $1")
        .bind(old)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let (s, v) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert!(!v.to_string().contains("89"), "{v}");
    // nor when that version was stored after the check that let the card show
    let mut c = a.conn().await?;
    let principal = Principal::session(a.family.user("alex"), a.family.household_id);
    let perm = effective_permission(&mut c, &principal, a.family.profile("carmen")).await?;
    let card = ownhealth_core::review::get_item(&mut c, item).await?.expect("the item");
    let late = render_review_item_for_test(&mut c, std::slice::from_ref(&perm), &card).await?;
    assert!(late.is_none(), "{late:?}");
    Ok(())
}

/// #650: a correction by hand can be stored while an accept waits for the earlier result. Who may not read the
/// corrected version gets the answer of an item that is not there. Everybody else is told that the result has changed.
#[tokio::test]
async fn a_version_stored_during_an_accept_is_told_to_its_readers_only() -> R {
    use ownhealth_core::observations::{correct_observation, get_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    for (label, expected) in [
        (None, StatusCode::CONFLICT),
        (Some("mental_health"), StatusCode::NOT_FOUND),
    ] {
        let (a, _, item, _) = glucose_amendment(None).await?;
        alex_on_carmen(&a, &LAB_READER).await?;
        let first: Uuid = sqlx::query_scalar("select observation_id from review_item where id = $1")
            .bind(item)
            .fetch_one(&a.rt.pool)
            .await?;
        let mut storing = a.rt.pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *storing)
            .await?;
        let old = get_observation(&mut storing, first).await?.expect("the earlier result");
        let mut new = old.correction_input(old.preserved_effective_at());
        new.printed_value = "89".into();
        new.value_num = Some(rust_decimal::Decimal::from(89));
        new.value_canonical = new.value_num;
        new.sensitivity = label.into_iter().map(str::to_string).collect();
        // it takes the locks of a correction: the documents, then the result
        let person = a.family.user("alex");
        let src = SrcRef::New(SrcIn::manual(Some(person)));
        correct_observation(&mut storing, &old, new, &src, "typo", person, &old.timing()).await?;

        let path = format!("/review/{item}/accept");
        let store = async {
            let waits = wait_for_review_lock(&a.rt.pool, pid, None).await;
            storing.commit().await?;
            waits
        };
        let (accepted, stored) = tokio::join!(a.post("alex", &path, Some(json!({}))), store);
        stored?;
        let (s, v) = accepted?;
        assert_eq!(s, expected, "{label:?}: {v}");
        if label.is_none() {
            assert_eq!(v["detail"]["code"], ownhealth_ingest_pdf::EARLIER_RESULT_CHANGED, "{v}");
        } else {
            let unknown = format!("/review/{}/accept", Uuid::from_u128(1));
            assert_eq!((s, v), a.post("alex", &unknown, Some(json!({}))).await?);
        }
        assert_eq!(status_of(&a, item).await?, "open", "{label:?}");
    }
    Ok(())
}

/// #650: a later derivation can give the printed unit another code. Nobody corrected the result then.
#[tokio::test]
async fn a_code_derived_again_is_no_correction() -> R {
    let (a, _, item, _) = glucose_amendment(None).await?;
    alex_on_carmen(&a, &LAB_READER).await?;
    let old: Uuid = sqlx::query_scalar("select observation_id from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.rt.pool)
        .await?;
    // an earlier version of the server derived another code
    let mut tx = editing_stored(&a).await?;
    sqlx::query("update observation set unit_ucum = 'g/L' where id = $1")
        .bind(old)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(a.family.profile("carmen")), None).await?;
    tx.commit().await?;
    assert_eq!(stored_as(&a, old).await?.0, "superseded");

    let (s, card) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(s, StatusCode::OK, "{card}");
    let payload = &card["payload"];
    assert_eq!(payload["old_value"]["unit_ucum"], "mg/dL", "{payload}");
    assert_eq!(payload["old_corrected"], false, "{payload}");
    Ok(())
}

/// #650: an archive approval can give a value another code and keep its number and its printed unit. That is a
/// correction, unless the value already had that code when it was read.
#[tokio::test]
async fn a_code_that_a_person_gave_is_a_correction() -> R {
    use ownhealth_core::observations::{ObservationEdit, get_observation, judged, supersede_observation};
    use ownhealth_core::provenance::SrcRef;
    ownhealth_ingest_structured::register_judge();
    let (a, _, item, _) = glucose_amendment(None).await?;
    alex_on_carmen(&a, &LAB_READER).await?;
    let first: Uuid = sqlx::query_scalar("select observation_id from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.rt.pool)
        .await?;
    let mut c = a.conn().await?;
    let old = get_observation(&mut c, first).await?.expect("the earlier result");
    let edit: ObservationEdit = serde_json::from_value(json!({"unit_ucum": "cg/L"}))?;
    let input = old.correction_input(old.preserved_effective_at());
    let (input, _, edited) = edit.apply_with_archive(input, old.precision(), true)?;
    let new = judged(&mut c, input, old.timing(), None, &edited).await?;
    let src = SrcRef::Id(old.src_id.clone());
    let new = supersede_observation(&mut c, first, &new, &src, "person", "synthetic", None).await?;
    drop(c);

    let shown = async || -> anyhow::Result<Value> {
        let (s, card) = a.get("alex", &format!("/review/{item}")).await?;
        assert_eq!(s, StatusCode::OK, "{card}");
        let (value, corrected) = (&card["payload"]["old_value"], &card["payload"]["old_corrected"]);
        Ok(json!([
            value["printed_value"],
            value["value_num"],
            value["printed_unit"],
            value["unit_ucum"],
            corrected
        ]))
    };
    assert_eq!(shown().await?, json!(["92", 92, "mg/dL", "cg/L", true]));

    // the review that accepted the result had read that code
    let mut tx = editing_stored(&a).await?;
    let filed = sqlx::query(
        "insert into review_item (household_id, profile_id, kind, document_id, candidate_row_id, payload, status, \
           decided_at) \
         select r.household_id, r.profile_id, 'candidate_row', o.document_id, o.candidate_row_id, \
           jsonb_build_object('observation', to_jsonb(o)), 'accepted', now() \
         from review_item r, observation o where r.id = $1 and o.id = $2 and o.candidate_row_id is not null",
    )
    .bind(item)
    .bind(new.id)
    .execute(&mut *tx)
    .await?;
    assert_eq!(filed.rows_affected(), 1);
    tx.commit().await?;
    assert_eq!(shown().await?, json!(["92", 92, "mg/dL", "cg/L", false]));
    Ok(())
}

/// The code of a result in words is part of its value: the card of an amendment says that the earlier result was
/// corrected when a person changed only that code.
#[tokio::test]
async fn a_changed_code_of_the_value_is_a_correction() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let corrected = async || -> anyhow::Result<Value> {
        let (card, _) = card_seen(&a, item).await?;
        assert!(card["payload"]["old_value"].get("value_code").is_none(), "{card}");
        Ok(card["payload"]["old_corrected"].clone())
    };
    // a version that changes nothing is no correction
    let mut tx = editing_stored(&a).await?;
    let same = next_version(&mut tx, old, json!({})).await?;
    tx.commit().await?;
    assert_eq!(corrected().await?, json!(false));
    let mut tx = editing_stored(&a).await?;
    next_version(&mut tx, same, json!({"value_code": "260385009"})).await?;
    tx.commit().await?;
    assert_eq!(corrected().await?, json!(true));
    Ok(())
}

/// A source can send a result in words without a code. The server reads one from the printed value when a person
/// corrects anything else of the result, such as its range. The value is the same, so the card tells of no correction.
#[tokio::test]
async fn a_code_read_from_the_printed_value_is_no_correction() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let a = app().await?;
    let alex = a.family.profile("alex");
    // a result as a FHIR `valueString` stores it, and the changed value of a later report
    let amended = async |name: &str, code: Option<&str>| -> anyhow::Result<(Uuid, Uuid)> {
        let words = |value: &str, code: Option<&str>| {
            let fields = json!({"printed_name": name, "alias_group": name, "value_text": value, "value_code": code,
                "value_num": null, "printed_unit": null, "unit_ucum": null, "value_canonical": null,
                "unit_canonical": null, "printed_ref_range": null, "ref_high": null, "loinc": null});
            lane_i::obs(alex, value, fields)
        };
        let mut tx = a.rt.pool.begin().await?;
        let (doc, _) = lab_document(&mut tx, &a, "alex").await?;
        let src = SrcRef::New(SrcIn {
            profile_id: Some(alex),
            document_id: Some(doc),
            import_ref: Some(format!("fhir:Observation/{name}")),
            ..SrcIn::new("fhir_import")
        });
        let old = commit_observation(&mut tx, &words("Negativo", code), &src, CommitOptions::new("import")).await?;
        let item = ReviewItemIn {
            kind: "amended_report".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(alex),
            document_id: Some(doc),
            payload: json!({"observation": words("Positivo", None), "old_observation_id": old.id}),
            ..ReviewItemIn::default()
        };
        let item = create_item(&mut tx, &item).await?;
        tx.commit().await?;
        Ok((item, old.id))
    };
    let corrected = async |item: Uuid| -> anyhow::Result<Value> {
        let (s, card) = a.get("alex", &format!("/review/{item}")).await?;
        assert_eq!(s, StatusCode::OK, "{card}");
        Ok(card["payload"]["old_corrected"].clone())
    };

    let (item, old) = amended("synthetic_words", None).await?;
    let body = json!({"name": "synthetic_words", "value": "Negativo", "ref_text": "Negativo",
        "effective_at": "2026-09-14T08:00:00+00:00", "corrects": old, "reason": "typo"});
    let (s, v) = a.post("alex", "/profiles/alex/manual-observations", Some(body)).await?;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let stored: (Option<String>, Option<String>) =
        sqlx::query_as("select value_code, printed_ref_range from observation where supersedes = $1")
            .bind(old)
            .fetch_one(&a.rt.pool)
            .await?;
    assert_eq!(stored, (Some("negative".into()), Some("Negativo".into())));
    assert_eq!(corrected(item).await?, json!(false));

    // in both directions, for the code of these very words and no other, and never between two codes
    let cases = [
        (None, Some("negative"), false),
        (Some("negative"), None, false),
        (None, Some("positive"), true),
        (Some("positive"), None, true),
        (None, Some("not_detected"), true),
        (Some("trace"), None, true),
        (None, Some("260385009"), true),
        (Some("260385009"), None, true),
        (Some("negative"), Some("positive"), true),
        (Some("260385009"), Some("negative"), true),
    ];
    for (n, (then, now, expected)) in cases.into_iter().enumerate() {
        let (item, old) = amended(&format!("synthetic_words_{n}"), then).await?;
        let mut tx = editing_stored(&a).await?;
        next_version(&mut tx, old, json!({"value_code": now})).await?;
        tx.commit().await?;
        assert_eq!(corrected(item).await?, json!(expected), "{then:?} to {now:?}");
    }
    Ok(())
}

/// #650: the review that accepted the earlier result can hold a reading of another shape. It counts as not there, and
/// the list still answers.
#[tokio::test]
async fn an_accepted_review_of_another_shape_does_not_break_the_list() -> R {
    let (a, second, item, _) = glucose_amendment(None).await?;
    alex_on_carmen(&a, &LAB_READER).await?;
    let mut tx = editing_stored(&a).await?;
    let filed = sqlx::query(
        "insert into review_item (household_id, profile_id, kind, document_id, candidate_row_id, payload, status, \
           decided_at) \
         select r.household_id, r.profile_id, 'candidate_row', o.document_id, o.candidate_row_id, \
           '{\"observation\": {\"printed_value\": 92, \"value_num\": {}}}', 'accepted', now() \
         from review_item r join observation o on o.id = r.observation_id \
         where r.id = $1 and o.candidate_row_id is not null",
    )
    .bind(item)
    .execute(&mut *tx)
    .await?;
    assert_eq!(filed.rows_affected(), 1);
    tx.commit().await?;
    let (s, v) = a.get("alex", &format!("/review?document_id={second}")).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let card = v["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|card| card["id"] == json!(item));
    let payload = &card.expect("the changed value is listed")["payload"];
    assert_eq!(payload["old_value"]["printed_value"], "92", "{payload}");
    assert_eq!(payload["old_corrected"], false, "{payload}");
    Ok(())
}

/// Store the next version of the result `old` in `tx`, which differs from it in the columns of `change` only. The
/// row of `old` stays locked until `tx` ends, as under a correction.
async fn next_version(tx: &mut sqlx::PgConnection, old: Uuid, change: Value) -> anyhow::Result<Uuid> {
    let columns: String = sqlx::query_scalar(
        "select string_agg(quote_ident(attname), ', ' order by attnum) from pg_attribute \
         where attrelid = 'observation'::regclass and attnum > 0 and not attisdropped and attgenerated = ''",
    )
    .fetch_one(&mut *tx)
    .await?;
    let done = sqlx::query("update observation set status = 'superseded', superseded_at = now() where id = $1")
        .bind(old)
        .execute(&mut *tx)
        .await?;
    assert_eq!(done.rows_affected(), 1);
    let id = Uuid::new_v4();
    let mut row = json!({"id": id, "supersedes": old, "status": "current", "superseded_at": null});
    for (column, value) in lane_i::obj(&change) {
        row[column] = value;
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "insert into observation ({columns}) select {columns} \
         from jsonb_populate_record((select o from observation o where o.id = $1), $2)"
    )))
    .bind(old)
    .bind(row)
    .execute(&mut *tx)
    .await?;
    Ok(id)
}

/// The amendment of Carmen's glucose, for a reader of `scopes`: the app, the item, and the result it names.
async fn amendment_for(scopes: &[&str]) -> anyhow::Result<(App, Uuid, Uuid)> {
    let (a, _, item, _) = glucose_amendment(None).await?;
    alex_on_carmen(&a, scopes).await?;
    let old: Uuid = sqlx::query_scalar("select observation_id from review_item where id = $1")
        .bind(item)
        .fetch_one(&a.rt.pool)
        .await?;
    Ok((a, item, old))
}

/// The result that replaced `old`.
async fn successor(a: &App, old: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar("select id from observation where supersedes = $1")
        .bind(old)
        .fetch_optional(&a.rt.pool)
        .await?)
}

/// An accept of `item` that says nothing of what its caller saw.
async fn accept_amendment(a: &App, item: Uuid) -> anyhow::Result<(StatusCode, Value)> {
    a.post("alex", &format!("/review/{item}/accept"), Some(json!({}))).await
}

/// [`accept_amendment`] after the next version of `old` was stored, or while it is being stored: the accept is then
/// seen waiting for it before it is committed. Returns the version and the answer.
async fn accept_after_version(
    a: &App,
    item: Uuid,
    old: Uuid,
    change: Value,
    during: bool,
) -> anyhow::Result<(Uuid, (StatusCode, Value))> {
    let mut storing = editing_stored(a).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *storing)
        .await?;
    let version = next_version(&mut storing, old, change).await?;
    if !during {
        storing.commit().await?;
        return Ok((version, accept_amendment(a, item).await?));
    }
    let store = async {
        let waits = wait_for_review_lock(&a.rt.pool, pid, None).await;
        storing.commit().await?;
        waits
    };
    let (answer, stored) = tokio::join!(accept_amendment(a, item), store);
    stored?;
    Ok((version, answer?))
}

/// The amended value took the place of `old`, and Carmen has no other glucose on file.
async fn assert_amended(a: &App, old: Uuid, (s, v): (StatusCode, Value)) -> R {
    assert_eq!(s, StatusCode::OK, "{v}");
    let stored = successor(a, old).await?;
    assert_eq!(Some(v["result_ids"][0].clone()), stored.map(|id| json!(id)), "{v}");
    let on_file: Vec<(Uuid, String)> = sqlx::query_as(
        "select id, printed_value from observation \
         where profile_id = $1 and printed_name = 'Glucosa' and status = 'current'",
    )
    .bind(a.family.profile("carmen"))
    .fetch_all(&a.rt.pool)
    .await?;
    assert_eq!(on_file, stored.map(|id| (id, "95".to_string())).as_slice());
    Ok(())
}

/// The accept was refused because the earlier result changed. Nothing was stored after `last` and the item waits.
async fn assert_result_changed(a: &App, item: Uuid, last: Uuid, (s, v): (StatusCode, Value)) -> R {
    assert_eq!(
        (s, &v["detail"]["code"]),
        (
            StatusCode::CONFLICT,
            &json!(ownhealth_ingest_pdf::EARLIER_RESULT_CHANGED)
        ),
        "{v}"
    );
    assert_eq!(status_of(a, item).await?, "open");
    assert_eq!(successor(a, last).await?, None);
    Ok(())
}

/// #651: the normalizer writes a new version of a result when it calculates it another way. A changed value that waits
/// names the version before. Its accept replaces the newest one, also after a second derivation.
#[tokio::test]
async fn i651_a_changed_value_replaces_a_result_that_was_derived_again() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    // an older version of the app calculated another verdict
    let mut tx = editing_stored(&a).await?;
    sqlx::query("update observation set interpretation = 'H' where id = $1")
        .bind(old)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(a.family.profile("carmen")), None).await?;
    tx.commit().await?;
    let derived = successor(&a, old).await?.expect("the result was derived again");
    let mut tx = editing_stored(&a).await?;
    let newest = next_version(&mut tx, derived, json!({"derivation_version": "later"})).await?;
    tx.commit().await?;
    assert_amended(&a, newest, accept_amendment(&a, item).await?).await
}

/// #651: the same while the accept waits for the new version. It replaces that one, not the one it waited for.
#[tokio::test]
async fn i651_a_changed_value_follows_a_derivation_that_runs_during_its_accept() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let change = json!({"derivation_version": "later"});
    let (version, answer) = accept_after_version(&a, item, old, change, true).await?;
    assert_amended(&a, version, answer).await
}

/// #651: a derivation that changed something a person reads refuses the accept, during it and before it.
#[tokio::test]
async fn i651_a_derivation_that_reads_another_way_refuses_the_accept() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let mut last = old;
    for (change, during) in [
        (json!({"ref_low": 61.5}), false),
        (json!({"method": "hexokinase"}), true),
        (json!({"derivation_version": "later"}), false),
    ] {
        let (version, answer) = accept_after_version(&a, item, last, change, during).await?;
        assert_result_changed(&a, item, version, answer).await?;
        last = version;
    }
    Ok(())
}

/// #651: a version with a source of its own is no derivation. It refuses the accept although it reads the same: a
/// person looked at the result and kept what it says.
#[tokio::test]
async fn i651_a_correction_that_reads_the_same_refuses_the_accept() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let source: String = sqlx::query_scalar(
        "select s.src_id from observation o \
         join observation s on s.document_id = o.document_id and s.src_id <> o.src_id \
         where o.id = $1 limit 1",
    )
    .bind(old)
    .fetch_one(&a.rt.pool)
    .await?;
    let (version, answer) = accept_after_version(&a, item, old, json!({"src_id": source}), false).await?;
    assert_result_changed(&a, item, version, answer).await?;
    // a derivation of the corrected version does not make it the first one again
    let change = json!({"derivation_version": "later"});
    let (derived, answer) = accept_after_version(&a, item, version, change, false).await?;
    assert_result_changed(&a, item, derived, answer).await
}

/// #651: a result that was withdrawn after it was derived again is not brought back.
#[tokio::test]
async fn i651_a_result_withdrawn_after_a_derivation_is_not_replaced() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let withdrawn = json!({"status": "retracted", "superseded_at": "2026-06-01T08:00:00+00:00"});
    let (version, (s, v)) = accept_after_version(&a, item, old, withdrawn, false).await?;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let told = v["detail"]["message"].as_str().unwrap_or_default();
    assert!(told.contains("was withdrawn"), "{v}");
    assert_eq!(status_of(&a, item).await?, "open");
    assert_eq!(successor(&a, version).await?, None);
    Ok(())
}

/// #651: a label on the newest version decides who may accept, by the rights of the caller at that moment. Who may read
/// it goes on, and the new version keeps the label (#618). Anyone else gets the answer of an unknown item.
#[tokio::test]
async fn i651_a_label_on_the_newest_version_is_asked_of_the_reader_and_kept() -> R {
    let label = json!({"sensitivity": ["mental_health"]});
    for during in [false, true] {
        let (a, item, old) = amendment_for(&SENSITIVE_READER).await?;
        let (version, answer) = accept_after_version(&a, item, old, label.clone(), during).await?;
        assert_amended(&a, version, answer).await?;
        let stored = successor(&a, version).await?.expect("the amended value");
        assert_eq!(stored_as(&a, stored).await?.2, ["mental_health"], "during: {during}");

        let (a, item, old) = amendment_for(&LAB_READER).await?;
        let (version, answer) = accept_after_version(&a, item, old, label.clone(), during).await?;
        let unknown = accept_amendment(&a, Uuid::new_v4()).await?;
        assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{}", unknown.1);
        assert_eq!(answer, unknown, "during: {during}");
        assert_eq!(status_of(&a, item).await?, "open");
        assert_eq!(successor(&a, version).await?, None);
    }
    Ok(())
}

/// An update of Carmen's LDL from its source, 97 and now 98, that waits for a reader of `scopes`: the app, the item,
/// and the result it names.
async fn update_for(scopes: &[&str]) -> anyhow::Result<(App, Uuid, Uuid)> {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::SrcRef;
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let stored = lane_i::obs(carmen, "97", json!({}));
    let src = SrcRef::New(lane_i::manual_src());
    let mut c = a.conn().await?;
    let old = commit_observation(&mut c, &stored, &src, CommitOptions::new("person"))
        .await?
        .id;
    drop(c);
    let update = serde_json::to_value(lane_i::obs(carmen, "98", json!({})))?;
    let payload = json!({"observation": update, "supersedes": old, "src": {"kind": "manual", "profile_id": carmen}});
    let item = item(&a, "carmen", "candidate_row", Some(payload), json!({})).await?;
    alex_on_carmen(&a, scopes).await?;
    Ok((a, item, old))
}

/// The update was stored with `labels` as the version after `old`.
async fn assert_updated(a: &App, old: Uuid, labels: &[&str], (s, v): (StatusCode, Value)) -> R {
    assert_eq!(s, StatusCode::OK, "{v}");
    let stored = successor(a, old)
        .await?
        .expect("the update replaced the newest version");
    assert_eq!(v["result_ids"], json!([stored]), "{v}");
    let (status, value, kept) = stored_as(a, stored).await?;
    assert_eq!((status.as_str(), value.as_str()), ("current", "98"));
    assert_eq!(kept, labels);
    Ok(())
}

/// The update was refused, still waits, and stored nothing over `version`.
async fn assert_not_updated(a: &App, item: Uuid, version: Uuid, (s, v): (StatusCode, Value)) -> R {
    assert_eq!(
        (s, &v["detail"]["code"]),
        (StatusCode::CONFLICT, &json!("conflict")),
        "{v}"
    );
    assert_eq!(status_of(a, item).await?, "open");
    assert_eq!(successor(a, version).await?, None);
    assert_eq!(stored_as(a, version).await?.0, "current");
    Ok(())
}

/// #651: an update from the source waits, and the result it names is derived again while it is accepted. The update
/// replaces the new version. `i651_an_update_from_the_source_replaces_a_result_that_was_derived_again` in
/// amended_sensitive.rs does the same with a real file and a real derivation.
#[tokio::test]
async fn i651_an_update_follows_a_derivation_before_and_during_its_accept() -> R {
    for during in [false, true] {
        let (a, item, old) = update_for(&LAB_READER).await?;
        let change = json!({"derivation_version": "later"});
        let (version, answer) = accept_after_version(&a, item, old, change, during).await?;
        assert_updated(&a, version, &[], answer).await?;
    }
    Ok(())
}

/// #651: an update never replaces a version that reads another way, or one with a source of its own, although it
/// reads the same.
#[tokio::test]
async fn i651_an_update_does_not_replace_a_result_that_changed() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation};
    use ownhealth_core::provenance::SrcRef;
    for corrected in [false, true] {
        let (a, item, old) = update_for(&LAB_READER).await?;
        let change = if corrected {
            // another result brings the other source
            let other = lane_i::obs(a.family.profile("carmen"), "90", json!({"day": "2026-01-10"}));
            let src = SrcRef::New(lane_i::manual_src());
            let mut c = a.conn().await?;
            let other = commit_observation(&mut c, &other, &src, CommitOptions::new("person"))
                .await?
                .id;
            let source: String = sqlx::query_scalar("select src_id from observation where id = $1")
                .bind(other)
                .fetch_one(&mut *c)
                .await?;
            json!({"src_id": source})
        } else {
            json!({"method": "direct"})
        };
        let (version, answer) = accept_after_version(&a, item, old, change, false).await?;
        assert_not_updated(&a, item, version, answer).await?;
    }
    Ok(())
}

/// #651: an update of a withdrawn result is stored after it and keeps the labels (#618), also when the result was
/// derived again before it was withdrawn. The withdrawn version stays withdrawn.
#[tokio::test]
async fn i651_an_update_of_a_result_withdrawn_after_a_derivation_is_stored_after_it() -> R {
    let (a, item, old) = update_for(&SENSITIVE_READER).await?;
    let withdrawn = json!({"status": "retracted", "superseded_at": "2026-10-01T08:00:00+00:00",
                           "sensitivity": ["mental_health"]});
    let (version, (s, v)) = accept_after_version(&a, item, old, withdrawn, false).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_as(&a, version).await?.0, "retracted");
    let stored: Uuid = serde_json::from_value(v["result_ids"][0].clone())?;
    assert_eq!(successor(&a, version).await?, Some(stored));
    let expected = (
        "current".to_string(),
        "98".to_string(),
        vec!["mental_health".to_string()],
    );
    assert_eq!(stored_as(&a, stored).await?, expected);
    Ok(())
}

/// #651: a label on the newest version decides who may accept an update, by the rights of the caller at that moment.
#[tokio::test]
async fn i651_a_label_on_the_newest_version_is_asked_before_an_update_and_kept() -> R {
    let label = json!({"sensitivity": ["mental_health"]});
    for during in [false, true] {
        let (a, item, old) = update_for(&SENSITIVE_READER).await?;
        let (version, answer) = accept_after_version(&a, item, old, label.clone(), during).await?;
        assert_updated(&a, version, &["mental_health"], answer).await?;

        let (a, item, old) = update_for(&LAB_READER).await?;
        let (version, answer) = accept_after_version(&a, item, old, label.clone(), during).await?;
        let unknown = accept_amendment(&a, Uuid::new_v4()).await?;
        assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{}", unknown.1);
        assert_eq!(answer, unknown, "during: {during}");
        assert_eq!(status_of(&a, item).await?, "open");
        assert_eq!(successor(&a, version).await?, None);
    }
    Ok(())
}

/// #647: the answer that reads another day takes the row off the earlier result. Both stay, each on its own day.
#[tokio::test]
async fn a_changed_value_on_another_day_leaves_the_earlier_result() -> R {
    let c = ChangedValue::waiting("99").await?;
    let v = c.answer("month_first").await?;
    assert!(still_waits(&v, c.item), "{v}");
    let (kind, old, mut payload, day) = c.row().await?;
    assert_eq!(
        (kind.as_str(), old, day.as_str()),
        ("candidate_row", None, "2025-11-03")
    );
    // one field that no answer shows names the earlier result, for who may see the row
    let pointer = payload
        .as_object_mut()
        .and_then(|p| p.shift_remove("moved_from_result"));
    assert_eq!(pointer, Some(json!(c.old)));
    assert!(!payload.to_string().contains(&c.old.to_string()), "{payload}");
    assert_eq!(payload.get("old_printed_value"), None, "{payload}");
    assert!(c.kept().await?);
    assert_eq!(c.stored().await?, [dated("2025-03-11", "92")]);

    let (s, v) = c.accept(json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        c.stored().await?,
        [dated("2025-03-11", "92"), dated("2025-11-03", "99")]
    );
    assert!(!c.kept().await?, "an accepted row needs no copy");
    Ok(())
}

/// #647: every answer starts from the row the import wrote. A changed answer brings the link back, however often
/// it changes, and the row then replaces the earlier result as if it had never moved.
#[tokio::test]
async fn a_changed_answer_brings_the_earlier_result_back() -> R {
    let c = ChangedValue::waiting("99").await?;
    c.answer("day_first").await?;
    let linked = c.row().await?;
    for _ in 0..2 {
        let v = c.answer("month_first").await?;
        assert!(still_waits(&v, c.item), "{v}");
        assert_eq!(c.row().await?.0, "candidate_row");
        let v = c.answer("day_first").await?;
        assert!(still_waits(&v, c.item), "{v}");
        assert_eq!(c.row().await?, linked);
    }
    let (s, v) = c.accept(json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(c.stored().await?, [dated("2025-03-11", "99")]);
    assert!(!c.kept().await?);
    Ok(())
}

/// #647: a report with a row that passes every check, rows that wait for the date order and a changed value. A bulk
/// accept stores the first one. It never takes the changed value, before or after the answer or on a picked day.
#[tokio::test]
async fn a_bulk_accept_of_a_mixed_report_leaves_the_changed_value() -> R {
    let c = ChangedValue::waiting("99").await?;
    let clear: Uuid = sqlx::query_scalar(
        "update review_item set reasons = '{}', row_conf = 1, payload = payload || \
         '{\"checks\": [{\"name\": \"dates\", \"ok\": true}], \"date_read_in\": \"clear\"}' \
         where document_id = $1 and status = 'open' and payload #>> '{observation,printed_name}' = 'Ferritina' returning id",
    )
    .bind(c.doc)
    .fetch_one(&c.app.rt.pool)
    .await?;
    let bulk = async |body: Value| -> anyhow::Result<Value> {
        let (s, v) = c.app.post("alex", "/review/bulk-accept", Some(body)).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(!v.to_string().contains(&c.item.to_string()), "{v}");
        assert_eq!(status_of(&c.app, c.item).await?, "open");
        assert_eq!(c.stored().await?, [dated("2025-03-11", "92")]);
        Ok(v)
    };
    let every_row = json!({"document_id": c.doc});
    assert_eq!(bulk(every_row.clone()).await?, json!({"accepted": [clear]}));
    let v = c.answer("day_first").await?;
    assert!(still_waits(&v, c.item), "{v}");
    bulk(every_row).await?;
    bulk(json!({"document_id": c.doc, "collected_on": "2025-03-11"})).await?;
    assert_eq!(c.row().await?.1, Some(c.old));
    Ok(())
}

/// #647: one person reads the card, and another one answers the date order before the first one accepts. The same row
/// is then something else: it replaces the earlier result, or it no longer does. The accept is refused with what its
/// caller saw, and also when it does not say what that was. Nothing is stored until the row is read again.
#[tokio::test]
async fn an_accept_does_only_what_its_caller_saw() -> R {
    let old = || dated("2025-03-11", "92");
    let two_reviewers = async || -> anyhow::Result<ChangedValue> {
        let c = ChangedValue::waiting("99").await?;
        sqlx::query(
            "insert into profile_grant (profile_id, user_id, role, categories, granted_by) \
             values ($1, $2, 'guardian', $3, $4) \
             on conflict (profile_id, user_id) do update set role = excluded.role, categories = excluded.categories",
        )
        .bind(c.app.family.profile("carmen"))
        .bind(c.app.family.user("sam"))
        .bind(&SENSITIVE_READER[..])
        .bind(c.app.family.user("alex"))
        .execute(&c.app.rt.pool)
        .await?;
        Ok(c)
    };
    let refused = |status: StatusCode, answer: &Value| {
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["detail"]["code"], "review_item_changed", "{answer}");
    };
    for (seen_after, answered, saw, now, stored) in [
        // the card showed a result of its own, and the accept would replace the earlier one
        (
            "month_first",
            "day_first",
            "candidate_row",
            "amended_report",
            vec![dated("2025-03-11", "99")],
        ),
        // the card showed the earlier result that the value replaces, and the accept would keep both
        (
            "day_first",
            "month_first",
            "amended_report",
            "candidate_row",
            vec![old(), dated("2025-11-03", "99")],
        ),
    ] {
        let c = two_reviewers().await?;
        c.answer(seen_after).await?;
        let path = format!("/review/{}", c.item);
        let (s, card) = c.app.get("sam", &path).await?;
        assert_eq!((s, &card["kind"]), (StatusCode::OK, &json!(saw)), "{card}");
        c.answer(answered).await?;
        for body in [json!({}), json!({"kind": null}), json!({"kind": card["kind"]})] {
            let (s, v) = c.accept_as("sam", body).await?;
            refused(s, &v);
            assert_eq!(status_of(&c.app, c.item).await?, "open");
            assert_eq!(c.stored().await?, [old()], "{saw}");
        }
        let (_, card) = c.app.get("sam", &path).await?;
        assert_eq!(card["kind"], now, "{card}");
        let (s, v) = c.accept_as("sam", json!({"kind": card["kind"]})).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(c.stored().await?, stored, "{saw}");
    }

    // the other answer commits while the accept waits for the row, so the accept reads one kind and locks the other
    for (seen_after, answered) in [("month_first", "day_first"), ("day_first", "month_first")] {
        let c = two_reviewers().await?;
        c.answer(answered).await?;
        let (now, result, payload, _) = c.row().await?;
        c.answer(seen_after).await?;
        let (saw, ..) = c.row().await?;
        assert_ne!(saw, now);
        let mut answering = c.app.rt.pool.begin().await?;
        let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *answering)
            .await?;
        sqlx::query("update review_item set kind = $2, observation_id = $3, payload = $4 where id = $1")
            .bind(c.item)
            .bind(&now)
            .bind(result)
            .bind(payload)
            .execute(&mut *answering)
            .await?;
        let accept = c.accept_as("sam", json!({"kind": saw}));
        let commit = async {
            let waits = wait_for_review_lock(&c.app.rt.pool, blocker, None).await;
            answering.commit().await?;
            waits
        };
        let (accepted, committed) = tokio::join!(accept, commit);
        committed?;
        let (s, v) = accepted?;
        refused(s, &v);
        assert_eq!(status_of(&c.app, c.item).await?, "open");
        assert_eq!(c.row().await?.0, now);
        assert_eq!(c.stored().await?, [old()], "{saw}");
    }

    // a row on a day of neither order has no copy, and it moved all the same
    let c = two_reviewers().await?;
    sqlx::query(
        "update review_item set payload = \
         jsonb_set(payload, '{observation,effective_at}', '\"2025-04-01T00:00:00+00:00\"') where id = $1",
    )
    .bind(c.item)
    .execute(&c.app.rt.pool)
    .await?;
    c.answer("month_first").await?;
    assert!(!c.kept().await?);
    let (s, v) = c.accept_as("sam", json!({})).await?;
    refused(s, &v);
    assert_eq!(c.stored().await?, [old()]);

    // no answer moved this one: an accept that names no kind does what every card of it said
    let c = two_reviewers().await?;
    c.answer("day_first").await?;
    let (s, v) = c.accept_as("sam", json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(c.stored().await?, [dated("2025-03-11", "99")]);
    Ok(())
}

/// #647: the earlier result was withdrawn while the row was on another day. There is nothing to replace any more,
/// so the row comes back to its day as a result of its own.
#[tokio::test]
async fn a_changed_answer_links_no_result_that_was_withdrawn() -> R {
    let c = ChangedValue::waiting("99").await?;
    c.answer("month_first").await?;
    let mut tx = editing_stored(&c.app).await?;
    sqlx::query("update observation set status = 'retracted' where id = $1")
        .bind(c.old)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let v = c.answer("day_first").await?;
    assert!(still_waits(&v, c.item), "{v}");
    let (kind, old, _, day) = c.row().await?;
    assert_eq!(
        (kind.as_str(), old, day.as_str()),
        ("candidate_row", None, "2025-03-11")
    );
    let (s, v) = c.accept(json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(c.stored().await?, [dated("2025-03-11", "99")]);
    Ok(())
}

/// #647: the earlier result was withdrawn after the answer. The row can replace nothing any more, and the same
/// answer, given once more, makes it a result of its own.
#[tokio::test]
async fn the_same_answer_frees_a_changed_value_whose_result_was_withdrawn() -> R {
    let c = ChangedValue::waiting("99").await?;
    c.answer("day_first").await?;
    let mut tx = editing_stored(&c.app).await?;
    sqlx::query("update observation set status = 'retracted' where id = $1")
        .bind(c.old)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    for changed in [true, false] {
        let v = c.answer("day_first").await?;
        assert_eq!(v["changed"], json!(changed), "{v}");
        assert!(still_waits(&v, c.item), "{v}");
        let (kind, old, _, day) = c.row().await?;
        assert_eq!(
            (kind.as_str(), old, day.as_str()),
            ("candidate_row", None, "2025-03-11")
        );
    }
    let (s, v) = c.accept(json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(c.stored().await?, [dated("2025-03-11", "99")]);
    Ok(())
}

/// #655: the page of a changed value prints a clear date, and a page read later prints `11/03/2026`. The answer is
/// about that page. The changed value keeps its day and the result it replaces, whichever order is chosen.
#[tokio::test]
async fn an_answer_leaves_a_changed_value_alone_that_another_page_dated_clearly() -> R {
    let (a, doc, item, _) = glucose_amendment(None).await?;
    sqlx::query("update profile_grant set role = 'guardian' where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("carmen"))
        .execute(&a.rt.pool)
        .await?;
    alex_on_carmen(&a, &LAB_READER).await?;
    let read = |collected: &str| json!({"birth": null, "collected": collected, "reported": null});
    sqlx::query("update document set flags = jsonb_set(flags, '{date_order}', $2) where id = $1")
        .bind(doc)
        .bind(json!({
            "printed": read("11/03/2026"),
            "short_year": false,
            "read_as": "day_first",
            "unclear": true,
            "chosen": null,
            "readings": {"day_first": read("2026-03-11"), "month_first": read("2026-11-03")},
        }))
        .execute(&a.rt.pool)
        .await?;
    let row = async || -> anyhow::Result<(String, Option<Uuid>, Value)> {
        Ok(
            sqlx::query_as("select kind, observation_id, payload from review_item where id = $1")
                .bind(item)
                .fetch_one(&a.rt.pool)
                .await?,
        )
    };
    let before = row().await?;
    let old = before.1.ok_or_else(|| anyhow::anyhow!("no earlier result"))?;
    let (day, _, passed) = held_day(&a, item).await?;
    assert_eq!((before.0.as_str(), day.as_str()), ("amended_report", "2026-05-05"));
    assert_eq!(passed, json!(true));
    for order in ["month_first", "day_first"] {
        let (held, changed) = answer_order(&a, doc, order).await?;
        assert!(changed && held.contains(&item), "{order}: {held:?}");
        assert_eq!(row().await?, before, "{order}");
    }
    decide(&a, item, "accept").await?;
    assert_eq!(stored_as(&a, old).await?.0, "superseded");
    Ok(())
}

/// Every object in `v` that is the item `id` itself.
fn cards_of<'a>(v: &'a Value, id: &str) -> Vec<&'a Value> {
    match v {
        Value::Object(fields) if fields.get("id").is_some_and(|own| own == id) => vec![v],
        Value::Object(fields) => fields.values().flat_map(|v| cards_of(v, id)).collect(),
        Value::Array(list) => list.iter().flat_map(|v| cards_of(v, id)).collect(),
        _ => Vec::new(),
    }
}

/// #647: a changed value shows only to who may read the earlier result, also after the order moved it, and by what
/// that result is now. Nobody else decides on it, one by one or in bulk, and its card does not name that result.
#[tokio::test]
async fn a_moved_row_shows_only_to_who_may_read_the_earlier_result() -> R {
    let told = |places: &[(String, Value)], id: Uuid| -> Vec<String> {
        let id = id.to_string();
        let named = places.iter().filter(|(_, v)| v.to_string().contains(&id));
        named.map(|(place, _)| place.clone()).collect()
    };
    // the earlier report went to a profile that Alex does not reach
    for order in ["month_first", "day_first"] {
        let c = ChangedValue::waiting("99").await?;
        let earlier: Uuid = sqlx::query_scalar("select document_id from observation where id = $1")
            .bind(c.old)
            .fetch_one(&c.app.rt.pool)
            .await?;
        move_to_lucia(&c.app, earlier).await?;
        alex_leaves_lucia(&c.app).await?;
        let v = c.answer(order).await?;
        assert!(!v.to_string().contains(&c.item.to_string()), "{order}: {v}");
        assert_eq!(c.row().await?.0, "candidate_row", "{order}");
        let places = review_places(&c.app, &SENSITIVE_READER, c.doc, c.item).await?;
        assert!(told(&places, c.item).is_empty(), "{order}: {places:?}");
    }

    // the earlier result became sensitive after the row had moved
    let c = ChangedValue::waiting("99").await?;
    c.answer("month_first").await?;
    let mut tx = editing_stored(&c.app).await?;
    sqlx::query("update observation set sensitivity = '{mental_health}' where id = $1")
        .bind(c.old)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let places = review_places(&c.app, &LAB_READER, c.doc, c.item).await?;
    assert!(told(&places, c.item).is_empty(), "{places:?}");
    let every_row = json!({"document_id": c.doc});
    for bulk in [
        every_row.clone(),
        json!({"document_id": c.doc, "collected_on": "2025-11-03"}),
    ] {
        let (s, v) = c.app.post("alex", "/review/bulk-accept", Some(bulk)).await?;
        assert_eq!((s, &v), (StatusCode::OK, &json!({"accepted": []})));
        assert_eq!(status_of(&c.app, c.item).await?, "open");
    }
    let places = review_places(&c.app, &SENSITIVE_READER, c.doc, c.item).await?;
    let shown = told(&places, c.item);
    for place in ["list", "item", "export"] {
        assert!(shown.iter().any(|named| named == place), "{place}: {shown:?}");
    }
    let id = c.item.to_string();
    let cards: Vec<&Value> = places.iter().flat_map(|(_, v)| cards_of(v, &id)).collect();
    assert!(cards.len() >= 3, "{cards:?}");
    let old = c.old.to_string();
    assert!(cards.iter().all(|card| !card.to_string().contains(&old)), "{cards:?}");
    assert!(
        places.iter().all(|(_, v)| !v.to_string().contains("moved_from_result")),
        "{places:?}"
    );
    // who may read the earlier result accepts the row with the others
    let (s, v) = c.app.post("alex", "/review/bulk-accept", Some(every_row)).await?;
    assert_eq!((s, &v), (StatusCode::OK, &json!({"accepted": [c.item]})));
    Ok(())
}

/// #647: an earlier version took the answer and left the changed value on the misread day. No accept stores it, and
/// the same answer, given once more, moves the row and keeps its copy.
#[tokio::test]
async fn a_changed_value_an_earlier_version_left_is_dated_again() -> R {
    let c = ChangedValue::waiting("99").await?;
    sqlx::query(
        "update document set flags = jsonb_set(flags, '{date_order}', flags->'date_order' || \
         '{\"chosen\": \"month_first\", \"read_as\": \"month_first\"}') where id = $1",
    )
    .bind(c.doc)
    .execute(&c.app.rt.pool)
    .await?;
    let (s, v) = c.accept(json!({})).await?;
    assert_asks_for_the_order(s, &v);
    for changed in [true, false] {
        let v = c.answer("month_first").await?;
        assert_eq!(v["changed"], json!(changed), "{v}");
        assert!(still_waits(&v, c.item), "{v}");
        let (kind, _, _, day) = c.row().await?;
        assert_eq!((kind.as_str(), day.as_str()), ("candidate_row", "2025-11-03"));
        assert!(c.kept().await?);
    }
    c.answer("day_first").await?;
    assert_eq!(c.row().await?.1, Some(c.old));

    // a row on a day of neither order was not read from these dates: nothing could bring its link back
    let c = ChangedValue::waiting("99").await?;
    sqlx::query(
        "update review_item set payload = \
         jsonb_set(payload, '{observation,effective_at}', '\"2025-04-01T00:00:00+00:00\"') where id = $1",
    )
    .bind(c.item)
    .execute(&c.app.rt.pool)
    .await?;
    c.answer("month_first").await?;
    let (kind, old, _, day) = c.row().await?;
    assert_eq!(
        (kind.as_str(), old, day.as_str()),
        ("candidate_row", None, "2025-11-03")
    );
    assert!(!c.kept().await?);
    assert_eq!(c.stored().await?, [dated("2025-03-11", "92")]);
    Ok(())
}

/// #647: a final report that repeats a provisional result replaces it, so its row waits for the order too.
#[tokio::test]
async fn a_final_row_that_repeats_a_provisional_result_waits_for_the_date_order() -> R {
    for (order, stored) in [
        ("day_first", vec![dated("2025-03-11", "92")]),
        (
            "month_first",
            vec![dated("2025-03-11", "92"), dated("2025-11-03", "92")],
        ),
    ] {
        let c = ChangedValue::after("92", "provisional").await?;
        let (s, v) = c.accept(json!({})).await?;
        assert_asks_for_the_order(s, &v);
        assert_eq!(stored_as(&c.app, c.old).await?.0, "provisional");
        let v = c.answer(order).await?;
        assert!(still_waits(&v, c.item), "{v}");
        assert_eq!(stored_as(&c.app, c.old).await?.0, "provisional", "{order}");
        let (s, v) = c.accept(json!({})).await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(c.stored().await?, stored, "{order}");
        let left = stored_as(&c.app, c.old).await?.0;
        assert_eq!(left == "provisional", order == "month_first", "{order}: {left}");
    }
    Ok(())
}

/// #647: a changed value of a sensitive result shows only to who may read that result. An answer by somebody who
/// may not does not name the row, moves it all the same, and leaves it closed on its new day.
#[tokio::test]
async fn an_answer_does_not_tell_of_a_changed_value_of_a_sensitive_result() -> R {
    let c = ChangedValue::waiting("99").await?;
    let mut tx = editing_stored(&c.app).await?;
    sqlx::query("update observation set sensitivity = '{mental_health}' where id = $1")
        .bind(c.old)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let path = format!("/review/{}", c.item);
    let hidden = async || -> R {
        alex_on_carmen(&c.app, &LAB_READER).await?;
        let (s, v) = c.app.get("alex", &path).await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
        let (s, v) = c.app.get("alex", "/review?profile=carmen").await?;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(!v.to_string().contains(&c.item.to_string()), "{v}");
        Ok(())
    };
    hidden().await?;
    let v = c.answer("month_first").await?;
    assert!(!v.to_string().contains(&c.item.to_string()), "{v}");
    let (kind, old, payload, day) = c.row().await?;
    assert_eq!(
        (kind.as_str(), old, day.as_str()),
        ("candidate_row", None, "2025-11-03")
    );
    assert_eq!(payload["observation"]["sensitivity"], json!(["mental_health"]));
    hidden().await?;

    // who may read the result is told of the row, and the way back links it again
    alex_on_carmen(&c.app, &SENSITIVE_READER).await?;
    let (s, v) = c.app.get("alex", &path).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let v = c.answer("day_first").await?;
    assert!(still_waits(&v, c.item), "{v}");
    assert_eq!(c.row().await?.1, Some(c.old));
    hidden().await?;
    alex_on_carmen(&c.app, &SENSITIVE_READER).await?;
    c.answer("month_first").await?;
    let (s, v) = c.accept(json!({})).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let labels: Vec<Vec<String>> = sqlx::query_scalar(
        "select sensitivity from observation where document_id = $1 and printed_name = 'Glucosa' and status = 'current'",
    )
    .bind(c.doc)
    .fetch_all(&c.app.rt.pool)
    .await?;
    assert_eq!(labels, [["mental_health"]]);
    Ok(())
}

/// #647: the copy of a moved row is for a changed answer only. No list, card, agent answer or ZIP shows it.
#[tokio::test]
async fn no_answer_shows_the_kept_copy_of_a_moved_row() -> R {
    let c = ChangedValue::waiting("99").await?;
    c.answer("month_first").await?;
    let marked = sqlx::query(
        "update amended_row_original set payload = payload || '{\"note\": \"only-in-the-copy\"}' where review_item_id = $1",
    )
    .bind(c.item)
    .execute(&c.app.rt.pool)
    .await?;
    assert_eq!(marked.rows_affected(), 1);
    let mut shown = 0;
    for (place, v) in review_places(&c.app, &SENSITIVE_READER, c.doc, c.item).await? {
        let text = v.to_string();
        shown += usize::from(text.contains(&c.item.to_string()));
        assert!(!text.contains("only-in-the-copy"), "{place}: {text}");
        assert!(!text.contains("amended_row_original"), "{place}: {text}");
    }
    assert!(shown >= 3, "the row itself is listed");
    Ok(())
}

/// #647: the copy goes with every decision that ends the row, and with the profile. A rejected row keeps it, as it
/// can be reopened.
#[tokio::test]
async fn the_kept_copy_of_a_moved_row_goes_with_the_row() -> R {
    let c = ChangedValue::waiting("99").await?;
    c.answer("month_first").await?;
    let path = |action: &str| format!("/review/{}/{action}", c.item);
    let reason = || Some(json!({"reason": "misread"}));
    let (s, v) = c.app.post("alex", &path("reject"), reason()).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(c.kept().await?, "a rejected row can come back");
    let (s, v) = c.app.post("alex", &path("reopen"), None).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    c.answer("day_first").await?;
    assert_eq!(c.row().await?.1, Some(c.old));
    let (s, v) = c.app.post("alex", &path("dismiss"), reason()).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!c.kept().await?, "a dismissed row cannot come back");

    let c = ChangedValue::waiting("99").await?;
    c.answer("month_first").await?;
    assert!(c.kept().await?);
    let mut tx = c.app.rt.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, c.app.family.profile("carmen")).await?;
    tx.commit().await?;
    let left: i64 = sqlx::query_scalar("select count(*) from amended_row_original")
        .fetch_one(&c.app.rt.pool)
        .await?;
    assert_eq!(left, 0);
    Ok(())
}

/// A final report confirms the ordinary result it prints again, whether or not an equal sensitive one waits beside
/// it: a reader of ordinary results is shown the same. The sensitive one waits for who may read it, and neither
/// decision on it changes the ordinary result.
#[tokio::test]
async fn i560_a_final_report_confirms_an_ordinary_result_beside_an_equal_sensitive_one() -> R {
    let handle = regex::Regex::new(r"doc_[0-9]{4}-[0-9]{2}-[0-9]{2}_[0-9a-f]{8}")?;
    let confirmed = ("current".to_string(), "95".to_string(), Vec::new());
    let mut seen: Vec<Vec<(String, String)>> = Vec::new();
    for twin in [false, true] {
        let (a, doc, ordinary, _) = final_after_preliminary(twin).await?;
        assert_eq!(stored_as(&a, ordinary).await?, confirmed, "sensitive twin {twin}");
        let mut places = review_places(&a, &LAB_READER, doc, ordinary).await?;
        let (_, mut results) = a.get("alex", "/profiles/carmen/observations").await?;
        // results of one time are listed by id, which differs from run to run
        for list in results.as_object_mut().into_iter().flat_map(|body| body.values_mut()) {
            if let Some(list) = list.as_array_mut() {
                list.sort_by_key(|result| result["name"].to_string());
            }
        }
        places.push(("results".into(), results));
        let mut shown = Vec::new();
        for (place, v) in places {
            let text = ids_and_instants_normalized(&v)?;
            shown.push((place, handle.replace_all(&text, "<document>").into_owned()));
        }
        seen.push(shown);
    }
    assert_eq!(
        seen[0], seen[1],
        "a reader of ordinary results is told of the sensitive one"
    );

    for decision in ["accept", "reject"] {
        let (a, doc, ordinary, hidden) = final_after_preliminary(true).await?;
        let hidden = hidden.ok_or_else(|| anyhow::anyhow!("no sensitive result"))?;
        let waiting: Vec<(Uuid, String)> = sqlx::query_as(
            "select id, status from review_item where document_id = $1 and kind = 'amended_report' \
             and observation_id = $2",
        )
        .bind(doc)
        .bind(hidden)
        .fetch_all(&a.rt.pool)
        .await?;
        assert_eq!(waiting.len(), 1, "{decision}: {waiting:?}");
        assert_eq!(waiting[0].1, "open", "{decision}");
        assert_eq!(stored_as(&a, hidden).await?.0, "provisional", "{decision}");
        let uri = format!("/review/{}/{decision}", waiting[0].0);
        let body = json!({"reason": "Not the same"});
        alex_on_carmen(&a, &LAB_READER).await?;
        let (status, answer) = a.post("alex", &uri, Some(body.clone())).await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{decision}: {answer}");
        alex_on_carmen(&a, &SENSITIVE_READER).await?;
        let (status, answer) = a.post("alex", &uri, Some(body)).await?;
        assert_eq!(status, StatusCode::OK, "{decision}: {answer}");
        assert_eq!(stored_as(&a, ordinary).await?, confirmed, "{decision}");
        let left = if decision == "accept" {
            "superseded"
        } else {
            "provisional"
        };
        assert_eq!(stored_as(&a, hidden).await?.0, left, "{decision}");
    }
    Ok(())
}

/// The readers whose card of [`carmen_held_glucose`] shows no range (issue 586), by whether a pregnancy covering
/// its date is recorded and what Alex may read.
const HIDDEN_RANGE_CARDS: [(&str, bool, &[&str]); 3] = [
    ("no scope", false, &["read:summary", "read:labs", "read:records"]),
    (
        "no scope, pregnancy",
        true,
        &["read:summary", "read:labs", "read:records"],
    ),
    (
        "covered by the pregnancy",
        true,
        &["read:summary", "read:labs", "read:records", "read:sensitive"],
    ),
];

/// The range on Alex's card of `item`, as an edit says it (`shown_range`).
async fn range_on_card(a: &App, item: Uuid) -> anyhow::Result<Value> {
    let (s, card) = a.get("alex", &format!("/review/{item}")).await?;
    anyhow::ensure!(s == StatusCode::OK, "{card}");
    let shown = &card["payload"]["observation"];
    Ok(json!({"ref_low": shown["ref_low"], "ref_high": shown["ref_high"],
        "printed_ref_range": shown["printed_ref_range"]}))
}

/// Alex's accept of `item` with `edits`: the status and the answer, its ids and instants replaced.
async fn accept_edited(a: &App, item: Uuid, edits: &Value) -> anyhow::Result<(StatusCode, String)> {
    let (s, v) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({"edits": edits})))
        .await?;
    Ok((s, ids_and_instants_normalized(&v)?))
}

/// The limits and the range text stored for the result `item` was accepted as, after a later re-check of it.
async fn stored_range(a: &App, item: Uuid) -> anyhow::Result<(Option<f64>, Option<f64>, Option<String>)> {
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_normalize::rederive(&mut tx, Some(a.family.profile("carmen")), None).await?;
    tx.commit().await?;
    Ok(sqlx::query_as(
        "with recursive chain(id) as (select unnest(result_ids) from review_item where id = $1 union all \
           select o.id from observation o join chain c on o.supersedes = c.id) \
         select o.ref_low::float8, o.ref_high::float8, o.printed_ref_range from observation o \
         join chain c on o.id = c.id where o.status = 'current'",
    )
    .bind(item)
    .fetch_one(&a.rt.pool)
    .await?)
}

/// Issue 586: a card that hides the range of a result shows an empty one, and edits are made on that, whether or
/// not they say it is the range shown. The range can be removed or replaced, and no limits sent back is no edit.
#[tokio::test]
async fn a_range_the_card_hides_can_be_edited_on_the_empty_one_it_shows() -> R {
    let empty = json!({"ref_low": null, "ref_high": null, "printed_ref_range": null});
    let sent = (Some(70.0), Some(100.0));
    let mut wrong = Vec::new();
    for ((case, pregnant, scopes), told) in HIDDEN_RANGE_CARDS.into_iter().flat_map(|c| [(c, true), (c, false)]) {
        for (edit, expected) in [
            (json!({"printed_ref_range": null}), (None, None)),
            (empty.clone(), (None, None)),
            (json!({"ref_high": "90"}), (None, Some(90.0))),
            (json!({"ref_low": null, "ref_high": "60"}), (None, Some(60.0))),
            (json!({"ref_low": "5"}), (Some(5.0), None)),
            (json!({"ref_low": null, "ref_high": null}), sent),
            (json!({}), sent),
        ] {
            let a = app().await?;
            let item = carmen_held_glucose(&a).await?;
            if pregnant {
                carmen_pregnancy(&a).await?;
            }
            alex_on_carmen(&a, scopes).await?;
            assert_eq!(
                range_on_card(&a, item).await?,
                empty,
                "{case}: the card hides the range"
            );
            let mut edits = edit.clone();
            if told {
                edits["shown_range"] = empty.clone();
            }
            let (s, answer) = accept_edited(&a, item, &edits).await?;
            if s != StatusCode::OK {
                wrong.push(format!("{case}, told {told}, {edit}: {s} {answer}"));
                continue;
            }
            let (low, high, text) = stored_range(&a, item).await?;
            if (low, high) != expected {
                wrong.push(format!(
                    "{case}, told {told}, {edit}: stored {low:?} - {high:?}, {text:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// Issue 586: a hidden range that moved since the item was queued refuses no edit, whether or not it says the
/// range shown: the card showed none before and shows none now.
#[tokio::test]
async fn a_hidden_range_that_moved_since_it_was_queued_refuses_no_edit() -> R {
    let mut wrong = Vec::new();
    for ((case, pregnant, scopes), told) in HIDDEN_RANGE_CARDS.into_iter().flat_map(|c| [(c, true), (c, false)]) {
        let a = app().await?;
        let set_sex = async |sex: &str| -> R {
            sqlx::query("update profile set sex_at_birth = $2 where id = $1")
                .bind(a.family.profile("carmen"))
                .bind(sex)
                .execute(&a.rt.pool)
                .await?;
            Ok(())
        };
        // queued for a man, whom no range its source sent fits: the one for women is picked now
        set_sex("male").await?;
        let item = carmen_held_glucose(&a).await?;
        set_sex("female").await?;
        if pregnant {
            carmen_pregnancy(&a).await?;
        }
        alex_on_carmen(&a, scopes).await?;
        let mut edits = json!({"ref_high": "60"});
        if told {
            edits["shown_range"] = range_on_card(&a, item).await?;
        }
        let (s, answer) = accept_edited(&a, item, &edits).await?;
        if s != StatusCode::OK {
            wrong.push(format!("{case}, told {told}: {s} {answer}"));
            continue;
        }
        let (low, high, _) = stored_range(&a, item).await?;
        if (low, high) != (None, Some(60.0)) {
            wrong.push(format!("{case}, told {told}: stored {low:?} - {high:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// Retract the pregnancy recorded for Carmen, if one is.
async fn retract_carmen_pregnancy(a: &App) -> R {
    use ownhealth_core::health_log::{self as log, kinds};
    let carmen = a.family.profile("carmen");
    let recorded: Option<Uuid> =
        sqlx::query_scalar("select id from pregnancy_episode where profile_id = $1 and status = 'current'")
            .bind(carmen)
            .fetch_optional(&a.rt.pool)
            .await?;
    if let Some(episode) = recorded {
        let mut tx = a.rt.pool.begin().await?;
        log::retract(&mut tx, kinds::PREGNANCY_EPISODE, carmen, episode, "synthetic").await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Issue 586: a limit typed in place of a hidden range is the reviewer's own, also when it equals the hidden one,
/// and what the source sent stays in the received resource. A pregnancy recorded or retracted later, each with a
/// re-check, brings no limit of the source back.
#[tokio::test]
async fn a_range_typed_in_place_of_a_hidden_one_stays_the_reviewers_own() -> R {
    for (case, pregnant, scopes) in HIDDEN_RANGE_CARDS {
        for (high, told) in [(90.0, true), (100.0, true), (100.0, false)] {
            let a = app().await?;
            let item = carmen_held_glucose(&a).await?;
            if pregnant {
                carmen_pregnancy(&a).await?;
            }
            alex_on_carmen(&a, scopes).await?;
            let mut edits = json!({"ref_high": high.to_string()});
            if told {
                edits["shown_range"] = range_on_card(&a, item).await?;
            }
            let what = format!("{case}, {high}, told {told}");
            let (s, answer) = accept_edited(&a, item, &edits).await?;
            assert_eq!(s, StatusCode::OK, "{what}: {answer}");
            let expected = (None, Some(high), Some(format!("≤ {high}")));
            assert_eq!(stored_range(&a, item).await?, expected, "{what}");
            let (source, sent): (Option<String>, Value) = sqlx::query_as(
                "select o.ref_basis->>'source', coalesce(o.source_fhir, o.fhir)->'referenceRange' \
                 from observation o join review_item i on o.id = any(i.result_ids) where i.id = $1",
            )
            .bind(item)
            .fetch_one(&a.rt.pool)
            .await?;
            assert_eq!(source.as_deref(), Some("typed"), "{what}");
            let limits = [&sent[0]["low"], &sent[0]["high"], &sent[1]["high"]].map(|limit| limit["value"].as_f64());
            assert_eq!(limits, [Some(70.0), Some(100.0), Some(92.0)], "{what}: {sent}");
            retract_carmen_pregnancy(&a).await?;
            assert_eq!(stored_range(&a, item).await?, expected, "{what}, no pregnancy");
            carmen_pregnancy(&a).await?;
            assert_eq!(stored_range(&a, item).await?, expected, "{what}, a pregnancy recorded");
            retract_carmen_pregnancy(&a).await?;
            assert_eq!(
                stored_range(&a, item).await?,
                expected,
                "{what}, the pregnancy retracted"
            );
        }
    }
    Ok(())
}

/// The controls of issue 586: a reviewer whose card shows the range edits it with that range as the one shown,
/// and one whose card hides it accepts the result without an edit.
#[tokio::test]
async fn a_range_the_card_shows_is_edited_and_a_hidden_one_accepted_as_it_is() -> R {
    let a = app().await?;
    let item = carmen_held_glucose(&a).await?;
    alex_on_carmen(&a, &["read:summary", "read:labs", "read:records", "read:sensitive"]).await?;
    let shown = range_on_card(&a, item).await?;
    assert_ne!(shown["ref_high"], Value::Null, "{shown}");
    let (s, answer) = accept_edited(&a, item, &json!({"ref_high": "90", "shown_range": shown})).await?;
    assert_eq!(s, StatusCode::OK, "{answer}");
    let (low, high, _) = stored_range(&a, item).await?;
    assert_eq!(
        (low, high),
        (Some(70.0), Some(90.0)),
        "the limit shown and left out is kept"
    );
    for (case, pregnant, scopes) in HIDDEN_RANGE_CARDS {
        let a = app().await?;
        let item = carmen_held_glucose(&a).await?;
        if pregnant {
            carmen_pregnancy(&a).await?;
        }
        alex_on_carmen(&a, scopes).await?;
        let (s, answer) = accept_edited(&a, item, &json!({})).await?;
        assert_eq!(s, StatusCode::OK, "{case}: {answer}");
        let (low, high, _) = stored_range(&a, item).await?;
        assert_eq!((low, high), (Some(70.0), Some(100.0)), "{case}");
    }
    Ok(())
}

/// Issue 586: an edit made on a card that showed another range than the card shows now is refused, whether the
/// card hides the range since or shows it since, and the item stays open.
#[tokio::test]
async fn an_edit_is_refused_when_the_card_starts_or_stops_hiding_the_range() -> R {
    let lab = ["read:summary", "read:labs", "read:records"];
    let full = ["read:summary", "read:labs", "read:records", "read:sensitive"];
    let mut taken = Vec::new();
    for (case, before, after) in [
        ("the scope is withdrawn", (&full[..], false), (&lab[..], false)),
        ("the scope is given", (&lab[..], false), (&full[..], false)),
        ("a pregnancy is recorded", (&full[..], false), (&full[..], true)),
        ("the pregnancy is retracted", (&full[..], true), (&full[..], false)),
    ] {
        let a = app().await?;
        let item = carmen_held_glucose(&a).await?;
        let set = async |(scopes, pregnant): (&[&str], bool)| -> R {
            retract_carmen_pregnancy(&a).await?;
            if pregnant {
                carmen_pregnancy(&a).await?;
            }
            alex_on_carmen(&a, scopes).await
        };
        set(before).await?;
        let shown = range_on_card(&a, item).await?;
        set(after).await?;
        assert_ne!(range_on_card(&a, item).await?, shown, "{case}: the card changed");
        for edit in [json!({"printed_ref_range": null}), json!({"ref_high": "90"}), json!({})] {
            let mut edits = edit.clone();
            edits["shown_range"] = shown.clone();
            let (s, answer) = accept_edited(&a, item, &edits).await?;
            if s != StatusCode::CONFLICT || status_of(&a, item).await? != "open" {
                taken.push(format!("{case}, {edit}: {s} {answer}"));
            }
        }
    }
    assert!(taken.is_empty(), "{}", taken.join("\n"));
    Ok(())
}

/// Issue 586, decided: an edit that does not say the range shown is taken on the card as it is when the edit comes.
/// Alex saw 70 - 100, a pregnancy recorded since hides it, and the one limit typed then stands alone. The same edit
/// with the range seen is refused.
#[tokio::test]
async fn a_limit_typed_without_the_range_shown_stands_alone_once_the_card_hides_it() -> R {
    for told in [false, true] {
        let a = app().await?;
        let item = carmen_held_glucose(&a).await?;
        alex_on_carmen(&a, &["read:summary", "read:labs", "read:records", "read:sensitive"]).await?;
        let seen = range_on_card(&a, item).await?;
        assert_eq!(
            [&seen["ref_low"], &seen["ref_high"]].map(|limit| limit.as_str().and_then(|l| l.parse::<f64>().ok())),
            [Some(70.0), Some(100.0)],
            "{seen}"
        );
        carmen_pregnancy(&a).await?;
        let mut edits = json!({"ref_high": "90"});
        if told {
            edits["shown_range"] = seen;
        }
        let (s, answer) = accept_edited(&a, item, &edits).await?;
        if told {
            assert_eq!(s, StatusCode::CONFLICT, "{answer}");
            assert_eq!(status_of(&a, item).await?, "open");
            continue;
        }
        assert_eq!(s, StatusCode::OK, "{answer}");
        let (low, high, _) = stored_range(&a, item).await?;
        assert_eq!(
            (low, high),
            (None, Some(90.0)),
            "the limit seen before is not merged in"
        );
    }
    Ok(())
}

/// Issue 586: a reviewer without read:sensitive is answered the same whether or not a pregnancy is recorded, also
/// when their limit contradicts one the card hides, and no answer has a limit of the hidden range.
#[tokio::test]
async fn an_edit_of_a_hidden_range_tells_neither_the_range_nor_a_pregnancy() -> R {
    let empty = json!({"ref_low": null, "ref_high": null, "printed_ref_range": null});
    let untold = Value::Null;
    let guessed = json!({"ref_low": "70", "ref_high": "100", "printed_ref_range": null});
    for (edit, shown, expected) in [
        (json!({"printed_ref_range": null}), &empty, StatusCode::OK),
        (json!({"ref_high": "60"}), &empty, StatusCode::OK),
        (json!({"ref_low": "120"}), &empty, StatusCode::OK),
        (json!({}), &empty, StatusCode::OK),
        (json!({"printed_ref_range": null}), &untold, StatusCode::OK),
        (json!({"ref_high": "60"}), &untold, StatusCode::OK),
        (json!({"ref_low": "120"}), &untold, StatusCode::OK),
        (json!({"ref_high": "60"}), &guessed, StatusCode::CONFLICT),
        (json!({}), &guessed, StatusCode::CONFLICT),
        (
            json!({"ref_low": "9", "ref_high": "8"}),
            &empty,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let mut answers = Vec::new();
        for pregnant in [false, true] {
            let a = app().await?;
            let item = carmen_held_glucose(&a).await?;
            if pregnant {
                carmen_pregnancy(&a).await?;
            }
            alex_on_carmen(&a, &["read:summary", "read:labs", "read:records"]).await?;
            let mut edits = edit.clone();
            edits["shown_range"] = shown.clone();
            let (s, answer) = accept_edited(&a, item, &edits).await?;
            assert_eq!(s, expected, "{edit} on {shown}: {answer}");
            for told in ["70", "100", "regnan"] {
                assert!(!answer.contains(told), "{edit} on {shown}: {answer}");
            }
            answers.push(answer);
        }
        assert_eq!(answers[0], answers[1], "{edit} on {shown}");
    }
    Ok(())
}

/// Issue 586 for a printed range with a band for pregnancy, on a new result and on an amended report: no limits
/// sent back is no edit, a limit typed stands alone, and the range can be removed.
#[tokio::test]
async fn a_printed_range_whose_limits_the_card_hides_can_be_edited() -> R {
    use ownhealth_core::observations::EffectiveTiming;
    let text = "Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0";
    let mut wrong = Vec::new();
    for kind in ["candidate_row", "amended_report"] {
        for (case, pregnant, scopes) in HIDDEN_RANGE_CARDS {
            for (edit, expected) in [
                (
                    json!({"ref_low": null, "ref_high": null}),
                    (Some(12.0), Some(16.0), Some(text)),
                ),
                (json!({"ref_high": "11"}), (None, Some(11.0), Some("≤ 11"))),
                (json!({"printed_ref_range": null}), (None, None, None)),
            ] {
                let a = app().await?;
                let carmen = a.family.profile("carmen");
                let mut c = a.conn().await?;
                let old = accepted_result(&mut c, carmen, ("Hemoglobina", "13,0"), "2026-05-12", false).await?;
                let n = ownhealth_normalize::normalize_row(
                    &mut c,
                    &ownhealth_normalize::RowIn {
                        profile_id: carmen,
                        printed_name: "Hemoglobina",
                        printed_value: "11,5",
                        printed_unit: Some("g/dL"),
                        printed_range: Some(text),
                        printed_flag: None,
                        timing: EffectiveTiming::unspecified(chrono::DateTime::parse_from_rfc3339(
                            "2026-05-12T00:00:00Z",
                        )?),
                        lang: "es",
                        specimen: None,
                        provider: None,
                        loinc: None,
                        method: None,
                        document_id: None,
                    },
                )
                .await?;
                let mut payload = json!({"observation": n.observation, "checks": n.checks,
                    "src": {"kind": "manual", "profile_id": carmen}});
                if kind == "amended_report" {
                    payload["old_observation_id"] = json!(old);
                }
                let item = create_item(
                    &mut c,
                    &ReviewItemIn {
                        household_id: Some(a.family.household_id),
                        profile_id: Some(carmen),
                        kind: kind.into(),
                        payload,
                        ..ReviewItemIn::default()
                    },
                )
                .await?;
                drop(c);
                if pregnant {
                    carmen_pregnancy(&a).await?;
                }
                alex_on_carmen(&a, scopes).await?;
                let shown = range_on_card(&a, item).await?;
                let limits = (&shown["ref_low"], &shown["ref_high"]);
                assert_eq!(limits, (&Value::Null, &Value::Null), "{kind}, {case}: {shown}");
                let mut edits = edit.clone();
                edits["shown_range"] = shown;
                let (s, answer) = accept_edited(&a, item, &edits).await?;
                if s != StatusCode::OK {
                    wrong.push(format!("{kind}, {case}, {edit}: {s} {answer}"));
                    continue;
                }
                let stored = stored_range(&a, item).await?;
                if (stored.0, stored.1, stored.2.as_deref()) != expected {
                    wrong.push(format!("{kind}, {case}, {edit}: stored {stored:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// Issue 636: a copy of a report has a row whose result the original no longer holds, and its card says so. That tells
/// that there was an original, so it shows only while the original opens to the reader. Everybody else gets a card that
/// tells of no other report, on every place, and can still accept the row.
#[tokio::test]
async fn i636_the_card_of_a_copy_tells_of_the_original_only_to_who_may_open_it() -> R {
    use ownhealth_core::demo_pdf::{LabReport, lab_report_pdf};
    ownhealth_ingest_pdf::register();
    let sentence = ownhealth_ingest_pdf::COPY_ROW_UNMATCHED;
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: "05/05/2026",
        report_id: "LN-636-1",
        pages: vec![day_rows(&["Glucosa", "Creatinina"], 0)],
    });
    // the original stays, moves, or moves to a profile that is deleted afterwards
    for left in ["stays", "moves", "moves and is deleted"] {
        let a = app().await?;
        let (original, _) = file_imported_by(&a, "import.pdf", "application/pdf", &pdf).await?;
        let result: Uuid =
            sqlx::query_scalar("select id from observation where document_id = $1 and printed_name = 'Glucosa'")
                .bind(original)
                .fetch_one(&a.rt.pool)
                .await?;
        let mut c = a.conn().await?;
        ownhealth_core::observations::retract_observation(&mut c, result, "Synthetic withdrawal").await?;
        drop(c);
        let copy = [pdf.as_slice(), b"\n%copy"].concat();
        let (doc, _) = file_imported_by(&a, "import.pdf", "application/pdf", &copy).await?;
        let item: Uuid = sqlx::query_scalar("select id from review_item where document_id = $1 and status = 'open'")
            .bind(doc)
            .fetch_one(&a.rt.pool)
            .await?;
        let told = async |scopes: &[&str]| -> anyhow::Result<Vec<String>> {
            let places = amendment_places(&a, scopes, doc, item).await?;
            Ok(places
                .into_iter()
                .filter(|(_, shown)| shown.contains(sentence))
                .map(|(place, _)| place)
                .collect())
        };
        let nobody = Vec::<String>::new();
        let here = told(&SENSITIVE_READER).await?;
        for place in ["list", "list of a document", "item", "export"] {
            assert!(here.contains(&place.to_string()), "{left}: before: {place}: {here:?}");
        }
        assert_eq!(told(&LAB_READER).await?, nobody, "{left}: before");
        if left == "stays" {
            continue;
        }
        move_to_lucia(&a, original).await?;
        // who opens the original on its new profile is still told, but not by an export, which is of one profile
        let both = told(&SENSITIVE_READER).await?;
        for place in ["list", "list of a document", "item"] {
            assert!(
                both.contains(&place.to_string()),
                "{left}: opens both: {place}: {both:?}"
            );
        }
        assert!(
            !both.contains(&"export".to_string()),
            "{left}: the export of one profile: {both:?}"
        );
        if left == "moves" {
            alex_leaves_lucia(&a).await?;
        } else {
            delete_lucia(&a).await?;
        }
        for scopes in [&SENSITIVE_READER[..], &LAB_READER[..]] {
            assert_eq!(told(scopes).await?, nobody, "{left}: {scopes:?}");
            let (status, card) = a.get("alex", &format!("/review/{item}")).await?;
            assert_eq!(status, StatusCode::OK, "{left}: {card}");
            assert_eq!(card["reasons"], json!([]), "{left}: {card}");
            let failed: Vec<&Value> = card["payload"]["checks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|check| check["ok"] == json!(false))
                .collect();
            assert!(failed.is_empty(), "{left}: {card}");
            assert!(!card.to_string().contains("a check failed"), "{left}: {card}");
        }
        let (status, body) = a
            .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
            .await?;
        assert_eq!(status, StatusCode::OK, "{left}: {body}");
    }
    Ok(())
}

/// Deletes Lucia's profile with the files on it.
async fn delete_lucia(a: &App) -> R {
    let mut tx = a.rt.pool.begin().await?;
    ownhealth_auth::household::delete_profile(&mut tx, a.family.profile("lucia")).await?;
    tx.commit().await?;
    Ok(())
}

/// Two reports of Carmen's of one day, by a job. The second one replaces the first. Returns both and the second job.
async fn replaced_report(a: &App) -> anyhow::Result<(Uuid, Uuid, i64)> {
    let day = "05/05/2026";
    let (first, _) = imported_by_a_job(a, "LN-658-1", day, day_rows(&["Glucosa"], 0)).await?;
    sqlx::query("update document set flags = flags - 'sample_hash' where id = $1")
        .bind(first)
        .execute(&a.rt.pool)
        .await?;
    let (second, job) = imported_by_a_job(a, "LN-658-2", day, day_rows(&["Glucosa"], 1)).await?;
    Ok((first, second, job))
}

/// A locked PDF of Carmen's and its unlocked copy, stored as the mailbox import stores them.
async fn unlocked_copy(a: &App) -> anyhow::Result<(Uuid, Uuid)> {
    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let mut stored = Vec::new();
    for name in ["locked", "unlocked"] {
        let bytes = format!("Synthetic {name} PDF");
        let owner = ownhealth_core::blobs::BlobOwner::Profile(carmen);
        let sha = a.rt.blobs.put_bytes(owner, bytes.as_bytes())?;
        let new = NewDocument {
            derived_from: stored.first().copied(),
            ..NewDocument::upload(
                a.family.household_id,
                Some(carmen),
                &sha,
                "application/pdf",
                bytes.len() as i64,
            )
        };
        stored.push(create_document(&mut c, &new).await?.id);
    }
    Ok((stored[0], stored[1]))
}

/// Issue 658: a file that moved to Lucia is still named by one that stayed on Carmen's profile. Lucia's profile can be
/// deleted all the same. The file that stayed loses the link and nothing else.
#[tokio::test]
async fn i658_a_moved_file_goes_with_its_profile_while_another_file_names_it() -> R {
    for column in ["supersedes_document", "near_duplicate_of", "derived_from"] {
        let a = app().await?;
        let (moved, stays) = match column {
            "supersedes_document" => {
                let (first, second, _) = replaced_report(&a).await?;
                (first, second)
            }
            "near_duplicate_of" => {
                let (first, second, _) = two_alike(&a, false, false).await?;
                (first, second)
            }
            _ => unlocked_copy(&a).await?,
        };
        let stored = async || -> anyhow::Result<(Option<Uuid>, Value)> {
            Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "select {column}, to_jsonb(d) - '{column}' from document d where id = $1"
            )))
            .bind(stays)
            .fetch_one(&a.rt.pool)
            .await?)
        };
        move_to_lucia(&a, moved).await?;
        let (named, before) = stored().await?;
        assert_eq!(named, Some(moved), "{column}: the file that stayed names the moved one");
        delete_lucia(&a).await?;
        let gone: bool = sqlx::query_scalar("select not exists (select from document where id = $1)")
            .bind(moved)
            .fetch_one(&a.rt.pool)
            .await?;
        assert!(gone, "{column}");
        let (named, after) = stored().await?;
        assert_eq!(named, None, "{column}");
        assert_eq!(after, before, "{column}: nothing else changes");
    }
    Ok(())
}

/// Issue 658: who could not open the moved file does not learn from the review items or from the counts of an import
/// that it was deleted: they read the same before and after.
#[tokio::test]
async fn i658_a_link_that_was_lost_shows_to_nobody() -> R {
    for replaced in [true, false] {
        let a = app().await?;
        let (moved, stays, item, job) = if replaced {
            let (first, second, job) = replaced_report(&a).await?;
            let item: Uuid =
                sqlx::query_scalar("select id from review_item where document_id = $1 and kind = 'amended_report'")
                    .bind(second)
                    .fetch_one(&a.rt.pool)
                    .await?;
            (first, second, item, Some(job))
        } else {
            let (first, second, item) = two_alike(&a, false, false).await?;
            (first, second, item, None)
        };
        let shown = async || -> anyhow::Result<Vec<(String, String)>> {
            let mut out = Vec::new();
            for scopes in [&LAB_READER[..], &SENSITIVE_READER[..]] {
                out.extend(amendment_places(&a, scopes, stays, item).await?);
                if let Some(job) = job {
                    out.push(("job".into(), job_result(&a, scopes, job).await?.to_string()));
                }
            }
            Ok(out)
        };
        move_to_lucia(&a, moved).await?;
        alex_leaves_lucia(&a).await?;
        let before = shown().await?;
        delete_lucia(&a).await?;
        assert_eq!(shown().await?, before, "replaced {replaced}");
    }
    Ok(())
}

/// Issue 658: a report replaces an earlier one of the same sample, and its only row met a result of another report. The
/// counts tell of that other report alone, so the replaced one changes nothing when it moves or is deleted.
#[tokio::test]
async fn i658_a_replaced_report_that_no_row_met_changes_no_count() -> R {
    let day = "05/05/2026";
    let a = app().await?;
    let (replaced, _) = imported_by_a_job(&a, "LN-658-3", day, day_rows(&["Creatinina"], 0)).await?;
    imported_by_a_job(&a, "LN-658-4", day, day_rows(&["Glucosa"], 0)).await?;
    let (second, job) = imported_by_a_job(&a, "LN-658-3", day, day_rows(&["Glucosa"], 0)).await?;
    let named: Option<Uuid> = sqlx::query_scalar("select supersedes_document from document where id = $1")
        .bind(second)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(named, Some(replaced), "the same sample");
    let before = job_result(&a, &SENSITIVE_READER, job).await?;
    let matched = ["duplicate", "conflict", "collection_time_unknown"];
    assert!(
        matched.iter().any(|reason| before["reasons"][*reason].is_i64()),
        "{before}"
    );
    move_to_lucia(&a, replaced).await?;
    alex_leaves_lucia(&a).await?;
    assert_eq!(job_result(&a, &SENSITIVE_READER, job).await?, before, "moved");
    delete_lucia(&a).await?;
    assert_eq!(job_result(&a, &SENSITIVE_READER, job).await?, before, "deleted");
    Ok(())
}

/// Issue 636: a withdrawn result stays in the history when its file is deleted, without a link to it. Nothing says any
/// more whether that file had moved before, so nobody is told of the match: neither the counts of the import nor
/// a card. It reads the same when the link was lost without a move, and as an import with no earlier report.
#[tokio::test]
async fn i636_a_withdrawn_result_without_its_file_counts_as_closed_for_everyone() -> R {
    let (names, day) = (["Glucosa", "Creatinina"], "05/05/2026");
    let twin = app().await?;
    let (_, job) = imported_by_a_job(&twin, "LN-636-2", day, day_rows(&names, 1)).await?;
    let expected = job_result(&twin, &SENSITIVE_READER, job).await?;

    for moved in [true, false] {
        let case = format!("moved before {moved}");
        let a = app().await?;
        let (earlier, _) = imported_by_a_job(&a, "LN-636-1", day, day_rows(&names, 0)).await?;
        sqlx::query("update document set flags = flags - 'sample_hash' where id = $1")
            .bind(earlier)
            .execute(&a.rt.pool)
            .await?;
        let (doc, job) = imported_by_a_job(&a, "LN-636-2", day, day_rows(&names, 1)).await?;
        let before = job_result(&a, &SENSITIVE_READER, job).await?;
        assert_eq!(before["reasons"]["amended_value"], json!(2), "{case}: {before}");
        let items: Vec<Uuid> =
            sqlx::query_scalar("select id from review_item where document_id = $1 and kind = 'amended_report'")
                .bind(doc)
                .fetch_all(&a.rt.pool)
                .await?;
        assert_eq!(items.len(), 2, "{case}");
        let results: Vec<Uuid> = sqlx::query_scalar("select id from observation where document_id = $1")
            .bind(earlier)
            .fetch_all(&a.rt.pool)
            .await?;
        if moved {
            move_to_lucia(&a, earlier).await?;
            delete_lucia(&a).await?;
        } else {
            // the application deletes no single file: this is what such a delete would leave
            let mut c = a.conn().await?;
            for result in &results {
                ownhealth_core::observations::retract_observation(&mut c, *result, "Synthetic withdrawal").await?;
            }
            drop(c);
            let mut tx = editing_stored(&a).await?;
            for sql in [
                // no trigger runs here, so it says itself what the one on `src` writes
                "update src set document_id = null, document_detached = true, label = null, page_no = null, \
                 bbox = null, import_ref = null, extraction_run_id = null, candidate_row_id = null \
                 where document_id = $1",
                "update observation set document_id = null where document_id = $1",
                "update document set supersedes_document = null where supersedes_document = $1",
                "update document set near_duplicate_of = null where near_duplicate_of = $1",
            ] {
                sqlx::query(sql).bind(earlier).execute(&mut *tx).await?;
            }
            tx.commit().await?;
        }
        let left: Vec<(String, bool)> = sqlx::query_as(
            "select o.status, o.document_id is null and s.document_id is null from observation o \
             join src s on s.id = o.src_id where o.id = any($1)",
        )
        .bind(&results)
        .fetch_all(&a.rt.pool)
        .await?;
        assert_eq!(
            left,
            vec![("retracted".to_string(), true); results.len()],
            "{case}: withdrawn, and without a file"
        );
        assert_eq!(job_result(&a, &SENSITIVE_READER, job).await?, expected, "{case}");
        for scopes in [&LAB_READER[..], &SENSITIVE_READER[..]] {
            for item in &items {
                for (place, shown) in amendment_places(&a, scopes, doc, *item).await? {
                    assert!(!shown.contains("old_printed_value"), "{case}: {place}: {shown}");
                    for told in results.iter().chain([item, &earlier]) {
                        assert!(!shown.contains(&told.to_string()), "{case}: {place}: {shown}");
                    }
                }
            }
            let (_, counted) = a.get("alex", "/review?profile=carmen").await?;
            assert_eq!(counted["open_by_kind"].get("amended_report"), None, "{case}: {counted}");
        }
    }
    Ok(())
}

/// Issue 636: a correction by hand can have no file of its own. While it is on file it is a result of this profile, and
/// a check may name it. Once it is withdrawn it follows the file of the version it replaced. A result that never came
/// from a file is no part of the rule.
#[tokio::test]
async fn i636_a_withdrawn_correction_without_a_file_follows_the_version_it_replaced() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_core::observations::{CommitOptions, commit_observation, retract_observation, supersede_observation};
    use ownhealth_core::provenance::SrcRef;
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    let (earlier, _) = imported_by_a_job(&a, "LN-636-3", "05/05/2026", day_rows(&["Glucosa"], 0)).await?;
    let first: Uuid = sqlx::query_scalar("select id from observation where document_id = $1")
        .bind(earlier)
        .fetch_one(&a.rt.pool)
        .await?;
    let mut c = a.conn().await?;
    let src = SrcRef::New(lane_i::manual_src());
    let correction = lane_i::obs(carmen, "96", json!({}));
    let corrected = supersede_observation(&mut c, first, &correction, &src, "person", "synthetic", None)
        .await?
        .id;
    let by_hand = commit_observation(
        &mut c,
        &lane_i::obs(carmen, "95", json!({"day": "2026-03-01"})),
        &src,
        CommitOptions::new("person"),
    )
    .await?
    .id;
    drop(c);
    let shown = async || -> anyhow::Result<Vec<bool>> {
        alex_on_carmen(&a, &SENSITIVE_READER).await?;
        let mut c = a.conn().await?;
        let alex = Principal::session(a.family.user("alex"), a.family.household_id);
        let perm = effective_permission(&mut c, &alex, carmen).await?;
        let mut out = Vec::new();
        for id in [first, corrected, by_hand] {
            out.push(ownhealth_normalize::observations_readable(&mut c, &perm, &[id]).await?);
        }
        Ok(out)
    };
    assert_eq!(shown().await?, [true, true, true], "on file");
    move_to_lucia(&a, earlier).await?;
    let mut c = a.conn().await?;
    let status: String = sqlx::query_scalar("select status from observation where id = $1")
        .bind(corrected)
        .fetch_one(&mut *c)
        .await?;
    assert_eq!(status, "current", "it has no file, so it stays when the report moves");
    for id in [corrected, by_hand] {
        retract_observation(&mut c, id, "Synthetic withdrawal").await?;
    }
    drop(c);
    assert_eq!(shown().await?, [true, true, true], "withdrawn, opens both");
    let mut tx = editing_stored(&a).await?;
    sqlx::query("update profile_grant set categories = '{read:summary}' where user_id = $1 and profile_id = $2")
        .bind(a.family.user("alex"))
        .bind(a.family.profile("lucia"))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert_eq!(shown().await?, [false, false, true], "withdrawn, the report is closed");
    delete_lucia(&a).await?;
    assert_eq!(shown().await?, [false, false, true], "withdrawn, the report is deleted");
    Ok(())
}

/// Issue 636: each version of a result answers for its own report. The first report's result, replaced by the second
/// report's, stays closed once the first report has moved and is deleted, although the second one is still here. The
/// second report's result does not read as one of the first report when it is the second that is gone.
#[tokio::test]
async fn i636_each_version_of_a_result_follows_its_own_report() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    let day = "05/05/2026";
    for first_leaves in [true, false] {
        let case = format!("the first report leaves {first_leaves}");
        let a = app().await?;
        let (first, _) = imported_by_a_job(&a, "LN-636-4", day, day_rows(&["Glucosa"], 0)).await?;
        sqlx::query("update document set flags = flags - 'sample_hash' where id = $1")
            .bind(first)
            .execute(&a.rt.pool)
            .await?;
        let original: Uuid = sqlx::query_scalar("select id from observation where document_id = $1")
            .bind(first)
            .fetch_one(&a.rt.pool)
            .await?;
        let (second, job) = imported_by_a_job(&a, "LN-636-5", day, day_rows(&["Glucosa"], 1)).await?;
        let item: Uuid =
            sqlx::query_scalar("select id from review_item where document_id = $1 and kind = 'amended_report'")
                .bind(second)
                .fetch_one(&a.rt.pool)
                .await?;
        let mut c = a.conn().await?;
        let accepted = ownhealth_core::review::accept(&mut c, item, a.family.user("alex"), None).await?;
        drop(c);
        let [amended] = accepted[..] else {
            anyhow::bail!("{case}: one result expected, got {accepted:?}");
        };
        let shown = async || -> anyhow::Result<[bool; 2]> {
            alex_on_carmen(&a, &SENSITIVE_READER).await?;
            let mut c = a.conn().await?;
            let alex = Principal::session(a.family.user("alex"), a.family.household_id);
            let perm = effective_permission(&mut c, &alex, a.family.profile("carmen")).await?;
            Ok([
                ownhealth_normalize::observations_readable(&mut c, &perm, &[original]).await?,
                ownhealth_normalize::observations_readable(&mut c, &perm, &[amended]).await?,
            ])
        };
        let card = format!("/review/{item}");
        assert_eq!(shown().await?, [true, true], "{case}: before");
        let counts = job_result(&a, &SENSITIVE_READER, job).await?;
        assert_eq!(counts["reasons"]["amended_value"], json!(1), "{case}: {counts}");
        let (_, before) = a.get("alex", &card).await?;
        assert!(before.to_string().contains("old_printed_value"), "{case}: {before}");

        move_to_lucia(&a, if first_leaves { first } else { second }).await?;
        assert_eq!(shown().await?, [true, true], "{case}: opens both");
        delete_lucia(&a).await?;
        assert_eq!(shown().await?, [!first_leaves, first_leaves], "{case}: deleted");
        if first_leaves {
            let counts = job_result(&a, &SENSITIVE_READER, job).await?;
            assert_eq!(counts["reasons"].get("amended_value"), None, "{case}: {counts}");
            let (_, after) = a.get("alex", &card).await?;
            assert!(!after.to_string().contains("old_printed_value"), "{case}: {after}");
        }
    }
    Ok(())
}

/// Two imports of one report of Carmen's, both queued before either ran.
struct Overlapping {
    /// The report whose values it changes.
    earlier: Option<Uuid>,
    doc: Uuid,
    /// The first one queued. It waits while the other one runs.
    first: i64,
    second: i64,
}

/// Queues an import that reads `doc` whether or not it was read before; the lower `priority` runs first.
async fn queued_import(a: &App, doc: Uuid, priority: i16) -> anyhow::Result<i64> {
    use ownhealth_core::jobs::{EnqueueOptions, enqueue};
    let payload = json!({
        "document_id": doc, "profile_id": a.family.profile("carmen"), "filename": "report", "force": true,
    });
    let mut c = a.conn().await?;
    let options = EnqueueOptions {
        priority,
        ..EnqueueOptions::default()
    };
    let job = enqueue(&mut c, "import.pdf", &payload, options).await?;
    job.ok_or_else(|| anyhow::anyhow!("no job was queued"))
}

/// Runs the next queued import and returns its job.
async fn next_import(a: &App) -> anyhow::Result<i64> {
    let kinds = ["import.pdf".to_string()];
    let job = ownhealth_core::jobs::run_one(&a.rt.job_context(), "core", Some(&kinds))
        .await?
        .ok_or_else(|| anyhow::anyhow!("no import was waiting"))?;
    let state: String = sqlx::query_scalar("select state from job where id = $1")
        .bind(job.id)
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(state, "done");
    Ok(job.id)
}

/// Queues both imports. With `changes` an earlier report holds other values for the same tests.
async fn overlapping_imports(a: &App, changes: bool) -> anyhow::Result<Overlapping> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::demo_pdf::{LabReport, lab_report_pdf};
    ownhealth_ingest_pdf::register();
    let (names, day) = (["Glucosa", "Creatinina"], "05/05/2026");
    let mut earlier = None;
    if changes {
        let (file, _) = imported_by_a_job(a, "LN-1921-1", day, day_rows(&names, 0)).await?;
        sqlx::query("update document set flags = flags - 'sample_hash' where id = $1")
            .bind(file)
            .execute(&a.rt.pool)
            .await?;
        earlier = Some(file);
    }
    let (pdf, _) = lab_report_pdf(&LabReport {
        lab: "LabNorte",
        title: "Informe",
        patient: "ORTEGA, CARMEN",
        birth: "30/01/1955",
        collected: day,
        report_id: "LN-1921-2",
        pages: vec![day_rows(&names, 1)],
    });
    let carmen = a.family.profile("carmen");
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
    tx.commit().await?;
    let first = queued_import(a, doc, 5).await?;
    let second = queued_import(a, doc, 1).await?;
    Ok(Overlapping {
        earlier,
        doc,
        first,
        second,
    })
}

/// The jobs that the runs of `doc` name, in the order they ran.
async fn jobs_of_runs(a: &App, doc: Uuid) -> anyhow::Result<Vec<Option<i64>>> {
    Ok(
        sqlx::query_scalar("select job_id from extraction_run where document_id = $1 order by started_at")
            .bind(doc)
            .fetch_all(&a.rt.pool)
            .await?,
    )
}

/// The database as the release before 1921 left it: no run names its job.
async fn before_run_jobs(a: &App) -> R {
    sqlx::raw_sql(
        "delete from schema_migrations where version = 1921; \
         alter table extraction_run drop column if exists job_id;",
    )
    .execute(&a.rt.pool)
    .await?;
    Ok(())
}

/// Two imports of one report overlap: the second one queued runs first, while the first one waits. Each one's counts
/// leave out only the changed values it wrote itself, whether those show to nobody because the earlier file moved, because
/// it was deleted, or after the date order gave them another day.
#[tokio::test]
async fn an_import_leaves_out_only_its_own_changed_values() -> R {
    let twin = app().await?;
    let rows = day_rows(&["Glucosa", "Creatinina"], 1);
    let (_, job) = imported_by_a_job(&twin, "LN-1921-2", "05/05/2026", rows).await?;
    let expected = job_result(&twin, &SENSITIVE_READER, job).await?;
    assert_eq!(expected["accepted"], json!(2), "{expected}");

    for case in ["moved", "moved, on another day", "deleted"] {
        let a = app().await?;
        let two = overlapping_imports(&a, true).await?;
        assert_eq!(
            [next_import(&a).await?, next_import(&a).await?],
            [two.second, two.first],
            "{case}: the one queued last ran first"
        );
        for job in [two.first, two.second] {
            let stored = stored_result(&a, job).await?;
            assert_eq!(
                (&stored["queued"], &stored["reasons"]["amended_value"]),
                (&json!(2), &json!(2)),
                "{case}: each import wrote its own cards: {stored}"
            );
            assert_eq!(
                job_result(&a, &SENSITIVE_READER, job).await?,
                stored,
                "{case}: opens both"
            );
        }
        if case == "moved, on another day" {
            // as an answer to the date order writes them
            let rows = sqlx::query(
                "update review_item set kind = 'candidate_row', observation_id = null, \
                 payload = payload - '{old_observation_id,old_printed_value,old_document_id}'::text[] \
                   || jsonb_build_object('moved_from_result', payload->'old_observation_id') \
                 where document_id = $1 and kind = 'amended_report'",
            )
            .bind(two.doc)
            .execute(&a.rt.pool)
            .await?;
            assert_eq!(rows.rows_affected(), 4, "{case}");
        }
        let earlier = two.earlier.ok_or_else(|| anyhow::anyhow!("no earlier report"))?;
        move_to_lucia(&a, earlier).await?;
        if case == "deleted" {
            // nobody is told of a result that lost its file, whatever their rights
            delete_lucia(&a).await?;
            sqlx::query("update profile_grant set role = 'owner' where user_id = $1 and profile_id = $2")
                .bind(a.family.user("alex"))
                .bind(a.family.profile("carmen"))
                .execute(&a.rt.pool)
                .await?;
        } else {
            alex_leaves_lucia(&a).await?;
        }
        // `job_result` asks for the job alone and in the list, where the other import is beside it
        for (which, job) in [("first", two.first), ("second", two.second)] {
            assert_eq!(
                job_result(&a, &SENSITIVE_READER, job).await?,
                expected,
                "{case}: the {which} import"
            );
        }
    }
    Ok(())
}

/// Every import writes its job on the run it makes.
#[tokio::test]
async fn an_import_names_its_job_on_its_run() -> R {
    let a = app().await?;
    let two = overlapping_imports(&a, true).await?;
    assert_eq!(next_import(&a).await?, two.second);
    assert_eq!(jobs_of_runs(&a, two.doc).await?, [Some(two.second)]);
    assert_eq!(next_import(&a).await?, two.first);
    assert_eq!(jobs_of_runs(&a, two.doc).await?, [Some(two.second), Some(two.first)]);
    Ok(())
}

/// The jobs `two` as Alex reads them at `uri`, without what differs from one household to the next.
async fn both_shown(a: &App, two: &Overlapping, uri: &str) -> anyhow::Result<Vec<Value>> {
    let (status, body) = a.get("alex", uri).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut shown = Vec::new();
    for (name, job) in [("first", two.first), ("second", two.second)] {
        let found = body["jobs"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|j| j["id"] == json!(job));
        let Some(mut found) = found.cloned() else {
            continue;
        };
        for (field, value) in [
            ("id", json!(job)),
            ("document_id", json!(two.doc)),
            ("profile_id", json!(a.family.profile("carmen"))),
        ] {
            assert_eq!(found[field], value, "{uri}: {found}");
            found[field] = json!(name);
        }
        for time in ["created_at", "finished_at"] {
            assert!(found[time].is_string(), "{uri}: {found}");
            found[time] = json!("a time");
        }
        shown.push(found);
    }
    Ok(shown)
}

/// Two overlapping imports from before 1921, of which nothing says who wrote which card, show no counts. That is so for
/// every reader, also one with all rights, and the whole answer is the same for a report whose changed values show to
/// nobody and for one that changes nothing. Otherwise the missing counts would tell of the hidden cards.
#[tokio::test]
async fn an_import_that_does_not_know_its_cards_shows_no_counts_to_anyone() -> R {
    let mut answers = Vec::new();
    for changes in [true, false] {
        let a = app().await?;
        let two = overlapping_imports(&a, changes).await?;
        next_import(&a).await?;
        next_import(&a).await?;
        sqlx::query("update extraction_run set job_id = null where document_id = $1")
            .bind(two.doc)
            .execute(&a.rt.pool)
            .await?;
        if let Some(earlier) = two.earlier {
            move_to_lucia(&a, earlier).await?;
            alex_leaves_lucia(&a).await?;
        }
        let mut shown = Vec::new();
        for role in ["guardian", "owner"] {
            sqlx::query("update profile_grant set role = $3 where user_id = $1 and profile_id = $2")
                .bind(a.family.user("alex"))
                .bind(a.family.profile("carmen"))
                .bind(role)
                .execute(&a.rt.pool)
                .await?;
            alex_on_carmen(&a, &SENSITIVE_READER).await?;
            for (asked, uri, jobs) in [
                ("the first", format!("/jobs?ids={}", two.first), 1),
                ("the second", format!("/jobs?ids={}", two.second), 1),
                ("both", format!("/jobs?ids={},{}", two.first, two.second), 2),
                ("the list", "/jobs?limit=200".to_string(), 2),
            ] {
                let answer = both_shown(&a, &two, &uri).await?;
                assert_eq!(answer.len(), jobs, "{role}, {asked}");
                for job in &answer {
                    assert_eq!(job["result"], Value::Null, "{role}, {asked}: {job}");
                    assert_eq!(
                        (&job["state"], &job["filename"]),
                        (&json!("done"), &json!("report")),
                        "{role}, {asked}: the rest still shows"
                    );
                }
                shown.push((role, asked, answer));
            }
        }
        answers.push(shown);
    }
    assert_eq!(answers[0], answers[1], "the answer tells of the hidden cards");
    Ok(())
}

/// 1921 gives a run from before to the one job that can have made it: the run started while that job was open, that
/// job has started, and no other import of the same document was open. In every other case the run stays without one.
#[tokio::test]
async fn the_update_gives_a_run_to_the_only_job_that_was_open() -> R {
    use ownhealth_core::arrive::OCR_JOB;
    use ownhealth_core::blobs::BlobOwner;
    const PDF: &str = "import.pdf";
    // (the case, the jobs with the minutes since they were queued and finished and how often they started, the minutes
    // since the run started, who made the run, which job it gets)
    type Case = (
        &'static str,
        &'static [(&'static str, i32, Option<i32>, i32)],
        i32,
        &'static str,
        Option<usize>,
    );
    let cases: [Case; 13] = [
        ("one job", &[(PDF, 60, Some(50), 1)], 55, "rules", Some(0)),
        (
            "two jobs",
            &[(PDF, 60, Some(50), 1), (PDF, 58, Some(40), 1)],
            55,
            "rules",
            None,
        ),
        (
            "another one still waits",
            &[(PDF, 60, Some(50), 1), (PDF, 58, None, 0)],
            55,
            "rules",
            None,
        ),
        (
            "another one was queued later",
            &[(PDF, 60, Some(50), 1), (PDF, 54, None, 0)],
            55,
            "rules",
            Some(0),
        ),
        ("one that has not finished", &[(PDF, 60, None, 1)], 55, "rules", Some(0)),
        ("one that never started", &[(PDF, 60, None, 0)], 55, "rules", None),
        (
            "the text pages of an import that queued its scanned pages",
            &[(PDF, 60, Some(50), 1), (OCR_JOB, 55, Some(40), 1)],
            55,
            "rules",
            Some(0),
        ),
        (
            "the scanned pages of the same import",
            &[(PDF, 60, Some(50), 1), (OCR_JOB, 55, Some(40), 1)],
            45,
            "ocr",
            Some(1),
        ),
        ("after the job", &[(PDF, 60, Some(50), 1)], 45, "rules", None),
        (
            "a scan, while an import waits",
            &[(OCR_JOB, 60, Some(50), 1), (PDF, 58, None, 0)],
            55,
            "ocr",
            None,
        ),
        (
            "a scan, after its import",
            &[(PDF, 60, Some(50), 1), (OCR_JOB, 52, Some(40), 1)],
            45,
            "ocr",
            Some(1),
        ),
        (
            "a job of another kind",
            &[(PDF, 60, Some(50), 1), ("normalize.rederive", 58, Some(40), 1)],
            55,
            "rules",
            Some(0),
        ),
        ("an assistant's reading", &[(PDF, 60, Some(50), 1)], 55, "agent", None),
    ];
    let a = app().await?;
    let carmen = a.family.profile("carmen");
    // one transaction, so that every time below counts from the same instant
    let mut c = a.rt.pool.begin().await?;
    let mut expected = Vec::new();
    for (case, jobs, started, extractor, whose) in cases {
        let sha = a.rt.blobs.put_bytes(BlobOwner::Profile(carmen), case.as_bytes())?;
        let new = NewDocument::upload(
            a.family.household_id,
            Some(carmen),
            &sha,
            "application/pdf",
            case.len() as i64,
        );
        let doc = create_document(&mut c, &new).await?.id;
        let mut ids: Vec<i64> = Vec::new();
        for (kind, queued, finished, attempts) in jobs {
            ids.push(
                sqlx::query_scalar(
                    "insert into job (kind, payload, state, attempts, created_at, finished_at) \
                     values ($1, jsonb_build_object('document_id', $2::text), \
                             case when $4::int is not null then 'done' when $5 > 0 then 'running' \
                                  else 'queued' end, $5, \
                             now() - make_interval(mins => $3), now() - make_interval(mins => $4)) returning id",
                )
                .bind(kind)
                .bind(doc)
                .bind(queued)
                .bind(finished)
                .bind(attempts)
                .fetch_one(&mut *c)
                .await?,
            );
        }
        let run = ownhealth_core::review::create_extraction_run(&mut c, doc, extractor, "1", b"t", None, None).await?;
        sqlx::query("update extraction_run set started_at = now() - make_interval(mins => $2) where id = $1")
            .bind(run)
            .bind(started)
            .execute(&mut *c)
            .await?;
        expected.push((case, run, whose.map(|job| ids[job])));
    }
    c.commit().await?;
    before_run_jobs(&a).await?;
    assert_eq!(
        ownhealth_core::migrate::migrate_embedded(&a.rt.pool).await?,
        [1921],
        "the update runs"
    );
    for (case, run, job) in expected {
        let named: Option<i64> = sqlx::query_scalar("select job_id from extraction_run where id = $1")
            .bind(run)
            .fetch_one(&a.rt.pool)
            .await?;
        assert_eq!(named, job, "{case}");
    }
    Ok(())
}

/// An import waits while the update runs, and another one of the same report has already written its cards. The waiting
/// one names its job on its own run and shows its counts. The run from before keeps its state, and so does its import.
#[tokio::test]
async fn an_import_that_runs_after_the_update_knows_its_cards() -> R {
    let a = app().await?;
    let two = overlapping_imports(&a, true).await?;
    assert_eq!(next_import(&a).await?, two.second);
    before_run_jobs(&a).await?;
    assert_eq!(
        ownhealth_core::migrate::migrate_embedded(&a.rt.pool).await?,
        [1921],
        "the update runs"
    );
    assert_eq!(jobs_of_runs(&a, two.doc).await?, [None], "either job can have made it");
    assert_eq!(next_import(&a).await?, two.first);
    assert_eq!(jobs_of_runs(&a, two.doc).await?, [None, Some(two.first)]);

    let stored = stored_result(&a, two.first).await?;
    assert_eq!(job_result(&a, &SENSITIVE_READER, two.first).await?, stored);
    assert_eq!(job_result(&a, &SENSITIVE_READER, two.second).await?, Value::Null);
    let earlier = two.earlier.ok_or_else(|| anyhow::anyhow!("no earlier report"))?;
    move_to_lucia(&a, earlier).await?;
    alex_leaves_lucia(&a).await?;
    let after = job_result(&a, &SENSITIVE_READER, two.first).await?;
    assert_eq!(
        (&after["accepted"], &after["queued"]),
        (&json!(2), &json!(0)),
        "only its own two cards are left out: {after}"
    );
    assert_eq!(job_result(&a, &SENSITIVE_READER, two.second).await?, Value::Null);
    Ok(())
}

/// The worker of an import dies after it stored everything and before the job ended, so the same job runs again and
/// writes its cards a second time. Its result holds the counts of the last run, so only the cards of that run are left
/// out, also when the update gave both runs their job.
#[tokio::test]
async fn an_import_that_ran_twice_leaves_out_the_cards_of_its_last_run() -> R {
    for updated in [false, true] {
        let a = app().await?;
        let two = overlapping_imports(&a, true).await?;
        // this test needs one import only
        sqlx::query("delete from job where id = $1")
            .bind(two.first)
            .execute(&a.rt.pool)
            .await?;
        assert_eq!(next_import(&a).await?, two.second);
        sqlx::query("update job set state = 'queued', finished_at = null, result = null where id = $1")
            .bind(two.second)
            .execute(&a.rt.pool)
            .await?;
        assert_eq!(next_import(&a).await?, two.second, "the same job again");
        if updated {
            before_run_jobs(&a).await?;
            assert_eq!(
                ownhealth_core::migrate::migrate_embedded(&a.rt.pool).await?,
                [1921],
                "the update runs"
            );
        }
        assert_eq!(
            jobs_of_runs(&a, two.doc).await?,
            [Some(two.second), Some(two.second)],
            "updated: {updated}"
        );
        // one card less from the first run, so that the two runs differ
        let gone = sqlx::query(
            "delete from review_item where id = (select i.id from review_item i \
                 join candidate_row c on c.id = i.candidate_row_id join extraction_run r on r.id = c.extraction_run_id \
                 where r.document_id = $1 and i.kind = 'amended_report' order by r.started_at, i.id limit 1)",
        )
        .bind(two.doc)
        .execute(&a.rt.pool)
        .await?;
        assert_eq!(gone.rows_affected(), 1);
        let cards: i64 = sqlx::query_scalar(
            "select count(*) from review_item where document_id = $1 and kind = 'amended_report' and status = 'open'",
        )
        .bind(two.doc)
        .fetch_one(&a.rt.pool)
        .await?;
        assert_eq!(
            cards, 3,
            "updated: {updated}: one card of the first run, two of the last"
        );
        let stored = stored_result(&a, two.second).await?;
        assert_eq!(stored["queued"], json!(2), "updated: {updated}: {stored}");
        assert_eq!(job_result(&a, &SENSITIVE_READER, two.second).await?, stored);

        let earlier = two.earlier.ok_or_else(|| anyhow::anyhow!("no earlier report"))?;
        move_to_lucia(&a, earlier).await?;
        alex_leaves_lucia(&a).await?;
        let after = job_result(&a, &SENSITIVE_READER, two.second).await?;
        assert_eq!(
            (&after["accepted"], &after["queued"]),
            (&json!(2), &json!(0)),
            "updated: {updated}: a report of two rows: {after}"
        );
    }
    Ok(())
}

/// The one import of `overlapping_imports` that these tests need, run twice as after a worker that died before the job
/// ended. `between` waits in the queue during the second run.
async fn an_import_that_ran_twice(a: &App, between: bool) -> anyhow::Result<Overlapping> {
    let two = overlapping_imports(a, true).await?;
    sqlx::query("delete from job where id = $1")
        .bind(two.first)
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(next_import(a).await?, two.second);
    sqlx::query("update job set state = 'queued', finished_at = null, result = null where id = $1")
        .bind(two.second)
        .execute(&a.rt.pool)
        .await?;
    if between {
        queued_import(a, two.doc, 9).await?;
    }
    assert_eq!(next_import(a).await?, two.second, "the same job again");
    Ok(two)
}

/// An import from before the update ran twice, and another one was queued only during its second run. The update gives
/// the first run its job and leaves the second one without. The counts are those of the second run, so they show to
/// nobody.
#[tokio::test]
async fn an_import_whose_last_run_names_no_job_shows_no_counts() -> R {
    let a = app().await?;
    let two = an_import_that_ran_twice(&a, true).await?;
    before_run_jobs(&a).await?;
    assert_eq!(
        ownhealth_core::migrate::migrate_embedded(&a.rt.pool).await?,
        [1921],
        "the update runs"
    );
    assert_eq!(jobs_of_runs(&a, two.doc).await?, [Some(two.second), None]);
    assert_eq!(job_result(&a, &SENSITIVE_READER, two.second).await?, Value::Null);
    let earlier = two.earlier.ok_or_else(|| anyhow::anyhow!("no earlier report"))?;
    move_to_lucia(&a, earlier).await?;
    alex_leaves_lucia(&a).await?;
    assert_eq!(job_result(&a, &SENSITIVE_READER, two.second).await?, Value::Null);
    Ok(())
}

/// Workers of two versions share the queue during an update. When the older one, which names no job on its run, repeats
/// an import that the newer one began, the counts are those of the run without a job and show to nobody. When the newer
/// one repeats it, its run is known, and the counts leave out the cards of that run.
#[tokio::test]
async fn an_import_repeated_by_an_older_worker_shows_no_counts() -> R {
    for older_ran_last in [true, false] {
        let a = app().await?;
        let two = an_import_that_ran_twice(&a, false).await?;
        // the older worker's run, as it writes it
        let unnamed = sqlx::query(
            "update extraction_run r set job_id = null where r.document_id = $1 \
               and r.started_at = (select case when $2 then max(started_at) else min(started_at) end \
                                   from extraction_run where document_id = $1)",
        )
        .bind(two.doc)
        .bind(older_ran_last)
        .execute(&a.rt.pool)
        .await?;
        assert_eq!(unnamed.rows_affected(), 1);
        let named = Some(two.second);
        let runs = if older_ran_last { [named, None] } else { [None, named] };
        assert_eq!(jobs_of_runs(&a, two.doc).await?, runs);

        let stored = stored_result(&a, two.second).await?;
        let shown = if older_ran_last { Value::Null } else { stored };
        assert_eq!(job_result(&a, &SENSITIVE_READER, two.second).await?, shown);
        let earlier = two.earlier.ok_or_else(|| anyhow::anyhow!("no earlier report"))?;
        move_to_lucia(&a, earlier).await?;
        alex_leaves_lucia(&a).await?;
        let after = job_result(&a, &SENSITIVE_READER, two.second).await?;
        if older_ran_last {
            assert_eq!(after, Value::Null);
        } else {
            assert_eq!(
                (&after["accepted"], &after["queued"]),
                (&json!(2), &json!(0)),
                "a report of two rows: {after}"
            );
        }
    }
    Ok(())
}

/// The one import of `overlapping_imports` that these tests need, claimed by the worker `late`, whose lease has ended.
async fn an_import_past_its_lease(a: &App) -> anyhow::Result<(Overlapping, ownhealth_core::jobs::Job)> {
    let two = overlapping_imports(a, true).await?;
    sqlx::query("delete from job where id = $1")
        .bind(two.first)
        .execute(&a.rt.pool)
        .await?;
    let job = ownhealth_core::jobs::claim(&a.rt.pool, "core", "late", Some(&["import.pdf".to_string()]))
        .await?
        .ok_or_else(|| anyhow::anyhow!("no import was waiting"))?;
    assert_eq!(job.id, two.second);
    sqlx::query("update job set locked_until = now() - interval '1 second' where id = $1")
        .bind(job.id)
        .execute(&a.rt.pool)
        .await?;
    Ok((two, job))
}

/// The import of the worker `late`, from its first step to its commit.
async fn late_import(a: &App, job: &ownhealth_core::jobs::Job) -> anyhow::Result<ownhealth_core::jobs::HandlerResult> {
    let handler =
        ownhealth_core::jobs::handler_for("import.pdf").ok_or_else(|| anyhow::anyhow!("no handler for an import"))?;
    let late = ownhealth_core::jobs::JobContext {
        worker_id: "late".into(),
        ..a.rt.job_context()
    };
    Ok(handler(late, job.clone()).await)
}

/// A worker stops before it stores its import, and another one gets the job and finishes it. The first one then stores
/// nothing: the report keeps the run and the cards of the import whose counts the job shows, so those counts still leave
/// out the changed values that show to nobody.
#[tokio::test]
async fn an_import_whose_job_went_to_another_worker_stores_nothing() -> R {
    let a = app().await?;
    let (two, job) = an_import_past_its_lease(&a).await?;
    assert_eq!(ownhealth_core::jobs::reap_expired(&a.rt.pool).await?, 1);
    sqlx::query("update job set run_after = now() where id = $1")
        .bind(job.id)
        .execute(&a.rt.pool)
        .await?;
    assert_eq!(next_import(&a).await?, job.id, "another worker runs it");
    let earlier = two.earlier.ok_or_else(|| anyhow::anyhow!("no earlier report"))?;
    move_to_lucia(&a, earlier).await?;
    alex_leaves_lucia(&a).await?;
    let stored = async || -> anyhow::Result<(Value, i64, i64)> {
        Ok(sqlx::query_as(
            "select (select result from job where id = $2), \
                    (select count(*) from review_item where document_id = $1), \
                    (select count(*) from candidate_row c join extraction_run r on r.id = c.extraction_run_id \
                     where r.document_id = $1)",
        )
        .bind(two.doc)
        .bind(job.id)
        .fetch_one(&a.rt.pool)
        .await?)
    };
    let before = stored().await?;
    let shown = job_result(&a, &SENSITIVE_READER, job.id).await?;
    assert_eq!(
        (&shown["accepted"], &shown["queued"]),
        (&json!(2), &json!(0)),
        "a report of two rows: {shown}"
    );

    let late = late_import(&a, &job).await?;
    assert_eq!(jobs_of_runs(&a, two.doc).await?, [Some(job.id)], "one run");
    assert_eq!(stored().await?, before);
    assert_eq!(job_result(&a, &SENSITIVE_READER, job.id).await?, shown);
    let error = late.expect_err("the late import was stored");
    assert!(!error.permanent && !error.waits, "{error}");
    assert_eq!(
        ownhealth_core::jobs::fail(&a.rt.pool, &job, &error, "late").await?,
        "lost"
    );
    let ended: (String, i64) = sqlx::query_as(
        "select state, (select count(*) from review_item where kind = 'job_failed') from job where id = $1",
    )
    .bind(job.id)
    .fetch_one(&a.rt.pool)
    .await?;
    assert_eq!(ended, ("done".to_string(), 0));
    Ok(())
}

/// A lease that ended costs an import nothing while nobody else has its job.
#[tokio::test]
async fn an_import_whose_worker_still_holds_the_job_is_stored() -> R {
    let a = app().await?;
    let (two, job) = an_import_past_its_lease(&a).await?;
    let result = late_import(&a, &job).await??;
    assert!(ownhealth_core::jobs::complete(&a.rt.pool, &job, "late", result.as_ref()).await?);
    assert_eq!(jobs_of_runs(&a, two.doc).await?, [Some(job.id)]);
    let shown = job_result(&a, &SENSITIVE_READER, job.id).await?;
    assert_eq!(shown["reasons"]["amended_value"], json!(2), "{shown}");
    Ok(())
}

/// The job on a run is for the counts alone: no review place, no file of a full archive and no source an assistant asks
/// for shows it.
#[tokio::test]
async fn the_job_of_a_run_shows_nowhere() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    use ownhealth_ops::export::{ExportReach, export_profile_for};
    use std::io::{Cursor, Read};
    // no other number in an answer is this one by chance
    const JOB: i64 = 7_391_846_520_173;
    let a = app().await?;
    let day = "05/05/2026";
    let names = ["Glucosa", "Creatinina"];
    let (earlier, _) = imported_by_a_job(&a, "LN-1921-1", day, day_rows(&names, 0)).await?;
    sqlx::query("update document set flags = flags - 'sample_hash' where id = $1")
        .bind(earlier)
        .execute(&a.rt.pool)
        .await?;
    sqlx::raw_sql("alter table job alter column id restart with 7391846520173")
        .execute(&a.rt.pool)
        .await?;
    // the sodium is new, so it is stored and cites its run
    let rows = day_rows(&["Glucosa", "Creatinina", "Sodio"], 1);
    let (doc, job) = imported_by_a_job(&a, "LN-1921-2", day, rows).await?;
    assert_eq!(job, JOB);
    assert_eq!(jobs_of_runs(&a, doc).await?, [Some(JOB)]);
    let item: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind = 'amended_report' order by id limit 1",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    let mut places: Vec<(String, String)> = review_places(&a, &SENSITIVE_READER, doc, item)
        .await?
        .into_iter()
        .map(|(place, shown)| (place, shown.to_string()))
        .collect();

    let src: String = sqlx::query_scalar(
        "select s.id::text from observation o join src s on s.id = o.src_id \
         where o.document_id = $1 and s.extraction_run_id is not null",
    )
    .bind(doc)
    .fetch_one(&a.rt.pool)
    .await?;
    let source = mcp_call(&a, "alex", "carmen", "get_source", json!({"src_id": src})).await?;
    let source = source.to_string();
    assert!(source.contains("parser"), "tells of the run: {source}");
    places.push(("get_source".into(), source));

    let carmen = a.family.profile("carmen");
    let mut c = a.conn().await?;
    let alex = Principal::session(a.family.user("alex"), a.family.household_id);
    let reach = ExportReach::of(&effective_permission(&mut c, &alex, carmen).await?);
    let mut archive = Cursor::new(Vec::new());
    export_profile_for(&mut c, &a.rt.blobs, carmen, &mut archive, "zip", reach).await?;
    drop(c);
    let mut zip = zip::ZipArchive::new(Cursor::new(archive.into_inner()))?;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let name = format!("archive: {}", file.name()?);
        places.push((name, String::from_utf8_lossy(&bytes).into_owned()));
    }
    assert!(
        places
            .iter()
            .any(|(place, shown)| place.ends_with("review_item.ndjson") && shown.contains(&doc.to_string())),
        "the archive holds the cards"
    );
    for (place, shown) in &places {
        assert!(!shown.contains(&JOB.to_string()), "{place}: {shown}");
    }
    // the import itself is listed by its id, so the search above can find the number
    let (_, jobs) = a.get("alex", "/jobs?limit=200").await?;
    assert!(jobs.to_string().contains(&JOB.to_string()), "{jobs}");
    Ok(())
}

/// The card of `item` as Alex reads it now, and its `seen`.
async fn card_seen(a: &App, item: Uuid) -> anyhow::Result<(Value, Value)> {
    let (s, card) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!(s, StatusCode::OK, "{card}");
    let seen = card["seen"].clone();
    assert!(
        seen.as_str().is_some_and(|seen| seen.starts_with("v1:")),
        "no token: {card}"
    );
    Ok((card, seen))
}

/// An accept that says what its caller saw.
async fn accept_seen(a: &App, item: Uuid, seen: &Value) -> anyhow::Result<(StatusCode, Value)> {
    a.post("alex", &format!("/review/{item}/accept"), Some(json!({"seen": seen})))
        .await
}

/// The refusal of an accept whose card shows something else now. It repeats nothing of what was sent.
fn assert_another_card((s, v): (StatusCode, Value)) {
    assert_eq!(
        (s, &v["detail"]["code"]),
        (StatusCode::CONFLICT, &json!("review_item_changed")),
        "{v}"
    );
    assert!(!v.to_string().contains("v1:"), "{v}");
    let told: Vec<&String> = v["detail"]
        .as_object()
        .into_iter()
        .flat_map(|detail| detail.keys())
        .collect();
    assert_eq!(told, ["code", "message"], "{v}");
}

/// [`accept_seen`] while the next version of `old` is being stored: the accept is seen waiting for it before it is
/// committed. Returns the version and the answer.
async fn accept_during(
    a: &App,
    item: Uuid,
    seen: &Value,
    old: Uuid,
    change: Value,
) -> anyhow::Result<(Uuid, (StatusCode, Value))> {
    let mut storing = editing_stored(a).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *storing)
        .await?;
    let version = next_version(&mut storing, old, change).await?;
    let store = async {
        let waits = wait_for_review_lock(&a.rt.pool, pid, None).await;
        storing.commit().await?;
        waits
    };
    let (answer, stored) = tokio::join!(accept_seen(a, item, seen), store);
    stored?;
    Ok((version, answer?))
}

/// A waiting row can be written again under its id. An accept stores it only as its card showed it: a warning or a
/// time of day that came later is refused, with and without an edit, and the card read again is accepted.
#[tokio::test]
async fn an_accept_stores_only_what_its_card_showed() -> R {
    let a = app().await?;
    let (doc, accept) = redated_row(&a).await?;
    let item: Uuid = accept.split('/').nth(2).unwrap_or_default().parse()?;
    let edits = json!({"printed_value": "84", "value_num": "84"});
    let mut seen = card_seen(&a, item).await?.1;
    for change in [
        "reasons = reasons || '{identity_mismatch}'",
        "payload = jsonb_set(payload, '{observation,effective_at}', '\"2025-11-03T09:15:00+00:00\"')",
        "payload = jsonb_set(payload, '{checks}', payload->'checks' || '[{\"name\": \"unit\", \"ok\": false}]')",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update review_item set {change} where id = $1"
        )))
        .bind(item)
        .execute(&a.rt.pool)
        .await?;
        assert_another_card(accept_seen(&a, item, &seen).await?);
        let edited = json!({"kind": "candidate_row", "day": "2025-11-03", "edits": edits, "seen": seen});
        assert_another_card(a.post("alex", &accept, Some(edited)).await?);
        assert_eq!(status_of(&a, item).await?, "open", "{change}");
        assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new(), "{change}");
        let now = card_seen(&a, item).await?.1;
        assert_ne!(now, seen, "{change}");
        seen = now;
    }
    // the token says what the card showed, not what the person typed
    let body = json!({"edits": edits, "seen": seen});
    let (s, v) = a.post("alex", &accept, Some(body)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let stored: Vec<String> = sqlx::query_scalar("select printed_value from observation where document_id = $1")
        .bind(doc)
        .fetch_all(&a.rt.pool)
        .await?;
    assert_eq!(stored, ["84"]);
    // a decided item has none, and the audit holds none
    let (s, card) = a.get("alex", &format!("/review/{item}")).await?;
    assert_eq!((s, card.get("seen")), (StatusCode::OK, None), "{card}");
    let kept: i64 = sqlx::query_scalar("select count(*) from audit_event e where e::text like '%v1:%'")
        .fetch_one(&a.rt.pool)
        .await?;
    assert_eq!(kept, 0);
    Ok(())
}

/// Anything but the token of the card is refused in one way, never with the 422 that repeats what was sent. Only a
/// caller who leaves the field out is not compared.
#[tokio::test]
async fn any_other_value_than_the_token_of_the_card_is_refused() -> R {
    let a = app().await?;
    let (doc, accept) = redated_row(&a).await?;
    let item: Uuid = accept.split('/').nth(2).unwrap_or_default().parse()?;
    let seen = card_seen(&a, item).await?.1;
    let text = seen.as_str().unwrap_or_default();
    for wrong in [
        json!(null),
        json!(""),
        json!(7),
        json!([seen]),
        json!({"seen": seen}),
        json!(text.replacen("v1:", "v0:", 1)),
        json!(text[..text.len() - 1]),
    ] {
        assert_another_card(accept_seen(&a, item, &wrong).await?);
    }
    let (s, v) = a.post("alex", &accept, Some(json!({"kind": 7, "seen": seen}))).await?;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(!v.to_string().contains(text), "{v}");
    assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());

    // an item whose card has none cannot be accepted with one
    let other = resultless_item(&a).await?;
    let (s, card) = a.get("alex", &format!("/review/{other}")).await?;
    assert_eq!((s, card.get("seen")), (StatusCode::OK, None), "{card}");
    assert_another_card(accept_seen(&a, other, &seen).await?);

    let (s, v) = a.post("alex", &accept, Some(json!({}))).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored_days(&a, doc).await?, ["2025-11-03"]);
    Ok(())
}

/// An open item of a kind that holds no result.
async fn resultless_item(a: &App) -> anyhow::Result<Uuid> {
    item(a, "alex", "pending_document", Some(json!({})), json!({})).await
}

/// The token says what the card holds, not how it is shown: the list and the item give the same one, in any language
/// and with any unit preference. Accepting another row of the report leaves it.
#[tokio::test]
async fn the_token_depends_on_no_language_unit_or_other_row() -> R {
    use ownhealth_core::acceptance::Check;
    let a = app().await?;
    let held = || vec![Check::fail("range", "range_parse")];
    let rows = vec![("97", json!({}), held()), ("98", json!({}), held())];
    let (doc, rows) = two_way_document(&a, "alex", None, rows).await?;
    keep_both_readings(&a, doc, "2025-11-03").await?;
    let order = json!({"document_id": doc, "order": "month_first"});
    let (s, v) = a.post("alex", "/review/date-order", Some(order)).await?;
    assert_eq!(s, StatusCode::OK, "{v}");

    let list = http::Request::get(format!("/review?document_id={doc}"))
        .header("cookie", a.cookie("alex").await?)
        .header("accept-language", "es")
        .body(axum::body::Body::empty())?;
    let (s, list) = a.send(list).await?;
    assert_eq!(s, StatusCode::OK, "{list}");
    let mut listed = std::collections::HashMap::new();
    for card in list["items"].as_array().into_iter().flatten() {
        listed.insert(
            card["id"].as_str().unwrap_or_default().to_string(),
            card["seen"].clone(),
        );
    }
    sqlx::query("update profile set unit_pref = 'as_reported' where id = $1")
        .bind(a.family.profile("alex"))
        .execute(&a.rt.pool)
        .await?;
    let [first, second] = [rows[0], rows[1]].map(|row| listed.remove(&row.to_string()).unwrap_or_default());
    assert_ne!(first, second);
    assert_eq!(card_seen(&a, rows[0]).await?.1, first);
    let (s, v) = accept_seen(&a, rows[0], &first).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(card_seen(&a, rows[1]).await?.1, second);
    Ok(())
}

/// An agent can send its proposal again while it waits, which replaces what the item holds.
#[tokio::test]
async fn a_proposal_sent_again_is_not_accepted_from_the_card_of_the_first() -> R {
    ownhealth_mcp::register();
    let a = app().await?;
    let profile = a.family.profile("alex");
    let mut setup = a.rt.pool.begin().await?;
    let (document, _) = lab_document(&mut setup, &a, "alex").await?;
    let mut sent = grounded_proposal(profile, document);
    let proposal = create_item(
        &mut setup,
        &ReviewItemIn {
            kind: "agent_proposal".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(profile),
            document_id: Some(document),
            payload: sent.clone(),
            ..ReviewItemIn::default()
        },
    )
    .await?;
    setup.commit().await?;
    let seen = card_seen(&a, proposal).await?.1;
    sent["rows"][0]["observation"] = json!(lane_i::obs(profile, "98", json!({"document_id": document})));
    sqlx::query("update review_item set payload = $2 where id = $1")
        .bind(proposal)
        .bind(sent)
        .execute(&a.rt.pool)
        .await?;
    assert_another_card(accept_seen(&a, proposal, &seen).await?);
    assert_eq!(status_of(&a, proposal).await?, "open");
    assert_eq!(count(&a, "observation", profile).await?, 0);
    let now = card_seen(&a, proposal).await?.1;
    assert_ne!(now, seen);
    let body = json!({"edits": {"rows": [0]}, "seen": now});
    let (s, v) = a
        .post("alex", &format!("/review/{proposal}/accept"), Some(body))
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(status_of(&a, proposal).await?, "accepted");
    let stored: Vec<(Uuid, String)> = sqlx::query_as("select id, printed_value from observation where profile_id = $1")
        .bind(profile)
        .fetch_all(&a.rt.pool)
        .await?;
    let accepted: Vec<Uuid> = serde_json::from_value(v["result_ids"].clone())?;
    assert_eq!(accepted.len(), 1, "{v}");
    assert_eq!(stored, [(accepted[0], "98".to_string())]);
    Ok(())
}

/// A check about a result that this reader may not read is not on their card. When it goes, their token stays and
/// their accept is not refused, so nothing tells them of it. The token is in the review answers only.
#[tokio::test]
async fn a_change_that_the_reader_may_not_see_leaves_the_token() -> R {
    let (a, doc, item, hidden) = glucose_amendment(Some(("99", "current"))).await?;
    let hidden = hidden.ok_or_else(|| anyhow::anyhow!("no sensitive result"))?;
    alex_on_carmen(&a, &SENSITIVE_READER).await?;
    let told = card_seen(&a, item).await?.1;
    for (place, shown) in review_places(&a, &LAB_READER, doc, item).await? {
        let holds = ["list", "list of a document", "item"].contains(&place.as_str());
        assert_eq!(shown.to_string().contains("\"seen\":\"v1:"), holds, "{place}");
    }
    let seen = card_seen(&a, item).await?.1;
    assert_ne!(seen, told);
    let done = sqlx::query(
        "update review_item set payload = jsonb_set(payload, '{stored_matches}', \
           (select coalesce(jsonb_agg(c), '[]') from jsonb_array_elements(payload->'stored_matches') c \
            where c::text not like '%' || $2 || '%')) \
         where id = $1 and (payload->'stored_matches')::text like '%' || $2 || '%'",
    )
    .bind(item)
    .bind(hidden.to_string())
    .execute(&a.rt.pool)
    .await?;
    assert_eq!(done.rows_affected(), 1);
    assert_eq!(card_seen(&a, item).await?.1, seen);
    alex_on_carmen(&a, &SENSITIVE_READER).await?;
    assert_ne!(
        card_seen(&a, item).await?.1,
        told,
        "the control: who may read it sees the change"
    );
    alex_on_carmen(&a, &LAB_READER).await?;
    let (s, v) = accept_seen(&a, item, &seen).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    Ok(())
}

/// The accept makes the card again under its locks. An answer that adds a warning holds the report: the accept waits
/// for it, and then sees the warning.
#[tokio::test]
async fn an_accept_during_an_answer_sees_the_warning_it_adds() -> R {
    let a = app().await?;
    let (doc, accept) = redated_row(&a).await?;
    let item: Uuid = accept.split('/').nth(2).unwrap_or_default().parse()?;
    let seen = card_seen(&a, item).await?.1;
    let mut answer = a.rt.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *answer)
        .await?;
    ownhealth_core::review_locks::lock_document_for_change(&mut answer, doc, None).await?;
    sqlx::query("update review_item set reasons = reasons || '{identity_mismatch}' where id = $1")
        .bind(item)
        .execute(&mut *answer)
        .await?;
    let save = async {
        let waits = wait_for_review_lock(&a.rt.pool, pid, None).await;
        answer.commit().await?;
        waits
    };
    let body = json!({"kind": "candidate_row", "day": "2025-11-03", "seen": seen});
    let (accepted, saved) = tokio::join!(a.post("alex", &accept, Some(body)), save);
    saved?;
    assert_another_card(accepted?);
    assert_eq!(status_of(&a, item).await?, "open");
    assert_eq!(stored_days(&a, doc).await?, Vec::<String>::new());
    Ok(())
}

/// #651: a correction of the earlier result while the accept waits for it refuses the accept. The card read again
/// shows the corrected version, and its token replaces that one. The second round corrects a correction: the accept
/// must wait for the version the card showed, not for the one the item names.
#[tokio::test]
async fn an_accept_replaces_the_version_of_the_earlier_result_that_its_card_showed() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let mut newest = old;
    for range in ["60 - 99", "61 - 99"] {
        let seen = card_seen(&a, item).await?.1;
        let change = json!({"printed_ref_range": range});
        let (version, answer) = accept_during(&a, item, &seen, newest, change).await?;
        assert_another_card(answer);
        assert_eq!(status_of(&a, item).await?, "open", "{range}");
        assert_eq!(successor(&a, version).await?, None, "{range}");
        let (card, now) = card_seen(&a, item).await?;
        assert_eq!(
            card["payload"]["old_fields"]["printed_ref_range"],
            json!(range),
            "{card}"
        );
        assert_ne!(now, seen, "{range}");
        newest = version;
    }
    // a caller who does not say what they saw could drop the correction
    let (s, v) = a
        .post("alex", &format!("/review/{item}/accept"), Some(json!({})))
        .await?;
    assert_eq!(
        (s, &v["detail"]["code"]),
        (
            StatusCode::CONFLICT,
            &json!(ownhealth_ingest_pdf::EARLIER_RESULT_CHANGED)
        ),
        "{v}"
    );
    let seen = card_seen(&a, item).await?.1;
    let (s, v) = accept_seen(&a, item, &seen).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        Some(v["result_ids"][0].clone()),
        successor(&a, newest).await?.map(|id| json!(id))
    );
    assert_eq!(stored_as(&a, newest).await?.0, "superseded");
    Ok(())
}

/// #651: a version that reads the same is stored while the accept waits. The card is still true, so the accept goes
/// on, and it replaces that version, not the one it waited for.
#[tokio::test]
async fn a_version_that_reads_the_same_refuses_no_accept() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let seen = card_seen(&a, item).await?.1;
    let (version, (s, v)) = accept_during(&a, item, &seen, old, json!({"derivation_version": "later"})).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        Some(v["result_ids"][0].clone()),
        successor(&a, version).await?.map(|id| json!(id))
    );
    assert_eq!(stored_as(&a, version).await?.0, "superseded");
    Ok(())
}

/// A version that is stored while an accept waits for the one before it is the one the accept holds then. The accept
/// gives up the one it waited for.
#[tokio::test]
async fn the_version_stored_during_the_wait_is_the_one_held() -> R {
    let (a, _, old) = amendment_for(&LAB_READER).await?;
    let mut storing = editing_stored(&a).await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *storing)
        .await?;
    let version = next_version(&mut storing, old, json!({"derivation_version": "later"})).await?;
    let mut accept = a.rt.pool.begin().await?;
    let store = async {
        let waits = wait_for_review_lock(&a.rt.pool, pid, None).await;
        storing.commit().await?;
        waits
    };
    let hold = ownhealth_core::review_locks::hold_newest_version(&mut accept, old);
    let (held, stored) = tokio::join!(hold, store);
    stored?;
    assert_eq!(held?, version);
    let free: Vec<Uuid> = sqlx::query_scalar("select id from observation where id = any($1) for update skip locked")
        .bind([old, version])
        .fetch_all(&a.rt.pool)
        .await?;
    assert_eq!(free, [old]);
    Ok(())
}

/// The other way round: the accept holds the earlier result first and a correction by hand waits for it. Neither
/// waits for the other, and the correction finds its result replaced.
#[tokio::test]
async fn a_correction_during_an_accept_waits_and_both_finish() -> R {
    use ownhealth_core::review::{self, OnCard};
    use ownhealth_core::review_locks::{Decision, hold_newest_version, lock_review_item};
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let mut accept = a.rt.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *accept)
        .await?;
    let waiting = review::get_item(&mut accept, item).await?.expect("the item");
    lock_review_item(&mut accept, waiting, Decision::Accept(None)).await?;
    let version = hold_newest_version(&mut accept, old).await?;
    assert_eq!(version, old);
    let body = json!({"name": "Glucosa", "value": "89", "unit": "mg/dL", "date": "2026-05-05", "corrects": old,
                      "reason": "typo"});
    let store = async {
        wait_for_review_lock(&a.rt.pool, pid, None).await?;
        let card = OnCard {
            seen_version: Some(version),
            ..OnCard::default()
        };
        let ids = review::accept_on_card(&mut accept, item, a.family.user("alex"), None, card).await?;
        accept.commit().await?;
        Ok::<_, anyhow::Error>(ids)
    };
    let correct = a.post("alex", "/profiles/carmen/manual-observations", Some(body));
    let (corrected, stored) = tokio::join!(correct, store);
    let stored = stored?;
    let (s, v) = corrected?;
    assert_eq!(
        (s, &v["detail"]["code"]),
        (StatusCode::CONFLICT, &json!("conflict")),
        "{v}"
    );
    assert_eq!(stored.len(), 1);
    assert_eq!(successor(&a, old).await?, stored.first().copied());
    Ok(())
}

/// Range, time, test, unit code, flag and coded value of the earlier result are on the card, so a version that
/// differs in one of them only is another card.
#[tokio::test]
async fn each_field_of_the_earlier_result_is_on_the_card_and_in_the_token() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let mut seen = card_seen(&a, item).await?.1;
    let mut newest = old;
    let time = json!({"effective_at": "2026-05-05T09:30:00+00:00", "effective_precision": "exact",
        "effective_date": "2026-05-05", "effective_offset_minutes": 0});
    for (field, change) in [
        ("ref_low", json!({"ref_low": 61.5})),
        ("ref_high", json!({"ref_high": 98.5})),
        ("printed_ref_range", json!({"printed_ref_range": "61,5 - 98,5"})),
        ("printed_flag", json!({"printed_flag": "H"})),
        ("effective_at", time),
        ("printed_name", json!({"printed_name": "Glucosa basal"})),
        ("loinc", json!({"loinc": "1558-6"})),
        ("specimen", json!({"specimen": "plasma"})),
        ("method", json!({"method": "hexokinase"})),
        ("value_code", json!({"value_code": "260385009"})),
    ] {
        let before = card_seen(&a, item).await?.0;
        let mut tx = editing_stored(&a).await?;
        newest = next_version(&mut tx, newest, change).await?;
        tx.commit().await?;
        let (card, now) = card_seen(&a, item).await?;
        assert_ne!(now, seen, "{field}");
        let of = |card: &Value| card["payload"]["old_fields"][field].clone();
        assert_ne!(of(&card), of(&before), "{field}: {card}");
        assert_another_card(accept_seen(&a, item, &seen).await?);
        seen = now;
    }
    assert_eq!(successor(&a, newest).await?, None);
    Ok(())
}

/// A withdrawn earlier result is never replaced, whichever version was withdrawn and whatever the caller saw.
#[tokio::test]
async fn a_withdrawn_earlier_result_is_replaced_with_no_token() -> R {
    for corrected in [false, true] {
        let (a, item, old) = amendment_for(&LAB_READER).await?;
        let mut tx = editing_stored(&a).await?;
        let mut last = old;
        if corrected {
            last = next_version(&mut tx, old, json!({"printed_value": "91", "value_num": 91})).await?;
        }
        sqlx::query("update observation set status = 'retracted', superseded_at = now() where id = $1")
            .bind(last)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let (card, seen) = card_seen(&a, item).await?;
        // the page would offer that day for a new value without one (#648)
        assert_eq!(card["payload"]["old_effective_date"], Value::Null, "{card}");
        for body in [json!({}), json!({"seen": seen})] {
            let (s, v) = a.post("alex", &format!("/review/{item}/accept"), Some(body)).await?;
            assert_eq!(
                (s, &v["detail"]["code"]),
                (StatusCode::CONFLICT, &json!("conflict")),
                "corrected {corrected}: {v}"
            );
            let told = v["detail"]["message"].as_str().unwrap_or_default();
            assert!(told.contains("was withdrawn"), "corrected {corrected}: {v}");
        }
        assert_eq!(status_of(&a, item).await?, "open", "corrected {corrected}");
        assert_eq!(successor(&a, last).await?, None, "corrected {corrected}");
    }
    Ok(())
}

/// The newest version can be one that this reader may not read, also when it was stored while their accept waited.
/// The answer is then the one for an item that does not exist, and says nothing of a change.
#[tokio::test]
async fn a_version_the_reader_may_not_read_answers_as_no_item() -> R {
    let label = json!({"sensitivity": ["mental_health"]});
    for during in [true, false] {
        let (a, item, old) = amendment_for(&LAB_READER).await?;
        let seen = card_seen(&a, item).await?.1;
        let (version, (s, v)) = if during {
            accept_during(&a, item, &seen, old, label.clone()).await?
        } else {
            let mut tx = editing_stored(&a).await?;
            let version = next_version(&mut tx, old, label.clone()).await?;
            tx.commit().await?;
            (version, accept_seen(&a, item, &seen).await?)
        };
        let unknown = accept_seen(&a, Uuid::new_v4(), &seen).await?;
        assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{}", unknown.1);
        assert_eq!((s, v), unknown, "during the accept: {during}");
        // no card, so no day of that result either
        let (s, card) = a.get("alex", &format!("/review/{item}")).await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "{card}");
        assert_eq!(status_of(&a, item).await?, "open");
        assert_eq!(successor(&a, version).await?, None);
    }
    Ok(())
}

/// #618: a label that came after the card is no part of the token, as a reader may not be allowed to know of one. The
/// accept goes on, and the new version keeps the label.
#[tokio::test]
async fn a_label_added_after_the_card_refuses_nothing_and_is_kept() -> R {
    for during in [true, false] {
        let (a, item, old) = amendment_for(&SENSITIVE_READER).await?;
        let label = json!({"sensitivity": ["mental_health"]});
        let seen = card_seen(&a, item).await?.1;
        let (s, v) = if during {
            accept_during(&a, item, &seen, old, label).await?.1
        } else {
            let mut tx = editing_stored(&a).await?;
            next_version(&mut tx, old, label).await?;
            tx.commit().await?;
            assert_eq!(card_seen(&a, item).await?.1, seen);
            accept_seen(&a, item, &seen).await?
        };
        assert_eq!(s, StatusCode::OK, "during the accept: {during}: {v}");
        let stored: Uuid = serde_json::from_value(v["result_ids"][0].clone())?;
        assert_eq!(
            stored_as(&a, stored).await?.2,
            ["mental_health"],
            "during the accept: {during}"
        );
    }
    Ok(())
}

/// #651: a derivation that changes only a range which the caller may not see refuses no accept without a token, as the
/// refusal would tell of the change. Who sees the range is refused, and so is everyone when a range they see changed.
#[tokio::test]
async fn a_hidden_change_of_the_earlier_result_refuses_no_accept() -> R {
    let hidden = json!({"source": "received", "lang": "es", "pregnancy_range_sent": true});
    for (scopes, basis, accepted) in [
        (&LAB_READER[..], Some(&hidden), true),
        (&SENSITIVE_READER[..], Some(&hidden), false),
        (&LAB_READER[..], None, false),
        (&SENSITIVE_READER[..], None, false),
    ] {
        let (a, item, old) = amendment_for(scopes).await?;
        let mut tx = editing_stored(&a).await?;
        sqlx::query(
            "update observation set ref_low = 63, ref_high = 95, printed_ref_range = '63 - 95', \
               ref_basis = coalesce($2, ref_basis) where id = $1",
        )
        .bind(old)
        .bind(basis)
        .execute(&mut *tx)
        .await?;
        let change = json!({"ref_low": 64, "printed_ref_range": "64 - 95"});
        let version = next_version(&mut tx, old, change).await?;
        tx.commit().await?;
        let answer = accept_amendment(&a, item).await?;
        if accepted {
            assert_amended(&a, version, answer).await?;
        } else {
            assert_result_changed(&a, item, version, answer).await?;
        }
    }
    Ok(())
}

/// The earlier result shows on the card as it does everywhere else: without the range that a band for pregnancy
/// decides, for a reader who may not read that. A change of that range leaves their token.
#[tokio::test]
async fn the_card_hides_the_range_of_the_earlier_result_that_a_pregnancy_decides() -> R {
    let (a, item, old) = amendment_for(&LAB_READER).await?;
    let set = async |low: i32| -> R {
        let mut tx = editing_stored(&a).await?;
        sqlx::query(
            "update observation set ref_low = $2::int, ref_high = 95, printed_ref_range = $2::int::text || ' - 95', \
             ref_basis = '{\"source\": \"received\", \"lang\": \"es\", \"pregnancy_range_sent\": true}' where id = $1",
        )
        .bind(old)
        .bind(low)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    };
    let range = |card: &Value| {
        let fields = &card["payload"]["old_fields"];
        json!([fields["ref_low"], fields["ref_high"], fields["printed_ref_range"]])
    };
    set(63).await?;
    let (card, seen) = card_seen(&a, item).await?;
    assert_eq!(range(&card), json!([null, null, null]), "{card}");
    alex_on_carmen(&a, &SENSITIVE_READER).await?;
    let (card, told) = card_seen(&a, item).await?;
    assert_eq!(range(&card), json!(["63", "95", "63 - 95"]), "{card}");
    set(64).await?;
    assert_ne!(card_seen(&a, item).await?.1, told);
    alex_on_carmen(&a, &LAB_READER).await?;
    assert_eq!(card_seen(&a, item).await?.1, seen);
    Ok(())
}

/// #651: a derivation changes only the range of the result that an update names. Who may not see that range is not
/// refused, with and without the token of their card, as the refusal would tell of the change. Who sees it is refused
/// in both cases: the card does not show the earlier result, so the token does not speak for it.
#[tokio::test]
async fn i651_a_hidden_change_refuses_no_update_and_a_token_hides_no_change() -> R {
    let hidden = json!({"source": "received", "lang": "es", "pregnancy_range_sent": true});
    for (scopes, with_token, accepted) in [
        (&LAB_READER[..], false, true),
        (&LAB_READER[..], true, true),
        (&SENSITIVE_READER[..], false, false),
        (&SENSITIVE_READER[..], true, false),
    ] {
        let (a, item, old) = update_for(scopes).await?;
        let mut tx = editing_stored(&a).await?;
        sqlx::query(
            "update observation set ref_low = 63, ref_high = 95, printed_ref_range = '63 - 95', ref_basis = $2 \
             where id = $1",
        )
        .bind(old)
        .bind(&hidden)
        .execute(&mut *tx)
        .await?;
        let change = json!({"ref_low": 64, "printed_ref_range": "64 - 95"});
        let version = next_version(&mut tx, old, change).await?;
        tx.commit().await?;
        let body = if with_token {
            json!({"seen": card_seen(&a, item).await?.1})
        } else {
            json!({})
        };
        let answer = a.post("alex", &format!("/review/{item}/accept"), Some(body)).await?;
        if accepted {
            assert_updated(&a, version, &[], answer).await?;
        } else {
            assert_not_updated(&a, item, version, answer).await?;
        }
    }
    Ok(())
}

/// #651: the page sends the token of every card. The one of an update does not cover the result it names, so it never
/// lets the update replace a correction, whether the card was read before the correction or after it.
#[tokio::test]
async fn i651_a_token_never_lets_an_update_replace_a_corrected_result() -> R {
    for read_after in [false, true] {
        let (a, item, old) = update_for(&LAB_READER).await?;
        let mut seen = card_seen(&a, item).await?.1;
        let mut tx = editing_stored(&a).await?;
        let version = next_version(&mut tx, old, json!({"printed_value": "91", "value_num": 91})).await?;
        tx.commit().await?;
        if read_after {
            seen = card_seen(&a, item).await?.1;
        }
        let answer = accept_seen(&a, item, &seen).await?;
        assert_not_updated(&a, item, version, answer).await?;
    }
    Ok(())
}
