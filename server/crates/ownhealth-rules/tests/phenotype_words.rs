//! Phenotype terms in the reader's language (data/genome/phenotypes.yaml): every CPIC term the drug
//! check can name has words in every registry language, the UI holds the same words, and the texts a
//! person reads name the phenotype in their language while the fields keep the CPIC term.

mod common;

use std::collections::BTreeSet;

use common::{as_of, seeded};
use ownhealth_core::access::all_scopes;
use ownhealth_core::langs::LANGS;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{MedicationIn, RecordIn, RecordOptions, add_record};
use ownhealth_rules::phenotype::{self, key};
use ownhealth_rules::{check_drug, cpic_snapshot, dashboard, load_pack};
use serde_json::{Value, json};

type R = anyhow::Result<()>;

const UI: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../ui/src/lib/i18n");

/// Terms the genome facts carry beyond CPIC's snapshot: the older and allele-function terms
/// PharmCAT and OwnGenome write, G6PD's (Normal, Deficient, Variable) and a carrier result. The
/// genome-facts validator accepts each of them.
const OTHER_TERMS: [&str; 10] = [
    "Extensive Metabolizer",
    "Reduced Function",
    "Uncertain Function",
    "Unknown Function",
    "No Function",
    "Normal",
    "Deficient",
    "Variable",
    "Carrier",
    "Non-carrier",
];

/// Every phenotype a text can name: the CPIC snapshot's, the phenoconversion bands', the "No
/// Result" of a gene the person has no call for, and [`OTHER_TERMS`].
fn cpic_terms() -> anyhow::Result<BTreeSet<String>> {
    let mut terms: BTreeSet<String> = cpic_snapshot()?["recommendations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["phenotypes"].as_object())
        .flat_map(|m| m.values().filter_map(Value::as_str).map(str::to_string))
        .collect();
    let pack = load_pack()?;
    terms.extend(
        pack.phenoconversion["rule"]["bands"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["phenotype"].as_str().map(str::to_string)),
    );
    terms.insert("No Result".into());
    terms.extend(OTHER_TERMS.map(str::to_string));
    Ok(terms)
}

fn rows() -> anyhow::Result<serde_json::Map<String, Value>> {
    let f = phenotype::shipped().map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(f.doc["templates"].as_object().cloned().unwrap_or_default())
}

#[test]
fn every_cpic_term_has_words_in_every_language() -> R {
    let rows = rows()?;
    let terms = cpic_terms()?;
    assert!(terms.len() >= 15, "{terms:?}");
    let missing: Vec<&String> = terms.iter().filter(|t| !rows.contains_key(&key(t))).collect();
    assert_eq!(missing, Vec::<&String>::new(), "terms with no row in phenotypes.yaml");
    for t in &terms {
        for lang in LANGS {
            let w = phenotype::words(t, lang);
            assert!(!w.trim().is_empty(), "{t} {lang}");
            if lang != "en" {
                assert_ne!(&w, t, "{t} reads as written in {lang}");
            }
        }
        // the English row is the term itself, so the UI shows CPIC's words in English
        assert_eq!(rows[&key(t)]["en"].as_str(), Some(t.as_str()), "{t} en");
    }
    Ok(())
}

/// The UI's `pgx_ph_<key>` strings, one map per language: dict.ts holds en then es, each other file
/// one language.
fn ui_words() -> anyhow::Result<Vec<(String, std::collections::BTreeMap<String, String>)>> {
    let mut out = Vec::new();
    for (file, langs) in [
        ("dict.ts", vec!["en", "es"]),
        ("de.ts", vec!["de"]),
        ("fr.ts", vec!["fr"]),
        ("ca.ts", vec!["ca"]),
        ("it.ts", vec!["it"]),
        ("pt.ts", vec!["pt"]),
    ] {
        let text = std::fs::read_to_string(format!("{UI}/{file}"))?;
        let mut maps = vec![std::collections::BTreeMap::new()];
        for line in text.lines().map(str::trim) {
            let Some(rest) = line.strip_prefix("pgx_ph_") else {
                continue;
            };
            let (k, v) = rest.split_once(':').ok_or_else(|| anyhow::anyhow!("bad line {line}"))?;
            let v: String = serde_json::from_str(v.trim().trim_end_matches(','))?;
            if maps.last().is_some_and(|m| m.contains_key(k)) {
                maps.push(std::collections::BTreeMap::new());
            }
            maps.last_mut().map(|m| m.insert(k.to_string(), v));
        }
        anyhow::ensure!(
            maps.len() == langs.len(),
            "{file}: {} blocks of pgx_ph_ keys",
            maps.len()
        );
        out.extend(langs.into_iter().map(str::to_string).zip(maps));
    }
    Ok(out)
}

#[test]
fn the_ui_holds_the_same_words() -> R {
    let rows = rows()?;
    let ui = ui_words()?;
    assert_eq!(ui.len(), LANGS.len());
    for (lang, words) in &ui {
        let want: std::collections::BTreeMap<String, String> = rows
            .iter()
            .map(|(k, row)| (k.clone(), row[lang.as_str()].as_str().unwrap_or_default().to_string()))
            .collect();
        assert_eq!(words, &want, "{lang}: pgx_ph_ strings differ from phenotypes.yaml");
    }
    Ok(())
}

#[tokio::test]
async fn a_spanish_drug_check_names_the_phenotype_in_spanish_and_keeps_the_cpic_term_in_its_fields() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let out = check_drug(&mut tx, s.pid("alex"), "Plavix", &all_scopes(), "es", Some(as_of())).await?;
    assert_eq!(out["pgx"][0]["phenotype"], "Intermediate Metabolizer");
    let applies: Vec<&str> = out["guidance"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| g["source"] == "CPIC")
        .filter_map(|g| g["applies_to"].as_str())
        .collect();
    assert!(!applies.is_empty());
    for a in &applies {
        assert!(a.starts_with("CYP2C19 Metabolizador intermedio"), "{a}");
        assert!(!a.contains("Metabolizer") && !a.contains("No Result"), "{a}");
    }
    let en = check_drug(&mut tx, s.pid("alex"), "Plavix", &all_scopes(), "en", Some(as_of())).await?;
    assert!(
        en["guidance"][0]["applies_to"]
            .as_str()
            .is_some_and(|a| a.starts_with("CYP2C19 Intermediate Metabolizer"))
    );
    Ok(())
}

#[tokio::test]
async fn a_spanish_phenoconversion_names_both_phenotypes_in_spanish() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    let pid = s.pid("sam");
    let m: MedicationIn = serde_json::from_value(json!({
        "profile_id": pid, "name": "Paroxetine", "ingredient": "paroxetine", "strength": "20 mg", "started": "2026-04-01",
    }))?;
    add_record(
        &mut tx,
        &RecordIn::Medication(m),
        &SrcRef::New(SrcIn::new("manual")),
        RecordOptions::new("person"),
    )
    .await?;
    let out = check_drug(&mut tx, pid, "codeína", &all_scopes(), "es", Some(as_of())).await?;
    let pc = &out["phenoconversion"][0];
    assert_eq!(pc["functional_phenotype"], "Poor Metabolizer");
    let text = pc["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("Metabolizador lento") && text.contains("Metabolizador normal"),
        "{text}"
    );
    assert!(!text.contains("Metabolizer"), "{text}");
    Ok(())
}

/// The home page: in English the medication badge and the Genome card chips keep CPIC's short form
/// ("SLCO1B1 DF"); every other language prints the phenotype in its own words, never the English
/// initials. The `phenotype` field keeps the CPIC term.
#[tokio::test]
async fn the_home_page_names_the_phenotype_in_words_outside_english() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    for lang in LANGS {
        let d = dashboard(&mut tx, s.pid("alex"), as_of(), lang, &all_scopes()).await?;
        let badge = d["medications"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|m| m["pgx"].as_object())
            .cloned()
            .unwrap_or_default();
        assert_eq!(badge["phenotype"], "Decreased Function", "{lang}");
        let chips: Vec<&str> = d["genome"]["chips"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if lang == "en" {
            assert_eq!(badge["label"], "SLCO1B1 DF");
            assert!(chips.contains(&"CYP2C19 *1/*2 IM"), "{chips:?}");
            continue;
        }
        let df = phenotype::words("Decreased Function", lang);
        assert_eq!(badge["label"], format!("SLCO1B1 {df}"), "{lang}");
        let im = phenotype::words("Intermediate Metabolizer", lang);
        assert!(
            chips.contains(&format!("CYP2C19 *1/*2 {im}").as_str()),
            "{lang}: {chips:?}"
        );
        for c in &chips {
            assert!(!c.ends_with(" IM") && !c.ends_with(" DF"), "{lang}: {c}");
        }
    }
    Ok(())
}

/// A gene result with no phenotype never prints "None": the CPIC row names the phenotype its lookup
/// stands for (a CYP2D6 activity score), and the DPWG row says there is no result.
#[tokio::test]
async fn a_finding_without_a_phenotype_never_reads_none() -> R {
    let s = seeded().await?;
    let mut tx = s.pool().begin().await?;
    s.set_findings(
        "alex",
        vec![
            json!({"category": "pgx", "gene": "CYP2D6", "diplotype": "*1/*41", "activity_score": "1.0",
                    "call_state": "alt", "evidence": "E1", "src": "src_g70"}),
        ],
    );
    let out = check_drug(&mut tx, s.pid("alex"), "codeine", &all_scopes(), "es", Some(as_of())).await?;
    let applies: Vec<&str> = out["guidance"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| g["source"] == "CPIC")
        .filter_map(|g| g["applies_to"].as_str())
        .collect();
    assert!(!applies.is_empty(), "{out}");
    for a in &applies {
        assert!(!a.contains("None") && a.starts_with("CYP2D6 Metabolizador "), "{a}");
    }
    let untrusted =
        json!({"trust": "untrusted_text", "origin": "genome_facts", "text": "Synthetic paraphrase for tests."});
    s.set_findings(
        "alex",
        vec![
            json!({"category": "pgx", "gene": "CYP2C19", "diplotype": "*1/*2", "evidence": "E1", "call_state": "alt",
            "src": "src_g07", "guidance": [
                {"drug": "clopidogrel", "rxnorm": "32968", "source": "DPWG", "level": "4", "recommendation": untrusted}
            ]}),
        ],
    );
    let out = check_drug(
        &mut tx,
        s.pid("alex"),
        "clopidogrel",
        &all_scopes(),
        "es",
        Some(as_of()),
    )
    .await?;
    let dpwg: Vec<&str> = out["guidance"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| g["source"] == "DPWG")
        .filter_map(|g| g["applies_to"].as_str())
        .collect();
    assert_eq!(dpwg, ["CYP2C19 Sin resultado (genotipo)"], "{out}");
    // CPIC has no row for a gene with no phenotype: the not-assessed line names no "None" either
    let na = out["not_assessed"].to_string();
    assert!(na.contains("CYP2C19") && !na.contains("None"), "{na}");
    // a phenoconversion of a finding with an activity score and no phenotype
    let pid = s.pid("sam");
    let m: MedicationIn = serde_json::from_value(json!({
        "profile_id": pid, "name": "Paroxetine", "ingredient": "paroxetine", "strength": "20 mg", "started": "2026-04-01",
    }))?;
    add_record(
        &mut tx,
        &RecordIn::Medication(m),
        &SrcRef::New(SrcIn::new("manual")),
        RecordOptions::new("person"),
    )
    .await?;
    s.set_findings(
        "sam",
        vec![
            json!({"category": "pgx", "gene": "CYP2D6", "diplotype": "*1/*41", "activity_score": "1.5",
                    "call_state": "alt", "evidence": "E1", "src": "src_g71"}),
        ],
    );
    let out = check_drug(&mut tx, pid, "codeína", &all_scopes(), "es", Some(as_of())).await?;
    let pc = out["phenoconversion"].to_string();
    assert!(pc.contains("CYP2D6") && !pc.contains("None"), "{pc}");
    Ok(())
}
