//! The wording gate (CI step "Wording lint"): information, never advice. Every text we write for a
//! person (status, dashboard, drug check, and every es/en string under `data/`) has 0 imperative
//! phrases outside attributed quotes. A new text source adds one line to `SOURCES`; a new data file
//! or directory is read with no code change. The controls below prove the gate can go red.

#[path = "../../ownhealth-rules/tests/common/mod.rs"]
mod common;

use std::future::Future;
use std::pin::Pin;

use anyhow::Context;
use common::{Seeded, as_of, seeded};
use ownhealth_core::access::all_scopes;
// Every registry language: a language added there is linted by every source below.
use ownhealth_core::langs::LANGS;
use ownhealth_genome::clinvar::{self, Before, EventText};
use ownhealth_rules::cited;
use ownhealth_rules::wording::{SKIP_KEYS, imperative_phrases, lint};
use ownhealth_rules::{build_state, check_drug, dashboard, load_pack, render};
use serde_json::{Value, json};

type R = anyhow::Result<()>;
type Out<'a> = Pin<Box<dyn Future<Output = anyhow::Result<Vec<Value>>> + 'a>>;
type Source = for<'a> fn(&'a Seeded) -> Out<'a>;

const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../data");
const SLUGS: [&str; 4] = ["alex", "sam", "lucia", "carmen"];

/// Every user-facing output we compute. One line per source.
const SOURCES: &[(&str, Source)] = &[
    ("fhir_recheck", |_| {
        Box::pin(async {
            let mut words = dict_words("i2_recheck_")?;
            words.push(json!(ownhealth_ingest_structured::fhir::RECHECK_UNAVAILABLE));
            Ok(words)
        })
    }),
    ("status", |s| Box::pin(status(s))),
    ("clinical_archive", |_| Box::pin(async { archive_words() })),
    ("fitbit_takeout", |_| Box::pin(async { fitbit_takeout_words() })),
    ("dashboard", |s| Box::pin(dashboards(s))),
    ("check_drug", |s| Box::pin(drug_checks(s))),
    ("summary", |s| Box::pin(summaries(s))),
    ("summary_stale", |_| Box::pin(async { dict_words("sum_stale") })),
    ("timeline", |_| {
        Box::pin(async {
            let mut words = dict_words("tl_end_unknown")?;
            words.push(ownhealth_api::routes::timeline::phrases());
            Ok(words)
        })
    }),
    ("wearables_left_out", |_| {
        Box::pin(async { Ok(vec![ownhealth_ingest_structured::wearables::phrases()]) })
    }),
    ("wearables_partial_day", |_| {
        Box::pin(async {
            Ok(vec![json!([
                ownhealth_ingest_structured::partial_days::PARTIAL_DAY_SENTENCE
            ])])
        })
    }),
    ("silent_feeds", |_| {
        Box::pin(async {
            let mut words = dict_words("pf_")?;
            words.push(ownhealth_core::feeds::phrases());
            Ok(words)
        })
    }),
    ("queue_health", |_| {
        Box::pin(async { Ok(vec![ownhealth_core::queue_health::phrases()]) })
    }),
    ("clinvar_alerts", |_| Box::pin(clinvar_alerts())),
    ("due", |s| Box::pin(due(s))),
    ("calculators", |s| Box::pin(calculators(s))),
    ("couple_carrier", |_| Box::pin(couple_carrier())),
    ("next_draw", |s| Box::pin(next_draws(s))),
    ("family_patterns", |_| Box::pin(family_patterns())),
    ("family_hints", |_| Box::pin(family_hints())),
    ("gaps", |s| Box::pin(gaps(s))),
    ("gap_letters", |_| Box::pin(gap_letters())),
    ("ips", |s| Box::pin(ips_narratives(s))),
    ("calendar_feed", |_| {
        Box::pin(async { Ok(vec![ownhealth_api::routes::ics::phrases()]) })
    }),
    ("ice", |_| {
        Box::pin(async { Ok(vec![ownhealth_api::routes::ice::phrases()]) })
    }),
    ("shl", |_| {
        Box::pin(async { Ok(vec![ownhealth_api::routes::shl::phrases()]) })
    }),
    ("imaging_viewer", |_| {
        Box::pin(async { Ok(vec![ownhealth_api::routes::imaging_proxy::phrases()]) })
    }),
    ("family_promotion_refusals", |_| {
        Box::pin(async {
            use ownhealth_api::routes::family_history::PROMOTION_SEPARATE_DETACH_MESSAGE;
            use ownhealth_core::family::ancestors::PROMOTION_IMPORTED_MESSAGE;
            let mut separate_detach = dict_words("err_family_promotion_separate_detach")?;
            let imported = dict_words("err_family_promotion_imported")?;
            assert_eq!(separate_detach.len(), LANGS.len());
            assert_eq!(imported.len(), LANGS.len());
            assert_eq!(separate_detach[0], PROMOTION_SEPARATE_DETACH_MESSAGE);
            assert_eq!(imported[0], PROMOTION_IMPORTED_MESSAGE);
            separate_detach.extend(imported);
            Ok(separate_detach)
        })
    }),
    ("gedcom_refusals", |_| {
        Box::pin(async { Ok(vec![ownhealth_core::gedcom::phrases()]) })
    }),
    ("shc", |_| {
        Box::pin(async { Ok(vec![ownhealth_ingest_structured::shc::phrases()]) })
    }),
    ("bluebutton_poller", |_| {
        Box::pin(async { Ok(vec![ownhealth_ingest_structured::bluebutton::phrases()]) })
    }),
    ("shl_receive", |_| {
        Box::pin(async { Ok(vec![ownhealth_ingest_structured::shl_receive::phrases()]) })
    }),
    ("pdf_dates", |_| {
        Box::pin(async {
            use ownhealth_ingest_pdf::classify::{DATE_PROBLEMS, SHORT_YEAR_NO_DATE, date_problem_text};
            let mut words: Vec<Value> = DATE_PROBLEMS.iter().map(|c| json!(date_problem_text(c))).collect();
            words.push(json!(date_problem_text("")));
            words.push(json!(SHORT_YEAR_NO_DATE));
            words.push(json!(ownhealth_ingest_pdf::date_order::NO_PRINTED_DATES));
            words.push(json!(ownhealth_core::review::DATE_ORDER_UNANSWERED_MESSAGE));
            words.push(json!(ownhealth_core::review::COLLECTION_DATE_MISSING_MESSAGE));
            words.extend(dict_words("err_collection_date_")?);
            words.push(json!(ownhealth_ingest_pdf::AMENDED_ANOTHER_DAY));
            words.push(json!(ownhealth_ingest_pdf::AMENDED_CHOOSE_ORDER));
            words.extend(dict_words("err_date_order_")?);
            words.push(json!(ownhealth_core::review::RESULT_MAY_BE_SAVED_MESSAGE));
            Ok(words)
        })
    }),
    ("session_report", |_| Box::pin(async { session_report_words() })),
    ("reviewed_document_transfer", |_| {
        Box::pin(async { dict_words("i2_transfer_") })
    }),
    ("derived_wearables", |_| Box::pin(async { dict_words("wd_") })),
    ("cgm_outside_range", |_| Box::pin(async { dict_words("h1_cgm_out_") })),
    ("wearables_setup", |_| Box::pin(async { dict_words("ow_setup_") })),
    ("apple_health_birth_date", |_| Box::pin(async { dict_words("i2_bd_") })),
    ("storage_full", |_| {
        Box::pin(async {
            use ownhealth_core::storage::{Full, GAVE_UP, NOTHING_CHANGED, RUNS_AGAIN, Volume};
            let mut words = dict_words("err_storage_")?;
            words.extend([json!(NOTHING_CHANGED), json!(RUNS_AGAIN), json!(GAVE_UP)]);
            for volume in [Volume::Temporary, Volume::Documents, Volume::Database, Volume::Server] {
                words.push(json!(Full::unmeasured(volume).to_string()));
            }
            Ok(words)
        })
    }),
    ("search_suggestions", |_| Box::pin(async { dict_words("sg_") })),
    ("trend_text", |_| Box::pin(async { dict_words("tt_") })),
    ("review_select_all_scope", |_| {
        Box::pin(async { dict_words("i2_sa_more") })
    }),
    ("cited_answer", |_| Box::pin(async { dict_words("cc_") })),
    ("profile_identity", |_| Box::pin(async { dict_words("pid_") })),
    ("project_support", |_| {
        Box::pin(async { dict_words("st_project_support") })
    }),
    ("care_plans", |_| {
        Box::pin(async {
            let mut words = dict_words("cp_")?;
            words.push(ownhealth_api::routes::care_plans::phrases());
            Ok(words)
        })
    }),
    ("visit_questions", |_| {
        Box::pin(async {
            let mut words = dict_words("vq_")?;
            words.push(ownhealth_api::routes::visit_questions::phrases());
            words.push(ownhealth_ops::visit_questions_pdf::phrases());
            Ok(words)
        })
    }),
    ("health_log", |_| {
        Box::pin(async {
            let mut words = dict_words("hl_")?;
            words.push(json!({"link_read_only": ownhealth_api::routes::health_log::LINK_READ_ONLY}));
            Ok(words)
        })
    }),
    ("review_source_conflicts", |_| {
        Box::pin(async {
            Ok(vec![json!([
                ownhealth_core::review_locks::SOURCE_CHANGED,
                ownhealth_mcp::tools::propose::PROPOSAL_SOURCE_MISMATCH
            ])])
        })
    }),
    ("mcp_v2_review", |_| {
        Box::pin(async {
            let mut words = dict_words("i2_mc_")?;
            let tool = &ownhealth_mcp::tools::change::SPEC;
            words.push(json!({"title": tool.title, "description": tool.description}));
            Ok(words)
        })
    }),
    ("cycle", |_| {
        Box::pin(async {
            let mut words = dict_words("cy_")?;
            // The refusals Cycle sends back as errors (`err_cycle_*`) are cycle wording too.
            words.extend(dict_words("err_cycle_")?);
            // So are the period form's refusals the server writes itself (a 401-day period, a
            // precision its date does not fit): the form shows them as they come.
            for (start, end, start_precision, end_precision) in [
                ("2026-01-01", Some("2027-02-05"), None, None),
                ("2026-01-02", None, Some("month"), None),
                ("2026-01-02", None, Some("year"), None),
                ("2026-01-01", None, None, Some("day")),
                ("2026-01-01", Some("2026-01-30"), None, Some("month")),
                ("2026-01-01", Some("2026-12-30"), None, Some("year")),
                ("2026-01-05", Some("2026-01-01"), None, None),
            ] {
                let input: ownhealth_core::cycle_history::CycleIntervalIn = serde_json::from_value(json!({
                    "profile_id": uuid::Uuid::nil(), "start_on": start, "end_on": end,
                    "start_precision": start_precision, "end_precision": end_precision,
                }))?;
                let refusal = ownhealth_core::cycle_history::validate_interval(&input)
                    .err()
                    .ok_or_else(|| anyhow::anyhow!("{start}..{end:?} is a valid period"))?;
                words.push(json!(refusal.to_string()));
            }
            for tool in [
                &ownhealth_mcp::tools::cycle::LIST_SPEC,
                &ownhealth_mcp::tools::cycle::HISTORY_SPEC,
            ] {
                words.push(json!({"title": tool.title, "description": tool.description}));
            }
            Ok(words)
        })
    }),
    ("notes_and_directives", |_| {
        Box::pin(async {
            let mut words = dict_words("notes_")?;
            words.extend(dict_words("dr_")?);
            use ownhealth_mcp::tools::notes::{DIRECTIVES_SPEC, GET_SPEC, LIST_SPEC};
            for tool in [&LIST_SPEC, &GET_SPEC, &DIRECTIVES_SPEC] {
                words.push(json!({"title": tool.title, "description": tool.description}));
            }
            // What the REST API answers when a note change is refused.
            words.push(ownhealth_core::notes::phrases());
            Ok(words)
        })
    }),
    ("mcp_v2_profiles", |_| {
        Box::pin(async {
            let tool = &ownhealth_mcp::tools::profiles::SPEC;
            Ok(vec![json!({"title": tool.title, "description": tool.description})])
        })
    }),
    ("mcp_v2_records", |_| {
        Box::pin(async {
            let tool = &ownhealth_mcp::tools::records::SPEC;
            Ok(vec![json!({"title": tool.title, "description": tool.description})])
        })
    }),
    ("smart_poller", |_| {
        Box::pin(async { Ok(vec![ownhealth_ingest_structured::smart::phrases()]) })
    }),
    ("manual_entry_results", |_| {
        Box::pin(async { manual_entry_results_words() })
    }),
    ("shared_family_review", |_| {
        Box::pin(async {
            let mut words = dict_words("i2_fs_")?;
            words.extend(dict_words("i2_kind_family_")?);
            words.push(ownhealth_core::family::intake::phrases());
            Ok(words)
        })
    }),
];

/// The UI string files the gate reads: dict.ts (en, es), one file per other registry language, and the
/// files of single cards (en, es).
const UI_TABLES: &[&str] = &[
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../ui/src/lib/i18n/dict.ts")),
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../ui/src/lib/i18n/de.ts")),
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../ui/src/lib/i18n/fr.ts")),
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../ui/src/lib/i18n/ca.ts")),
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../ui/src/lib/i18n/it.ts")),
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../ui/src/lib/i18n/pt.ts")),
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../ui/src/lib/i18n/cited.ts"
    )),
];

fn fitbit_takeout_words() -> anyhow::Result<Vec<Value>> {
    UI_TABLES
        .iter()
        .flat_map(|t| t.lines())
        .filter_map(|line| {
            let (key, value) = line.trim_start().split_once(':')?;
            (["i2_ik_fitbit_takeout", "fu_k_fitbit_takeout"].contains(&key)
                || key.starts_with("err_fitbit_takeout_")
                || key.starts_with("i2_fitbit_"))
            .then(|| serde_json::from_str(value.trim().trim_end_matches(',')).map_err(anyhow::Error::from))
        })
        .collect()
}

fn manual_entry_results_words() -> anyhow::Result<Vec<Value>> {
    const KEYS: [&str; 14] = [
        "me_f_cmp",
        "me_cmp_eq",
        "me_val_hint",
        "me_f_range",
        "me_ref_num",
        "me_ref_text_mode",
        "me_f_ref_low",
        "me_f_ref_high",
        "me_f_ref_text",
        "me_ref_text_ph",
        "err_obs_value",
        "err_ref_order",
        "err_ref_text",
        "err_future_date",
    ];
    let mut words = Vec::new();
    for line in UI_TABLES.iter().flat_map(|t| t.lines()) {
        let Some((key, value)) = line.trim_start().split_once(':') else {
            continue;
        };
        if KEYS.contains(&key.trim()) {
            words.push(serde_json::from_str(value.trim().trim_end_matches(','))?);
        }
    }
    anyhow::ensure!(
        words.len() >= KEYS.len() * LANGS.len(),
        "manual_entry_results wording keys missing: got {}, expected at least {}",
        words.len(),
        KEYS.len() * LANGS.len()
    );
    // The server's own refusals reach the person too, when the UI has no key for them.
    let messages = manual_entry_server_messages();
    anyhow::ensure!(
        messages.len() >= 12 && messages.iter().any(|m| m.starts_with("Comparator does not match")),
        "manual.rs messages not collected: {messages:?}"
    );
    let http_messages = manual_entry_http_messages()?;
    anyhow::ensure!(
        http_messages.len() >= 16 && http_messages.iter().any(|m| m.starts_with("The comparator")),
        "manual_in messages not collected: {http_messages:?}"
    );
    words.push(json!({ "en": messages }));
    words.push(json!({ "en": http_messages }));
    Ok(words)
}

/// Every sentence `manual.rs` can send back to a person: its string literals outside the tests that
/// start with a capital letter and end with a full stop. Read from the source, so a new message is
/// linted with no change here.
fn manual_entry_server_messages() -> Vec<String> {
    const SRC: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ownhealth-ingest-structured/src/manual.rs"
    ));
    rust_message_sentences(SRC.split("#[cfg(test)]").next().unwrap_or(SRC))
}

fn manual_entry_http_messages() -> anyhow::Result<Vec<String>> {
    const SRC: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ownhealth-api/src/routes/records.rs"
    ));
    let (_, rest) = SRC.split_once("\nfn manual_in(").context("manual_in starts")?;
    let (code, _) = rest
        .split_once("\nasync fn manual_observation(")
        .context("manual_in ends")?;
    Ok(rust_message_sentences(code))
}

/// This is a source scan for simple sentence literals, not a Rust lexer. Escaped quotes, raw
/// strings containing quotes, and unpaired quotes in comments can hide text from this scan.
/// Keep messages in ordinary literals without inner double quotes, or extend the scanner.
/// A sentence without a final full stop is skipped, so such a message is not linted.
fn rust_message_sentences(code: &str) -> Vec<String> {
    let mut out: Vec<String> = code
        .split('"')
        .skip(1)
        .step_by(2)
        .filter(|s| s.starts_with(|c: char| c.is_ascii_uppercase()) && s.ends_with('.') && s.contains(' '))
        .map(str::to_string)
        .collect();
    out.sort();
    out.dedup();
    out
}

fn archive_words() -> anyhow::Result<Vec<Value>> {
    use ownhealth_api::routes::review::ARCHIVE_REVIEW_REQUIRED;
    use ownhealth_core::documents::{
        ARCHIVE_EXISTING_PDF, ARCHIVE_EXISTING_SIDECAR, ARCHIVE_FILE_UNAVAILABLE, ARCHIVE_INVALID_SIDECAR,
        ARCHIVE_REMOVED_FHIR, ARCHIVE_SIDECAR_TOO_LARGE, ARCHIVE_UNSUPPORTED_FILE,
    };
    let mut words = dict_words("arc_")?;
    // The archive route and the core archive module, whose sidecar refusals the upload route forwards.
    for code in [
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../ownhealth-api/src/routes/archive.rs"
        )),
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../ownhealth-core/src/archive.rs")),
    ] {
        words.extend(rust_message_sentences(code).into_iter().map(Value::String));
    }
    words.extend(
        [
            ARCHIVE_REVIEW_REQUIRED,
            ARCHIVE_EXISTING_PDF,
            ARCHIVE_EXISTING_SIDECAR,
            ARCHIVE_SIDECAR_TOO_LARGE,
            ARCHIVE_INVALID_SIDECAR,
            ARCHIVE_UNSUPPORTED_FILE,
            ARCHIVE_FILE_UNAVAILABLE,
            ARCHIVE_REMOVED_FHIR,
        ]
        .into_iter()
        .map(|message| json!(message)),
    );
    Ok(words)
}

fn session_report_words() -> anyhow::Result<Vec<Value>> {
    let mut words = dict_words("i2_sr_")?;
    words.push(ownhealth_api::routes::session_report::phrases());
    Ok(words)
}

fn dict_words(prefix: &str) -> anyhow::Result<Vec<Value>> {
    let mut words = Vec::new();
    for line in UI_TABLES
        .iter()
        .flat_map(|t| t.lines())
        .filter(|line| line.trim_start().starts_with(prefix))
    {
        let (_, text) = line
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("Bad UI string: {line}"))?;
        words.push(serde_json::from_str(text.trim().trim_end_matches(','))?);
    }
    anyhow::ensure!(!words.is_empty(), "UI strings starting with {prefix} are missing");
    Ok(words)
}

async fn status(s: &Seeded) -> anyhow::Result<Vec<Value>> {
    let mut tx = s.pool().begin().await?;
    let mut out = Vec::new();
    for slug in SLUGS {
        let body = build_state(&mut tx, s.pid(slug), as_of(), None).await?;
        for lang in LANGS {
            for mode in ["full", "pseudonymous", "minimal"] {
                out.push(render(&body, lang, "as_reported", mode, None)?);
            }
        }
    }
    Ok(out)
}

async fn dashboards(s: &Seeded) -> anyhow::Result<Vec<Value>> {
    let mut tx = s.pool().begin().await?;
    let mut out = Vec::new();
    for slug in SLUGS {
        for lang in LANGS {
            out.push(dashboard(&mut tx, s.pid(slug), as_of(), lang, &all_scopes()).await?);
        }
    }
    Ok(out)
}

async fn drug_checks(s: &Seeded) -> anyhow::Result<Vec<Value>> {
    let mut tx = s.pool().begin().await?;
    let mut drugs: Vec<String> = load_pack()?.drugs.keys().cloned().collect();
    drugs.sort();
    let mut out = Vec::new();
    for slug in ["alex", "sam"] {
        for drug in &drugs {
            for lang in LANGS {
                out.push(check_drug(&mut tx, s.pid(slug), drug, &all_scopes(), lang, Some(as_of())).await?);
            }
        }
    }
    Ok(out)
}

/// Every ClinVar alert and review sentence: each class change, star count, gate and chip flag.
async fn clinvar_alerts() -> anyhow::Result<Vec<Value>> {
    const CLASSES: [&str; 5] = ["plp", "vus", "conflicting", "blb", "other"];
    let befores: Vec<Option<Before>> = std::iter::once(None)
        .chain(
            CLASSES
                .iter()
                .flat_map(|&class| [None, Some(0), Some(1), Some(3)].map(|stars| Some(Before { class, stars }))),
        )
        .collect();
    let mut out = Vec::new();
    for lang in LANGS {
        for (withheld, unconfirmed) in [(false, false), (false, true), (true, false), (true, true)] {
            out.push(json!({"summary": clinvar::review_summary(withheld, unconfirmed, lang)}));
            for gene in [None, Some("BRCA2")] {
                for old in &befores {
                    for new_class in CLASSES {
                        for new_stars in [0, 1, 2] {
                            for not_in_previous_release in [false, true] {
                                let t = EventText {
                                    gene,
                                    old: old.as_ref(),
                                    new_class,
                                    new_stars,
                                    withheld,
                                    unconfirmed,
                                    not_in_previous_release,
                                };
                                out.push(json!({"summary": clinvar::summary(&t, lang)}));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

/// The Due screen (ownhealth.prevention/v1 rendered) of each person in both languages.
async fn due(s: &Seeded) -> anyhow::Result<Vec<Value>> {
    let mut tx = s.pool().begin().await?;
    let pack = load_pack()?;
    let mut out = Vec::new();
    for slug in SLUGS {
        let doc = ownhealth_rules::prevention::build_document(&mut tx, s.pid(slug), as_of()).await?;
        for lang in LANGS {
            out.push(ownhealth_rules::prevention::render(&doc, &pack, lang, &all_scopes())?);
        }
    }
    Ok(out)
}

/// The document gaps (ownhealth.gaps/v1 rendered) of each person in both languages, plus one gap of
/// each rule as the Gaps card and the Due list word it (the seed has holes but no visit).
async fn gaps(s: &Seeded) -> anyhow::Result<Vec<Value>> {
    use ownhealth_rules::gaps::{build_document, due_text, render};
    let mut tx = s.pool().begin().await?;
    let mut out = Vec::new();
    let each = json!({"schema": "ownhealth.gaps/v1", "items": [
        {"key": "visit:2025-11-10:00000000", "rule": "visit_without_report", "date": "2025-11-10",
         "provider": "Hospital Norte", "src": ["src_example"]},
        {"key": "hole:2016-05-10:2021-11-09", "rule": "records_hole", "from": "2016-05-10", "to": "2021-11-09",
         "days": 2009, "src": ["src_example"]},
        {"key": "claim:2025-11-10", "rule": "claim_without_report", "date": "2025-11-10",
         "provider": "Hospital Norte", "src": []},
    ]});
    for lang in LANGS {
        out.push(render(&each, lang, &all_scopes())?);
        for it in each["items"].as_array().into_iter().flatten() {
            out.push(json!(due_text(it, lang)?));
        }
    }
    for slug in SLUGS {
        let doc = build_document(&mut tx, s.pid(slug), as_of()).await?;
        for lang in LANGS {
            out.push(render(&doc, lang, &all_scopes())?);
        }
    }
    Ok(out)
}

/// Every access-request letter (`ownhealth_ops::letter_pdf`) in both languages, the person's own and
/// a legal representative's, read back from the PDF's text layer.
async fn gap_letters() -> anyhow::Result<Vec<Value>> {
    use ownhealth_ops::letter_pdf::{LetterIn, render};
    let g = ownhealth_rules::gaps::load()?;
    let mut out = Vec::new();
    for l in &g.letters {
        for lang in LANGS {
            for on_behalf in [false, true] {
                let input = LetterIn {
                    lang,
                    name: "Alex Rivera",
                    provider: "Hospital Norte",
                    date: "2025-11-10",
                    on_behalf,
                };
                let lines = ownhealth_ingest_pdf::textcheck::assert_text_layer(&render(g, l, &input), |_| Ok(()));
                out.push(json!({"letter": l.id, "lang": lang, "lines": lines}));
            }
        }
    }
    Ok(out)
}

/// The calculators (ownhealth.calculators/v1 rendered) of each person in both languages.
async fn calculators(s: &Seeded) -> anyhow::Result<Vec<Value>> {
    let mut tx = s.pool().begin().await?;
    let mut out = Vec::new();
    for slug in SLUGS {
        let doc = ownhealth_rules::calc::document(&mut tx, s.pid(slug), as_of()).await?;
        for lang in LANGS {
            out.push(ownhealth_rules::calc::render(&doc, lang)?);
        }
    }
    Ok(out)
}

#[tokio::test]
async fn every_output_source_is_information_not_advice() -> R {
    let s = seeded().await?;
    let mut hits = Vec::new();
    for (name, source) in SOURCES {
        let outputs = source(&s).await?;
        assert!(!outputs.is_empty(), "{name} produced nothing to lint");
        for out in &outputs {
            hits.extend(
                lint(out, &SKIP_KEYS)
                    .into_iter()
                    .map(|(p, h)| format!("{name} {p}: {h}")),
            );
        }
    }
    assert_eq!(hits, Vec::<String>::new());
    Ok(())
}

/// The 0 above is not a lint that cannot see: the drug check's CPIC quotes, once stripped of their
/// attribution, are imperatives and fail.
#[tokio::test]
async fn the_gate_goes_red_on_an_unattributed_quote() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let mut out = check_drug(&mut tx, s.pid("sam"), "codeine", &all_scopes(), "en", Some(as_of())).await?;
    assert_eq!(lint(&out, &SKIP_KEYS), Vec::new());
    for g in out["guidance"].as_array_mut().into_iter().flatten() {
        if let Some(m) = g.as_object_mut() {
            for k in ["source", "url", "cite"] {
                m.shift_remove(k);
            }
        }
    }
    assert_ne!(lint(&out, &SKIP_KEYS), Vec::new());
    Ok(())
}

#[test]
fn spanish_infinitive_instructions_are_imperatives() {
    for s in [
        "Evitar codeína.",
        "Suspender la estatina.",
        "Tomar con comida.",
        "Dejar de fumar.",
        "No tomar alcohol.",
        "Reducir la sal.",
        "Aumentar la dosis.",
        "Dosis: evitar el alcohol.",
    ] {
        assert!(!imperative_phrases(s).is_empty(), "{s}");
    }
    for ok in ["La dosis se tomó con comida.", "Valor reducido respecto al anterior."] {
        assert_eq!(imperative_phrases(ok), Vec::<String>::new(), "{ok}");
    }
}

#[test]
fn a_quote_is_exempt_only_with_its_attribution() {
    let quote = "Avoid codeine.";
    assert_ne!(lint(&json!({"quote": quote}), &SKIP_KEYS), Vec::new());
    assert_ne!(lint(&json!({"quote": quote, "source": " "}), &SKIP_KEYS), Vec::new());
    assert_ne!(lint(&json!({"quote": quote, "url": null}), &SKIP_KEYS), Vec::new());
    for attribution in ["cite", "url", "source"] {
        let v = json!({"quote": quote, attribution: "https://cpicpgx.org/guidelines/"});
        assert_eq!(lint(&v, &SKIP_KEYS), Vec::new(), "{attribution}");
    }
}

/// The fixed notices shown beside genome and record text are user-facing too.
#[test]
fn the_fixed_notices_are_information_not_advice() {
    for notice in [ownhealth_genome::NOTICE, ownhealth_core::text::NOTICE] {
        assert_eq!(imperative_phrases(notice), Vec::<String>::new(), "{notice}");
    }
}

/// Every es/en string in every YAML or JSON file under `data/`, so a new data file or directory is
/// linted the day it lands.
#[test]
fn every_es_en_string_under_data_is_information_not_advice() -> R {
    let (mut files, mut texts, mut hits) = (0, 0, Vec::new());
    let mut dirs = vec![std::path::PathBuf::from(DATA)];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
            if !["yaml", "yml", "json"].contains(&ext) {
                continue;
            }
            files += 1;
            for (at, text) in cited::localized(&cited::read_doc(&path)?) {
                texts += 1;
                hits.extend(
                    imperative_phrases(&text)
                        .into_iter()
                        .map(|h| format!("{} {at}: {h}", path.display())),
                );
            }
        }
    }
    assert_eq!(hits, Vec::<String>::new());
    // A sanity floor with headroom (20 files and 302 texts today): it proves the walk read data/,
    // and a later slice that trims or merges data files does not turn the gate red.
    assert!(files >= 10 && texts >= 150, "{files} files, {texts} texts");
    Ok(())
}

fn cited_file(body: &str) -> anyhow::Result<(tempfile::TempDir, std::path::PathBuf)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.yaml");
    std::fs::write(&path, body)?;
    Ok((dir, path))
}

const GOOD: &str = r#"
version: "example 0.1.0"
rows:
  - id: example.one
    cite: https://www.ncbi.nlm.nih.gov/books/NBK000000/
templates:
  example.one: {en: "Last measured {when}.", es: "Última medida {when}.", de: "Zuletzt gemessen {when}.",
    fr: "Dernière mesure {when}.", ca: "Última mesura {when}.", it: "Ultima misura {when}.", pt: "Última medição {when}."}
"#;

#[test]
fn a_cited_file_loads_with_its_version_hash_and_rows() -> R {
    let (_dir, path) = cited_file(GOOD)?;
    let f = cited::load(&path)?;
    assert_eq!(f.version, "example 0.1.0");
    assert_eq!(f.sha256.len(), 64);
    assert_eq!(f.rows.len(), 1);
    assert_eq!(f.doc["templates"]["example.one"]["es"], "Última medida {when}.");
    Ok(())
}

#[test]
fn the_cited_loader_refuses_a_row_or_template_that_breaks_the_rules() -> R {
    let cite = "https://www.ncbi.nlm.nih.gov/books/NBK000000/";
    for (what, body, reason) in [
        (
            "http cite",
            GOOD.replace("https://www", "http://www"),
            "no https `cite`",
        ),
        (
            "no cite",
            GOOD.replace(&format!("    cite: {cite}\n"), ""),
            "no https `cite`",
        ),
        ("bare https", GOOD.replace(cite, "https://"), "no https `cite`"),
        (
            "missing es template",
            GOOD.replace(r#", es: "Última medida {when}.""#, ""),
            "no `es` text",
        ),
        (
            "empty en template",
            GOOD.replace(r#"en: "Last measured {when}.""#, r#"en: """#),
            "no `en` text",
        ),
        (
            "imperative template",
            GOOD.replace("Última medida {when}.", "Evitar codeína."),
            "reads as advice",
        ),
        (
            "no version",
            GOOD.replace(r#"version: "example 0.1.0""#, ""),
            "no `version`",
        ),
        (
            "rows not a list",
            GOOD.replace(&format!("  - id: example.one\n    cite: {cite}"), "  id: example.one"),
            "not a list",
        ),
    ] {
        assert_ne!(body, GOOD, "{what}: the mutation did not apply");
        let (_dir, path) = cited_file(&body)?;
        match cited::load(&path) {
            Ok(_) => panic!("{what} loaded"),
            Err(e) => assert!(e.to_string().contains(reason), "{what}: {e}"),
        }
    }
    Ok(())
}

/// The couple carrier view in both languages, with every kind of row: people built to hit each one (a
/// shared gene confirmed and not, X-linked, each partner state and a withheld sensitive gene).
async fn couple_carrier() -> anyhow::Result<Vec<Value>> {
    use ownhealth_genome::Gate;
    use ownhealth_genome::couple::{Carried, Other, Person, join, text};
    let carried = |inheritance: &str, confirmed: bool, sensitive: bool| Carried {
        inheritance: inheritance.into(),
        confirmed,
        sensitive,
        zygosity: Some("het".into()),
        assays: ["wgs".to_string()].into(),
        src: vec!["src_example".into()],
        ..Carried::default()
    };
    let person = |name: &str, genes: Vec<(&str, Carried)>, coverage: Vec<(&str, Vec<(&str, &str)>)>| Person {
        name: name.into(),
        carried: genes.into_iter().map(|(g, c)| (g.to_string(), c)).collect(),
        other: Default::default(),
        unread: Default::default(),
        not_called: Default::default(),
        unreadable: false,
        coverage: coverage
            .into_iter()
            .map(|(a, g)| {
                (
                    a.to_string(),
                    g.into_iter().map(|(g, s)| (g.to_string(), s.to_string())).collect(),
                )
            })
            .collect(),
    };
    let alex = person(
        "Alex",
        vec![
            ("GJB2", carried("AR", true, false)),
            ("HBB", carried("AR", true, false)),
            ("CFTR", carried("AR", true, false)),
            ("PAH", carried("AR", true, false)),
            ("SMN1", carried("AR", true, false)),
            ("GALT", carried("AR", true, false)),
            ("ATP7B", carried("AR", true, false)),
            ("MUTYH", carried("AR", true, false)),
            ("DMD", carried("XL", true, false)),
            ("OTC", carried("XL", true, false)),
            ("BRCA2", carried("AR", true, true)),
        ],
        vec![],
    );
    let mut sam = person(
        "Sam",
        vec![
            ("GJB2", carried("AR", true, false)),
            ("HBB", carried("AR", false, false)),
            (
                "ATP7B",
                Carried {
                    zygosity: Some("hom".into()),
                    ..carried("AR", true, false)
                },
            ),
            ("DMD", carried("XL", false, false)),
        ],
        vec![
            ("chip", vec![("CFTR", "partial")]),
            ("vcf_only", vec![("PAH", "assessed"), ("SMN1", "partial")]),
        ],
    );
    sam.other.insert("GALT".into(), Other::default());
    // A whole genome with rows for two genes only, and a person with no genome at all.
    let rosa = person(
        "Rosa",
        vec![],
        vec![("wgs", vec![("PAH", "assessed"), ("SMN1", "partial")])],
    );
    let carmen = person("Carmen", vec![], vec![]);
    // A whole genome whose stored file holds a structural finding in PAH that an older reader skipped.
    let mut ines = person("Ines", vec![], vec![("wgs", vec![("PAH", "assessed")])]);
    ines.unread.insert("PAH".into(), false);
    // A whole genome whose stored file is lost: nothing it holds beyond its read findings is known.
    let mut lena = person(
        "Lena",
        vec![("GJB2", carried("AR", true, false))],
        vec![("wgs", vec![("PAH", "assessed")])],
    );
    lena.unreadable = true;
    let mut out = Vec::new();
    // Every row and side template is reached, so a new one cannot slip past the lint.
    let mut used = std::collections::BTreeSet::new();
    for lang in LANGS {
        for open in [true, false] {
            let gate = Gate::new(open, false);
            for partner in [&sam, &rosa, &carmen, &ines, &lena] {
                let joined = join(&alex, partner, &gate, &gate, lang)?;
                if !joined.import_again.is_empty() {
                    let note = if partner.unreadable {
                        "import_again_unreadable"
                    } else {
                        "import_again"
                    };
                    used.insert(note.to_string());
                }
                out.push(json!(joined.rows));
                out.push(json!(joined.import_again));
            }
        }
    }
    let unreadable_labels: Vec<String> = LANGS.iter().map(|l| text("side.unreadable", l, &[])).collect();
    let uncertain_texts: Vec<String> = LANGS
        .iter()
        .map(|l| text("row.ar_both_uncertain", l, &[("gene", "GJB2")]))
        .collect();
    for r in out.iter().filter_map(Value::as_array).flatten() {
        used.insert(format!("row.{}", r["kind"].as_str().unwrap_or_default()));
        if r["text"]
            .as_str()
            .is_some_and(|t| uncertain_texts.iter().any(|u| u == t))
        {
            used.insert("row.ar_both_uncertain".into());
        }
        for side in [&r["a"], &r["b"]] {
            if let Some(state) = side["state"].as_str() {
                let partial = side["coverage"] == "partial" && state == "not_detected";
                used.insert(format!("side.{state}{}", if partial { "_partial" } else { "" }));
                if side["confirmed"] == false {
                    used.insert("side.carrier_unconfirmed".into());
                }
                if side["hint"] == "import_again" {
                    let lost = side["label"]
                        .as_str()
                        .is_some_and(|l| unreadable_labels.iter().any(|u| u == l));
                    used.insert(if lost { "side.unreadable" } else { "side.not_read" }.into());
                }
            }
        }
    }
    let missing: Vec<String> = ownhealth_genome::couple::template_keys()
        .into_iter()
        .filter(|k| k != "counsel" && !used.contains(k))
        .collect();
    assert!(missing.is_empty(), "couple templates no row reaches: {missing:?}");
    Ok(out)
}

/// The printed doctor summary's model, every profile, specialty and language (its PDF text layer is
/// linted in `summary_pdf.rs`).
async fn summaries(s: &Seeded) -> anyhow::Result<Vec<Value>> {
    use ownhealth_rules::summary::{Options, SPECIALTIES, build};
    let mut tx = s.pool().begin().await?;
    let mut out = Vec::new();
    for slug in SLUGS {
        for specialty in SPECIALTIES {
            for lang in LANGS {
                let o = Options {
                    lang: lang.into(),
                    specialty: specialty.into(),
                    sensitive_open: false,
                    as_of: as_of(),
                };
                out.push(build(&mut tx, s.pid(slug), &all_scopes(), &o).await?);
            }
        }
    }
    Ok(out)
}

/// The ClinVar alert wording is a cited data file too; the genome crate reads it at build time,
/// below ownhealth-rules, so this is where it passes the cited loader's checks.
#[test]
fn the_clinvar_alert_file_passes_the_cited_loader() -> R {
    let f = cited::load(&std::path::PathBuf::from(DATA).join("genome/clinvar_alerts.json"))?;
    assert!(f.version.starts_with("clinvar_alerts "), "{}", f.version);
    assert!(f.doc["cite"].as_str().is_some_and(|c| c.starts_with("https://")));
    Ok(())
}

/// The next-draw planner rendered for each person in both languages, with the person's line (its PDF
/// text layer is linted in `next_draw_pdf.rs`).
async fn next_draws(s: &Seeded) -> anyhow::Result<Vec<Value>> {
    use ownhealth_rules::next_draw;
    let mut tx = s.pool().begin().await?;
    let pack = load_pack()?;
    let mut out = Vec::new();
    for slug in SLUGS {
        let plan = next_draw::build(&mut tx, s.pid(slug), as_of()).await?;
        let profile = ownhealth_core::access::get_profile(&mut tx, s.pid(slug)).await?;
        for lang in LANGS {
            let mut model = next_draw::render(&plan, &pack, lang)?;
            if let Some(p) = &profile {
                model["person"] = next_draw::person(p, as_of(), lang, true)?;
            }
            out.push(model);
        }
    }
    Ok(out)
}

/// The family patterns card with every rule present and one that cannot be checked.
async fn family_patterns() -> anyhow::Result<Vec<Value>> {
    use ownhealth_core::family::FamilyCondition;
    use ownhealth_rules::family::{Relative, document, render};
    let rel = |n: u128, code: &str, kind: &str, onset: Option<i32>| Relative {
        id: uuid::Uuid::from_u128(n),
        relationship: code.into(),
        sex: None,
        conditions: vec![FamilyCondition {
            kind: kind.into(),
            text: None,
            code_system: None,
            code: None,
            onset_age: onset,
            onset_approx: false,
            ..FamilyCondition::default()
        }],
        src: Some(format!("src_{n}")),
    };
    let every = [
        rel(1, "FTH", "mi", Some(50)),
        rel(2, "PUNCLE", "mi", Some(60)),
        rel(3, "MTH", "cancer_colon", Some(50)),
        rel(4, "MAUNT", "cancer_ovary", Some(45)),
        rel(5, "SIS", "hereditary_variant", None),
    ];
    let undated = [rel(1, "FTH", "mi", None)];
    let mut words = dict_words("fam_pat_kind:")?;
    anyhow::ensure!(words.len() == LANGS.len(), "family patterns note missing a translation");
    words.extend([
        render(&document("alex", as_of(), &every)?)?,
        render(&document("alex", as_of(), &undated)?)?,
    ]);
    Ok(words)
}

/// Every cross-profile hint in both languages: each rule, a named gene and a withheld one.
async fn family_hints() -> anyhow::Result<Vec<Value>> {
    use ownhealth_rules::family::{HintSource, HintViewer, document, hint_items, load_hints, render, with_hints};
    use std::collections::{BTreeMap, BTreeSet};
    let source = |rel: &str, sensitive: bool| HintSource {
        rel: rel.into(),
        categories: vec!["labs".into(), "cascade".into()],
        minor: false,
        labs: BTreeSet::from(["lab.ldl_fh".to_string()]),
        findings: BTreeMap::from([("genome.cascade".to_string(), vec![("BRCA2".to_string(), sensitive)])]),
    };
    let viewer = HintViewer {
        labs: true,
        genome: true,
        sensitive: false,
        target_minor: false,
        guardian: false,
    };
    let rules = load_hints()?;
    let cat = ownhealth_core::family::catalog()?;
    let hints = hint_items(rules, cat, &viewer, &[source("MTH", false), source("FTH", true)]);
    assert_eq!(hints.len(), 4, "{hints:?}");
    assert!(hints.iter().any(|h| h["withheld"] == true), "{hints:?}");
    Ok(vec![render(&with_hints(document("alex", as_of(), &[])?, hints)?)?])
}

/// The IPS export's own words: the Composition title and every section's title and narrative, for
/// every profile in es and en (the rows' FHIR is the record as received, not text we write).
async fn ips_narratives(s: &Seeded) -> anyhow::Result<Vec<Value>> {
    let mut tx = s.pool().begin().await?;
    let mut out = Vec::new();
    for slug in SLUGS {
        for lang in LANGS {
            let b = ownhealth_ops::ips::build(&mut tx, s.pid(slug), &all_scopes(), lang, as_of())
                .await?
                .bundle;
            let comp = &b["entry"][0]["resource"];
            let sections: Vec<Value> = comp["section"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|x| json!({"title": x["title"], "narrative": x["text"]["div"]}))
                .collect();
            out.push(json!({"title": comp["title"], "sections": sections}));
        }
    }
    Ok(out)
}
