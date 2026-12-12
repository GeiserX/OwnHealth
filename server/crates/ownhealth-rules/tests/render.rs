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
    let mut tx = s.pool().begin().await?;
    let mut body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    body["pending"] = json!([{"group": "indice_q@labnorte", "date": "2025-09-01", "src": "src_pending"}]);
    body["corrections"] = json!([{
        "group": "indice_q@labnorte", "value": "5", "unit": "mg/dL", "date": "2025-09-01",
        "status": "retracted", "reason": null, "on": "2025-09-02", "src": "src_corrected",
    }]);
    let pid = s.pid("alex");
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

#[tokio::test]
async fn one_hidden_input_hides_the_whole_flag_and_minor_counts_need_genome() -> R {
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
    assert_eq!(shown["data"]["flags"].as_array().map(Vec::len), Some(1));
    assert_eq!(shown["data"]["flags"][0]["rank"], 1);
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
