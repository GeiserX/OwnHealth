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
    // read by the lab's vendor template, which is named after the lab
    let run: Uuid = sqlx::query_scalar(
        "insert into extraction_run (document_id, engine, extractor, extractor_version, config_hash, status) \
         values ($1, 'text_layer', 'template:labnorte-es', '1', '\\x00', 'done') returning id",
    )
    .bind(doc)
    .fetch_one(&mut *c)
    .await?;
    let mut src = region(alex, doc, [10.0, 20.0, 30.0, 40.0]);
    src.label = Some("LabNorte · 2026-09-14 · p1".into());
    src.extraction_run_id = Some(run);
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
    assert_eq!(source["extraction"]["parser"], json!("template"), "{source}");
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
    let source = got[3].1["data"].clone();
    assert_eq!(
        source["extraction"]["parser"],
        json!("template:labnorte-es 1"),
        "{source}"
    );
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
    fn may(&self, _: &str) -> bool {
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

/// A reader who may read lab reports and nothing else, counting the reads recorded for it.
struct LabsOnly(std::cell::Cell<usize>);

impl Reader for LabsOnly {
    fn may(&self, scope: &str) -> bool {
        scope == "read:labs"
    }

    fn record(&self, _: &str) {
        self.0.set(self.0.get() + 1);
    }
}

/// A group read from a lab report and from a discharge letter shows its lab only to a reader of both.
/// A reader of lab reports alone sees it hidden, and the lab scope it holds counts no read: nothing
/// it opens was shown.
#[tokio::test]
async fn a_group_that_stays_hidden_records_no_read() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    for (doc_type, day) in [("lab_report", "2026-09-10"), ("discharge", "2026-09-12")] {
        let doc: Uuid = sqlx::query_scalar(
            "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, pages) \
             values ($1, $2, $3, 'application/pdf', 1, $4, 1) returning id",
        )
        .bind(household)
        .bind(alex)
        .bind(format!("synthetic {doc_type}").into_bytes())
        .bind(doc_type)
        .fetch_one(&mut *c)
        .await?;
        let o = obs("Pulso", "64", Some("/min"), "pulso@labnorte", None, day)
            .category("vital-signs")
            .doc(doc);
        add_obs(&mut c, alex, o, Some(region(alex, doc, [10.0, 20.0, 30.0, 40.0]))).await?;
    }
    let reader = LabsOnly(std::cell::Cell::new(0));
    let group = "pulso@labnorte".to_string();
    let shown = groups_shown(&mut c, &reader, alex, std::slice::from_ref(&group)).await?;
    assert_eq!(shown.get(&group).map(String::as_str), Some("pulso@provider"));
    assert_eq!(reader.0.get(), 0, "a hidden group recorded a read");
    Ok(())
}

/// A token that may not see a lab cannot test lab names. A group that names a lab it may not see, or
/// a hidden group whose only results it may not read, resolves as a group that does not exist, in a
/// search and in a trend.
#[tokio::test]
async fn a_vitals_token_cannot_confirm_a_lab_by_naming_its_group() -> R {
    let w = world().await?;
    heart_rate_from(&w, "LabNorte", 10).await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, pages) \
         values ($1, $2, $3, 'application/pdf', 1, 'lab_report', 'LabNorte', 1) returning id",
    )
    .bind(household)
    .bind(alex)
    .bind(b"synthetic LabNorte lab-only report".to_vec())
    .fetch_one(&mut *c)
    .await?;
    let o = obs("Secreto", "5", Some("mg/dL"), "secreto@labnorte", None, "2026-09-11").doc(doc);
    add_obs(&mut c, alex, o, Some(region(alex, doc, [10.0, 20.0, 30.0, 40.0]))).await?;
    let vitals = w.tok_scopes(scopes(&["read:vitals"])).await?;
    let client = w.connect(&vitals).await?;
    for (real, made_up) in [
        ("frecuencia_cardiaca@labnorte", "frecuencia_cardiaca@labsur"),
        ("secreto@labnorte", "secreto@labsur"),
        ("secreto@provider", "nada@provider"),
    ] {
        for (tool, key) in [("search_observations", "query"), ("get_trend", "code")] {
            let args = |code: &str| {
                let mut a = json!({"profile": "alex"});
                a[key] = json!(code);
                if tool == "get_trend" {
                    a["window"] = json!("all");
                }
                a
            };
            let got_real = client.call(tool, args(real)).await?;
            let got_made = client.call(tool, args(made_up)).await?;
            let part = |r: &ToolRes| {
                let v = &r.sc;
                json!({"error": r.is_error, "data": v["data"], "withheld": v["withheld"], "limitations": v["limitations"], "code": v["code"]})
            };
            assert_eq!(
                part(&got_real).to_string().replace(real, made_up),
                part(&got_made).to_string(),
                "{tool} {real} answers apart from {made_up}"
            );
        }
    }
    Ok(())
}

/// A document of `doc_type` from `provider` whose only fact is a heart rate in group `group` on
/// 2026-09-`day`, cited by a region labelled after the provider.
async fn pulse_from(w: &World, doc_type: &str, provider: &str, group: &str, day: u32) -> anyhow::Result<String> {
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    let date = format!("2026-09-{day:02}");
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, pages) \
         values ($1, $2, $3, 'application/pdf', 1, $4, $5, 1) returning id",
    )
    .bind(household)
    .bind(alex)
    .bind(format!("synthetic {doc_type} {provider} {day}").into_bytes())
    .bind(doc_type)
    .bind(provider)
    .fetch_one(&mut *c)
    .await?;
    let o = obs("Pulso M", "62", Some("/min"), group, None, &date)
        .category("vital-signs")
        .doc(doc);
    let mut src = region(alex, doc, [10.0, 20.0, 30.0, 40.0]);
    src.label = Some(format!("{provider} · {date} · p1"));
    add_obs(&mut c, alex, o, Some(src)).await
}

/// One group can stand on reports of different kinds: `pulso_m@labnorte` on a lab report and on a
/// discharge letter. A token that may read the letter but not lab reports sees the group's lab hidden
/// on every row, by the rule that also opens a group by name: each name it is shown opens the series
/// again, and no row names a lab the rest of the answer hides.
#[tokio::test]
async fn every_row_shows_its_group_by_the_rule_that_reopens_it() -> R {
    let w = world().await?;
    pulse_from(&w, "lab_report", "LabNorte", "pulso_m@labnorte", 10).await?;
    pulse_from(&w, "discharge", "Hospital Norte", "pulso_m@labnorte", 11).await?;
    let token = w.tok_scopes(scopes(&["read:vitals", "read:records"])).await?;
    let c = w.connect(&token).await?;
    let got = c
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Pulso M", "detail": "full"}),
        )
        .await?
        .ok();
    let results = got["data"]["results"].as_array().cloned().unwrap_or_default();
    assert_eq!(results.len(), 2, "{got}");
    assert!(!names_lab(&got), "{got}");
    for row in &results {
        let group = row["group"].as_str().unwrap_or_default();
        let trend = c
            .call("get_trend", json!({"profile": "alex", "code": group, "window": "all"}))
            .await?
            .ok();
        assert_eq!(
            trend["data"]["points"].as_array().map_or(0, Vec::len),
            2,
            "{group} does not open: {trend}"
        );
        let again = c
            .call(
                "search_observations",
                json!({"profile": "alex", "query": group, "detail": "full"}),
            )
            .await?
            .ok();
        assert_eq!(
            again["data"]["results"].as_array().map_or(0, Vec::len),
            2,
            "{group} does not open: {again}"
        );
    }
    // a token with every scope sees the lab on both rows
    let all = w.tok().await?;
    let got = w
        .connect(&all)
        .await?
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Pulso M", "detail": "full"}),
        )
        .await?
        .ok();
    let groups: Vec<&Value> = got["data"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| &r["group"])
        .collect();
    assert_eq!(groups, [&json!("pulso_m@labnorte"); 2], "{got}");
    Ok(())
}

/// get_health_status names the lab of a pending row's group as every other read of the group does: to
/// a token that may read every report behind the group. A token that may read lab reports sees the
/// lab of a group read from a lab report, and not the lab of one read from a discharge letter.
#[tokio::test]
async fn the_status_names_a_pending_rows_lab_as_every_read_of_the_group_does() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    let day = (chrono::Utc::now().date_naive() - chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    for (doc_type, provider, group) in [
        ("lab_report", "LabNorte", "indice_q@labnorte"),
        ("discharge", "LabSur", "indice_r@labsur"),
    ] {
        let doc: Uuid = sqlx::query_scalar(
            "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, pages) \
             values ($1, $2, $3, 'application/pdf', 1, $4, $5, 1) returning id",
        )
        .bind(household)
        .bind(alex)
        .bind(format!("synthetic {provider} pending report").into_bytes())
        .bind(doc_type)
        .bind(provider)
        .fetch_one(&mut *c)
        .await?;
        let o = obs("Indice", "5", Some("mg/dL"), group, None, &day).doc(doc);
        let mut provisional = ownhealth_core::observations::CommitOptions::new("person");
        provisional.status = "provisional";
        let src = ownhealth_core::provenance::SrcRef::New(region(alex, doc, [10.0, 20.0, 30.0, 40.0]));
        ownhealth_core::observations::commit_observation(&mut c, &o.model(alex)?, &src, provisional).await?;
    }
    let pending = |status: &Value| status["data"]["pending"].to_string();
    let labs = w.tok_scopes(scopes(&["read:summary", "read:labs"])).await?;
    let got = w
        .connect_real(&labs)
        .await?
        .call("get_health_status", json!({"profile": "alex"}))
        .await?
        .ok();
    assert!(pending(&got).contains("indice_q@labnorte"), "{got}");
    assert!(pending(&got).contains("indice_r@provider"), "{got}");
    assert!(!got.to_string().to_lowercase().contains("labsur"), "{got}");
    let both = w
        .tok_scopes(scopes(&["read:summary", "read:labs", "read:records"]))
        .await?;
    let got = w
        .connect_real(&both)
        .await?
        .call("get_health_status", json!({"profile": "alex"}))
        .await?
        .ok();
    assert!(pending(&got).contains("indice_r@labsur"), "{got}");
    Ok(())
}

/// A draw holds the rows of one report and only those: two rows sharing a report key are one draw,
/// a row of another report is another, and no draw id names the lab.
#[tokio::test]
async fn a_draw_holds_the_rows_of_its_report() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    let doc: Uuid = sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, pages) \
         values ($1, $2, $3, 'application/pdf', 1, 'lab_report', 'LabNorte', 1) returning id",
    )
    .bind(household)
    .bind(alex)
    .bind(b"synthetic LabNorte draws".to_vec())
    .fetch_one(&mut *c)
    .await?;
    let mut srcs = Vec::new();
    for (value, day, key, x) in [
        ("62", "2026-09-14", "labnorte:2026-09-14:k1", 10.0),
        ("64", "2026-09-14", "labnorte:2026-09-14:k1", 50.0),
        ("70", "2026-09-15", "labnorte:2026-09-15:k2", 90.0),
    ] {
        let o = obs(
            "Frecuencia cardiaca",
            value,
            Some("/min"),
            "frecuencia_cardiaca@labnorte",
            None,
            day,
        )
        .category("vital-signs")
        .doc(doc)
        .printed("report_key", json!(key));
        srcs.push(add_obs(&mut c, alex, o, Some(region(alex, doc, [x, 20.0, x + 10.0, 40.0]))).await?);
    }
    let vitals = w.tok_scopes(scopes(&["read:vitals"])).await?;
    let got = w
        .connect(&vitals)
        .await?
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Frecuencia cardiaca", "group_by": "draw", "detail": "full"}),
        )
        .await?
        .ok();
    assert!(!names_lab(&got), "{got}");
    let draws = got["data"]["results"].as_array().cloned().unwrap_or_default();
    assert_eq!(draws.len(), 2, "{got}");
    let mut members: Vec<Vec<String>> = draws
        .iter()
        .map(|d| {
            let mut s: Vec<String> = d["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r["src"].as_str().map(String::from))
                .collect();
            s.sort();
            s
        })
        .collect();
    members.sort_by_key(Vec::len);
    let mut first = vec![srcs[0].clone(), srcs[1].clone()];
    first.sort();
    assert_eq!(members, [vec![srcs[2].clone()], first], "{got}");
    assert_ne!(draws[0]["draw_id"], draws[1]["draw_id"], "{got}");
    Ok(())
}

/// A printed name that holds an `@` (`Pulse @ rest`) is a name, not a group with a lab part: it
/// finds its rows by name, in a search and a trend.
#[tokio::test]
async fn a_printed_name_with_an_at_sign_still_resolves() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let o = obs("Pulse @ rest", "58", Some("/min"), "pulse_rest", None, "2026-09-14").category("vital-signs");
    add_obs(&mut c, alex, o, Some(manual(alex))).await?;
    let vitals = w.tok_scopes(scopes(&["read:vitals"])).await?;
    let cl = w.connect(&vitals).await?;
    let search = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "Pulse @ rest"}),
        )
        .await?
        .ok();
    assert_eq!(search["data"]["results"].as_array().map_or(0, Vec::len), 1, "{search}");
    let trend = cl
        .call(
            "get_trend",
            json!({"profile": "alex", "code": "Pulse @ rest", "window": "all"}),
        )
        .await?
        .ok();
    assert_eq!(trend["data"]["points"].as_array().map_or(0, Vec::len), 1, "{trend}");
    // a group that names a lab the token may not see still reads as one that does not exist
    let o = obs("Pulso", "64", Some("/min"), "pulso@labnorte", None, "2026-09-14").category("vital-signs");
    add_obs(&mut c, alex, o, Some(manual(alex))).await?;
    let hidden = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "pulso@labnorte"}),
        )
        .await?
        .ok();
    assert_eq!(hidden["data"]["results"], json!([]), "{hidden}");
    Ok(())
}

/// A document of `doc_type` from `provider`: its id.
async fn doc_of(w: &World, doc_type: &str, provider: &str, tag: &str) -> anyhow::Result<Uuid> {
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
    let household: Uuid = sqlx::query_scalar("select household_id from profile where id = $1")
        .bind(alex)
        .fetch_one(&mut *c)
        .await?;
    Ok(sqlx::query_scalar(
        "insert into document (household_id, profile_id, blob_sha256, mime, size_bytes, doc_type, provider_name, pages) \
         values ($1, $2, $3, 'application/pdf', 1, $4, $5, 1) returning id",
    )
    .bind(household)
    .bind(alex)
    .bind(format!("synthetic {doc_type} {provider} {tag}").into_bytes())
    .bind(doc_type)
    .bind(provider)
    .fetch_one(&mut *c)
    .await?)
}

/// Every page of an answer judges its groups as the store stood at the answer's pin. A row imported
/// between pages that would hide a group's lab must not fold that group into another one on the next
/// page: the offset would then skip a result nobody saw.
#[tokio::test]
async fn an_import_between_pages_never_skips_a_result() -> R {
    const LOINC: &str = "99990-1";
    const FILLERS: usize = 120;
    let w = world().await?;
    let alex = w.pid("alex");
    let lab_a = doc_of(&w, "lab_report", "LabA", "a").await?;
    let lab_b = doc_of(&w, "other", "LabB", "b").await?;
    let mut c = w.conn().await?;
    let mut expected = Vec::new();
    // the newest two: one group the token sees with its lab, one whose lab it may not see
    for (group, day, doc) in [("x_pag@laba", "2026-09-20", lab_a), ("x_pag@labb", "2026-09-19", lab_b)] {
        let o = obs("Pag X", "5", Some("mg/dL"), group, Some(LOINC), day)
            .category("vital-signs")
            .doc(doc);
        expected.push(add_obs(&mut c, alex, o, Some(region(alex, doc, [10.0, 20.0, 30.0, 40.0]))).await?);
    }
    for i in 0..FILLERS {
        let o = obs(
            &format!("Relleno {i}"),
            "5",
            Some("mg/dL"),
            &format!("relleno_{i:03}"),
            Some(LOINC),
            &format!("2025-{:02}-{:02}", 1 + i % 12, 1 + i % 28),
        )
        .category("vital-signs");
        expected.push(add_obs(&mut c, alex, o, None).await?);
    }
    let token = w.tok_scopes(scopes(&["read:vitals", "read:labs"])).await?;
    let cl = w.connect(&token).await?;
    let args = json!({"profile": "alex", "loinc": LOINC});
    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut a = args.clone();
        if let Some(cur) = &cursor {
            a["cursor"] = json!(cur);
        }
        let env = cl.call("search_observations", a).await?.ok();
        pages += 1;
        seen.extend(
            env["data"]["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r["src"].as_str().map(String::from)),
        );
        if pages == 1 {
            // a later report of the same lab, of a kind the token may not open
            let late = doc_of(&w, "other", "LabA", "late").await?;
            let o = obs("Pag X", "6", Some("mg/dL"), "x_pag@laba", Some(LOINC), "2024-01-01")
                .category("vital-signs")
                .doc(late);
            add_obs(&mut c, alex, o, Some(region(alex, late, [10.0, 20.0, 30.0, 40.0]))).await?;
        }
        cursor = env["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
        assert!(pages < 50, "{env}");
    }
    assert!(pages >= 2, "the answer fits one page, so nothing is paged: {pages}");
    seen.sort();
    expected.sort();
    assert_eq!(seen, expected, "every row once, none skipped");
    Ok(())
}
