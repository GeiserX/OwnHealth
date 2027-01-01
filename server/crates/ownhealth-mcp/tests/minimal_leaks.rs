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

use base64::{Engine as _, engine::general_purpose::STANDARD};
use common::*;
use ownhealth_core::access::{Principal, effective_permission};
use ownhealth_core::cycle_history::{CycleIntervalIn, add_interval};
use ownhealth_core::notes::{NoteCorrection, NoteIn, add_note, correct_note};
use ownhealth_core::private_records::{CycleEntryIn, DirectiveIn, add_cycle_entry, add_directive};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::testing::OpensEverySource;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// A calendar date written with dashes, or as 8 digits on its own (`LN-20260914-AL9`).
#[allow(clippy::unwrap_used)]
static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]{4}-[0-9]{2}-[0-9]{2}|(?-u:\b[0-9]{8}\b)").unwrap());
/// A complete UUID with a version and variant of RFC 9562. Its first block can be 8 digits that read as a date.
#[allow(clippy::unwrap_used)]
static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}").unwrap()
});
/// The synthetic household, its slugs, its labs and the initials of the fixture's report key.
#[allow(clippy::unwrap_used)]
static WHO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)rivera|ortega|\balex\b|\bsam\b|luc[ií]a|carmen|labnorte|labsur|\bLN-|AL9").unwrap()
});
/// The handles minimal mode shows in place of a slug, a dated document id, a report key and a lab.
#[allow(clippy::unwrap_used)]
static HANDLES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(profile_[0-9a-f]{32}|doc_(?:redacted|undated)_[0-9a-f]{8}|draw_[0-9a-f]{16}|[a-z0-9_]+@provider)\b")
        .unwrap()
});

const REPORT_KEY: &str = "LN-20260914-AL9";
/// The stored report's title and filename, and the name a transfer sends: each names the
/// household, a lab and a day, and minimal mode shows none of them.
const REPORT_TITLE: &str = "LabNorte Alex Rivera 2026-09-14";
const REPORT_FILENAME: &str = "alex-rivera-labnorte-20260914.pdf";
const TRANSFER_FILENAME: &str = "Alex Rivera LabNorte 2026-09-14.pdf";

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

/// Whether the match at `start..end` of `s` is part of a complete UUID that stands on its own: no letter,
/// digit, `_` or `-` touches either end.
fn in_uuid(s: &str, start: usize, end: usize) -> bool {
    let joined = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    UUID.find_iter(s).any(|u| {
        u.start() <= start && end <= u.end() && !s[..u.start()].ends_with(joined) && !s[u.end()..].starts_with(joined)
    })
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
                if in_uuid(s, m.start(), m.end()) {
                    continue;
                }
                let format = if m.as_str().len() == 8 { "%Y%m%d" } else { "%Y-%m-%d" };
                if chrono::NaiveDate::parse_from_str(m.as_str(), format).is_err() {
                    continue;
                }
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
    // a code an error enum maps to before it reaches `ToolError::fix(code, ...)`
    // (`TransferError::Quota => ("staging_quota", ...)`)
    #[allow(clippy::unwrap_used)]
    let mapped = Regex::new(r#"\b\w*Error::\w+\s*=>\s*\(\s*"([a-z_]+)""#).unwrap();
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
        out.extend(mapped.captures_iter(s).map(|c| c[1].to_string()));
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
const UNRAISED: [(&str, &str); 3] = [
    (
        "internal_error",
        "only a server fault raises it, and its message is fixed text",
    ),
    (
        "schema_newer",
        "only a server older than its database raises it, and its message is fixed text",
    ),
    (
        "outcome_unknown",
        "only a database that stops answering raises it, and its message is fixed text",
    ),
];

/// The world with ids that would carry a date, a lab and initials: a report key, one analyte from
/// two labs, a lab report file, a dated document handle and a value read by a vendor template.
struct Fixture {
    w: World,
    /// A minimal token on alex, lucia and sam (whose grant reads the summary only).
    tok: String,
    /// The handles `tok` names alex and sam by: minimal mode takes no slug.
    alex: String,
    sam: String,
    /// The source of the value the template read.
    template_src: String,
    /// The sources of the seeded cycle log and periods.
    cycle_srcs: Vec<String>,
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
        "update document set doc_type = 'lab_report', title = '{REPORT_TITLE}', filename = '{REPORT_FILENAME}' \
         where id = '{}'",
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
    seed_note_and_directive(&w, &template_src).await?;
    let cycle_srcs = seed_cycle(&w).await?;
    let tok = minimal_token(&w, vec!["alex", "lucia", "sam"], all()).await?;
    let (alex, sam) = (w.handle(&tok, "alex").await?, w.handle(&tok, "sam").await?);
    Ok(Fixture {
        w,
        tok,
        alex,
        sam,
        template_src,
        cycle_srcs,
        today: today().format("%Y-%m-%d").to_string(),
    })
}

/// A note in two versions and a care directive on alex, each naming the household, a lab and a day
/// in its title, its text and its dates, the note citing the source a template read.
async fn seed_note_and_directive(w: &World, cited: &str) -> anyhow::Result<()> {
    let alex = w.pid("alex");
    let mut tx = w.db.pool.begin().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let perm = effective_permission(&mut tx, &owner, alex).await?;
    let src = || {
        SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(w.user("alex")))
        })
    };
    let note: NoteIn = serde_json::from_value(json!({
        "profile_id": alex,
        "kind": "doctor_brief",
        "title": "Alex Rivera, LabNorte 2026-09-14",
        "body": "Alex Rivera saw Dr Carmen Ortega on 2026-09-14.\nLabNorte report LN-20260914-AL9 follows.",
        "effective_at": "2026-09-14T09:30:00+02:00",
        "sources": [cited],
    }))?;
    let first = add_note(
        &mut tx,
        &w.rt.blobs,
        &perm,
        &OpensEverySource,
        &note,
        &src(),
        None,
        true,
    )
    .await?;
    let mut fix = note.clone();
    fix.body = format!("{}\nLucia Rivera came along on 2026-09-15.", note.body);
    correct_note(
        &mut tx,
        &w.rt.blobs,
        &perm,
        &OpensEverySource,
        first.note.id,
        NoteCorrection {
            input: &fix,
            sensitivity_override: None,
            reason: "Alex Rivera added Lucia on 2026-09-15",
            keep_quotes: true,
            sources: None,
        },
        &src(),
        true,
    )
    .await?;
    let directive: DirectiveIn = serde_json::from_value(json!({
        "profile_id": alex,
        "title": "Alex Rivera: no transfusion after 2026-09-14",
        "body": "Agreed with Dr Carmen Ortega at LabNorte on 2026-09-14.",
        "effective_on": "2026-09-14",
    }))?;
    add_directive(&mut tx, &perm, &directive, &src(), "person").await?;
    tx.commit().await?;
    Ok(())
}

/// Three logged days and two stored periods on alex, each note naming the household, a lab and a
/// day: the sources of every row.
async fn seed_cycle(w: &World) -> anyhow::Result<Vec<String>> {
    let alex = w.pid("alex");
    let mut tx = w.db.pool.begin().await?;
    let owner = Principal::session(w.user("alex"), w.family.household_id);
    let perm = effective_permission(&mut tx, &owner, alex).await?;
    let src = || {
        SrcRef::New(SrcIn {
            profile_id: Some(alex),
            ..SrcIn::manual(Some(w.user("alex")))
        })
    };
    let mut srcs = Vec::new();
    for (date, flow, note) in [
        (
            "2026-09-14",
            "heavy",
            "Alex Rivera: cramps before the LabNorte draw on 2026-09-14",
        ),
        ("2026-09-15", "medium", "Lucia Rivera drove me home, 20260915"),
        ("2026-09-16", "light", "Dr Carmen Ortega called on 2026-09-16"),
    ] {
        let entry: CycleEntryIn = serde_json::from_value(json!({
            "profile_id": alex, "date": date, "flow": flow, "pain": 4,
            "symptoms": ["cramps"], "note": note,
        }))?;
        srcs.push(add_cycle_entry(&mut tx, &perm, &entry, &src(), "person").await?.src_id);
    }
    for (start, end) in [("2026-08-17", "2026-08-21"), ("2026-09-14", "2026-09-18")] {
        let period: CycleIntervalIn = serde_json::from_value(json!({
            "profile_id": alex, "start_on": start, "end_on": end,
        }))?;
        srcs.push(add_interval(&mut tx, &perm, &period, &src(), "person").await?.src_id);
    }
    tx.commit().await?;
    Ok(srcs)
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

/// The document handle a minimal answer shows for the lab report file, read on `profile` (alex's
/// handle for the token of `cl`).
async fn report_handle(cl: &Client, profile: &str) -> anyhow::Result<String> {
    let draws = cl
        .call(
            "search_observations",
            json!({"profile": profile, "loinc": "62292-8", "group_by": "draw"}),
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
    let p = json!(f.alex);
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
        ("list_documents", json!({"profile": p})),
        ("list_documents", json!({"profile": p, "doc_type": "lab_report"})),
        ("list_genome_comparisons", json!({"profile": p})),
        ("list_genome_comparisons", json!({"profile": p, "view": "events"})),
        ("list_notes", json!({"profile": p, "lifecycle": "all"})),
        ("list_care_directives", json!({"profile": p, "lifecycle": "all"})),
        ("list_cycle_entries", json!({"profile": p, "lifecycle": "all"})),
        (
            "list_cycle_entries",
            json!({"profile": p, "from": "2026-09-01", "to": "2026-09-30"}),
        ),
        (
            "get_cycle_history",
            json!({"profile": p, "from": "2026-08-01", "to": "2026-10-31"}),
        ),
        (
            "propose_change",
            json!({"profile": p, "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "add",
                   "reason": "Alex Rivera logged 2026-10-20",
                   "fields": {"date": "2026-10-20", "flow": "light",
                              "note": "Alex Rivera, after LabNorte on 2026-10-20"}}),
        ),
        (
            "propose_change",
            json!({"profile": p, "request_id": Uuid::new_v4(), "record_kind": "cycle_interval", "op": "add",
                   "reason": "Lucia Rivera remembers 2026-10-19",
                   "fields": {"start_on": "2026-10-19", "end_on": "2026-10-22"}}),
        ),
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
    for src in &f.cycle_srcs {
        calls.push(("get_source", json!({"src_id": src})));
    }
    // each logged day by its id, and a correction and a retraction of one at its version
    let entries = cl.call("list_cycle_entries", json!({"profile": p})).await?.ok();
    let entries: Vec<Value> = entries["data"]["records"].as_array().cloned().unwrap_or_default();
    assert_eq!(entries.len(), 3, "the seeded log is listed: {entries:?}");
    for e in &entries {
        calls.push(("list_cycle_entries", json!({"profile": p, "id": e["id"]})));
    }
    calls.push((
        "propose_change",
        json!({"profile": p, "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "correct",
               "target": {"id": entries[0]["id"], "version": entries[0]["version"]},
               "reason": "Carmen Ortega said 2026-09-16 was spotting",
               "fields": {"flow": "spotting", "note": "Alex Rivera at LabNorte 2026-09-16"}}),
    ));
    let history = cl
        .call(
            "get_cycle_history",
            json!({"profile": p, "from": "2026-08-01", "to": "2026-10-31"}),
        )
        .await?
        .ok();
    let periods: Vec<Value> = history["data"]["periods"].as_array().cloned().unwrap_or_default();
    assert_eq!(periods.len(), 2, "the seeded periods are listed: {history}");
    calls.push((
        "propose_change",
        json!({"profile": p, "request_id": Uuid::new_v4(), "record_kind": "cycle_interval", "op": "retract",
               "target": {"id": periods[0]["id"], "version": periods[0]["version"]},
               "reason": "Alex Rivera entered 2026-08-17 twice"}),
    ));
    let doc = report_handle(cl, &f.alex).await?;
    calls.push(("get_document_page", json!({"doc_id": doc, "page": 1})));
    // every note version, the seeded brief's current one listing its earlier one
    let notes = cl
        .call("list_notes", json!({"profile": p, "lifecycle": "all"}))
        .await?
        .ok();
    let versions: Vec<Value> = notes["data"]["notes"].as_array().cloned().unwrap_or_default();
    assert!(
        versions.iter().any(|v| v["lifecycle"] == "superseded"),
        "the corrected brief is listed: {notes}"
    );
    for v in versions {
        calls.push(("get_note", json!({"profile": p, "id": v["id"]})));
    }

    let mut called: BTreeSet<String> = BTreeSet::new();
    let mut payloads: Vec<(String, Value)> = Vec::new();
    for (tool, args) in calls {
        let r = cl.call(tool, args.clone()).await?;
        assert!(!r.is_error, "{tool} {args}: {}", r.raw);
        called.insert(tool.to_string());
        payloads.push((format!("{tool} {args}"), r.raw.clone()));
    }
    // a whole document transfer, its client filename naming the household, a lab and a day
    let begin = declare(&f.alex, PDF, PDF);
    let fresh = cl.call("begin_import", begin.clone()).await?;
    let id = fresh.ok()["data"]["transfer_id"].clone();
    payloads.push(("begin_import fresh".into(), fresh.raw));
    let steps = [
        // the same request_id replays the first answer
        ("begin_import", begin),
        (
            "append_import_chunk",
            json!({"profile": p, "transfer_id": id, "request_id": Uuid::new_v4(), "offset": 0,
                   "bytes_base64": STANDARD.encode(PDF)}),
        ),
        ("get_import_status", json!({"profile": p, "transfer_id": id})),
        (
            "submit_import",
            json!({"profile": p, "transfer_id": id, "request_id": Uuid::new_v4()}),
        ),
        ("get_import_status", json!({"profile": p, "transfer_id": id})),
    ];
    for (tool, args) in steps {
        let r = cl.call(tool, args.clone()).await?;
        assert!(!r.is_error, "{tool} {args}: {}", r.raw);
        called.insert(tool.to_string());
        payloads.push((format!("{tool} {args}"), r.raw.clone()));
    }
    // an unsubmitted transfer, discarded
    let other = cl.call("begin_import", declare(&f.alex, PDF, PDF)).await?;
    let other_id = other.ok()["data"]["transfer_id"].clone();
    payloads.push(("staged transfer to cancel".into(), other.raw));
    let args = json!({"profile": p, "transfer_id": other_id});
    let r = cl.call("cancel_import", args.clone()).await?;
    assert!(!r.is_error, "cancel_import {args}: {}", r.raw);
    called.insert("cancel_import".to_string());
    payloads.push((format!("cancel_import {args}"), r.raw.clone()));
    Ok((payloads, called))
}

/// A synthetic PDF a transfer sends.
const PDF: &[u8] = b"%PDF-1.7 synthetic staged report";

/// A fresh minimal token on alex for one transfer error (a token holds four open transfers), its
/// client and alex's handle.
async fn transfer_client(w: &World) -> anyhow::Result<(Client, String)> {
    let tok = minimal_token(w, vec!["alex"], all()).await?;
    Ok((w.connect(&tok).await?, w.handle(&tok, "alex").await?))
}

/// A begin_import declaration of `bytes` on `profile`, with the checksum of `sha_of`.
fn declare(profile: &str, bytes: &[u8], sha_of: &[u8]) -> Value {
    json!({"profile": profile, "request_id": Uuid::new_v4(), "purpose": "document", "format": "pdf",
           "filename": TRANSFER_FILENAME, "bytes": bytes.len(), "sha256": hex::encode(Sha256::digest(sha_of))})
}

/// Stage `bytes` declared with the checksum of `sha_of`, every byte sent when `send` is set: the
/// transfer id.
async fn staged(cl: &Client, profile: &str, bytes: &[u8], sha_of: &[u8], send: bool) -> anyhow::Result<Value> {
    let begun = cl
        .call_tool("begin_import", declare(profile, bytes, sha_of))
        .await?
        .ok();
    let id = begun["data"]["transfer_id"].clone();
    if send {
        cl.call_tool(
            "append_import_chunk",
            json!({"profile": profile, "transfer_id": id, "request_id": Uuid::new_v4(), "offset": 0,
                   "bytes_base64": STANDARD.encode(bytes)}),
        )
        .await?
        .ok();
    }
    Ok(id)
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
    fn with_code(label: &str, code: &str, r: ToolRes) -> ToolRes {
        assert!(r.is_error, "{label}: {}", r.raw);
        assert_eq!(r.err()["code"], code, "{label}: {}", r.raw);
        r
    }
    let doc = report_handle(cl, &f.alex).await?;
    let alex = f.alex.as_str();
    expect_error(
        "v1 scope on one profile",
        cl.call_tool("get_genome_findings", json!({"profile": f.sam})).await?,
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
        cl.call_tool("search_observations", json!({"profile": alex})).await?,
    );
    expect_error(
        "v2 bad input",
        cl.call_tool(
            "propose_change",
            json!({"profile": alex, "request_id": Uuid::new_v4(), "record_kind": "condition",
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
        cl.call_tool("check_drug", json!({"profile": alex, "drug": "zzzunknown"}))
            .await?,
    );
    let conditions = cl
        .call("list_records", json!({"profile": alex, "kind": "condition"}))
        .await?
        .ok();
    let target = conditions["data"]["records"][0]["id"].clone();
    expect_error(
        "stale version",
        cl.call_tool(
            "propose_change",
            json!({"profile": alex, "request_id": Uuid::new_v4(), "record_kind": "condition",
                   "op": "correct", "target": {"id": target, "version": "bogus"}, "reason": "Synthetic correction",
                   "fields": {"text": "Synthetic knee sprain"}}),
        )
        .await?,
    );
    let request = Uuid::new_v4();
    let add = |text: &str| {
        json!({"profile": alex, "request_id": request, "record_kind": "condition", "op": "add",
               "fields": {"text": text}})
    };
    cl.call_tool("propose_change", add("Synthetic one")).await?;
    expect_error(
        "idempotency conflict",
        cl.call_tool("propose_change", add("Synthetic two")).await?,
    );
    expect_error("unknown tool", cl.call_tool("no_such_tool", json!({})).await?);
    // the cycle tools: a value the schema refuses, a logged day, an overlapping period whose
    // refusal names the stored dates, a window too wide, and an unknown record
    let cycle_add = |kind: &str, fields: Value| {
        json!({"profile": alex, "request_id": Uuid::new_v4(), "record_kind": kind, "op": "add",
               "reason": "Alex Rivera at LabNorte on 2026-09-14", "fields": fields})
    };
    expect_error(
        "cycle schema",
        with_code(
            "cycle schema",
            "bad_input",
            cl.call_tool(
                "propose_change",
                cycle_add(
                    "cycle_entry",
                    json!({"date": "2026-10-01", "flow": "Alex Rivera 2026-09-14"}),
                ),
            )
            .await?,
        ),
    );
    expect_error(
        "cycle logged day",
        with_code(
            "cycle logged day",
            "bad_input",
            cl.call_tool(
                "propose_change",
                cycle_add(
                    "cycle_entry",
                    json!({"date": "2026-09-14", "note": "Lucia Rivera, LabNorte, 2026-09-14"}),
                ),
            )
            .await?,
        ),
    );
    expect_error(
        "cycle overlapping period",
        with_code(
            "cycle overlapping period",
            "bad_input",
            cl.call_tool(
                "propose_change",
                cycle_add(
                    "cycle_interval",
                    json!({"start_on": "2026-09-16", "end_on": "2026-09-20"}),
                ),
            )
            .await?,
        ),
    );
    expect_error(
        "cycle precision",
        with_code(
            "cycle precision",
            "bad_input",
            cl.call_tool(
                "propose_change",
                cycle_add(
                    "cycle_interval",
                    json!({"start_on": "2026-07-14", "start_precision": "month"}),
                ),
            )
            .await?,
        ),
    );
    expect_error(
        "cycle window",
        with_code(
            "cycle window",
            "bad_input",
            cl.call_tool(
                "get_cycle_history",
                json!({"profile": alex, "from": "2000-01-01", "to": "2026-09-14"}),
            )
            .await?,
        ),
    );
    expect_error(
        "cycle unknown record",
        with_code(
            "cycle unknown record",
            "unknown",
            cl.call_tool(
                "list_cycle_entries",
                json!({"profile": alex, "id": "cyc_Alex_Rivera_2026-09-14"}),
            )
            .await?,
        ),
    );
    // the document catalogue searches titles and filenames in full mode only
    expect_error(
        "catalogue query",
        cl.call_tool("list_documents", json!({"profile": alex, "query": "Rivera"}))
            .await?,
    );
    // document transfers: a first name, an unknown transfer, a chunk off its offset, a submit
    // before every byte, a checksum and a format that do not match, and the open-transfer quota
    expect_error(
        "transfer by first name",
        cl.call_tool("begin_import", declare("alex", PDF, PDF)).await?,
    );
    expect_error(
        "unknown transfer",
        cl.call_tool(
            "get_import_status",
            json!({"profile": alex, "transfer_id": Uuid::new_v4()}),
        )
        .await?,
    );
    let (tcl, talex) = transfer_client(w).await?;
    let id = staged(&tcl, &talex, PDF, PDF, false).await?;
    expect_error(
        "chunk offset",
        tcl.call_tool(
            "append_import_chunk",
            json!({"profile": talex, "transfer_id": id, "request_id": Uuid::new_v4(), "offset": 4,
                   "bytes_base64": STANDARD.encode(PDF)}),
        )
        .await?,
    );
    expect_error(
        "transfer incomplete",
        tcl.call_tool(
            "submit_import",
            json!({"profile": talex, "transfer_id": id, "request_id": Uuid::new_v4()}),
        )
        .await?,
    );
    let (tcl, talex) = transfer_client(w).await?;
    let id = staged(&tcl, &talex, PDF, b"other bytes", true).await?;
    expect_error(
        "transfer checksum",
        tcl.call_tool(
            "submit_import",
            json!({"profile": talex, "transfer_id": id, "request_id": Uuid::new_v4()}),
        )
        .await?,
    );
    let text: &[u8] = b"Alex Rivera, LabNorte, 2026-09-14: not a PDF";
    let (tcl, talex) = transfer_client(w).await?;
    let id = staged(&tcl, &talex, text, text, true).await?;
    expect_error(
        "transfer format",
        tcl.call_tool(
            "submit_import",
            json!({"profile": talex, "transfer_id": id, "request_id": Uuid::new_v4()}),
        )
        .await?,
    );
    // a daily CSV whose provider the policy withholds from agents, its rows naming the household,
    // a lab and a day: the refusal says why, never which provider or what the rows held
    let csv: &[u8] = concat!(
        "date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive\n",
        "2026-09-14,steps,sum,8000,count,Alex Rivera LabNorte,oura,steps,1,null,Europe/Madrid,day,1,24,false\n",
    )
    .as_bytes();
    let (tcl, talex) = transfer_client(w).await?;
    let begun = tcl
        .call_tool(
            "begin_import",
            json!({"profile": talex, "request_id": Uuid::new_v4(), "purpose": "wearable_derived_import",
                   "format": "wearable_daily_csv", "filename": "Alex Rivera LabNorte 2026-09-14.csv",
                   "bytes": csv.len(), "sha256": hex::encode(Sha256::digest(csv))}),
        )
        .await?
        .ok();
    let id = begun["data"]["transfer_id"].clone();
    tcl.call_tool(
        "append_import_chunk",
        json!({"profile": talex, "transfer_id": id, "request_id": Uuid::new_v4(), "offset": 0,
               "bytes_base64": STANDARD.encode(csv)}),
    )
    .await?
    .ok();
    let withheld = tcl
        .call_tool(
            "submit_import",
            json!({"profile": talex, "transfer_id": id, "request_id": Uuid::new_v4()}),
        )
        .await?;
    assert_eq!(withheld.err()["code"], "vendor_terms", "{}", withheld.raw);
    assert!(!withheld.raw.to_string().contains("oura"), "{}", withheld.raw);
    expect_error("transfer withheld provider", withheld);
    let (tcl, talex) = transfer_client(w).await?;
    for _ in 0..4 {
        staged(&tcl, &talex, PDF, PDF, false).await?;
    }
    let quota = tcl.call_tool("begin_import", declare(&talex, PDF, PDF)).await?;
    assert_eq!(quota.err()["code"], "staging_quota", "{}", quota.raw);
    expect_error("staging quota", quota);
    // a narrow token: tools outside its scopes, and a page that may hold facts it cannot read
    let narrow = minimal_token(
        w,
        vec!["alex", "lucia"],
        scopes(&["read:summary", "read:documents_text", "write:propose"]),
    )
    .await?;
    let ncl = w.connect(&narrow).await?;
    let nalex = w.handle(&narrow, "alex").await?;
    expect_error(
        "v1 scope on every profile",
        ncl.call_tool("get_genome_findings", json!({"profile": nalex})).await?,
    );
    expect_error(
        "v2 scope",
        ncl.call_tool("list_records", json!({"profile": nalex, "kind": "condition"}))
            .await?,
    );
    expect_error(
        "cycle scope",
        with_code(
            "cycle scope",
            "scope_missing",
            ncl.call_tool("get_cycle_history", json!({"profile": nalex})).await?,
        ),
    );
    expect_error(
        "catalogue scope",
        ncl.call_tool("list_documents", json!({"profile": nalex})).await?,
    );
    expect_error(
        "transfer scope",
        ncl.call_tool("begin_import", declare(&nalex, PDF, PDF)).await?,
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
        let mut args = args;
        if args.get("profile").is_some() {
            args["profile"] = json!(w.handle(&capped, "alex").await?);
        }
        if limit == "rate_per_min" {
            ccl.call_tool(tool, args.clone()).await?;
        }
        expect_error(label, ccl.call_tool(tool, args).await?);
    }
    Ok(errors)
}

/// The dates the scan reports in one text, without the text around them.
fn dates_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    leaks(&json!({"text": text}), "2026-10-20", "t", &mut out);
    out.iter()
        .filter_map(|l| l.strip_prefix("date \"")?.split('"').next().map(str::to_string))
        .collect()
}

/// The first block of this random UUID reads as a date in the year 6944 (#552).
const DATE_LIKE_UUID: &str = "69440111-ecbe-4c59-89c4-68d45e3a2782";

#[test]
fn the_date_scan_reads_no_date_in_a_complete_uuid() {
    for text in [
        DATE_LIKE_UUID.to_string(),
        DATE_LIKE_UUID.to_uppercase(),
        format!("https://health.example/review/{DATE_LIKE_UUID}"),
        format!("Items {DATE_LIKE_UUID}, {DATE_LIKE_UUID}."),
    ] {
        assert_eq!(dates_in(&text), Vec::<String>::new(), "{text}");
    }
}

#[test]
fn the_date_scan_still_reports_a_real_date_next_to_a_uuid() {
    for text in [
        "LN-20260914-AL9".to_string(),
        format!("20260914 {DATE_LIKE_UUID}"),
        format!("review/{DATE_LIKE_UUID}?file=lab-20260914.pdf"),
        format!("item-20260914 of {DATE_LIKE_UUID}"),
    ] {
        assert_eq!(dates_in(&text), ["20260914"], "{text}");
    }
    assert_eq!(dates_in(&format!("{DATE_LIKE_UUID} on 2026-09-14")), ["2026-09-14"]);
    // Not a complete, well-formed UUID on its own: cut short, too long, no such version, no such variant, or
    // part of a longer name.
    for text in [
        "69440111-ecbe-4c59-89c4",
        "69440111-ecbe-4c59-89c4-68d45e3a278",
        "69440111-ecbe-4c59-89c4-68d45e3a27820",
        "69440111-ecbe-0c59-89c4-68d45e3a2782",
        "69440111-ecbe-4c59-19c4-68d45e3a2782",
        "LN-69440111-ecbe-4c59-89c4-68d45e3a2782",
        "69440111-ecbe-4c59-89c4-68d45e3a2782-AL9",
    ] {
        assert_eq!(dates_in(text), ["69440111"], "{text}");
    }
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
    assert_eq!(
        payloads
            .iter()
            .filter(|(label, _)| label.starts_with("begin_import "))
            .count(),
        2,
        "scan both the fresh response and the replay"
    );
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
    // the template list itself (its names and descriptions) is scanned with the reads
    let mut payloads = payloads;
    payloads.push(("resources/templates/list".to_string(), templates));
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
    // a catalogue row names its document undated; that handle opens the page as well
    let listed = kind("doc_undated_");
    assert!(!listed.is_empty(), "list_documents showed no document handle");
    for h in docs.iter().chain(&listed) {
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
            json!({"profile": f.alex, "query": "HbA1c", "group_by": "draw"}),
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
                json!({"profile": f.alex, "query": g, "detail": "full"}),
            )
            .await?;
        if !found.sc["data"]["results"].as_array().is_some_and(|r| !r.is_empty()) {
            closed.push(format!("search_observations {g}: {}", found.sc));
        }
        let trend = cl.call_tool("get_trend", json!({"profile": f.alex, "code": g})).await?;
        if !trend.sc["data"]["points"].as_array().is_some_and(|p| !p.is_empty()) {
            closed.push(format!("get_trend {g}: {}", trend.sc));
        }
    }
    assert!(groups.contains(&"ferritin@provider".to_string()), "{groups:?}");
    assert!(closed.is_empty(), "handles that do not open:\n{}", closed.join("\n"));
    Ok(())
}

/// Whether `text` holds `word` as a whole word.
fn has_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|w| w == word)
}

/// Every string in `v`.
fn strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(m) => m.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// A slug may be two letters or a word every answer uses ("may", "day"). Minimal mode names each
/// profile by its handle where it names one, and changes no other word: no uri, list entry or
/// refusal shows the slug, and the shipped words around it stay as they are.
#[tokio::test]
async fn a_two_letter_or_common_word_slug_shows_nowhere_and_changes_no_other_word() -> R {
    let f = fixture().await?;
    let w = &f.w;
    for (slug, short) in [("sam", "yo"), ("lucia", "may"), ("alex", "day")] {
        w.exec(&format!(
            "update profile set slug = '{short}' where id = '{}'",
            w.pid(slug)
        ))
        .await?;
    }
    // a value dated as_of reads "same day as as_of"
    let mut c = w.conn().await?;
    let o = obs(
        "Hemoglobina",
        "14.8",
        Some("g/dL"),
        "hemoglobin",
        Some("718-7"),
        &f.today,
    );
    add_obs(&mut c, w.pid("alex"), o, None).await?;
    drop(c);
    let cl = w.connect(&f.tok).await?;
    // "may" and "day" are words the answers use themselves; "yo" is in none of them
    let shows_slug = |v: &Value| {
        let mut all = Vec::new();
        strings(v, &mut all);
        all.into_iter()
            .filter(|s| has_word(s, "yo"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    let list = cl
        .rpc("resources/list", json!({}))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let entries = list["resources"].as_array().cloned().unwrap_or_default();
    let profiles = entries
        .iter()
        .find(|e| e["uri"] == "ownhealth://profiles")
        .expect("the profiles resource is listed");
    assert_eq!(
        profiles["description"], "Profiles this token may read: slug, relationship, age band, data freshness.",
        "{profiles}"
    );
    let mut named = 0;
    for e in &entries {
        let uri = e["uri"].as_str().unwrap_or_default();
        if let Some(rest) = uri.strip_prefix("ownhealth://profile/") {
            let id = rest.split('/').next().unwrap_or_default();
            assert!(HANDLES.is_match(id) && id.starts_with("profile_"), "{e}");
            assert!(!has_word(e["name"].as_str().unwrap_or_default(), "yo"), "{e}");
            named += 1;
        }
    }
    assert!(named >= 3, "{list}");
    assert!(shows_slug(&list).is_empty(), "{:?}", shows_slug(&list));
    let read: Value = serde_json::from_str(&cl.read_text("ownhealth://profiles").await?)?;
    for p in read["profiles"].as_array().into_iter().flatten() {
        assert!(p["slug"].as_str().is_some_and(|s| s.starts_with("profile_")), "{p}");
    }

    // obs() sets 08:00 UTC. Pin the end of that day even when this runs before 08:00.
    let found = cl
        .call(
            "search_observations",
            json!({"profile": f.alex, "query": "Hemoglobina", "detail": "full", "as_of": f.today}),
        )
        .await?;
    let mut all = Vec::new();
    strings(&found.raw, &mut all);
    assert!(all.contains(&"same day as as_of"), "{}", found.raw);
    assert!(shows_slug(&found.raw).is_empty(), "{:?}", shows_slug(&found.raw));

    // a refusal names the profiles by handle, and names none it was asked about
    let refused = cl.call_tool("get_health_status", json!({"profile": "nobody"})).await?;
    assert_eq!(refused.sc["code"], "profile_not_granted", "{}", refused.raw);
    assert!(
        strs(&refused.sc["allowed"]).iter().all(|a| a.starts_with("profile_")),
        "{}",
        refused.raw
    );
    assert!(shows_slug(&refused.raw).is_empty(), "{}", refused.raw);
    let scope = cl.call_tool("get_genome_findings", json!({"profile": "yo"})).await?;
    assert!(scope.is_error, "{}", scope.raw);
    assert!(shows_slug(&scope.raw).is_empty(), "{}", scope.raw);
    let scope = cl.call_tool("get_genome_findings", json!({"profile": f.sam})).await?;
    assert_eq!(scope.sc["code"], "scope_missing", "{}", scope.raw);
    assert!(shows_slug(&scope.raw).is_empty(), "{}", scope.raw);
    Ok(())
}

/// A slug is a first name: in minimal mode a granted profile's slug opens nothing, and answers as
/// a name no profile has, so guessing first names neither confirms one nor binds it to a handle.
#[tokio::test]
async fn a_first_name_opens_nothing_and_answers_as_a_name_no_profile_has() -> R {
    let f = fixture().await?;
    let cl = f.w.connect(&f.tok).await?;
    for (tool, args) in [
        ("get_health_status", json!({})),
        ("search_observations", json!({"query": "LDL"})),
        ("list_records", json!({"kind": "condition"})),
        ("get_genome_findings", json!({})),
    ] {
        let ask = |name: &str| {
            let mut a = args.clone();
            a["profile"] = json!(name);
            a
        };
        let unknown = cl.call_tool(tool, ask("nobody")).await?;
        assert!(unknown.is_error, "{tool}: {}", unknown.raw);
        // a granted profile with every scope, one with the summary only, and a uuid
        let uuid = f.w.pid("alex").to_string();
        for name in ["alex", "sam", uuid.as_str()] {
            let r = cl.call_tool(tool, ask(name)).await?;
            assert_eq!(r.raw, unknown.raw, "{tool} {name}");
        }
        let opened = cl.call_tool(tool, ask(&f.alex)).await?;
        assert!(!opened.is_error, "{tool} by handle: {}", opened.raw);
        let me = cl.call_tool(tool, ask("me")).await?;
        assert!(!me.is_error, "{tool} as me: {}", me.raw);
    }
    let unknown = cl
        .read_resource("ownhealth://profile/nobody/status")
        .await
        .expect_err("no such profile");
    let granted = cl
        .read_resource("ownhealth://profile/alex/status")
        .await
        .expect_err("a first name opens nothing");
    assert_eq!((granted.code, granted.message), (unknown.code, unknown.message));
    cl.read_resource(&format!("ownhealth://profile/{}/status", f.alex))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

/// Minimal mode lists profiles in handle order: slug order would tell the names' alphabetical order.
#[tokio::test]
async fn minimal_mode_lists_profiles_in_handle_order() -> R {
    let w = world().await?;
    let slugs = ["alex", "lucia", "sam"];
    // a token whose handles do not fall in slug order, so the two orders differ
    let mut picked = None;
    for _ in 0..40 {
        let tok = minimal_token(&w, slugs.to_vec(), all()).await?;
        let mut handles = Vec::new();
        for slug in slugs {
            handles.push(w.handle(&tok, slug).await?);
        }
        if !handles.is_sorted() {
            picked = Some((tok, handles));
            break;
        }
    }
    let (tok, mut handles) = picked.expect("a token whose handles are out of slug order");
    handles.sort();
    let cl = w.connect(&tok).await?;
    let mut listed: Vec<String> = cl
        .list_resources()
        .await?
        .iter()
        .filter_map(|u| u.strip_prefix("ownhealth://profile/"))
        .filter_map(|r| r.split('/').next().map(str::to_owned))
        .collect();
    // each profile's entries sit together
    listed.dedup();
    assert_eq!(listed, handles);
    let read: Value = serde_json::from_str(&cl.read_text("ownhealth://profiles").await?)?;
    let shown: Vec<String> = read["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["slug"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(shown, handles);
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
                json!({"profile": f.alex, "query": code, "detail": "full"}),
            )
            .await?;
        let trend = cl
            .call_tool("get_trend", json!({"profile": f.alex, "code": code}))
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
            json!({"profile": f.alex, "query": "ferritin@provider"}),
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

/// The cycle tools in minimal mode: the log, the periods and the derived cycles still come back,
/// every date relative and every note withheld, and a refusal names its field by path.
#[tokio::test]
async fn the_cycle_history_reads_in_minimal_mode_without_a_name_or_a_date() -> R {
    let f = fixture().await?;
    let cl = f.w.connect(&f.tok).await?;
    let p = json!(f.alex);
    let log_call = cl
        .call("list_cycle_entries", json!({"profile": p, "lifecycle": "all"}))
        .await?;
    let log = log_call.ok();
    let rows = log["data"]["records"].as_array().cloned().unwrap_or_default();
    assert_eq!(rows.len(), 3, "{log}");
    for row in &rows {
        assert!(row["fields"]["note"].is_null(), "a note is withheld: {row}");
        assert!(
            row["fields"]["date"].as_str().is_some_and(|d| d.contains("before")),
            "the day reads relative to as_of: {row}"
        );
    }
    let history_call = cl
        .call(
            "get_cycle_history",
            json!({"profile": p, "from": "2026-08-01", "to": "2026-10-31"}),
        )
        .await?;
    let history = history_call.ok();
    assert_eq!(
        history["data"]["periods"].as_array().map(Vec::len),
        Some(2),
        "{history}"
    );
    assert!(
        history["data"]["coverage"]["logged"].as_i64().is_some_and(|n| n > 0),
        "{history}"
    );
    let refused = cl
        .call_tool(
            "propose_change",
            json!({"profile": p, "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "add",
                   "reason": "Synthetic", "fields": {"date": "2026-10-01", "pain": 11}}),
        )
        .await?;
    let e = refused.err();
    assert_eq!(e["code"], "bad_input", "{e}");
    assert_eq!(e["field"], "fields.pain", "{e}");
    let mut found = Vec::new();
    // scan the whole answers, so the envelope's own clock (as_of, generated_at) reads as such
    for (label, raw) in [
        ("log", &log_call.raw),
        ("history", &history_call.raw),
        ("refused", &refused.raw),
    ] {
        leaks(raw, &f.today, label, &mut found);
    }
    assert!(found.is_empty(), "minimal mode leaks:\n{}", found.join("\n"));
    Ok(())
}

/// Each cycle answer, in minimal and in full mode, is valid against the data schema its tool lists,
/// so a strict client accepts it: the history's cycle totals and a note minimal mode redacted to null.
#[tokio::test]
async fn the_cycle_answers_match_their_listed_output_schemas() -> R {
    use ownhealth_mcp::tools::cycle::{HISTORY_SPEC, LIST_SPEC};
    let f = fixture().await?;
    let full =
        f.w.token(Tok {
            identity_mode: "full",
            profiles: vec!["alex"],
            ..Tok::default()
        })
        .await?;
    let minimal = f.w.handle(&f.tok, "alex").await?;
    for (tok, p) in [(f.tok.as_str(), minimal.as_str()), (full.as_str(), "alex")] {
        let cl = f.w.connect(tok).await?;
        for (spec, args) in [
            (&LIST_SPEC, json!({"profile": p, "lifecycle": "all"})),
            (
                &HISTORY_SPEC,
                json!({"profile": p, "from": "2026-08-01", "to": "2026-10-01"}),
            ),
        ] {
            let data = cl.call(spec.name, args).await?.ok()["data"].clone();
            let schema = spec.as_mcp()["outputSchema"]["properties"]["data"].clone();
            let validator = jsonschema::validator_for(&schema)?;
            let errors: Vec<String> = validator.iter_errors(&data).map(|e| e.to_string()).collect();
            assert!(errors.is_empty(), "{} ({tok}): {errors:?}\n{data}", spec.name);
        }
    }
    Ok(())
}

/// A minimal reader without the cycle gate (read:sensitive) is refused every cycle tool with the
/// scope it lacks, opens no cycle source, and finds none on another surface.
#[tokio::test]
async fn a_minimal_reader_without_the_cycle_gate_sees_no_cycle_source() -> R {
    let f = fixture().await?;
    let tok = minimal_token(&f.w, vec!["alex"], without(&["read:sensitive"])).await?;
    let cl = f.w.connect(&tok).await?;
    let p = f.w.handle(&tok, "alex").await?;
    for (tool, args) in [
        ("list_cycle_entries", json!({"profile": p})),
        ("get_cycle_history", json!({"profile": p})),
    ] {
        let r = cl.call_tool(tool, args).await?;
        let e = r.err();
        assert_eq!(e["code"], "scope_missing", "{tool}: {e}");
        assert_eq!(e["missing"], json!(["read:sensitive"]), "{tool}: {e}");
    }
    let proposed = cl
        .call_tool(
            "propose_change",
            json!({"profile": p, "request_id": Uuid::new_v4(), "record_kind": "cycle_entry", "op": "add",
                   "reason": "Synthetic", "fields": {"date": "2026-10-01", "flow": "light"}}),
        )
        .await?;
    assert!(proposed.is_error, "{}", proposed.raw);
    let mut refusals = vec![proposed.raw.clone()];
    for src in &f.cycle_srcs {
        let r = cl.call_tool("get_source", json!({"src_id": src})).await?;
        assert!(r.is_error, "{src}: {}", r.raw);
        refusals.push(r.raw);
    }
    // the other surfaces name no cycle source
    let mut seen = Vec::new();
    for (tool, args) in [
        ("get_timeline", json!({"profile": p})),
        (
            "list_records",
            json!({"profile": p, "kind": "condition", "lifecycle": "all"}),
        ),
        ("list_notes", json!({"profile": p, "lifecycle": "all"})),
    ] {
        // a refusal names nothing, so each surface must answer before its silence counts
        let r = cl.call_tool(tool, args).await?;
        assert!(!r.is_error, "{tool}: {}", r.raw);
        seen.push(r.raw);
    }
    for raw in &seen {
        let text = raw.to_string();
        for src in &f.cycle_srcs {
            assert!(!text.contains(src.as_str()), "a cycle source shows: {text}");
        }
    }
    let mut found = Vec::new();
    for raw in seen.iter().chain(&refusals) {
        leaks(raw, &f.today, "gate", &mut found);
    }
    assert!(found.is_empty(), "minimal mode leaks:\n{}", found.join("\n"));
    Ok(())
}
