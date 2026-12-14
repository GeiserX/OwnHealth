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
    // the refused value never comes back: the field, the fix and the allowed codes say what to send
    assert!(!e.to_string().contains("breast_cancer"), "{e}");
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
        // a v1 tool no profile of the token may use names its scopes too
        ("get_genome_findings", json!({"profile": "alex"})),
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

    // a grant that may not write and does not read records misses both
    let mut c = w.conn().await?;
    ownhealth_core::access::set_grant(
        &mut c,
        w.user("alex"),
        w.pid("sam"),
        "viewer",
        Some(&scopes(&["read:summary", "write:propose"])),
        None,
        None,
    )
    .await?;
    drop(c);
    let cl = w
        .connect(
            &token(
                &w,
                Tok {
                    profiles: vec!["sam"],
                    ..Tok::default()
                },
            )
            .await?,
        )
        .await?;
    let e = cl
        .call(
            "propose_change",
            json!({"profile": "sam", "request_id": Uuid::new_v4(), "record_kind": "condition",
                   "op": "add", "fields": {"text": "Synthetic"}}),
        )
        .await?
        .err();
    assert_eq!(e["code"], "scope_missing", "{e}");
    assert_eq!(
        e["missing"],
        json!(["read:records", "write access to the profile"]),
        "{e}"
    );
    Ok(())
}

/// A v1 tool that one profile of the token may use and another may not lists what it needs and
/// what the profile misses, as every other scope error does.
#[tokio::test]
async fn a_v1_scope_error_on_one_profile_lists_what_it_needs_and_misses() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    ownhealth_core::access::set_grant(
        &mut c,
        w.user("alex"),
        w.pid("sam"),
        "viewer",
        Some(&scopes(&["read:summary"])),
        None,
        None,
    )
    .await?;
    drop(c);
    let tok = token(
        &w,
        Tok {
            profiles: vec!["alex", "sam"],
            ..Tok::default()
        },
    )
    .await?;
    let e = w
        .connect(&tok)
        .await?
        .call("get_genome_findings", json!({"profile": "sam"}))
        .await?
        .err();
    assert_eq!(e["code"], "scope_missing", "{e}");
    assert_eq!(e["needs"], json!(["read:genome"]), "{e}");
    assert_eq!(e["missing"], json!(["read:genome"]), "{e}");
    Ok(())
}

#[tokio::test]
async fn a_sensitive_scope_error_names_read_sensitive_beside_its_category() -> R {
    let w = world().await?;
    let member = |fields: Value| {
        json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "family_member", "op": "add",
               "fields": fields})
    };
    let sensitive = json!({"relationship": "MTH", "sensitivity": ["mental_health"]});
    let plain = token(
        &w,
        Tok {
            scopes: scopes(&["read:records", "write:propose"]),
            ..Tok::default()
        },
    )
    .await?;
    let e = w
        .connect(&plain)
        .await?
        .call("propose_change", member(sensitive.clone()))
        .await?
        .err();
    assert_eq!(e["code"], "scope_missing", "{e}");
    assert_eq!(e["needs"], json!(["read:records", "read:sensitive"]), "{e}");
    assert_eq!(e["missing"], json!(["read:sensitive"]), "{e}");
    let both = token(
        &w,
        Tok {
            scopes: scopes(&["read:records", "read:sensitive", "write:propose"]),
            ..Tok::default()
        },
    )
    .await?;
    let r = w
        .connect(&both)
        .await?
        .call("propose_change", member(sensitive))
        .await?;
    assert!(!r.is_error, "{}", r.raw);
    Ok(())
}

#[tokio::test]
async fn a_family_member_takes_the_document_handle_any_mode_shows() -> R {
    let w = world().await?;
    let prefix = w.doc_id.simple().to_string()[..8].to_string();
    let cl = w
        .connect(
            &token(
                &w,
                Tok {
                    identity_mode: "minimal",
                    ..Tok::default()
                },
            )
            .await?,
        )
        .await?;
    let attach = |handle: &str| {
        // minimal mode names a profile by its handle or `me`, never by its slug
        json!({"profile": "me", "request_id": Uuid::new_v4(), "record_kind": "family_member", "op": "add",
               "fields": {"relationship": "MTH", "attach_document_ids": [handle]}})
    };
    for handle in [
        format!("doc_redacted_{prefix}"),
        format!("doc_2026-09-14_{prefix}"),
        format!("doc_undated_{prefix}"),
    ] {
        let r = cl.call("propose_change", attach(&handle)).await?;
        assert!(!r.is_error, "{handle}: {}", r.raw);
    }
    let e = cl.call("propose_change", attach("doc_redacted_00000000")).await?.err();
    assert_eq!(e["code"], "unknown", "{e}");
    Ok(())
}

#[tokio::test]
async fn a_family_member_takes_the_record_document_handle() -> R {
    let w = world().await?;
    let t = token(
        &w,
        Tok {
            identity_mode: "pseudonymous",
            ..Tok::default()
        },
    )
    .await?;
    let alex = w.handle(&t, "alex").await?;
    let cl = w.connect(&t).await?;
    // list_records names a record's document by its record handle outside full identity mode
    let listed = cl
        .call("list_records", json!({"profile": alex, "kind": "observation"}))
        .await?
        .ok();
    let handle = listed["data"]["records"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["fields"]["document_id"].as_str())
        .find(|h| h.starts_with("record_document_"))
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("no record names its document"))?;
    let r = cl
        .call(
            "propose_change",
            json!({"profile": alex, "request_id": Uuid::new_v4(), "record_kind": "family_member", "op": "add",
                   "fields": {"relationship": "MTH", "attach_document_ids": [handle]}}),
        )
        .await?;
    assert!(!r.is_error, "{}", r.raw);
    Ok(())
}

#[tokio::test]
async fn a_family_member_takes_a_document_id_only_in_full_identity_mode() -> R {
    let w = world().await?;
    let attach = |profile: &str, id: String| {
        json!({"profile": profile, "request_id": Uuid::new_v4(), "record_kind": "family_member", "op": "add",
               "fields": {"relationship": "MTH", "attach_document_ids": [id]}})
    };
    let full = w.connect(&token(&w, Tok::default()).await?).await?;
    let r = full
        .call("propose_change", attach("alex", w.doc_id.to_string()))
        .await?;
    assert!(!r.is_error, "{}", r.raw);
    // the other modes never hand out a document id, so one must not tell an existing document from a missing one
    for mode in ["pseudonymous", "minimal"] {
        let t = token(
            &w,
            Tok {
                identity_mode: mode,
                ..Tok::default()
            },
        )
        .await?;
        let alex = w.handle(&t, "alex").await?;
        let cl = w.connect(&t).await?;
        let existing = cl
            .call("propose_change", attach(&alex, w.doc_id.to_string()))
            .await?
            .err();
        let missing = cl
            .call("propose_change", attach(&alex, Uuid::new_v4().to_string()))
            .await?
            .err();
        assert_eq!(existing["code"], "unknown", "{mode}: {existing}");
        assert_eq!(existing, missing, "{mode}");
    }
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
    for kind in ["condition", "appointment", "supplement_plan"] {
        let e = cl
            .call("list_records", json!({"profile": "alex", "kind": kind, "query": "ldl"}))
            .await?
            .err();
        assert_eq!(e["code"], "bad_input", "{kind}: {e}");
        assert!(
            e["message"].as_str().unwrap_or_default().contains("query"),
            "{kind}: {e}"
        );
    }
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

    // a reader of lab reports without read:records sees the files; other documents stay withheld
    let labs_only = token(
        &w,
        Tok {
            scopes: scopes(&["read:summary", "read:labs"]),
            ..Tok::default()
        },
    )
    .await?;
    let labs_cl = w.connect(&labs_only).await?;
    let env = labs_cl
        .call("get_timeline", json!({"profile": "alex", "kinds": ["document"]}))
        .await?
        .ok();
    assert!(docs(&env).iter().any(|d| d.ends_with(&prefix)), "{env}");
    assert!(
        strs(&env["withheld"]["by_scope"]).contains(&"records".to_string()),
        "{env}"
    );

    // a sensitive lab report shows only with read:sensitive
    let mut c = w.conn().await?;
    let o = obs("PHQ-9", "7", Some("{score}"), "phq9", Some("44261-6"), "2026-09-14")
        .sensitive("mental_health")
        .doc(w.doc_id);
    add_obs(
        &mut c,
        w.pid("alex"),
        o,
        Some(region(w.pid("alex"), w.doc_id, w.boxes[0])),
    )
    .await?;
    drop(c);
    let env = labs_cl
        .call("get_timeline", json!({"profile": "alex", "kinds": ["document"]}))
        .await?
        .ok();
    assert!(!docs(&env).iter().any(|d| d.ends_with(&prefix)), "{env}");
    let env = cl
        .call("get_timeline", json!({"profile": "alex", "kinds": ["document"]}))
        .await?
        .ok();
    assert!(docs(&env).iter().any(|d| d.ends_with(&prefix)), "{env}");
    Ok(())
}

#[tokio::test]
async fn a_minimal_timeline_audits_the_documents_it_shows() -> R {
    let w = world().await?;
    let tok = token(
        &w,
        Tok {
            identity_mode: "minimal",
            ..Tok::default()
        },
    )
    .await?;
    let prefix = w.doc_id.simple().to_string()[..8].to_string();
    let env = w
        .connect(&tok)
        .await?
        .call("get_timeline", json!({"profile": "me", "kinds": ["document"]}))
        .await?
        .ok();
    // the dated handle reaches the agent with its date taken out
    let shown = format!("doc_redacted_{prefix}");
    assert!(
        env["data"]["events"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|e| e["record_id"] == shown.as_str()),
        "{env}"
    );
    let token_id = w.token_id(&tok).await?;
    let ids: Option<Vec<String>> = sqlx::query_scalar(
        "select resource_ids from audit_event where token_id = $1 and tool = 'get_timeline' order by id desc limit 1",
    )
    .bind(token_id)
    .fetch_one(&w.db.pool)
    .await?;
    assert!(
        ids.unwrap_or_default().contains(&w.doc_id.to_string()),
        "the audit names the document the timeline returned"
    );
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

#[tokio::test]
async fn a_stored_loinc_with_its_prefix_matches_the_bare_code() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    // a reviewed import can keep the code as it arrived
    add_obs(
        &mut c,
        w.pid("alex"),
        obs(
            "Colesterol total",
            "190",
            Some("mg/dL"),
            "chol_total",
            Some("LOINC:2093-3"),
            "2026-10-02",
        ),
        None,
    )
    .await?;
    drop(c);
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    for code in ["2093-3", "LOINC:2093-3"] {
        let l = cl
            .call(
                "list_records",
                json!({"profile": "alex", "kind": "observation", "loinc": code}),
            )
            .await?
            .ok();
        let records = l["data"]["records"].as_array().cloned().unwrap_or_default();
        assert_eq!(records.len(), 1, "{code}: {l}");
        // the stored code is shown as stored
        assert_eq!(records[0]["fields"]["loinc"]["text"], "LOINC:2093-3", "{l}");
        let s = cl
            .call(
                "search_observations",
                json!({"profile": "alex", "loinc": code, "detail": "full"}),
            )
            .await?
            .ok();
        assert!(
            s["data"]["results"].as_array().is_some_and(|r| !r.is_empty()),
            "{code}: {s}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_loinc_code_is_read_with_the_whitespace_its_schema_allows() -> R {
    let w = world().await?;
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    let request_id = Uuid::new_v4();
    let systolic = |loinc: &str| {
        json!({"profile": "alex", "request_id": request_id, "record_kind": "observation", "op": "add",
               "fields": {"name": "Systolic", "value": "124", "unit": "mm[Hg]", "category": "vital",
                          "loinc": loinc, "timing": {"effective_at": "2026-11-01T08:15:00+01:00"}}})
    };
    let first = cl.call("propose_change", systolic("8480-6\u{feff}")).await?;
    assert!(!first.is_error, "{}", first.raw);
    let stored: Value = sqlx::query_scalar(
        "select payload->'draft'->'fields'->'loinc' from review_item where kind = 'mcp_change' and profile_id = $1",
    )
    .bind(w.pid("alex"))
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!(stored, json!("8480-6"));
    // the same request with the bare code is the same change
    let again = cl.call("propose_change", systolic("8480-6")).await?;
    assert!(!again.is_error, "{}", again.raw);
    assert_eq!(again.ok()["data"], first.ok()["data"]);
    Ok(())
}

/// The examples the observation `value` field gives, as quoted in its description.
fn value_examples(schema: &Value, out: &mut Vec<String>) {
    match schema {
        Value::Object(m) => {
            if let Some(d) = m.get("description").and_then(Value::as_str)
                && d.starts_with("The value as printed")
            {
                #[allow(clippy::unwrap_used)]
                let quoted = regex::Regex::new(r#""([^"]+)""#).unwrap();
                out.extend(quoted.captures_iter(d).map(|c| c[1].to_string()));
            }
            m.values().for_each(|v| value_examples(v, out));
        }
        Value::Array(a) => a.iter().for_each(|v| value_examples(v, out)),
        _ => {}
    }
}

#[tokio::test]
async fn every_value_the_observation_schema_shows_enters_review() -> R {
    let w = world().await?;
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    let tools = cl.list_tools().await?;
    let mut examples = Vec::new();
    value_examples(&tool(&tools, "propose_change")["inputSchema"], &mut examples);
    assert!(!examples.is_empty(), "the value field shows examples");
    for value in examples {
        let r = cl
            .call(
                "propose_change",
                json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "observation", "op": "add",
                       "fields": {"name": "Systolic", "value": value, "unit": "mm[Hg]", "category": "vital",
                                  "loinc": "8480-6", "timing": {"date": "2026-11-01"}}}),
            )
            .await?;
        assert!(!r.is_error, "{value}: {}", r.raw);
    }
    Ok(())
}

#[tokio::test]
async fn propose_change_sends_family_targets_to_the_family_history_tool() -> R {
    let w = world().await?;
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    let tools = cl.list_tools().await?;
    let change = tool(&tools, "propose_change")["description"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(change.contains("get_family_history"), "{change}");
    assert!(change.contains("members") && change.contains("pedigree"), "{change}");
    // list_records does not list family history, so it cannot be where those ids come from
    for kind in ["family_member", "family_edge"] {
        let e = cl
            .call("list_records", json!({"profile": "alex", "kind": kind}))
            .await?
            .err();
        assert_eq!(e["code"], "bad_input", "{kind}: {e}");
    }
    Ok(())
}

#[tokio::test]
async fn a_document_handle_two_documents_share_names_neither() -> R {
    let w = world().await?;
    let cl = w.connect(&token(&w, Tok::default()).await?).await?;
    let prefix = w.doc_id.simple().to_string()[..8].to_string();
    let handle = format!("doc_redacted_{prefix}");
    let context = |text: &'static str| {
        let cl = &cl;
        let handle = handle.clone();
        let pool = w.db.pool.clone();
        let pid = w.pid("alex");
        async move {
            let r = cl
                .call(
                    "propose",
                    json!({"profile": "alex", "kind": "note", "based_on": [handle], "payload": {"text": text}}),
                )
                .await?;
            assert!(!r.is_error, "{}", r.raw);
            let docs: Option<Vec<Uuid>> = sqlx::query_scalar(
                "select context_documents from review_item where kind = 'agent_proposal' and profile_id = $1 \
                 and payload->'payload'->>'text' = $2",
            )
            .bind(pid)
            .bind(text)
            .fetch_one(&pool)
            .await?;
            anyhow::Ok(docs.unwrap_or_default())
        }
    };
    // one document behind the handle: the proposal names it
    assert_eq!(context("Synthetic note one.").await?, vec![w.doc_id]);
    // a second active document of the same profile whose id starts with the same 8 digits
    let twin = Uuid::parse_str(&format!("{prefix}-ffff-4fff-bfff-ffffffffffff"))?;
    sqlx::query(
        "insert into document select (jsonb_populate_record(null::document, to_jsonb(d) \
         || jsonb_build_object('id', $2::uuid, 'created_at', now() + interval '1 minute', \
         'blob_sha256', encode(sha256(convert_to($2::text, 'UTF8')), 'hex')))).* \
         from document d where id = $1",
    )
    .bind(w.doc_id)
    .bind(twin)
    .execute(&w.db.pool)
    .await?;
    // the handle no longer names one document, so the proposal names neither
    assert_eq!(context("Synthetic note two.").await?, Vec::<Uuid>::new());
    Ok(())
}

#[tokio::test]
async fn a_document_handle_counts_only_documents_the_caller_may_read() -> R {
    let w = world().await?;
    let tok = token(
        &w,
        Tok {
            scopes: without(&["read:sensitive"]),
            ..Tok::default()
        },
    )
    .await?;
    let cl = w.connect(&tok).await?;
    let prefix = w.doc_id.simple().to_string()[..8].to_string();
    // a sensitive document of the same profile whose id starts with the same 8 digits
    let twin = Uuid::parse_str(&format!("{prefix}-eeee-4eee-beee-eeeeeeeeeeee"))?;
    sqlx::query(
        "insert into document select (jsonb_populate_record(null::document, to_jsonb(d) \
         || jsonb_build_object('id', $2::uuid, 'created_at', now() + interval '1 minute', \
         'flags', jsonb_build_object('sensitive', true), \
         'blob_sha256', encode(sha256(convert_to($2::text, 'UTF8')), 'hex')))).* \
         from document d where id = $1",
    )
    .bind(w.doc_id)
    .bind(twin)
    .execute(&w.db.pool)
    .await?;
    let text = "Synthetic note on the ordinary report.";
    let r = cl
        .call(
            "propose",
            json!({"profile": "alex", "kind": "note", "based_on": [format!("doc_redacted_{prefix}")],
                   "payload": {"text": text}}),
        )
        .await?;
    assert!(!r.is_error, "{}", r.raw);
    let docs: Option<Vec<Uuid>> = sqlx::query_scalar(
        "select context_documents from review_item where kind = 'agent_proposal' and profile_id = $1 \
         and payload->'payload'->>'text' = $2",
    )
    .bind(w.pid("alex"))
    .bind(text)
    .fetch_one(&w.db.pool)
    .await?;
    // the only document this token may read behind the handle is the ordinary one
    assert_eq!(docs.unwrap_or_default(), vec![w.doc_id]);
    Ok(())
}

#[tokio::test]
async fn a_scope_error_names_only_the_scopes_the_token_lacks() -> R {
    let w = world().await?;
    let tok = token(
        &w,
        Tok {
            scopes: without(&["read:genome_raw"]),
            ..Tok::default()
        },
    )
    .await?;
    let e = w
        .connect(&tok)
        .await?
        .call("lookup_variant", json!({"profile": "alex", "rsid": "rs1800562"}))
        .await?
        .err();
    assert_eq!(e["code"], "scope_missing", "{e}");
    assert_eq!(e["missing"], json!(["one of read:genome_raw"]), "{e}");
    Ok(())
}

#[tokio::test]
async fn finding_proposals_point_to_a_note_whatever_the_scopes() -> R {
    // a finding status cannot be applied from a proposal, so even a token without read:genome is told
    // the route that works instead of a scope it would add for nothing
    let w = world().await?;
    let tok = w.tok_scopes(scopes(&["write:propose", "read:records"])).await?;
    let e = w
        .connect(&tok)
        .await?
        .call(
            "propose",
            json!({
                "profile": "alex", "kind": "finding_status",
                "payload": {"finding_id": "f_1234", "verification": "confirmed", "reason": "Synthetic review"}
            }),
        )
        .await?
        .err();
    assert_eq!(e["code"], "bad_input", "{e}");
    assert!(e.to_string().contains("kind note"), "{e}");
    Ok(())
}

#[tokio::test]
async fn required_fields_name_the_missing_property() -> R {
    let w = world().await?;
    let cl = w.connect(&w.tok().await?).await?;
    let e = cl.call("list_records", json!({"profile": "alex"})).await?.err();
    assert_eq!(e["field"], "kind", "{e}");
    let e = cl
        .call(
            "propose_change",
            json!({
                "profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "condition", "op": "correct",
                "target": {"id": Uuid::new_v4()}, "reason": "Synthetic correction", "fields": {"text": "Synthetic"}
            }),
        )
        .await?
        .err();
    assert_eq!(e["field"], "target.version", "{e}");
    Ok(())
}

#[tokio::test]
async fn page_scope_requirements_do_not_repeat_a_required_alternative() -> R {
    let w = world().await?;
    let tok = w.tok_scopes(without(&["write:propose"])).await?;
    let e = w
        .connect(&tok)
        .await?
        .call(
            "get_document_page",
            json!({"doc_id": "doc_undated_12345678", "page": 1}),
        )
        .await?
        .err();
    assert_eq!(e["needs"], json!(["read:documents_text", "write:propose"]), "{e}");
    assert_eq!(e["missing"], json!(["write:propose"]), "{e}");
    Ok(())
}

#[tokio::test]
async fn resolved_codes_round_trip_once_per_loinc() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    for (day, code) in [("2025-01-01", "LOINC:2093-3"), ("2025-02-01", "2093-3")] {
        add_obs(
            &mut c,
            w.pid("alex"),
            obs("Colesterol total", "190", Some("mg/dL"), "chol_total", Some(code), day),
            None,
        )
        .await?;
    }
    drop(c);
    let cl = w.connect(&w.tok().await?).await?;
    let r = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "2093-3", "detail": "full"}),
        )
        .await?
        .ok();
    assert_eq!(r["data"]["resolved"]["codes"], json!(["LOINC:2093-3"]));
    let rows = r["data"]["results"].as_array().expect("results");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["code"] == "LOINC:2093-3"), "{rows:?}");
    Ok(())
}
