//! What the page of a review decision says of itself (`routes/review_page.rs`).

mod lane_i;

use http::StatusCode;
use lane_i::{App, R, app, lab_document};
use ownhealth_core::review::{self, CandidateIn, ReviewItemIn, create_item};
use serde_json::{Value, json};
use uuid::Uuid;

/// A report on `who`'s profile with one row that waits per `(value, observation fields)`. `unclear`: its printed dates
/// read in two orders and each row waits for them, as an import leaves them. Returns the document and the rows.
async fn report(a: &App, who: &str, unclear: bool, rows: &[(&str, Value)]) -> anyhow::Result<(Uuid, Vec<Uuid>)> {
    use ownhealth_core::acceptance::Check;
    let mut tx = a.rt.pool.begin().await?;
    let (doc, boxes) = lab_document(&mut tx, a, who).await?;
    let mut checks = vec![Check::pass("loinc")];
    if unclear {
        checks.push(Check::fail("dates", "date_invalid"));
        let order = json!({"printed": {"birth": null, "collected": "11/03/2025 08:15", "reported": null},
            "short_year": false, "read_as": "day_first", "unclear": true, "chosen": null});
        sqlx::query("update document set flags = flags || $2 where id = $1")
            .bind(doc)
            .bind(json!({"date_order": order}))
            .execute(&mut *tx)
            .await?;
    }
    let run = review::create_extraction_run(&mut tx, doc, "rules:test", "1", b"x", None, None).await?;
    let mut ids = Vec::new();
    for (value, fields) in rows {
        let mut fields = fields.clone();
        if unclear {
            fields["day"] = json!("2025-03-11");
        }
        let routed = review::submit_candidate(
            &mut tx,
            run,
            &CandidateIn {
                page_no: 1,
                bbox: boxes[0],
                cells: json!({}),
                row_conf: 0.5,
                observation: lane_i::obs(a.family.profile(who), value, fields),
                effective_precision: ownhealth_core::observations::EffectivePrecision::Unspecified,
                checks: checks.clone(),
            },
            "rules_text",
            "matched",
            0.95,
            false,
        )
        .await?;
        ids.push(
            routed
                .review_item_id
                .ok_or_else(|| anyhow::anyhow!("the row waits for a person"))?,
        );
    }
    tx.commit().await?;
    Ok((doc, ids))
}

/// A row of another test than the LDL that [`lane_i::obs`] holds.
fn of_test(group: &str) -> Value {
    json!({"alias_group": group, "printed_name": group, "loinc": null})
}

/// What a decision can change: the items, the results, the documents, and what the audit has of decisions.
async fn stored(a: &App) -> anyhow::Result<Value> {
    Ok(sqlx::query_scalar(
        "select jsonb_build_object( \
           'items', (select jsonb_agg(to_jsonb(r) order by r.id) from review_item r), \
           'results', (select count(*) from observation), \
           'documents', (select jsonb_agg(to_jsonb(d) order by d.id) from document d), \
           'audit', (select count(*) from audit_event where tool = 'review'))",
    )
    .fetch_one(&a.rt.pool)
    .await?)
}

fn code(answer: &Value) -> &str {
    answer["detail"]["code"].as_str().unwrap_or_default()
}

/// `body` from a page that shows the account `shown`.
fn from_page(body: &Value, shown: &Value) -> Value {
    let mut body = body.clone();
    body["as"] = shown.clone();
    body
}

/// Every decision on `who`'s review items. Of the two proposals, the second is approved on connections of its own. The
/// last row is rejected already, so that it can be reopened. Alex sends them.
async fn decisions(a: &App, who: &str) -> anyhow::Result<Vec<(String, Value)>> {
    let rows = [
        ("97", of_test("ldl_c")),
        ("98", of_test("hdl_c")),
        ("99", of_test("urea")),
    ];
    let (doc, ids) = report(a, who, true, &rows).await?;
    review::reject(&mut *a.conn().await?, ids[2], a.family.user("alex"), "misread").await?;
    let change = json!({"draft": {"record_kind": "document", "op": "add", "target": null, "reason": null, "fields": {}},
        "category": "read:labs", "sensitive": false, "manage": false, "checks": [], "previous_fields": {}});
    let proposal = async |ref_table: &str| -> anyhow::Result<Uuid> {
        let item = ReviewItemIn {
            kind: review::MCP_CHANGE_KIND.into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(a.family.profile(who)),
            payload: change.clone(),
            ref_table: Some(ref_table.into()),
            ref_id: Some(Uuid::new_v4()),
            ..ReviewItemIn::default()
        };
        Ok(create_item(&mut *a.conn().await?, &item).await?)
    };
    let (change, upload) = (proposal("synthetic").await?, proposal("import_transfer").await?);
    let on = |id: Uuid, action: &str| format!("/review/{id}/{action}");
    Ok(vec![
        (
            on(ids[0], "accept"),
            json!({"edits": {"effective_at": "2025-03-11T08:15:00+01:00"}}),
        ),
        (on(change, "accept"), json!({})),
        (on(upload, "accept"), json!({})),
        (on(ids[1], "reject"), json!({"reason": "misread"})),
        (on(ids[1], "dismiss"), json!({"reason": "read"})),
        (on(ids[1], "dismiss"), json!({})),
        (on(ids[2], "reopen"), json!({})),
        ("/review/bulk-accept".into(), json!({"document_id": doc})),
        (
            "/review/bulk-accept".into(),
            json!({"document_id": doc, "collected_on": "2025-03-11"}),
        ),
        (
            "/review/date-order".into(),
            json!({"document_id": doc, "order": "month_first"}),
        ),
    ])
}

/// The cookie can be of another account than the one the page shows, after a sign-in in another tab. No decision of
/// that page is stored in the other name, and a page that lost its account is refused the same way.
#[tokio::test]
async fn a_decision_from_the_page_of_another_account_stores_nothing() -> R {
    let a = app().await?;
    let decisions = decisions(&a, "alex").await?;
    let before = stored(&a).await?;
    let other = a.family.user("carmen");
    for (uri, body) in &decisions {
        for shown in [json!(other), Value::Null, json!(""), json!("alex"), json!(7), json!([])] {
            let (s, v) = a.post("alex", uri, Some(from_page(body, &shown))).await?;
            assert_eq!(
                (s, code(&v)),
                (StatusCode::CONFLICT, "another_account"),
                "{uri} {shown}: {v}"
            );
            assert!(!v.to_string().contains(&other.to_string()), "{v}");
        }
        assert_eq!(stored(&a).await?, before, "{uri}");
    }
    Ok(())
}

/// A decision that names the account it comes from is stored, and one that names none, as before.
#[tokio::test]
async fn a_decision_of_the_same_account_or_without_one_is_stored() -> R {
    for named in [true, false] {
        let a = app().await?;
        let alex = json!(a.family.user("alex"));
        let send = async |uri: String, body: Value| {
            let body = if named { from_page(&body, &alex) } else { body };
            a.post("alex", &uri, Some(body)).await
        };
        let rows = [
            ("97", of_test("ldl_c")),
            ("98", of_test("hdl_c")),
            ("99", of_test("glucose")),
        ];
        let (_, ids) = report(&a, "alex", false, &rows).await?;
        for (id, action, body, status) in [
            (ids[0], "accept", json!({}), "accepted"),
            (ids[1], "reject", json!({"reason": "misread"}), "rejected"),
            (ids[1], "reopen", json!({}), "open"),
            // the next report is the same file: a row left open would go with its bulk accept
            (ids[1], "reject", json!({"reason": "misread"}), "rejected"),
            (ids[2], "dismiss", json!({"reason": "read"}), "dismissed"),
        ] {
            let (s, v) = send(format!("/review/{id}/{action}"), body).await?;
            assert_eq!((s, &v["status"]), (StatusCode::OK, &json!(status)), "{v}");
        }
        // a dismissal needs no reason: the body only names the account
        let more = [("60", of_test("urea")), ("61", of_test("ferritin"))];
        let (bulk, ids) = report(&a, "alex", false, &more).await?;
        let body = named.then(|| json!({"as": alex}));
        let (s, v) = a.post("alex", &format!("/review/{}/dismiss", ids[0]), body).await?;
        assert_eq!((s, &v["status"]), (StatusCode::OK, &json!("dismissed")), "{v}");
        let (s, v) = send("/review/bulk-accept".into(), json!({"document_id": bulk})).await?;
        assert_eq!((s, v), (StatusCode::OK, json!({"accepted": [ids[1]]})));
        let (dated, _) = report(&a, "alex", true, &rows[..1]).await?;
        let (s, v) = send(
            "/review/date-order".into(),
            json!({"document_id": dated, "order": "month_first"}),
        )
        .await?;
        assert_eq!((s, &v["changed"]), (StatusCode::OK, &json!(true)), "{v}");
    }
    Ok(())
}

/// The account is compared after the caller's rights: an item they may not see answers as a missing one.
#[tokio::test]
async fn the_page_of_another_account_learns_of_no_hidden_item() -> R {
    let a = app().await?;
    let hidden = json!({"sensitivity": ["sexual_health"]});
    let (_, ids) = report(&a, "carmen", false, &[("97", hidden)]).await?;
    sqlx::query(
        "update profile_grant set categories = '{read:summary,read:labs}' where user_id = $1 and profile_id = $2",
    )
    .bind(a.family.user("alex"))
    .bind(a.family.profile("carmen"))
    .execute(&a.rt.pool)
    .await?;
    for action in ["accept", "reject", "reopen", "dismiss"] {
        let body = json!({"reason": "x", "as": a.family.user("carmen")});
        let mut answers = Vec::new();
        for id in [ids[0], Uuid::new_v4()] {
            answers.push(
                a.post("alex", &format!("/review/{id}/{action}"), Some(body.clone()))
                    .await?,
            );
        }
        assert_eq!(answers[0].0, StatusCode::NOT_FOUND, "{action}: {}", answers[0].1);
        assert_eq!(answers[0], answers[1], "{action}");
    }
    Ok(())
}

/// Who lacks a right gets one answer, whether the page names another account or none: the account is compared after
/// every check of the caller's rights, those of the document too.
#[tokio::test]
async fn a_missing_right_answers_the_same_with_and_without_an_account() -> R {
    let a = app().await?;
    let decisions = decisions(&a, "carmen").await?;
    // a lab row of a letter: its report needs read:records, the row itself does not
    sqlx::query("update document set doc_type = 'discharge' where profile_id = $1")
        .bind(a.family.profile("carmen"))
        .execute(&a.rt.pool)
        .await?;
    let before = stored(&a).await?;
    let reads_the_report = |uri: &str| uri == decisions[0].0 || !uri.contains(|c: char| c.is_ascii_digit());
    let all: &[&str] = &["read:summary", "read:labs", "read:records"];
    for (role, categories, only_with_report) in [
        ("viewer", all, false),
        ("caregiver", &all[..1], false),
        ("caregiver", &all[..2], true),
    ] {
        sqlx::query("update profile_grant set role = $3, categories = $4 where user_id = $1 and profile_id = $2")
            .bind(a.family.user("alex"))
            .bind(a.family.profile("carmen"))
            .bind(role)
            .bind(categories)
            .execute(&a.rt.pool)
            .await?;
        for (uri, body) in &decisions {
            if only_with_report && !reads_the_report(uri) {
                continue;
            }
            let named = from_page(body, &json!(a.family.user("carmen")));
            let named = a.post("alex", uri, Some(named)).await?;
            // a reopen, and a dismissal that gives no reason, has no body; an accept always has one
            let body = Some(body.clone()).filter(|body| uri.ends_with("/accept") || *body != json!({}));
            let none = a.post("alex", uri, body).await?;
            assert!(
                [StatusCode::FORBIDDEN, StatusCode::NOT_FOUND].contains(&none.0),
                "{role} {categories:?} {uri}: {none:?}"
            );
            assert_eq!(named, none, "{role} {categories:?} {uri}");
        }
    }
    assert_eq!(stored(&a).await?, before);
    Ok(())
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

async fn status_of(a: &App, id: Uuid) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar("select status from review_item where id = $1")
        .bind(id)
        .fetch_one(&a.rt.pool)
        .await?)
}

/// The accept of a row that the page takes as the only one for its test and time.
async fn accept_alone(a: &App, id: Uuid) -> anyhow::Result<(StatusCode, Value)> {
    a.post("alex", &format!("/review/{id}/accept"), Some(json!({"alone": true})))
        .await
}

fn assert_not_alone((s, v): (StatusCode, Value), other: Uuid) {
    assert_eq!((s, code(&v)), (StatusCode::CONFLICT, "row_not_alone"), "{v}");
    assert!(!v.to_string().contains(&other.to_string()), "names the other row: {v}");
}

/// A group accept takes a row only while no other open row of its report is for the same test and time.
#[tokio::test]
async fn a_row_beside_another_of_its_test_and_time_is_not_taken_alone() -> R {
    let a = app().await?;
    let (_, ids) = report(&a, "alex", false, &[("97", json!({})), ("98", json!({}))]).await?;
    let before = stored(&a).await?;
    assert_not_alone(accept_alone(&a, ids[0]).await?, ids[1]);
    assert_eq!(stored(&a).await?, before);
    // who does not ask for it accepts the row as before, and the other one is then alone
    let body = json!({"alone": false});
    let (s, v) = a
        .post("alex", &format!("/review/{}/accept", ids[0]), Some(body))
        .await?;
    assert_eq!((s, &v["status"]), (StatusCode::OK, &json!("accepted")), "{v}");
    let (_, v) = accept_alone(&a, ids[1]).await?;
    assert_ne!(code(&v), "row_not_alone", "{v}");
    Ok(())
}

/// Another test, another time and a row that somebody decided are no second row.
#[tokio::test]
async fn a_row_beside_others_of_another_test_or_time_is_taken_alone() -> R {
    let a = app().await?;
    let rows = [
        ("97", json!({})),
        ("98", of_test("hdl_c")),
        ("99", json!({"effective_at": "2026-09-14T09:00:00+00:00"})),
        ("96", json!({})),
    ];
    let (_, ids) = report(&a, "alex", false, &rows).await?;
    let (s, v) = a
        .post(
            "alex",
            &format!("/review/{}/reject", ids[3]),
            Some(json!({"reason": "misread"})),
        )
        .await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = accept_alone(&a, ids[0]).await?;
    assert_eq!((s, &v["status"]), (StatusCode::OK, &json!("accepted")), "{v}");
    Ok(())
}

/// A row that Alex may not see: one of a category he does not read, or a changed value of a sensitive result.
#[derive(Clone, Copy, Debug)]
enum Hidden {
    Category,
    SensitiveResult,
}

/// Carmen's row, and beside it a hidden one of the same test and time.
async fn beside_a_hidden_row(a: &App, hidden: Option<Hidden>) -> anyhow::Result<(Uuid, Option<Uuid>)> {
    let carmen = a.family.profile("carmen");
    let mut rows = vec![("97", json!({}))];
    if let Some(Hidden::Category) = hidden {
        rows.push(("98", json!({"category": "exam"})));
    }
    let (doc, ids) = report(a, "carmen", false, &rows).await?;
    let mut other = ids.get(1).copied();
    if let Some(Hidden::SensitiveResult) = hidden {
        // on another day, so that it is no stored result beside the row that is accepted
        let day = json!({"day": "2026-08-01"});
        let earlier = lane_i::item(a, "carmen", "candidate_row", None, day).await?;
        let mut tx = a.rt.pool.begin().await?;
        let old = review::accept(&mut tx, earlier, a.family.user("alex"), None).await?[0];
        sqlx::query("set local session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query("update observation set sensitivity = '{sexual_health}' where id = $1")
            .bind(old)
            .execute(&mut *tx)
            .await?;
        let item = ReviewItemIn {
            kind: "amended_report".into(),
            household_id: Some(a.family.household_id),
            profile_id: Some(carmen),
            document_id: Some(doc),
            payload: json!({"observation": lane_i::obs(carmen, "98", json!({})), "old_observation_id": old}),
            reasons: vec!["amended_value".into()],
            ..ReviewItemIn::default()
        };
        other = Some(create_item(&mut tx, &item).await?);
        tx.commit().await?;
    }
    Ok((ids[0], other))
}

/// A hidden row changes nothing: the answer, the status and what is stored are the same as without it. It is not
/// waited for, not decided and named nowhere. Who may see it is refused.
#[tokio::test]
async fn a_hidden_row_neither_refuses_nor_slows_the_accept_of_a_row_alone() -> R {
    let accepted = async |hidden: Option<Hidden>| -> anyhow::Result<Value> {
        let a = app().await?;
        let (row, other) = beside_a_hidden_row(&a, hidden).await?;
        alex_on_carmen(&a, &["read:summary", "read:labs", "read:records"]).await?;
        // somebody else holds the hidden row: an accept that locked it too would not end
        let mut holder = a.rt.pool.begin().await?;
        sqlx::query("select id from review_item where id = $1 for update")
            .bind(other)
            .execute(&mut *holder)
            .await?;
        let wait = std::time::Duration::from_secs(20);
        let (s, mut v) = tokio::time::timeout(wait, accept_alone(&a, row)).await??;
        holder.rollback().await?;
        assert_eq!(s, StatusCode::OK, "{hidden:?}: {v}");
        if let Some(other) = other {
            assert_eq!(status_of(&a, other).await?, "open", "{hidden:?}");
            assert!(!v.to_string().contains(&other.to_string()), "{v}");
            let named = a
                .count(&format!(
                    "select count(*) from audit_event e where to_jsonb(e)::text like '%{other}%'"
                ))
                .await?;
            assert_eq!(named, 0, "{hidden:?}: the audit names the hidden row");
        }
        let results: Value = sqlx::query_scalar(
            "select jsonb_agg(jsonb_build_array(o.printed_name, o.printed_value, o.status, o.effective_at, \
               o.sensitivity, o.supersedes is null)) from observation o where o.id = any($1)",
        )
        .bind(serde_json::from_value::<Vec<Uuid>>(v["result_ids"].clone())?)
        .fetch_one(&a.rt.pool)
        .await?;
        assert_eq!(v["id"], json!(row));
        v["id"] = Value::Null;
        v["result_ids"] = json!(v["result_ids"].as_array().map(Vec::len));
        Ok(json!([v, results]))
    };
    let without = accepted(None).await?;
    for hidden in [Hidden::Category, Hidden::SensitiveResult] {
        assert_eq!(accepted(Some(hidden)).await?, without, "{hidden:?}");
        // the control: the same rows for a caller who may see both
        let a = app().await?;
        let (row, other) = beside_a_hidden_row(&a, Some(hidden)).await?;
        let all = [
            "read:summary",
            "read:labs",
            "read:records",
            "read:vitals",
            "read:sensitive",
        ];
        alex_on_carmen(&a, &all).await?;
        assert_not_alone(accept_alone(&a, row).await?, other.unwrap_or_default());
        assert_eq!(status_of(&a, row).await?, "open", "{hidden:?}");
    }
    Ok(())
}

/// Wait until a backend of this test's database is blocked by the transaction of `blocker`.
async fn wait_behind(pool: &sqlx::PgPool, blocker: i32) -> R {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity where datname = current_database() \
             and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(blocker)
        .fetch_one(pool)
        .await?;
        if waiting {
            return Ok(());
        }
        anyhow::ensure!(tokio::time::Instant::now() < deadline, "nothing waits behind {blocker}");
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

/// The other rows are read under the locks of the accept: a row that was reopened while the accept waited for them, and
/// before the read, refuses it.
#[tokio::test]
async fn a_row_reopened_before_the_check_refuses_the_accept() -> R {
    let a = app().await?;
    let (_, ids) = report(&a, "alex", false, &[("97", json!({})), ("98", json!({}))]).await?;
    let reject = format!("/review/{}/reject", ids[1]);
    let (s, v) = a.post("alex", &reject, Some(json!({"reason": "misread"}))).await?;
    assert_eq!(s, StatusCode::OK, "{v}");
    let mut holder = a.rt.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid() from review_item where id = $1 for update")
        .bind(ids[0])
        .fetch_one(&mut *holder)
        .await?;
    let reopen = async {
        wait_behind(&a.rt.pool, pid).await?;
        let reopened = a.post("alex", &format!("/review/{}/reopen", ids[1]), None).await;
        holder.rollback().await?;
        reopened
    };
    let (accepted, reopened) = tokio::join!(accept_alone(&a, ids[0]), reopen);
    let (s, v) = reopened?;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_not_alone(accepted?, ids[1]);
    for id in ids {
        assert_eq!(status_of(&a, id).await?, "open");
    }
    Ok(())
}
