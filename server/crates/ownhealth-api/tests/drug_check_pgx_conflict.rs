//! Two genome files can disagree on a non-HLA drug gene. The drug check names both results with
//! their source and confidence and says that the files disagree, also when both lead to one text. It
//! quotes the usual-dose text only when every result leads to it. All data is made up.

use ownhealth_core::access::all_scopes;
use ownhealth_core::blobs::BlobStore;
use ownhealth_core::demo::create_rivera_family;
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::records::{MedicationIn, RecordIn, RecordOptions, add_record};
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
    check_taking(slug, drug, lang, files, None).await
}

/// `check_of` for a person who takes `medicine`.
async fn check_taking(
    slug: &str,
    drug: &str,
    lang: &str,
    files: &[&[Value]],
    medicine: Option<&str>,
) -> anyhow::Result<Value> {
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
    if let Some(name) = medicine {
        let m: MedicationIn = serde_json::from_value(json!({
            "profile_id": pid, "name": name, "ingredient": name.to_lowercase(), "strength": "20 mg",
            "started": "2026-04-01",
        }))?;
        let src = SrcRef::New(SrcIn::new("manual"));
        add_record(&mut c, &RecordIn::Medication(m), &src, RecordOptions::new("person")).await?;
    }
    Ok(check_drug(&mut c, pid, drug, &all_scopes(), lang, None).await?)
}

/// A result of `gene` with the usual sensitivity.
fn result(gene: &str, diplotype: &str, phenotype: &str, score: Option<f64>, confidence: &str) -> Value {
    pgx_fact(gene, diplotype, phenotype, score, confidence, "normal")
}

fn hla_b_1502(present: bool) -> Value {
    let marker = "HLA-B*15:02";
    json!({
        "id": fact_id("hla", "HLA-B", marker),
        "category": "hla",
        "gene": "HLA-B",
        "value": {"marker": marker, "present": present, "call_state": if present { "alt" } else { "ref" }},
        "summary": "Made up.",
        "evidence": {"level": "E1", "native": "synthetic"},
        "confidence": {"level": "high", "basis": "synthetic"},
        "sensitivity": {"level": "normal"},
    })
}

fn guidance(out: &Value) -> &[Value] {
    out["guidance"].as_array().map(Vec::as_slice).unwrap_or_default()
}

/// The quotes whose text contains `part`.
fn quotes<'a>(out: &'a Value, part: &str) -> Vec<&'a Value> {
    guidance(out)
        .iter()
        .filter(|g| g["quote"].to_string().contains(part))
        .collect()
}

fn notes(out: &Value) -> String {
    out["limitations"].to_string()
}

const SAME_TEXT: &str = "lead to the same CPIC text";
const OTHER_TEXT: &str = "the CPIC text is not the same for every result";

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
        orders.push((format!("{pairs:?}"), guidance.len()));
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
        assert_eq!(rows[0]["activity_score"], json!("0.0"));
        assert_eq!(rows[0]["confidence"], json!("low"));
        assert_eq!(rows[1]["activity_score"], json!("2.0"));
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

/// Two different results that lead to one CPIC text are still two results: both show with their source, the
/// answer says that the files disagree and that the text is the same, and the text is quoted for each.
#[tokio::test]
async fn two_results_with_the_same_text_both_show() -> R {
    let two = [result("CYP2D6", "*1/*1", "Normal Metabolizer", Some(2.0), "high")];
    let less = [result("CYP2D6", "*1/*9", "Normal Metabolizer", Some(1.5), "medium")];
    for files in [[&two[..], &less[..]], [&less[..], &two[..]]] {
        let out = check_of("alex", "codeine", "en", &files).await?;
        let rows = pgx_rows(&out, "CYP2D6");
        assert_eq!(rows.len(), 2, "both results must show: {}", out["pgx"]);
        assert_eq!(
            (&rows[0]["activity_score"], &rows[0]["confidence"]),
            (&json!("2.0"), &json!("high"))
        );
        assert_eq!(
            (&rows[1]["activity_score"], &rows[1]["confidence"]),
            (&json!("1.5"), &json!("medium"))
        );
        assert_ne!(rows[0]["src"], rows[1]["src"]);
        assert!(notes(&out).contains("disagree on CYP2D6"), "{}", notes(&out));
        assert!(
            notes(&out).contains(SAME_TEXT) && !notes(&out).contains(OTHER_TEXT),
            "{}",
            notes(&out)
        );
        let usual = quotes(&out, "Use codeine label recommended");
        assert_eq!((usual.len(), guidance(&out).len()), (2, 2), "{}", out["guidance"]);
        for row in rows {
            assert_eq!(row["usual_dose_not_quoted"], Value::Null, "{row}");
            let own: Vec<_> = usual.iter().filter(|g| g["results"]["CYP2D6"] == row["src"]).collect();
            assert_eq!(own.len(), 1, "{}", out["guidance"]);
            assert_eq!(own[0]["based_on"], json!([row["src"]]));
            assert_eq!(own[0]["confidence"], row["confidence"]);
        }
    }
    Ok(())
}

/// A file with the phenotype but no score is no disagreement by itself, and does not hide one between two others.
#[tokio::test]
async fn a_missing_score_does_not_hide_two_results_that_differ() -> R {
    let plain = [result("CYP2D6", "*1/*1", "Normal Metabolizer", None, "high")];
    let two = [result("CYP2D6", "*1/*1", "Normal Metabolizer", Some(2.0), "medium")];
    let zero = [result("CYP2D6", "*4/*4", "Poor Metabolizer", Some(0.0), "low")];
    for files in [
        [&plain[..], &two[..], &zero[..]],
        [&zero[..], &plain[..], &two[..]],
        [&two[..], &zero[..], &plain[..]],
    ] {
        let out = check_of("alex", "codeine", "en", &files).await?;
        let rows = pgx_rows(&out, "CYP2D6");
        let scores: Vec<_> = rows.iter().map(|r| r["activity_score"].clone()).collect();
        assert_eq!(scores, [json!("0.0"), Value::Null, json!("2.0")], "{}", out["pgx"]);
        assert!(notes(&out).contains("disagree on CYP2D6"), "{}", notes(&out));
        assert!(!quotes(&out, "Avoid codeine").is_empty(), "{}", out["guidance"]);
        assert_eq!(
            quotes(&out, "Avoid codeine").len(),
            guidance(&out).len(),
            "{}",
            out["guidance"]
        );
    }
    Ok(())
}

/// A score that contradicts its own file's phenotype is a result of its own beside a file without a score.
#[tokio::test]
async fn a_score_that_stands_for_another_phenotype_is_a_different_result() -> R {
    let plain = [result("CYP2D6", "*1/*1", "Normal Metabolizer", None, "high")];
    let odd = [result("CYP2D6", "*1/*1", "Normal Metabolizer", Some(0.0), "medium")];
    for files in [[&plain[..], &odd[..]], [&odd[..], &plain[..]]] {
        let out = check_of("alex", "codeine", "en", &files).await?;
        assert_eq!(pgx_rows(&out, "CYP2D6").len(), 2, "{}", out["pgx"]);
        assert!(notes(&out).contains("disagree on CYP2D6"), "{}", notes(&out));
        assert_eq!(
            quotes(&out, "Use codeine label recommended").len(),
            0,
            "{}",
            out["guidance"]
        );
        assert_eq!(quotes(&out, "diminished analgesia").len(), 1, "{}", out["guidance"]);
    }
    Ok(())
}

/// Two results that both change the dose, with one confidence: both are quoted, in one order.
#[tokio::test]
async fn two_results_that_change_the_dose_are_both_quoted_in_one_order() -> R {
    let poor = [result("CYP2C19", "*2/*2", "Poor Metabolizer", None, "medium")];
    let intermediate = [result("CYP2C19", "*1/*2", "Intermediate Metabolizer", None, "medium")];
    for files in [[&poor[..], &intermediate[..]], [&intermediate[..], &poor[..]]] {
        let out = check_of("alex", "clopidogrel", "en", &files).await?;
        let rows = pgx_rows(&out, "CYP2C19");
        let phenotypes: Vec<_> = rows.iter().filter_map(|r| r["phenotype"].as_str()).collect();
        assert_eq!(phenotypes, ["Intermediate Metabolizer", "Poor Metabolizer"]);
        for row in rows {
            assert!(
                guidance(&out).iter().any(|g| g["results"]["CYP2C19"] == row["src"]),
                "{row}"
            );
        }
        assert!(notes(&out).contains(OTHER_TEXT), "{}", notes(&out));
    }
    Ok(())
}

/// CPIC gives some results that are not normal the usual-dose text too. Beside a result that changes the dose,
/// that text is not quoted either.
#[tokio::test]
async fn a_usual_dose_text_is_held_back_whatever_result_it_is_for() -> R {
    let usual = "use at standard dose (75 mg/day)";
    let rapid = [result("CYP2C19", "*1/*17", "Rapid Metabolizer", None, "high")];
    let poor = [result("CYP2C19", "*2/*2", "Poor Metabolizer", None, "medium")];
    let normal = [result("CYP2C19", "*1/*1", "Normal Metabolizer", None, "medium")];
    for files in [[&rapid[..], &poor[..]], [&poor[..], &rapid[..]]] {
        let out = check_of("alex", "clopidogrel", "en", &files).await?;
        assert_eq!(quotes(&out, usual).len(), 0, "{}", out["guidance"]);
        assert!(!quotes(&out, "Avoid clopidogrel").is_empty(), "{}", out["guidance"]);
        let rows = pgx_rows(&out, "CYP2C19");
        let held: Vec<_> = rows.iter().filter(|r| r["usual_dose_not_quoted"] == true).collect();
        assert_eq!(held.len(), 1, "{}", out["pgx"]);
        assert_eq!(held[0]["phenotype"], "Rapid Metabolizer");
    }
    // Rapid and Normal lead to it for one population, and only Normal does for the other two.
    let out = check_of("alex", "clopidogrel", "en", &[&rapid[..], &normal[..]]).await?;
    let both = quotes(&out, usual);
    assert_eq!(both.len(), 2, "{}", out["guidance"]);
    assert!(
        both.iter().all(|g| g["population"] == "CVI ACS PCI"),
        "{}",
        out["guidance"]
    );

    // the usual tacrolimus dose is the one for a poor CYP3A5 metabolizer
    let poor = [result("CYP3A5", "*3/*3", "Poor Metabolizer", None, "high")];
    let normal = [result("CYP3A5", "*1/*1", "Normal Metabolizer", None, "medium")];
    let out = check_of("alex", "tacrolimus", "en", &[&poor[..], &normal[..]]).await?;
    assert_eq!(quotes(&out, "Increase starting dose").len(), 1, "{}", out["guidance"]);
    assert_eq!(guidance(&out).len(), 1, "{}", out["guidance"]);
    Ok(())
}

/// With two genes, a result that CPIC cannot read gets the usual text "based on" the other gene. It is held back
/// beside a result that changes the dose.
#[tokio::test]
async fn an_unread_result_of_one_gene_does_not_bring_the_usual_text_back() -> R {
    let tpmt = result("TPMT", "*1/*1", "Normal Metabolizer", None, "high");
    let poor = [
        tpmt.clone(),
        result("NUDT15", "*3/*3", "Poor Metabolizer", None, "medium"),
    ];
    let normal = [tpmt, result("NUDT15", "*1/*1", "Normal Metabolizer", None, "high")];
    let unclear = [result("NUDT15", "*1/*7", "Indeterminate", None, "high")];
    let out = check_of("alex", "azathioprine", "en", &[&poor[..], &unclear[..]]).await?;
    assert_eq!(pgx_rows(&out, "NUDT15").len(), 2, "{}", out["pgx"]);
    assert_eq!(quotes(&out, "nonthiopurine").len(), 1, "{}", out["guidance"]);
    assert_eq!(
        quotes(&out, "with standard starting dose").len(),
        0,
        "{}",
        out["guidance"]
    );
    let out = check_of("alex", "azathioprine", "en", &[&normal[..], &unclear[..]]).await?;
    assert_eq!(
        quotes(&out, "with standard starting dose").len(),
        2,
        "{}",
        out["guidance"]
    );
    Ok(())
}

/// A strong inhibitor counts for each result: the converted text of both is quoted.
#[tokio::test]
async fn an_inhibitor_is_applied_to_each_result() -> R {
    let normal = [result("CYP2D6", "*1/*1", "Normal Metabolizer", Some(2.0), "high")];
    let fast = [result(
        "CYP2D6",
        "*1/*2x2",
        "Ultrarapid Metabolizer",
        Some(3.0),
        "medium",
    )];
    for files in [[&normal[..], &fast[..]], [&fast[..], &normal[..]]] {
        let out = check_taking("alex", "codeine", "en", &files, Some("Paroxetine")).await?;
        let converted = out["phenoconversion"].as_array().cloned().unwrap_or_default();
        assert_eq!(converted.len(), 2, "{}", out["phenoconversion"]);
        assert!(
            converted
                .iter()
                .all(|p| p["computed"] == true && p["functional_phenotype"] == "Poor Metabolizer")
        );
        for row in pgx_rows(&out, "CYP2D6") {
            let own = quotes(&out, "diminished analgesia");
            assert!(
                own.iter().any(|g| g["results"]["CYP2D6"] == row["src"]),
                "{}",
                out["guidance"]
            );
        }
        assert_eq!(
            quotes(&out, "Use codeine label recommended").len(),
            0,
            "{}",
            out["guidance"]
        );
        assert_eq!(quotes(&out, "serious toxicity").len(), 1, "{}", out["guidance"]);
    }
    Ok(())
}

/// A text over two genes that both differ carries the lower confidence of the two results it rests on.
#[tokio::test]
async fn a_text_over_two_disputed_genes_carries_the_lower_confidence() -> R {
    let one = [
        result("CYP2C19", "*2/*2", "Poor Metabolizer", None, "high"),
        result("CYP2D6", "*4/*4", "Poor Metabolizer", Some(0.0), "low"),
    ];
    let two = [
        result("CYP2C19", "*1/*1", "Normal Metabolizer", None, "medium"),
        result("CYP2D6", "*1/*1", "Normal Metabolizer", Some(2.0), "high"),
    ];
    let out = check_of("alex", "amitriptyline", "en", &[&one[..], &two[..]]).await?;
    let confidence = |gene: &str, src: &Value| {
        let row = pgx_rows(&out, gene).into_iter().find(|r| r["src"] == *src);
        let level = row.and_then(|r| r["confidence"].as_str()).unwrap_or_default();
        ["low", "medium", "high"].iter().position(|c| *c == level)
    };
    assert_eq!(
        guidance(&out).len(),
        3,
        "every pair but the normal one: {}",
        out["guidance"]
    );
    for g in guidance(&out) {
        let of = |gene: &str| confidence(gene, &g["results"][gene]);
        let lowest = of("CYP2C19").min(of("CYP2D6"));
        let own = ["low", "medium", "high"].iter().position(|c| g["confidence"] == *c);
        assert!(own.is_some() && own == lowest, "{g}");
    }
    Ok(())
}

/// CPIC has no phenytoin row for an ultrarapid CYP2C9 result, so the text for the positive marker answers without
/// that gene. It names no CYP2C9 result and no confidence of one.
#[tokio::test]
async fn a_marker_text_without_the_disputed_gene_carries_no_confidence_of_it() -> R {
    let one = [
        hla_b_1502(true),
        result("CYP2C9", "*1/*1", "Normal Metabolizer", Some(2.0), "high"),
    ];
    let two = [result("CYP2C9", "*1/*99", "Ultrarapid Metabolizer", None, "low")];
    let out = check_of("alex", "phenytoin", "en", &[&one[..], &two[..]]).await?;
    assert_eq!(pgx_rows(&out, "CYP2C9").len(), 2, "{}", out["pgx"]);
    let marker = pgx_rows(&out, "HLA-B")[0]["src"].clone();
    let alone: Vec<_> = guidance(&out).iter().filter(|g| g["results"].is_null()).collect();
    assert!(!alone.is_empty(), "{}", out["guidance"]);
    for g in alone {
        assert_eq!(
            (&g["based_on"], &g["confidence"]),
            (&json!([marker]), &Value::Null),
            "{g}"
        );
    }
    Ok(())
}

/// The file's own DPWG text for a normal result waits too, and the text for the other result shows.
#[tokio::test]
async fn the_files_own_text_for_a_normal_result_is_held_back() -> R {
    let with_text = |mut fact: Value, text: &str| {
        fact["drug_guidance"] = json!([{"drug": "codeine", "source": "DPWG", "level": "A", "recommendation": text}]);
        [fact]
    };
    let normal = result("CYP2D6", "*1/*1", "Normal Metabolizer", Some(2.0), "high");
    let poor = result("CYP2D6", "*4/*4", "Poor Metabolizer", Some(0.0), "medium");
    let (normal, poor) = (
        with_text(normal, "Made-up text one"),
        with_text(poor, "Made-up text two"),
    );
    for files in [[&normal[..], &poor[..]], [&poor[..], &normal[..]]] {
        let out = check_of("alex", "codeine", "en", &files).await?;
        assert_eq!(quotes(&out, "Made-up text one").len(), 0, "{}", out["guidance"]);
        let shown = quotes(&out, "Made-up text two");
        assert_eq!(shown.len(), 1, "{}", out["guidance"]);
        assert_eq!(shown[0]["results"]["CYP2D6"], pgx_rows(&out, "CYP2D6")[0]["src"]);
    }
    Ok(())
}

/// CPIC has no text for warfarin: the results still show as different, a held-back text of the file is marked,
/// and no note speaks of CPIC texts that lead somewhere.
#[tokio::test]
async fn no_note_compares_cpic_texts_where_there_are_none() -> R {
    let mut normal = result("CYP2C9", "*1/*1", "Normal Metabolizer", Some(2.0), "high");
    normal["drug_guidance"] =
        json!([{"drug": "warfarin", "source": "DPWG", "level": "A", "recommendation": "Made-up text one"}]);
    let poor = [result("CYP2C9", "*3/*3", "Poor Metabolizer", Some(0.0), "medium")];
    let out = check_of("alex", "warfarin", "en", &[&[normal], &poor[..]]).await?;
    let rows = pgx_rows(&out, "CYP2C9");
    assert_eq!(rows.len(), 2, "{}", out["pgx"]);
    assert_eq!(rows[1]["usual_dose_not_quoted"], true, "{}", out["pgx"]);
    assert!(guidance(&out).is_empty(), "{}", out["guidance"]);
    assert!(notes(&out).contains("disagree on CYP2C9"), "{}", notes(&out));
    assert!(
        !notes(&out).contains(SAME_TEXT) && !notes(&out).contains(OTHER_TEXT),
        "{}",
        notes(&out)
    );
    Ok(())
}

/// A withheld result that would have been the answer withholds the gene, and nothing says that a file differs.
#[tokio::test]
async fn a_withheld_winner_withholds_the_gene() -> R {
    let hidden = [pgx_fact(
        "CYP2C19",
        "*2/*2",
        "Poor Metabolizer",
        None,
        "high",
        "sensitive",
    )];
    let seen = [result("CYP2C19", "*1/*1", "Normal Metabolizer", None, "medium")];
    for files in [[&hidden[..], &seen[..]], [&seen[..], &hidden[..]]] {
        let out = check_of("alex", "clopidogrel", "en", &files).await?;
        assert!(pgx_rows(&out, "CYP2C19").is_empty(), "{}", out["pgx"]);
        assert!(guidance(&out).is_empty() && !notes(&out).contains("disagree"), "{out}");
    }
    Ok(())
}

/// A result that the minor rule keeps back changes nothing for a child, whichever file would have won: the drug
/// check answers as if the other file were the only one.
#[tokio::test]
async fn a_childs_withheld_result_changes_nothing() -> R {
    let seen = [result("CYP2C19", "*1/*1", "Normal Metabolizer", None, "medium")];
    let without = check_of("lucia", "clopidogrel", "en", &[&seen[..]]).await?;
    assert_eq!(pgx_rows(&without, "CYP2C19").len(), 1, "{}", without["pgx"]);
    // the source ids differ from one database to the next
    let told = |out: &Value| {
        let texts: Vec<_> = guidance(out).iter().map(|g| [&g["applies_to"], &g["quote"]]).collect();
        let phenotypes: Vec<_> = pgx_rows(out, "CYP2C19")
            .iter()
            .map(|r| r["phenotype"].clone())
            .collect();
        json!([texts, phenotypes, out["not_assessed"], out["limitations"]])
    };
    for confidence in ["high", "low"] {
        let hidden = [pgx_fact(
            "CYP2C19",
            "*2/*2",
            "Poor Metabolizer",
            None,
            confidence,
            "adult_onset",
        )];
        for files in [[&hidden[..], &seen[..]], [&seen[..], &hidden[..]]] {
            let out = check_of("lucia", "clopidogrel", "en", &files).await?;
            assert_eq!(told(&out), told(&without), "{confidence}");
            assert!(
                !out["pgx"].to_string().contains("usual_dose_not_quoted"),
                "{}",
                out["pgx"]
            );
        }
    }
    Ok(())
}

/// Phenytoin reads an HLA marker and CYP2C9 together. When the files disagree on CYP2C9, each text rests on the
/// marker and on the result that changes the dose, never on the usual-dose result.
#[tokio::test]
async fn a_disagreement_beside_an_hla_marker_quotes_only_the_result_that_changes_the_dose() -> R {
    let cyp = |diplotype: &str, phenotype: &str, score: f64, confidence: &str| {
        pgx_fact("CYP2C9", diplotype, phenotype, Some(score), confidence, "normal")
    };
    let normal = [cyp("*1/*1", "Normal Metabolizer", 2.0, "high"), hla_b_1502(false)];
    // CPIC gives a score of 1.5 the usual dose too
    let less = [cyp("*1/*2", "Intermediate Metabolizer", 1.5, "high"), hla_b_1502(false)];
    let poor = [cyp("*3/*3", "Poor Metabolizer", 0.0, "medium")];
    for files in [
        [&normal[..], &poor[..]],
        [&poor[..], &normal[..]],
        [&less[..], &poor[..]],
        [&poor[..], &less[..]],
    ] {
        let out = check_of("alex", "phenytoin", "en", &files).await?;
        let rows = pgx_rows(&out, "CYP2C9");
        assert_eq!(rows.len(), 2, "{}", out["pgx"]);
        let poor = rows.iter().find(|r| r["phenotype"] == "Poor Metabolizer");
        let poor = poor.map(|r| r["src"].clone()).unwrap_or_default();
        assert_eq!(pgx_rows(&out, "HLA-B").len(), 1, "{}", out["pgx"]);
        let guidance = out["guidance"].as_array().cloned().unwrap_or_default();
        assert!(!guidance.is_empty(), "{out}");
        for g in &guidance {
            let based_on = g["based_on"].as_array().cloned().unwrap_or_default();
            assert!(based_on.contains(&poor) && g["results"]["CYP2C9"] == poor, "{g}");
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

/// "Metaboliser" and "metabolizer" are one word. Two files that differ only there give one result with its usual
/// text, whichever file came first and whichever answers, and either spelling finds the CPIC text. A result that
/// really differs is still a disagreement.
#[tokio::test]
async fn another_spelling_of_the_phenotype_is_no_disagreement() -> R {
    let of = |phenotype: &str, confidence: &str| [result("CYP2C19", "*1/*1", phenotype, None, confidence)];
    let texts = |out: &Value| guidance(out).iter().map(|g| g["quote"].clone()).collect::<Vec<_>>();
    let usual = texts(&check_of("alex", "clopidogrel", "en", &[&of("Normal Metabolizer", "high")]).await?);
    assert!(!usual.is_empty());
    let alone = check_of("alex", "clopidogrel", "en", &[&of("Normal Metaboliser", "high")]).await?;
    assert_eq!(texts(&alone), usual, "{alone}");
    for (high, medium) in [
        ("Normal Metabolizer", "Normal Metaboliser"),
        ("Normal Metaboliser", "Normal Metabolizer"),
    ] {
        let (a, b) = (of(high, "high"), of(medium, "medium"));
        for files in [[&a[..], &b[..]], [&b[..], &a[..]]] {
            let out = check_of("alex", "clopidogrel", "en", &files).await?;
            let rows = pgx_rows(&out, "CYP2C19");
            assert_eq!(rows.len(), 1, "{out}");
            assert_eq!(rows[0]["phenotype"], high, "{out}");
            assert!(!notes(&out).contains("disagree"), "{out}");
            assert_eq!(texts(&out), usual, "{out}");
        }
        let poor = [result("CYP2C19", "*2/*2", "Poor Metaboliser", None, "medium")];
        for files in [[&a[..], &poor[..]], [&poor[..], &a[..]]] {
            let out = check_of("alex", "clopidogrel", "en", &files).await?;
            assert_eq!(pgx_rows(&out, "CYP2C19").len(), 2, "{out}");
            assert!(notes(&out).contains("disagree"), "{out}");
            assert_ne!(texts(&out), usual, "{out}");
        }
    }
    Ok(())
}
