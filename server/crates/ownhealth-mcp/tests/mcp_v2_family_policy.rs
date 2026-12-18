//! Disclosure and review-lifecycle tests for MCP v2 family history (`get_family_history`,
//! `propose_change` for `family_member` and `family_edge`).

mod common;

use anyhow::Context;
use common::*;
use ownhealth_core::access::Principal;
use ownhealth_core::family::{self, EdgeIn, FamilyCondition, MemberIn};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_mcp::tools::{Fail, change};
use serde_json::{Value, json};
use uuid::Uuid;

fn manual_src(profile_id: Uuid) -> SrcRef {
    SrcRef::New(SrcIn {
        profile_id: Some(profile_id),
        ..SrcIn::new("manual")
    })
}

async fn seed_visible_branch(w: &World, pid: Uuid) -> anyhow::Result<(Uuid, String, Uuid, String)> {
    let mut tx = w.db.pool.begin().await?;
    let mut mother = MemberIn::new(pid, "MTH");
    mother.display_name = Some("Elena Synthetic".into());
    mother.born_year = Some(1962);
    mother.conditions = vec![FamilyCondition {
        kind: "cancer_breast".into(),
        text: Some("Left ductal".into()),
        code_system: None,
        code: None,
        onset_age: Some(42),
        onset_approx: false,
        ..FamilyCondition::default()
    }];
    let m = family::add(&mut tx, &mother, &manual_src(pid), "person", None, None).await?;
    let e = family::add_edge(
        &mut tx,
        &EdgeIn {
            profile_id: pid,
            from_member_id: m.id,
            to_member_id: None,
            relationship: family::EDGE_PARENT_OF.into(),
        },
        &manual_src(pid),
        "person",
        None,
    )
    .await?;
    tx.commit().await?;
    Ok((m.id, m.src_id, e.id, e.src_id))
}

async fn seed_sensitive_branch(w: &World, pid: Uuid, child_id: Uuid) -> anyhow::Result<(Uuid, String, Uuid, String)> {
    let mut tx = w.db.pool.begin().await?;
    let mut gm = MemberIn::new(pid, "MGRMTH");
    gm.display_name = Some("Hidden Ancestor".into());
    gm.born_year = Some(1935);
    gm.sensitivity = vec!["mental_health".into()];
    gm.conditions = vec![FamilyCondition {
        kind: "cancer_ovary".into(),
        text: None,
        code_system: None,
        code: None,
        onset_age: Some(58),
        onset_approx: false,
        ..FamilyCondition::default()
    }];
    let m = family::add(&mut tx, &gm, &manual_src(pid), "person", None, None).await?;
    let e = family::add_edge(
        &mut tx,
        &EdgeIn {
            profile_id: pid,
            from_member_id: m.id,
            to_member_id: Some(child_id),
            relationship: family::EDGE_PARENT_OF.into(),
        },
        &manual_src(pid),
        "person",
        None,
    )
    .await?;
    tx.commit().await?;
    Ok((m.id, m.src_id, e.id, e.src_id))
}

#[tokio::test]
async fn token_without_read_sensitive_cannot_detect_hidden_relatives_or_edges() -> anyhow::Result<()> {
    let w = world().await?;
    let pid = w.pid("alex");
    let (mother_id, _, _, _) = seed_visible_branch(&w, pid).await?;

    let no_sens_tok = w
        .token(Tok {
            scopes: scopes(&["read:records", "write:propose"]),
            profiles: vec!["alex"],
            ..Tok::default()
        })
        .await?;
    let with_sens_tok = w
        .token(Tok {
            scopes: scopes(&["read:records", "read:sensitive", "write:propose"]),
            profiles: vec!["alex"],
            ..Tok::default()
        })
        .await?;
    let no_sens = w.connect(&no_sens_tok).await?;
    let with_sens = w.connect(&with_sens_tok).await?;

    // Baseline responses BEFORE any sensitive relative or edge exists.
    let before_members = no_sens
        .call("get_family_history", json!({"profile": "alex", "view": "members"}))
        .await?
        .ok();
    let before_pedigree = no_sens
        .call("get_family_history", json!({"profile": "alex", "view": "pedigree"}))
        .await?
        .ok();
    let before_patterns = no_sens
        .call("get_family_history", json!({"profile": "alex", "view": "patterns"}))
        .await?
        .ok();
    let before_edge_write = no_sens
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "11111111-1111-4111-8111-111111111101",
                "record_kind": "family_edge",
                "op": "add",
                "fields": {"from_id": mother_id, "to_id": "alex", "relationship": "parent_of"}
            }),
        )
        .await?
        .err();
    assert_eq!(before_edge_write["code"], "scope_missing");

    // Now add a sensitive relative and a parent_of edge touching that sensitive relative.
    let (sens_id, sens_src, _sens_edge_id, sens_edge_src) = seed_sensitive_branch(&w, pid, mother_id).await?;

    // Caller WITHOUT read:sensitive must get identical answers, counts, and withheld maps.
    let after_members = no_sens
        .call("get_family_history", json!({"profile": "alex", "view": "members"}))
        .await?
        .ok();
    let after_pedigree = no_sens
        .call("get_family_history", json!({"profile": "alex", "view": "pedigree"}))
        .await?
        .ok();
    let after_patterns = no_sens
        .call("get_family_history", json!({"profile": "alex", "view": "patterns"}))
        .await?
        .ok();

    assert_eq!(before_members["data"], after_members["data"]);
    assert_eq!(before_members["withheld"], after_members["withheld"]);
    assert_eq!(before_pedigree["data"], after_pedigree["data"]);
    assert_eq!(before_pedigree["withheld"], after_pedigree["withheld"]);
    assert_eq!(before_patterns["data"], after_patterns["data"]);
    assert_eq!(before_patterns["withheld"], after_patterns["withheld"]);
    assert!(!after_members.to_string().contains("Hidden Ancestor"));
    assert!(!after_pedigree.to_string().contains(&sens_id.to_string()));

    // Direct ID lookup for sensitive relative vs nonexistent UUID: identical unknown error.
    let fake_id = Uuid::new_v4();
    let probe_sens = no_sens
        .call(
            "get_family_history",
            json!({"profile": "alex", "view": "members", "id": sens_id}),
        )
        .await?
        .err();
    let probe_fake = no_sens
        .call(
            "get_family_history",
            json!({"profile": "alex", "view": "members", "id": fake_id}),
        )
        .await?
        .err();
    assert_eq!(probe_sens, probe_fake);
    assert_eq!(probe_sens["code"], "unknown");

    // get_source on sensitive member src and sensitive edge src vs nonexistent src: identical unknown error.
    let fake_src = "src_00000000000000000000000000";
    let src_fake = no_sens.call("get_source", json!({"src_id": fake_src})).await?.err();
    let src_sens_member = no_sens.call("get_source", json!({"src_id": sens_src})).await?.err();
    let src_sens_edge = no_sens
        .call("get_source", json!({"src_id": sens_edge_src}))
        .await?
        .err();
    assert_eq!(src_sens_member, src_fake);
    assert_eq!(src_sens_edge, src_fake);
    assert_eq!(src_fake["code"], "unknown");

    // propose_change targeting sensitive relative vs nonexistent UUID: identical unknown error.
    let correct_sens = no_sens
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "11111111-1111-4111-8111-111111111102",
                "record_kind": "family_member",
                "op": "correct",
                "fields": {"deceased": false},
                "target": {"id": sens_id, "version": "version_wrong"},
                "reason": "probe"
            }),
        )
        .await?
        .err();
    let correct_fake = no_sens
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "11111111-1111-4111-8111-111111111103",
                "record_kind": "family_member",
                "op": "correct",
                "fields": {"deceased": false},
                "target": {"id": fake_id, "version": "version_wrong"},
                "reason": "probe"
            }),
        )
        .await?
        .err();
    assert_eq!(correct_sens, correct_fake);
    assert_eq!(correct_sens["code"], "unknown");

    // propose_change citing sensitive relative in based_on vs nonexistent src: identical unknown error.
    let cite_sens = no_sens
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "11111111-1111-4111-8111-111111111104",
                "record_kind": "family_member",
                "op": "add",
                "fields": {"relationship": "FTH"},
                "based_on": [sens_src]
            }),
        )
        .await?
        .err();
    let cite_fake = no_sens
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "11111111-1111-4111-8111-111111111105",
                "record_kind": "family_member",
                "op": "add",
                "fields": {"relationship": "FTH"},
                "based_on": [fake_src]
            }),
        )
        .await?
        .err();
    assert_eq!(cite_sens, cite_fake);
    assert_eq!(cite_sens["code"], "unknown");

    // propose_change for family_edge without read:sensitive still gives identical scope_missing.
    let after_edge_write = no_sens
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "11111111-1111-4111-8111-111111111106",
                "record_kind": "family_edge",
                "op": "add",
                "fields": {"from_id": sens_id, "to_id": mother_id, "relationship": "parent_of"}
            }),
        )
        .await?
        .err();
    assert_eq!(before_edge_write, after_edge_write);

    // Caller WITH read:sensitive sees both relatives and both edges.
    let full_members = with_sens
        .call("get_family_history", json!({"profile": "alex", "view": "members"}))
        .await?
        .ok();
    let full_pedigree = with_sens
        .call("get_family_history", json!({"profile": "alex", "view": "pedigree"}))
        .await?
        .ok();
    assert_eq!(full_members["data"]["items"].as_array().map(Vec::len), Some(2));
    assert_eq!(full_pedigree["data"]["items"].as_array().map(Vec::len), Some(2));
    let src_ok = with_sens
        .call("get_source", json!({"src_id": sens_edge_src}))
        .await?
        .ok();
    assert_eq!(src_ok["data"]["src_id"], sens_edge_src);
    assert_eq!(src_ok["data"]["fact"]["table"], "family_edge");
    Ok(())
}

#[tokio::test]
async fn family_edge_rejects_cycles_and_self_edges() -> anyhow::Result<()> {
    let w = world().await?;
    let pid = w.pid("alex");
    let (mother_id, _, _, _) = seed_visible_branch(&w, pid).await?;
    let (gm_id, _, _, _) = seed_sensitive_branch(&w, pid, mother_id).await?;
    let tok = w
        .token(Tok {
            scopes: scopes(&["read:records", "read:sensitive", "write:propose"]),
            profiles: vec!["alex"],
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&tok).await?;

    // Self-edge rejected.
    let self_edge = client
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "22222222-2222-4222-8222-222222222201",
                "record_kind": "family_edge",
                "op": "add",
                "fields": {"from_id": mother_id, "to_id": mother_id, "relationship": "parent_of"}
            }),
        )
        .await?
        .err();
    assert_eq!(self_edge["code"], "bad_input");

    // Cycle (mother -> gm when gm -> mother exists) rejected.
    let cycle_edge = client
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "22222222-2222-4222-8222-222222222202",
                "record_kind": "family_edge",
                "op": "add",
                "fields": {"from_id": mother_id, "to_id": gm_id, "relationship": "parent_of"}
            }),
        )
        .await?
        .err();
    assert_eq!(cycle_edge["code"], "bad_input");
    Ok(())
}

async fn family_view(client: &Client, args: Value) -> anyhow::Result<Value> {
    Ok(client.call("get_family_history", args).await?.ok())
}

fn target(row: &Value) -> Value {
    json!({"id": row["id"], "version": row["version"]})
}

fn member_change(op: &str, row: Option<&Value>, fields: Value) -> Value {
    member_change_on("alex", op, row, fields)
}

/// [`member_change`] on the profile named `profile` (minimal mode takes `me` or a handle only).
fn member_change_on(profile: &str, op: &str, row: Option<&Value>, fields: Value) -> Value {
    let mut args = json!({
        "profile": profile, "record_kind": "family_member", "op": op, "request_id": Uuid::new_v4(),
    });
    if let Some(row) = row {
        args["target"] = target(row);
        args["reason"] = json!("Synthetic review");
    }
    if !fields.is_null() {
        args["fields"] = fields;
    }
    args
}

async fn proposal(client: &Client, args: Value) -> anyhow::Result<Uuid> {
    let answer = client.call("propose_change", args).await?.ok();
    Ok(answer["data"]["proposal_id"].as_str().context("proposal id")?.parse()?)
}

async fn review(w: &World, reviewer: &Principal, id: Uuid) -> anyhow::Result<Result<Vec<Uuid>, Fail>> {
    let mut tx = w.db.pool.begin().await?;
    let result = change::accept_queued(&mut tx, &w.rt, reviewer, id, None).await;
    if result.is_ok() {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(result)
}

#[tokio::test]
async fn member_retract_requires_sensitive_scope_before_lookup() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let (mother_id, _, _, _) = seed_visible_branch(&w, pid).await?;
    let tok = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let client = w.connect(&tok).await?;
    let answer = family_view(&client, json!({"profile": "alex", "id": mother_id})).await?;
    let mother = &answer["data"]["items"][0];
    let before = client
        .call("propose_change", member_change("retract", Some(mother), Value::Null))
        .await?;
    seed_sensitive_branch(&w, pid, mother_id).await?;
    let after = client
        .call("propose_change", member_change("retract", Some(mother), Value::Null))
        .await?;
    let missing = json!({"id": Uuid::new_v4(), "version": mother["version"]});
    let missing = client
        .call("propose_change", member_change("retract", Some(&missing), Value::Null))
        .await?
        .err();
    assert_eq!(after.err()["code"], "scope_missing");
    assert_eq!(before.err(), missing);
    assert_eq!(missing["code"], "scope_missing");
    Ok(())
}

#[tokio::test]
async fn member_retract_requires_a_sensitive_reviewer_for_the_cascade() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let (mother_id, _, _, _) = seed_visible_branch(&w, pid).await?;
    let (_, _, hidden_edge, _) = seed_sensitive_branch(&w, pid, mother_id).await?;
    let client = w.connect(&w.tok().await?).await?;
    let answer = family_view(&client, json!({"profile": "alex", "id": mother_id})).await?;
    let id = proposal(
        &client,
        member_change("retract", Some(&answer["data"]["items"][0]), Value::Null),
    )
    .await?;
    let mut reviewer = Principal::session(w.user("alex"), w.family.household_id);
    reviewer.scopes.remove("read:sensitive");
    assert!(matches!(review(&w, &reviewer, id).await?, Err(Fail::Tool(e)) if e.code == "scope_missing"));
    let sensitive: bool = sqlx::query_scalar("select (payload->>'sensitive')::boolean from review_item where id = $1")
        .bind(id)
        .fetch_one(&w.db.pool)
        .await?;
    assert!(sensitive);

    let mut conn = w.conn().await?;
    assert_eq!(
        family::get_edge(&mut conn, hidden_edge)
            .await?
            .context("hidden edge")?
            .status,
        "current"
    );
    reviewer.scopes.insert("read:sensitive".into());
    assert_eq!(
        review(&w, &reviewer, id).await?.map_err(|e| anyhow::anyhow!("{e:?}"))?,
        [mother_id]
    );
    assert_eq!(
        family::get_edge(&mut conn, hidden_edge)
            .await?
            .context("hidden edge")?
            .status,
        "retracted"
    );
    Ok(())
}

#[tokio::test]
async fn pedigree_gates_edge_sources_before_depth_limiting() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let (mother, _, edge, _) = seed_visible_branch(&w, pid).await?;
    let mut tx = w.db.pool.begin().await?;
    let gm = family::add(
        &mut tx,
        &MemberIn::new(pid, "MGRMTH"),
        &manual_src(pid),
        "person",
        None,
        None,
    )
    .await?;
    // Ordinary endpoints pass the family's SQL sensitivity filter. The shared source gate hides
    // this edge because its provenance requires read:genome.
    family::add_edge(
        &mut tx,
        &EdgeIn {
            profile_id: pid,
            from_member_id: gm.id,
            to_member_id: Some(mother),
            relationship: family::EDGE_PARENT_OF.into(),
        },
        &SrcRef::New(SrcIn {
            profile_id: Some(pid),
            import_ref: Some("synthetic pedigree".into()),
            ..SrcIn::new("genome_facts")
        }),
        "person",
        None,
    )
    .await?;
    tx.commit().await?;
    let tok = w.tok_scopes(scopes(&["read:records"])).await?;
    let client = w.connect(&tok).await?;
    let shallow = family_view(
        &client,
        json!({"profile": "alex", "view": "pedigree", "depth": 1, "limit": 1}),
    )
    .await?;
    let deep = family_view(
        &client,
        json!({"profile": "alex", "view": "pedigree", "depth": 2, "limit": 1}),
    )
    .await?;
    assert_eq!(shallow["withheld"], deep["withheld"]);
    assert_eq!(deep["withheld"]["by_scope"], json!(["genome"]));
    assert_eq!(shallow["data"], deep["data"]);
    assert_eq!(deep["data"]["items"][0]["id"], json!(edge));
    assert!(deep["next_cursor"].is_null() && shallow["next_cursor"].is_null());
    let audit: Vec<Vec<String>> = sqlx::query_scalar(
        "select resource_ids from audit_event where tool = 'get_family_history' and resource_type = 'family_edge'",
    )
    .fetch_all(&w.db.pool)
    .await?;
    assert_eq!(audit, vec![vec![edge.to_string()]; 2]);
    Ok(())
}

async fn cursor_after_disappearing_row(view: &str) -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    // Set IDs at insertion so the old ID-only fallback fails on every run.
    let first_id = Uuid::from_u128(u128::MAX);
    let second_id = Uuid::from_u128(1);
    let mut tx = w.db.pool.begin().await?;
    let mut source = String::new();
    for (id, relationship) in [(first_id, "MTH"), (second_id, "MGRMTH")] {
        let src = ownhealth_core::provenance::ensure_src(&mut tx, &manual_src(pid), Some(pid)).await?;
        sqlx::query(
            "insert into family_member (id, profile_id, relationship, src_id, fhir) values ($1, $2, $3, $4, '{}')",
        )
        .bind(id)
        .bind(pid)
        .bind(relationship)
        .bind(&src)
        .execute(&mut *tx)
        .await?;
        if id == first_id {
            source = src;
        }
    }
    if view == "pedigree" {
        for (id, to) in [(first_id, None), (second_id, Some(first_id))] {
            let src = ownhealth_core::provenance::ensure_src(&mut tx, &manual_src(pid), Some(pid)).await?;
            sqlx::query("insert into family_edge (id, profile_id, from_member_id, to_member_id, src_id) values ($1, $2, $1, $3, $4)")
                .bind(id).bind(pid).bind(to).bind(&src).execute(&mut *tx).await?;
            if id == first_id {
                source = src;
            }
        }
    }
    tx.commit().await?;
    let tok = w.tok_scopes(scopes(&["read:records"])).await?;
    let client = w.connect(&tok).await?;
    let mut args = json!({"profile": "alex", "view": view, "limit": 1});
    let page = family_view(&client, args.clone()).await?;
    assert_eq!(page["data"]["items"][0]["id"], json!(first_id));
    args["cursor"] = page["next_cursor"].clone();
    assert!(args["cursor"].is_string());
    // Provenance is rechecked for every page, independently of the version cutoff.
    sqlx::query("update src set kind = 'genome_facts', import_ref = 'synthetic cursor' where id = $1")
        .bind(source)
        .execute(&w.db.pool)
        .await?;
    let page = family_view(&client, args).await?;
    assert_eq!(page["data"]["items"][0]["id"], json!(second_id));
    assert!(page["next_cursor"].is_null());
    Ok(())
}

#[tokio::test]
async fn members_cursor_keeps_depth_when_previous_row_disappears() -> R {
    cursor_after_disappearing_row("members").await
}

#[tokio::test]
async fn pedigree_cursor_keeps_depth_when_previous_row_disappears() -> R {
    cursor_after_disappearing_row("pedigree").await
}

async fn share(w: &World, relative: &str, category: &str) -> R {
    sqlx::query("insert into family_share (source_profile_id, target_profile_id, categories) values ($1, $2, $3)")
        .bind(w.pid(relative))
        .bind(w.pid("alex"))
        .bind(vec![category])
        .execute(&w.db.pool)
        .await?;
    Ok(())
}

async fn linked_relative(
    w: &World,
    relative: &str,
    relationship: &str,
) -> anyhow::Result<ownhealth_core::observations::Committed> {
    let pid = w.pid("alex");
    let mut member = MemberIn::new(pid, relationship);
    member.display_name = Some("Synthetic linked relative".into());
    member.born_year = Some(1962);
    member.conditions.push(FamilyCondition {
        kind: "cancer_breast".into(),
        text: Some("Synthetic linked condition".into()),
        code_system: None,
        code: None,
        onset_age: Some(42),
        onset_approx: false,
        ..FamilyCondition::default()
    });
    let mut conn = w.conn().await?;
    Ok(family::add(
        &mut conn,
        &member,
        &manual_src(pid),
        "person",
        None,
        Some(w.pid(relative)),
    )
    .await?)
}

async fn cascade_findings(w: &World, n: usize) -> R {
    let mut conn = w.conn().await?;
    let pid = w.pid("sam");
    let dataset = add_dataset(&mut conn, pid).await?;
    for i in 0..n {
        add_finding(
            &mut conn,
            pid,
            dataset,
            &fact_hex(),
            "acmg_sf",
            Some(&format!("TEST_GENE_{i:03}")),
            Finding::default(),
        )
        .await?;
    }
    Ok(())
}

fn hints(page: &Value) -> impl Iterator<Item = &Value> {
    page["data"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["code"].as_str().is_some_and(|c| c.starts_with("hint:")))
}

#[tokio::test]
async fn pattern_cursor_keeps_both_hints_from_the_same_rule() -> R {
    let w = world().await?;
    linked_relative(&w, "sam", "SIS").await?;
    share(&w, "sam", "cascade").await?;
    cascade_findings(&w, 2).await?;
    let client = w.connect(&w.tok().await?).await?;
    let mut args = json!({"profile": "alex", "view": "patterns", "limit": 1});
    let mut titles = std::collections::BTreeSet::new();
    for _ in 0..4 {
        let page = family_view(&client, args.clone()).await?;
        for hint in hints(&page) {
            assert!(titles.insert(hint["text"].as_str().context("hint title")?.to_string()));
        }
        if page["next_cursor"].is_null() {
            break;
        }
        args["cursor"] = page["next_cursor"].clone();
    }
    assert_eq!(titles.len(), 2);
    Ok(())
}

#[tokio::test]
async fn pattern_cursor_pins_hint_evidence_to_the_first_page() -> R {
    let w = world().await?;
    linked_relative(&w, "sam", "SIS").await?;
    share(&w, "sam", "cascade").await?;
    cascade_findings(&w, 2).await?;
    sqlx::query("update family_share set categories = '{cascade,labs}' where source_profile_id = $1")
        .bind(w.pid("sam"))
        .execute(&w.db.pool)
        .await?;
    let client = w.connect(&w.tok().await?).await?;
    let text = |row: &Value| row["text"].as_str().unwrap_or_default().to_string();
    let before = family_view(&client, json!({"profile": "alex", "view": "patterns"})).await?;
    let original: std::collections::BTreeSet<String> = hints(&before).map(text).collect();
    assert_eq!(original.len(), 2);
    let mut args = json!({"profile": "alex", "view": "patterns", "limit": 1});
    let mut seen: Vec<String> = Vec::new();
    for _ in 0..3 {
        let page = family_view(&client, args.clone()).await?;
        args["cursor"] = page["next_cursor"].clone();
        seen.extend(hints(&page).map(text));
        if !seen.is_empty() {
            break;
        }
    }
    assert!(args["cursor"].is_string());
    let mut conn = w.conn().await?;
    add_obs(
        &mut conn,
        w.pid("sam"),
        obs(
            "Synthetic LDL",
            "210",
            Some("mg/dL"),
            "ldl_c",
            Some("13457-7"),
            "2026-01-01",
        ),
        None,
    )
    .await?;
    for _ in 0..4 {
        let page = family_view(&client, args.clone()).await?;
        assert!(hints(&page).all(|row| row["code"] != "hint:lab.ldl_fh"));
        seen.extend(hints(&page).map(text));
        if page["next_cursor"].is_null() {
            break;
        }
        args["cursor"] = page["next_cursor"].clone();
    }
    // The resumed pages carry the remaining original hint exactly once.
    seen.sort();
    assert_eq!(seen, original.into_iter().collect::<Vec<_>>());
    let fresh = family_view(&client, json!({"profile": "alex", "view": "patterns"})).await?;
    assert!(hints(&fresh).any(|row| row["code"] == "hint:lab.ldl_fh"));
    Ok(())
}

#[tokio::test]
async fn shared_pattern_hint_cites_the_consenting_relative() -> R {
    let w = world().await?;
    let other = linked_relative(&w, "carmen", "SIS").await?;
    let sharing = linked_relative(&w, "sam", "SIS").await?;
    cascade_findings(&w, 1).await?;
    let client = w.connect(&w.tok().await?).await?;
    let args = json!({"profile": "alex", "view": "patterns"});
    assert_eq!(hints(&family_view(&client, args.clone()).await?).count(), 0);
    share(&w, "sam", "cascade").await?;
    let page = family_view(&client, args.clone()).await?;
    let hint = hints(&page).next().context("shared hint")?;
    assert_eq!(hint["src"], sharing.src_id);
    assert_eq!(hint["based_on"], json!([sharing.src_id]));
    assert!(!hint.to_string().contains(&other.src_id));
    w.exec("delete from family_share").await?;
    assert_eq!(hints(&family_view(&client, args).await?).count(), 0);
    Ok(())
}

#[tokio::test]
async fn patterns_audit_only_rows_returned_after_budget_cut() -> R {
    let w = world().await?;
    linked_relative(&w, "sam", "SIS").await?;
    share(&w, "sam", "cascade").await?;
    cascade_findings(&w, 90).await?;
    let client = w.connect(&w.tok().await?).await?;
    let page = family_view(&client, json!({"profile": "alex", "view": "patterns", "limit": 100})).await?;
    assert_eq!(page["budget"]["truncated"], true);
    let codes: Vec<&str> = page["data"]["items"]
        .as_array()
        .context("patterns page")?
        .iter()
        .filter_map(|row| row["code"].as_str())
        .collect();
    let audited: Vec<String> = sqlx::query_scalar(
        "select resource_ids from audit_event where tool = 'get_family_history' and resource_type = 'family_pattern'",
    )
    .fetch_one(&w.db.pool)
    .await?;
    assert_eq!(audited, codes);
    Ok(())
}

#[tokio::test]
async fn member_add_and_correct_reject_a_duplicate_current_link() -> R {
    let w = world().await?;
    linked_relative(&w, "carmen", "SIS").await?;
    let (mother, _, _, _) = seed_visible_branch(&w, w.pid("alex")).await?;
    let tok = w
        .token(Tok {
            profiles: vec!["alex", "carmen"],
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&tok).await?;
    let answer = family_view(&client, json!({"profile": "alex", "id": mother})).await?;
    let add = member_change("add", None, json!({"relationship": "SIS", "linked_profile": "carmen"}));
    let correct = member_change(
        "correct",
        Some(&answer["data"]["items"][0]),
        json!({"linked_profile": "carmen"}),
    );
    let added = client.call("propose_change", add).await?;
    let corrected = client.call("propose_change", correct).await?;
    assert_eq!([&added.sc["code"], &corrected.sc["code"]], ["bad_input", "bad_input"]);

    Ok(())
}

#[tokio::test]
async fn member_apply_rechecks_a_link_claimed_since_submission() -> R {
    let w = world().await?;
    let tok = w
        .token(Tok {
            profiles: vec!["alex", "carmen"],
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&tok).await?;
    let add = member_change("add", None, json!({"relationship": "SIS", "linked_profile": "carmen"}));
    let id = proposal(&client, add).await?;
    linked_relative(&w, "carmen", "SIS").await?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    assert!(matches!(review(&w, &reviewer, id).await?, Err(Fail::Tool(e)) if e.code == "bad_input"));
    let links: i64 = sqlx::query_scalar("select count(*) from family_member_link where linked_profile_id = $1")
        .bind(w.pid("carmen"))
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(links, 1);
    Ok(())
}

#[tokio::test]
async fn family_member_id_from_another_profile_is_indistinguishable_from_missing() -> R {
    let w = world().await?;
    let (foreign, foreign_src, _, _) = seed_visible_branch(&w, w.pid("sam")).await?;
    let client = w.connect(&w.tok().await?).await?;
    let mut reads = Vec::new();
    let mut writes = Vec::new();
    for id in [foreign, Uuid::new_v4()] {
        reads.push(
            client
                .call("get_family_history", json!({"profile":"alex","id":id}))
                .await?
                .err(),
        );
        let row = json!({"id":id,"version":"synthetic_version"});
        writes.push(
            client
                .call(
                    "propose_change",
                    member_change("correct", Some(&row), json!({"deceased":false})),
                )
                .await?
                .err(),
        );
    }
    assert_eq!(reads[0]["code"], "unknown");
    assert_eq!(reads[0], reads[1]);
    assert_eq!(writes[0]["code"], "unknown");
    assert_eq!(writes[0], writes[1]);
    assert_eq!(
        client.call("get_source", json!({"src_id":foreign_src})).await?.err(),
        client
            .call("get_source", json!({"src_id":"src_00000000000000000000000000"}))
            .await?
            .err()
    );
    Ok(())
}

#[tokio::test]
async fn member_with_an_ungranted_link_masks_fields_and_does_not_feed_patterns() -> R {
    let w = world().await?;
    let relative = linked_relative(&w, "carmen", "MTH").await?;
    let client = w.connect(&w.tok().await?).await?;
    let page = family_view(&client, json!({"profile":"alex","id":relative.id})).await?;
    let row = &page["data"]["items"][0];
    assert_eq!(row["fields"]["relationship"], "MTH");
    for field in ["linked_profile", "display_name", "born_year", "conditions"] {
        assert!(row["fields"].get(field).is_none(), "{row}");
    }
    let mut args = member_change("correct", Some(row), json!({"display_name":"Synthetic edit"}));
    assert_eq!(
        client.call("propose_change", args.clone()).await?.err()["code"],
        "bad_input"
    );
    args["request_id"] = json!(Uuid::new_v4());
    args["fields"] = json!({"linked_profile":null});
    assert_eq!(
        client.call("propose_change", args).await?.ok()["data"]["status"],
        "queued_for_review"
    );
    let patterns = family_view(&client, json!({"profile":"alex","view":"patterns"})).await?;
    assert_eq!(patterns["data"]["items"], json!([]));
    Ok(())
}

#[tokio::test]
async fn minimal_handles_support_member_and_edge_corrections_with_cycle_validation() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let (mother, _, edge, _) = seed_visible_branch(&w, pid).await?;
    let (gm, gm_src, _, _) = seed_sensitive_branch(&w, pid, mother).await?;
    let tok = w
        .token(Tok {
            identity_mode: "minimal",
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&tok).await?;
    let members = family_view(&client, json!({"profile":"me","view":"members"})).await?;
    let mother_row = &members["data"]["items"][0];
    assert_ne!(mother_row["id"], json!(mother));
    assert!(mother_row["fields"].get("display_name").is_none() && mother_row["fields"].get("born_year").is_none());
    let ancestor = members["data"]["items"]
        .as_array()
        .context("members")?
        .iter()
        .find(|row| row["src"] == gm_src)
        .context("grandmother")?;
    assert_ne!(ancestor["id"], json!(gm));

    let pedigree = family_view(&client, json!({"profile":"me","view":"pedigree"})).await?;
    let edge_row = &pedigree["data"]["items"][0];
    assert_ne!(edge_row["id"], json!(edge));
    let mut correct = json!({
        "profile":"me","record_kind":"family_edge","op":"correct","target":target(edge_row),
        "reason":"Synthetic correction","request_id":Uuid::new_v4(),"fields":{"to_id":ancestor["id"]},
    });
    assert_eq!(
        client.call("propose_change", correct.clone()).await?.err()["code"],
        "bad_input"
    );
    correct["request_id"] = json!(Uuid::new_v4());
    correct["fields"] = json!({"from_id":gm});
    assert_eq!(
        client.call("propose_change", correct.clone()).await?.err()["code"],
        "unknown"
    );
    correct["request_id"] = json!(Uuid::new_v4());
    correct["fields"] = json!({"from_id":ancestor["id"]});
    let edge_proposal = proposal(&client, correct).await?;

    let member_proposal = proposal(
        &client,
        member_change_on("me", "correct", Some(mother_row), json!({"deceased":true})),
    )
    .await?;
    let reviewer = Principal::session(w.user("alex"), w.family.household_id);
    let mut conn = w.conn().await?;
    let edges = review(&w, &reviewer, edge_proposal)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let corrected = family::get_edge(&mut conn, edges[0]).await?.context("corrected edge")?;
    assert_eq!(
        (corrected.from_member_id, corrected.to_member_id, corrected.supersedes),
        (gm, None, Some(edge))
    );
    let members = review(&w, &reviewer, member_proposal)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let corrected = family::get(&mut conn, members[0]).await?.context("corrected member")?;
    assert!(corrected.deceased);
    assert_eq!(corrected.supersedes, Some(mother));
    Ok(())
}

#[tokio::test]
async fn explicit_link_claim_cannot_probe_a_sensitive_relative() -> R {
    let w = world().await?;
    let tok = w
        .token(Tok {
            scopes: scopes(&["read:records", "write:propose"]),
            profiles: vec!["alex", "carmen"],
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&tok).await?;
    let (pid, link) = (w.pid("alex"), w.pid("carmen"));
    let args = || member_change("add", None, json!({"relationship":"MTH","linked_profile":"carmen"}));
    let before = client.call("propose_change", args()).await?.err();
    let mut tx = w.db.pool.begin().await?;
    let mut relative = MemberIn::new(pid, "MTH");
    relative.sensitivity.push("mental_health".into());
    family::add(&mut tx, &relative, &manual_src(pid), "person", None, Some(link)).await?;
    tx.commit().await?;
    let after = client.call("propose_change", args()).await?.err();
    assert_eq!(before["code"], "scope_missing");
    assert_eq!(before, after);
    Ok(())
}

#[tokio::test]
async fn reviewer_without_the_linked_grant_gets_one_answer_whether_the_link_is_taken() -> R {
    let w = world().await?;
    let tok = w
        .token(Tok {
            profiles: vec!["alex", "carmen"],
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&tok).await?;
    let add = || member_change("add", None, json!({"relationship": "SIS", "linked_profile": "carmen"}));
    let free = proposal(&client, add()).await?;
    let taken = proposal(&client, add()).await?;
    let mut reviewer = Principal::session(w.user("alex"), w.family.household_id);
    reviewer.profile_ids = Some([w.pid("alex")].into_iter().collect());
    let free = review(&w, &reviewer, free).await?;
    linked_relative(&w, "carmen", "MTH").await?;
    let taken = review(&w, &reviewer, taken).await?;
    assert!(
        matches!(&free, Err(Fail::Tool(e)) if e.code == "scope_missing"),
        "{free:?}"
    );
    assert!(
        matches!(&taken, Err(Fail::Tool(e)) if e.code == "scope_missing"),
        "{taken:?}"
    );
    Ok(())
}

#[tokio::test]
async fn patterns_report_members_withheld_by_source_scope() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let mut tx = w.db.pool.begin().await?;
    family::add(
        &mut tx,
        &MemberIn::new(pid, "FTH"),
        &SrcRef::New(SrcIn {
            profile_id: Some(pid),
            import_ref: Some("synthetic relative".into()),
            ..SrcIn::new("genome_facts")
        }),
        "person",
        None,
        None,
    )
    .await?;
    tx.commit().await?;
    let client = w.connect(&w.tok_scopes(scopes(&["read:records"])).await?).await?;
    let members = family_view(&client, json!({"profile": "alex", "view": "members"})).await?;
    let patterns = family_view(&client, json!({"profile": "alex", "view": "patterns"})).await?;
    assert_eq!(members["withheld"]["by_scope"], json!(["genome"]));
    assert_eq!(patterns["withheld"], members["withheld"]);
    Ok(())
}

#[tokio::test]
async fn family_attachment_reads_and_review_recheck_the_file_grant() -> R {
    let w = world().await?;
    let pid = w.pid("alex");
    let full = w.connect(&w.tok().await?).await?;
    let tok = w.tok_scopes(scopes(&["read:records", "write:propose"])).await?;
    let narrow = w.connect(&tok).await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let mut limited = owner.clone();
    limited.scopes.remove("read:sensitive");
    let added = proposal(&full, member_change("add", None, json!({
        "relationship": "GGRMTH",
        "display_name": "Elda Valegrove",
        "born_date": "1881-05",
        "born_precision": "month",
        "born_place": "Willow Sound",
        "death_date": "1962",
        "death_precision": "year",
        "death_place": "Kestrin Harbor",
        "notes": "Registry request R-12.",
        "conditions": [{"condition_kind": "mi", "source_note": "Certificate X-22, Willow Sound", "contributed_to_death": true}]
    }))).await?;
    let members = review(&w, &owner, added).await?.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let member_id = members[0];
    let args = json!({"profile": "alex", "view": "members", "id": member_id});
    let before = family_view(&narrow, args.clone()).await?;
    let row = &before["data"]["items"][0];
    let fields = &row["fields"];
    assert_eq!(fields["born_date"], "1881-05");
    assert_eq!(fields["born_precision"], "month");
    assert_eq!(fields["death_precision"], "year");
    assert_eq!(fields["born_place"]["trust"], "untrusted_text");
    assert_eq!(fields["born_place"]["text"], "Willow Sound");
    assert_eq!(fields["death_place"]["text"], "Kestrin Harbor");
    assert_eq!(fields["notes"]["text"], "Registry request R-12.");
    assert_eq!(fields["conditions"][0]["contributed_to_death"], true);
    assert_eq!(
        fields["conditions"][0]["source_note"]["text"],
        "Certificate X-22, Willow Sound"
    );
    assert!(fields.get("documents").is_none());
    let full_before = family_view(&full, args.clone()).await?;
    let full_row = &full_before["data"]["items"][0];
    let attach_args = member_change("correct", Some(full_row), json!({"attach_document_ids": [w.doc_id]}));
    let attach = proposal(&full, attach_args).await?;

    let mut c = w.conn().await?;
    let view = ownhealth_core::access::effective_permission(&mut c, &limited, pid).await?;
    let item = ownhealth_core::review::get_item(&mut c, attach)
        .await?
        .context("proposal")?;
    assert!(ownhealth_mcp::review_shown::opens_document(&mut c, &item, &view).await?);
    sqlx::query(
        "update document set flags = coalesce(flags, '{}') || jsonb_build_object('sensitive', true) where id = $1",
    )
    .bind(w.doc_id)
    .execute(&mut *c)
    .await?;
    assert!(!ownhealth_mcp::review_shown::opens_document(&mut c, &item, &view).await?);
    assert!(matches!(review(&w, &limited, attach).await?, Err(Fail::Tool(e)) if e.code == "unknown"));
    sqlx::query("insert into family_member_document values ($1, $2)")
        .bind(member_id)
        .bind(w.doc_id)
        .execute(&mut *c)
        .await?;
    let after = family_view(&narrow, args.clone()).await?;
    for key in ["data", "next_cursor", "withheld"] {
        assert_eq!(after[key], before[key], "{key}");
    }
    let full_data = family_view(&full, args).await?;
    assert_eq!(
        full_data["data"]["items"][0]["fields"]["documents"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert!(
        full_data["data"]["items"][0]["fields"]["documents"][0]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("doc_"))
    );
    let next = review(&w, &owner, attach)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let current = family_view(&full, json!({"profile": "alex", "id": next})).await?;
    assert_eq!(
        current["data"]["items"][0]["fields"]["documents"],
        full_data["data"]["items"][0]["fields"]["documents"]
    );
    assert!(matches!(review(&w, &limited, attach).await?, Err(Fail::Tool(e)) if e.code == "unknown"));
    let row = &current["data"]["items"][0];
    let doc_id = row["fields"]["documents"][0]["id"]
        .as_str()
        .context("visible document handle")?;
    let detached = proposal(
        &full,
        member_change("correct", Some(row), json!({"detach_document_ids": [doc_id]})),
    )
    .await?;
    let member = review(&w, &owner, detached)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let current = family_view(&full, json!({"profile": "alex", "id": member})).await?;
    assert!(current["data"]["items"][0]["fields"].get("documents").is_none());

    Ok(())
}

#[tokio::test]
async fn shared_ancestor_proposals_use_staged_evidence_and_hide_sensitive_links() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let sam = w.pid("sam");
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let agent = w.connect(&w.tok().await?).await?;
    let sam_token = w
        .token(Tok {
            user: "sam",
            profiles: vec!["sam"],
            scopes: scopes(&["read:records", "write:propose"]),
            ..Tok::default()
        })
        .await?;
    let limited = w.connect(&sam_token).await?;
    let mut data = json!({
        "relationship": "GGRPRN", "ancestor_record": true, "display_name": "Liora Valegrove",
        "death_date": "1962", "notes": "Willow Sound certificate",
        "sensitivity": ["mental_health"],
        "attach_document_ids": [w.doc_id]
    });
    let blocked = agent
        .call("propose_change", member_change("add", None, data.clone()))
        .await?
        .err();
    assert_eq!(blocked["code"], "unknown", "{blocked}");
    let before = family_view(&limited, json!({"profile":"sam", "limit": 1})).await?;
    let doc: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_document
            (staged_profile_id, uploaded_by, blob_sha256, filename, mime, size_bytes)
         select $1, $2, blob_sha256, 'willow-evidence.pdf', mime, size_bytes from document where id = $3 returning id",
    )
    .bind(alex)
    .bind(w.user("alex"))
    .bind(w.doc_id)
    .fetch_one(&w.db.pool)
    .await?;
    let evidence = json!({"profile": "alex", "view": "staged_evidence"});
    let staged = family_view(&agent, evidence.clone()).await?;
    assert_eq!(staged["data"]["items"][0]["id"], json!(doc));
    data["attach_document_ids"] = json!([doc]);
    let proposed = proposal(&agent, member_change("add", None, data)).await?;
    let added = review(&w, &owner, proposed)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let rows = family_view(&agent, json!({"profile":"alex", "id":added})).await?;
    assert_eq!(rows["data"]["items"][0]["fields"]["shared"], true);
    assert_eq!(rows["data"]["items"][0]["fields"]["documents"][0]["id"], json!(doc));
    let staged = family_view(&agent, evidence).await?;
    assert_eq!(staged["data"]["items"], json!([]));
    let mut c = w.conn().await?;
    let member = family::get(&mut c, added).await?.context("shared link")?;
    family::ancestors::link_descendant(&mut c, &member, sam, "MGRMTH", true, w.user("alex"), &manual_src(sam)).await?;
    let after = family_view(&limited, json!({"profile":"sam", "limit": 1})).await?;
    for key in ["data", "withheld", "next_cursor"] {
        assert_eq!(before[key], after[key], "{key}");
    }
    let local_src: String = sqlx::query_scalar(
        "select src_id from family_member where profile_id = $1 and ancestor_id = $2 and status = 'current'",
    )
    .bind(sam)
    .bind(member.ancestor_id)
    .fetch_one(&mut *c)
    .await?;
    let unrelated = limited
        .call("get_source", json!({"src_id": member.src_id}))
        .await?
        .err();
    let hidden = limited.call("get_source", json!({"src_id": local_src})).await?.err();
    assert_eq!(hidden, unrelated);
    assert_eq!(hidden["code"], "unknown");

    Ok(())
}

#[tokio::test]
async fn staged_evidence_pages_and_audits_only_the_uploaders_visible_files() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let sam = w.pid("sam");
    let user = w.user("alex");
    let token = w
        .token(Tok {
            profiles: vec!["alex", "sam"],
            scopes: scopes(&["read:records", "write:propose"]),
            ..Tok::default()
        })
        .await?;
    let agent = w.connect(&token).await?;
    let call = json!({"profile": "alex", "view": "staged_evidence", "limit": 1});
    let upload = |profile: Uuid, uploader: Uuid, sensitive: bool| {
        sqlx::query_scalar::<_, Uuid>(
            "insert into family_ancestor_document
               (staged_profile_id, uploaded_by, blob_sha256, filename, mime, size_bytes, sensitivity)
             select $1, $2, blob_sha256, 'fern-cove-evidence.pdf', mime, size_bytes, $3
             from document where id = $4 returning id",
        )
        .bind(profile)
        .bind(uploader)
        .bind(sensitive)
        .bind(w.doc_id)
        .fetch_one(&w.db.pool)
    };
    let visible = upload(alex, user, false).await?;
    let before = family_view(&agent, call.clone()).await?;
    assert_eq!(before["data"]["items"][0]["id"], json!(visible));
    assert_eq!(before["data"]["items"][0]["filename"]["text"], "fern-cove-evidence.pdf");
    assert!(before["next_cursor"].is_null());
    let hidden = [
        upload(alex, w.user("sam"), false).await?,
        upload(sam, user, false).await?,
        upload(alex, user, true).await?,
    ];
    let after = family_view(&agent, call).await?;
    for key in ["data", "withheld", "next_cursor"] {
        assert_eq!(before[key], after[key], "{key}");
    }
    let audit: Vec<Vec<String>> = sqlx::query_scalar(
        "select resource_ids from audit_event
         where tool = 'get_family_history' and resource_type = 'family_ancestor_document'",
    )
    .fetch_all(&w.db.pool)
    .await?;
    assert_eq!(audit, vec![vec![visible.to_string()]; 2]);
    for id in hidden {
        assert!(!after.to_string().contains(&id.to_string()));
    }
    Ok(())
}

async fn shared_for_test(w: &World, relationship: &str) -> anyhow::Result<family::Member> {
    let alex = w.pid("alex");
    let mut member = MemberIn::new(alex, relationship);
    member.deceased = true;
    member.notes = Some("Original fictional register".into());
    let mut conn = w.conn().await?;
    let added =
        family::ancestors::create(&mut conn, &member, &manual_src(alex), "person", Some(w.user("alex"))).await?;
    family::get(&mut conn, added.id).await?.context("shared relative")
}

async fn shared_edit_fixture(w: &World) -> anyhow::Result<family::Member> {
    let relative = shared_for_test(w, "GGRFTH").await?;
    let alex = w.pid("alex");
    let sam = w.pid("sam");
    let mut conn = w.conn().await?;
    ownhealth_core::access::set_grant(&mut conn, w.user("sam"), alex, "caregiver", None, None, None).await?;
    family::ancestors::link_descendant(
        &mut conn,
        &relative,
        sam,
        "GGRFTH",
        false,
        w.user("alex"),
        &manual_src(sam),
    )
    .await?;
    Ok(relative)
}

async fn sam_editor_client(w: &World) -> anyhow::Result<Client> {
    let token = w
        .token(Tok {
            user: "sam",
            profiles: vec!["alex"],
            ..Tok::default()
        })
        .await?;
    w.connect(&token).await
}

async fn shared_correction(agent: &Client, member: &family::Member) -> anyhow::Result<Value> {
    let answer = family_view(agent, json!({"profile":"alex", "id":member.id})).await?;
    Ok(member_change(
        "correct",
        Some(&answer["data"]["items"][0]),
        json!({"notes": "Amended fictional register"}),
    ))
}

#[tokio::test]
async fn a_non_editor_cannot_propose_a_shared_correction() -> R {
    let w = world().await?;
    let member = shared_edit_fixture(&w).await?;
    let agent = sam_editor_client(&w).await?;
    let refused = agent
        .call("propose_change", shared_correction(&agent, &member).await?)
        .await?
        .err();
    assert_eq!(refused["code"], "unknown", "a non-editor proposed: {refused}");
    Ok(())
}

#[tokio::test]
async fn a_non_editor_cannot_review_a_shared_correction() -> R {
    let w = world().await?;
    let member = shared_edit_fixture(&w).await?;
    let agent = w.connect(&w.tok().await?).await?;
    let proposed = proposal(&agent, shared_correction(&agent, &member).await?).await?;
    let other = Principal::session(w.user("sam"), w.family.household_id);
    let refused = review(&w, &other, proposed).await?;
    assert!(
        matches!(&refused, Err(Fail::Tool(e)) if e.code == "unknown"),
        "a non-editor reviewed: {refused:?}"
    );

    let owner = Principal::session(w.user("alex"), w.family.household_id);
    assert_eq!(
        review(&w, &owner, proposed)
            .await?
            .map_err(|err| anyhow::anyhow!("{err:?}"))?,
        vec![member.id]
    );
    let amended = family_view(&agent, json!({"profile":"alex", "id":member.id})).await?;
    assert_eq!(
        amended["data"]["items"][0]["fields"]["notes"]["text"],
        "Amended fictional register"
    );
    Ok(())
}

#[tokio::test]
async fn revoking_the_proposers_editor_grant_stops_shared_approval() -> R {
    let w = world().await?;
    let member = shared_edit_fixture(&w).await?;
    let ancestor = member.ancestor_id.context("ancestor")?;
    let mut conn = w.conn().await?;
    let author = w.user("alex");
    let sam = w.pid("sam");
    family::ancestors::set_editor(&mut conn, ancestor, author, sam, true).await?;
    let agent = sam_editor_client(&w).await?;
    let proposed = proposal(&agent, shared_correction(&agent, &member).await?).await?;
    family::ancestors::set_editor(&mut conn, ancestor, author, sam, false).await?;

    let owner = Principal::session(author, w.family.household_id);
    let refused = review(&w, &owner, proposed).await?;
    assert!(refused.is_err(), "a revoked editor's proposal was applied: {refused:?}");
    let unchanged = family::get(&mut conn, member.id).await?.context("shared relative")?;
    assert_eq!(unchanged.ancestor_revision, member.ancestor_revision);
    Ok(())
}

#[tokio::test]
async fn proposals_reject_evidence_of_another_shared_ancestor() -> R {
    let w = world().await?;
    let target = shared_for_test(&w, "GGRFTH").await?;
    let other = shared_for_test(&w, "GGRMTH").await?;
    let file: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_document (ancestor_id, blob_sha256, mime, size_bytes)
         select $1, blob_sha256, mime, size_bytes from document where id = $2 returning id",
    )
    .bind(other.ancestor_id)
    .bind(w.doc_id)
    .fetch_one(&w.db.pool)
    .await?;
    let agent = w.connect(&w.tok().await?).await?;
    let result = family_view(&agent, json!({"profile":"alex", "id":target.id})).await?;
    let target = &result["data"]["items"][0];
    let other_visible = family_view(&agent, json!({"profile":"alex", "id":other.id})).await?;
    assert_eq!(
        other_visible["data"]["items"][0]["fields"]["documents"][0]["id"],
        json!(file)
    );
    let mut outcomes = Vec::new();
    for field in ["attach_document_ids", "detach_document_ids"] {
        let draft = member_change("correct", Some(target), json!({(field):[file]}));
        let result = agent.call("propose_change", draft).await?;
        outcomes.push((field, result.sc["code"].clone()));
    }
    assert_eq!(
        outcomes,
        vec![
            ("attach_document_ids", json!("unknown")),
            ("detach_document_ids", json!("unknown"))
        ]
    );
    Ok(())
}

#[tokio::test]
async fn shared_evidence_as_of_excludes_later_adoptions() -> R {
    let w = world().await?;
    let first = shared_for_test(&w, "FTH").await?;
    let member = shared_for_test(&w, "GGRFTH").await?;
    let ancestor = member.ancestor_id.context("ancestor")?;
    let stage = || {
        sqlx::query_scalar::<_, Uuid>(
            "insert into family_ancestor_document (staged_profile_id, uploaded_by, blob_sha256, mime, size_bytes)
             select $1, $2, blob_sha256, mime, size_bytes from document where id = $3 returning id",
        )
        .bind(member.profile_id)
        .bind(w.user("alex"))
        .bind(w.doc_id)
        .fetch_one(&w.db.pool)
    };
    let early = stage().await?;
    let late = stage().await?;
    let adopt = |id: Uuid| {
        sqlx::query(
            "update family_ancestor_document
             set ancestor_id = $1, staged_profile_id = null, attached_at = clock_timestamp()
             where id = $2",
        )
        .bind(ancestor)
        .bind(id)
        .execute(&w.db.pool)
    };
    adopt(early).await?;
    let agent = w.connect(&w.tok().await?).await?;
    let mut args = json!({"profile":"alex", "limit":1});
    let first_page = family_view(&agent, args.clone()).await?;
    assert_eq!(first_page["data"]["items"][0]["id"], json!(first.id));
    args["cursor"] = first_page["next_cursor"].clone();
    assert!(args["cursor"].is_string());

    adopt(late).await?;
    let next_page = family_view(&agent, args).await?;
    let row = &next_page["data"]["items"][0];
    assert_eq!(row["id"], json!(member.id));
    let docs = row["fields"]["documents"].as_array().context("visible evidence")?;
    assert_eq!(
        docs.iter().map(|doc| &doc["id"]).collect::<Vec<_>>(),
        vec![&json!(early)]
    );
    let current = family_view(&agent, json!({"profile":"alex", "id":member.id})).await?;
    assert_eq!(
        current["data"]["items"][0]["fields"]["documents"]
            .as_array()
            .context("current evidence")?
            .len(),
        2
    );
    Ok(())
}

/// A read at a captured history version sees the shared facts of that version, never a correction
/// written after the capture, while the current read sees the correction.
#[tokio::test]
async fn shared_facts_at_a_captured_history_version_ignore_later_corrections() -> R {
    let w = world().await?;
    let member = shared_for_test(&w, "GGRFTH").await?;
    let mut conn = w.conn().await?;
    let captured = family::shared::capture(&mut conn, w.family.household_id).await?;
    let mut corrected = MemberIn::new(member.profile_id, &member.relationship);
    corrected.notes = Some("Later fictional correction".into());
    family::ancestors::correct(&mut conn, &member, &corrected, w.user("alex")).await?;
    let then = family::get_at(&mut conn, member.id, captured)
        .await?
        .context("relative at the captured version")?;
    assert_eq!(then.notes, member.notes);
    assert_eq!(then.ancestor_revision, member.ancestor_revision);
    let now = family::get(&mut conn, member.id).await?.context("current relative")?;
    assert_eq!(now.notes.as_deref(), Some("Later fictional correction"));
    assert_ne!(now.ancestor_revision, member.ancestor_revision);
    Ok(())
}

/// A correction committed by a transaction that began before its predecessor still lands after it
/// in the household's history: the history head orders writers by commit, not by start time.
#[tokio::test]
async fn a_shared_correction_is_recorded_after_its_predecessor_even_in_an_older_transaction() -> R {
    let w = world().await?;
    let first = shared_for_test(&w, "GGRFTH").await?;
    let actor = w.user("alex");
    let household = w.family.household_id;
    let mut waiting = w.db.pool.begin().await?;
    let _: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select now()").fetch_one(&mut *waiting).await?;
    let mut other = w.conn().await?;
    let mut corrected = MemberIn::new(first.profile_id, &first.relationship);
    corrected.notes = Some("First fictional correction".into());
    let previous = family::ancestors::correct(&mut other, &first, &corrected, actor).await?;
    let after_first = family::shared::capture(&mut other, household).await?;
    let current = family::get(&mut waiting, first.id).await?.context("shared relative")?;
    corrected.notes = Some("Second fictional correction".into());
    let newest = family::ancestors::correct(&mut waiting, &current, &corrected, actor).await?;
    waiting.commit().await?;
    let after_second = family::shared::capture(&mut other, household).await?;

    let (previous_in, newest_in): (i64, i64) = sqlx::query_as(
        "select (select max(recorded_in) from family_authored_change where change_set = $1),
                (select max(recorded_in) from family_authored_change where change_set = $2)",
    )
    .bind(previous)
    .bind(newest)
    .fetch_one(&w.db.pool)
    .await?;
    assert!(
        previous_in < newest_in,
        "the two corrections were recorded out of order"
    );
    assert_eq!((previous_in, newest_in), (after_first.version, after_second.version));
    let history = family::get_at(&mut other, first.id, after_first)
        .await?
        .context("historical relative")?;
    assert_eq!(history.notes.as_deref(), Some("First fictional correction"));
    assert_eq!(history.ancestor_revision, current.ancestor_revision);
    let latest = family::get_at(&mut other, first.id, after_second)
        .await?
        .context("latest version")?;
    assert_eq!(latest.notes.as_deref(), Some("Second fictional correction"));
    Ok(())
}

#[tokio::test]
async fn refining_a_birth_date_keeps_the_recorded_death_age_when_it_still_fits() -> R {
    let w = world().await?;
    let agent = w.connect(&w.tok().await?).await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let added = proposal(
        &agent,
        member_change(
            "add",
            None,
            json!({
                "relationship":"GGRFTH", "ancestor_record":true,
                "born_date":"1881-05", "death_date":"1962", "death_age":80,
            }),
        ),
    )
    .await?;
    let id = review(&w, &owner, added).await?.map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let before = family_view(&agent, json!({"profile":"alex", "id":id})).await?;
    let target = &before["data"]["items"][0];
    assert_eq!(target["fields"]["death_age"], 80);

    let refine = proposal(
        &agent,
        member_change("correct", Some(target), json!({"born_date":"1881-05-10"})),
    )
    .await?;
    assert_eq!(
        review(&w, &owner, refine)
            .await?
            .map_err(|e| anyhow::anyhow!("{e:?}"))?,
        vec![id]
    );
    let amended = family_view(&agent, json!({"profile":"alex", "id":id})).await?;
    let current = &amended["data"]["items"][0];
    assert_eq!(current["fields"]["born_date"], "1881-05-10");
    assert_eq!(current["fields"]["death_age"], 80, "the recorded age still fits");

    let corrected_date = json!({"born_date":"1880-05-10"});
    let invalid = agent
        .call(
            "propose_change",
            member_change(
                "correct",
                Some(current),
                json!({
                    "born_date":"1880-05-10", "death_age":80,
                }),
            ),
        )
        .await?
        .err();
    assert_eq!(invalid["code"], "bad_input");
    let correct = proposal(&agent, member_change("correct", Some(current), corrected_date)).await?;
    assert_eq!(
        review(&w, &owner, correct)
            .await?
            .map_err(|e| anyhow::anyhow!("{e:?}"))?,
        vec![id]
    );
    let rows = family_view(&agent, json!({"profile":"alex", "id":id})).await?;
    assert!(rows["data"]["items"][0]["fields"]["death_age"].is_null(), "{rows}");
    Ok(())
}

#[tokio::test]
async fn a_shared_relationship_change_is_refused_before_queueing() -> R {
    let w = world().await?;
    let member = shared_for_test(&w, "GGRFTH").await?;
    let agent = w.connect(&w.tok().await?).await?;
    let rows = family_view(&agent, json!({"profile":"alex", "id":member.id})).await?;
    let target = &rows["data"]["items"][0];
    let refused = agent
        .call(
            "propose_change",
            member_change("correct", Some(target), json!({"relationship":"GGRMTH"})),
        )
        .await?
        .err();
    assert_eq!(refused["code"], "bad_input");
    let queued: i64 = sqlx::query_scalar("select count(*) from review_item where kind = 'mcp_change'")
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(queued, 0);
    let proposal = proposal(
        &agent,
        member_change(
            "correct",
            Some(target),
            json!({"relationship":"GGRFTH", "notes":"Fictional correction"}),
        ),
    )
    .await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    assert_eq!(
        review(&w, &owner, proposal)
            .await?
            .map_err(|e| anyhow::anyhow!("{e:?}"))?,
        vec![member.id]
    );
    Ok(())
}

#[tokio::test]
async fn a_detach_approval_replays_only_when_its_other_evidence_is_visible() -> R {
    let w = world().await?;
    let member = shared_edit_fixture(&w).await?;
    let to_detach: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_document (ancestor_id, blob_sha256, mime, size_bytes)
         select $1, blob_sha256, mime, size_bytes from document where id = $2 returning id",
    )
    .bind(member.ancestor_id)
    .bind(w.doc_id)
    .fetch_one(&w.db.pool)
    .await?;
    let to_attach: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_document (staged_profile_id, uploaded_by, blob_sha256, mime, size_bytes)
         select $1, $2, blob_sha256, mime, size_bytes from document where id = $3 returning id",
    )
    .bind(w.pid("alex"))
    .bind(w.user("alex"))
    .bind(w.doc_id)
    .fetch_one(&w.db.pool)
    .await?;
    let agent = w.connect(&w.tok().await?).await?;
    let rows = family_view(&agent, json!({"profile":"alex", "id":member.id})).await?;
    let request = member_change(
        "correct",
        Some(&rows["data"]["items"][0]),
        json!({
            "attach_document_ids":[to_attach], "detach_document_ids":[to_detach],
        }),
    );
    let receipt = agent.call("propose_change", request.clone()).await?.ok();
    let proposed: Uuid = serde_json::from_value(receipt["data"]["proposal_id"].clone())?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let accepted = review(&w, &owner, proposed)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let replayed = review(&w, &owner, proposed).await?;
    assert!(
        matches!(&replayed, Ok(ids) if *ids == accepted),
        "the detached file blocked its receipt: {replayed:?}"
    );
    let retry = agent.call("propose_change", request.clone()).await?.ok();
    assert_eq!(retry["data"], receipt["data"]);

    sqlx::query("update family_ancestor_document set revoked_at = now() where id = $1")
        .bind(to_attach)
        .execute(&w.db.pool)
        .await?;
    let denied = review(&w, &owner, proposed).await?;
    assert!(
        matches!(&denied, Err(Fail::Tool(e)) if e.code == "unknown"),
        "{denied:?}"
    );
    let retry = agent.call("propose_change", request).await?.err();
    assert_eq!(retry["code"], "unknown", "{retry}");
    Ok(())
}

#[tokio::test]
async fn clearing_death_date_drops_impossible_or_living_inherited_age() -> R {
    let w = world().await?;
    let agent = w.connect(&w.tok().await?).await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);

    // Relative born 1900-01-01, death 1980-01-01 (derived age 80).
    let added = proposal(
        &agent,
        member_change(
            "add",
            None,
            json!({"relationship": "GGRFTH", "born_date": "1900-01-01", "death_date": "1980-01-01"}),
        ),
    )
    .await?;
    let id = review(&w, &owner, added).await?.map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let rows = family_view(&agent, json!({"profile": "alex", "id": id})).await?;
    assert_eq!(rows["data"]["items"][0]["fields"]["death_age"], json!(80));

    // Moving born_year to 2000 while clearing death_date must not keep age 80.
    let target = &rows["data"]["items"][0];
    let moved = proposal(
        &agent,
        member_change("correct", Some(target), json!({"born_year": 2000, "death_date": null})),
    )
    .await?;
    let updated = review(&w, &owner, moved).await?.map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let rows = family_view(&agent, json!({"profile": "alex", "id": updated})).await?;
    assert!(rows["data"]["items"][0]["fields"]["death_age"].is_null(), "{rows}");
    assert_eq!(rows["data"]["items"][0]["fields"]["born_year"], json!(2000));

    // Unshared record marked living with death_date cleared must stay living and drop age 80.
    let added2 = proposal(
        &agent,
        member_change(
            "add",
            None,
            json!({"relationship": "FTH", "born_date": "1900-01-01", "death_date": "1980-01-01"}),
        ),
    )
    .await?;
    let id2 = review(&w, &owner, added2)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let rows2 = family_view(&agent, json!({"profile": "alex", "id": id2})).await?;
    assert_eq!(rows2["data"]["items"][0]["fields"]["death_age"], json!(80));
    let target2 = &rows2["data"]["items"][0];
    let living = proposal(
        &agent,
        member_change("correct", Some(target2), json!({"deceased": false, "death_date": null})),
    )
    .await?;
    let updated2 = review(&w, &owner, living)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let rows2 = family_view(&agent, json!({"profile": "alex", "id": updated2})).await?;
    assert_eq!(rows2["data"]["items"][0]["fields"]["deceased"], json!(false), "{rows2}");
    assert!(rows2["data"]["items"][0]["fields"]["death_age"].is_null(), "{rows2}");
    Ok(())
}

#[tokio::test]
async fn marking_living_while_death_date_remains_is_rejected() -> R {
    let w = world().await?;
    let agent = w.connect(&w.tok().await?).await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);

    let added = proposal(
        &agent,
        member_change(
            "add",
            None,
            json!({"relationship": "FTH", "born_year": 1900, "death_date": "1980", "death_age": 80}),
        ),
    )
    .await?;
    let id = review(&w, &owner, added).await?.map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let rows = family_view(&agent, json!({"profile": "alex", "id": id})).await?;
    let target = &rows["data"]["items"][0];
    assert_eq!(target["fields"]["death_age"], json!(80));
    assert_eq!(target["fields"]["death_date"], json!("1980"));

    // Setting deceased=false alone while death_date remains must be rejected with bad_input.
    let err = agent
        .call(
            "propose_change",
            member_change("correct", Some(target), json!({"deceased": false})),
        )
        .await?
        .err();
    assert_eq!(err["code"], json!("bad_input"), "{err}");
    Ok(())
}

#[tokio::test]
async fn restricted_evidence_handles_are_token_bound_before_and_after_attachment() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let first = w
        .connect(
            &w.token(Tok {
                identity_mode: "pseudonymous",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    // Same identity mode, different credentials: the handles must still differ.
    let second = w
        .connect(
            &w.token(Tok {
                identity_mode: "pseudonymous",
                ..Tok::default()
            })
            .await?,
        )
        .await?;
    let doc: Uuid = sqlx::query_scalar(
        "insert into family_ancestor_document (staged_profile_id, uploaded_by, blob_sha256, mime, size_bytes)
         select $1, $2, blob_sha256, mime, size_bytes from document where id = $3 returning id",
    )
    .bind(w.pid("alex"))
    .bind(w.user("alex"))
    .bind(w.doc_id)
    .fetch_one(&w.db.pool)
    .await?;
    let args = json!({"profile":"alex", "view":"staged_evidence"});
    let staged = family_view(&first, args.clone()).await?;
    let staged_other = family_view(&second, args).await?;
    let handle = &staged["data"]["items"][0]["id"];
    let other_handle = &staged_other["data"]["items"][0]["id"];
    assert_ne!(handle, &json!(doc));
    assert_ne!(handle, other_handle);
    let fields = |id: &Value| {
        json!({
            "relationship":"GGRFTH", "deceased":true, "ancestor_record":true, "attach_document_ids":[id]
        })
    };
    for denied in [json!(doc), other_handle.clone()] {
        let result = first
            .call("propose_change", member_change("add", None, fields(&denied)))
            .await?
            .err();
        assert_eq!(result["code"], "unknown", "{result}");
    }
    let request = member_change("add", None, fields(handle));
    let add = proposal(&first, request.clone()).await?;
    let ids = review(&w, &owner, add)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    assert_eq!(proposal(&first, request.clone()).await?, add);
    let view = family_view(&first, json!({"profile":"alex"})).await?;
    let row = &view["data"]["items"][0];
    assert_eq!(&row["fields"]["documents"][0]["id"], handle);
    let view = family_view(&second, json!({"profile":"alex"})).await?;
    assert_eq!(&view["data"]["items"][0]["fields"]["documents"][0]["id"], other_handle);
    let detach = proposal(
        &first,
        member_change("correct", Some(row), json!({"detach_document_ids":[handle]})),
    )
    .await?;
    for _ in 0..2 {
        assert_eq!(
            review(&w, &owner, detach)
                .await?
                .map_err(|err| anyhow::anyhow!("{err:?}"))?,
            ids
        );
    }
    let replay = first.call("propose_change", request).await?.err();
    assert_eq!(replay["code"], "unknown", "{replay}");
    Ok(())
}

#[tokio::test]
async fn staged_evidence_pages_newest_first_even_when_uuids_sort_older_first() -> R {
    let w = world().await?;
    let old = Uuid::from_u128(1);
    let new = Uuid::from_u128(2);
    for (id, days) in [(old, 2_i32), (new, 1_i32)] {
        sqlx::query(
            "insert into family_ancestor_document (id, staged_profile_id, uploaded_by, blob_sha256, mime, size_bytes, created_at)
             select $1, $2, $3, blob_sha256, mime, size_bytes, now() - make_interval(days => $4)
             from document where id = $5",
        )
        .bind(id)
        .bind(w.pid("alex"))
        .bind(w.user("alex"))
        .bind(days)
        .bind(w.doc_id)
        .execute(&w.db.pool)
        .await?;
    }
    let agent = w.connect(&w.tok().await?).await?;
    let mut args = json!({"profile":"alex", "view":"staged_evidence", "limit":1});
    let first = family_view(&agent, args.clone()).await?;
    assert_eq!(first["data"]["items"][0]["id"], json!(new));
    args["cursor"] = first["next_cursor"].clone();
    assert!(args["cursor"].is_string());
    let second = family_view(&agent, args).await?;
    assert_eq!(second["data"]["items"][0]["id"], json!(old));
    assert!(second["next_cursor"].is_null());
    Ok(())
}

#[tokio::test]
async fn shared_retraction_checks_the_version_after_waiting_on_another_editor() -> R {
    let w = world().await?;
    let row = shared_edit_fixture(&w).await?;
    let ancestor = row.ancestor_id.context("shared ancestor")?;
    let alex = Principal::session(w.user("alex"), w.family.household_id);
    let token = w.connect(&w.tok().await?).await?;
    let prior = family_view(&token, json!({"profile":"alex", "id":row.id})).await?;
    let queued = proposal(
        &token,
        member_change("retract", Some(&prior["data"]["items"][0]), Value::Null),
    )
    .await?;

    // The editor holds what every shared writer takes first: the history head, then the ancestor.
    let mut editor = w.db.pool.begin().await?;
    family::shared::lock_history(&mut editor, w.family.household_id).await?;
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid() from family_ancestor where id = $1 for update")
        .bind(ancestor)
        .fetch_one(&mut *editor)
        .await?;
    let sam = w.pid("sam");
    family::ancestors::set_editor(&mut editor, ancestor, w.user("alex"), sam, true).await?;
    let sam_row = family::list(&mut editor, sam, true)
        .await?
        .pop()
        .context("Sam's link")?;
    let mut correction = MemberIn::new(sam, &sam_row.relationship);
    correction.notes = Some("Sam corrected the fictional register".into());

    let revise = async {
        let timeout = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database()
                 and wait_event_type = 'Lock' and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(&w.db.pool)
            .await?;
            if waiting {
                break;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < timeout,
                "approval did not wait for the editor"
            );
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        family::ancestors::correct(&mut editor, &sam_row, &correction, w.user("sam")).await?;
        editor.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, revised) = tokio::join!(review(&w, &alex, queued), revise);
    revised?;
    let result = result?;
    assert!(
        matches!(&result, Err(Fail::Tool(error)) if error.code == "stale_version"),
        "{result:?}"
    );
    assert_eq!(
        family::get(&mut *w.conn().await?, row.id)
            .await?
            .context("Alex's shared member")?
            .status,
        "current",
    );
    Ok(())
}

#[tokio::test]
async fn a_living_status_correction_must_clear_the_death_place() -> R {
    let w = world().await?;
    let agent = w.connect(&w.tok().await?).await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let add = proposal(
        &agent,
        member_change(
            "add",
            None,
            json!({
                "relationship":"GGRFTH", "death_place":"Fictional town"
            }),
        ),
    )
    .await?;
    let id = review(&w, &owner, add)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?[0];
    let rows = family_view(&agent, json!({"profile":"alex", "id":id})).await?;
    let row = &rows["data"]["items"][0];
    assert_eq!(row["fields"]["deceased"], true);
    let denied = agent
        .call(
            "propose_change",
            member_change("correct", Some(row), json!({"deceased":false})),
        )
        .await?
        .err();
    assert_eq!(denied["code"], "bad_input");
    let correct = proposal(
        &agent,
        member_change(
            "correct",
            Some(row),
            json!({
                "deceased":false, "death_place":null
            }),
        ),
    )
    .await?;
    let new_id = review(&w, &owner, correct)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?[0];
    let rows = family_view(&agent, json!({"profile":"alex", "id":new_id})).await?;
    assert_eq!(rows["data"]["items"][0]["fields"]["deceased"], false);
    Ok(())
}

#[tokio::test]
async fn a_visible_pattern_survives_a_correction_with_a_restricted_citation() -> anyhow::Result<()> {
    let w = world().await?;
    let sam = w.pid("sam");
    let alex = w.pid("alex");
    let alex_user = w.user("alex");
    let sam_user = w.user("sam");
    let mut input = MemberIn::new(alex, "MGRMTH");
    input.deceased = true;
    input.conditions.push(FamilyCondition {
        kind: "cancer_ovary".into(),
        ..FamilyCondition::default()
    });
    let mut conn = w.db.pool.acquire().await?;
    let created = family::ancestors::create(&mut conn, &input, &manual_src(alex), "person", Some(alex_user)).await?;
    let alex_relative = family::get(&mut conn, created.id).await?.context("Alex's relative")?;
    let ancestor = alex_relative.ancestor_id.context("shared ancestor")?;
    family::ancestors::link_descendant(
        &mut conn,
        &alex_relative,
        sam,
        "MGRMTH",
        false,
        alex_user,
        &manual_src(sam),
    )
    .await?;
    family::ancestors::set_editor(&mut conn, ancestor, alex_user, sam, true).await?;
    let sam_relative = family::list(&mut conn, sam, true)
        .await?
        .into_iter()
        .find(|m| m.ancestor_id == Some(ancestor))
        .context("Sam's relative")?;
    let token = w
        .token(Tok {
            scopes: scopes(&["read:records"]),
            profiles: vec!["alex"],
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&token).await?;
    let args = json!({"profile": "alex", "view": "patterns", "limit": 100});
    let before = family_view(&client, args.clone()).await?;
    assert!(
        before["data"]["items"]
            .as_array()
            .context("patterns")?
            .iter()
            .any(|item| item["code"] == "fam.hboc" && item["src"].is_string()),
        "{before}"
    );

    let mut sam_edit = MemberIn::new(sam, "MGRMTH");
    sam_edit.deceased = true;
    sam_edit.conditions = input.conditions.clone();
    sam_edit.notes = Some("Synthetic note correction.".into());
    let change_set = family::ancestors::correct(&mut conn, &sam_relative, &sam_edit, sam_user).await?;
    let restricted_src: String =
        sqlx::query_scalar("select distinct src_id from family_authored_change where change_set = $1")
            .bind(change_set)
            .fetch_one(&mut *conn)
            .await?;
    let after = family_view(&client, args).await?;
    let pattern = after["data"]["items"]
        .as_array()
        .context("patterns")?
        .iter()
        .find(|item| item["code"] == "fam.hboc")
        .context("the visible relative still matches")?;
    assert!(pattern["src"].is_null(), "{pattern}");
    assert_eq!(pattern["based_on"], json!([]), "{pattern}");
    assert!(!after.to_string().contains(&restricted_src));
    Ok(())
}

#[tokio::test]
async fn promotion_keeps_a_profile_document_on_the_shared_link() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let agent = w.connect(&w.tok().await?).await?;
    let add = proposal(
        &agent,
        member_change(
            "add",
            None,
            json!({
                "relationship": "GGRFTH", "deceased": true, "attach_document_ids": [w.doc_id],
            }),
        ),
    )
    .await?;
    let ids = review(&w, &owner, add)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let visible = family_view(&agent, json!({"profile": "alex", "id": ids[0]})).await?;
    let row = &visible["data"]["items"][0];
    assert!(row["fields"]["documents"][0]["id"].is_string(), "{row}");
    let promotion = member_change("correct", Some(row), json!({"ancestor_record": true}));
    let promoted = proposal(&agent, promotion).await?;
    let ids = review(&w, &owner, promoted)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let current = family_view(&agent, json!({"profile": "alex", "id": ids[0]})).await?;
    let shared = &current["data"]["items"][0];
    assert_eq!(shared["fields"]["shared"], true, "{shared}");
    assert_eq!(shared["fields"]["documents"], row["fields"]["documents"], "{shared}");

    // The private document can still be detached through the shared link.
    let handle = shared["fields"]["documents"][0]["id"].clone();
    let detach = member_change("correct", Some(shared), json!({"detach_document_ids": [handle]}));
    let detached = proposal(&agent, detach).await?;
    let ids = review(&w, &owner, detached)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let after = family_view(&agent, json!({"profile": "alex", "id": ids[0]})).await?;
    assert!(
        after["data"]["items"][0]["fields"].get("documents").is_none(),
        "{after}"
    );
    Ok(())
}

/// A relative imported from a file stays on its profile: a proposal to share it is refused with the
/// reason and no detach guidance, and nothing is queued.
#[tokio::test]
async fn promotion_of_an_imported_relative_is_refused_before_queueing() -> R {
    let w = world().await?;
    let agent = w.connect(&w.tok().await?).await?;
    let alex = w.pid("alex");
    let mut relative = MemberIn::new(alex, "GGRFTH");
    relative.deceased = true;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        document_id: Some(w.doc_id),
        import_ref: Some("synthetic-register/FamilyMemberHistory/grandfather".into()),
        ..SrcIn::new("fhir_import")
    });
    let mut conn = w.conn().await?;
    let row = family::add(&mut conn, &relative, &imported, "import", None, None).await?;
    let queued = async |conn: &mut sqlx::PgConnection| -> anyhow::Result<i64> {
        Ok(
            sqlx::query_scalar("select count(*) from review_item where status = 'open'")
                .fetch_one(conn)
                .await?,
        )
    };
    let before = queued(&mut conn).await?;
    drop(conn);
    let visible = family_view(&agent, json!({"profile": "alex", "id": row.id})).await?;
    let promotion = member_change(
        "correct",
        Some(&visible["data"]["items"][0]),
        json!({"ancestor_record": true}),
    );
    let refused = agent.call("propose_change", promotion).await?.err();
    assert_eq!(refused["code"], "bad_input", "{refused}");
    assert_eq!(refused["message"], family::ancestors::PROMOTION_IMPORTED_MESSAGE);
    assert_eq!(refused["fix"], Value::Null, "{refused}");
    assert_eq!(queued(&mut *w.conn().await?).await?, before);
    let current = family::get(&mut *w.conn().await?, row.id).await?.expect("the relative");
    assert!(current.ancestor_id.is_none());
    Ok(())
}

/// A local correction does not make an imported relative shareable: after an approved correction the
/// current version has the agent's source, and a proposal to share it is still refused before queueing.
#[tokio::test]
async fn promotion_after_a_local_correction_of_an_imported_relative_is_refused() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let agent = w.connect(&w.tok().await?).await?;
    let alex = w.pid("alex");
    let mut relative = MemberIn::new(alex, "GGRFTH");
    relative.deceased = true;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        document_id: Some(w.doc_id),
        import_ref: Some("synthetic-register/FamilyMemberHistory/corrected-grandfather".into()),
        ..SrcIn::new("fhir_import")
    });
    let row = family::add(&mut *w.conn().await?, &relative, &imported, "import", None, None).await?;
    let visible = family_view(&agent, json!({"profile": "alex", "id": row.id})).await?;
    let correction = proposal(
        &agent,
        member_change(
            "correct",
            Some(&visible["data"]["items"][0]),
            json!({"notes": "Checked against the register."}),
        ),
    )
    .await?;
    let ids = review(&w, &owner, correction)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let successor = ids[0];
    assert_ne!(successor, row.id);
    let kind: String =
        sqlx::query_scalar("select s.kind from family_member m join src s on s.id = m.src_id where m.id = $1")
            .bind(successor)
            .fetch_one(&mut *w.conn().await?)
            .await?;
    assert_ne!(kind, "fhir_import");
    let queued = async |conn: &mut sqlx::PgConnection| -> anyhow::Result<i64> {
        Ok(
            sqlx::query_scalar("select count(*) from review_item where status = 'open'")
                .fetch_one(conn)
                .await?,
        )
    };
    let before = queued(&mut *w.conn().await?).await?;
    let current = family_view(&agent, json!({"profile": "alex", "id": successor})).await?;
    let promotion = member_change(
        "correct",
        Some(&current["data"]["items"][0]),
        json!({"ancestor_record": true}),
    );
    let refused = agent.call("propose_change", promotion).await?.err();
    assert_eq!(refused["code"], "bad_input", "{refused}");
    assert_eq!(refused["message"], family::ancestors::PROMOTION_IMPORTED_MESSAGE);
    assert_eq!(queued(&mut *w.conn().await?).await?, before);
    let stored = family::get(&mut *w.conn().await?, successor)
        .await?
        .expect("the relative");
    assert!(stored.ancestor_id.is_none());
    Ok(())
}

/// A correction of a relative read from a file keeps the deceased flag the file stated: a living
/// father whose heart attack contributed to death stays living after a notes-only correction.
#[tokio::test]
async fn a_notes_correction_of_an_imported_living_relative_keeps_him_living() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let agent = w.connect(&w.tok().await?).await?;
    let alex = w.pid("alex");
    let mut relative = MemberIn::new(alex, "FTH");
    relative.conditions = vec![ownhealth_core::family::FamilyCondition {
        kind: "mi".into(),
        contributed_to_death: Some(true),
        ..ownhealth_core::family::FamilyCondition::default()
    }];
    relative.from_file = true;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        document_id: Some(w.doc_id),
        import_ref: Some("synthetic-register/FamilyMemberHistory/living-father".into()),
        ..SrcIn::new("fhir_import")
    });
    let row = family::add(&mut *w.conn().await?, &relative, &imported, "import", None, None).await?;
    let imported_row = family::get(&mut *w.conn().await?, row.id)
        .await?
        .expect("the imported relative");
    assert!(!imported_row.deceased);
    let visible = family_view(&agent, json!({"profile": "alex", "id": row.id})).await?;
    let correction = proposal(
        &agent,
        member_change(
            "correct",
            Some(&visible["data"]["items"][0]),
            json!({"notes": "Checked against the register."}),
        ),
    )
    .await?;
    let ids = review(&w, &owner, correction)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let stored = family::get(&mut *w.conn().await?, ids[0])
        .await?
        .expect("the corrected relative");
    assert_ne!(stored.id, row.id);
    assert!(
        !stored.deceased,
        "a notes-only correction keeps the file's living relative living"
    );
    Ok(())
}

#[tokio::test]
async fn a_caregiver_promotion_keeps_a_hidden_document_without_revealing_it() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let agent = w.connect(&w.tok().await?).await?;
    let add = proposal(
        &agent,
        member_change(
            "add",
            None,
            json!({
                "relationship": "GGRFTH", "deceased": true, "attach_document_ids": [w.doc_id],
            }),
        ),
    )
    .await?;
    let ids = review(&w, &owner, add)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let scopes = scopes(&["read:records", "read:labs", "write:propose"]);
    ownhealth_core::access::set_grant(
        &mut *w.conn().await?,
        w.user("sam"),
        w.pid("alex"),
        "caregiver",
        Some(&scopes),
        None,
        None,
    )
    .await?;
    let token = w
        .token(Tok {
            user: "sam",
            scopes,
            ..Tok::default()
        })
        .await?;
    let sam = w.connect(&token).await?;
    let view = json!({"profile": "alex", "id": ids[0]});
    let visible = family_view(&sam, view.clone()).await?;
    assert!(visible["data"]["items"][0]["fields"]["documents"][0]["id"].is_string());

    sqlx::query("update document set flags = flags || jsonb_build_object('sensitive', true) where id = $1")
        .bind(w.doc_id)
        .execute(&w.db.pool)
        .await?;
    let hidden = family_view(&sam, view).await?;
    let row = &hidden["data"]["items"][0];
    assert!(row["fields"].get("documents").is_none(), "{row}");
    // A document the caregiver cannot open neither blocks the promotion nor shows in its answer.
    let promotion = member_change("correct", Some(row), json!({"ancestor_record": true}));
    let answer = sam.call("propose_change", promotion).await?.ok();
    assert!(!answer.to_string().contains(&w.doc_id.to_string()), "{answer}");
    let queued: Uuid = answer["data"]["proposal_id"].as_str().context("proposal id")?.parse()?;
    let ids = review(&w, &owner, queued)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let shared = family::get(&mut *w.conn().await?, ids[0])
        .await?
        .expect("the shared link");
    assert!(shared.ancestor_id.is_some());
    let kept = family::attached_documents(&mut *w.conn().await?, shared.id, &[w.doc_id]).await?;
    assert_eq!(kept, vec![w.doc_id], "the hidden document stays on the owner's link");

    // Detaching the hidden document answers like detaching an id that does not exist.
    let view = family_view(&sam, json!({"profile": "alex", "id": shared.id})).await?;
    let link = &view["data"]["items"][0];
    let mut answers = Vec::new();
    for id in [w.doc_id, Uuid::new_v4()] {
        let detach = member_change("correct", Some(link), json!({"detach_document_ids": [id]}));
        answers.push(sam.call("propose_change", detach).await?.err());
    }
    assert_eq!(answers[0]["code"], "unknown", "{}", answers[0]);
    assert_eq!(answers[0], answers[1]);
    Ok(())
}

/// A database error while resolving a detached profile document is reported as an error, never
/// taken for an unknown document.
#[tokio::test]
async fn a_database_error_resolving_a_detached_document_is_not_an_unknown_record() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let agent = w.connect(&w.tok().await?).await?;
    let add = proposal(
        &agent,
        member_change(
            "add",
            None,
            json!({"relationship": "GGRFTH", "deceased": true, "attach_document_ids": [w.doc_id]}),
        ),
    )
    .await?;
    let ids = review(&w, &owner, add)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let local = family_view(&agent, json!({"profile": "alex", "id": ids[0]})).await?;
    let promotion = member_change(
        "correct",
        Some(&local["data"]["items"][0]),
        json!({"ancestor_record": true}),
    );
    let promoted = proposal(&agent, promotion).await?;
    let ids = review(&w, &owner, promoted)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let current = family_view(&agent, json!({"profile": "alex", "id": ids[0]})).await?;
    let shared = current["data"]["items"][0].clone();
    let handle = shared["fields"]["documents"][0]["id"].clone();
    assert!(handle.is_string(), "{shared}");

    // Break the column the file permission check reads, so resolving the document fails.
    sqlx::query("alter table document rename column doc_type to doc_type_unavailable")
        .execute(&w.db.pool)
        .await?;
    let detach = member_change("correct", Some(&shared), json!({"detach_document_ids": [handle]}));
    let answer = agent.call("propose_change", detach).await;
    if let Ok(res) = &answer {
        assert!(res.is_error, "{answer:?}");
        assert_ne!(res.sc["code"], "unknown", "{answer:?}");
    }
    Ok(())
}

/// A proposal that changes only the birth year clears the old birth date and its precision on
/// approval, and a new birth date sets the birth year, so the review snapshot keeps their prior
/// values. A notes correction leaves them out.
#[tokio::test]
async fn a_birth_year_change_keeps_the_birth_date_it_clears_in_the_review_snapshot() -> R {
    let w = world().await?;
    let agent = w.connect(&w.tok().await?).await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let added = proposal(
        &agent,
        member_change("add", None, json!({"relationship": "FTH", "born_date": "1881-05-10"})),
    )
    .await?;
    let id = review(&w, &owner, added).await?.map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let rows = family_view(&agent, json!({"profile": "alex", "id": id})).await?;
    let target = &rows["data"]["items"][0];
    let previous = |proposal: Uuid| {
        let pool = w.db.pool.clone();
        async move {
            let fields: Value =
                sqlx::query_scalar("select payload -> 'previous_fields' from review_item where id = $1")
                    .bind(proposal)
                    .fetch_one(&pool)
                    .await?;
            Ok::<_, anyhow::Error>(fields)
        }
    };
    let year = proposal(
        &agent,
        member_change("correct", Some(target), json!({"born_year": 1880})),
    )
    .await?;
    let before = previous(year).await?;
    assert_eq!(before["born_date"], json!("1881-05-10"), "{before}");
    assert_eq!(before["born_precision"], json!("day"), "{before}");
    // A new birth date sets the birth year from the date, so its current value is kept too.
    let date = proposal(
        &agent,
        member_change("correct", Some(target), json!({"born_date": "1879-03"})),
    )
    .await?;
    let before = previous(date).await?;
    assert_eq!(before["born_year"], json!(1881), "{before}");
    assert_eq!(before["born_precision"], json!("day"), "{before}");
    let notes = proposal(
        &agent,
        member_change("correct", Some(target), json!({"notes": "Synthetic note"})),
    )
    .await?;
    let before = previous(notes).await?;
    assert!(before.get("born_date").is_none(), "{before}");
    assert!(before.get("born_precision").is_none(), "{before}");
    Ok(())
}

/// The values the review card shows for a change are the ones approval stores, for every field: a
/// default sex for the relationship, trimmed or emptied text, a year-precision date for a birth
/// year, the birth year a new date sets, the death age the dates imply, and `deceased` set by a
/// death date. Approval changes no field the card leaves out.
#[tokio::test]
async fn the_review_card_shows_what_approval_stores() -> R {
    let w = world().await?;
    let agent = w.connect(&w.tok().await?).await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let payload = |proposal: Uuid| {
        let pool = w.db.pool.clone();
        async move {
            let payload: Value = sqlx::query_scalar("select payload from review_item where id = $1")
                .bind(proposal)
                .fetch_one(&pool)
                .await?;
            Ok::<_, anyhow::Error>(payload)
        }
    };
    let stored = |id: Uuid| {
        let pool = w.db.pool.clone();
        async move {
            let row = ownhealth_core::family::get(&mut *pool.acquire().await?, id)
                .await?
                .context("stored relative")?;
            Ok::<_, anyhow::Error>(json!({
                "relationship": row.relationship, "display_name": row.display_name,
                "sex_at_birth": row.sex_at_birth, "born_year": row.born_year, "born_date": row.born_date,
                "born_precision": row.born_precision, "born_place": row.born_place, "deceased": row.deceased,
                "death_age": row.death_age, "death_date": row.death_date, "death_precision": row.death_precision,
                "death_place": row.death_place, "notes": row.notes, "conditions": row.conditions.0,
                "sensitivity": row.sensitivity,
            }))
        }
    };
    // The card's values are stored, and every field it leaves out keeps its value.
    let shows_what_is_stored = |card: &Value, before: &Value, after: &Value| -> R {
        let next = card["next_fields"].as_object().context("next fields")?;
        for (field, value) in after.as_object().context("stored")? {
            match next.get(field) {
                Some(shown) => assert_eq!(value, shown, "{field} as stored: {after}, card: {card}"),
                None => assert_eq!(
                    value, &before[field],
                    "approval changed {field}, which the card leaves out: {card}"
                ),
            }
        }
        Ok(())
    };
    let add = |fields: Value| member_change("add", None, fields);
    let added = proposal(
        &agent,
        add(json!({"relationship": "FTH", "display_name": "  Synthetic Grandad ", "born_date": "1881-05-10"})),
    )
    .await?;
    let card = payload(added).await?;
    assert_eq!(card["next_fields"]["sex_at_birth"], json!("male"), "{card}");
    assert_eq!(
        card["next_fields"]["display_name"],
        json!("Synthetic Grandad"),
        "{card}"
    );
    let mut id = review(&w, &owner, added).await?.map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let new = stored(id).await?;
    for (field, value) in new.as_object().context("stored")? {
        let shown = card["next_fields"].get(field);
        assert!(
            shown == Some(value)
                || shown.is_none() && (value.is_null() || value == &json!([]) || value == &json!(false)),
            "{field} stored as {value}, card: {card}"
        );
    }
    let steps = [
        (
            json!({"death_date": "1950-06-02"}),
            json!({"deceased": true, "death_age": 69, "death_date": "1950-06-02", "death_precision": "day"}),
        ),
        (
            json!({"born_year": 1880}),
            json!({"born_year": 1880, "born_date": "1880", "born_precision": "year"}),
        ),
        (
            json!({"born_date": "1879-03"}),
            json!({"born_year": 1879, "born_date": "1879-03", "born_precision": "month", "death_age": 71}),
        ),
        (
            json!({"notes": "   ", "death_place": " Synthetic Town "}),
            json!({"notes": null, "death_place": "Synthetic Town"}),
        ),
    ];
    for (patch, shown) in steps {
        let before = stored(id).await?;
        let rows = family_view(&agent, json!({"profile": "alex", "id": id})).await?;
        let change = proposal(&agent, member_change("correct", Some(&rows["data"]["items"][0]), patch)).await?;
        let card = payload(change).await?;
        assert_eq!(card["next_fields"], shown, "{card}");
        id = review(&w, &owner, change)
            .await?
            .map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
        shows_what_is_stored(&card, &before, &stored(id).await?)?;
    }

    // A change that only attaches a file stores no field: the card says that, so the review page
    // can tell it from a proposal made before the server sent stored values (no `next_fields`).
    let rows = family_view(&agent, json!({"profile": "alex", "id": id})).await?;
    let change = proposal(
        &agent,
        member_change(
            "correct",
            Some(&rows["data"]["items"][0]),
            json!({"attach_document_ids": [w.doc_id]}),
        ),
    )
    .await?;
    let card = payload(change).await?;
    assert_eq!(card.get("next_fields"), Some(&json!({})), "{card}");

    // A relative with no birth details gets the birth year a new birth date implies.
    let added = proposal(&agent, add(json!({"relationship": "MTH"}))).await?;
    let id = review(&w, &owner, added).await?.map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let rows = family_view(&agent, json!({"profile": "alex", "id": id})).await?;
    let change = proposal(
        &agent,
        member_change(
            "correct",
            Some(&rows["data"]["items"][0]),
            json!({"born_date": "1879-03"}),
        ),
    )
    .await?;
    let card = payload(change).await?;
    assert_eq!(card["previous_fields"].get("born_year"), Some(&Value::Null), "{card}");
    assert_eq!(card["next_fields"]["born_year"], json!(1879), "{card}");
    let id = review(&w, &owner, change)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    assert_eq!(stored(id).await?["born_year"], json!(1879));
    Ok(())
}

/// A relative as 1.0.4 stored it from a file: born 2000, died at 80, no death date. 1.0.4 never
/// compared an age at death with the years since birth.
async fn imported_young_father(w: &World) -> anyhow::Result<Uuid> {
    let alex = w.pid("alex");
    let mut relative = MemberIn::new(alex, "FTH");
    (relative.born_year, relative.deceased, relative.death_age) = (Some(2000), true, Some(80));
    relative.queued_before_dates = true;
    relative.from_file = true;
    let imported = SrcRef::New(SrcIn {
        profile_id: Some(alex),
        document_id: Some(w.doc_id),
        import_ref: Some("synthetic-register/FamilyMemberHistory/young-father".into()),
        ..SrcIn::new("fhir_import")
    });
    Ok(
        family::add(&mut *w.conn().await?, &relative, &imported, "import", None, None)
            .await?
            .id,
    )
}

#[tokio::test]
async fn a_notes_correction_keeps_an_imported_death_age_the_years_since_birth_rule_out() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let agent = w.connect(&w.tok().await?).await?;
    let id = imported_young_father(&w).await?;
    let visible = family_view(&agent, json!({"profile": "alex", "id": id})).await?;
    let row = &visible["data"]["items"][0];
    // a correction that changes a date field is checked in full
    let refused = agent
        .call(
            "propose_change",
            member_change("correct", Some(row), json!({"death_age": 81})),
        )
        .await?
        .err();
    assert_eq!(refused["code"], "bad_input", "{refused}");
    let correction = proposal(
        &agent,
        member_change("correct", Some(row), json!({"notes": "Checked against the register."})),
    )
    .await?;
    let ids = review(&w, &owner, correction)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
    let stored = family::get(&mut *w.conn().await?, ids[0])
        .await?
        .expect("the corrected relative");
    assert_ne!(stored.id, id);
    assert_eq!(
        (
            stored.born_year,
            stored.death_age,
            stored.deceased,
            stored.notes.as_deref()
        ),
        (Some(2000), Some(80), true, Some("Checked against the register.")),
        "a notes correction keeps the age at death 1.0.4 stored"
    );
    Ok(())
}

#[tokio::test]
async fn unlinking_a_hidden_relative_answers_the_same_whatever_its_hidden_conditions() -> R {
    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    // the token reads Alex, not Carmen, so a relative linked to Carmen is masked
    let agent = w.connect(&w.tok().await?).await?;
    let alex = w.pid("alex");
    let contributing = json!([{"condition_kind": "mi", "contributed_to_death": true}]);
    let mut answers = Vec::new();
    for hidden_contribution in [true, false] {
        let mut mother = MemberIn::new(alex, "MTH");
        mother.born_year = Some(1955);
        mother.conditions = vec![FamilyCondition {
            kind: if hidden_contribution { "mi" } else { "t2d" }.into(),
            contributed_to_death: hidden_contribution.then_some(true),
            ..FamilyCondition::default()
        }];
        mother.from_file = true;
        let imported = SrcRef::New(SrcIn {
            profile_id: Some(alex),
            document_id: Some(w.doc_id),
            import_ref: Some(format!(
                "synthetic-register/FamilyMemberHistory/mother-{hidden_contribution}"
            )),
            ..SrcIn::new("fhir_import")
        });
        let row = family::add(
            &mut *w.conn().await?,
            &mother,
            &imported,
            "import",
            None,
            Some(w.pid("carmen")),
        )
        .await?;
        assert!(
            !family::get(&mut *w.conn().await?, row.id)
                .await?
                .expect("the mother")
                .deceased
        );
        let page = family_view(&agent, json!({"profile": "alex", "id": row.id})).await?;
        let item = &page["data"]["items"][0];
        assert!(item["fields"].get("conditions").is_none(), "{item}");
        let living = agent
            .call(
                "propose_change",
                member_change(
                    "correct",
                    Some(item),
                    json!({"linked_profile": null, "conditions": contributing, "deceased": false}),
                ),
            )
            .await?;
        let living = if living.is_error {
            living.sc["code"].as_str().unwrap_or_default().to_string()
        } else {
            "queued".to_string()
        };
        let unlinked = proposal(
            &agent,
            member_change(
                "correct",
                Some(item),
                json!({"linked_profile": null, "conditions": contributing}),
            ),
        )
        .await?;
        let ids = review(&w, &owner, unlinked)
            .await?
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        let stored = family::get(&mut *w.conn().await?, ids[0])
            .await?
            .expect("the unlinked mother");
        answers.push((living, stored.deceased));
    }
    assert_eq!(
        answers[0], answers[1],
        "the answer must not depend on conditions the caller cannot read"
    );
    assert_eq!(answers[0], ("bad_input".to_string(), true));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_relative_made_sensitive_during_a_paged_read_is_left_out() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let first = shared_for_test(&w, "FTH").await?;
    let member = shared_for_test(&w, "GGRFTH").await?;
    let token = w
        .token(Tok {
            scopes: scopes(&["read:records", "write:propose"]),
            ..Tok::default()
        })
        .await?;
    let agent = w.connect(&token).await?;
    // the first page pins the read's cutoff; the next page reads the relatives as of then
    let mut args = json!({"profile": "alex", "limit": 1});
    let first_page = family_view(&agent, args.clone()).await?;
    assert_eq!(first_page["data"]["items"][0]["id"], json!(first.id));
    args["cursor"] = first_page["next_cursor"].clone();
    assert!(args["cursor"].is_string());
    let listed = |page: &Value| {
        page["data"]["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["id"] == json!(member.id)))
    };
    assert!(
        listed(&family_view(&agent, args.clone()).await?),
        "listed while it is not sensitive"
    );

    // This database only: the relatives read waits on an advisory lock the test holds, after the
    // statement has taken its snapshot. The sensitive correction commits while it waits.
    sqlx::query(
        "create function test_wait_for_gate() returns boolean language plpgsql as $$
         begin perform pg_advisory_lock_shared(1717); perform pg_advisory_unlock_shared(1717); return true; end $$",
    )
    .execute(&w.db.pool)
    .await?;
    sqlx::query(
        "create or replace view family_member_access as
         select m.id, m.src_id, m.profile_id,
           case when not test_wait_for_gate() then null
                when m.ancestor_id is null then cardinality(m.sensitivity) > 0
                else coalesce(s.sensitive, true) end as sensitive,
           m.ancestor_id is not null and (a.id is null or v.member_id is null) as unavailable
         from family_member m
         join profile p on p.id = m.profile_id
         left join family_ancestor a on a.id = m.ancestor_id and a.household_id = p.household_id
         left join family_ancestor_sensitive s on s.ancestor_id = a.id
         left join family_link_visible v on v.member_id = m.id",
    )
    .execute(&w.db.pool)
    .await?;
    let pool = w.db.pool.clone();
    let mut gate = pool.acquire().await?;
    sqlx::query("select pg_advisory_lock(1717)").execute(&mut *gate).await?;
    let correct_while_waiting = async {
        loop {
            // only the relatives read itself may wait here; an earlier statement never matches
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database()
                 and wait_event = 'advisory' and query like '%join family_member_access visible%')",
            )
            .fetch_one(&pool)
            .await?;
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let mut writer = pool.begin().await?;
        let current = family::get(&mut writer, member.id)
            .await?
            .context("the shared relative")?;
        let mut sensitive = MemberIn::new(alex, "GGRFTH");
        sensitive.deceased = true;
        sensitive.sensitivity = vec!["mental_health".into()];
        family::ancestors::correct(&mut writer, &current, &sensitive, w.user("alex")).await?;
        writer.commit().await?;
        sqlx::query("select pg_advisory_unlock(1717)")
            .execute(&mut *gate)
            .await?;
        anyhow::Ok(())
    };
    let (page, corrected) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(family_view(&agent, args.clone()), correct_while_waiting)
    })
    .await?;
    corrected?;
    let page = page?;
    assert!(
        !listed(&page),
        "a relative sensitive now needs read:sensitive, even on a page read as of an earlier time"
    );
    // and the page answers as one read after the change: nothing tells that a relative was there
    let after = family_view(&agent, args).await?;
    assert_eq!(
        (&page["data"], &page["withheld"]),
        (&after["data"], &after["withheld"]),
        "{page}"
    );
    Ok(())
}

/// A wearable file whose provider cannot be named stays out of every MCP read, the family view
/// included: a local or a shared relative lists only its other files, and a proposal cannot name it.
#[tokio::test]
async fn a_wearable_file_with_no_known_provider_stays_out_of_the_family_view() -> R {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};

    let w = world().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let agent = w.connect(&w.tok().await?).await?;
    let bytes = b"Synthetic wearable export";
    let sha = w.rt.blobs.put_bytes(BlobOwner::Reference, bytes)?;
    let upload = NewDocument::upload(
        w.family.household_id,
        Some(w.pid("alex")),
        &sha,
        "text/plain",
        bytes.len() as i64,
    );
    let wearable = create_document(&mut *w.conn().await?, &upload).await?.id;
    // a wearable file with no provider flag and no samples: the MCP document gate withholds it
    sqlx::query("update document set doc_type = 'wearables', flags = '{}' where id = $1")
        .bind(wearable)
        .execute(&w.db.pool)
        .await?;

    let mut members = Vec::new();
    for relationship in ["GGRFTH", "GGRMTH"] {
        let add = member_change(
            "add",
            None,
            json!({"relationship": relationship, "deceased": true, "attach_document_ids": [w.doc_id]}),
        );
        let add = proposal(&agent, add).await?;
        let ids = review(&w, &owner, add)
            .await?
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        members.push(ids[0]);
    }
    let local = family_view(&agent, json!({"profile": "alex", "id": members[1]})).await?;
    let promotion = member_change(
        "correct",
        Some(&local["data"]["items"][0]),
        json!({"ancestor_record": true}),
    );
    let promoted = proposal(&agent, promotion).await?;
    members[1] = review(&w, &owner, promoted)
        .await?
        .map_err(|err| anyhow::anyhow!("{err:?}"))?[0];

    for (member, shared) in [(members[0], false), (members[1], true)] {
        sqlx::query("insert into family_member_document values ($1, $2)")
            .bind(member)
            .bind(wearable)
            .execute(&w.db.pool)
            .await?;
        let view = family_view(&agent, json!({"profile": "alex", "id": member})).await?;
        let fields = &view["data"]["items"][0]["fields"];
        assert_eq!(fields.get("shared").is_some(), shared, "{view}");
        assert_eq!(fields["documents"].as_array().map(Vec::len), Some(1), "{view}");
    }

    let probe = member_change(
        "add",
        None,
        json!({"relationship": "GGRFTH", "deceased": true, "attach_document_ids": [wearable]}),
    );
    let refused = agent.call("propose_change", probe).await?.err();
    assert_eq!(refused["code"], "unknown", "{refused}");
    Ok(())
}

#[tokio::test]
async fn family_members_page_batches_evidence_and_preserves_order_across_pages() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let user = w.user("alex");

    // 8 shared ancestors (each with 2 visible docs; one also has a sensitive doc)
    for i in 0..8 {
        let member = shared_for_test(&w, "GGRFTH").await?;
        let ancestor = member.ancestor_id.context("ancestor")?;
        for j in 0..2 {
            sqlx::query(
                "insert into family_ancestor_document (ancestor_id, uploaded_by, blob_sha256, mime, size_bytes, filename, attached_at, sensitivity)
                 select $1, $2, blob_sha256, mime, size_bytes, $4, clock_timestamp(), false from document where id = $3",
            )
            .bind(ancestor)
            .bind(user)
            .bind(w.doc_id)
            .bind(format!("synth-anc-{i}-{j}.pdf"))
            .execute(&w.db.pool)
            .await?;
        }
        if i == 0 {
            sqlx::query(
                "insert into family_ancestor_document (ancestor_id, uploaded_by, blob_sha256, mime, size_bytes, filename, attached_at, sensitivity)
                 select $1, $2, blob_sha256, mime, size_bytes, 'synth-anc-sensitive.pdf', clock_timestamp(), true from document where id = $3",
            )
            .bind(ancestor)
            .bind(user)
            .bind(w.doc_id)
            .execute(&w.db.pool)
            .await?;
        }
    }

    // 8 local relatives (each linked to Alex's synthetic document)
    for _ in 0..8 {
        let mut m = MemberIn::new(alex, "MAUNT");
        m.notes = Some("Synthetic local relative".into());
        let mut conn = w.conn().await?;
        let added = family::add(&mut conn, &m, &manual_src(alex), "person", None, None).await?;
        sqlx::query("insert into family_member_document values ($1, $2)")
            .bind(added.id)
            .bind(w.doc_id)
            .execute(&mut *conn)
            .await?;
    }

    let token = w
        .token(Tok {
            scopes: scopes(&["read:records"]),
            ..Tok::default()
        })
        .await?;
    let agent = w.connect(&token).await?;

    // PostgreSQL 15+ defers per-backend table-stat flushes for up to 1000 ms after a backend's
    // previous flush (PGSTAT_MIN_INTERVAL). Sleeping >1.1 s, acquiring every open connection in the
    // shared pool at once, and running a trivial statement on each forces every backend to flush
    // its pending stats before pg_stat_clear_snapshot() reads the counters.
    let flush_and_read_table_scans = |pool: sqlx::PgPool| async move {
        tokio::time::sleep(std::time::Duration::from_millis(1150)).await;
        let count = pool.size().max(1) as usize;
        let mut conns = Vec::with_capacity(count);
        for _ in 0..count {
            let mut conn = pool.acquire().await?;
            sqlx::query("select 1").execute(&mut *conn).await?;
            conns.push(conn);
        }
        drop(conns);
        let mut conn = pool.acquire().await?;
        sqlx::query("select pg_stat_clear_snapshot()")
            .execute(&mut *conn)
            .await?;
        let anc: i64 = sqlx::query_scalar(
            "select coalesce(seq_scan, 0) + coalesce(idx_scan, 0) from pg_stat_user_tables where relname = 'family_ancestor_document'",
        )
        .fetch_one(&mut *conn)
        .await?;
        let loc: i64 = sqlx::query_scalar(
            "select coalesce(seq_scan, 0) + coalesce(idx_scan, 0) from pg_stat_user_tables where relname = 'family_member_document'",
        )
        .fetch_one(&mut *conn)
        .await?;
        Ok::<(i64, i64), anyhow::Error>((anc, loc))
    };

    // Walk all pages with limit=6 (at least 3 pages across 16+ relatives).
    let (anc_before, loc_before) = flush_and_read_table_scans(w.db.pool.clone()).await?;
    let mut paged_items = Vec::new();
    let mut cursor: Option<Value> = None;
    let mut page_num = 0usize;
    let mut expected_anc_scans = 0i64;
    let mut expected_loc_scans = 0i64;
    loop {
        page_num += 1;
        let mut args = json!({"profile": "alex", "limit": 6});
        if let Some(c) = &cursor {
            args["cursor"] = c.clone();
        }
        let page = family_view(&agent, args).await?;
        let items = page["data"]["items"].as_array().context("page items")?;
        if items.iter().any(|item| item["fields"]["shared"] == true) {
            expected_anc_scans += 1;
            // the shared links' own profile documents load in one batch of their own
            expected_loc_scans += 1;
        }
        if items.iter().any(|item| item["fields"]["shared"] != true) {
            expected_loc_scans += 1;
        }
        paged_items.extend(items.iter().cloned());
        if page["next_cursor"].is_null() {
            break;
        }
        cursor = Some(page["next_cursor"].clone());
    }
    let (anc_after, loc_after) = flush_and_read_table_scans(w.db.pool.clone()).await?;
    let total_anc_scans = anc_after - anc_before;
    let total_loc_scans = loc_after - loc_before;
    eprintln!(
        "total across {page_num} pages: anc_scans={total_anc_scans} (expected {expected_anc_scans}), loc_scans={total_loc_scans} (expected {expected_loc_scans})"
    );
    assert!(page_num >= 3, "expected at least 3 pages, got {page_num}");
    assert!(expected_anc_scans >= 2 && expected_loc_scans >= 2);
    assert_eq!(
        total_anc_scans, expected_anc_scans,
        "expected exactly {expected_anc_scans} batched scans on family_ancestor_document, got {total_anc_scans}"
    );
    assert_eq!(
        total_loc_scans, expected_loc_scans,
        "expected exactly {expected_loc_scans} batched scans on family_member_document, got {total_loc_scans}"
    );

    // Compare against large-page output (following next_cursor on byte-budget trim)
    let mut expected_items = Vec::new();
    let mut ref_cursor: Option<Value> = None;
    loop {
        let mut args = json!({"profile": "alex", "limit": 50});
        if let Some(c) = &ref_cursor {
            args["cursor"] = c.clone();
        }
        let p = family_view(&agent, args).await?;
        assert!(
            !p.to_string().contains("synth-anc-sensitive.pdf"),
            "sensitive ancestor evidence must stay hidden"
        );
        expected_items.extend(p["data"]["items"].as_array().context("all items")?.iter().cloned());
        if p["next_cursor"].is_null() {
            break;
        }
        ref_cursor = Some(p["next_cursor"].clone());
    }
    assert!(
        expected_items.len() >= 16,
        "expected >= 16 relatives, got {}",
        expected_items.len()
    );
    assert_eq!(
        paged_items, expected_items,
        "paged items and ordering must match unpaged output identically"
    );
    Ok(())
}

/// A tagged FHIR file on `profile` naming great-grandfather Tomás (died `died`, with `note`), stored
/// and imported. `sensitive` marks the file as holding a sensitive resource besides the relative.
async fn tomas_file(
    w: &World,
    profile: &str,
    patient: &str,
    died: &str,
    note: Option<&str>,
    sensitive: bool,
) -> anyhow::Result<Uuid> {
    use ownhealth_core::blobs::BlobOwner;
    use ownhealth_core::documents::{NewDocument, create_document};
    let pid = w.pid(profile);
    let mut c = w.conn().await?;
    let person = ownhealth_core::access::get_profile(&mut c, pid)
        .await?
        .context("profile")?;
    let mut relative = json!({
        "resourceType": "FamilyMemberHistory", "id": "tomas", "status": "completed",
        "patient": {"reference": "Patient/subject"}, "name": "Tomás Ortega", "deceasedDate": died,
        "relationship": {"coding": [{"system": family::ROLE_CODE, "code": "GGRFTH"}]},
        "meta": {"tag": [{"system": family::ancestors::FHIR_TAG, "code": "tomas"}]},
    });
    if let Some(note) = note {
        relative["note"] = json!([{"text": note}]);
    }
    let bundle = json!({"resourceType": "Bundle", "type": "collection", "id": Uuid::new_v4().to_string(), "entry": [
        {"resource": {"resourceType": "Patient", "id": "subject", "name": [{"text": person.display_name}],
            "birthDate": person.birth_date,
            "identifier": [{"system": "urn:synthetic-register", "value": patient}]}},
        {"fullUrl": "https://fhir.synthetic.example/r4/FamilyMemberHistory/tomas", "resource": relative},
    ]});
    let bytes = serde_json::to_vec(&bundle)?;
    let sha = w.rt.blobs.put_bytes(BlobOwner::Profile(pid), &bytes)?;
    let doc = create_document(
        &mut c,
        &NewDocument {
            filename: Some("relatives.json"),
            ..NewDocument::upload(
                w.family.household_id,
                Some(pid),
                &sha,
                "application/fhir+json",
                bytes.len() as i64,
            )
        },
    )
    .await?;
    if sensitive {
        sqlx::query("update document set flags = flags || '{\"sensitive\": true}' where id = $1")
            .bind(doc.id)
            .execute(&mut *c)
            .await?;
    }
    ownhealth_ingest_structured::fhir::import_fhir(&mut c, &w.rt.blobs, doc.id).await?;
    Ok(doc.id)
}

/// Approve the open family item of `doc` as `user`, taking every field, with the preview's digest.
async fn approve_file(w: &World, doc: Uuid, user: &str) -> R {
    let mut c = w.conn().await?;
    let id: Uuid = sqlx::query_scalar(
        "select id from review_item where document_id = $1 and kind like 'family_%' and status = 'open'",
    )
    .bind(doc)
    .fetch_one(&mut *c)
    .await?;
    let item = ownhealth_core::review::get_item(&mut c, id).await?.context("item")?;
    let preview = family::intake::preview(&mut c, &item, w.user(user), None).await?;
    let edits = json!({"digest_seen": preview["digest"]});
    ownhealth_core::review::accept(&mut c, id, w.user(user), Some(&edits)).await?;
    Ok(())
}

/// Every member row of Alex's profile from `args` on, following the cursor to the end.
async fn all_pages(client: &Client, mut args: Value) -> anyhow::Result<Vec<Value>> {
    let mut rows = Vec::new();
    loop {
        let page = family_view(client, args.clone()).await?;
        rows.extend(page["data"]["items"].as_array().cloned().unwrap_or_default());
        if page["next_cursor"].is_null() {
            return Ok(rows);
        }
        args["cursor"] = page["next_cursor"].clone();
    }
}

/// Two manual relatives of Alex, so a first page of one row leaves a cursor that covers the rest.
async fn first_relatives(w: &World) -> R {
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    for (relationship, name) in [
        ("MTH", "Synthetic first relative"),
        ("FTH", "Synthetic second relative"),
    ] {
        let mut member = MemberIn::new(alex, relationship);
        member.display_name = Some(name.into());
        family::add(&mut c, &member, &manual_src(alex), "person", None, None).await?;
    }
    Ok(())
}

fn mentions(rows: &[Value], text: &str) -> bool {
    rows.iter().any(|r| r.to_string().contains(text))
}

/// Whether the first page and the pages after it show both manual relatives of `first_relatives`,
/// in whichever order they sort.
fn covers_both(first: &Value, rest: &[Value]) -> bool {
    let mut rows = first["data"]["items"].as_array().cloned().unwrap_or_default();
    rows.extend(rest.iter().cloned());
    mentions(&rows, "Synthetic first relative") && mentions(&rows, "Synthetic second relative")
}

/// Finding 3 of the #305 review: an MCP cursor captured while a sensitive file fed a shared relative
/// never shows what that file said, after the file is retracted, to a token without sensitive
/// access. The relative is sensitive at the captured version, so the old cursor withholds it.
#[tokio::test]
async fn an_old_cursor_never_shows_what_a_sensitive_file_said() -> R {
    let w = world().await?;
    first_relatives(&w).await?;
    tomas_file(&w, "alex", "synthetic-alex", "1951", None, false).await?;
    let note = "a note only the sensitive file has";
    let sensitive = tomas_file(&w, "lucia", "synthetic-lucia", "1951", Some(note), true).await?;
    approve_file(&w, sensitive, "alex").await?;
    let token = w
        .token(Tok {
            profiles: vec!["alex"],
            scopes: scopes(&["read:records"]),
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&token).await?;
    let args = json!({"profile": "alex", "view": "members", "limit": 1});
    let first = family_view(&client, args.clone()).await?;
    assert!(first["next_cursor"].is_string(), "{first}");

    let mut c = w.conn().await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut c, sensitive, "synthetic withdrawal")
        .await?;
    drop(c);
    let mut rest = args.clone();
    rest["cursor"] = first["next_cursor"].clone();
    let old = all_pages(&client, rest).await?;
    assert!(covers_both(&first, &old), "the cursor pages are real: {old:?}");
    assert!(!mentions(&old, note), "{old:?}");
    assert!(
        !mentions(&old, "Tomás"),
        "the relative was sensitive at the cursor's version: {old:?}"
    );
    let now = all_pages(&client, args).await?;
    assert!(mentions(&now, "Tomás") && !mentions(&now, note), "{now:?}");
    Ok(())
}

/// Finding 10 of the #305 review: a shared relative whose first file moved away still shows on MCP
/// while another file of the profile feeds it, as it does over HTTP.
#[tokio::test]
async fn a_shared_relative_shows_while_any_file_still_feeds_it() -> R {
    let w = world().await?;
    let first = tomas_file(&w, "alex", "synthetic-alex", "1951", None, false).await?;
    tomas_file(&w, "alex", "synthetic-alex", "1951", None, false).await?;
    let mut c = w.conn().await?;
    family::shared::lock_history(&mut c, w.family.household_id).await?;
    family::intake::close(&mut c, first, "moved").await?;
    sqlx::query("update document set profile_id = $1 where id = $2")
        .bind(w.pid("sam"))
        .bind(first)
        .execute(&mut *c)
        .await?;
    family::intake::reroute_document(&mut c, first, w.pid("sam")).await?;
    drop(c);
    let token = w
        .token(Tok {
            profiles: vec!["alex"],
            scopes: scopes(&["read:records"]),
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&token).await?;
    let rows = all_pages(&client, json!({"profile": "alex", "view": "members"})).await?;
    assert!(mentions(&rows, "Tomás"), "{rows:?}");
    Ok(())
}

/// Finding 17 of the #305 review: a link committed after an MCP cursor was captured, by a writer
/// that began before it, does not show on the old cursor; a fresh read shows it.
#[tokio::test]
async fn a_link_committed_after_the_cursor_does_not_show_on_it() -> R {
    let w = world().await?;
    first_relatives(&w).await?;
    let sam = w.pid("sam");
    let mut member = MemberIn::new(sam, "GGRFTH");
    member.deceased = true;
    member.display_name = Some("Synthetic late link".into());
    let mut c = w.conn().await?;
    let created = family::ancestors::create(&mut c, &member, &manual_src(sam), "person", Some(w.user("sam"))).await?;
    let shared = family::get(&mut c, created.id).await?.context("shared relative")?;
    drop(c);
    let token = w
        .token(Tok {
            profiles: vec!["alex"],
            scopes: scopes(&["read:records"]),
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&token).await?;
    let args = json!({"profile": "alex", "view": "members", "limit": 1});

    // the writer links the relative to Alex and pauses before commit; the reader captures meanwhile
    let mut writer = w.db.pool.begin().await?;
    family::ancestors::link_descendant(
        &mut writer,
        &shared,
        w.pid("alex"),
        "GGRFTH",
        false,
        w.user("sam"),
        &manual_src(w.pid("alex")),
    )
    .await?;
    let read = tokio::time::timeout(std::time::Duration::from_secs(20), family_view(&client, args.clone()));
    let first = read.await.context("the read waited on the uncommitted link")??;
    writer.commit().await?;
    assert!(first["next_cursor"].is_string(), "{first}");

    let mut rest = args.clone();
    rest["cursor"] = first["next_cursor"].clone();
    let old = all_pages(&client, rest).await?;
    assert!(covers_both(&first, &old), "the cursor pages are real: {old:?}");
    assert!(!mentions(&old, "Synthetic late link"), "{old:?}");
    let now = all_pages(&client, args).await?;
    assert!(mentions(&now, "Synthetic late link"), "{now:?}");
    Ok(())
}

/// A pedigree cursor keeps an edge that a relink moved after the cursor was captured (#328 review
/// round 14): Alex's file endpoint of Tomás has two edges, the first page shows one, Alex's file
/// leaves while Lucía's keeps Tomás available, and a person links Tomás to Alex again by hand, which
/// supersedes the endpoint and moves its edges. The rest of the old cursor still shows the other
/// edge, at the link Alex's read shows for Tomás.
#[tokio::test]
async fn a_pedigree_cursor_keeps_an_edge_a_relink_moved() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let on_alex = tomas_file(&w, "alex", "synthetic-alex", "1951", None, false).await?;
    let on_lucia = tomas_file(&w, "lucia", "synthetic-lucia", "1951", None, false).await?;
    approve_file(&w, on_lucia, "alex").await?;
    let mut c = w.conn().await?;
    let endpoint = family::list(&mut c, alex, true)
        .await?
        .into_iter()
        .find(|m| m.ancestor_id.is_some())
        .context("Alex's link to Tomás")?;
    for relationship in ["PGRFTH", "PGRMTH"] {
        let mut member = MemberIn::new(alex, relationship);
        member.display_name = Some(format!("Synthetic {relationship}"));
        let child = family::add(&mut c, &member, &manual_src(alex), "person", None, None).await?;
        let edge = family::EdgeIn {
            profile_id: alex,
            from_member_id: endpoint.id,
            to_member_id: Some(child.id),
            relationship: "parent_of".into(),
        };
        family::add_edge(&mut c, &edge, &manual_src(alex), "person", None).await?;
    }
    drop(c);
    let token = w
        .token(Tok {
            profiles: vec!["alex"],
            scopes: scopes(&["read:records"]),
            ..Tok::default()
        })
        .await?;
    let client = w.connect(&token).await?;
    let args = json!({"profile": "alex", "view": "pedigree", "limit": 1});
    let first = family_view(&client, args.clone()).await?;
    assert_eq!(first["data"]["items"].as_array().map(Vec::len), Some(1), "{first}");
    assert!(first["next_cursor"].is_string(), "{first}");

    let mut c = w.conn().await?;
    ownhealth_ingest_structured::retract::retract_document_facts_as_system(&mut c, on_alex, "synthetic withdrawal")
        .await?;
    let source = family::list(&mut c, w.pid("lucia"), true)
        .await?
        .into_iter()
        .find(|m| m.ancestor_id.is_some())
        .context("Lucía's link to Tomás")?;
    family::ancestors::link_descendant(
        &mut c,
        &source,
        alex,
        "GGRFTH",
        false,
        w.user("alex"),
        &manual_src(alex),
    )
    .await?;
    let relinked = family::list(&mut c, alex, true)
        .await?
        .into_iter()
        .find(|m| m.ancestor_id.is_some())
        .context("Alex's manual link")?;
    assert!(
        relinked.id != endpoint.id,
        "positive control: the relink supersedes the endpoint"
    );
    drop(c);

    let mut rest = args.clone();
    rest["cursor"] = first["next_cursor"].clone();
    let old = all_pages(&client, rest).await?;
    assert_eq!(
        old.len(),
        1,
        "the captured second edge stays on the old cursor: {old:?}"
    );
    assert!(old[0]["id"] != first["data"]["items"][0]["id"], "{old:?}");
    let now = all_pages(&client, args).await?;
    assert_eq!(now.len(), 2, "a fresh read shows both moved edges: {now:?}");
    Ok(())
}

/// Promoting a local relative with generic restriction (`restricted = true`, empty `sensitivity`)
/// must keep the resulting shared ancestor hidden from non-sensitive readers without inventing
/// a clinical sensitivity category.
#[tokio::test]
async fn promoting_a_restricted_local_relative_keeps_it_hidden_from_non_sensitive_readers() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let owner = Principal::session(w.user("alex"), w.family.household_id);

    // Create a deceased local relative with generic restriction, no sensitivity category, and private notes.
    let mut conn = w.conn().await?;
    let mut local_in = MemberIn::new(alex, "GGRFTH");
    local_in.display_name = Some("Restricted Ancestor".into());
    local_in.deceased = true;
    local_in.death_date = Some("1958".into());
    local_in.notes = Some("Private restricted note".into());
    local_in.restricted = true;
    let local = family::add(&mut conn, &local_in, &manual_src(alex), "person", None, None).await?;
    drop(conn);

    // Propose promotion via MCP with a sensitive-access token, changing only ancestor_record = true.
    let sensitive_tok = w
        .token(Tok {
            profiles: vec!["alex"],
            scopes: scopes(&["read:records", "read:sensitive", "write:propose"]),
            ..Tok::default()
        })
        .await?;
    let sensitive_client = w.connect(&sensitive_tok).await?;
    let before = family_view(&sensitive_client, json!({"profile": "alex", "id": local.id})).await?;
    let prop = proposal(
        &sensitive_client,
        member_change(
            "correct",
            Some(&before["data"]["items"][0]),
            json!({"ancestor_record": true}),
        ),
    )
    .await?;
    let promoted_ids = review(&w, &owner, prop)
        .await?
        .map_err(|e| anyhow::anyhow!("accept failed: {e:?}"))?;
    let promoted_id = promoted_ids[0];

    // A non-sensitive reader (read:records only) must NOT see the promoted relative or its private notes.
    let plain_tok = w
        .token(Tok {
            profiles: vec!["alex"],
            scopes: scopes(&["read:records"]),
            ..Tok::default()
        })
        .await?;
    let plain_client = w.connect(&plain_tok).await?;
    let rows = all_pages(&plain_client, json!({"profile": "alex", "view": "members"})).await?;
    assert!(
        !mentions(&rows, "Restricted Ancestor") && !mentions(&rows, "Private restricted note"),
        "non-sensitive reader must not see promoted restricted relative: {rows:?}"
    );

    // The sensitive reader still sees it, with no invented clinical category.
    let mut conn = w.conn().await?;
    let hydrated = family::get(&mut conn, promoted_id)
        .await?
        .context("promoted relative")?;
    assert!(hydrated.is_sensitive(), "promoted relative must remain sensitive");
    assert!(
        hydrated.sensitivity.is_empty(),
        "promotion must not invent a clinical sensitivity category: {:?}",
        hydrated.sensitivity
    );
    Ok(())
}
