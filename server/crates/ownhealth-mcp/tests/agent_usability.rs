//! What an agent needs to use the MCP tools without guessing: errors that name the field and the
//! accepted values, scope errors that name the scope, one LOINC form everywhere, record ids on
//! search results, filters on list_records, lab report files on the timeline, and write tools whose
//! descriptions say which one to use.

mod common;

use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

/// A token with every scope and no rate limit in the way of a long walk.
async fn token(w: &World, t: Tok) -> anyhow::Result<String> {
    let tok = w.token(t).await?;
    w.set_limit(&tok, "rate_per_min", 1_000_000).await?;
    Ok(tok)
}

fn tool<'a>(tools: &'a [Value], name: &str) -> &'a Value {
    tools.iter().find(|t| t["name"] == name).expect("listed tool")
}

#[tokio::test]
async fn propose_change_errors_name_the_field_and_the_accepted_codes() -> R {
    let w = world().await?;
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    let tools = cl.list_tools().await?;
    let schema = tool(&tools, "propose_change")["inputSchema"].to_string();
    assert!(schema.contains("cancer_breast"), "condition codes are listed");
    assert!(schema.contains("cancer_breast = breast cancer"), "each code is named");
    assert!(schema.contains("\"MTH\""), "relationship codes are listed");

    let mother = |condition: &str| {
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "family_member", "op": "add",
               "fields": {"relationship": "MTH", "conditions": [{"condition_kind": condition, "onset_age": 52}]}})
    };
    let e = cl.call("propose_change", mother("breast_cancer")).await?.err();
    assert_eq!(e["code"], "bad_input", "{e}");
    let message = e["message"].as_str().unwrap_or_default();
    assert!(message.contains("fields.conditions.0.condition_kind"), "{e}");
    assert!(message.contains("breast_cancer"), "{e}");
    assert!(e["fix"].as_str().unwrap_or_default().contains("cancer_breast"), "{e}");
    assert!(
        e["allowed"]
            .as_array()
            .is_some_and(|a| a.contains(&json!("cancer_breast"))),
        "{e}"
    );
    let ok = cl.call("propose_change", mother("cancer_breast")).await?;
    assert!(!ok.is_error, "{}", ok.raw);

    let e = cl
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "family_member", "op": "add",
                   "fields": {"relationship": "mother"}}),
        )
        .await?
        .err();
    assert!(
        e["message"]
            .as_str()
            .unwrap_or_default()
            .contains("fields.relationship"),
        "{e}"
    );
    assert!(
        e["allowed"].as_array().is_some_and(|a| a.contains(&json!("MTH"))),
        "{e}"
    );

    // a number where the schema takes the printed text
    let e = cl
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "add",
                   "fields": {"name": "Systolic", "value": 124, "unit": "mm[Hg]", "category": "vital",
                              "timing": {"date": "2026-11-01"}}}),
        )
        .await?
        .err();
    assert!(
        e["message"].as_str().unwrap_or_default().contains("fields.value"),
        "{e}"
    );
    Ok(())
}

#[tokio::test]
async fn scope_errors_name_what_is_missing() -> R {
    let w = world().await?;
    let tok = token(
        &w,
        Tok {
            scopes: scopes(&["read:summary"]),
            ..Tok::default()
        },
    )
    .await?;
    let cl = w.connect(&tok).await?;
    for (name, args) in [
        ("list_records", json!({"profile": "alex", "kind": "observation"})),
        ("get_timeline", json!({"profile": "alex"})),
        (
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "condition",
                                   "op": "add", "fields": {"text": "Synthetic"}}),
        ),
    ] {
        let e = cl.call(name, args).await?.err();
        assert_eq!(e["code"], "scope_missing", "{name}: {e}");
        let missing = e["missing"].as_array().cloned().unwrap_or_default();
        assert!(!missing.is_empty(), "{name}: {e}");
        for scope in &missing {
            let scope = scope.as_str().unwrap_or_default();
            assert!(e["message"].as_str().unwrap_or_default().contains(scope), "{name}: {e}");
        }
    }
    let e = cl
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "condition",
                                         "op": "add", "fields": {"text": "Synthetic"}}),
        )
        .await?
        .err();
    assert!(
        e["message"].as_str().unwrap_or_default().contains("write:propose"),
        "{e}"
    );

    // the per-kind check inside a tool the token can use
    let tok = token(
        &w,
        Tok {
            scopes: scopes(&["read:labs"]),
            ..Tok::default()
        },
    )
    .await?;
    let cl = w.connect(&tok).await?;
    let e = cl
        .call("list_records", json!({"profile": "alex", "kind": "condition"}))
        .await?
        .err();
    assert_eq!(e["code"], "scope_missing", "{e}");
    assert_eq!(e["missing"], json!(["read:records"]), "{e}");
    Ok(())
}

#[tokio::test]
async fn every_tool_takes_a_loinc_code_with_or_without_its_prefix() -> R {
    let w = world().await?;
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    let bare = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "13457-7", "detail": "full"}),
        )
        .await?
        .ok();
    for code in ["LOINC:13457-7", "loinc:13457-7", " 13457-7 "] {
        let r = cl
            .call(
                "search_observations",
                json!({"profile": "alex", "loinc": code, "detail": "full"}),
            )
            .await?
            .ok();
        assert_eq!(r["data"]["results"], bare["data"]["results"], "{code}");
        let t = cl
            .call("get_trend", json!({"profile": "alex", "code": code}))
            .await?
            .ok();
        assert!(
            t["data"]["points"].as_array().is_some_and(|p| !p.is_empty()),
            "{code}: {t}"
        );
        let l = cl
            .call(
                "list_records",
                json!({"profile": "alex", "kind": "observation", "loinc": code}),
            )
            .await?
            .ok();
        let records = l["data"]["records"].as_array().cloned().unwrap_or_default();
        assert!(!records.is_empty(), "{code}: {l}");
        assert!(records.iter().all(|r| r["fields"]["loinc"]["text"] == "13457-7"), "{l}");
    }
    let r = cl
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "add",
                   "fields": {"name": "Systolic", "value": "124", "unit": "mm[Hg]", "category": "vital",
                              "loinc": "LOINC:8480-6", "timing": {"effective_at": "2026-11-01T08:15:00+01:00"}}}),
        )
        .await?;
    assert!(!r.is_error, "{}", r.raw);
    let stored: Value = sqlx::query_scalar(
        "select payload->'draft'->'fields'->'loinc' from review_item where kind = 'mcp_change' and profile_id = $1",
    )
    .bind(w.pid("alex"))
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!(stored, json!("8480-6"));
    Ok(())
}

#[tokio::test]
async fn a_search_result_carries_the_record_id_and_version_list_records_takes() -> R {
    let w = world().await?;
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    let found = cl
        .call("search_observations", json!({"profile": "alex", "query": "Vitamina D"}))
        .await?
        .ok();
    let row = &found["data"]["results"][0];
    let id = row["id"].as_str().expect("record id").to_string();
    let listed = cl
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "observation", "id": id}),
        )
        .await?
        .ok();
    let record = &listed["data"]["records"][0];
    assert_eq!(record["version"], row["version"], "{found}\n{listed}");
    assert_eq!(record["src"], row["src"]);

    // the record can be corrected straight from the search result
    let fix = cl
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "correct",
                   "target": {"id": row["id"], "version": row["version"]}, "reason": "Synthetic typo",
                   "fields": {"value": "25"}}),
        )
        .await?;
    assert!(!fix.is_error, "{}", fix.raw);

    let query = cl
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "observation", "query": "ldl"}),
        )
        .await?
        .ok();
    let names: Vec<_> = query["data"]["records"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| r["fields"]["name"]["text"].as_str().unwrap_or_default().to_lowercase())
        .collect();
    assert!(
        !names.is_empty() && names.iter().all(|n| n.contains("ldl")),
        "{names:?}"
    );
    let e = cl
        .call(
            "list_records",
            json!({"profile": "alex", "kind": "condition", "query": "ldl"}),
        )
        .await?
        .err();
    assert_eq!(e["code"], "bad_input", "{e}");
    assert!(e["message"].as_str().unwrap_or_default().contains("query"), "{e}");
    Ok(())
}

#[tokio::test]
async fn the_timeline_lists_lab_report_files_to_readers_of_lab_reports() -> R {
    let w = world().await?;
    w.exec(&format!(
        "update document set doc_type = 'lab_report' where id = '{}'",
        w.doc_id
    ))
    .await?;
    let prefix = w.doc_id.simple().to_string()[..8].to_string();
    let docs = |env: &Value| -> Vec<String> {
        env["data"]["events"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["record_id"].as_str().map(str::to_owned))
            .collect()
    };
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    let env = cl
        .call("get_timeline", json!({"profile": "alex", "kinds": ["document"]}))
        .await?
        .ok();
    assert!(docs(&env).iter().any(|d| d.ends_with(&prefix)), "{env}");
    assert_eq!(env["data"]["events"][0]["label"], "Lab report file", "{env}");

    let records_only = token(
        &w,
        Tok {
            scopes: scopes(&["read:records"]),
            ..Tok::default()
        },
    )
    .await?;
    let env = w
        .connect(&records_only)
        .await?
        .call("get_timeline", json!({"profile": "alex", "kinds": ["document"]}))
        .await?
        .ok();
    assert!(!docs(&env).iter().any(|d| d.ends_with(&prefix)), "{env}");
    Ok(())
}

#[tokio::test]
async fn the_two_write_tools_say_which_is_for_what() -> R {
    let w = world().await?;
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    let tools = cl.list_tools().await?;
    let propose = tool(&tools, "propose")["description"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let change = tool(&tools, "propose_change")["description"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!propose.contains("The only way to write"), "{propose}");
    assert!(propose.contains("propose_change"), "{propose}");
    assert!(change.contains("propose"), "{change}");
    let r = cl
        .call(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "condition", "op": "add",
                   "fields": {"text": "Synthetic sprain"}}),
        )
        .await?
        .ok();
    assert_eq!(
        r["limitations"],
        json!(["Nothing is saved until a person confirms it in the review queue."]),
        "{r}"
    );
    Ok(())
}
