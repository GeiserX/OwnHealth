//! Two genome files can disagree on a non-HLA drug gene. The drug check names both results with
//! their source and confidence, says that the files disagree, and quotes no standard-dosing text
//! on the strength of the more confident normal result alone. All data is made up.

use ownhealth_core::access::all_scopes;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::testing::TestDb;
use ownhealth_genome::{fact_id, synthetic};
use ownhealth_rules::check_drug;
use serde_json::{Value, json};

type R = anyhow::Result<()>;

fn pgx_fact(
    gene: &str,
    diplotype: &str,
    phenotype: &str,
    activity_score: Option<f64>,
    confidence: &str,
    sensitivity: &str,
) -> Value {
    let mut value = json!({
        "diplotype": diplotype,
        "phenotype": phenotype,
        "call_state": "alt",
    });
    if let Some(score) = activity_score {
        value["activity_score"] = json!(score);
    }
    json!({
        "id": fact_id("pgx", gene, gene),
        "category": "pgx",
        "gene": gene,
        "value": value,
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": confidence, "basis": "synthetic"},
        "sensitivity": {"level": sensitivity},
    })
}

/// Import one genome-facts file per slice in `files`, in that order, for `slug`, and run
/// `check_drug` for `drug` in `lang`.
async fn check_of(slug: &str, drug: &str, lang: &str, files: &[&[Value]]) -> anyhow::Result<Value> {
    let db = TestDb::new().await?;
    let dir = tempfile::tempdir()?;
    let blobs = BlobStore::new(dir.path())?;
    let mut c = db.pool.acquire().await?;
    let fam = create_rivera_family(&mut c, "Rivera").await?;
    let pid = fam.profile(slug);
    for (n, facts) in files.iter().enumerate() {
        let mut doc = synthetic::sam_facts();
        doc["subject"]["sample_id"] = json!(format!("PGX-{n}"));
        doc["facts"] = json!(facts);
        synthetic::seed_genome(
            &mut c,
            &blobs,
            fam.household_id,
            pid,
            &doc,
            &[],
            "genome-facts.json",
            None,
        )
        .await?;
    }
    Ok(check_drug(&mut c, pid, drug, &all_scopes(), lang, None).await?)
}

fn pgx_rows<'a>(out: &'a Value, gene: &str) -> Vec<&'a Value> {
    out["pgx"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["gene"] == gene)
        .collect()
}

/// A phenotype gene (`CYP2C19`, clopidogrel): a high-confidence Normal Metabolizer and a
/// medium-confidence Poor Metabolizer disagree. Both results show with their source and
/// confidence in either import order, the answer says the files disagree in all seven UI
/// languages, and only the Poor Metabolizer recommendation is quoted (attributed to its source
/// and confidence; no standard-dosing text).
#[tokio::test]
async fn cyp2c19_disagreement_shows_both_results_in_either_import_order() -> R {
    let normal = [pgx_fact(
        "CYP2C19",
        "*1/*1",
        "Normal Metabolizer",
        None,
        "high",
        "normal",
    )];
    let poor = [pgx_fact(
        "CYP2C19",
        "*2/*2",
        "Poor Metabolizer",
        None,
        "medium",
        "normal",
    )];
    let mut orders = Vec::new();
    for files in [[&normal[..], &poor[..]], [&poor[..], &normal[..]]] {
        let out = check_of("alex", "clopidogrel", "en", &files).await?;
        let rows = pgx_rows(&out, "CYP2C19");
        assert_eq!(rows.len(), 2, "both results must show: {}", out["pgx"]);
        let pairs: Vec<(&str, &str)> = rows
            .iter()
            .filter_map(|r| Some((r["phenotype"].as_str()?, r["confidence"].as_str()?)))
            .collect();
        assert_eq!(
            pairs,
            [("Poor Metabolizer", "medium"), ("Normal Metabolizer", "high")],
            "order must not depend on import order"
        );
        let poor_src = rows[0]["src"].as_str().unwrap_or_default();
        let normal_src = rows[1]["src"].as_str().unwrap_or_default();
        assert!(!poor_src.is_empty() && !normal_src.is_empty() && poor_src != normal_src);
        let guidance = out["guidance"].as_array().cloned().unwrap_or_default();
        assert!(!guidance.is_empty(), "actionable recommendation must be quoted");
        for g in &guidance {
            assert!(
                g["applies_to"].as_str().is_some_and(|a| a.contains("Poor Metabolizer")),
                "standard-dosing text must not be quoted: {g}"
            );
            assert_eq!(g["based_on"], json!([poor_src]), "{g}");
            assert_eq!(g["confidence"], json!("medium"), "{g}");
        }
        assert!(
            out["limitations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|l| l.contains("disagree on CYP2C19") && l.contains("clinical test")),
            "{}",
            out["limitations"]
        );
        orders.push((pairs, guidance.len()));
    }
    assert_eq!(orders[0], orders[1]);

    // all seven UI languages carry the disagreement note
    for (lang, needle) in [
        ("en", "disagree on CYP2C19"),
        ("es", "no coinciden en CYP2C19"),
        ("de", "stimmen bei CYP2C19 nicht überein"),
        ("fr", "ne concordent pas pour CYP2C19"),
        ("ca", "no coincideixen en CYP2C19"),
        ("it", "non concordano su CYP2C19"),
        ("pt", "não coincidem em CYP2C19"),
    ] {
        let out = check_of("alex", "clopidogrel", lang, &[&normal[..], &poor[..]]).await?;
        assert!(
            out["limitations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|l| l.contains(needle)),
            "{lang}: {}",
            out["limitations"]
        );
    }
    Ok(())
}

/// An activity-score gene (`CYP2D6`, codeine): a high-confidence 2.0 Normal Metabolizer and a
/// low-confidence 0.0 Poor Metabolizer disagree in either import order. Both results show, only
/// the 0.0 recommendation is quoted with its source and low confidence, and no standard-dosing
/// text is quoted.
#[tokio::test]
async fn cyp2d6_activity_score_disagreement_shows_both_results_in_either_import_order() -> R {
    let normal = [pgx_fact(
        "CYP2D6",
        "*1/*1",
        "Normal Metabolizer",
        Some(2.0),
        "high",
        "normal",
    )];
    let poor = [pgx_fact(
        "CYP2D6",
        "*4/*4",
        "Poor Metabolizer",
        Some(0.0),
        "low",
        "normal",
    )];
    for files in [[&normal[..], &poor[..]], [&poor[..], &normal[..]]] {
        let out = check_of("alex", "codeine", "en", &files).await?;
        let rows = pgx_rows(&out, "CYP2D6");
        assert_eq!(rows.len(), 2, "both results must show: {}", out["pgx"]);
        assert_eq!(rows[0]["activity_score"], json!("0"));
        assert_eq!(rows[0]["confidence"], json!("low"));
        assert_eq!(rows[1]["activity_score"], json!("2"));
        assert_eq!(rows[1]["confidence"], json!("high"));
        let poor_src = rows[0]["src"].as_str().unwrap_or_default();
        let guidance = out["guidance"].as_array().cloned().unwrap_or_default();
        assert!(!guidance.is_empty());
        for g in &guidance {
            assert!(
                g["quote"].as_str().is_some_and(|q| q.contains("Avoid codeine")),
                "standard-dosing text must not be quoted: {g}"
            );
            assert_eq!(g["based_on"], json!([poor_src]), "{g}");
            assert_eq!(g["confidence"], json!("low"), "{g}");
        }
        assert!(
            out["limitations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|l| l.contains("disagree on CYP2D6")),
            "{}",
            out["limitations"]
        );
    }
    Ok(())
}

/// Two files with the same phenotype written with different diplotype allele order or gene prefix
/// agree on the recommendation: one row answers, with no disagreement note.
#[tokio::test]
async fn same_phenotype_with_different_diplotype_notation_is_not_a_disagreement() -> R {
    let a = [pgx_fact(
        "CYP2C19",
        "*1/*2",
        "Intermediate Metabolizer",
        None,
        "high",
        "normal",
    )];
    let b = [pgx_fact(
        "CYP2C19",
        "*2/*1",
        "CYP2C19 intermediate metabolizer",
        None,
        "medium",
        "normal",
    )];
    let out = check_of("alex", "clopidogrel", "en", &[&a[..], &b[..]]).await?;
    let rows = pgx_rows(&out, "CYP2C19");
    assert_eq!(rows.len(), 1, "{}", out["pgx"]);
    assert_eq!(rows[0]["confidence"], json!("high"));
    assert!(
        !out["limitations"].to_string().contains("disagree"),
        "{}",
        out["limitations"]
    );
    Ok(())
}

/// A withheld result (sensitive or adult-onset on a minor) must not appear in `pgx` and must not
/// reveal itself through a "files disagree" note.
#[tokio::test]
async fn withheld_pgx_result_does_not_show_or_trigger_disagreement() -> R {
    let normal = [pgx_fact(
        "CYP2C19",
        "*1/*1",
        "Normal Metabolizer",
        None,
        "high",
        "normal",
    )];
    let sensitive_poor = [pgx_fact(
        "CYP2C19",
        "*2/*2",
        "Poor Metabolizer",
        None,
        "medium",
        "sensitive",
    )];
    let adult_onset_poor = [pgx_fact(
        "CYP2C19",
        "*2/*2",
        "Poor Metabolizer",
        None,
        "medium",
        "adult_onset",
    )];
    for (slug, withheld) in [("alex", &sensitive_poor[..]), ("lucia", &adult_onset_poor[..])] {
        let out = check_of(slug, "clopidogrel", "en", &[&normal[..], withheld]).await?;
        let rows = pgx_rows(&out, "CYP2C19");
        assert_eq!(rows.len(), 1, "{slug}: {}", out["pgx"]);
        assert_eq!(rows[0]["phenotype"], json!("Normal Metabolizer"));
        assert!(
            !out["limitations"].to_string().contains("disagree"),
            "{slug}: {}",
            out["limitations"]
        );
    }
    Ok(())
}

/// Two scores that CPIC doses alike are no disagreement: the more confident one answers.
#[tokio::test]
async fn two_results_with_the_usual_dose_are_not_a_disagreement() -> R {
    let fact = |diplotype: &str, score: f64, confidence: &str| {
        [pgx_fact(
            "CYP2D6",
            diplotype,
            "Normal Metabolizer",
            Some(score),
            confidence,
            "normal",
        )]
    };
    let (two, less) = (fact("*1/*1", 2.0, "high"), fact("*1/*9", 1.5, "medium"));
    for files in [[&two[..], &less[..]], [&less[..], &two[..]]] {
        let out = check_of("alex", "codeine", "en", &files).await?;
        let rows = pgx_rows(&out, "CYP2D6");
        assert_eq!(rows.len(), 1, "{}", out["pgx"]);
        assert_eq!(rows[0]["activity_score"], json!("2"));
        assert!(!out["limitations"].to_string().contains("disagree"), "{out}");
        assert!(!out["guidance"].as_array().is_none_or(Vec::is_empty), "{out}");
    }
    Ok(())
}

/// Phenytoin reads an HLA marker and CYP2C9 together. When the files disagree on CYP2C9, each text rests on the
/// marker and on the result that changes the dose, never on the usual-dose result.
#[tokio::test]
async fn a_disagreement_beside_an_hla_marker_quotes_only_the_result_that_changes_the_dose() -> R {
    let marker = "HLA-B*15:02";
    let hla = json!({
        "id": fact_id("hla", "HLA-B", marker),
        "category": "hla",
        "gene": "HLA-B",
        "value": {"marker": marker, "present": false, "call_state": "ref"},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    });
    let cyp = |diplotype: &str, phenotype: &str, score: f64, confidence: &str| {
        pgx_fact("CYP2C9", diplotype, phenotype, Some(score), confidence, "normal")
    };
    let normal = [cyp("*1/*1", "Normal Metabolizer", 2.0, "high"), hla];
    let poor = [cyp("*3/*3", "Poor Metabolizer", 0.0, "medium")];
    for files in [[&normal[..], &poor[..]], [&poor[..], &normal[..]]] {
        let out = check_of("alex", "phenytoin", "en", &files).await?;
        let rows = pgx_rows(&out, "CYP2C9");
        assert_eq!(rows.len(), 2, "{}", out["pgx"]);
        assert_eq!(rows[0]["phenotype"], "Poor Metabolizer", "{}", out["pgx"]);
        assert_eq!(pgx_rows(&out, "HLA-B").len(), 1, "{}", out["pgx"]);
        let guidance = out["guidance"].as_array().cloned().unwrap_or_default();
        assert!(!guidance.is_empty(), "{out}");
        for g in &guidance {
            let based_on = g["based_on"].as_array().cloned().unwrap_or_default();
            assert!(based_on.contains(&rows[0]["src"]), "{g}");
            assert_eq!(g["confidence"], "medium", "{g}");
            assert!(
                g["applies_to"].as_str().is_some_and(|a| a.contains("Poor Metabolizer")),
                "{g}"
            );
        }
        assert!(out["limitations"].to_string().contains("disagree on CYP2C9"), "{out}");
    }
    Ok(())
}

/// One file gives the phenotype alone and the other its score too: they agree.
#[tokio::test]
async fn a_phenotype_without_a_score_agrees_with_the_same_phenotype() -> R {
    let fact = |score: Option<f64>, confidence: &str| {
        [pgx_fact(
            "CYP2D6",
            "*4/*4",
            "Poor Metabolizer",
            score,
            confidence,
            "normal",
        )]
    };
    let (scored, plain) = (fact(Some(0.0), "high"), fact(None, "medium"));
    for files in [[&scored[..], &plain[..]], [&plain[..], &scored[..]]] {
        let out = check_of("alex", "codeine", "en", &files).await?;
        assert_eq!(pgx_rows(&out, "CYP2D6").len(), 1, "{}", out["pgx"]);
        assert!(!out["limitations"].to_string().contains("disagree"), "{out}");
    }
    Ok(())
}
