//! Disclosure and review-lifecycle tests for MCP v2 family history (`get_family_history`,
//! `propose_change` for `family_member` and `family_edge`).

mod common;

use common::*;
use ownhealth_core::family::{self, EdgeIn, FamilyCondition, MemberIn};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use serde_json::json;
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
    let retract_sens = no_sens
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "11111111-1111-4111-8111-111111111102",
                "record_kind": "family_member",
                "op": "retract",
                "target": {"id": sens_id, "version": "version_wrong"},
                "reason": "probe"
            }),
        )
        .await?
        .err();
    let retract_fake = no_sens
        .call(
            "propose_change",
            json!({
                "profile": "alex",
                "request_id": "11111111-1111-4111-8111-111111111103",
                "record_kind": "family_member",
                "op": "retract",
                "target": {"id": fake_id, "version": "version_wrong"},
                "reason": "probe"
            }),
        )
        .await?
        .err();
    assert_eq!(retract_sens, retract_fake);
    assert_eq!(retract_sens["code"], "unknown");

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
