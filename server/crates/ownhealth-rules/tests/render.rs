//! Rendering happens after hashing (0.1.1 tests/state/test_render.py, test_render_units.py):
//! language, units, identity mode and scopes change the text, never the state_hash.

mod common;

use std::collections::BTreeSet;

use common::{as_of, seeded};
use ownhealth_core::access::{all_scopes, scope_set};
use ownhealth_core::text::is_untrusted;
use ownhealth_rules::pack::{build_pack, shipped_files};
use ownhealth_rules::rendering::{convert, render_with};
use ownhealth_rules::{build_state, groups_of, render, render_shown, state_hash};
use rust_decimal::Decimal;
use serde_json::{Value, json};

type R = anyhow::Result<()>;

#[tokio::test]
async fn same_hash_for_every_language_unit_and_identity_setting() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    let view = common::view(&mut tx, s.pid("alex"), &body, &all_scopes()).await?;
    let mut hashes = BTreeSet::new();
    let mut versions = BTreeSet::new();
    for lang in ["en", "es"] {
        for units in ["as_reported", "si", "conventional"] {
            for mode in ["full", "pseudonymous", "minimal"] {
                let out = render(&view, lang, units, mode)?;
                hashes.insert(out["state_hash"].to_string());
                versions.insert(out["rules_version"].to_string());
            }
        }
    }
    assert_eq!(hashes, BTreeSet::from([body["state_hash"].to_string()]));
    assert_eq!(versions, BTreeSet::from([json!("ownhealth-rules 0.2.0").to_string()]));
    let text = |lang| -> anyhow::Result<Value> {
        Ok(render(&view, lang, "as_reported", "pseudonymous")?["data"]["flags"][0]["text"].clone())
    };
    assert_eq!(text("en")?, "Lp(a) 142 nmol/L (H, lab range < 75) on 2025-09-08.");
    assert_eq!(text("es")?, "Lp(a) 142 nmol/L (H, rango lab. < 75) el 2025-09-08.");
    // rendering did not touch the body
    assert_eq!(body["state_hash"].as_str(), Some(state_hash(&body)?.as_str()));
    Ok(())
}

#[tokio::test]
async fn rendered_flags_follow_mcp_5_1() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    let view = common::view(&mut tx, s.pid("alex"), &body, &all_scopes()).await?;
    let out = render(&view, "en", "as_reported", "pseudonymous")?;
    let f = &out["data"]["flags"];
    assert_eq!(
        (
            &f[0]["rank"],
            &f[0]["kind"],
            &f[0]["code"],
            &f[0]["flag"],
            &f[0]["range"],
            &f[0]["src"]
        ),
        (
            &json!(1),
            &json!("out_of_range"),
            &json!("LOINC:43583-4"),
            &json!("H"),
            &json!("< 75"),
            &json!("src_a07")
        )
    );
    assert_eq!(
        (&f[1]["code"], &f[1]["flag"], &f[1]["src"]),
        (&json!("LOINC:62292-8"), &json!("L"), &json!("src_a12"))
    );
    assert_eq!(
        (&f[2]["kind"], &f[2]["drug"], &f[2]["gene"], &f[2]["src"]),
        (
            &json!("gene_drug"),
            &json!("Atorvastatin"),
            &json!("SLCO1B1"),
            &json!(["src_g31", "src_m02"])
        )
    );
    let t3 = f[2]["text"].as_str().unwrap_or_default();
    assert!(!t3.contains("Discuss with your prescriber") && t3.contains("To discuss with your prescriber"));
    assert_eq!(out["data"]["stale"][0]["window_months"], 12);
    assert_eq!(
        out["data"]["never_measured"][0],
        json!({"name": "Hepatitis C antibody", "rule": "infect.hcv.once_adult",
               "text": "Hepatitis C antibody: no result on record (rule infect.hcv.once_adult)."})
    );
    assert_eq!(out["notice"], "Information from your records, not a diagnosis.");
    assert_eq!(out["limitations"][0], "Flags use each lab's own printed range.");
    Ok(())
}

#[tokio::test]
async fn free_text_goes_out_wrapped() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    let view = common::view(&mut tx, s.pid("alex"), &body, &all_scopes()).await?;
    let out = render(&view, "en", "as_reported", "pseudonymous")?;
    let note = &out["data"]["notes"][0]["text"];
    assert!(is_untrusted(note) && note["origin"] == "person_note");
    assert_eq!(note["text"], "Recheck vitamin D in winter.");
    Ok(())
}

#[tokio::test]
async fn minimal_identity_mode_drops_free_text_and_makes_dates_relative() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    let view = common::view(&mut tx, s.pid("alex"), &body, &all_scopes()).await?;
    let out = render(&view, "en", "as_reported", "minimal")?;
    assert_eq!(out["data"]["notes"], json!([]));
    assert_eq!(out["data"]["flags"][0]["date"], "425 days ago");
    assert_eq!(
        out["data"]["flags"][0]["text"],
        "Lp(a) 142 nmol/L (H, lab range < 75) 425 days ago."
    );
    assert_eq!(out["identity_mode"], "minimal");
    Ok(())
}

#[tokio::test]
async fn scopes_leave_sections_out_and_name_them() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    let summary = scope_set(["read:summary"]);
    let summary_only = render(
        &common::view(&mut tx, s.pid("alex"), &body, &summary).await?,
        "en",
        "as_reported",
        "pseudonymous",
    )?;
    assert_eq!(
        (&summary_only["data"]["flags"], &summary_only["data"]["medications"]),
        (&json!([]), &json!([]))
    );
    assert_eq!(
        summary_only["withheld"]["by_scope"],
        json!(["genome", "labs", "records", "wearables"])
    );
    let mut scopes = all_scopes();
    scopes.remove("read:genome");
    let no_genome = render(
        &common::view(&mut tx, s.pid("alex"), &body, &scopes).await?,
        "en",
        "as_reported",
        "pseudonymous",
    )?;
    let flags = no_genome["data"]["flags"].as_array().cloned().unwrap_or_default();
    assert!(!flags.iter().any(|f| f["kind"] == "gene_drug"));
    assert_eq!(no_genome["withheld"]["by_scope"], json!(["genome"]));
    assert!(
        flags.len() == 4
            && no_genome["data"]["medications"]
                .as_array()
                .is_some_and(|m| !m.is_empty())
    );
    let full = render(
        &common::view(&mut tx, s.pid("alex"), &body, &all_scopes()).await?,
        "en",
        "as_reported",
        "pseudonymous",
    )?;
    assert_eq!(full["withheld"]["by_scope"], json!([]));
    assert_eq!(full["data"]["flags"].as_array().map(Vec::len), Some(5));
    assert!(summary_only["state_hash"] == no_genome["state_hash"] && no_genome["state_hash"] == full["state_hash"]);
    Ok(())
}

#[tokio::test]
async fn a_pack_defined_lab_reason_renders() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let mut body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    let mut files = shipped_files()?;
    if let Some(t) = files
        .get_mut("templates.yaml")
        .and_then(|d| d.get_mut("templates"))
        .and_then(Value::as_object_mut)
    {
        t.insert(
            "LAB_CRITICAL_HIGH".into(),
            json!({"en": "{name} {value} {unit} (critical, lab range {ref}) {when}.",
                   "es": "{name} {value} {unit} (crítico, rango del laboratorio {ref}) {when}.",
                   "de": "{name} {value} {unit} (kritisch, Laborbereich {ref}) {when}.",
                   "fr": "{name} {value} {unit} (critique, plage du laboratoire {ref}) {when}.",
                   "ca": "{name} {value} {unit} (crític, interval del laboratori {ref}) {when}.",
                   "it": "{name} {value} {unit} (critico, intervallo del laboratorio {ref}) {when}.",
                   "pt": "{name} {value} {unit} (crítico, intervalo do laboratório {ref}) {when}."}),
        );
    }
    let pack = build_pack(&files, true)?;
    let first = body["flags"]
        .as_array()
        .and_then(|f| f.iter().position(|f| f["rule"] == "range.lab"))
        .unwrap_or(0);
    body["flags"][first]["reason"] = json!("LAB_CRITICAL_HIGH");
    let view = common::view(&mut tx, s.pid("alex"), &body, &all_scopes()).await?;
    let out = render_with(&pack, &view, "en", "as_reported", "pseudonymous")?;
    let flag = &out["data"]["flags"][0];
    assert!(
        flag["kind"] == "out_of_range"
            && flag["text"]
                .as_str()
                .is_some_and(|t| t.contains("(critical, lab range < 75)"))
    );
    Ok(())
}

/// get_health_status honours the token's unit preference: si and conventional, both ways.
#[test]
fn si_and_conventional_targets() {
    let close = |v: &Value, want: &str| {
        let got = v["value"]
            .as_str()
            .and_then(|s| s.parse::<Decimal>().ok())
            .unwrap_or_default();
        (got - want.parse::<Decimal>().unwrap_or_default()).abs() < Decimal::new(1, 2)
    };
    let si = convert(Some("glucose"), Some("92"), Some("mg/dL"), "si").unwrap_or_default();
    assert!(si["unit"] == "mmol/L" && close(&si, "5.106"), "{si}");
    let conv = convert(Some("glucose"), Some("5.3"), Some("mmol/L"), "conventional").unwrap_or_default();
    assert!(conv["unit"] == "mg/dL" && close(&conv, "95.48"), "{conv}");
    assert_eq!(convert(Some("glucose"), Some("5.3"), Some("mmol/L"), "si"), None); // already in the preferred unit
    assert_eq!(
        convert(Some("glucose"), Some("5.3"), Some("mmol/L"), "as_reported"),
        None
    );
}

/// A pending or corrected result of an unmapped group (`name@labnorte`) names the lab of its report.
/// It shows as the caller's reader may see the group (`groups_of`, the rule every read of a group
/// uses): to a reader of lab reports, whatever scopes trim the sections. Rendered without that view,
/// it hides the lab.
#[tokio::test]
async fn a_pending_or_corrected_group_names_its_lab_only_to_a_lab_reader() -> R {
    let s = seeded().await?;
    let pid = s.pid("alex");
    put(
        s.pool(),
        pid,
        &[
            Row {
                provisional: true,
                ..row("laboratory", "indice_q@labnorte", "2025-09-01", "5")
            },
            Row {
                retracted_on: Some("2026-11-01"),
                ..row("laboratory", "indice_q@labnorte", "2025-08-01", "6")
            },
        ],
    )
    .await?;
    let mut tx = s.pool().begin().await?;
    let body = build_state(&mut tx, pid, as_of(), None).await?;
    let lab_reader = scope_set(["read:summary", "read:labs"]);
    let summary_reader = scope_set(["read:summary"]);
    let view = common::view(&mut tx, pid, &body, &lab_reader).await?;
    let blind = render(&view, "en", "as_reported", "full")?;
    let shown = json!([blind["data"]["pending"], blind["data"]["corrections"]]).to_string();
    assert!(!shown.contains("labnorte"), "{shown}");
    assert!(shown.contains("indice_q@provider"), "{shown}");

    let groups = groups_of(&mut tx, &lab_reader, &view).await?;
    let labs = render_shown(&view, "en", "as_reported", "full", &groups)?;
    let shown = json!([labs["data"]["pending"], labs["data"]["corrections"]]).to_string();
    assert_eq!(shown.matches("indice_q@labnorte").count(), 2, "{shown}");

    let view = common::view(&mut tx, pid, &body, &summary_reader).await?;
    let groups = groups_of(&mut tx, &summary_reader, &view).await?;
    let hidden = render_shown(&view, "en", "as_reported", "full", &groups)?;
    assert_eq!(hidden["data"]["pending"], json!([]));
    assert_eq!(hidden["data"]["corrections"], json!([]));
    Ok(())
}

/// A labs reader's flags come from its own rows: an exam row it may not read is neither cited nor
/// counted. Minor and genome counts need read:genome.
#[tokio::test]
async fn a_readers_flags_cite_only_its_rows_and_minor_counts_need_genome() -> R {
    let s = seeded().await?;
    let pid = s.pid("alex");
    let mut tx = s.pool().begin().await?;
    let mut body = build_state(&mut tx, pid, as_of(), None).await?;
    let mut first = body["flags"][0].clone();
    let input = ownhealth_core::observations::ObservationIn::from_json(json!({
        "profile_id": pid, "category": "exam", "printed_name": "Exam", "printed_value": "1",
        "alias_group": "exam", "derivation_version": "test", "effective_at": "2026-10-25T12:00:00Z"
    }))?;
    let row = ownhealth_core::observations::commit_observation(
        &mut tx,
        &input,
        &ownhealth_core::provenance::SrcRef::New(ownhealth_core::provenance::SrcIn::new("manual")),
        ownhealth_core::observations::CommitOptions::new("person"),
    )
    .await?;
    first["src"] = json!([first["src"], row.src_id]);
    body["flags"] = json!([first, body["flags"][1]]);
    body["stale"][0]["src"] = json!(row.src_id);
    // No sensitive observations in this evaluation, so the entire count is genomic.
    body["withheld"] = json!({"sensitive": 2, "minor_rule": 3});
    let labs = scope_set(["read:summary", "read:labs"]);
    let view = common::view(&mut tx, pid, &body, &labs).await?;
    let shown = render(&view, "en", "as_reported", "full")?;
    assert_eq!(shown["withheld"]["minor_rule"], 0);
    assert_eq!(shown["withheld"]["sensitive"], 0);
    assert!(!shown["limitations"].to_string().contains("sensitive categories"));
    assert!(!shown.to_string().contains(&row.src_id));
    let flags = shown["data"]["flags"].as_array().cloned().unwrap_or_default();
    assert_eq!(flags.len(), 4, "{flags:?}");
    assert!(flags.iter().all(|f| f["kind"] != "gene_drug"), "{flags:?}");
    assert_eq!(flags[0]["rank"], 1);
    let view = common::view(&mut tx, pid, &body, &all_scopes()).await?;
    let full = render(&view, "en", "as_reported", "full")?;
    assert_eq!(full["withheld"]["minor_rule"], 3);
    assert_eq!(full["withheld"]["sensitive"], 2);
    assert!(
        full["limitations"]
            .to_string()
            .contains("2 facts in sensitive categories")
    );
    assert_eq!(full["data"]["flags"][0]["src"][1], row.src_id);
    assert_eq!(full["data"]["stale"][0]["src"], row.src_id);
    Ok(())
}

/// One synthetic observation for the control-database tests below.
struct Row {
    category: &'static str,
    group: &'static str,
    day: &'static str,
    value: &'static str,
    flag: Option<&'static str>,
    provisional: bool,
    /// Retracted, with `superseded_at` set to noon of this day.
    retracted_on: Option<&'static str>,
}

const fn row(category: &'static str, group: &'static str, day: &'static str, value: &'static str) -> Row {
    Row {
        category,
        group,
        day,
        value,
        flag: None,
        provisional: false,
        retracted_on: None,
    }
}

/// Rows a labs reader may read: a provisional lab result older than every hidden pending row, and a
/// lab correction older than every hidden correction.
const LAB_ROWS: [Row; 2] = [
    Row {
        provisional: true,
        ..row("laboratory", "glucose", "2026-09-01", "101")
    },
    Row {
        retracted_on: Some("2026-09-02"),
        ..row("laboratory", "ldl_c", "2026-08-01", "150")
    },
];

/// Rows a labs reader may not read. Each one changes what the shared body says about a lab group:
/// a newer normal exam Lp(a), a recent survey TSH, an activity row in the never-measured HCV group.
/// Three provisional activity rows and three withdrawn survey answers are newer than the lab rows.
const HIDDEN_ROWS: [Row; 9] = [
    Row {
        flag: Some("N"),
        ..row("exam", "lpa", "2026-11-01", "20")
    },
    row("survey", "tsh", "2026-10-30", "2.0"),
    row("activity", "hcv_ab", "2026-10-30", "0"),
    Row {
        provisional: true,
        ..row("activity", "pending_activity", "2026-10-01", "4321")
    },
    Row {
        provisional: true,
        ..row("activity", "pending_activity", "2026-10-02", "4322")
    },
    Row {
        provisional: true,
        ..row("activity", "pending_activity", "2026-10-03", "4323")
    },
    Row {
        retracted_on: Some("2026-10-01"),
        ..row("survey", "survey_answer", "2026-07-01", "7951")
    },
    Row {
        retracted_on: Some("2026-10-02"),
        ..row("survey", "survey_answer", "2026-07-02", "7952")
    },
    Row {
        retracted_on: Some("2026-10-03"),
        ..row("survey", "survey_answer", "2026-07-03", "7953")
    },
];

/// Commit `rows` for `pid`, in order, and return their src ids.
async fn put(pool: &sqlx::PgPool, pid: uuid::Uuid, rows: &[Row]) -> anyhow::Result<Vec<String>> {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let mut c = pool.acquire().await?;
    let mut srcs = Vec::new();
    for r in rows {
        let mut input = json!({
            "profile_id": pid, "category": r.category, "printed_name": r.group, "printed_value": r.value,
            "printed_unit": "mg/dL", "unit_ucum": "mg/dL", "value_num": r.value, "alias_group": r.group,
            "derivation_version": "test", "effective_at": format!("{}T09:00:00Z", r.day)
        });
        if let Some(flag) = r.flag {
            input["interpretation"] = json!(flag);
        }
        let mut source = SrcIn::new("manual");
        source.profile_id = Some(pid);
        source.actor_kind = "system".into();
        let mut options = CommitOptions::new("person");
        if r.provisional {
            options.status = "provisional";
        }
        let stored =
            commit_observation(&mut c, &ObservationIn::from_json(input)?, &SrcRef::New(source), options).await?;
        if let Some(on) = r.retracted_on {
            // retract_observation stamps the clock time, after as_of(); the lifecycle guard lets
            // superseded_at change only together with the status, so retract in one statement
            sqlx::query(
                "update observation set status = 'retracted', status_reason = 'synthetic correction', \
                 superseded_at = $2::date + time '12:00' where id = $1",
            )
            .bind(stored.id)
            .bind(on)
            .execute(&mut *c)
            .await?;
        }
        srcs.push(stored.src_id);
    }
    Ok(srcs)
}

/// The alex status as `scopes` read it on a seeded database holding `rows` besides the lab rows, with
/// the lab rows' src ids (random per database) and the shared hash taken out.
async fn status_with(rows: &[Row], scopes: &ownhealth_core::access::Scopes) -> anyhow::Result<Value> {
    let s = seeded().await?;
    let pid = s.pid("alex");
    let labs = put(s.pool(), pid, &LAB_ROWS).await?;
    put(s.pool(), pid, rows).await?;
    let mut tx = s.pool().begin().await?;
    let body = build_state(&mut tx, pid, as_of(), None).await?;
    let view = common::view(&mut tx, pid, &body, scopes).await?;
    let mut out = render(&view, "en", "as_reported", "full")?;
    out["state_hash"] = Value::Null;
    let mut text = out.to_string();
    for (i, src) in labs.iter().enumerate() {
        text = text.replace(src.as_str(), &format!("src_lab_{i}"));
    }
    Ok(serde_json::from_str(&text)?)
}

/// Finding core-data-02's test: a labs reader's status equals the status of a database without the
/// exam, survey and activity rows. The shared body evaluates the newest point of each group across
/// every category, so without the reader's own evaluation a newer exam hides a lab range flag, a
/// recent survey answer hides a stale lab and an activity row hides a never-measured group.
#[tokio::test]
async fn a_labs_reader_sees_what_a_database_without_the_hidden_rows_shows() -> R {
    let labs = scope_set(["read:summary", "read:labs"]);
    let shown = status_with(&HIDDEN_ROWS, &labs).await?;
    let control = status_with(&[], &labs).await?;
    assert_eq!(shown, control);

    // the lab sections of a fully authorized reader of the control database, ranks aside (a gene-drug
    // flag takes a rank there)
    let full = status_with(&[], &all_scopes()).await?;
    let lab_flags = |out: &Value| -> Vec<Value> {
        let mut flags = out["data"]["flags"].as_array().cloned().unwrap_or_default();
        flags.retain(|f| f["kind"] != "gene_drug");
        for f in &mut flags {
            f["rank"] = Value::Null;
        }
        flags
    };
    assert_eq!(lab_flags(&shown), lab_flags(&full));
    for key in ["stale", "never_measured", "pending", "corrections"] {
        assert_eq!(shown["data"][key], full["data"][key], "{key}");
    }
    assert_eq!(
        shown["data"]["data_freshness"]["labs"],
        full["data"]["data_freshness"]["labs"]
    );
    // the control shows each of the three: the lab Lp(a) flag, TSH stale, HCV never measured
    let text = shown.to_string();
    assert!(text.contains("Lp(a) 142"), "{text}");
    let has = |key: &str, field: &str, want: &str| {
        shown["data"][key]
            .as_array()
            .into_iter()
            .flatten()
            .any(|item| item[field] == want)
    };
    assert!(
        has("stale", "src", "src_a05") && has("never_measured", "rule", "infect.hcv.once_adult"),
        "{text}"
    );
    Ok(())
}

/// Finding core-data-02: `pending` and `corrections` keep three rows. Hidden rows must not take those
/// places, or a labs reader loses its own row and learns that newer hidden rows exist.
#[tokio::test]
async fn hidden_rows_do_not_push_a_readers_pending_or_corrected_rows_out() -> R {
    let out = status_with(&HIDDEN_ROWS[3..], &scope_set(["read:summary", "read:labs"])).await?;
    let srcs = |key: &str| -> Vec<Value> {
        out["data"][key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| item["src"].clone())
            .collect()
    };
    assert_eq!(srcs("pending"), vec![json!("src_lab_0")], "{out}");
    assert_eq!(srcs("corrections"), vec![json!("src_lab_1")], "{out}");
    Ok(())
}

/// Finding core-data-36: `withheld.by_scope` names every domain the reader lacks, whatever the
/// profile holds, so the first lab or genome import does not show up as a new name there.
#[tokio::test]
async fn withheld_scopes_do_not_depend_on_what_the_profile_holds() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    for (scopes, want) in [
        (
            scope_set(["read:summary"]),
            json!(["genome", "labs", "records", "wearables"]),
        ),
        (
            scope_set(["read:summary", "read:labs"]),
            json!(["genome", "records", "wearables"]),
        ),
        (all_scopes(), json!([])),
    ] {
        // alex has labs, a genome and medications; lucia has no flag, gap or medication
        for slug in ["alex", "lucia"] {
            let body = build_state(&mut tx, s.pid(slug), as_of(), None).await?;
            let view = common::view(&mut tx, s.pid(slug), &body, &scopes).await?;
            let out = render(&view, "en", "as_reported", "full")?;
            assert_eq!(out["withheld"]["by_scope"], want, "{slug}: {scopes:?}");
        }
    }
    Ok(())
}

/// The status of `slug` as `scopes` read it, on a seeded database that holds the profile's medicines
/// (an iron supplement and azathioprine) when `records` and its genome findings (a TPMT
/// intermediate metaboliser and an LPA risk marker) when `genome`. The medicines' src ids (random
/// per database) and the shared hash are taken out.
async fn gap_status(
    slug: &str,
    records: bool,
    genome: bool,
    scopes: &ownhealth_core::access::Scopes,
) -> anyhow::Result<Value> {
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
    let s = seeded().await?;
    let pid = s.pid(slug);
    if genome {
        s.set_findings(
            slug,
            vec![
                json!({"category": "pgx", "gene": "TPMT", "diplotype": "*1/*3A", "phenotype": "Intermediate Metabolizer",
                       "evidence": "E1", "confidence": "high", "call_state": "alt", "src": "src_g71"}),
                json!({"category": "risk_marker", "gene": "LPA", "rsid": "rs10455872", "evidence": "E2",
                       "confidence": "medium", "call_state": "alt", "src": "src_g72"}),
            ],
        );
    }
    let mut srcs = Vec::new();
    if records {
        let mut c = s.pool().acquire().await?;
        for (kind, name) in [
            ("supplement", "Ferrous sulfate 325 mg"),
            ("medication", "Azathioprine 50 mg"),
        ] {
            let rec = RecordIn::from_json(
                "medication",
                json!({"profile_id": pid, "kind": kind, "name": name, "started": "2026-09-01"}),
            )?;
            let mut source = SrcIn::new("manual");
            source.profile_id = Some(pid);
            let stored = add_record(&mut c, &rec, &SrcRef::New(source), RecordOptions::new("person")).await?;
            srcs.push(stored.src_id);
        }
    }
    let mut tx = s.pool().begin().await?;
    let body = build_state(&mut tx, pid, as_of(), None).await?;
    let view = common::view(&mut tx, pid, &body, scopes).await?;
    let mut out = render(&view, "en", "as_reported", "full")?;
    out["state_hash"] = Value::Null;
    let mut text = out.to_string();
    for (i, src) in srcs.iter().enumerate() {
        text = text.replace(src.as_str(), &format!("src_med_{i}"));
    }
    Ok(serde_json::from_str(&text)?)
}

/// Re-review finding 1 (2026-12-13): a never-measured or stale gap is shown only to a reader that
/// sees every fact its rule reads. `iron.ferritin.on_iron` reads the medicines (Carmen has no
/// ferritin result), `genelab.lpa.lpa` the genome (Lucia is a minor, so no adult screening rule
/// claims the Lp(a) gap first) and `genelab.thiopurine.blood_count` both. Each reader's status
/// equals its status on a database without the facts it may not read, on the reader's own
/// evaluation and on the body a reader of every observation category and the genome reads as is.
#[tokio::test]
async fn a_gap_needs_every_fact_its_rule_reads() -> R {
    // the control: a reader of everything sees the three gaps
    let mut rules = BTreeSet::new();
    for slug in ["carmen", "lucia"] {
        let full = gap_status(slug, true, true, &all_scopes()).await?;
        for key in ["never_measured", "stale"] {
            for gap in full["data"][key].as_array().into_iter().flatten() {
                rules.insert(gap["rule"].as_str().unwrap_or_default().to_string());
            }
        }
    }
    for rule in [
        "iron.ferritin.on_iron",
        "genelab.lpa.lpa",
        "genelab.thiopurine.blood_count",
    ] {
        assert!(rules.contains(rule), "{rule}: {rules:?}");
    }
    for scopes in [
        ["read:summary", "read:labs"].as_slice(),
        &["read:summary", "read:labs", "read:records"],
        &["read:summary", "read:labs", "read:genome"],
        &[
            "read:summary",
            "read:labs",
            "read:vitals",
            "read:wearables",
            "read:records",
        ],
        &[
            "read:summary",
            "read:labs",
            "read:vitals",
            "read:wearables",
            "read:genome",
        ],
    ] {
        let set = scope_set(scopes.iter().copied());
        let (records, genome) = (scopes.contains(&"read:records"), scopes.contains(&"read:genome"));
        for slug in ["carmen", "lucia"] {
            let shown = gap_status(slug, true, true, &set).await?;
            let control = gap_status(slug, records, genome, &set).await?;
            assert_eq!(shown, control, "{slug}: {scopes:?}");
        }
    }
    Ok(())
}
