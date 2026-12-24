//! Byte parity with the Python backend 0.1.1: on the rows its demo seed wrote, the Rust state code
//! gives the same bodies and state_hash, the same rendered status, dashboards, check_drug answers and
//! status words (fixtures/expected.json, written by the Python backend). Five deliberate changes since:
//! the Spanish dashboards and flag texts print numbers with a decimal comma ("pasó de 1,1 a 2,4"), the
//! pack carries the beta languages (de, fr, ca, it, pt), so its hash and the system names moved, the
//! dashboards' Due words say what a rule asks for instead of naming its id ("nunca medido · una
//! vez a partir de los 18 años"; the id stays in `rule`), which moved the hash again, and the Spanish
//! texts name a gene result in Spanish ("SLCO1B1 Función disminuida", never "DF"; the `phenotype`
//! field keeps the CPIC term), with a German flag wording that moved the hash once more, and a sync
//! on the day itself reads "today", never "0 days ago" ("wearables synced today"), which moved it again.

mod common;

use common::{EXPECTED, as_of, seeded};
use ownhealth_core::access::{all_scopes, scope_set};
use ownhealth_rules::{
    build_state, canonical_json, check_drug, dashboard, render, rules_summary, state_hash, status_word,
};
use serde_json::Value;

type R = anyhow::Result<()>;

const SLUGS: [&str; 4] = ["alex", "sam", "lucia", "carmen"];

/// Same JSON, same key order.
fn same(what: &str, got: &Value, want: &Value) {
    let (g, w) = (
        serde_json::to_string(got).unwrap_or_default(),
        serde_json::to_string(want).unwrap_or_default(),
    );
    assert!(g == w, "{what} differs from Python\n rust:   {g}\n python: {w}");
}

#[test]
fn the_pack_hash_and_the_rules_route_match_python() -> R {
    let pack = ownhealth_rules::load_pack()?;
    assert_eq!(pack.sha256, EXPECTED["pack"]["sha256"].as_str().unwrap_or_default());
    assert_eq!(pack.version, EXPECTED["pack"]["version"].as_str().unwrap_or_default());
    same("GET /rules", &rules_summary()?, &EXPECTED["rules"]);
    Ok(())
}

#[tokio::test]
async fn bodies_hashes_and_renders_match_python() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    for slug in SLUGS {
        let body = build_state(&mut tx, s.pid(slug), as_of(), None).await?;
        let want = &EXPECTED["bodies"][slug];
        same(&format!("{slug} body"), &body, want);
        assert_eq!(canonical_json(&body)?, canonical_json(want)?);
        assert_eq!(state_hash(&body)?, want["state_hash"].as_str().unwrap_or_default());
        for lang in ["en", "es"] {
            for mode in ["full", "pseudonymous", "minimal"] {
                let key = format!("{slug}/{lang}/{mode}");
                same(
                    &key,
                    &render(&body, lang, "as_reported", mode, None)?,
                    &EXPECTED["renders"][&key],
                );
            }
        }
    }
    let body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    let summary = scope_set(["read:summary"]);
    let mut no_genome = all_scopes();
    no_genome.remove("read:genome");
    same(
        "alex/summary",
        &render(&body, "en", "as_reported", "pseudonymous", Some(&summary))?,
        &EXPECTED["renders"]["alex/summary"],
    );
    same(
        "alex/no_genome",
        &render(&body, "en", "as_reported", "pseudonymous", Some(&no_genome))?,
        &EXPECTED["renders"]["alex/no_genome"],
    );
    same(
        "alex/all",
        &render(&body, "en", "as_reported", "pseudonymous", Some(&all_scopes()))?,
        &EXPECTED["renders"]["alex/all"],
    );
    let past = chrono::NaiveDate::from_ymd_opt(2025, 2, 1).unwrap_or_default();
    same(
        "alex@2025-02-01",
        &build_state(&mut tx, s.pid("alex"), past, None).await?,
        &EXPECTED["bodies"]["alex@2025-02-01"],
    );
    tx.rollback().await?;
    Ok(())
}

/// The `canonical` blocks come from lane A's conversions (normalize::group_units, to_ucum, convert).
#[tokio::test]
async fn renders_in_si_and_conventional_units_match_python() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    for slug in SLUGS {
        let body = build_state(&mut tx, s.pid(slug), as_of(), None).await?;
        for lang in ["en", "es"] {
            for units in ["si", "conventional"] {
                let key = format!("{slug}/{lang}/units:{units}");
                same(
                    &key,
                    &render(&body, lang, units, "pseudonymous", None)?,
                    &EXPECTED["renders"][&key],
                );
            }
        }
    }
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn dashboards_match_python() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let check = |key: String, mut got: Value| {
        let generated = got.as_object_mut().and_then(|m| m.shift_remove("generated_at"));
        // 0.4.0 keys, not in the Python lineage (tests/prevention.rs pins them)
        got.as_object_mut().and_then(|m| m.shift_remove("prevention_due"));
        got.as_object_mut().and_then(|m| m.shift_remove("prevention_withheld"));
        assert!(
            generated
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|g| g.ends_with('Z') && g.len() == 20)
        );
        // the API adds the reader's review count (ownhealth-api tests/review.rs pins it)
        let mut want = EXPECTED["dashboards"][&key].clone();
        assert!(
            want.as_object_mut()
                .and_then(|m| m.shift_remove("review_open"))
                .is_some()
        );
        same(&key, &got, &want);
    };
    for slug in SLUGS {
        for lang in ["en", "es"] {
            check(
                format!("{slug}/{lang}"),
                dashboard(&mut tx, s.pid(slug), as_of(), lang, &all_scopes()).await?,
            );
        }
    }
    let summary = scope_set(["read:summary"]);
    check(
        "alex/summary".into(),
        dashboard(&mut tx, s.pid("alex"), as_of(), "en", &summary).await?,
    );
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn check_drug_matches_python_for_every_drug() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let want = EXPECTED["check_drug"].as_object().cloned().unwrap_or_default();
    assert!(want.len() > 200);
    for (key, expected) in &want {
        let parts: Vec<&str> = key.split('/').collect();
        let (slug, drug, last) = (parts[0], parts[1], parts[2]);
        let (lang, scopes) = match last {
            "en" | "es" => (last, all_scopes()),
            scope => ("en", scope_set([scope])),
        };
        let mut got = check_drug(&mut tx, s.pid(slug), drug, &scopes, lang, Some(as_of())).await?;
        // #525: a key the Python lineage does not have; no seeded medicine has a code, so every row says null
        let rows = got["current_medications_relevant"].as_array_mut();
        for row in rows.into_iter().flatten().filter_map(Value::as_object_mut) {
            assert_eq!(row.shift_remove("identity_conflict"), Some(Value::Null), "{key}");
        }
        // #566: an HLA gene without the drug's marker names the marker ("HLA-B*57:01"), not the gene ("HLA-B")
        let mut expected = expected.clone();
        let marker_map: &[(&str, &str)] = match drug {
            "abacavir" => &[("HLA-B:", "HLA-B*57:01:")],
            "allopurinol" => &[("HLA-B:", "HLA-B*58:01:")],
            "carbamazepine" => &[("HLA-A:", "HLA-A*31:01:"), ("HLA-B:", "HLA-B*15:02:")],
            "phenytoin" => &[("HLA-B:", "HLA-B*15:02:")],
            _ => &[],
        };
        if !marker_map.is_empty()
            && let Some(na) = expected.get_mut("not_assessed").and_then(Value::as_array_mut)
        {
            for item in na {
                if let Some(s) = item.as_str() {
                    for (gene_prefix, marker_prefix) in marker_map {
                        if let Some(rest) = s.strip_prefix(gene_prefix) {
                            *item = Value::String(format!("{marker_prefix}{rest}"));
                            break;
                        }
                    }
                }
            }
        }
        same(key, &got, &expected);
    }
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn status_words_match_python() -> R {
    let s = seeded().await?;
    let mut conn = s.pool().acquire().await?;
    for (group, word) in EXPECTED["status_words"].as_object().cloned().unwrap_or_default() {
        assert_eq!(
            status_word(&mut conn, s.pid("alex"), &group, as_of()).await?,
            word.as_str().unwrap_or_default(),
            "{group}"
        );
    }
    Ok(())
}
