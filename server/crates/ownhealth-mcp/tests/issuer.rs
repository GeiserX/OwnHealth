//! The lab that issued a report belongs to the report (`ownhealth_core::issuer`): a token without the
//! report's scope never learns it, even through a fact of another category that cites the report (a
//! lab result accepted as a vital sign). Every MCP surface that could name it is checked here: the
//! row's lab, its draw id and group, how a query resolved, the trend's name, the source's document,
//! the page text and the title of a pending document. A token with read:labs still sees the lab.

mod common;

use common::*;
use ownhealth_core::issuer::{Reader, groups_shown};
use serde_json::{Value, json};
use uuid::Uuid;

const LAB: &str = "labnorte";

/// A lab report from LabNorte whose only fact is a vital sign, still waiting for OCR on other
/// pages, so it is listed as pending. Returns the vital sign's src id.
async fn vital_from_lab_report(w: &World) -> anyhow::Result<String> {
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, \
         collected_at, pages, ocr_state) \
         values ($1, $2, $3, 'application/pdf', 1, 'lab_report', 'LabNorte', '2026-09-14T08:00:00Z', 1, 'failed') \
         returning id",
    )
    .bind(household)
    .bind(alex)
    .bind(b"synthetic LabNorte report".to_vec())
    .fetch_one(&mut *c)
    .await?;
    let o = obs(
        "Frecuencia cardiaca",
        "62",
        Some("/min"),
        "frecuencia_cardiaca@labnorte",
        None,
        "2026-09-14",
    )
    .category("vital-signs")
    .doc(doc)
    .printed("report_key", json!("labnorte:2026-09-14:ab12cd34"));
    let mut src = region(alex, doc, [10.0, 20.0, 30.0, 40.0]);
    src.label = Some("LabNorte · 2026-09-14 · p1".into());
    let id = add_obs(&mut c, alex, o, Some(src)).await?;
    w.fakes
        .set_page_words(vec!["LabNorte".into(), "Informe".into(), "Frecuencia".into()]);
    Ok(id)
}

/// Every answer `token` gets on the paths that could name the lab, as one lowercase text.
async fn answers(w: &World, token: &str, src: &str) -> anyhow::Result<Vec<(&'static str, Value)>> {
    let c = w.connect(token).await?;
    let mut out = Vec::new();
    for (name, tool, args) in [
        (
            "search",
            "search_observations",
            json!({"profile": "alex", "query": "Frecuencia cardiaca", "detail": "full"}),
        ),
        (
            "search_draws",
            "search_observations",
            json!({"profile": "alex", "query": "Frecuencia cardiaca", "group_by": "draw"}),
        ),
        (
            "trend",
            "get_trend",
            json!({"profile": "alex", "code": "Frecuencia cardiaca", "window": "all"}),
        ),
        ("source", "get_source", json!({"src_id": src, "include_text": true})),
        ("pending", "list_pending_documents", json!({"profile": "alex"})),
    ] {
        out.push((name, c.call(tool, args).await?.ok()));
    }
    Ok(out)
}

fn names_lab(v: &Value) -> bool {
    v.to_string().to_lowercase().contains(LAB)
}

#[tokio::test]
async fn a_vitals_token_never_learns_which_lab_issued_a_report() -> R {
    let w = world().await?;
    let src = vital_from_lab_report(&w).await?;
    let vitals = w
        .tok_scopes(scopes(&["read:vitals", "read:documents_text", "write:propose"]))
        .await?;
    let got = answers(&w, &vitals, &src).await?;
    let leaks: Vec<&str> = got.iter().filter(|(_, a)| names_lab(a)).map(|(n, _)| *n).collect();
    assert!(leaks.is_empty(), "these answers name the lab: {leaks:?}\n{got:#?}");
    let by = |n: &str| {
        got.iter()
            .find(|(k, _)| *k == n)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    // the row itself still reaches the reader, with an opaque draw id and the group's name
    let row = by("search")["data"]["results"][0].clone();
    assert_eq!(row["src"], json!(src), "{row}");
    assert_eq!(row["group"], json!("frecuencia_cardiaca@provider"), "{row}");
    let draw = row["draw_id"].as_str().unwrap_or_default().to_string();
    assert!(draw.starts_with("draw_"), "{row}");
    assert_eq!(by("search_draws")["data"]["results"][0]["draw_id"], json!(draw));
    let source = by("source")["data"].clone();
    assert_eq!(source["document"]["provider"], Value::Null, "{source}");
    assert_eq!(source["text"], Value::Null, "{source}");
    assert!(
        by("source")["withheld"]["by_scope"].to_string().contains("labs"),
        "{}",
        by("source")
    );
    let pending = by("pending")["data"]["documents"].clone();
    assert!(
        pending
            .as_array()
            .is_some_and(|d| d.iter().any(|d| d["kind_guess"] == "lab_report")),
        "{pending}"
    );
    Ok(())
}

#[tokio::test]
async fn a_lab_token_still_sees_the_lab() -> R {
    let w = world().await?;
    let src = vital_from_lab_report(&w).await?;
    let labs = w.tok().await?;
    let got = answers(&w, &labs, &src).await?;
    for name in ["search", "search_draws", "trend", "source", "pending"] {
        let answer = got
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        assert!(names_lab(&answer), "{name} hides the lab from a lab reader: {answer}");
    }
    let row = got[0].1["data"]["results"][0].clone();
    assert_eq!(row["lab"]["text"], json!("LabNorte"), "{row}");
    assert_eq!(row["group"], json!("frecuencia_cardiaca@labnorte"), "{row}");
    // the draw id is opaque for every reader: the report key names the lab's template
    assert!(
        row["draw_id"].as_str().unwrap_or_default().starts_with("draw_"),
        "{row}"
    );
    assert!(!row["draw_id"].to_string().contains(LAB), "{row}");
    Ok(())
}

/// A lab report from `provider` on 2026-09-`day` whose only fact is a heart rate in the unmapped group
/// `frecuencia_cardiaca@<provider slug>`.
async fn heart_rate_from(w: &World, provider: &str, day: u32) -> anyhow::Result<String> {
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    let date = format!("2026-09-{day:02}");
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, pages) \
         values ($1, $2, $3, 'application/pdf', 1, 'lab_report', $4, 1) returning id",
    )
    .bind(household)
    .bind(alex)
    .bind(format!("synthetic {provider} report").into_bytes())
    .bind(provider)
    .fetch_one(&mut *c)
    .await?;
    let group = format!("frecuencia_cardiaca@{}", provider.to_lowercase());
    let o = obs("Frecuencia cardiaca", "62", Some("/min"), &group, None, &date)
        .category("vital-signs")
        .doc(doc);
    let mut src = region(alex, doc, [10.0, 20.0, 30.0, 40.0]);
    src.label = Some(format!("{provider} · {date} · p1"));
    add_obs(&mut c, alex, o, Some(src)).await
}

/// Two labs the token may not see read as one group: the latest search lists one result and one
/// resolved group, or the answer would count the labs.
#[tokio::test]
async fn two_hidden_labs_read_as_one_group() -> R {
    let w = world().await?;
    heart_rate_from(&w, "LabNorte", 10).await?;
    heart_rate_from(&w, "LabSur", 12).await?;
    let vitals = w.tok_scopes(scopes(&["read:vitals"])).await?;
    let c = w.connect(&vitals).await?;
    let got = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Frecuencia cardiaca"}),
        )
        .await?
        .ok();
    let data = &got["data"];
    assert_eq!(
        data["resolved"]["alias_groups"],
        json!(["frecuencia_cardiaca@provider"]),
        "{got}"
    );
    assert_eq!(data["results"].as_array().map_or(0, Vec::len), 1, "{got}");
    assert_eq!(data["results"][0]["date"], json!("2026-09-12"), "{got}");
    // a lab token sees both labs, each its own group
    let labs = w.tok().await?;
    let got = w
        .connect(&labs)
        .await?
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Frecuencia cardiaca"}),
        )
        .await?
        .ok();
    assert_eq!(got["data"]["results"].as_array().map_or(0, Vec::len), 2, "{got}");
    Ok(())
}

/// The group a token was shown with its lab hidden opens the series behind it, both labs as one,
/// and the answer still names no lab.
#[tokio::test]
async fn a_hidden_group_opens_its_series() -> R {
    let w = world().await?;
    heart_rate_from(&w, "LabNorte", 10).await?;
    heart_rate_from(&w, "LabSur", 12).await?;
    let vitals = w.tok_scopes(scopes(&["read:vitals"])).await?;
    let c = w.connect(&vitals).await?;
    let trend = c
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "frecuencia_cardiaca@provider", "window": "all"}),
        )
        .await?
        .ok();
    assert_eq!(trend["data"]["points"].as_array().map_or(0, Vec::len), 2, "{trend}");
    let search = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "frecuencia_cardiaca@provider", "detail": "full"}),
        )
        .await?
        .ok();
    assert_eq!(search["data"]["results"].as_array().map_or(0, Vec::len), 2, "{search}");
    for answer in [&trend, &search] {
        let text = answer.to_string().to_lowercase();
        assert!(!text.contains("labnorte") && !text.contains("labsur"), "{answer}");
    }
    Ok(())
}

/// A group that names a lab with no report behind it (a value typed by hand into a lab's group)
/// has no document to judge it by: its lab shows only to a lab reader.
#[tokio::test]
async fn a_lab_group_with_no_report_fails_closed() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let o = obs("Pulso", "64", Some("/min"), "pulso@labnorte", None, "2026-09-14").category("vital-signs");
    add_obs(&mut c, alex, o, Some(manual(alex))).await?;
    let vitals = w.tok_scopes(scopes(&["read:vitals"])).await?;
    let got = w
        .connect(&vitals)
        .await?
        .call("search_observations", json!({"profile": "alex", "query": "Pulso"}))
        .await?
        .ok();
    assert!(!names_lab(&got), "{got}");
    assert_eq!(got["data"]["results"][0]["group"], json!("pulso@provider"), "{got}");
    assert_eq!(
        got["data"]["resolved"]["alias_groups"],
        json!(["pulso@provider"]),
        "{got}"
    );
    let labs = w.tok().await?;
    let got = w
        .connect(&labs)
        .await?
        .call("search_observations", json!({"profile": "alex", "query": "Pulso"}))
        .await?
        .ok();
    assert_eq!(got["data"]["results"][0]["group"], json!("pulso@labnorte"), "{got}");
    Ok(())
}

/// Counts the scopes a check asks the reader about: each one shown through emergency access is
/// recorded as a use of it.
struct Asked(std::cell::Cell<usize>);

impl Reader for Asked {
    fn shows(&self, _: &str) -> bool {
        self.0.set(self.0.get() + 1);
        false
    }
}

/// A group whose lab part is already hidden names no lab, so judging it asks the reader nothing and
/// records no emergency read.
#[tokio::test]
async fn a_group_already_hidden_asks_the_reader_nothing() -> R {
    let w = world().await?;
    heart_rate_from(&w, "provider", 10).await?;
    let mut c = w.conn().await?;
    let asked = Asked(std::cell::Cell::new(0));
    let group = "frecuencia_cardiaca@provider".to_string();
    let shown = groups_shown(&mut c, &asked, w.pid("alex"), std::slice::from_ref(&group)).await?;
    assert_eq!(shown.get(&group), Some(&group));
    assert_eq!(asked.0.get(), 0, "the reader was asked about a group that names no lab");
    Ok(())
}
