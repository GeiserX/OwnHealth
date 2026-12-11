//! Agents read where each fact of a shared relative comes from and how it stands, and propose claims
//! on it through review (`get_family_history` views `evidence` and `revisions`, `propose_change` for
//! `family_claim`). Names are invented.

mod common;

use anyhow::Context;
use common::*;
use ownhealth_core::access::Principal;
use ownhealth_core::family::{self, MemberIn};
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

async fn shared_relative(w: &World) -> anyhow::Result<family::Member> {
    let alex = w.pid("alex");
    let mut member = MemberIn::new(alex, "GGRFTH");
    member.deceased = true;
    member.display_name = Some("Ansel Valegrove".into());
    member.born_year = Some(1879);
    member.notes = Some("Fictional parish register".into());
    let mut conn = w.conn().await?;
    let added =
        family::ancestors::create(&mut conn, &member, &manual_src(alex), "person", Some(w.user("alex"))).await?;
    family::get(&mut conn, added.id).await?.context("shared relative")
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

fn claim_change(profile: &str, op: &str, fields: Value, target: Option<&Value>) -> Value {
    let mut args = json!({"profile": profile, "record_kind": "family_claim", "op": op, "request_id": Uuid::new_v4()});
    if let Some(t) = target {
        args["target"] = json!({"id": t["id"], "version": t["version"]});
        args["reason"] = json!("Synthetic review");
    } else {
        args["fields"] = fields;
    }
    args
}

fn field<'a>(evidence: &'a Value, name: &str) -> &'a Value {
    evidence["data"]["items"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["field"] == name))
        .unwrap_or(&Value::Null)
}

#[tokio::test]
async fn an_agent_reads_how_each_fact_stands_and_proposes_claims_through_review() -> R {
    let w = world().await?;
    let relative = shared_relative(&w).await?;
    let id = relative.id.to_string();
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let agent = w.connect(&w.tok().await?).await?;
    let evidence = json!({"profile": "alex", "view": "evidence", "id": id});

    let before = agent.call("get_family_history", evidence.clone()).await?.ok();
    let born = field(&before, "born");
    assert_eq!(born["from"], "person", "{before}");
    assert_eq!(born["standing"], Value::Null);
    assert_eq!(born["claims"], json!([]));

    // a wrong field or assertion names the argument and what it accepts
    let bad = agent
        .call(
            "propose_change",
            claim_change(
                "alex",
                "add",
                json!({"relative": id, "field": "eye_colour", "assertion": "reported"}),
                None,
            ),
        )
        .await?
        .err();
    assert_eq!(bad["code"], "bad_input", "{bad}");
    assert!(bad["message"].as_str().unwrap_or_default().contains("field"), "{bad}");
    let documented = agent
        .call(
            "propose_change",
            claim_change(
                "alex",
                "add",
                json!({"relative": id, "field": "born", "assertion": "documented"}),
                None,
            ),
        )
        .await?
        .err();
    assert_eq!(documented["code"], "bad_input", "{documented}");
    assert!(
        documented["message"].as_str().unwrap_or_default().contains("document"),
        "{documented}"
    );

    // a proposal writes nothing until a person approves it
    let disputed =
        json!({"relative": id, "field": "born", "assertion": "disputed", "note": "A fictional letter gives 1880."});
    let proposed = proposal(&agent, claim_change("alex", "add", disputed, None)).await?;
    let pending = agent.call("get_family_history", evidence.clone()).await?.ok();
    assert_eq!(field(&pending, "born")["claims"], json!([]));
    let added = review(&w, &owner, proposed)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?[0];
    let review_item: Option<Uuid> = sqlx::query_scalar("select review_item_id from family_claim where id = $1")
        .bind(added)
        .fetch_one(&w.db.pool)
        .await?;
    assert_eq!(review_item, Some(proposed), "the claim keeps the review it came from");

    let after = agent.call("get_family_history", evidence.clone()).await?.ok();
    let born = field(&after, "born");
    assert_eq!(born["standing"], "disputed", "{after}");
    let claim = &born["claims"][0];
    assert_eq!(claim["id"], json!(added));
    assert_eq!(claim["assertion"], "disputed");
    assert_eq!(claim["by_you"], true);
    assert!(claim["note"].to_string().contains("1880"), "{claim}");

    // retracting it goes through review too, and the history keeps every change
    let retract = proposal(&agent, claim_change("alex", "retract", Value::Null, Some(claim))).await?;
    review(&w, &owner, retract)
        .await?
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let gone = agent.call("get_family_history", evidence).await?.ok();
    assert_eq!(field(&gone, "born")["claims"], json!([]));
    let again = agent
        .call(
            "propose_change",
            claim_change("alex", "retract", Value::Null, Some(claim)),
        )
        .await?
        .err();
    assert_eq!(again["code"], "unknown", "{again}");
    let revisions = agent
        .call(
            "get_family_history",
            json!({"profile": "alex", "view": "revisions", "id": id}),
        )
        .await?
        .ok();
    let first = &revisions["data"]["items"][0];
    assert_eq!(first["by_you"], true, "{revisions}");
    assert!(
        first["changes"].as_array().is_some_and(|c| !c.is_empty()),
        "{revisions}"
    );

    // both views need a shared relative
    let missing = agent
        .call("get_family_history", json!({"profile": "alex", "view": "evidence"}))
        .await?
        .err();
    assert_eq!(missing["code"], "bad_input", "{missing}");
    let unknown = agent
        .call(
            "get_family_history",
            json!({"profile": "alex", "view": "evidence", "id": Uuid::new_v4()}),
        )
        .await?
        .err();
    assert_eq!(unknown["code"], "unknown", "{unknown}");
    Ok(())
}

#[tokio::test]
async fn only_the_people_who_may_edit_a_shared_relative_can_propose_claims_on_it() -> R {
    let w = world().await?;
    let relative = shared_relative(&w).await?;
    let sam = w.pid("sam");
    let mut conn = w.conn().await?;
    // sam's profile shows the relative, but sam may not edit it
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
    let sam_link: Uuid = sqlx::query_scalar(
        "select id from family_member where profile_id = $1 and ancestor_id = $2 and status = 'current'",
    )
    .bind(sam)
    .bind(relative.ancestor_id)
    .fetch_one(&mut *conn)
    .await?;
    let token = w
        .token(Tok {
            user: "sam",
            profiles: vec!["sam"],
            ..Tok::default()
        })
        .await?;
    let agent = w.connect(&token).await?;
    let read = agent
        .call(
            "get_family_history",
            json!({"profile": "sam", "view": "evidence", "id": sam_link}),
        )
        .await?
        .ok();
    assert_eq!(
        field(&read, "born")["from"],
        "person",
        "a reader sees where facts come from"
    );
    let fields = json!({"relative": sam_link, "field": "born", "assertion": "reported"});
    let refused = agent
        .call("propose_change", claim_change("sam", "add", fields.clone(), None))
        .await?
        .err();
    assert_eq!(refused["code"], "unknown", "{refused}");

    // once the creator lets sam edit, the same proposal is accepted
    family::ancestors::set_editor(
        &mut conn,
        relative.ancestor_id.context("ancestor")?,
        w.user("alex"),
        sam,
        true,
    )
    .await?;
    agent
        .call("propose_change", claim_change("sam", "add", fields, None))
        .await?
        .ok();
    Ok(())
}
