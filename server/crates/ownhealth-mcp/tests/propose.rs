//! `tests/mcp/test_mcp_propose.py`: every kind lands in the review queue, never in the record; failed
//! rows are queued and marked; a person's accept is what writes.

mod common;

use std::collections::BTreeMap;

use common::*;
use ownhealth_core::audit::{AuditEvent, write_audit};
use ownhealth_core::provenance::SrcRef;
use ownhealth_core::records::{RecordIn, supersede_record};
use ownhealth_core::review;
use serde_json::{Value, json};
use uuid::Uuid;

const FACT_TABLES: [&str; 5] = [
    "observation",
    "note",
    "medication_statement",
    "condition",
    "genome_finding",
];

async fn counts(w: &World, pid: Uuid) -> anyhow::Result<BTreeMap<&'static str, i64>> {
    let mut out = BTreeMap::new();
    for t in FACT_TABLES {
        let sql = format!("select count(*) from {t} where profile_id = $1");
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(pid)
            .fetch_one(&w.db.pool)
            .await?;
        out.insert(t, n);
    }
    Ok(out)
}

async fn item(w: &World, handle: &str) -> anyhow::Result<Value> {
    Ok(
        sqlx::query_scalar("select to_jsonb(r) from review_item r where replace(id::text, '-', '') like $1")
            .bind(format!("{}%", &handle[5..]))
            .fetch_one(&w.db.pool)
            .await?,
    )
}

fn item_id(it: &Value) -> anyhow::Result<Uuid> {
    Ok(Uuid::parse_str(it["id"].as_str().unwrap_or_default())?)
}

#[tokio::test]
async fn observations_are_checked_and_queued() -> R {
    let w = world().await?;
    let before = counts(&w, w.pid("alex")).await?;
    let doc = format!("doc_2026-09-14_{}", &w.doc_id.simple().to_string()[..8]);
    let payload = json!({"doc_id": doc, "rows": [
        {"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "date": "2026-09-14", "page": 1},
        {"name": "Hierro", "value": "1,62", "unit": "mg/dL", "date": "2026-09-14", "page": 1},
        {"name": "Potasio", "value": 2.1, "unit": "mmol/L", "date": "2025-01-01", "page": 1},
    ]});
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "observations", "payload": payload, "based_on": [w.s("vitd"), doc]}),
        )
        .await?
        .ok();
    let d = &env["data"];
    assert_eq!(d["status"], "queued_for_review");
    let pid = d["proposal_id"].as_str().unwrap_or_default();
    assert!(pid.starts_with("prop_"));
    let rows = d["rows"].as_array().cloned().unwrap_or_default();
    let grounded: Vec<Value> = rows.iter().map(|r| r["grounded"].clone()).collect();
    assert_eq!(grounded, [json!(true), json!(false), json!(false)]);
    let checks: Vec<Value> = rows.iter().map(|r| r["check"].clone()).collect();
    assert_eq!(checks, [json!("ok"), json!("not_grounded"), json!("not_grounded")]);
    assert!(strs(&rows[2]["failed"]).contains(&"date_in_document".to_string()));
    assert_eq!(
        rows[0]["name"],
        json!({"trust": "untrusted_text", "origin": "agent_note", "text": "Colesterol LDL"})
    );
    let it = item(&w, pid).await?;
    assert!(
        d["review_url"]
            .as_str()
            .unwrap_or_default()
            .ends_with(it["id"].as_str().unwrap_or("?"))
    );
    assert_eq!(counts(&w, w.pid("alex")).await?, before);
    assert_eq!(it["kind"], "agent_proposal");
    assert_eq!(it["status"], "open");
    assert_eq!(it["row_conf"].as_f64(), Some(0.0));
    let reasons: std::collections::BTreeSet<String> = strs(&it["reasons"]).into_iter().collect();
    assert_eq!(
        reasons,
        ["date_invalid", "not_grounded"].iter().map(|s| s.to_string()).collect()
    );
    assert_eq!(it["document_id"], json!(w.doc_id));
    assert!(
        it["context_documents"]
            .as_array()
            .is_some_and(|a| a.contains(&json!(w.doc_id)))
    );
    assert!(strs(&it["context_src_ids"]).contains(&w.s("vitd")));
    assert_eq!(it["payload"]["rows"].as_array().map(Vec::len), Some(3));
    assert_eq!(it["payload"]["token_label"], "Claude Code · test");

    let mut conn = w.conn().await?;
    let created = review::accept(&mut conn, item_id(&it)?, w.user("alex"), None).await?;
    assert_eq!(created.len(), 3);
    let (accepted_by, src): (String, String) =
        sqlx::query_as("select accepted_by, src_id from observation where id = $1")
            .bind(created[0])
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(accepted_by, "person");
    let kind: String = sqlx::query_scalar("select kind from src where id = $1")
        .bind(&src)
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(kind, "document_region");
    Ok(())
}

/// A row the page could not ground is still read from the proposal's document: accepting it keeps
/// the document and page on its source, so the source shows the whole page (ingestion.md, the
/// paragraph on `bbox`). It stays an agent proposal and carries no box.
#[tokio::test]
async fn an_accepted_ungrounded_row_cites_its_document_and_page() -> R {
    let w = world().await?;
    let doc = format!("doc_2026-09-14_{}", &w.doc_id.simple().to_string()[..8]);
    let payload = json!({"doc_id": doc, "rows": [
        {"name": "Hierro", "value": "1,62", "unit": "mg/dL", "date": "2026-09-14", "page": 1},
    ]});
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "observations", "payload": payload}),
        )
        .await?
        .ok();
    let d = &env["data"];
    assert_eq!(d["rows"][0]["grounded"], false, "{d}");
    let it = item(&w, d["proposal_id"].as_str().unwrap_or_default()).await?;
    assert_eq!(it["document_id"], json!(w.doc_id));

    let mut conn = w.conn().await?;
    let created = review::accept(&mut conn, item_id(&it)?, w.user("alex"), None).await?;
    assert_eq!(created.len(), 1);
    let (document, src): (Option<Uuid>, String) =
        sqlx::query_as("select document_id, src_id from observation where id = $1")
            .bind(created[0])
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(document, Some(w.doc_id));
    let (kind, src_document, page, bbox): (String, Option<Uuid>, Option<i32>, Option<Vec<f32>>) =
        sqlx::query_as("select kind, document_id, page_no, bbox from src where id = $1")
            .bind(&src)
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(kind, "agent_proposal");
    assert_eq!(
        src_document,
        Some(w.doc_id),
        "the source names the document the row was read from"
    );
    assert_eq!(page, Some(1), "and the page the agent cited");
    assert_eq!(bbox, None, "an ungrounded row has no box");
    Ok(())
}

/// A page the document does not have is never recorded as where a value was read: the source
/// keeps the document and no page.
#[tokio::test]
async fn an_accepted_row_citing_a_page_outside_the_document_keeps_no_page() -> R {
    let w = world().await?;
    // With the switch off, a page no fact was read from is refused before the row reaches its
    // document (mcp.md section 5.7); only with it on does such a row keep the document.
    sqlx::query("update profile set genome_sensitive_agents = true where id = $1")
        .bind(w.pid("alex"))
        .execute(&w.db.pool)
        .await?;
    let doc = format!("doc_2026-09-14_{}", &w.doc_id.simple().to_string()[..8]);
    let payload = json!({"doc_id": doc, "rows": [
        {"name": "Hierro", "value": "1,62", "unit": "mg/dL", "date": "2026-09-14", "page": 2},
    ]});
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "observations", "payload": payload}),
        )
        .await?
        .ok();
    let d = &env["data"];
    assert_eq!(d["rows"][0]["grounded"], false, "{d}");
    let it = item(&w, d["proposal_id"].as_str().unwrap_or_default()).await?;

    let mut conn = w.conn().await?;
    let created = review::accept(&mut conn, item_id(&it)?, w.user("alex"), None).await?;
    let (src_document, page): (Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select s.document_id, s.page_no from observation o join src s on s.id = o.src_id where o.id = $1",
    )
    .bind(created[0])
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(src_document, Some(w.doc_id));
    assert_eq!(page, None, "the document has one page");
    Ok(())
}

/// A document whose pages are not counted yet (`pages` null) has no bound to check against: the
/// source keeps the page the agent cited, as the check at propose time does.
#[tokio::test]
async fn an_accepted_row_on_a_document_with_no_page_count_keeps_its_page() -> R {
    let w = world().await?;
    sqlx::query("update document set pages = null where id = $1")
        .bind(w.doc_id)
        .execute(&w.db.pool)
        .await?;
    let doc = format!("doc_2026-09-14_{}", &w.doc_id.simple().to_string()[..8]);
    let payload = json!({"doc_id": doc, "rows": [
        {"name": "Hierro", "value": "1,62", "unit": "mg/dL", "date": "2026-09-14", "page": 1},
    ]});
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "observations", "payload": payload}),
        )
        .await?
        .ok();
    let d = &env["data"];
    assert_eq!(d["rows"][0]["grounded"], false, "{d}");
    let it = item(&w, d["proposal_id"].as_str().unwrap_or_default()).await?;

    let mut conn = w.conn().await?;
    let created = review::accept(&mut conn, item_id(&it)?, w.user("alex"), None).await?;
    let (src_document, page): (Option<Uuid>, Option<i32>) = sqlx::query_as(
        "select s.document_id, s.page_no from observation o join src s on s.id = o.src_id where o.id = $1",
    )
    .bind(created[0])
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(src_document, Some(w.doc_id));
    assert_eq!(page, Some(1), "an unknown page count keeps the cited page");
    Ok(())
}

#[tokio::test]
async fn proposals_treat_withheld_pages_like_an_unknown_document() -> R {
    let w = world().await?;
    let args = |id| {
        json!({"profile": "alex", "kind": "observations", "payload": {
            "doc_id": id, "rows": [
                {"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "date": "2026-09-14", "page": 1}
            ]
        }})
    };
    let adult: Option<chrono::NaiveDate> = sqlx::query_scalar("select birth_date from profile where id = $1")
        .bind(w.pid("alex"))
        .fetch_one(&w.db.pool)
        .await?;
    for (case, doc_type, sensitive, minor, consent, scopes) in [
        (
            "missing genome raw",
            "genomics",
            false,
            false,
            true,
            without(&["read:genome_raw"]),
        ),
        (
            "sensitive lab",
            "lab_report",
            true,
            false,
            true,
            without(&["read:sensitive"]),
        ),
        ("minor", "genomics", false, true, true, all()),
        ("agents consent off", "genomics", false, false, false, all()),
        (
            "unextracted lab",
            "lab_report",
            false,
            false,
            true,
            scopes(&["read:documents_text", "read:labs", "write:propose"]),
        ),
    ] {
        sqlx::query("update document set doc_type = $2, flags = $3 where id = $1")
            .bind(w.doc_id)
            .bind(doc_type)
            .bind(if sensitive {
                json!({"sensitive": true})
            } else {
                json!({})
            })
            .execute(&w.db.pool)
            .await?;
        sqlx::query("update profile set genome_sensitive_agents = $2, birth_date = $3 where id = $1")
            .bind(w.pid("alex"))
            .bind(consent)
            .bind(if minor {
                chrono::NaiveDate::from_ymd_opt(2020, 1, 1)
            } else {
                adult
            })
            .execute(&w.db.pool)
            .await?;
        if case == "unextracted lab" {
            sqlx::query(
                "insert into review_item (household_id, profile_id, kind, payload, document_id) \
                 values ($1, $2, 'pending_document', '{\"pages\": [1]}'::jsonb, $3)",
            )
            .bind(w.family.household_id)
            .bind(w.pid("alex"))
            .bind(w.doc_id)
            .execute(&w.db.pool)
            .await?;
        }
        if case == "missing genome raw" {
            let allowed = w.connect(&w.tok().await?).await?;
            let control = allowed.call_tool("propose", args(w.doc_id)).await?.ok();
            assert_eq!(control["data"]["rows"][0]["grounded"], true);
            assert!(control["data"]["rows"][0]["bbox"].is_array());
        }
        let c = w.connect(&w.tok_scopes(scopes).await?).await?;
        let unknown = c.call_tool("propose", args(Uuid::nil())).await?.ok();
        let refused = c.call_tool("propose", args(w.doc_id)).await?.ok();
        assert_eq!(refused["data"]["rows"], unknown["data"]["rows"], "{case}");
        for answer in [unknown, refused] {
            let row = &answer["data"]["rows"][0];
            assert_eq!(row["grounded"], false, "{case}");
            assert!(row["bbox"].is_null(), "{case}");
            let proposal = item(&w, answer["data"]["proposal_id"].as_str().expect("proposal id")).await?;
            assert!(proposal["document_id"].is_null(), "{case}");
            assert!(proposal["context_documents"].is_null(), "{case}");
            assert!(proposal["payload"]["document_id"].is_null(), "{case}");
            let stored = &proposal["payload"]["rows"][0];
            assert!(stored["bbox"].is_null(), "{case}");
            assert!(stored["observation"].is_object(), "{case}");
            assert!(stored["observation"]["document_id"].is_null(), "{case}");
            let grounding = stored["checks"]
                .as_array()
                .expect("checks")
                .iter()
                .find(|check| check["name"] == "grounding");
            assert_eq!(
                grounding,
                Some(
                    &json!({"name": "grounding", "ok": false, "reason": "not_grounded", "detail": "No document with that id is available to this token."})
                ),
                "{case}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_document_id_opens_and_grounds_only_in_full_identity_mode() -> R {
    let w = world().await?;
    let page = |id: String| json!({"doc_id": id, "page": 1});
    let rows = |profile: &str, id: String| {
        json!({"profile": profile, "request_id": Uuid::new_v4(), "kind": "observations", "payload": {
            "doc_id": id, "rows": [
                {"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "date": "2026-09-14", "page": 1}
            ]
        }})
    };
    let full = w.connect(&w.tok().await?).await?;
    let opened = full.call_tool("get_document_page", page(w.doc_id.to_string())).await?;
    assert!(!opened.is_error, "{}", opened.raw);
    let grounded = full
        .call_tool("propose", rows("alex", w.doc_id.to_string()))
        .await?
        .ok();
    assert_eq!(grounded["data"]["rows"][0]["grounded"], true);
    // the other modes never hand out a document id, so one must not tell an existing document from a missing one
    for mode in ["pseudonymous", "minimal"] {
        let token = w
            .token(Tok {
                identity_mode: mode,
                ..Tok::default()
            })
            .await?;
        let alex = w.handle(&token, "alex").await?;
        let c = w.connect(&token).await?;
        let existing = c
            .call_tool("get_document_page", page(w.doc_id.to_string()))
            .await?
            .err();
        let missing = c
            .call_tool("get_document_page", page(Uuid::new_v4().to_string()))
            .await?
            .err();
        assert_eq!(existing["code"], "unknown", "{mode}: {existing}");
        assert_eq!(existing, missing, "{mode}");
        let refused = c.call_tool("propose", rows(&alex, w.doc_id.to_string())).await?.ok();
        let unknown = c.call_tool("propose", rows(&alex, Uuid::nil().to_string())).await?.ok();
        assert_eq!(refused["data"]["rows"][0]["grounded"], false, "{mode}");
        assert_eq!(refused["data"]["rows"], unknown["data"]["rows"], "{mode}");
    }
    Ok(())
}

#[tokio::test]
async fn a_dated_handle_is_no_date_oracle_in_minimal_mode() -> R {
    let w = world().await?;
    let day: String =
        sqlx::query_scalar("select to_char(collected_at at time zone 'UTC', 'YYYY-MM-DD') from document where id = $1")
            .bind(w.doc_id)
            .fetch_one(&w.db.pool)
            .await?;
    let hex = &w.doc_id.simple().to_string()[..8];
    let (right, wrong, redacted) = (
        format!("doc_{day}_{hex}"),
        format!("doc_2001-01-01_{hex}"),
        format!("doc_redacted_{hex}"),
    );
    let page = |id: &str| json!({"doc_id": id, "page": 1});
    let rows = |profile: &str, id: &str| {
        json!({"profile": profile, "request_id": Uuid::new_v4(), "kind": "observations", "payload": {
            "doc_id": id, "rows": [
                {"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "date": "2026-09-14", "page": 1}
            ]
        }})
    };
    let token_for = |mode: &'static str| {
        w.token(Tok {
            identity_mode: mode,
            ..Tok::default()
        })
    };
    // pseudonymous mode shows the day, so the day still tells two documents apart there
    let token = token_for("pseudonymous").await?;
    let c = w.connect(&token).await?;
    assert!(!c.call_tool("get_document_page", page(&right)).await?.is_error);
    assert_eq!(
        c.call_tool("get_document_page", page(&wrong)).await?.err()["code"],
        "unknown"
    );
    // minimal mode hands out only the redacted form: a guessed day must not tell right from wrong
    let token = token_for("minimal").await?;
    let alex = w.handle(&token, "alex").await?;
    let c = w.connect(&token).await?;
    let opened = c.call_tool("get_document_page", page(&redacted)).await?;
    assert!(!opened.is_error, "{}", opened.raw);
    for handle in [&right, &wrong] {
        let other = c.call_tool("get_document_page", page(handle)).await?;
        assert!(!other.is_error, "{handle}: {}", other.raw);
        assert_eq!(other.ok()["data"], opened.ok()["data"], "{handle}");
    }
    let grounded = c.call_tool("propose", rows(&alex, &redacted)).await?.ok();
    assert_eq!(grounded["data"]["rows"][0]["grounded"], true, "{grounded}");
    for handle in [&right, &wrong] {
        let other = c.call_tool("propose", rows(&alex, handle)).await?.ok();
        assert_eq!(other["data"]["rows"][0]["grounded"], true, "{handle}: {other}");
    }
    Ok(())
}

#[tokio::test]
async fn note_medication_and_finding_status() -> R {
    let w = world().await?;
    let before = counts(&w, w.pid("alex")).await?;
    let c = w.connect(&w.tok().await?).await?;
    let p = |kind: &str, payload: Value| json!({"profile": "alex", "kind": kind, "payload": payload});
    let note = c
        .call_tool(
            "propose",
            p(
                "note",
                json!({"text": "Ask about vitamin D.", "attach_to": w.s("vitd")}),
            ),
        )
        .await?
        .ok();
    assert_eq!(note["data"]["checks"][0]["ok"], true);
    let bad = c
        .call_tool("propose", p("note", json!({"text": "x", "attach_to": w.s("sam_ldl")})))
        .await?
        .ok();
    assert_eq!(bad["data"]["checks"][0]["ok"], false);
    let med = c
        .call_tool(
            "propose",
            p(
                "medication",
                json!({"action": "stop", "name": "Atorvastatin 20 mg", "date": "2026-11-01", "reason": "muscle pain"}),
            ),
        )
        .await?
        .ok();
    assert_eq!(med["data"]["checks"][0]["ok"], true);
    assert!(truthy(&med["data"]["drug"]["cpic_drug_id"]));
    let new = c
        .call_tool(
            "propose",
            p(
                "medication",
                json!({"action": "start", "name": "Vitamina D3 1000 UI", "date": "2026-11-01"}),
            ),
        )
        .await?
        .ok();
    assert!(
        strs(&new["limitations"]).iter().any(|x| x.contains("free text")),
        "{}",
        new["limitations"]
    );
    let fid: String = sqlx::query_scalar("select fact_id from genome_finding where src_id = $1")
        .bind(w.s("slco1b1"))
        .fetch_one(&w.db.pool)
        .await?;
    // no writer applies a genome finding status: refused before the queue and the daily count
    let open: i64 = sqlx::query_scalar("select count(*) from review_item where status = 'open'")
        .fetch_one(&w.db.pool)
        .await?;
    let fs = c
        .call_tool(
            "propose",
            p(
                "finding_status",
                json!({"finding_id": fid, "verification": "confirmed", "reason": "clinical lab confirmed"}),
            ),
        )
        .await?
        .err();
    assert_eq!(fs["code"], "bad_input", "{fs}");
    let open_after: i64 = sqlx::query_scalar("select count(*) from review_item where status = 'open'")
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(open_after, open);
    let e = c
        .call_tool("propose", p("note", json!({"text": "x".repeat(4001)})))
        .await?
        .err();
    assert_eq!(e["code"], "bad_input");
    assert_eq!(counts(&w, w.pid("alex")).await?, before);

    let mut conn = w.conn().await?;
    let note_item = item(&w, note["data"]["proposal_id"].as_str().unwrap_or_default()).await?;
    let ids = review::accept(&mut conn, item_id(&note_item)?, w.user("alex"), None).await?;
    assert_eq!(ids.len(), 1);
    let author: String = sqlx::query_scalar("select author_kind from note where id = $1")
        .bind(ids[0])
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(author, "agent");
    let stop_item = item(&w, med["data"]["proposal_id"].as_str().unwrap_or_default()).await?;
    review::accept(&mut conn, item_id(&stop_item)?, w.user("alex"), None).await?;
    let status: String =
        sqlx::query_scalar("select med_status from medication_statement where profile_id = $1 and status = 'current'")
            .bind(w.pid("alex"))
            .fetch_one(&mut *conn)
            .await?;
    assert_eq!(status, "stopped");
    Ok(())
}

#[tokio::test]
async fn propose_needs_write_scope_and_row_cap() -> R {
    let w = world().await?;
    let note = json!({"profile": "alex", "kind": "note", "payload": {"text": "x"}});
    let c = w
        .connect(&w.tok_scopes(scopes(&["read:summary", "read:labs"])).await?)
        .await?;
    assert!(!c.tool_names().await?.contains("propose"));
    assert_eq!(
        c.call_tool("propose", note.clone()).await?.err()["code"],
        "scope_missing"
    );
    let c = w.connect(&w.tok_scopes(scopes(&["write:propose"])).await?).await?;
    assert_eq!(c.call_tool("propose", note).await?.err()["code"], "scope_missing");
    let rows: Vec<Value> = (0..201)
        .map(|_| json!({"name": "A", "value": 1, "unit": "g", "date": "2026-09-14", "page": 1}))
        .collect();
    let c = w.connect(&w.tok().await?).await?;
    let e = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "observations",
                   "payload": {"doc_id": "doc_2026-09-14_00000000", "rows": rows}}),
        )
        .await?
        .err();
    assert_eq!(e["code"], "propose_cap");
    Ok(())
}

#[tokio::test]
async fn a_retry_with_the_same_request_id_returns_the_decided_proposal() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let mut conn = w.conn().await?;
    for decision in ["accept", "reject", "dismiss"] {
        let request_id = Uuid::new_v4();
        let call = json!({"profile": "alex", "kind": "note", "request_id": request_id,
                          "payload": {"text": format!("Synthetic retry note {decision}")}});
        let first = c.call_tool("propose", call.clone()).await?.ok();
        let handle = first["data"]["proposal_id"].as_str().unwrap_or_default().to_string();
        let it = item(&w, &handle).await?;
        let id = item_id(&it)?;
        match decision {
            "accept" => {
                review::accept(&mut conn, id, w.user("alex"), None).await?;
            }
            "reject" => review::reject(&mut conn, id, w.user("alex"), "synthetic").await?,
            _ => review::dismiss(&mut conn, id, w.user("alex"), None).await?,
        }
        let open_before: i64 = sqlx::query_scalar("select count(*) from review_item where status = 'open'")
            .fetch_one(&w.db.pool)
            .await?;
        let again = c.call_tool("propose", call).await?.ok();
        assert_eq!(again["data"]["proposal_id"], json!(handle), "{decision}");
        let status = match decision {
            "accept" => "accepted",
            "reject" => "rejected",
            _ => "dismissed",
        };
        assert_eq!(again["data"]["review_status"], status, "{again}");
        let open_after: i64 = sqlx::query_scalar("select count(*) from review_item where status = 'open'")
            .fetch_one(&w.db.pool)
            .await?;
        assert_eq!(open_after, open_before, "{decision}: a retry queued a second proposal");
    }
    let notes: i64 = sqlx::query_scalar("select count(*) from note where body like 'Synthetic retry note%'")
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(notes, 1);
    // the same request id with another payload is a conflict, not a new proposal
    let request_id = Uuid::new_v4();
    let a = json!({"profile": "alex", "kind": "note", "request_id": request_id, "payload": {"text": "Synthetic A"}});
    c.call_tool("propose", a).await?.ok();
    let b = json!({"profile": "alex", "kind": "note", "request_id": request_id, "payload": {"text": "Synthetic B"}});
    assert_eq!(c.call_tool("propose", b).await?.err()["code"], "idempotency_conflict");
    let bad = json!({"profile": "alex", "kind": "note", "request_id": "z".repeat(36), "payload": {"text": "x"}});
    let e = c.call_tool("propose", bad).await?.err();
    assert_eq!(e["code"], "bad_input");
    Ok(())
}

#[tokio::test]
async fn a_shared_document_prefix_never_picks_the_older_report() -> R {
    let w = world().await?;
    let older = Uuid::parse_str("abcd1234-0000-4000-8000-000000000001")?;
    let newer = Uuid::parse_str("abcd1234-0000-4000-8000-000000000002")?;
    for (id, day) in [(older, "2026-01-05"), (newer, "2026-03-07")] {
        sqlx::query(
            "insert into document (id, household_id, profile_id, blob_sha256, filename, title, mime, size_bytes, \
             doc_type, collected_at) values ($1, $2, $3, sha256(convert_to($1::text, 'UTF8')), 'x.pdf', 'x', \
             'application/pdf', 10, 'lab_report', $4::date)",
        )
        .bind(id)
        .bind(w.family.household_id)
        .bind(w.pid("alex"))
        .bind(day)
        .execute(&w.db.pool)
        .await?;
    }
    let c = w.connect(&w.tok().await?).await?;
    let rows = json!([{"name": "Synthetic analyte", "value": 1, "unit": "g", "date": "2026-03-07", "page": 1}]);
    let open = || async {
        sqlx::query_scalar::<_, i64>("select count(*) from review_item where status = 'open'")
            .fetch_one(&w.db.pool)
            .await
    };
    let before = open().await?;
    // a handle without its day matches both reports: refused, nothing queued
    let e = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "observations",
                   "payload": {"doc_id": "doc_undated_abcd1234", "rows": rows}}),
        )
        .await?
        .err();
    assert_eq!(e["code"], "bad_input", "{e}");
    assert_eq!(open().await?, before);
    // the catalogue handle of the newer report names the newer report
    let handle = "doc_2026-03-07_abcd1234";
    let queued = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "observations", "based_on": [handle],
                   "payload": {"doc_id": handle, "rows": rows}}),
        )
        .await?
        .ok();
    let it = item(&w, queued["data"]["proposal_id"].as_str().unwrap_or_default()).await?;
    let context = it["context_documents"].as_array().cloned().unwrap_or_default();
    assert!(context.contains(&json!(newer)), "{it}");
    assert!(!context.contains(&json!(older)), "{it}");
    assert_ne!(it["document_id"], json!(older));
    Ok(())
}

#[tokio::test]
async fn a_misspelt_or_boolean_payload_field_is_refused_before_the_queue() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let open = || async {
        sqlx::query_scalar::<_, i64>("select count(*) from review_item where status = 'open'")
            .fetch_one(&w.db.pool)
            .await
    };
    let before = open().await?;
    let tools = c.list_tools().await?;
    let propose = tools
        .iter()
        .find(|t| t["name"] == "propose")
        .ok_or_else(|| anyhow::anyhow!("propose listed"))?;
    // discovery names the payload of each kind, rows included
    let schema = propose["inputSchema"].to_string();
    for field in ["attach_to", "doc_id", "bbox", "prescriber"] {
        assert!(schema.contains(field), "{field} missing from {schema}");
    }
    for (kind, payload, field) in [
        (
            "note",
            json!({"text": "Synthetic", "attachTo": w.s("vitd")}),
            "attachTo",
        ),
        (
            "observations",
            json!({"doc_id": "doc_undated_00000000", "rows": [{"name": "A", "value": false, "date": "2026-01-01", "page": 1}]}),
            "value",
        ),
    ] {
        let e = c
            .call_tool("propose", json!({"profile": "alex", "kind": kind, "payload": payload}))
            .await?
            .err();
        assert_eq!(e["code"], "bad_input", "{e}");
        assert!(e["message"].as_str().unwrap_or_default().contains(field), "{e}");
    }
    assert_eq!(open().await?, before);
    Ok(())
}

#[tokio::test]
async fn a_large_batch_pages_its_checks_without_a_second_proposal() -> R {
    let w = world().await?;
    let token = w.tok().await?;
    w.set_limit(&token, "rate_per_min", 1000).await?;
    // the pages come back to back; refill the call bucket so its burst of 20 never ends the walk
    let refill = || {
        sqlx::query("update mcp_rate set tokens = 20 from api_token t where mcp_rate.token_id = t.id and t.prefix = $1")
            .bind(&token[..15])
            .execute(&w.db.pool)
    };
    let c = w.connect(&token).await?;
    let doc = format!("doc_2026-09-14_{}", &w.doc_id.simple().to_string()[..8]);
    let rows: Vec<Value> = (0..100)
        .map(|i| json!({"name": format!("Synthetic {i}"), "value": i, "unit": "g", "date": "2026-09-14", "page": 1}))
        .collect();
    let mut call = json!({"profile": "alex", "kind": "observations", "request_id": Uuid::new_v4(),
                          "payload": {"doc_id": doc, "rows": rows}});
    refill().await?;
    let first = c.call_tool("propose", call.clone()).await?.ok();
    assert_eq!(first["data"]["summary"]["rows"], 100, "{}", first["data"]["summary"]);
    assert_eq!(first["budget"]["truncated"], true, "{}", first["budget"]);
    assert!(first["budget"]["tokens_est"].as_u64().is_some_and(|n| n <= 1000));
    let proposal = first["data"]["proposal_id"].clone();
    let open: i64 = sqlx::query_scalar("select count(*) from review_item where status = 'open'")
        .fetch_one(&w.db.pool)
        .await?;
    let mut names: Vec<Value> = first["data"]["rows"].as_array().cloned().unwrap_or_default();
    let mut cursor = first["next_cursor"].clone();
    while let Some(next) = cursor.as_str() {
        call["cursor"] = json!(next);
        refill().await?;
        let page = c.call_tool("propose", call.clone()).await?.ok();
        assert_eq!(page["data"]["proposal_id"], proposal);
        assert!(page["budget"]["tokens_est"].as_u64().is_some_and(|n| n <= 1000));
        let rows = page["data"]["rows"].as_array().cloned().unwrap_or_default();
        assert!(!rows.is_empty() && names.len() + rows.len() <= 100);
        names.extend(rows);
        cursor = page["next_cursor"].clone();
    }
    assert_eq!(names.len(), 100);
    let after: i64 = sqlx::query_scalar("select count(*) from review_item where status = 'open'")
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(after, open, "reading the checks queued another proposal");

    // Without a request id, the cursor must still never create another write.
    let mut legacy = json!({"profile": "alex", "kind": "observations", "payload": call["payload"]});
    refill().await?;
    let pending = c.call_tool("propose", legacy.clone()).await?.ok();
    assert_eq!(pending["data"]["proposal_id"], proposal);
    legacy["cursor"] = pending["next_cursor"].clone();
    refill().await?;
    let second = c.call_tool("propose", legacy.clone()).await?.ok();
    assert_eq!(second["data"]["proposal_id"], proposal);
    let it = item(&w, proposal.as_str().unwrap_or_default()).await?;
    let mut conn = w.conn().await?;
    review::dismiss(&mut conn, item_id(&it)?, w.user("alex"), None).await?;
    refill().await?;
    let refused = c.call_tool("propose", legacy).await?.err();
    assert_eq!(refused["code"], "bad_input");
    let remaining: i64 = sqlx::query_scalar("select count(*) from review_item where status = 'open'")
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(remaining, open - 1);
    Ok(())
}

/// A token that cannot read document text never grounds rows in a document, so its proposal does not
/// wait for a change that holds that document.
#[tokio::test]
async fn a_proposal_that_cannot_read_document_text_never_waits_for_the_document() -> R {
    let w = world().await?;
    let mut holder = w.db.pool.begin().await?;
    sqlx::query("select id from document where id = $1 for update")
        .bind(w.doc_id)
        .execute(&mut *holder)
        .await?;
    let c = w
        .connect(&w.tok_scopes(without(&["read:documents_text"])).await?)
        .await?;
    let args = json!({"profile": "alex", "kind": "observations", "payload": {
        "doc_id": w.doc_id, "rows": [
            {"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "date": "2026-09-14", "page": 1}
        ]
    }});
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), c.call_tool("propose", args)).await;
    holder.rollback().await?;
    let answer = answer
        .map_err(|_| anyhow::anyhow!("the proposal waited for a document its token cannot read"))??
        .ok();
    assert_eq!(answer["data"]["rows"][0]["grounded"], false, "{answer}");
    Ok(())
}

/// A token that may not read sensitive documents never grounds rows in one either, so its proposal does
/// not wait for a change that holds a sensitive document.
#[tokio::test]
async fn a_proposal_that_cannot_read_a_sensitive_document_never_waits_for_it() -> R {
    let w = world().await?;
    sqlx::query("update document set flags = flags || '{\"sensitive\": 1}' where id = $1")
        .bind(w.doc_id)
        .execute(&w.db.pool)
        .await?;
    let mut holder = w.db.pool.begin().await?;
    sqlx::query("select id from document where id = $1 for update")
        .bind(w.doc_id)
        .execute(&mut *holder)
        .await?;
    let c = w.connect(&w.tok_scopes(without(&["read:sensitive"])).await?).await?;
    let args = json!({"profile": "alex", "kind": "observations", "payload": {
        "doc_id": w.doc_id, "rows": [
            {"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "date": "2026-09-14", "page": 1}
        ]
    }});
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), c.call_tool("propose", args)).await;
    holder.rollback().await?;
    let answer = answer
        .map_err(|_| anyhow::anyhow!("the proposal waited for a sensitive document its token cannot read"))??
        .ok();
    assert_eq!(answer["data"]["rows"][0]["grounded"], false, "{answer}");
    Ok(())
}

/// A retry of an open proposal that a reviewer settles while the retry computes its outcome answers
/// with that proposal and queues no second one.
#[tokio::test]
async fn a_retry_whose_original_is_settled_meanwhile_queues_nothing_new() -> R {
    use std::time::Duration;
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let args = json!({"profile": "alex", "kind": "observations", "payload": {
        "doc_id": w.doc_id, "rows": [
            {"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "date": "2026-09-14", "page": 1}
        ]
    }});
    let first = c.call_tool("propose", args.clone()).await?.ok();
    let original = item_id(&item(&w, first["data"]["proposal_id"].as_str().expect("proposal id")).await?)?;
    let proposals = async || {
        sqlx::query_scalar::<_, i64>(
            "select count(*) from review_item where kind = 'agent_proposal' and profile_id = $1",
        )
        .bind(w.pid("alex"))
        .fetch_one(&w.db.pool)
        .await
    };
    let before = proposals().await?;
    // a change holds the document, so the retry waits while it computes its outcome
    let mut holder = w.db.pool.begin().await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid() from document where id = $1 for update")
        .bind(w.doc_id)
        .fetch_one(&mut *holder)
        .await?;
    let retry = c.call_tool("propose", args);
    let settle = async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let waiting: Option<i32> = sqlx::query_scalar(
                    "select pid from pg_stat_activity where wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid))",
                )
                .bind(holder_pid)
                .fetch_optional(&w.db.pool)
                .await?;
                if waiting.is_some() {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the retry never waited for the document"))??;
        // The reviewer settles the original while the retry waits, in a transaction of its own with a
        // lock timeout: if the retry held the item while it waited for the document, the update fails
        // instead of waiting forever, and the holder still lets the retry go.
        let mut reviewer = w.db.pool.begin().await?;
        sqlx::query("set local lock_timeout = '5s'")
            .execute(&mut *reviewer)
            .await?;
        let settled = sqlx::query("update review_item set status = 'rejected' where id = $1")
            .bind(original)
            .execute(&mut *reviewer)
            .await;
        match settled {
            Ok(_) => reviewer.commit().await?,
            Err(error) => {
                reviewer.rollback().await?;
                holder.commit().await?;
                anyhow::bail!("the reviewer waited for the retry's lock on the proposal: {error}");
            }
        }
        holder.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (answer, settled) = tokio::join!(retry, settle);
    settled?;
    let answer = answer?.ok();
    assert_eq!(
        proposals().await?,
        before,
        "the retry queued a second proposal: {answer}"
    );
    assert_eq!(answer["data"]["proposal_id"], first["data"]["proposal_id"], "{answer}");
    // it says the proposal was reviewed, not that it waits for review
    assert_eq!(answer["data"]["status"], "already_reviewed", "{answer}");
    assert_eq!(answer["data"]["review_status"], "rejected", "{answer}");
    assert!(answer["data"].get("duplicate_of_open_proposal").is_none(), "{answer}");
    // the rows this retry computed are no part of the proposal the reviewer decided
    assert!(answer["data"].get("rows").is_none(), "{answer}");
    assert!(answer["data"].get("checks").is_none(), "{answer}");
    Ok(())
}

/// Takes `scope` from Alex's grant, or gives it back: the token keeps it, the next call follows the grant.
async fn grant(w: &World, scope: &str, on: bool) -> R {
    let changed = sqlx::query(
        "update profile_grant set categories = array_remove(categories, $3::text) || \
         case when $4::bool then array[$3::text] else '{}'::text[] end where user_id = $1 and profile_id = $2",
    )
    .bind(w.user("alex"))
    .bind(w.pid("alex"))
    .bind(scope)
    .bind(on)
    .execute(&w.db.pool)
    .await?
    .rows_affected();
    assert_eq!(changed, 1);
    Ok(())
}

/// What an answer tells besides which proposal it is and how that stands, in the order it was sent.
fn told(answer: &Value) -> Value {
    let mut data = answer["data"].clone();
    if let Some(data) = data.as_object_mut() {
        for key in ["status", "review_status", "replayed"] {
            data.shift_remove(key);
        }
        for key in ["proposal_id", "review_url"] {
            data.insert(key.into(), Value::Null);
        }
    }
    data
}

async fn proposed(c: &Client, args: &Value, request_id: Uuid) -> anyhow::Result<Value> {
    let mut args = args.clone();
    args["request_id"] = json!(request_id);
    Ok(told(&c.call_tool("propose", args).await?.ok()))
}

fn stop(name: &str) -> Value {
    json!({"profile": "alex", "kind": "medication",
           "payload": {"action": "stop", "name": name, "date": "2026-11-01"}})
}

fn one_ldl(w: &World) -> Value {
    json!({"profile": "alex", "kind": "observations", "payload": {"doc_id": w.doc_id, "rows": [
        {"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "date": "2026-09-14", "page": 1}
    ]}})
}

/// Issue 549: a repeated proposal to stop a medication names the match only while the agent may read
/// that record. Afterwards it is answered as a new call would be, also when only the number of matches
/// told of a sensitive one, or when the record became sensitive later. It never names a record that its
/// own review does not change (issue 583).
#[tokio::test]
async fn a_repeated_medication_proposal_never_tells_of_a_sensitive_one() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    for (name, sensitivity) in [
        ("Synthetic tablet A", json!(["mental_health"])),
        ("Synthetic tablet B", json!(["mental_health"])),
        ("Synthetic tablet B", json!([])),
        ("Synthetic tablet C", json!([])),
        ("Synthetic tablet D", json!([])),
        ("Synthetic tablet D", json!([])),
    ] {
        let med = json!({"profile_id": alex, "name": name, "started": "2026-03-10", "sensitivity": sensitivity});
        add_record_json(&mut conn, "medication", med, alex).await?;
    }
    let token = w.tok_scopes(scopes(&["read:records", "read:sensitive", "write:propose"]));
    let c = w.connect(&token.await?).await?;
    let names = [
        "Synthetic tablet A",
        "Synthetic tablet B",
        "Synthetic tablet C",
        "Atorvastatin 20 mg",
        "Synthetic tablet D",
    ];
    let mut calls = Vec::new();
    for name in names {
        let id = Uuid::new_v4();
        let first = proposed(&c, &stop(name), id).await?;
        let conflict = ["Synthetic tablet B", "Synthetic tablet D"].contains(&name);
        assert_eq!(first["checks"][0]["reason"] == "conflict", conflict, "{first}");
        assert_eq!(first["matched"].is_object(), !conflict, "{first}");
        // the control: while the agent may read the records, the repeat is the first answer
        assert_eq!(proposed(&c, &stop(name), id).await?, first, "{name}");
        calls.push((name, id, first));
    }

    let old: Uuid = sqlx::query_scalar("select id from medication_statement where profile_id = $1 and name = $2")
        .bind(alex)
        .bind("Synthetic tablet C")
        .fetch_one(&mut *conn)
        .await?;
    let marked = json!({"profile_id": alex, "name": "Synthetic tablet C", "started": "2026-03-10",
                        "sensitivity": ["mental_health"]});
    supersede_record(
        &mut conn,
        old,
        &RecordIn::from_json("medication", marked)?,
        &SrcRef::New(manual(alex)),
        "person",
        "synthetic",
    )
    .await?;
    grant(&w, "read:sensitive", false).await?;
    // more calls than one burst of the call budget
    w.exec("update mcp_rate set tokens = 20").await?;
    for (name, id, first) in &calls {
        let repeated = proposed(&c, &stop(name), *id).await?;
        let mut new = proposed(&c, &stop(name), Uuid::new_v4()).await?;
        if *name == "Synthetic tablet B" {
            // two records matched the first call, so its proposal holds neither
            let left = new.as_object_mut().and_then(|data| data.shift_remove("matched"));
            assert!(left.is_some_and(|matched| matched.is_object()), "{name}");
        }
        // as text: the order of the keys would tell the two apart too
        assert_eq!(repeated.to_string(), new.to_string(), "{name}");
        let ordinary = ["Atorvastatin 20 mg", "Synthetic tablet D"].contains(name);
        assert_eq!(repeated == *first, ordinary, "{name}: {repeated}");
    }
    // more records the agent may read change nothing in what the first answer said
    let med = json!({"profile_id": alex, "name": "Synthetic tablet D", "started": "2026-03-10"});
    add_record_json(&mut conn, "medication", med, alex).await?;
    let (name, id, first) = &calls[4];
    assert_eq!(proposed(&c, &stop(name), *id).await?, *first);
    // a record the agent may read is named again after its stop was accepted, as the first answer did
    let (name, id, first) = &calls[3];
    let mut call = stop(name);
    call["request_id"] = json!(id);
    let handle = c.call_tool("propose", call).await?.ok()["data"]["proposal_id"].clone();
    let it = item(&w, handle.as_str().unwrap_or_default()).await?;
    review::accept(&mut conn, item_id(&it)?, w.user("alex"), None).await?;
    assert_eq!(proposed(&c, &stop(name), *id).await?, *first);
    // ... also from a receipt that does not say which results it told of (issue 550)
    let older = "update mcp_receipt set response = (response::jsonb #- '{basis,results}')::json where request_id = $1";
    sqlx::query(older).bind(id).execute(&w.db.pool).await?;
    assert_eq!(proposed(&c, &stop(name), *id).await?, *first);
    Ok(())
}

/// Issue 583: once the agent may no longer read the record its proposal would stop, a repeat does not
/// name another current record with the same name. It names that one when the proposal holds it.
#[tokio::test]
async fn a_repeated_medication_proposal_names_only_the_record_its_review_changes() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    let name = "Synthetic tablet E";
    let med = |labels: Value| json!({"profile_id": alex, "name": name, "started": "2026-03-10", "sensitivity": labels});
    add_record_json(&mut conn, "medication", med(json!([])), alex).await?;
    let current = "select id from medication_statement where profile_id = $1 and name = $2 \
                   and superseded_at is null and sensitivity = '{}'";
    let old: Uuid = sqlx::query_scalar(current)
        .bind(alex)
        .bind(name)
        .fetch_one(&mut *conn)
        .await?;
    let token = w.tok_scopes(scopes(&["read:records", "write:propose"]));
    let c = w.connect(&token.await?).await?;
    let mut call = stop(name);
    let id = Uuid::new_v4();
    call["request_id"] = json!(id);
    let answer = c.call_tool("propose", call).await?.ok();
    let handle = answer["data"]["proposal_id"].as_str().unwrap_or_default().to_string();
    let first = told(&answer);
    assert!(first["matched"].is_object(), "{first}");

    let marked = RecordIn::from_json("medication", med(json!(["mental_health"])))?;
    let src = SrcRef::New(manual(alex));
    supersede_record(&mut conn, old, &marked, &src, "person", "synthetic").await?;
    add_record_json(&mut conn, "medication", med(json!([])), alex).await?;
    let other: Uuid = sqlx::query_scalar(current)
        .bind(alex)
        .bind(name)
        .fetch_one(&mut *conn)
        .await?;

    let repeated = proposed(&c, &stop(name), id).await?;
    assert_eq!(item(&w, &handle).await?["payload"]["match_id"], json!(old));
    assert!(
        repeated.get("matched").is_none(),
        "it names a record its review does not change: {repeated}"
    );
    // the control: a call with the same content and no request id moves the open proposal to the other
    let new = told(&c.call_tool("propose", stop(name)).await?.ok());
    assert_eq!(item(&w, &handle).await?["payload"]["match_id"], json!(other));
    assert!(
        new["matched"].is_object() && new["matched"] != first["matched"],
        "{new}"
    );
    let repeated = proposed(&c, &stop(name), id).await?;
    assert_eq!(repeated["matched"], new["matched"]);
    Ok(())
}

/// Issue 549: a repeated note says that the record it is attached to was found only while the agent may
/// read that record.
#[tokio::test]
async fn a_repeated_note_never_tells_of_a_record_the_agent_may_not_read() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let args =
        |src: &str| json!({"profile": "alex", "kind": "note", "payload": {"text": "Synthetic", "attach_to": src}});
    let mut calls = Vec::new();
    for key in ["phq9", "vitd"] {
        let (args, id) = (args(&w.s(key)), Uuid::new_v4());
        let first = proposed(&c, &args, id).await?;
        assert_eq!(first["checks"][0]["ok"], true, "{key}: {first}");
        assert_eq!(proposed(&c, &args, id).await?, first, "{key}");
        calls.push((key, args, id, first));
    }
    grant(&w, "read:sensitive", false).await?;
    for (key, args, id, first) in calls {
        let repeated = proposed(&c, &args, id).await?;
        let new = proposed(&c, &args, Uuid::new_v4()).await?;
        assert_eq!(repeated, new, "{key}");
        assert_eq!(repeated == first, key == "vitd", "{key}: {repeated}");
    }
    Ok(())
}

/// Marks the report sensitive, so that reading it needs `read:sensitive`.
async fn sensitive_report(w: &World) -> R {
    sqlx::query("update document set flags = flags || '{\"sensitive\": true}' where id = $1")
        .bind(w.doc_id)
        .execute(&w.db.pool)
        .await?;
    Ok(())
}

/// Issue 549: a repeated batch of results says what the document prints only while the agent may read the
/// document, also when the receipt is from before it kept what its answer tells of.
#[tokio::test]
async fn repeated_results_never_tell_what_a_document_the_agent_may_not_read_prints() -> R {
    let w = world().await?;
    sensitive_report(&w).await?;
    let c = w.connect(&w.tok().await?).await?;
    let args = one_ldl(&w);
    let (id, older) = (Uuid::new_v4(), Uuid::new_v4());
    let first = proposed(&c, &args, id).await?;
    assert_eq!(first["rows"][0]["grounded"], true, "{first}");
    assert_eq!(proposed(&c, &args, id).await?, first);
    proposed(&c, &args, older).await?;
    sqlx::query("update mcp_receipt set response = (response::jsonb - 'basis')::json where request_id = $1")
        .bind(older)
        .execute(&w.db.pool)
        .await?;
    assert_eq!(proposed(&c, &args, older).await?, first);

    grant(&w, "read:sensitive", false).await?;
    let new = proposed(&c, &args, Uuid::new_v4()).await?;
    assert_eq!(new["rows"][0]["grounded"], false, "{new}");
    assert_eq!(proposed(&c, &args, id).await?.to_string(), new.to_string());
    assert_eq!(proposed(&c, &args, older).await?, new);
    Ok(())
}

/// Issue 549: a page of a repeated batch never continues rows other than those its cursor was made for,
/// whether the agent lost access to the document since or got it back.
#[tokio::test]
async fn a_cursor_never_continues_rows_from_before_the_access_changed() -> R {
    let w = world().await?;
    sensitive_report(&w).await?;
    let c = w.connect(&w.tok().await?).await?;
    let mut args = one_ldl(&w);
    args["payload"]["rows"] = json!(vec![args["payload"]["rows"][0].clone(); 60]);
    args["request_id"] = json!(Uuid::new_v4());
    let next = |page: &Value| {
        assert!(page["next_cursor"].is_string(), "{}", page["budget"]);
        let mut next = args.clone();
        next["cursor"] = page["next_cursor"].clone();
        next
    };
    let page = c.call_tool("propose", args.clone()).await?.ok();
    assert_eq!(page["data"]["rows"][0]["grounded"], true);
    let grounded = next(&page);
    let page = c.call_tool("propose", grounded.clone()).await?.ok();
    assert_eq!(page["data"]["rows"][0]["grounded"], true);

    grant(&w, "read:sensitive", false).await?;
    let refused = c.call_tool("propose", grounded.clone()).await?.err();
    assert_eq!(refused["code"], "bad_input", "{refused}");
    let page = c.call_tool("propose", args.clone()).await?.ok();
    let withheld = next(&page);
    let page = c.call_tool("propose", withheld.clone()).await?.ok();
    assert_eq!(page["data"]["rows"][0]["grounded"], false);

    grant(&w, "read:sensitive", true).await?;
    let refused = c.call_tool("propose", withheld).await?.err();
    assert_eq!(refused["code"], "bad_input", "{refused}");
    let page = c.call_tool("propose", grounded).await?.ok();
    assert_eq!(page["data"]["rows"][0]["grounded"], true);
    Ok(())
}

/// Issue 549: the language of a report decides how its numbers are read, also on a page the agent may not
/// read, so a repeat follows the access to the report there too.
#[tokio::test]
async fn a_repeated_result_never_tells_the_language_of_a_report_the_agent_may_not_read() -> R {
    let w = world().await?;
    sqlx::query("update document set language = 'es' where id = $1")
        .bind(w.doc_id)
        .execute(&w.db.pool)
        .await?;
    sqlx::query(
        "insert into review_item (household_id, profile_id, kind, payload, document_id) \
         values ($1, $2, 'pending_document', '{\"pages\": [1]}'::jsonb, $3)",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(w.doc_id)
    .execute(&w.db.pool)
    .await?;
    let token = w.tok_scopes(scopes(&["read:documents_text", "read:labs", "write:propose"]));
    let c = w.connect(&token.await?).await?;
    let mut args = one_ldl(&w);
    args["payload"]["rows"][0]["value"] = json!("6.800");
    let id = Uuid::new_v4();
    let first = proposed(&c, &args, id).await?;
    assert_eq!(first["rows"][0]["grounded"], false, "{first}");
    assert_eq!(proposed(&c, &args, id).await?, first);

    grant(&w, "read:documents_text", false).await?;
    let new = proposed(&c, &args, Uuid::new_v4()).await?;
    assert_ne!(new, first, "the language of the report changed nothing");
    assert_eq!(proposed(&c, &args, id).await?.to_string(), new.to_string());
    Ok(())
}

/// Issue 549: access that is taken away while a repeated proposal waits for its turn counts for its answer.
#[tokio::test]
async fn a_repeated_proposal_that_waited_follows_the_access_it_finds() -> R {
    use std::time::Duration;
    let w = world().await?;
    let alex = w.pid("alex");
    let mut conn = w.conn().await?;
    let med = json!({"profile_id": alex, "name": "Synthetic tablet A", "started": "2026-03-10",
                     "sensitivity": ["mental_health"]});
    add_record_json(&mut conn, "medication", med, alex).await?;
    let token = w.tok().await?;
    let c = w.connect(&token).await?;
    let id = Uuid::new_v4();
    let args = stop("Synthetic tablet A");
    let first = proposed(&c, &args, id).await?;
    assert!(first["matched"].is_object(), "{first}");

    let mut holder = w.db.pool.begin().await?;
    ownhealth_core::mcp_receipts::lock_token(&mut holder, w.token_id(&token).await?).await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let revoke = async {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let waits: bool = sqlx::query_scalar(
                    "select exists (select 1 from pg_stat_activity where wait_event_type = 'Lock' \
                     and $1 = any(pg_blocking_pids(pid)))",
                )
                .bind(holder_pid)
                .fetch_one(&w.db.pool)
                .await?;
                if waits {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("the repeat never waited for the token"))??;
        grant(&w, "read:sensitive", false).await?;
        holder.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (repeated, revoked) = tokio::join!(proposed(&c, &args, id), revoke);
    revoked?;
    let new = proposed(&c, &args, Uuid::new_v4()).await?;
    assert_eq!(repeated?.to_string(), new.to_string());
    assert!(new.get("matched").is_none(), "{new}");
    Ok(())
}

fn ferritin(w: &World, value: &str, rows: usize) -> Value {
    let row = json!({"name": "Ferritina", "value": value, "unit": "ng/mL", "date": "2026-05-05", "page": 1});
    json!({"profile": "alex", "kind": "observations", "payload": {"doc_id": w.doc_id, "rows": vec![row; rows]}})
}

async fn sensitive_ferritin(w: &World) -> anyhow::Result<Uuid> {
    accepted_ferritin(w, "120", true).await
}

async fn accepted_ferritin(w: &World, value: &str, sensitive: bool) -> anyhow::Result<Uuid> {
    let mut conn = w.conn().await?;
    let mut o = obs(
        "Ferritina",
        value,
        Some("ng/mL"),
        "ferritin",
        Some("2276-4"),
        "2026-05-05",
    );
    if sensitive {
        o = o.sensitive("mental_health");
    }
    let src = add_obs(&mut conn, w.pid("alex"), o, None).await?;
    Ok(sqlx::query_scalar("select id from observation where src_id = $1")
        .bind(src)
        .fetch_one(&mut *conn)
        .await?)
}

/// Issue 550: an agent that proposes a result learns nothing of a matching one it may not read. The first
/// answer, a repeat and the answer for an open proposal are the same as when none is on file, and only
/// the stored rows keep the match, for the reviewer. A match it may read is still told.
#[tokio::test]
async fn a_proposed_result_never_tells_of_one_the_agent_may_not_read() -> R {
    let w = world().await?;
    let c = w
        .connect_real(&w.tok_scopes(without(&["read:sensitive"])).await?)
        .await?;
    let values = [("120", "duplicate"), ("150", "conflict")];
    let mut before = Vec::new();
    for (value, _) in values {
        let args = ferritin(&w, value, 1);
        let new = proposed(&c, &args, Uuid::new_v4()).await?;
        c.call_tool("propose", args.clone()).await?.ok();
        let open = told(&c.call_tool("propose", args).await?.ok());
        assert_eq!(open["duplicate_of_open_proposal"], true, "{open}");
        before.push((new, open));
    }
    let hidden = sensitive_ferritin(&w).await?;
    for ((value, name), (new, open)) in values.into_iter().zip(before) {
        let args = ferritin(&w, value, 1);
        let id = Uuid::new_v4();
        let mut call = args.clone();
        call["request_id"] = json!(id);
        let first = c.call_tool("propose", call).await?.ok();
        assert_eq!(told(&first).to_string(), new.to_string(), "{name}");
        assert_eq!(proposed(&c, &args, id).await?.to_string(), new.to_string(), "{name}");
        let again = told(&c.call_tool("propose", args).await?.ok());
        assert_eq!(again.to_string(), open.to_string(), "{name}");

        let it = item(&w, first["data"]["proposal_id"].as_str().unwrap_or_default()).await?;
        let row = &it["payload"]["rows"][0];
        assert_eq!(row["hidden_checks"][0]["name"], name, "{row}");
        assert!(row["hidden_checks"].to_string().contains(&hidden.to_string()), "{row}");
        assert!(!strs(&it["reasons"]).contains(&name.to_string()), "{it}");
    }

    // the control: an agent that may read the result is told of it, until it may not
    let c = w.connect_real(&w.tok().await?).await?;
    for ((value, name), id) in values.into_iter().zip([Uuid::new_v4(), Uuid::new_v4()]) {
        let args = ferritin(&w, value, 1);
        let shown = proposed(&c, &args, id).await?;
        assert!(strs(&shown["rows"][0]["failed"]).contains(&name.to_string()), "{shown}");
        assert_eq!(proposed(&c, &args, id).await?, shown);
        grant(&w, "read:sensitive", false).await?;
        let new = proposed(&c, &args, Uuid::new_v4()).await?;
        assert!(!strs(&new["rows"][0]["failed"]).contains(&name.to_string()), "{new}");
        assert_eq!(proposed(&c, &args, id).await?.to_string(), new.to_string(), "{name}");
        grant(&w, "read:sensitive", true).await?;
    }
    Ok(())
}

/// Issue 553: a source the agent opened by its id, with `get_source` or as a resource, is shown to the reviewer
/// with the document it cites, as one from a search is. A source it was refused is not.
#[tokio::test]
async fn a_source_the_agent_opened_joins_the_item() -> R {
    let w = world().await?;
    let hidden = sensitive_ferritin(&w).await?;
    let refused: String = sqlx::query_scalar("select src_id from observation where id = $1")
        .bind(hidden)
        .fetch_one(&w.db.pool)
        .await?;
    let c = w
        .connect_real(&w.tok_scopes(without(&["read:sensitive"])).await?)
        .await?;
    let opened = w.s("vitd");
    let note = |text: &str| json!({"profile": "alex", "kind": "note", "payload": {"text": text}});
    let mut items = Vec::new();
    for (text, src) in [
        ("Synthetic note one.", None),
        ("Synthetic note two.", Some(&refused)),
        ("Synthetic note three.", Some(&opened)),
    ] {
        if let Some(src) = src {
            let read = c.call("get_source", json!({"src_id": src})).await?;
            assert_eq!(read.is_error, *src == refused, "{}", read.raw);
        }
        let env = c.call_tool("propose", note(text)).await?.ok();
        items.push(item(&w, env["data"]["proposal_id"].as_str().unwrap_or_default()).await?);
    }
    for it in &items[..2] {
        assert!(it["context_src_ids"].is_null(), "{it}");
        assert!(it["context_documents"].is_null(), "{it}");
    }
    assert_eq!(items[2]["context_src_ids"], json!([opened]), "{}", items[2]);
    assert_eq!(items[2]["context_documents"], json!([w.doc_id]), "{}", items[2]);
    let named: bool =
        sqlx::query_scalar("select exists (select 1 from audit_event where tool = 'get_source' and $1 = any(src_ids))")
            .bind(&refused)
            .fetch_one(&w.db.pool)
            .await?;
    assert!(!named, "the audit names a source the agent was refused");

    let resource = w.s("ldl_latest");
    c.read_text(&format!("ownhealth://source/{resource}")).await?;
    let env = c.call_tool("propose", note("Synthetic note four.")).await?.ok();
    let it = item(&w, env["data"]["proposal_id"].as_str().unwrap_or_default()).await?;
    assert_eq!(it["context_src_ids"], json!([opened, resource]), "{it}");
    Ok(())
}

/// Issue 550: a new match changes only the checks and reasons of an open proposal, whether or not the agent may
/// read it. What the agent read since then does not join the item, which would tell a reviewer without
/// access that something changed.
#[tokio::test]
async fn a_hidden_match_changes_nothing_else_of_an_open_proposal() -> R {
    for (scopes, told) in [(without(&["read:sensitive"]), false), (without(&[]), true)] {
        let w = world().await?;
        let token = w.tok_scopes(scopes).await?;
        let c = w.connect_real(&token).await?;
        let args = ferritin(&w, "120", 1);
        let first = c.call_tool("propose", args.clone()).await?.ok();
        let handle = first["data"]["proposal_id"].as_str().unwrap_or_default().to_string();
        let before = item(&w, &handle).await?;
        assert!(!strs(&before["context_src_ids"]).contains(&w.s("vitd")), "{before}");
        // what a tool audits when the agent reads a source
        let read = AuditEvent {
            token_id: Some(w.token_id(&token).await?),
            profile_id: Some(w.pid("alex")),
            src_ids: Some(vec![w.s("vitd")]),
            ..AuditEvent::new("token", "mcp", "read")
        };
        write_audit(&mut *w.conn().await?, &read).await?;
        c.call_tool("propose", args.clone()).await?.ok();
        assert_eq!(item(&w, &handle).await?, before);

        sensitive_ferritin(&w).await?;
        c.call_tool("propose", args.clone()).await?.ok();
        let mut after = item(&w, &handle).await?;
        assert_eq!(
            strs(&after["reasons"]).contains(&"duplicate".to_string()),
            told,
            "{after}"
        );
        let row = &mut after["payload"]["rows"][0];
        let hidden = row.as_object_mut().and_then(|row| row.shift_remove("hidden_checks"));
        assert_eq!(
            hidden.map(|h| h[0]["name"].clone()),
            (!told).then(|| json!("duplicate"))
        );
        let checks = row["checks"].as_array_mut().expect("checks");
        let all = checks.len();
        checks.retain(|check| check["name"] != "duplicate");
        assert_eq!(all - checks.len(), usize::from(told));
        after["reasons"]
            .as_array_mut()
            .expect("reasons")
            .retain(|reason| reason != "duplicate");
        assert_eq!(after, before);
    }
    Ok(())
}

/// Issue 550: a row that matches two results is stored with both, the one that counts first, so that the
/// card can tell each reviewer of the first one they may read. The agent is told of its own first one.
#[tokio::test]
async fn a_proposed_result_keeps_every_match_for_the_reviewer() -> R {
    let w = world().await?;
    let ordinary = accepted_ferritin(&w, "150", false).await?;
    let sensitive = sensitive_ferritin(&w).await?;
    let args = ferritin(&w, "120", 1);
    for (token, name) in [
        (w.tok().await?, "duplicate"),
        (w.tok_scopes(without(&["read:sensitive"])).await?, "conflict"),
    ] {
        let answer = w
            .connect_real(&token)
            .await?
            .call_tool("propose", args.clone())
            .await?
            .ok();
        let failed = strs(&answer["data"]["rows"][0]["failed"]);
        let told: Vec<&String> = failed
            .iter()
            .filter(|f| ["duplicate", "conflict"].contains(&f.as_str()))
            .collect();
        assert_eq!(told, [name], "{answer}");
        let it = item(&w, answer["data"]["proposal_id"].as_str().unwrap_or_default()).await?;
        let kept = it["payload"]["rows"][0]["hidden_checks"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(kept.len(), 2, "{it}");
        for (check, (name, id)) in kept.iter().zip([("duplicate", sensitive), ("conflict", ordinary)]) {
            assert_eq!(check["name"], name, "{it}");
            assert!(check["detail"].to_string().contains(&id.to_string()), "{it}");
        }
    }
    Ok(())
}

/// Issue 550: a match the agent may not read, stored between two pages of its answer, does not end the walk.
#[tokio::test]
async fn a_hidden_match_never_ends_a_paged_answer() -> R {
    let w = world().await?;
    let c = w
        .connect_real(&w.tok_scopes(without(&["read:sensitive"])).await?)
        .await?;
    let mut args = ferritin(&w, "120", 60);
    let first = c.call_tool("propose", args.clone()).await?.ok();
    assert!(first["next_cursor"].is_string(), "{}", first["budget"]);
    sensitive_ferritin(&w).await?;
    args["cursor"] = first["next_cursor"].clone();
    let next = c.call_tool("propose", args).await?.ok();
    assert_eq!(next["data"]["proposal_id"], first["data"]["proposal_id"], "{next}");
    Ok(())
}

/// A request_id names its own proposal: a new one queues a new review item even while an open one
/// holds the same payload. The same request_id replays, and a call without one still finds the open item.
#[tokio::test]
async fn a_new_request_id_queues_its_own_proposal() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let args = |request_id: Option<Uuid>| {
        let mut a = json!({"profile": "alex", "kind": "note", "payload": {"text": "Synthetic note to review"}});
        if let Some(id) = request_id {
            a["request_id"] = json!(id);
        }
        a
    };
    let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
    let first = c.call_tool("propose", args(Some(one))).await?.ok();
    let second = c.call_tool("propose", args(Some(two))).await?.ok();
    assert_ne!(second["data"]["proposal_id"], first["data"]["proposal_id"], "{second}");
    assert!(second["data"].get("duplicate_of_open_proposal").is_none(), "{second}");
    let replay = c.call_tool("propose", args(Some(one))).await?.ok();
    assert_eq!(replay["data"]["proposal_id"], first["data"]["proposal_id"]);
    assert_eq!(replay["data"]["replayed"], true);
    let plain = c.call_tool("propose", args(None)).await?.ok();
    assert_eq!(plain["data"]["duplicate_of_open_proposal"], true, "{plain}");
    Ok(())
}

/// A proposal's cursor reads the rows its first page was checked against. When a retry without a
/// cursor checks the rows again and refreshes the open item, the old cursor is refused instead of
/// paging into the new checks.
#[tokio::test]
async fn a_cursor_from_before_a_refresh_is_refused() -> R {
    let w = world().await?;
    let token = w.tok().await?;
    w.set_limit(&token, "rate_per_min", 1000).await?;
    let c = w.connect(&token).await?;
    let rows: Vec<Value> = (0..100)
        .map(|i| json!({"name": format!("Synthetic {i}"), "value": i, "unit": "g", "date": "2026-09-14", "page": 1}))
        .collect();
    let mut call = json!({"profile": "alex", "kind": "observations", "payload": {"doc_id": w.doc_id, "rows": rows}});
    let first = c.call_tool("propose", call.clone()).await?.ok();
    let proposal = first["data"]["proposal_id"].clone();
    let cursor = first["next_cursor"].clone();
    assert!(cursor.is_string(), "{first}");

    // the unchanged proposal pages normally
    call["cursor"] = cursor.clone();
    let page = c.call_tool("propose", call.clone()).await?.ok();
    assert_eq!(page["data"]["proposal_id"], proposal);

    // the report's day moves, so every row's date check fails; a cursorless retry refreshes the item
    sqlx::query(
        "update document set collected_at = '2020-01-01T12:00:00Z', reported_at = '2020-01-01T12:00:00Z' where id = $1",
    )
    .bind(w.doc_id)
    .execute(&w.db.pool)
    .await?;
    let mut retry = call.clone();
    if let Some(args) = retry.as_object_mut() {
        args.shift_remove("cursor");
    }
    let refreshed = c.call_tool("propose", retry).await?.ok();
    assert_eq!(refreshed["data"]["proposal_id"], proposal);
    assert_ne!(
        refreshed["data"]["rows"][0], first["data"]["rows"][0],
        "the checks did not change"
    );

    let stale = c.call_tool("propose", call).await?.err();
    assert_eq!(stale["code"], "bad_input", "{stale}");
    Ok(())
}

/// The page and box numbers an agent sends as numeric strings pass the schema; the parser reads
/// them and keeps its own range checks.
#[tokio::test]
async fn numeric_strings_for_page_and_bbox_are_read_as_numbers() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let row = |page: Value, bbox: Value| {
        json!({"profile": "alex", "kind": "observations", "payload": {"doc_id": w.doc_id, "rows": [
            {"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "date": "2026-09-14", "page": page, "bbox": bbox}
        ]}})
    };
    let queued = c
        .call_tool("propose", row(json!("1"), json!(["10", "20", "30.5", "40"])))
        .await?
        .ok();
    assert_eq!(queued["data"]["status"], "queued_for_review", "{queued}");
    let stored = item(&w, queued["data"]["proposal_id"].as_str().unwrap_or_default()).await?;
    assert_eq!(stored["payload"]["payload"]["rows"][0]["page"], 1, "{stored}");
    for (page, bbox, field) in [
        (json!("0"), Value::Null, "page"),
        (json!("one"), Value::Null, "page"),
        (json!(1), json!(["10", "x", "30", "40"]), "bbox"),
    ] {
        let e = c.call_tool("propose", row(page, bbox)).await?.err();
        assert_eq!(e["code"], "bad_input", "{e}");
        assert!(e["message"].as_str().unwrap_or_default().contains(field), "{e}");
    }
    Ok(())
}

/// An observation row may carry the flag the lab printed beside it; an unknown key is still refused.
#[tokio::test]
async fn a_row_with_a_printed_flag_is_queued() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let row = |key: &str| {
        let mut r = json!({"name": "Colesterol LDL", "value": 97, "unit": "mg/dL", "range": "< 90",
                           "date": "2026-09-14", "page": 1});
        r[key] = json!("H");
        json!({"profile": "alex", "kind": "observations", "payload": {"doc_id": w.doc_id, "rows": [r]}})
    };
    let tools = c.list_tools().await?;
    let schema = tools
        .iter()
        .find(|t| t["name"] == "propose")
        .map(|t| t["inputSchema"].to_string())
        .unwrap_or_default();
    assert!(schema.contains("\"flag\""), "flag missing from {schema}");
    let queued = c.call_tool("propose", row("flag")).await?.ok();
    assert_eq!(queued["data"]["status"], "queued_for_review", "{queued}");
    let stored = item(&w, queued["data"]["proposal_id"].as_str().unwrap_or_default()).await?;
    assert_eq!(stored["payload"]["payload"]["rows"][0]["flag"], "H", "{stored}");
    let e = c.call_tool("propose", row("flags")).await?.err();
    assert_eq!(e["code"], "bad_input", "{e}");
    assert!(e["message"].as_str().unwrap_or_default().contains("flags"), "{e}");
    Ok(())
}

/// A unit's UCUM annotation (`{…}`) is the agent's own text: the stored reading goes back wrapped.
#[tokio::test]
async fn a_unit_annotation_comes_back_as_untrusted_text() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let queued = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "observations", "payload": {"doc_id": w.doc_id, "rows": [
                {"name": "Colesterol LDL", "value": "1", "unit": "{synthetic_instruction_text}",
                 "date": "2026-09-14", "page": 1}
            ]}}),
        )
        .await?
        .ok();
    let read_as = &queued["data"]["rows"][0]["read_as"];
    assert_eq!(read_as["trust"], "untrusted_text", "{queued}");
    assert_eq!(read_as["origin"], "agent_note", "{queued}");
    assert!(
        read_as["text"]
            .as_str()
            .is_some_and(|t| t.contains("{synthetic_instruction_text}")),
        "{queued}"
    );
    Ok(())
}

/// Issue 313: an unmapped lab row proposed from a report resolves with that report's lab, so it
/// joins the series the PDF import, corrections and rederive give the same name (`…@labnorte`),
/// never a bare group of its own.
#[tokio::test]
async fn an_unmapped_row_from_a_report_keeps_its_lab_in_the_group() -> R {
    let w = world().await?;
    let doc = format!("doc_2026-09-14_{}", &w.doc_id.simple().to_string()[..8]);
    let payload = json!({"doc_id": doc, "rows": [
        {"name": "Índice Zeta", "value": 12, "unit": "mg/dL", "date": "2026-09-14", "page": 1},
    ]});
    let c = w.connect(&w.tok().await?).await?;
    let env = c
        .call_tool(
            "propose",
            json!({"profile": "alex", "kind": "observations", "payload": payload, "based_on": [doc]}),
        )
        .await?
        .ok();
    let pid = env["data"]["proposal_id"].as_str().unwrap_or_default().to_string();
    let it = item(&w, &pid).await?;
    let mut conn = w.conn().await?;
    let created = review::accept(&mut conn, item_id(&it)?, w.user("alex"), None).await?;
    let group: String = sqlx::query_scalar("select alias_group from observation where id = $1")
        .bind(created[0])
        .fetch_one(&mut *conn)
        .await?;
    assert!(group.ends_with("@labnorte"), "{group}");
    Ok(())
}

/// The value a proposed note names was corrected before a person approved the note: the note goes to the
/// corrected value. It stays on the value it names when the corrected one needs more access (#526).
#[tokio::test]
async fn a_note_approved_after_a_correction_goes_to_the_corrected_value() -> R {
    use ownhealth_core::observations::{CommitOptions, commit_observation, supersede_observation};

    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let alex = w.pid("alex");
    let src = SrcRef::New(manual(alex));
    for (group, sensitive) in [("synthetic_open_fix", false), ("synthetic_private_fix", true)] {
        let value = |value: &str| obs("Synthetic marker", value, Some("mg/dL"), group, None, "2024-03-02");
        let mut conn = w.conn().await?;
        let old = commit_observation(&mut conn, &value("7").model(alex)?, &src, CommitOptions::new("person")).await?;
        let queued = c
            .call_tool(
                "propose",
                json!({"profile": "alex", "kind": "note",
                       "payload": {"text": "Synthetic waiting note", "attach_to": old.src_id}}),
            )
            .await?
            .ok();
        assert_eq!(queued["data"]["checks"][0]["ok"], true, "{queued}");
        let fixed = if sensitive {
            value("8").sensitive("mental_health")
        } else {
            value("8")
        };
        let new = supersede_observation(&mut conn, old.id, &fixed.model(alex)?, &src, "person", "typo", None).await?;
        let waiting = item(&w, queued["data"]["proposal_id"].as_str().unwrap_or_default()).await?;
        let ids = review::accept(&mut conn, item_id(&waiting)?, w.user("alex"), None).await?;
        let saved: (String, Option<String>) = sqlx::query_as("select kind, attach_to from note where id = any($1)")
            .bind(&ids)
            .fetch_one(&mut *conn)
            .await?;
        let on = if sensitive { old.src_id } else { new.src_id };
        assert_eq!(saved, ("journal".to_owned(), Some(on)), "{group}");
    }
    Ok(())
}
