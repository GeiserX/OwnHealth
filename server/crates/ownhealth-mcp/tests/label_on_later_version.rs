//! A record that a later version marks as sensitive is sensitive in its earlier versions too. An agent without
//! `read:sensitive` does not read it by asking for an earlier day or for the history. All data is made up.

mod common;

use common::*;
use ownhealth_core::access::all_scopes;
use ownhealth_core::observations::{CommitOptions, commit_observation, supersede_observation};
use ownhealth_core::provenance::SrcRef;
use ownhealth_core::records::{RecordIn, RecordOptions, add_record, supersede_record};
use serde_json::{Value, json};
use uuid::Uuid;

/// The first version is on file from 1 June, the one with the label from 20 June.
const BETWEEN: &str = "2026-06-10";
const MEDICINE: &str = "Quixomab 5 mg";
const LAB: &str = "Zorbulin marker";
const VALUE: &str = "187.31";

/// Backdate the two versions, which every write stamps with the clock.
async fn backdate(w: &World, table: &str, first: Uuid, second: Uuid) -> R {
    w.exec(&format!(
        "alter table {table} disable trigger user;
         update {table} set recorded_at = '2026-06-01T12:00:00Z', superseded_at = '2026-06-20T12:00:00Z' where id = '{first}';
         update {table} set recorded_at = '2026-06-20T12:00:00Z' where id = '{second}';
         alter table {table} enable trigger user;"
    ))
    .await
}

/// Alex's medicine and lab value: one version, or a second one that adds the sensitive label. The source of the first
/// version of each.
async fn person(labelled: bool) -> anyhow::Result<(World, [String; 2])> {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let src = || SrcRef::New(manual(alex));
    let medicine = |labels: Value| {
        RecordIn::from_json(
            "medication",
            json!({"profile_id": alex, "name": MEDICINE, "started": "2026-05-02", "sensitivity": labels}),
        )
    };
    let med = add_record(&mut c, &medicine(json!([]))?, &src(), RecordOptions::new("person")).await?;
    let lab = obs(LAB, VALUE, Some("mg/dL"), "ldl_c", Some("13457-7"), "2026-06-01")
        .high("130")
        .flag("H");
    let plain = commit_observation(&mut c, &lab.model(alex)?, &src(), CommitOptions::new("person")).await?;
    if labelled {
        let next = medicine(json!(["mental_health"]))?;
        let next = supersede_record(&mut c, med.id, &next, &src(), "person", "Synthetic label").await?;
        backdate(&w, "medication_statement", med.id, next.id).await?;
        let next = lab.sensitive("mental_health").model(alex)?;
        let next = supersede_observation(&mut c, plain.id, &next, &src(), "person", "Synthetic label", None).await?;
        backdate(&w, "observation", plain.id, next.id).await?;
    } else {
        w.exec(&format!(
            "alter table observation disable trigger user;
             update observation set recorded_at = '2026-06-01T12:00:00Z' where id = '{}';
             alter table observation enable trigger user;
             alter table medication_statement disable trigger user;
             update medication_statement set recorded_at = '2026-06-01T12:00:00Z' where id = '{}';
             alter table medication_statement enable trigger user;",
            plain.id, med.id
        ))
        .await?;
    }
    drop(c);
    Ok((w, [med.src_id, plain.src_id]))
}

/// Every page of an answer as one text; an error answer is a text too.
async fn told(agent: &Client, tool: &str, mut args: Value) -> anyhow::Result<String> {
    let mut all = String::new();
    for _ in 0..40 {
        let page = agent.call_tool(tool, args.clone()).await?;
        all.push_str(&page.sc.to_string());
        let Some(next) = page.sc["next_cursor"].as_str() else {
            return Ok(all);
        };
        args["cursor"] = json!(next);
    }
    anyhow::bail!("{tool} has more than 40 pages")
}

async fn agent(w: &World, sensitive: bool) -> anyhow::Result<Client> {
    let mut scopes = all_scopes();
    if !sensitive {
        scopes.remove("read:sensitive");
    }
    let token = w.tok_scopes(scopes).await?;
    w.set_limit(&token, "rate_per_min", 1_000_000).await?;
    w.connect_real(&token).await
}

/// The ways to ask `list_records` for a version that another one replaced. The tool takes no `as_of`.
fn list_calls(kind: &str) -> [(String, Value); 2] {
    ["history", "all"].map(|lifecycle| {
        (
            format!("list_records {kind}, lifecycle {lifecycle}"),
            json!({"profile": "alex", "kind": kind, "lifecycle": lifecycle}),
        )
    })
}

/// The answers of `list_records` in which an agent without `read:sensitive` still reads `text`. The same calls show it
/// to an agent with that scope, so none of them is empty for another reason.
async fn leaks(kind: &str, text: &str) -> anyhow::Result<Vec<String>> {
    let (w, _) = person(true).await?;
    let (full, narrow) = (agent(&w, true).await?, agent(&w, false).await?);
    let now = told(&narrow, "list_records", json!({"profile": "alex", "kind": kind})).await?;
    assert!(now.contains("\"records\""), "{now}");
    assert!(!now.contains(text), "the labelled version of now is hidden: {now}");
    let mut found = Vec::new();
    for (what, args) in list_calls(kind) {
        let all = told(&full, "list_records", args.clone()).await?;
        assert!(all.contains(text), "{what}, with read:sensitive: {all}");
        if told(&narrow, "list_records", args).await?.contains(text) {
            found.push(what);
        }
    }
    Ok(found)
}

#[tokio::test]
async fn list_records_hides_the_earlier_version_of_a_medicine_labelled_later() -> R {
    let found = leaks("medication", MEDICINE).await?;
    assert!(
        found.is_empty(),
        "an agent without read:sensitive reads it in: {found:#?}"
    );
    Ok(())
}

#[tokio::test]
async fn list_records_hides_the_earlier_version_of_a_lab_value_labelled_later() -> R {
    let found = leaks("observation", VALUE).await?;
    assert!(
        found.is_empty(),
        "an agent without read:sensitive reads it in: {found:#?}"
    );
    Ok(())
}

/// The same for the other tools that answer for an earlier day, and for the source of the first version.
#[tokio::test]
async fn other_tools_hide_the_earlier_version_of_a_record_labelled_later() -> R {
    let (w, [med_src, lab_src]) = person(true).await?;
    let (full, narrow) = (agent(&w, true).await?, agent(&w, false).await?);
    let mut found = Vec::new();
    for (what, tool, args, text) in [
        (
            "search_observations for an earlier day",
            "search_observations",
            json!({"profile": "alex", "query": LAB, "detail": "full", "as_of": BETWEEN}),
            VALUE,
        ),
        (
            "get_trend for an earlier day",
            "get_trend",
            json!({"profile": "alex", "code": "13457-7", "window": "all", "resolution": "raw", "as_of": BETWEEN}),
            VALUE,
        ),
        (
            "get_source of the first medicine version",
            "get_source",
            json!({"src_id": med_src}),
            MEDICINE,
        ),
        (
            "get_source of the first lab version",
            "get_source",
            json!({"src_id": lab_src}),
            VALUE,
        ),
    ] {
        let all = told(&full, tool, args.clone()).await?;
        assert!(all.contains(text), "{what}, with read:sensitive: {all}");
        if told(&narrow, tool, args).await?.contains(text) {
            found.push(what);
        }
    }
    assert!(
        found.is_empty(),
        "an agent without read:sensitive reads it in: {found:#?}"
    );
    Ok(())
}

/// The status for an earlier day. The control is the person without the label, whose status names both.
#[tokio::test]
async fn the_status_of_an_earlier_day_hides_a_record_labelled_later() -> R {
    let args = json!({"profile": "alex", "as_of": BETWEEN});
    let (w, _) = person(false).await?;
    let open = told(&agent(&w, false).await?, "get_health_status", args.clone()).await?;
    for text in [MEDICINE, "187.3"] {
        assert!(open.contains(text), "the control names {text}: {open}");
    }
    let (w, _) = person(true).await?;
    let shut = told(&agent(&w, false).await?, "get_health_status", args).await?;
    let found: Vec<_> = [MEDICINE, "187.3"].into_iter().filter(|t| shut.contains(t)).collect();
    assert!(
        found.is_empty(),
        "an agent without read:sensitive reads {found:?}: {shut}"
    );
    Ok(())
}

/// What an agent is told of a record whose only visible version has the label: the search counts it, the list does not.
#[tokio::test]
async fn a_labelled_lab_value_is_counted_by_the_search_and_not_by_the_list() -> R {
    let (w, _) = person(true).await?;
    let narrow = agent(&w, false).await?;
    let search = json!({"profile": "alex", "query": LAB, "detail": "full"});
    let search = narrow.call_tool("search_observations", search).await?;
    let list = json!({"profile": "alex", "kind": "observation"});
    let list = narrow.call_tool("list_records", list).await?;
    assert_eq!(
        (&search.sc["withheld"]["sensitive"], &list.sc["withheld"]["sensitive"]),
        (&json!(1), &json!(0)),
        "{}\n{}",
        search.sc,
        list.sc
    );
    Ok(())
}

/// The value of an earlier day is counted as a hidden sensitive one, as the labelled version of now is.
#[tokio::test]
async fn the_search_counts_the_earlier_version_it_hides() -> R {
    let (w, _) = person(true).await?;
    let (full, narrow) = (agent(&w, true).await?, agent(&w, false).await?);
    let args = json!({"profile": "alex", "query": LAB, "detail": "full", "as_of": BETWEEN});
    let open = full.call_tool("search_observations", args.clone()).await?;
    assert_eq!(open.sc["withheld"]["sensitive"], 0, "{}", open.sc);
    let shut = narrow.call_tool("search_observations", args).await?;
    assert_eq!(shut.sc["withheld"]["sensitive"], 1, "{}", shut.sc);
    Ok(())
}

/// Every page of the list but the last holds as many records as the caller asked for.
#[tokio::test]
async fn a_page_of_the_list_stays_full() -> R {
    let (w, _) = person(true).await?;
    let narrow = agent(&w, false).await?;
    let mut args = json!({"profile": "alex", "kind": "observation", "lifecycle": "all", "limit": 2});
    let mut pages = Vec::new();
    loop {
        let page = narrow.call_tool("list_records", args.clone()).await?;
        assert!(!page.sc.to_string().contains(VALUE), "{}", page.sc);
        pages.push(page.sc["data"]["records"].as_array().map_or(0, Vec::len));
        let Some(next) = page.sc["next_cursor"].as_str() else {
            break;
        };
        args["cursor"] = json!(next);
    }
    let last = pages.pop().unwrap_or_default();
    assert!((1..=2).contains(&last) && pages.len() > 1, "{pages:?} {last}");
    assert!(pages.iter().all(|n| *n == 2), "{pages:?} {last}");
    Ok(())
}
