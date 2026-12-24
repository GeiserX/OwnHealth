//! Which drug a medicine record is (#525): the saved RxNorm code first, then the ingredient, then the
//! name, the same in the drug check, the status flags and the dashboard. Every medicine is synthetic, and
//! "Zorvexil" is a brand that no table knows. Only the public answers are read here, so the file still
//! compiles against the code before the fix.

mod common;

use common::{Seeded, as_of, seeded};
use ownhealth_core::access::all_scopes;
use ownhealth_core::langs::LANGS;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{RecordIn, RecordOptions, add_record};
use ownhealth_rules::wording::imperative_phrases;
use ownhealth_rules::{build_state, check_drug, dashboard, summary};
use serde_json::{Value, json};
use sqlx::PgConnection;

type R = anyhow::Result<()>;

const RXNORM: &str = "http://www.nlm.nih.gov/research/umls/rxnorm";
const CLOPIDOGREL: &str = "32968";
const SIMVASTATIN: &str = "36567";
const PAROXETINE: &str = "32937";

async fn add(s: &Seeded, conn: &mut PgConnection, slug: &str, name: &str, system: &str, code: &str) -> R {
    let rec = RecordIn::from_json(
        "medication",
        json!({"profile_id": s.pid(slug), "name": name, "code_system": system, "code": code, "started": "2026-04-01"}),
    )?;
    let src = SrcRef::New(SrcIn::new("manual"));
    add_record(conn, &rec, &src, RecordOptions::new("person")).await?;
    Ok(())
}

async fn check(s: &Seeded, conn: &mut PgConnection, slug: &str, drug: &str, lang: &str) -> anyhow::Result<Value> {
    Ok(check_drug(conn, s.pid(slug), drug, &all_scopes(), lang, Some(as_of())).await?)
}

/// The rows of the current medicines with this name.
fn rows<'a>(out: &'a Value, name: &str) -> Vec<&'a Value> {
    out["current_medications_relevant"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["name"] == name)
        .collect()
}

#[tokio::test]
async fn an_unknown_brand_with_a_known_code_is_assessed() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    add(&s, &mut tx, "alex", "Zorvexil", RXNORM, CLOPIDOGREL).await?;
    let out = check(&s, &mut tx, "alex", "clopidogrel", "en").await?;
    assert_eq!(out["drug"]["currently_taking"], true, "{out}");
    assert_eq!(
        out["drug"]["codes_as_received"],
        json!([format!("{RXNORM}:{CLOPIDOGREL}")])
    );
    let row = rows(&out, "Zorvexil")[0];
    assert_eq!(
        (&row["relation"], &row["identity_conflict"]),
        (&json!("same_drug"), &Value::Null),
        "{row}"
    );
    // the status rule and the dashboard badge read the same drug (Alex is CYP2C19 *1/*2)
    let body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    assert!(
        body["flags"]
            .as_array()
            .is_some_and(|f| f.iter().any(|f| f["rule"] == "pgx.cyp2c19.clopidogrel")),
        "{}",
        body["flags"]
    );
    let dash = dashboard(&mut tx, s.pid("alex"), as_of(), "en", &all_scopes()).await?;
    let med = dash["medications"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["name"] == "Zorvexil"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(med["pgx"]["gene"], "CYP2C19", "{med}");
    Ok(())
}

#[tokio::test]
async fn one_drug_under_two_names_is_the_same_drug() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    add(&s, &mut tx, "sam", "Zocor", "rxnorm", "999999999").await?;
    add(&s, &mut tx, "sam", "Zorvexil", "rxnorm", SIMVASTATIN).await?;
    let out = check(&s, &mut tx, "sam", "simvastatina", "en").await?;
    for name in ["Zocor", "Zorvexil"] {
        assert_eq!(rows(&out, name)[0]["relation"], "same_drug", "{name}: {out}");
    }
    Ok(())
}

#[tokio::test]
async fn an_inhibitor_known_only_by_its_code_converts_the_phenotype() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    add(&s, &mut tx, "sam", "Zorvexil", RXNORM, PAROXETINE).await?;
    let out = check(&s, &mut tx, "sam", "codeine", "en").await?;
    let pc = &out["phenoconversion"][0];
    assert_eq!(
        (&pc["by"], &pc["inhibitor_strength"], &pc["functional_phenotype"]),
        (&json!("Zorvexil"), &json!("strong"), &json!("Poor Metabolizer")),
        "{out}"
    );
    assert_eq!(rows(&out, "Zorvexil")[0]["relation"], "inhibitor:CYP2D6:strong");
    Ok(())
}

#[tokio::test]
async fn a_code_and_a_name_for_different_drugs_are_reported_from_both_sides() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    add(&s, &mut tx, "sam", "Aldocumar", RXNORM, SIMVASTATIN).await?;
    for lang in LANGS {
        // the drug of the code: the medicine is that drug, and the row says that its name is not
        let out = check(&s, &mut tx, "sam", "simvastatin", lang).await?;
        assert_eq!(out["drug"]["currently_taking"], true, "{out}");
        let by_code = rows(&out, "Aldocumar")[0].clone();
        assert_eq!(by_code["relation"], "same_drug", "{by_code}");
        // the drug of the name: not that drug, but never a plain "not assessed"
        let out = check(&s, &mut tx, "sam", "warfarin", lang).await?;
        assert_eq!(out["drug"]["currently_taking"], false, "{out}");
        let by_name = rows(&out, "Aldocumar")[0].clone();
        assert_eq!(by_name["relation"], "identity_conflict", "{by_name}");
        for row in [by_code, by_name] {
            let c = &row["identity_conflict"];
            assert_eq!(
                (&c["code_drug"], &c["text_drug"]),
                (&json!("simvastatin"), &json!("warfarin")),
                "{row}"
            );
            let text = c["text"].as_str().unwrap_or_default();
            assert!(
                text.contains("Simvastatin") && text.contains("Warfarin") && !text.contains('{'),
                "{lang}: {text}"
            );
            for shown in [text, row["relation_text"].as_str().unwrap_or_default()] {
                assert_eq!(imperative_phrases(shown), Vec::<String>::new(), "{lang}: {shown}");
            }
        }
        // a drug that neither side has to do with: still not assessed, and the difference still shows
        let out = check(&s, &mut tx, "sam", "ibuprofen", lang).await?;
        let other = rows(&out, "Aldocumar")[0];
        assert_eq!(other["relation"], "not_assessed", "{other}");
        assert_eq!(other["identity_conflict"]["text_drug"], "warfarin", "{other}");
    }
    Ok(())
}

/// The name is of a strong CYP2D6 inhibitor and the code is not: nothing is converted, and the row says why.
#[tokio::test]
async fn an_inhibitor_by_name_with_another_code_is_not_lost() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    add(&s, &mut tx, "sam", "Paroxetine", RXNORM, SIMVASTATIN).await?;
    let out = check(&s, &mut tx, "sam", "codeine", "en").await?;
    assert_eq!(out["phenoconversion"], json!([]), "{out}");
    let row = rows(&out, "Paroxetine")[0];
    assert_eq!(row["relation"], "identity_conflict", "{row}");
    assert_eq!(row["identity_conflict"]["text_drug"], "paroxetine", "{row}");
    Ok(())
}

/// Alex is CYP2C19 *1/*2. The code is not clopidogrel and the name is: the warning of the name stays, on the
/// status flags and on the dashboard.
#[tokio::test]
async fn a_warning_for_the_drug_of_the_name_survives_a_code_for_another_drug() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    add(&s, &mut tx, "alex", "Plavix", RXNORM, SIMVASTATIN).await?;
    let body = build_state(&mut tx, s.pid("alex"), as_of(), None).await?;
    let flag = body["flags"]
        .as_array()
        .and_then(|f| f.iter().find(|f| f["rule"] == "pgx.cyp2c19.clopidogrel"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        flag["identity_conflict"],
        json!({"code_drug": "simvastatin", "text_drug": "clopidogrel"}),
        "{}",
        body["flags"]
    );
    let dash = dashboard(&mut tx, s.pid("alex"), as_of(), "en", &all_scopes()).await?;
    let med = dash["medications"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["name"] == "Plavix"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(med["pgx"]["gene"], "CYP2C19", "{med}");
    assert_eq!(
        med["identity_conflict"],
        json!({"code_drug": "simvastatin", "text_drug": "clopidogrel"}),
        "{med}"
    );
    // the printed summary names both drugs beside the warning, in every language
    for lang in LANGS {
        let opts = summary::Options {
            lang: lang.into(),
            specialty: "gp".into(),
            sensitive_open: true,
            as_of: as_of(),
        };
        let sheet = summary::build(&mut tx, s.pid("alex"), &all_scopes(), &opts).await?;
        let named = |f: &Value| {
            let text = f["text"].as_str().unwrap_or_default();
            text.contains("CYP2C19") && text.contains("simvastatin") && text.contains("clopidogrel")
        };
        assert!(
            sheet["flags"].as_array().is_some_and(|f| f.iter().any(named)),
            "{lang}: {}",
            sheet["flags"]
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_unknown_code_or_another_system_falls_back_to_the_name() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    for (system, code) in [("rxnorm", "999999999"), ("http://www.whocc.no/atc", CLOPIDOGREL)] {
        add(&s, &mut tx, "sam", "Zocor", system, code).await?;
        add(&s, &mut tx, "sam", "Zorvexil", system, code).await?;
    }
    let out = check(&s, &mut tx, "sam", "simvastatin", "en").await?;
    let (known, unknown) = (rows(&out, "Zocor"), rows(&out, "Zorvexil"));
    assert_eq!((known.len(), unknown.len()), (2, 2), "{out}");
    assert!(known.iter().all(|m| m["relation"] == "same_drug"), "{out}");
    assert!(unknown.iter().all(|m| m["relation"] == "not_assessed"), "{out}");
    assert!(
        known.iter().chain(&unknown).all(|m| m["identity_conflict"].is_null()),
        "{out}"
    );
    let out = check(&s, &mut tx, "sam", "clopidogrel", "en").await?;
    assert_eq!(out["drug"]["currently_taking"], false, "{out}");
    Ok(())
}
