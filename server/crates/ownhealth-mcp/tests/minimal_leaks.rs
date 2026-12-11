//! `identity_mode: "minimal"` hides who, where and when: no household name, no lab name and no
//! calendar date may reach the agent in any field, ids and labels included, on any path out of the
//! server (`ownhealth_mcp::egress`). This calls every tool a minimal token can see, reads every
//! resource it can list and every resource template, and makes every error the server can raise, on
//! data whose ids would carry a date, a lab and initials, and scans each payload. A tool, a resource
//! template or an error code added without a scan here fails the test.
//!
//! What minimal mode shows instead must still work as input: every redacted handle an answer shows
//! (`profile_<hex>`, `doc_redacted_<hex>`, `draw_<hex>`, `name@provider`) is passed back and must
//! return data, and the real lab names must return nothing, as a lab that does not exist does.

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
/// The synthetic household, its slugs, its labs and the initials of the fixture's report key.
#[allow(clippy::unwrap_used)]
static WHO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)rivera|ortega|\balex\b|\bsam\b|luc[ií]a|carmen|labnorte|labsur|\bLN-|AL9").unwrap()
});
/// The handles minimal mode shows in place of a slug, a dated document id, a report key and a lab.
#[allow(clippy::unwrap_used)]
static HANDLES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(profile_[0-9a-f]{32}|doc_redacted_[0-9a-f]{8}|draw_[0-9a-f]{16}|[a-z0-9_]+@provider)\b").unwrap()
});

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

/// Whether the date at `start` of `s` (at `at`) is the answer's own clock: an envelope's `as_of` or
/// `generated_at`, or the `as of` of a text block's first line. Nothing else may carry today.
fn own_clock(s: &str, start: usize, at: &str) -> bool {
    let (parent, field) = at.rsplit_once('.').unwrap_or(("", at));
    let envelope = parent.ends_with("structuredContent") || parent.ends_with('~');
    (envelope && matches!(field, "as_of" | "generated_at"))
        || (!s[..start].contains('\n') && s[..start].ends_with("as of "))
}

/// The text around a match, so a report stays short.
fn around(s: &str, start: usize, end: usize) -> String {
    let from = s[..start].char_indices().rev().nth(40).map_or(0, |(i, _)| i);
    let to = s[end..].char_indices().nth(40).map_or(s.len(), |(i, _)| end + i);
    s[from..to].replace('\n', " / ")
}

/// Every leak in one payload: (what, where it sits). An envelope inside a JSON text (a resource) is
/// scanned as JSON, rooted at `<where>~`.
fn leaks(v: &Value, today: &str, at: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                // a cursor is opaque and sealed
                if k != "next_cursor" {
                    leaks(x, today, &format!("{at}.{k}"), out);
                }
            }
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                leaks(x, today, &format!("{at}.{i}"), out);
            }
        }
        Value::String(s) => {
            if let Ok(inner @ Value::Object(_)) = serde_json::from_str::<Value>(s) {
                return leaks(&inner, today, &format!("{at}~"), out);
            }
            for m in DATE.find_iter(s) {
                let is_today = m.as_str().contains(today) || m.as_str().contains(&today.replace('-', ""));
                if !(is_today && own_clock(s, m.start(), at)) && !reference(s, m.start(), at) {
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

/// Every handle shown anywhere in `v`.
fn handles(v: &Value, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(m) => m.values().for_each(|x| handles(x, out)),
        Value::Array(a) => a.iter().for_each(|x| handles(x, out)),
        Value::String(s) => {
            if let Ok(inner @ Value::Object(_)) = serde_json::from_str::<Value>(s) {
                return handles(&inner, out);
            }
            out.extend(HANDLES.find_iter(s).map(|m| m.as_str().to_string()));
        }
        _ => {}
    }
}

/// Every error code the server's source can raise (`ToolError::fix`, `ToolError::new`, the v2 code
/// constants, a resource refusal), outside unit tests.
fn raised_codes() -> anyhow::Result<BTreeSet<String>> {
    #[allow(clippy::unwrap_used)]
    let call = Regex::new(r#"(?:ToolError::(?:fix|new)|tool_err)\(\s*(?:"([a-z_]+)"|([A-Z_]+)\b)"#).unwrap();
    #[allow(clippy::unwrap_used)]
    let constant = Regex::new(r#"pub const ([A-Z_]+): &str = "([a-z_]+)";"#).unwrap();
    let mut files = vec![std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))];
    let mut sources = Vec::new();
    while let Some(p) = files.pop() {
        if p.is_dir() {
            files.extend(
                std::fs::read_dir(&p)?
                    .map(|e| e.map(|e| e.path()))
                    .collect::<Result<Vec<_>, _>>()?,
            );
        } else if p.extension().is_some_and(|x| x == "rs") {
            let text = std::fs::read_to_string(&p)?;
            sources.push(match text.find("#[cfg(test)]") {
                Some(i) => text[..i].to_string(),
                None => text,
            });
        }
    }
    let consts: std::collections::HashMap<String, String> = sources
        .iter()
        .flat_map(|s| constant.captures_iter(s).map(|c| (c[1].to_string(), c[2].to_string())))
        .collect();
    let mut out = BTreeSet::new();
    for s in &sources {
        for c in call.captures_iter(s) {
            match (c.get(1), c.get(2)) {
                (Some(code), _) => {
                    out.insert(code.as_str().to_string());
                }
                (None, Some(name)) => {
                    let code = consts
                        .get(name.as_str())
                        .ok_or_else(|| anyhow::anyhow!("error code constant {} has no value", name.as_str()))?;
                    out.insert(code.clone());
                }
                _ => {}
            }
        }
    }
    Ok(out)
}

/// Codes no minimal-mode call can raise on a working server, and why.
const UNRAISED: [(&str, &str); 1] = [(
    "internal_error",
    "only a server fault raises it, and its message is fixed text",
)];

/// The world with ids that would carry a date, a lab and initials: a report key, one analyte from
/// two labs, a lab report file, a dated document handle and a value read by a vendor template.
struct Fixture {
    w: World,
    /// A minimal token on alex, lucia and sam (whose grant reads the summary only).
    tok: String,
    /// The source of the value the template read.
    template_src: String,
    today: String,
}

async fn fixture() -> anyhow::Result<Fixture> {
    let w = world().await?;
    let alex = w.pid("alex");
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
    let o = obs(
        "Ferritina",
        "71",
        Some("ng/mL"),
        "ferritin@labsur",
        Some("2276-4"),
        "2026-08-01",
    );
    add_obs(&mut c, alex, o, None).await?;
    let run: Uuid = sqlx::query_scalar(
        "insert into extraction_run (document_id, engine, extractor, extractor_version, config_hash, status) \
         values ($1, 'text_layer', 'template:es/labnorte', '1.0', '\\x00', 'done') returning id",
    )
    .bind(w.doc_id)
    .fetch_one(&mut *c)
    .await?;
    let mut src = region(alex, w.doc_id, w.boxes[0]);
    src.label = Some("LabNorte · 2026-09-14 · p1".into());
    src.extraction_run_id = Some(run);
    let o = obs("Glucosa", "91", Some("mg/dL"), "glucose", Some("2345-7"), "2026-09-14").doc(w.doc_id);
    let template_src = add_obs(&mut c, alex, o, Some(src)).await?;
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
    let tok = minimal_token(&w, vec!["alex", "lucia", "sam"], all()).await?;
    Ok(Fixture {
        w,
        tok,
        template_src,
        today: today().format("%Y-%m-%d").to_string(),
    })
}

/// A minimal token with no rate or egress limit in the way of a long walk.
async fn minimal_token(
    w: &World,
    profiles: Vec<&'static str>,
    scopes: ownhealth_core::access::Scopes,
) -> anyhow::Result<String> {
    let tok = w
        .token(Tok {
            identity_mode: "minimal",
            profiles,
            scopes,
            ..Tok::default()
        })
        .await?;
    for (limit, v) in [("rate_per_min", 1_000_000), ("egress_facts_per_day", 1_000_000)] {
        w.set_limit(&tok, limit, v).await?;
    }
    Ok(tok)
}

/// The document handle a minimal answer shows for the lab report file.
async fn report_handle(cl: &Client) -> anyhow::Result<String> {
    let draws = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "loinc": "62292-8", "group_by": "draw"}),
        )
        .await?
        .ok();
    Ok(draws["data"]["results"][0]["draw_id"]
        .as_str()
        .unwrap_or_default()
        .to_string())
}

/// One answer of every tool a minimal token can see, each call succeeding, and the tools called.
async fn tool_payloads(f: &Fixture, cl: &Client) -> anyhow::Result<(Vec<(String, Value)>, BTreeSet<String>)> {
    let w = &f.w;
    let profiles = cl.call("list_profiles", json!({})).await?;
    let handle = profiles.ok()["data"]["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["relationship"] == "self")
        .and_then(|p| p["profile"].as_str().map(str::to_owned))
        .expect("the token's own profile handle");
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
        ("search_observations", json!({"profile": p, "query": "Ferritina"})),
        (
            "search_observations",
            json!({"profile": p, "query": "Ferritina", "detail": "full"}),
        ),
        (
            "search_observations",
            json!({"profile": p, "query": "Glucosa", "detail": "full"}),
        ),
        (
            "search_observations",
            json!({"profile": p, "loinc": "13457-7", "group_by": "draw", "detail": "full"}),
        ),
        ("get_trend", json!({"profile": p, "code": "ldl_c"})),
        ("get_trend", json!({"profile": p, "code": "LOINC:62292-8"})),
        ("get_trend", json!({"profile": p, "code": "LOINC:2276-4"})),
        ("check_drug", json!({"profile": p, "drug": "atorvastatin"})),
        ("get_genome_findings", json!({"profile": p})),
        ("lookup_variant", json!({"profile": p, "rsid": "rs429358"})),
        ("list_pending_documents", json!({"profile": p})),
        ("get_timeline", json!({"profile": handle})),
        ("get_timeline", json!({"profile": p, "kinds": ["document", "lab"]})),
        (
            "get_wearables",
            json!({"profile": p, "from": "2026-01-01", "to": f.today}),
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
    calls.push(("get_source", json!({"src_id": f.template_src})));
    let doc = report_handle(cl).await?;
    calls.push(("get_document_page", json!({"doc_id": doc, "page": 1})));

    let mut called: BTreeSet<String> = BTreeSet::new();
    let mut payloads: Vec<(String, Value)> = Vec::new();
    for (tool, args) in calls {
        let r = cl.call(tool, args.clone()).await?;
        assert!(!r.is_error, "{tool} {args}: {}", r.raw);
        called.insert(tool.to_string());
        payloads.push((format!("{tool} {args}"), r.raw.clone()));
    }
    Ok((payloads, called))
}

/// resources/list, a read of every listed resource and of two sources, and the read uris.
async fn resource_payloads(f: &Fixture, cl: &Client) -> anyhow::Result<(Vec<(String, Value)>, Vec<String>)> {
    let mut payloads = Vec::new();
    let list = cl
        .rpc("resources/list", json!({}))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    payloads.push(("resources/list".to_string(), list.clone()));
    let mut uris: Vec<String> = list["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["uri"].as_str().map(str::to_owned))
        .collect();
    uris.push(format!("ownhealth://source/{}", f.w.s("vitd")));
    uris.push(format!("ownhealth://source/{}", f.template_src));
    for uri in &uris {
        let read = cl.read_resource(uri).await.map_err(|e| anyhow::anyhow!("{uri}: {e}"))?;
        payloads.push((format!("resources/read {uri}"), read));
    }
    let refused = cl
        .read_resource("ownhealth://profile/nobody/status")
        .await
        .expect_err("an unknown profile is refused");
    payloads.push(("resources/read refused".into(), json!(refused.message)));
    Ok((payloads, uris))
}

/// One error of every kind a minimal token can meet: (label, CallToolResult).
async fn error_payloads(f: &Fixture, cl: &Client) -> anyhow::Result<Vec<(String, Value)>> {
    let w = &f.w;
    let mut errors: Vec<(String, Value)> = Vec::new();
    let mut expect_error = |label: &str, r: ToolRes| {
        assert!(r.is_error, "{label}: {}", r.raw);
        errors.push((label.to_string(), r.raw));
    };
    let doc = report_handle(cl).await?;
    expect_error(
        "v1 scope on one profile",
        cl.call_tool("get_genome_findings", json!({"profile": "sam"})).await?,
    );
    expect_error(
        "v1 profile not granted",
        cl.call_tool("get_health_status", json!({"profile": "nobody"})).await?,
    );
    expect_error(
        "v2 profile not granted",
        cl.call_tool("list_records", json!({"profile": "nobody", "kind": "condition"}))
            .await?,
    );
    expect_error(
        "v1 bad input",
        cl.call_tool("search_observations", json!({"profile": "alex"})).await?,
    );
    expect_error(
        "v2 bad input",
        cl.call_tool(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "condition",
                   "op": "add", "fields": {"text": "x", "clinical_status": "nonsense"}}),
        )
        .await?,
    );
    expect_error(
        "unknown source",
        cl.call_tool("get_source", json!({"src_id": "src_nothing_here"}))
            .await?,
    );
    expect_error(
        "unknown drug",
        cl.call_tool("check_drug", json!({"profile": "alex", "drug": "zzzunknown"}))
            .await?,
    );
    let conditions = cl
        .call("list_records", json!({"profile": "alex", "kind": "condition"}))
        .await?
        .ok();
    let target = conditions["data"]["records"][0]["id"].clone();
    expect_error(
        "stale version",
        cl.call_tool(
            "propose_change",
            json!({"profile": "alex", "request_id": Uuid::new_v4(), "record_kind": "condition",
                   "op": "correct", "target": {"id": target, "version": "bogus"}, "reason": "Synthetic correction",
                   "fields": {"text": "Synthetic knee sprain"}}),
        )
        .await?,
    );
    let request = Uuid::new_v4();
    let add = |text: &str| {
        json!({"profile": "alex", "request_id": request, "record_kind": "condition", "op": "add",
               "fields": {"text": text}})
    };
    cl.call_tool("propose_change", add("Synthetic one")).await?;
    expect_error(
        "idempotency conflict",
        cl.call_tool("propose_change", add("Synthetic two")).await?,
    );
    expect_error("unknown tool", cl.call_tool("no_such_tool", json!({})).await?);
    // a narrow token: tools outside its scopes, and a page that may hold facts it cannot read
    let narrow = minimal_token(
        w,
        vec!["alex", "lucia"],
        scopes(&["read:summary", "read:documents_text", "write:propose"]),
    )
    .await?;
    let ncl = w.connect(&narrow).await?;
    expect_error(
        "v1 scope on every profile",
        ncl.call_tool("get_genome_findings", json!({"profile": "alex"})).await?,
    );
    expect_error(
        "v2 scope",
        ncl.call_tool("list_records", json!({"profile": "alex", "kind": "condition"}))
            .await?,
    );
    expect_error(
        "page withheld",
        ncl.call_tool("get_document_page", json!({"doc_id": doc, "page": 1}))
            .await?,
    );
    // the daily caps and the rate bucket
    for (limit, tool, args, label) in [
        (
            "rate_per_min",
            "get_health_status",
            json!({"profile": "alex"}),
            "rate limited",
        ),
        (
            "egress_facts_per_day",
            "search_observations",
            json!({"profile": "alex", "query": "LDL", "detail": "full"}),
            "egress budget",
        ),
        (
            "genome_raw_lookups_per_day",
            "lookup_variant",
            json!({"profile": "alex", "rsid": "rs429358"}),
            "lookup cap",
        ),
        (
            "proposals_per_day",
            "propose",
            json!({"profile": "alex", "kind": "note", "payload": {"text": "Synthetic"}}),
            "propose cap",
        ),
        (
            "document_pages_per_day",
            "get_document_page",
            json!({"doc_id": doc, "page": 1}),
            "page cap",
        ),
    ] {
        let capped = minimal_token(w, vec!["alex", "lucia"], all()).await?;
        w.set_limit(&capped, limit, i64::from(limit == "rate_per_min")).await?;
        let ccl = w.connect(&capped).await?;
        if limit == "rate_per_min" {
            ccl.call_tool(tool, args.clone()).await?;
        }
        expect_error(label, ccl.call_tool(tool, args).await?);
    }
    Ok(errors)
}

fn assert_no_leaks(payloads: &[(String, Value)], today: &str) {
    let mut found = Vec::new();
    for (label, raw) in payloads {
        leaks(raw, today, label, &mut found);
    }
    assert!(found.is_empty(), "minimal mode leaks:\n{}", found.join("\n"));
}

#[tokio::test]
async fn no_tool_answer_carries_a_name_a_lab_or_a_date() -> R {
    let f = fixture().await?;
    let cl = f.w.connect(&f.tok).await?;
    let (payloads, called) = tool_payloads(&f, &cl).await?;
    let unexercised: Vec<_> = cl.tool_names().await?.difference(&called).cloned().collect();
    assert!(unexercised.is_empty(), "add calls for {unexercised:?}");
    assert_no_leaks(&payloads, &f.today);
    Ok(())
}

#[tokio::test]
async fn no_resource_carries_a_name_a_lab_or_a_date() -> R {
    let f = fixture().await?;
    let cl = f.w.connect(&f.tok).await?;
    let (payloads, uris) = resource_payloads(&f, &cl).await?;
    let templates = cl
        .rpc("resources/templates/list", json!({}))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    for t in templates["resourceTemplates"].as_array().into_iter().flatten() {
        let template = t["uriTemplate"].as_str().unwrap_or_default();
        let pattern = Regex::new(&format!(
            "^{}$",
            regex::escape(template)
                .replace(r"\{src_id\}", "[^/]+")
                .replace(r"\{id\}", "[^/]+")
        ))?;
        assert!(
            uris.iter().any(|u| pattern.is_match(u)),
            "read a resource of template {template}"
        );
    }
    assert_no_leaks(&payloads, &f.today);
    Ok(())
}

#[tokio::test]
async fn no_error_carries_a_name_a_lab_or_a_date() -> R {
    let f = fixture().await?;
    let cl = f.w.connect(&f.tok).await?;
    let errors = error_payloads(&f, &cl).await?;
    let codes: BTreeSet<String> = errors
        .iter()
        .filter_map(|(_, raw)| raw["structuredContent"]["code"].as_str().map(str::to_owned))
        .collect();
    let unraised: BTreeSet<String> = UNRAISED.iter().map(|(c, _)| c.to_string()).collect();
    let missing: Vec<_> = raised_codes()?
        .into_iter()
        .filter(|c| !codes.contains(c) && !unraised.contains(c))
        .collect();
    let made: Vec<String> = errors
        .iter()
        .map(|(label, raw)| format!("{label}: {}", raw["structuredContent"]["code"]))
        .collect();
    assert!(
        missing.is_empty(),
        "make an error for each of {missing:?}; made:\n{}",
        made.join("\n")
    );
    assert_no_leaks(&errors, &f.today);
    // a refusal lists the profiles this token may use, by handle
    let refused = &errors
        .iter()
        .find(|(l, _)| l == "v1 profile not granted")
        .expect("profile not granted")
        .1;
    let allowed = strs(&refused["structuredContent"]["allowed"]);
    assert_eq!(allowed.len(), 3, "{refused}");
    assert!(allowed.iter().all(|a| a.starts_with("profile_")), "{refused}");
    Ok(())
}

#[tokio::test]
async fn every_handle_minimal_mode_shows_opens_again() -> R {
    let f = fixture().await?;
    let cl = f.w.connect(&f.tok).await?;
    let mut payloads = tool_payloads(&f, &cl).await?.0;
    payloads.extend(resource_payloads(&f, &cl).await?.0);
    payloads.extend(error_payloads(&f, &cl).await?);
    let mut shown = BTreeSet::new();
    for (_, raw) in &payloads {
        handles(raw, &mut shown);
    }
    let kind = |prefix: &str| -> Vec<String> { shown.iter().filter(|h| h.starts_with(prefix)).cloned().collect() };
    let (profiles, docs, draws) = (kind("profile_"), kind("doc_redacted_"), kind("draw_"));
    let groups: Vec<String> = shown.iter().filter(|h| h.ends_with("@provider")).cloned().collect();
    for (what, list) in [
        ("profile", &profiles),
        ("document", &docs),
        ("draw", &draws),
        ("group", &groups),
    ] {
        assert!(
            !list.is_empty(),
            "no {what} handle was shown: the round trip proves nothing"
        );
    }
    let mut closed = Vec::new();
    for h in &profiles {
        let r = cl.call_tool("get_health_status", json!({"profile": h})).await?;
        if r.is_error {
            closed.push(format!("get_health_status {h}: {}", r.sc));
        }
        if let Err(e) = cl.read_resource(&format!("ownhealth://profile/{h}/status")).await {
            closed.push(format!("status resource {h}: {e}"));
        }
    }
    for h in &docs {
        let r = cl
            .call_tool("get_document_page", json!({"doc_id": h, "page": 1}))
            .await?;
        if r.is_error {
            closed.push(format!("get_document_page {h}: {}", r.sc));
        }
    }
    // a draw read from a report opens that report; a draw no document stands behind opens nothing
    let hba1c = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "HbA1c", "group_by": "draw"}),
        )
        .await?
        .ok();
    let report_draw = hba1c["data"]["results"][0]["draw_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(draws.contains(&report_draw), "{report_draw}");
    for h in &draws {
        let r = cl
            .call_tool("get_document_page", json!({"doc_id": h, "page": 1}))
            .await?;
        if *h == report_draw && r.is_error {
            closed.push(format!("get_document_page {h}: {}", r.sc));
        } else if *h != report_draw && r.sc["code"] != "unknown" {
            closed.push(format!("get_document_page {h} (no document): {}", r.sc));
        }
    }
    for g in &groups {
        let found = cl
            .call_tool(
                "search_observations",
                json!({"profile": "alex", "query": g, "detail": "full"}),
            )
            .await?;
        if !found.sc["data"]["results"].as_array().is_some_and(|r| !r.is_empty()) {
            closed.push(format!("search_observations {g}: {}", found.sc));
        }
        let trend = cl.call_tool("get_trend", json!({"profile": "alex", "code": g})).await?;
        if !trend.sc["data"]["points"].as_array().is_some_and(|p| !p.is_empty()) {
            closed.push(format!("get_trend {g}: {}", trend.sc));
        }
    }
    assert!(groups.contains(&"ferritin@provider".to_string()), "{groups:?}");
    assert!(closed.is_empty(), "handles that do not open:\n{}", closed.join("\n"));
    Ok(())
}

#[tokio::test]
async fn a_real_lab_name_reads_as_a_lab_that_does_not_exist() -> R {
    let f = fixture().await?;
    let cl = f.w.connect(&f.tok).await?;
    let probe = |r: &ToolRes| -> Value {
        if r.is_error {
            json!({"error": r.sc["code"]})
        } else {
            json!({
                "results": r.sc["data"]["results"],
                "points": r.sc["data"]["points"],
                "groups": r.sc["data"]["resolved"]["alias_groups"],
            })
        }
    };
    let mut seen = Vec::new();
    for lab in ["nolab", "labnorte", "labsur"] {
        let code = format!("ferritin@{lab}");
        let search = cl
            .call_tool(
                "search_observations",
                json!({"profile": "alex", "query": code, "detail": "full"}),
            )
            .await?;
        let trend = cl
            .call_tool("get_trend", json!({"profile": "alex", "code": code}))
            .await?;
        seen.push((lab, probe(&search), probe(&trend)));
    }
    let (_, none_search, none_trend) = seen[0].clone();
    for (lab, search, trend) in &seen {
        assert_eq!(
            (search, trend),
            (&none_search, &none_trend),
            "ferritin@{lab} answers differently from a lab that does not exist"
        );
    }
    Ok(())
}

#[tokio::test]
async fn two_labs_of_one_analyte_read_as_one_result() -> R {
    let f = fixture().await?;
    let cl = f.w.connect(&f.tok).await?;
    let ferritin = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "ferritin@provider"}),
        )
        .await?
        .ok();
    let rows = ferritin["data"]["results"].as_array().cloned().unwrap_or_default();
    assert_eq!(rows.len(), 1, "{}", ferritin["data"]);
    assert_eq!(rows[0]["group"], "ferritin@provider");
    assert_eq!(
        ferritin["data"]["resolved"]["alias_groups"],
        json!(["ferritin@provider"])
    );
    Ok(())
}

#[tokio::test]
async fn a_template_named_after_its_lab_reads_template() -> R {
    let f = fixture().await?;
    let cl = f.w.connect(&f.tok).await?;
    let source = cl.call("get_source", json!({"src_id": f.template_src})).await?.ok();
    assert_eq!(source["data"]["extraction"]["parser"], "template", "{}", source["data"]);
    let resource = cl.read_text(&format!("ownhealth://source/{}", f.template_src)).await?;
    assert!(!resource.to_lowercase().contains("labnorte"), "{resource}");
    Ok(())
}

#[tokio::test]
async fn a_pseudonymous_token_reads_no_lab_inside_a_group_a_label_or_a_template() -> R {
    let w = world().await?;
    let alex = w.pid("alex");
    let mut c = w.conn().await?;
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
    let tok = w
        .token(Tok {
            identity_mode: "pseudonymous",
            ..Tok::default()
        })
        .await?;
    let cl = w.connect(&tok).await?;
    let shown = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "ferritin@provider", "detail": "full"}),
        )
        .await?
        .ok();
    assert_eq!(shown["data"]["results"][0]["group"], "ferritin@provider");
    // the provider still shows as its role, as the identity modes promise
    assert_eq!(shown["data"]["results"][0]["lab"], "lab");
    let real = cl
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "ferritin@labnorte", "detail": "full"}),
        )
        .await?
        .ok();
    assert!(
        real["data"]["results"].as_array().is_none_or(Vec::is_empty),
        "{}",
        real["data"]
    );
    let source = cl.call("get_source", json!({"src_id": w.s("vitd")})).await?.ok();
    assert!(
        !source.to_string().to_lowercase().contains("labnorte"),
        "{}",
        source["data"]
    );
    // a full token still reads the lab
    let full = w.connect(&w.tok().await?).await?;
    let named = full
        .call(
            "search_observations",
            json!({"profile": "alex", "query": "ferritin@labnorte", "detail": "full"}),
        )
        .await?
        .ok();
    assert_eq!(named["data"]["results"][0]["group"], "ferritin@labnorte");
    Ok(())
}
