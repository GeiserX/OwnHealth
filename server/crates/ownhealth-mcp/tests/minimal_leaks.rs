//! `identity_mode: "minimal"` hides who, where and when: no household name, no lab name and no
//! calendar date may reach the agent in any field, ids and labels included. This calls every tool a
//! minimal token can see, on data whose ids would carry a date, a lab and initials, and scans each
//! answer. A tool added to tools/list without a call here fails the test.

mod common;

use std::collections::BTreeSet;
use std::sync::LazyLock;

use common::*;
use regex::Regex;
use serde_json::{Value, json};
use uuid::Uuid;

/// A calendar date written with dashes, or as 8 digits on its own (`LN-20260914-AL9`).
#[allow(clippy::unwrap_used)]
static DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:19|20)\d{2}-[01]\d-[0-3]\d|(?:^|[^0-9A-Za-z_])(?:19|20)\d{2}[01]\d[0-3]\d(?:$|[^0-9A-Za-z_])")
        .unwrap()
});
/// The synthetic household, its lab and the initials of the fixture's report key.
#[allow(clippy::unwrap_used)]
static WHO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)rivera|ortega|\balex\b|luc[ií]a|carmen|labnorte|\bLN-|AL9").unwrap());

const REPORT_KEY: &str = "LN-20260914-AL9";

/// Fields that hold the release of shipped reference data (ClinVar, the rule pack): a date there is
/// no fact about the person. The same keys `redact` leaves alone.
const REFERENCE: [&str; 6] = [
    "db_versions",
    "facts_release",
    "release_from",
    "release_to",
    "rules_version",
    "clinvar",
];

/// Whether the date at `start` of `s` (or the field at `at`) is a reference release.
fn reference(s: &str, start: usize, at: &str) -> bool {
    let before = &s[..start];
    REFERENCE.iter().any(|k| {
        at.split('.').any(|seg| seg == *k) || before.ends_with(&format!("{k}=")) || before.ends_with(&format!("{k}: "))
    })
}

/// The text around a match, so a report stays short.
fn around(s: &str, start: usize, end: usize) -> String {
    let from = s[..start].char_indices().rev().nth(40).map_or(0, |(i, _)| i);
    let to = s[end..].char_indices().nth(40).map_or(s.len(), |(i, _)| end + i);
    s[from..to].replace('\n', " / ")
}

/// Every leak in one answer: (what, where it sits).
fn leaks(v: &Value, today: &str, at: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                leaks(x, today, &format!("{at}.{k}"), out);
            }
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                leaks(x, today, &format!("{at}.{i}"), out);
            }
        }
        Value::String(s) => {
            // the answer's own clock (as_of, the pin) is today, not a fact about the person
            for m in DATE.find_iter(s) {
                let own_clock = m.as_str().contains(today) || m.as_str().contains(&today.replace('-', ""));
                if !own_clock && !reference(s, m.start(), at) {
                    out.push(format!(
                        "date {:?} at {at}: …{}…",
                        m.as_str(),
                        around(s, m.start(), m.end())
                    ));
                }
            }
            for m in WHO.find_iter(s) {
                out.push(format!(
                    "identity {:?} at {at}: …{}…",
                    m.as_str(),
                    around(s, m.start(), m.end())
                ));
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn no_minimal_mode_answer_carries_a_name_a_lab_or_a_date() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    // ids that would carry a date, a lab and initials: a report key, a lab in the analyte group,
    // a lab report file and a dated document handle
    let mut c = w.conn().await?;
    let o = obs("HbA1c", "5.4", Some("%"), "hba1c", Some("4548-4"), "2026-09-14")
        .printed("report_key", json!(REPORT_KEY))
        .doc(w.doc_id);
    add_obs(&mut c, alex, o, None).await?;
    let o = obs(
        "Ferritina",
        "80",
        Some("ng/mL"),
        "ferritin@labnorte",
        Some("2276-4"),
        "2026-09-14",
    )
    .doc(w.doc_id);
    add_obs(&mut c, alex, o, None).await?;
    drop(c);
    w.exec(&format!(
        "update document set doc_type = 'lab_report' where id = '{}'",
        w.doc_id
    ))
    .await?;
    let mut c = w.conn().await?;
    add_record_json(
        &mut c,
        "condition",
        json!({"profile_id": alex, "text": "Synthetic knee injury", "onset": "2025-04-03"}),
        alex,
    )
    .await?;
    drop(c);

    let tok = w
        .token(Tok {
            identity_mode: "minimal",
            profiles: vec!["alex", "lucia"],
            ..Tok::default()
        })
        .await?;
    w.set_limit(&tok, "rate_per_min", 1_000_000).await?;
    w.set_limit(&tok, "egress_facts_per_day", 1_000_000).await?;
    let cl = w.connect(&tok).await?;
    let today = today().format("%Y-%m-%d").to_string();
    let listed = cl.tool_names().await?;

    let profiles = cl.call("list_profiles", json!({})).await?;
    let handle = profiles.ok()["data"]["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|p| p["profile"].as_str().map(str::to_owned))
        .expect("a profile handle");
    let p = json!("alex");
    let mut calls: Vec<(&str, Value)> = vec![
        ("list_profiles", json!({})),
        ("get_health_status", json!({"profile": p})),
        (
            "search_observations",
            json!({"profile": p, "query": "LDL", "detail": "full"}),
        ),
        (
            "search_observations",
            json!({"profile": p, "query": "Vitamina D", "group_by": "draw"}),
        ),
        (
            "search_observations",
            json!({"profile": p, "query": "HbA1c", "group_by": "draw", "detail": "full"}),
        ),
        (
            "search_observations",
            json!({"profile": p, "query": "ferritin@labnorte", "detail": "full"}),
        ),
        ("get_trend", json!({"profile": p, "code": "ferritin@labnorte"})),
        (
            "search_observations",
            json!({"profile": p, "loinc": "13457-7", "group_by": "draw", "detail": "full"}),
        ),
        ("get_trend", json!({"profile": p, "code": "ldl_c"})),
        ("get_trend", json!({"profile": p, "code": "LOINC:62292-8"})),
        ("check_drug", json!({"profile": p, "drug": "atorvastatin"})),
        ("get_genome_findings", json!({"profile": p})),
        ("lookup_variant", json!({"profile": p, "rsid": "rs429358"})),
        ("list_pending_documents", json!({"profile": p})),
        ("get_timeline", json!({"profile": handle})),
        ("get_timeline", json!({"profile": p, "kinds": ["document", "lab"]})),
        (
            "get_wearables",
            json!({"profile": p, "from": "2026-01-01", "to": today}),
        ),
        ("get_family_history", json!({"profile": p})),
        ("get_family_history", json!({"profile": p, "view": "pedigree"})),
        ("list_genome_comparisons", json!({"profile": p})),
        ("list_genome_comparisons", json!({"profile": p, "view": "events"})),
        (
            "propose",
            json!({"profile": p, "kind": "note", "payload": {"text": "Synthetic reminder"}}),
        ),
        (
            "propose_change",
            json!({"profile": p, "request_id": Uuid::new_v4(), "record_kind": "condition", "op": "add",
                   "fields": {"text": "Synthetic sprain", "onset": "2025-06-07"}}),
        ),
    ];
    for kind in [
        "condition",
        "medication",
        "allergy",
        "immunization",
        "procedure",
        "visit",
        "observation",
        "appointment",
        "supplement_plan",
    ] {
        calls.push(("list_records", json!({"profile": p, "kind": kind, "lifecycle": "all"})));
    }
    for key in ["ldl_latest", "vitd", "statin", "note", "slco1b1", "weight"] {
        calls.push(("get_source", json!({"src_id": w.s(key)})));
    }

    let mut found = Vec::new();
    let mut called: BTreeSet<String> = BTreeSet::new();
    let mut answers: Vec<(String, Value)> = Vec::new();
    for (tool, args) in calls {
        let r = cl.call(tool, args.clone()).await?;
        assert!(!r.is_error, "{tool} {args}: {}", r.raw);
        called.insert(tool.to_string());
        answers.push((tool.to_string(), r.raw.clone()));
    }
    // a document the agent was handed in a minimal answer still opens by that handle
    let draws = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "62292-8", "group_by": "draw"}),
        )
        .await?
        .ok();
    let doc = draws["data"]["results"][0]["draw_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(doc.starts_with("doc_"), "{draws}");
    let page = cl.call("get_document_page", json!({"doc_id": doc, "page": 1})).await?;
    assert!(!page.is_error, "{}", page.raw);
    called.insert("get_document_page".into());
    answers.push(("get_document_page".into(), page.raw.clone()));

    for (tool, raw) in &answers {
        leaks(raw, &today, tool, &mut found);
    }
    let unexercised: Vec<_> = listed.difference(&called).collect();
    assert!(unexercised.is_empty(), "add calls for {unexercised:?}");
    assert!(found.is_empty(), "minimal mode leaks:\n{}", found.join("\n"));
    Ok(())
}
