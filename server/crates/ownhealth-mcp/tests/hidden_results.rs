//! Issue 627: a result whose source the agent may not see changes neither the dates in the list of
//! profiles nor the name of a lab group.

mod common;

use chrono::{Duration, NaiveDate, Utc};
use common::*;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

/// The day the tests count back from, read once: a run that passes midnight keeps its dates.
fn day(ago: i64) -> NaiveDate {
    static REFERENCE: std::sync::OnceLock<NaiveDate> = std::sync::OnceLock::new();
    *REFERENCE.get_or_init(|| Utc::now().date_naive()) - Duration::days(ago)
}

async fn detach(c: &mut PgConnection, src: &str) -> R {
    let done = sqlx::query("update src set document_detached = true where id = $1")
        .bind(src)
        .execute(c)
        .await?;
    assert_eq!(done.rows_affected(), 1);
    Ok(())
}

/// A document of `doc_type` from `provider`.
async fn document(c: &mut PgConnection, w: &World, doc_type: &str, provider: &str) -> anyhow::Result<Uuid> {
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, pages) \
         values ($1, $2, decode(md5($3), 'hex'), 'application/pdf', 1, $4, $5, 1) returning id",
    )
    .bind(w.family.household_id)
    .bind(w.pid("alex"))
    .bind(Uuid::new_v4().to_string())
    .bind(doc_type)
    .bind(provider)
    .fetch_one(c)
    .await?)
}

/// A heart rate in `group` on the day `ago` days back, read from `doc`. Its source.
async fn pulse(c: &mut PgConnection, w: &World, group: &str, ago: i64, doc: Option<Uuid>) -> anyhow::Result<String> {
    let alex = w.pid("alex");
    let o = obs("Pulso H", "62", Some("/min"), group, None, &day(ago).to_string()).category("vital-signs");
    match doc {
        Some(doc) => {
            let src = region(alex, doc, [10.0, 20.0, 30.0, 40.0]);
            add_obs(c, alex, o.doc(doc), Some(src)).await
        }
        None => add_obs(c, alex, o, None).await,
    }
}

/// The freshness of the one profile the token reads, as the tool and then the resource give it.
async fn freshness(w: &World, token: &str) -> anyhow::Result<[Value; 2]> {
    let c = w.connect_real(token).await?;
    let list = c.call("list_profiles", json!({})).await?.ok();
    let read: Value = serde_json::from_str(&c.read_text("ownhealth://profiles").await?)?;
    Ok([
        list["data"]["profiles"][0]["freshness"].clone(),
        read["profiles"][0]["data_freshness"].clone(),
    ])
}

/// The dates of the newest lab and vital result in [`freshness`].
async fn dates(w: &World, token: &str) -> anyhow::Result<[Value; 2]> {
    Ok(freshness(w, token).await?.map(|f| json!([f["labs"], f["vitals"]])))
}

fn both(ago: i64) -> [Value; 2] {
    let d = day(ago).to_string();
    [json!([d, d]), json!([d, d])]
}

/// A lab and a vital result of `pid` on the day `ago` days back. Their sources.
async fn results(c: &mut PgConnection, pid: Uuid, ago: i64, label: Option<&str>) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    for category in ["laboratory", "vital-signs"] {
        let mut o = obs("Indice H", "5", Some("mg/dL"), "indice_h", None, &day(ago).to_string()).category(category);
        if let Some(label) = label {
            o = o.sensitive(label);
        }
        out.push(add_obs(&mut *c, pid, o, None).await?);
    }
    Ok(out)
}

#[tokio::test]
async fn the_newest_result_dates_leave_out_results_with_a_hidden_source() -> R {
    let w = world().await?;
    let token = w
        .tok_scopes(scopes(&["read:summary", "read:labs", "read:vitals"]))
        .await?;
    let mut c = w.conn().await?;
    results(&mut c, w.pid("alex"), 9, None).await?;
    let newer = results(&mut c, w.pid("alex"), 3, None).await?;
    assert_eq!(dates(&w, &token).await?, both(3), "nothing is hidden yet");
    for src in &newer {
        detach(&mut c, src).await?;
    }
    assert_eq!(dates(&w, &token).await?, both(9));
    Ok(())
}

/// A profile whose only results are hidden answers as one with no result at all.
#[tokio::test]
async fn the_newest_result_dates_are_empty_when_every_result_is_hidden() -> R {
    let w = world().await?;
    // the seed gives Lucia no result
    let token = w
        .token(Tok {
            profiles: vec!["lucia"],
            ..Tok::default()
        })
        .await?;
    let none = freshness(&w, &token).await?;
    assert_eq!(dates(&w, &token).await?, [json!([null, null]), json!([null, null])]);
    let mut c = w.conn().await?;
    let only = results(&mut c, w.pid("lucia"), 3, None).await?;
    assert_eq!(dates(&w, &token).await?, both(3), "nothing is hidden yet");
    for src in &only {
        detach(&mut c, src).await?;
    }
    assert_eq!(freshness(&w, &token).await?, none);
    Ok(())
}

/// More hidden results than are read at a time stand before the one the agent may see.
#[tokio::test]
async fn the_newest_result_dates_look_behind_many_hidden_results() -> R {
    let w = world().await?;
    let token = w
        .tok_scopes(scopes(&["read:summary", "read:labs", "read:vitals"]))
        .await?;
    let mut c = w.conn().await?;
    results(&mut c, w.pid("alex"), 9, None).await?;
    for _ in 0..101 {
        for src in results(&mut c, w.pid("alex"), 3, None).await? {
            detach(&mut c, &src).await?;
        }
    }
    assert_eq!(dates(&w, &token).await?, both(9));
    Ok(())
}

#[tokio::test]
async fn the_newest_result_dates_leave_out_sensitive_results_the_agent_may_not_read() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    results(&mut c, w.pid("alex"), 9, None).await?;
    results(&mut c, w.pid("alex"), 3, Some("reproductive")).await?;
    let plain = w
        .tok_scopes(scopes(&["read:summary", "read:labs", "read:vitals"]))
        .await?;
    assert_eq!(dates(&w, &plain).await?, both(9));
    let all = w
        .tok_scopes(scopes(&["read:summary", "read:labs", "read:vitals", "read:sensitive"]))
        .await?;
    assert_eq!(dates(&w, &all).await?, both(3));
    Ok(())
}

/// The name of the group of `src` in every answer that shows it, and how many results its own name opens.
async fn names(w: &World, token: &str, src: &str) -> anyhow::Result<(Vec<Value>, usize)> {
    let c = w.connect(token).await?;
    let found = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Pulso H", "detail": "full"}),
        )
        .await?
        .ok();
    let row = found["data"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["src"] == json!(src))
        .cloned()
        .unwrap_or_default();
    let trend = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Pulso H", "window": "all"}),
        )
        .await?
        .ok();
    let source = c.call("get_source", json!({"src_id": src})).await?.ok();
    let names = vec![
        row["group"].clone(),
        found["data"]["resolved"]["alias_groups"][0].clone(),
        trend["data"]["name"].clone(),
        source["data"]["derived"]["alias_group"].clone(),
    ];
    let named = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "pulso_h@labnorte", "detail": "full"}),
        )
        .await?
        .ok();
    Ok((names, named["data"]["results"].as_array().map_or(0, Vec::len)))
}

/// What a search and a trend tell about the group: by its printed name, by the name with the lab and by the
/// name without it.
async fn told(w: &World, token: &str) -> anyhow::Result<Vec<Value>> {
    let c = w.connect(token).await?;
    let mut out = Vec::new();
    for name in ["Pulso H", "pulso_h@labnorte", "pulso_h@provider"] {
        for (tool, args) in [
            (
                "search_observations",
                json!({"profile": "alex", "query": name, "detail": "full"}),
            ),
            ("get_trend", json!({"profile": "alex", "code": name, "window": "all"})),
        ] {
            let r = c.call(tool, args).await?;
            // without what differs from call to call
            out.push(if r.is_error {
                json!(["error", r.err()["code"]])
            } else {
                json!([r.sc["data"], r.sc["limitations"], r.sc["withheld"]])
            });
        }
    }
    Ok(out)
}

/// The agent may read discharge letters and no lab reports. A result of a lab report in the same group
/// hides the name of the lab, but not once the agent may not see that result either.
#[tokio::test]
async fn a_hidden_result_does_not_hide_the_name_of_the_lab() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:vitals", "read:records"])).await?;
    let mut c = w.conn().await?;
    let letter = document(&mut c, &w, "discharge", "Hospital Norte").await?;
    let report = document(&mut c, &w, "lab_report", "LabNorte").await?;
    let shown = pulse(&mut c, &w, "pulso_h@labnorte", 9, Some(letter)).await?;
    let other = pulse(&mut c, &w, "pulso_h@labnorte", 3, Some(report)).await?;
    let before = names(&w, &token, &shown).await?;
    assert_eq!(before, (vec![json!("pulso_h@provider"); 4], 0), "nothing is hidden yet");
    detach(&mut c, &other).await?;
    let after = names(&w, &token, &shown).await?;
    assert_eq!(after, (vec![json!("pulso_h@labnorte"); 4], 1));
    Ok(())
}

/// The other way round: only the discharge letter shows this agent the name of the lab. Once its result is hidden, a
/// search and a trend answer as if that result had never been there.
#[tokio::test]
async fn a_hidden_result_does_not_show_the_name_of_the_lab() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:vitals", "read:records"])).await?;
    w.set_limit(&token, "rate_per_min", 1_000_000).await?;
    let mut c = w.conn().await?;
    let letter = document(&mut c, &w, "discharge", "Hospital Norte").await?;
    let shown = pulse(&mut c, &w, "pulso_h@labnorte", 9, None).await?;
    let never = told(&w, &token).await?;
    let other = pulse(&mut c, &w, "pulso_h@labnorte", 3, Some(letter)).await?;
    let before = names(&w, &token, &shown).await?;
    assert_eq!(before, (vec![json!("pulso_h@labnorte"); 4], 2), "nothing is hidden yet");
    assert_ne!(told(&w, &token).await?, never, "nothing is hidden yet");
    detach(&mut c, &other).await?;
    assert_eq!(told(&w, &token).await?, never);
    let after = names(&w, &token, &shown).await?;
    assert_eq!(after, (vec![json!("pulso_h@provider"); 4], 0));
    Ok(())
}

/// A result the agent lacks the scope for is named in `withheld`, so it is no secret. Its lab report still
/// hides the lab: the agent never learns a lab it may not see from a group that also holds other papers.
#[tokio::test]
async fn a_result_withheld_for_its_scope_still_hides_the_lab() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:vitals", "read:records"])).await?;
    let mut c = w.conn().await?;
    let letter = document(&mut c, &w, "discharge", "Hospital Norte").await?;
    let report = document(&mut c, &w, "lab_report", "LabNorte").await?;
    let shown = pulse(&mut c, &w, "pulso_h@labnorte", 9, Some(letter)).await?;
    let alex = w.pid("alex");
    let lab = obs(
        "Pulso H",
        "62",
        Some("/min"),
        "pulso_h@labnorte",
        None,
        &day(3).to_string(),
    )
    .doc(report);
    add_obs(&mut c, alex, lab, Some(region(alex, report, [10.0, 20.0, 30.0, 40.0]))).await?;
    let got = names(&w, &token, &shown).await?;
    assert_eq!(got, (vec![json!("pulso_h@provider"); 4], 0));
    Ok(())
}

/// A withheld result can hide the lab and never show it. The pulse the agent sees has no document, so its lab
/// needs `read:labs`. The letter behind a withheld lab result does not stand in for that document.
#[tokio::test]
async fn a_result_withheld_for_its_scope_does_not_show_the_lab() -> R {
    let w = world().await?;
    let mut c = w.conn().await?;
    let alex = w.pid("alex");
    let letter = document(&mut c, &w, "discharge", "Hospital Norte").await?;
    let shown = pulse(&mut c, &w, "pulso_h@labnorte", 9, None).await?;
    let lab = obs(
        "Pulso H",
        "62",
        Some("/min"),
        "pulso_h@labnorte",
        None,
        &day(3).to_string(),
    )
    .doc(letter);
    add_obs(&mut c, alex, lab, Some(region(alex, letter, [10.0, 20.0, 30.0, 40.0]))).await?;
    let limited = w.tok_scopes(scopes(&["read:vitals", "read:records"])).await?;
    let got = names(&w, &limited, &shown).await?;
    assert_eq!(got, (vec![json!("pulso_h@provider"); 4], 0));
    let labs = w
        .tok_scopes(scopes(&["read:vitals", "read:records", "read:labs"]))
        .await?;
    let got = names(&w, &labs, &shown).await?;
    assert_eq!(got, (vec![json!("pulso_h@labnorte"); 4], 2));
    Ok(())
}

/// A group that holds only a sensitive result does not exist for an agent that may not read it. A result with a
/// hidden source in the same group must not change that, for a token that sees the name of the lab either.
#[tokio::test]
async fn a_hidden_result_does_not_reveal_a_group_to_a_search_for_its_name() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:labs"])).await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let result = |ago| {
        obs(
            "Indice",
            "5",
            Some("mg/dL"),
            "indice_h@labnorte",
            None,
            &day(ago).to_string(),
        )
    };
    add_obs(&mut c, alex, result(9).sensitive("reproductive"), None).await?;
    let mut answers = Vec::new();
    for hide in [true, false] {
        let got = w
            .connect(&token)
            .await?
            .call(
                "search_observations",
                json!({"profile": "alex", "query": "indice_h@labnorte"}),
            )
            .await?
            .ok();
        answers.push(json!([got["data"], got["withheld"]]));
        if hide {
            let other = add_obs(&mut c, alex, result(3), None).await?;
            detach(&mut c, &other).await?;
        }
    }
    assert_eq!(answers[0], answers[1]);
    Ok(())
}

/// The status names the lab of a result that waits for review by the same rule.
#[tokio::test]
async fn a_hidden_result_does_not_change_the_lab_in_the_status() -> R {
    let w = world().await?;
    let token = w.tok_scopes(scopes(&["read:summary", "read:labs"])).await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let report = document(&mut c, &w, "lab_report", "LabNorte").await?;
    let letter = document(&mut c, &w, "discharge", "Hospital Norte").await?;
    let result = |doc| {
        obs(
            "Indice",
            "5",
            Some("mg/dL"),
            "indice_h@labnorte",
            None,
            &day(1).to_string(),
        )
        .doc(doc)
    };
    let mut provisional = ownhealth_core::observations::CommitOptions::new("person");
    provisional.status = "provisional";
    let src = ownhealth_core::provenance::SrcRef::New(region(alex, report, [10.0, 20.0, 30.0, 40.0]));
    ownhealth_core::observations::commit_observation(&mut c, &result(report).model(alex)?, &src, provisional).await?;
    let other = region(alex, letter, [10.0, 20.0, 30.0, 40.0]);
    let other = add_obs(&mut c, alex, result(letter), Some(other)).await?;
    for (group, hide) in [("indice_h@provider", true), ("indice_h@labnorte", false)] {
        let got = w
            .connect_real(&token)
            .await?
            .call("get_health_status", json!({"profile": "alex"}))
            .await?
            .ok();
        assert!(got["data"]["pending"].to_string().contains(group), "{got}");
        if hide {
            detach(&mut c, &other).await?;
        }
    }
    Ok(())
}
