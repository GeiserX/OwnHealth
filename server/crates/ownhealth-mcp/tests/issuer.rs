//! The lab that issued a report belongs to the report (`ownhealth_core::issuer`): a token without the
//! report's scope never learns it, even through a fact of another category that cites the report (a
//! lab result accepted as a vital sign). Every MCP surface that could name it is checked here: the
//! row's lab, its draw id and group, how a query resolved, the trend's name, the source's document,
//! the page text and the title of a pending document. A token with read:labs still sees the lab.

mod common;

use common::*;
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
