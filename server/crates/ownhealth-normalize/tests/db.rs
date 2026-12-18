//! The database tests of `normalize/`: tests/normalize/test_norm_row.py, test_norm_rederive.py and
//! the household-alias cases of test_norm_resolve.py, with the same cases and expectations. Each test
//! runs in its own throwaway database (scripts/test-db.sh) inside one transaction, as the Python
//! `conn` fixture does.

use std::str::FromStr;

use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use ownhealth_core::Error;
use ownhealth_core::acceptance::{DEFAULT_THRESHOLD, MIN_THRESHOLD, auto_accept};
use ownhealth_core::access::create_household;
use ownhealth_core::demo::{Family, create_rivera_family};
use ownhealth_core::documents::{NewDocument, create_document};
use ownhealth_core::observations::{CommitOptions, Committed, ObservationIn, commit_observation};
use ownhealth_core::provenance::{SrcIn, SrcRef};
use ownhealth_core::review::{RouteFact, route_fact};
use ownhealth_core::testing::TestDb;
use ownhealth_normalize::{
    AliasIn, Normalized, ResolveQuery, RowIn, add_alias, derivation_version, normalize_row, rederive, resolve_analyte,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

type R = anyhow::Result<()>;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn when() -> DateTime<FixedOffset> {
    Utc.with_ymd_and_hms(2026, 9, 14, 8, 0, 0)
        .single()
        .unwrap_or_else(|| panic!("date"))
        .fixed_offset()
}

async fn family(conn: &mut PgConnection) -> anyhow::Result<Family> {
    Ok(create_rivera_family(conn, &format!("Rivera {}", ownhealth_core::ids::token_hex(3))).await?)
}

/// A synthetic LabNorte report, one row per line: name, value, unit, range (es locale).
const REPORT: [(&str, &str, &str, &str); 16] = [
    ("Hemoglobina", "14,8", "g/dL", "13,5 - 17,5"),
    ("Plaquetas", "245", "x10^9/L", "150 - 400"),
    ("VCM", "91", "fL", "80 - 100"),
    ("Leucocitos", "6,8", "x10^3/µL", "4,0 - 11,0"),
    ("Glucosa", "92", "mg/dL", "70 - 110"),
    ("Hemoglobina glicada (HbA1c)", "5,6", "%", "4,0 - 5,6"),
    ("Creatinina", "0,98", "mg/dL", "0,70 - 1,20"),
    ("Filtrado glomerular (CKD-EPI 2021)", "92", "mL/min/1.73m2", "> 90"),
    ("TSH", "2,10", "µUI/mL", "0,40 - 4,00"),
    ("T4 libre", "1,2", "ng/dL", "0,90 - 1,70"),
    ("Colesterol LDL", "97", "mg/dL", "< 130"),
    ("Triglicéridos", "88", "mg/dL", "< 150"),
    ("Ferritina", "120", "ng/mL", "30 - 400"),
    ("Vitamina D (25-OH)", "24", "ng/mL", "30 - 100"),
    ("ALT (GPT)", "31", "U/L", "7 - 41"),
    ("Sodio", "141", "mmol/L", "136 - 145"),
];

/// `_row` with its keyword arguments.
#[derive(Default)]
struct Opt<'a> {
    flag: Option<&'a str>,
    lang: Option<&'a str>,
    provider: Option<&'a str>,
    loinc: Option<&'a str>,
    document_id: Option<Uuid>,
    profile: Option<&'a str>,
    pdf: bool,
    at: Option<DateTime<FixedOffset>>,
    precision: ownhealth_core::observations::EffectivePrecision,
}

async fn row_with(
    c: &mut PgConnection,
    f: &Family,
    name: &str,
    value: &str,
    unit: Option<&str>,
    rng: Option<&str>,
    o: Opt<'_>,
) -> anyhow::Result<Normalized> {
    let input = RowIn {
        profile_id: f.profile(o.profile.unwrap_or("alex")),
        printed_name: name,
        printed_value: value,
        printed_unit: unit,
        printed_range: rng,
        printed_flag: o.flag,
        effective_at: o.at.unwrap_or_else(when),
        effective_precision: o.precision,
        lang: o.lang.unwrap_or("es"),
        specimen: None,
        provider: o.provider,
        loinc: o.loinc,
        method: None,
        document_id: o.document_id,
    };
    if o.pdf {
        Ok(ownhealth_normalize::normalize_pdf_row(c, &input).await?)
    } else {
        Ok(normalize_row(c, &input).await?)
    }
}

async fn row(
    c: &mut PgConnection,
    f: &Family,
    name: &str,
    value: &str,
    unit: &str,
    rng: Option<&str>,
) -> anyhow::Result<Normalized> {
    row_with(c, f, name, value, Some(unit), rng, Opt::default()).await
}

fn failed(n: &Normalized) -> Vec<String> {
    let mut v: Vec<String> = n
        .checks
        .iter()
        .filter(|c| !c.ok)
        .filter_map(|c| c.reason.clone())
        .collect();
    v.sort();
    v
}

fn has(n: &Normalized, reason: &str) -> bool {
    failed(n).iter().any(|r| r == reason)
}

async fn commit(c: &mut PgConnection, n: &Normalized, document_id: Option<Uuid>) -> anyhow::Result<Committed> {
    let mut obs = n.observation.clone();
    if document_id.is_some() {
        obs.document_id = document_id;
    }
    Ok(commit_observation(c, &obs, &SrcRef::New(SrcIn::manual(None)), CommitOptions::new("person")).await?)
}

// --------------------------------------------------------------- test_norm_row ----

#[tokio::test]
async fn test_clean_rows_pass_every_check() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    for (name, value, unit, rng) in REPORT {
        let n = row(&mut tx, &f, name, value, unit, Some(rng)).await?;
        assert_eq!(failed(&n), Vec::<String>::new(), "{name}: {:?}", n.checks);
        let o = &n.observation;
        assert!(
            o.loinc.is_some() && o.value_canonical.is_some() && o.unit_canonical.is_some(),
            "{name}"
        );
        assert_eq!(o.derivation_version, derivation_version());
        // truth layer kept as printed
        assert!(o.printed_value == value && o.printed_unit.as_deref() == Some(unit));
    }
    Ok(())
}

#[tokio::test]
async fn test_row_values_are_derived() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let o = row(&mut tx, &f, "Colesterol LDL", "3,4", "mmol/L", Some("< 3,36"))
        .await?
        .observation;
    assert_eq!(
        (
            o.loinc.as_deref(),
            o.alias_group.as_str(),
            o.unit_ucum.as_deref(),
            o.unit_canonical.as_deref()
        ),
        (Some("39469-2"), "ldl_c", Some("mmol/L"), Some("mg/dL"))
    );
    assert_eq!(o.value_canonical.map(|v| v.round_dp(1)), Some(d("131.5")));
    assert_eq!(
        (o.value_num, o.ref_high, o.interpretation.as_deref()),
        (Some(d("3.4")), Some(d("3.36")), Some("H"))
    );
    let vit = row(&mut tx, &f, "Vitamina D (25-OH)", "24", "ng/mL", Some("30 - 100"))
        .await?
        .observation;
    assert_eq!(vit.interpretation.as_deref(), Some("L"));
    Ok(())
}

/// Unit from the next column: every shifted row fails at least one check, none would auto-accept.
/// Rows whose neighbour prints the same unit are not shifted in any visible way and are skipped.
#[tokio::test]
async fn test_column_shift_is_caught_on_every_row() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let (mut missed, mut shifted) = (Vec::new(), 0);
    for (i, (name, value, own, rng)) in REPORT.iter().enumerate() {
        let unit = REPORT[(i + 1) % REPORT.len()].2;
        if unit == *own {
            continue;
        }
        shifted += 1;
        let n = row(&mut tx, &f, name, value, unit, Some(rng)).await?;
        if failed(&n).is_empty() {
            missed.push((name, unit));
        }
    }
    assert!(shifted >= 12 && missed.is_empty(), "{shifted} {missed:?}");
    Ok(())
}

#[tokio::test]
async fn test_shift_to_another_dimension_is_unit_dimension_mismatch() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    for (name, value, unit) in [
        ("Hemoglobina glicada (HbA1c)", "5,6", "mg/dL"), // glucose's unit
        ("TSH", "2,10", "ng/dL"),                        // free T4's unit
        ("Creatinina", "0,98", "mL/min/1.73m2"),         // eGFR's unit
        ("Plaquetas", "245", "fL"),                      // MCV's unit
        ("Ferritina", "120", "U/L"),                     // ALT's unit
        ("Sodio", "141", "%"),
    ] {
        let n = row(&mut tx, &f, name, value, unit, None).await?;
        assert!(has(&n, "unit_dimension_mismatch"), "{name}: {:?}", failed(&n));
        assert!(n.observation.value_canonical.is_none() && n.observation.unit_canonical.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn test_shift_inside_the_same_dimension_is_caught_by_plausibility() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    // vitamin D's unit: also mass/volume
    let n = row(&mut tx, &f, "Colesterol LDL", "97", "ng/mL", Some("< 130")).await?;
    assert!(has(&n, "implausible"));
    Ok(())
}

#[tokio::test]
async fn test_unconvertible_unit() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    // canonical is nmol/L: never converted
    let n = row(&mut tx, &f, "Lipoproteína (a)", "45", "mg/dL", Some("< 30")).await?;
    assert!(has(&n, "unit_unconvertible"));
    assert!(n.observation.value_canonical.is_none() && n.observation.printed_value == "45");
    Ok(())
}

#[tokio::test]
async fn test_flag_mismatch() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let flag = |flag| Opt {
        flag: Some(flag),
        ..Default::default()
    };
    let n = row_with(&mut tx, &f, "Glucosa", "92", Some("mg/dL"), Some("70 - 110"), flag("H")).await?;
    assert!(has(&n, "flag_mismatch"));
    let n = row_with(
        &mut tx,
        &f,
        "Glucosa",
        "120",
        Some("mg/dL"),
        Some("70 - 110"),
        flag("H"),
    )
    .await?;
    assert!(failed(&n).is_empty());
    let hh = row_with(
        &mut tx,
        &f,
        "Potasio",
        "7,1",
        Some("mmol/L"),
        Some("3,5 - 5,1"),
        flag("HH"),
    )
    .await?;
    assert_eq!(hh.observation.interpretation.as_deref(), Some("HH")); // critical only because the lab printed it
    assert!(!has(&hh, "flag_mismatch")); // HH agrees with a value above the range
    let ll = row_with(
        &mut tx,
        &f,
        "Potasio",
        "2,1",
        Some("mmol/L"),
        Some("3,5 - 5,1"),
        flag("LL"),
    )
    .await?;
    assert!(ll.observation.interpretation.as_deref() == Some("LL") && !has(&ll, "flag_mismatch"));
    let n = row_with(
        &mut tx,
        &f,
        "Potasio",
        "4,0",
        Some("mmol/L"),
        Some("3,5 - 5,1"),
        flag("HH"),
    )
    .await?;
    assert!(has(&n, "flag_mismatch"));
    Ok(())
}

#[test]
fn leading_zero_fraction_is_decimal_in_either_locale() {
    for locale in ["en", "es"] {
        for value in ["0,125", "0.125"] {
            for count_unit in [false, true] {
                assert_eq!(
                    ownhealth_normalize::text::parse_number(value, locale, count_unit),
                    (Some(d("0.125")), None),
                    "{value} in {locale} (count unit: {count_unit})"
                );
            }
        }
    }
}

#[tokio::test]
async fn test_separator_and_factor_1000() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let n = row(&mut tx, &f, "Hierro", "162", "mg/dL", Some("60 - 160")).await?; // µg/dL misread as mg/dL
    assert!(
        has(&n, "implausible") && has(&n, "suspect_separator"),
        "{:?}",
        failed(&n)
    );
    let amb = row(&mut tx, &f, "Glucosa", "1.200", "mg/dL", None).await?;
    assert!(has(&amb, "ambiguous_separator"));
    Ok(())
}

#[tokio::test]
async fn test_value_is_range_and_range_parse() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let n = row(&mut tx, &f, "Glucosa", "70 - 110", "mg/dL", Some("70 - 110")).await?;
    assert!(has(&n, "value_is_range"));
    // a value on a bound is common and real (HbA1c 5.6 with 4.0 - 5.6): not a range
    let n = row(&mut tx, &f, "Glucosa", "110", "mg/dL", Some("70 - 110")).await?;
    assert!(failed(&n).is_empty());
    let n = row(&mut tx, &f, "Glucosa", "92", "mg/dL", Some("ver nota")).await?;
    assert!(has(&n, "range_parse"));
    let n = row(&mut tx, &f, "Glucosa", "92", "mg/dL", Some("110 - 70")).await?;
    assert!(has(&n, "range_parse"));
    Ok(())
}

#[tokio::test]
async fn quantitative_text_and_malformed_numbers_require_review_once() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pdf = || Opt {
        pdf: true,
        ..Opt::default()
    };
    for value in [
        "ver nota",
        "ilegible",
        "(cid:41)",
        "---",
        "",
        "Positivo 1/320",
        "Negativo (RS-7)",
        "Negativo",
        "1,2,3",
    ] {
        let n = row_with(&mut tx, &f, "Glucosa", value, Some("mg/dL"), None, pdf()).await?;
        assert_eq!(n.observation.loinc.as_deref(), Some("2345-7"));
        let reason = if value == "1,2,3" {
            "suspect_separator"
        } else {
            "implausible"
        };
        let expected = if value == "Negativo (RS-7)" {
            vec!["flag_mismatch", reason]
        } else {
            vec![reason]
        };
        assert_eq!(failed(&n), expected, "{value:?}: {:?}", n.checks);
        assert_eq!(n.observation.value_text, None, "{value:?}");
        for threshold in [MIN_THRESHOLD, DEFAULT_THRESHOLD] {
            assert!(!auto_accept(1.0, &n.checks, "template_text", "matched", threshold).auto);
        }
    }
    for value in [
        "Positivo 1/320",
        "Negativo (AC-0)",
        "Positivo (RS-7)",
        "Patrón moteado",
        "Patrón homogéneo (AC-1)",
        "AC-4",
        "1/640",
    ] {
        let n = row_with(
            &mut tx,
            &f,
            "Anticuerpos de cribado",
            value,
            None,
            None,
            Opt {
                loinc: Some("16128-1"),
                ..pdf()
            },
        )
        .await?;
        assert_eq!(failed(&n), Vec::<String>::new(), "{value:?}");
        assert_eq!(n.observation.value_text.as_deref(), Some(value));
    }
    for value in ["", "---", "+"] {
        let n = row_with(&mut tx, &f, "Nitritos", value, None, None, pdf()).await?;
        assert_eq!(n.observation.value_text, None, "{value:?}");
        assert_eq!(failed(&n).is_empty(), value == "+", "{value:?}");
    }
    Ok(())
}

#[tokio::test]
async fn test_sex_specific_range_uses_the_profile() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let rng = Some("Hombres: 13,5-17,5 Mujeres: 12,0-16,0");
    let alex = row(&mut tx, &f, "Hemoglobina", "13,0", "g/dL", rng).await?.observation;
    assert_eq!(
        (alex.ref_low, alex.interpretation.as_deref(), alex.ref_applies),
        (Some(d("13.5")), Some("L"), Some(json!({"sex": "male"})))
    );
    let sam = Opt {
        profile: Some("sam"),
        ..Default::default()
    };
    let sam = row_with(&mut tx, &f, "Hemoglobina", "13,0", Some("g/dL"), rng, sam)
        .await?
        .observation;
    assert_eq!(
        (sam.ref_low, sam.interpretation.as_deref()),
        (Some(d("12.0")), Some("N"))
    );
    Ok(())
}

#[tokio::test]
async fn test_unmapped_and_panel_rows() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let lab = Opt {
        provider: Some("LabNorte"),
        ..Default::default()
    };
    let n = row_with(&mut tx, &f, "Índice aterogénico", "3,1", Some(""), Some("< 4,5"), lab).await?;
    assert!(has(&n, "unmapped") && n.observation.alias_group == "indice_aterogenico@labnorte");
    assert!(n.observation.loinc.is_none());
    let p = row_with(&mut tx, &f, "Perfil lipídico", "", None, None, Opt::default()).await?;
    assert!(has(&p, "unmapped"));
    Ok(())
}

#[tokio::test]
async fn test_text_result() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let o = row_with(
        &mut tx,
        &f,
        "Nitritos",
        "Negativo",
        None,
        Some("Negativo"),
        Opt::default(),
    )
    .await?
    .observation;
    assert_eq!(
        (
            o.value_code.as_deref(),
            o.value_text.as_deref(),
            o.interpretation.as_deref(),
            o.loinc.as_deref()
        ),
        (Some("negative"), Some("Negativo"), Some("N"), Some("5802-4"))
    );
    let pos = row_with(
        &mut tx,
        &f,
        "Nitritos",
        "Positivo",
        None,
        Some("Negativo"),
        Opt::default(),
    )
    .await?;
    assert!(pos.observation.interpretation.as_deref() == Some("A") && failed(&pos).is_empty());
    Ok(())
}

#[tokio::test]
async fn test_structured_code_is_kept_and_checked() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let coded = |loinc| Opt {
        loinc: Some(loinc),
        lang: Some("en"),
        ..Default::default()
    };
    let ok = row_with(
        &mut tx,
        &f,
        "LDL Chol Calc (NIH)",
        "97",
        Some("mg/dL"),
        None,
        coded("13457-7"),
    )
    .await?;
    assert!(
        ok.observation.loinc.as_deref() == Some("13457-7") && failed(&ok).is_empty(),
        "{:?}",
        ok.checks
    );
    let bad = row_with(&mut tx, &f, "LDL", "97", Some("mg/dL"), None, coded("99999-9")).await?;
    assert!(has(&bad, "loinc_unknown"));
    let shifted = row_with(&mut tx, &f, "LDL", "2.5", Some("mmol/mol"), None, coded("13457-7")).await?;
    assert!(has(&shifted, "unit_dimension_mismatch"));
    Ok(())
}

/// core-data-18: a code outside the cut never pairs with the group a familiar name suggests. The row
/// stays unmapped with the name's group as a candidate, and says why.
#[tokio::test]
async fn an_unknown_code_never_takes_the_group_of_a_known_name() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let coded = |loinc| Opt {
        loinc: Some(loinc),
        lang: Some("en"),
        ..Default::default()
    };
    let unknown = row_with(&mut tx, &f, "LDL", "97", Some("mg/dL"), None, coded("99999-9")).await?;
    assert!(has(&unknown, "loinc_unknown"));
    assert_ne!(unknown.observation.alias_group, "ldl_c");
    assert!(
        unknown.observation.alias_group.starts_with("ldl"),
        "{}",
        unknown.observation.alias_group
    );
    assert_ne!(unknown.observation.loinc.as_deref(), Some("2089-1"));
    assert_eq!(unknown.observation.value_canonical, None);
    let mut collision = row_with(&mut tx, &f, "Glucose", "97", Some("mg/dL"), None, coded("99999-9")).await?;
    assert_ne!(collision.observation.alias_group, "glucose");
    assert_eq!(collision.observation.value_canonical, None);
    // A manual entry retains the explicit code alongside the unmapped group.
    collision.observation.loinc = Some("99999-9".into());
    commit(&mut tx, &collision, None).await?;
    assert_eq!(rederive(&mut tx, Some(f.profile("alex")), None).await?, 0);
    // a known code that matches the name keeps both
    let known = row_with(&mut tx, &f, "LDL", "97", Some("mg/dL"), None, coded("2089-1")).await?;
    assert_eq!(known.observation.alias_group, "ldl_c");
    // an unfamiliar name with a code outside the cut is unmapped as before
    let odd = row_with(
        &mut tx,
        &f,
        "Synthetic marker Q",
        "4",
        Some("mg/dL"),
        None,
        coded("99998-1"),
    )
    .await?;
    assert!(has(&odd, "loinc_unknown"));
    assert!(!odd.observation.alias_group.contains("ldl"));
    Ok(())
}

#[tokio::test]
async fn test_duplicate_and_conflict() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let first = row(&mut tx, &f, "Colesterol LDL", "97", "mg/dL", Some("< 130")).await?;
    commit(&mut tx, &first, None).await?;
    // 2.51 mmol/L is 97.06 mg/dL: not equal
    let same = row(&mut tx, &f, "Colesterol LDL", "2,51", "mmol/L", Some("< 3,36")).await?;
    assert!(has(&same, "conflict"));
    let en = Opt {
        lang: Some("en"),
        ..Default::default()
    };
    let dup = row_with(&mut tx, &f, "LDL-C", "97", Some("mg/dL"), Some("<130"), en).await?;
    assert!(has(&dup, "duplicate"));
    Ok(())
}

#[tokio::test]
async fn test_clean_row_auto_accepts_through_route_fact() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let src = SrcIn::manual(None);
    let n = row(&mut tx, &f, "Colesterol LDL", "97", "mg/dL", Some("< 130")).await?;
    let res = route_fact(
        &mut tx,
        RouteFact::new(
            &n.observation,
            ownhealth_core::observations::EffectivePrecision::Unspecified,
            &src,
            &n.checks,
            0.99,
            "structured_valid",
            "matched",
        ),
    )
    .await?;
    assert_eq!(res.state, "auto_accepted");
    let shifted = row(
        &mut tx,
        &f,
        "Hemoglobina glicada (HbA1c)",
        "5,6",
        "mg/dL",
        Some("4,0 - 5,6"),
    )
    .await?;
    let res = route_fact(
        &mut tx,
        RouteFact::new(
            &shifted.observation,
            ownhealth_core::observations::EffectivePrecision::Unspecified,
            &src,
            &shifted.checks,
            0.99,
            "structured_valid",
            "matched",
        ),
    )
    .await?;
    assert!(res.state == "in_review" && res.reasons.iter().any(|r| r == "unit_dimension_mismatch"));
    Ok(())
}

#[tokio::test]
async fn a_titre_in_a_quantitative_glucose_row_goes_to_review() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let src = SrcIn::manual(None);
    let n = row(&mut tx, &f, "Glucosa", "1:23", "mg/dL", Some("70 - 110")).await?;
    assert!(n.observation.value_num.is_none());
    let res = route_fact(
        &mut tx,
        RouteFact::new(
            &n.observation,
            ownhealth_core::observations::EffectivePrecision::Unspecified,
            &src,
            &n.checks,
            0.99,
            "structured_valid",
            "matched",
        ),
    )
    .await?;
    assert_eq!(res.state, "in_review");
    assert!(res.reasons.iter().any(|reason| reason == "implausible"));
    Ok(())
}

#[tokio::test]
async fn test_a_partial_name_and_a_text_on_a_quantity_go_to_review() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let part = row(&mut tx, &f, "Cortisol (tarde)", "12", "ug/dL", Some("5 - 25")).await?;
    assert!(has(&part, "unmapped"));
    // serum glucose has no ordinal code
    let neg = row_with(&mut tx, &f, "Glucosa", "Negativo", None, None, Opt::default()).await?;
    assert!(has(&neg, "implausible"));
    let strip = row_with(
        &mut tx,
        &f,
        "Proteínas en orina",
        "Negativo",
        None,
        Some("Negativo"),
        Opt::default(),
    )
    .await?;
    assert!(failed(&strip).is_empty() && strip.observation.loinc.as_deref() == Some("20454-5"));
    Ok(())
}

/// A direct and a Friedewald LDL never merge; `<5` beside `5` is a conflict, not one fact.
#[tokio::test]
async fn test_duplicate_needs_the_same_method_and_comparator() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let calc = row(&mut tx, &f, "Colesterol LDL (calculado)", "97", "mg/dL", Some("< 130")).await?;
    commit(&mut tx, &calc, None).await?;
    let direct = row(&mut tx, &f, "Colesterol LDL directo", "97", "mg/dL", Some("< 130")).await?;
    assert_eq!(direct.observation.method.as_deref(), Some("direct"));
    assert!(!has(&direct, "duplicate") && !has(&direct, "conflict"));
    let pcr = row(&mut tx, &f, "PCR", "5", "mg/L", Some("< 5")).await?;
    commit(&mut tx, &pcr, None).await?;
    let censored = row(&mut tx, &f, "PCR", "<5", "mg/L", Some("< 5")).await?;
    assert!(has(&censored, "conflict") && !has(&censored, "duplicate"));
    Ok(())
}

/// core-data-14: a duplicate is one collection, not a 24-hour window, and two quantities are equal
/// only on one scale.
#[tokio::test]
async fn a_duplicate_is_the_same_collection_and_the_same_quantity() -> R {
    use ownhealth_core::observations::EffectivePrecision;
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let at = |day: u32, hour: u32| {
        Some(
            Utc.with_ymd_and_hms(2026, 9, day, hour, 0, 0)
                .single()
                .unwrap_or_else(|| panic!("date"))
                .fixed_offset(),
        )
    };
    let timed = |when| Opt {
        at: when,
        precision: EffectivePrecision::Exact,
        ..Default::default()
    };
    let dated = |when| Opt {
        precision: EffectivePrecision::Date,
        ..timed(when)
    };
    // Monday at midnight, then the same value on Tuesday at midnight: two days
    let monday = row_with(&mut tx, &f, "Glucosa", "92", Some("mg/dL"), None, dated(at(14, 0))).await?;
    let mut date_options = CommitOptions::new("person");
    date_options.effective_precision = EffectivePrecision::Date;
    commit_observation(
        &mut tx,
        &monday.observation,
        &SrcRef::New(SrcIn::manual(None)),
        date_options,
    )
    .await?;
    let tuesday = row_with(&mut tx, &f, "Glucosa", "92", Some("mg/dL"), None, dated(at(15, 0))).await?;
    assert!(
        !has(&tuesday, "duplicate") && !has(&tuesday, "conflict"),
        "{:?}",
        failed(&tuesday)
    );
    let monday_again = row_with(&mut tx, &f, "Glucosa", "92", Some("mg/dL"), None, dated(at(14, 0))).await?;
    assert!(has(&monday_again, "duplicate"));

    let equivalent = row_with(&mut tx, &f, "Glucosa", "0,92", Some("g/L"), None, dated(at(14, 0))).await?;
    assert!(has(&equivalent, "duplicate"), "{:?}", failed(&equivalent));
    // two timed draws on one day are two collections
    let morning = row_with(&mut tx, &f, "Insulina", "9", Some("µUI/mL"), None, timed(at(16, 8))).await?;
    let mut options = CommitOptions::new("person");
    options.effective_precision = EffectivePrecision::Exact;
    commit_observation(
        &mut tx,
        &morning.observation,
        &SrcRef::New(SrcIn::manual(None)),
        options,
    )
    .await?;
    let evening = row_with(&mut tx, &f, "Insulina", "9", Some("µUI/mL"), None, timed(at(16, 19))).await?;
    assert!(
        !has(&evening, "duplicate") && !has(&evening, "conflict"),
        "{:?}",
        failed(&evening)
    );

    let midnight = row_with(&mut tx, &f, "Insulina", "9", Some("µUI/mL"), None, timed(at(16, 0))).await?;
    assert!(!has(&midnight, "duplicate") && !has(&midnight, "conflict"));
    // Lp(a) in nmol/L and in mg/dL never convert: equal digits are not one value
    let molar = row_with(&mut tx, &f, "Lp(a)", "45", Some("nmol/L"), None, timed(at(17, 0))).await?;
    commit(&mut tx, &molar, None).await?;
    let mass = row_with(&mut tx, &f, "Lp(a)", "45", Some("mg/dL"), None, timed(at(17, 0))).await?;
    assert!(!has(&mass, "duplicate"), "{:?}", failed(&mass));
    assert!(has(&mass, "conflict"), "{:?}", failed(&mass));
    // the same unit and digits are one value
    let again = row_with(&mut tx, &f, "Lp(a)", "45", Some("nmol/L"), None, timed(at(17, 0))).await?;
    assert!(has(&again, "duplicate"));
    Ok(())
}

/// The same value for Glucosa at `at` with `precision`, checked against what is stored.
async fn glucose_at(
    c: &mut PgConnection,
    f: &Family,
    at: DateTime<FixedOffset>,
    precision: ownhealth_core::observations::EffectivePrecision,
) -> anyhow::Result<Normalized> {
    let o = Opt {
        at: Some(at),
        precision,
        ..Default::default()
    };
    row_with(c, f, "Glucosa", "92", Some("mg/dL"), None, o).await
}

/// Stores that Glucosa value at `at` with `precision`.
async fn store_glucose(
    c: &mut PgConnection,
    f: &Family,
    at: DateTime<FixedOffset>,
    precision: ownhealth_core::observations::EffectivePrecision,
) -> anyhow::Result<()> {
    let n = glucose_at(c, f, at, precision).await?;
    let mut options = CommitOptions::new("person");
    options.effective_precision = precision;
    commit_observation(c, &n.observation, &SrcRef::New(SrcIn::manual(None)), options).await?;
    Ok(())
}

/// A row stored or arriving without its own precision ('unspecified') has no zone, so no day rule is
/// right for it. It matches exactly as on main: when the two instants are at most 24 hours apart. The
/// session runs in a zone that falls back on 2026-11-01, where `interval '1 day'` is 25 hours.
#[tokio::test]
async fn a_legacy_row_matches_exactly_as_on_main() -> R {
    use ownhealth_core::observations::EffectivePrecision::{Date, Exact, Unspecified};
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    sqlx::query("set local time zone 'America/New_York'")
        .execute(&mut *tx)
        .await?;
    let f = family(&mut tx).await?;
    let ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    let mut cases = Vec::new();
    let stored = [
        // a legacy date-only row sits at 00:00 or 12:00 UTC
        ("2026-09-14T00:00:00Z", Unspecified),
        ("2026-09-14T12:00:00Z", Unspecified),
        ("2026-09-14T08:30:00Z", Unspecified),
        ("2026-09-14T08:30:00+02:00", Exact),
        ("2026-09-14T00:00:00Z", Date),
    ];
    let walls = [
        "2026-09-13T20:00:00",
        "2026-09-14T00:00:00",
        "2026-09-14T08:30:00",
        "2026-09-14T23:30:00",
        "2026-09-15T08:30:00",
        "2026-09-15T23:00:00",
    ];
    for (at, stored_precision) in stored {
        let incoming = if stored_precision == Unspecified {
            vec![Unspecified, Exact, Date]
        } else {
            vec![Unspecified]
        };
        for wall in walls {
            for hours in [-11, -5, 0, 9, 14] {
                let offset = FixedOffset::east_opt(hours * 3600).unwrap_or_else(|| panic!("offset"));
                let local = chrono::NaiveDateTime::parse_from_str(wall, "%Y-%m-%dT%H:%M:%S")?;
                let when = local
                    .and_local_timezone(offset)
                    .single()
                    .unwrap_or_else(|| panic!("time"));
                for &precision in &incoming {
                    cases.push((ts(at), stored_precision, when, precision));
                }
            }
        }
    }
    // DST fall-back in the session zone: exactly 24 hours matches, 24.5 hours does not
    for incoming in ["2026-11-02T04:30:00Z", "2026-11-02T05:00:00Z"] {
        cases.push((ts("2026-11-01T04:30:00Z"), Unspecified, ts(incoming), Exact));
    }
    let (mut matched, mut apart) = (0, 0);
    for (stored_at, stored_precision, at, precision) in cases {
        let mut sp = sqlx::Connection::begin(&mut *tx).await?;
        store_glucose(&mut sp, &f, stored_at, stored_precision).await?;
        let n = glucose_at(&mut sp, &f, at, precision).await?;
        let main = (at - stored_at).num_seconds().abs() <= 24 * 3600;
        let case = format!("{stored_at} {stored_precision:?} against {at} {precision:?}");
        if main {
            assert!(has(&n, "duplicate"), "{case}: {:?}", failed(&n));
            matched += 1;
        } else {
            assert!(
                !has(&n, "duplicate") && !has(&n, "conflict"),
                "{case}: {:?}",
                failed(&n)
            );
            apart += 1;
        }
        sp.rollback().await?;
    }
    assert!(matched > 0 && apart > 0, "{matched} matched, {apart} apart");
    Ok(())
}

/// A timed PDF prints its time without a zone and is stored as exact at +00:00. A FHIR draw at the same
/// wall-clock time with a real offset is the same collection, either way round. Another time that day
/// is another collection.
#[tokio::test]
async fn a_timed_pdf_matches_a_fhir_draw_at_the_same_wall_clock() -> R {
    use ownhealth_core::observations::EffectivePrecision::Exact;
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    for (stored, incoming, same) in [
        ("2026-09-14T08:30:00Z", "2026-09-14T08:30:00+01:00", true),
        ("2026-09-14T08:30:00+01:00", "2026-09-14T08:30:00Z", true),
        ("2026-09-14T08:30:00-05:00", "2026-09-14T13:30:00Z", true),
        ("2026-09-14T08:30:00Z", "2026-09-14T19:00:00+01:00", false),
    ] {
        let mut sp = sqlx::Connection::begin(&mut *tx).await?;
        store_glucose(&mut sp, &f, ts(stored), Exact).await?;
        let n = glucose_at(&mut sp, &f, ts(incoming), Exact).await?;
        if same {
            assert!(has(&n, "duplicate"), "{stored} against {incoming}: {:?}", failed(&n));
        } else {
            assert!(
                !has(&n, "duplicate") && !has(&n, "conflict"),
                "{stored} against {incoming}: {:?}",
                failed(&n)
            );
        }
        sp.rollback().await?;
    }
    Ok(())
}

/// Stores Glucosa at each `stored` time and checks the same value at the `incoming` time against it:
/// `same` says whether the two are one collection (a duplicate) or two (neither duplicate nor conflict).
async fn same_collection_cases(
    c: &mut PgConnection,
    f: &Family,
    cases: &[(
        &str,
        ownhealth_core::observations::EffectivePrecision,
        &str,
        ownhealth_core::observations::EffectivePrecision,
        bool,
    )],
) -> R {
    let ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    for &(stored, stored_precision, incoming, precision, same) in cases {
        let mut sp = sqlx::Connection::begin(&mut *c).await?;
        store_glucose(&mut sp, f, ts(stored), stored_precision).await?;
        let n = glucose_at(&mut sp, f, ts(incoming), precision).await?;
        let case = format!("{stored} {stored_precision:?} against {incoming} {precision:?}");
        if same {
            assert!(has(&n, "duplicate"), "{case}: {:?}", failed(&n));
        } else {
            assert!(
                !has(&n, "duplicate") && !has(&n, "conflict"),
                "{case}: {:?}",
                failed(&n)
            );
        }
        sp.rollback().await?;
    }
    Ok(())
}

/// Two exact times that both carry a real, non-zero zone are one collection only at the same instant.
/// The same wall clock at two zones is two draws hours apart: the fall-back hour of a zone that leaves
/// daylight saving (01:30 at -04:00 and at -05:00), and two zones on one morning. The same wall clock
/// on another day is another collection too.
#[tokio::test]
async fn exact_times_in_real_zones_match_only_at_the_same_instant() -> R {
    use ownhealth_core::observations::EffectivePrecision::Exact;
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    same_collection_cases(
        &mut tx,
        &f,
        &[
            // control: one instant written in two zones
            (
                "2026-09-14T08:30:00+02:00",
                Exact,
                "2026-09-14T01:30:00-05:00",
                Exact,
                true,
            ),
            // the fall-back hour, one hour apart
            (
                "2026-11-01T01:30:00-04:00",
                Exact,
                "2026-11-01T01:30:00-05:00",
                Exact,
                false,
            ),
            (
                "2026-11-01T01:30:00-05:00",
                Exact,
                "2026-11-01T01:30:00-04:00",
                Exact,
                false,
            ),
            // two zones, seven hours apart
            (
                "2026-09-14T08:30:00+02:00",
                Exact,
                "2026-09-14T08:30:00-05:00",
                Exact,
                false,
            ),
            (
                "2026-09-14T08:30:00-05:00",
                Exact,
                "2026-09-14T08:30:00+02:00",
                Exact,
                false,
            ),
            // the same wall clock on two days, with and without a zoneless side
            (
                "2026-09-14T08:30:00+02:00",
                Exact,
                "2026-09-15T08:30:00+02:00",
                Exact,
                false,
            ),
            ("2026-09-14T08:30:00Z", Exact, "2026-09-15T08:30:00+01:00", Exact, false),
            ("2026-09-15T08:30:00+01:00", Exact, "2026-09-14T08:30:00Z", Exact, false),
        ],
    )
    .await
}

/// An exact time and a date match on the exact time's own local day, not its UTC day: 23:30 at -05:00
/// is still the 14th although it is the 15th in UTC, and 00:30 at +02:00 is the 15th although it is the
/// 14th in UTC.
#[tokio::test]
async fn an_exact_time_matches_a_date_on_its_own_local_day() -> R {
    use ownhealth_core::observations::EffectivePrecision::{Date, Exact};
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    same_collection_cases(
        &mut tx,
        &f,
        &[
            ("2026-09-14T23:30:00-05:00", Exact, "2026-09-14T00:00:00Z", Date, true),
            ("2026-09-14T23:30:00-05:00", Exact, "2026-09-15T00:00:00Z", Date, false),
            ("2026-09-15T00:30:00+02:00", Exact, "2026-09-15T00:00:00Z", Date, true),
            ("2026-09-15T00:30:00+02:00", Exact, "2026-09-14T00:00:00Z", Date, false),
            ("2026-09-14T00:00:00Z", Date, "2026-09-14T23:30:00-05:00", Exact, true),
            ("2026-09-15T00:00:00Z", Date, "2026-09-14T23:30:00-05:00", Exact, false),
            ("2026-09-15T00:00:00Z", Date, "2026-09-15T00:30:00+02:00", Exact, true),
            ("2026-09-14T00:00:00Z", Date, "2026-09-15T00:30:00+02:00", Exact, false),
        ],
    )
    .await
}

async fn document(c: &mut PgConnection, f: &Family, data: u8) -> anyhow::Result<Uuid> {
    let sha = format!("{data:064x}");
    let mut doc = NewDocument::upload(f.household_id, Some(f.profile("alex")), &sha, "application/pdf", 1);
    doc.filename = Some("r.pdf");
    Ok(create_document(c, &doc).await?.id)
}

#[tokio::test]
async fn test_rows_of_one_source_are_never_duplicates() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let doc = document(&mut tx, &f, b'1').await?;
    let first = row(&mut tx, &f, "Glucosa", "92", "mg/dL", Some("70 - 110")).await?;
    commit(&mut tx, &first, Some(doc)).await?;
    let same_doc = Opt {
        document_id: Some(doc),
        ..Default::default()
    };
    let again = row_with(&mut tx, &f, "Glucosa", "92", Some("mg/dL"), Some("70 - 110"), same_doc).await?;
    assert!(!has(&again, "duplicate"));
    let other_doc = Opt {
        document_id: Some(document(&mut tx, &f, b'2').await?),
        ..Default::default()
    };
    let other = row_with(&mut tx, &f, "Glucosa", "92", Some("mg/dL"), Some("70 - 110"), other_doc).await?;
    assert!(has(&other, "duplicate"));
    Ok(())
}

// ------------------------------------------- test_norm_resolve (household aliases) ----

async fn resolve(
    c: &mut PgConnection,
    name: &str,
    unit: &str,
    household_id: Option<Uuid>,
) -> anyhow::Result<(String, Option<String>)> {
    let q = ResolveQuery {
        lang: "es",
        unit: Some(unit),
        household_id,
        ..Default::default()
    };
    let r = resolve_analyte(Some(c), name, &q).await?;
    Ok((r.alias_group, r.loinc))
}

fn alias<'a>(household_id: Uuid, alias: &'a str, alias_group: &'a str, loinc: Option<&'a str>) -> AliasIn<'a> {
    AliasIn {
        household_id,
        alias,
        alias_group,
        lang: Some("es"),
        loinc,
        ..Default::default()
    }
}

#[tokio::test]
async fn test_household_alias_resolves_only_in_its_household() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let hh = Some(f.household_id);
    assert_eq!(resolve(&mut tx, "Coles LDL hoja", "mg/dL", hh).await?.1, None);
    add_alias(&mut tx, &alias(f.household_id, "Coles LDL hoja", "ldl_c", None)).await?;
    // no method named: the method-agnostic code
    assert_eq!(
        resolve(&mut tx, "Coles LDL hoja", "mg/dL", hh).await?,
        ("ldl_c".into(), Some("2089-1".into()))
    );
    add_alias(
        &mut tx,
        &alias(f.household_id, "Coles LDL hoja", "ldl_c", Some("13457-7")),
    )
    .await?;
    // the alias code says calculated; the unit says molar
    assert_eq!(
        resolve(&mut tx, "Coles LDL hoja", "mmol/L", hh).await?,
        ("ldl_c".into(), Some("39469-2".into()))
    );
    assert_eq!(resolve(&mut tx, "Coles LDL hoja", "mg/dL", None).await?.1, None);
    let stranger = create_household(&mut tx, "Ortega (other household)").await?;
    assert_eq!(
        resolve(&mut tx, "Coles LDL hoja", "mg/dL", Some(stranger)).await?.1,
        None
    );
    Ok(())
}

/// A household alias saved to a direct-LDL code keeps its method when the unit carries a `(calc)`
/// note: the alias covers every row with that name, and the note is the last choice.
#[tokio::test]
async fn a_household_alias_method_beats_a_note_in_the_unit() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    add_alias(
        &mut tx,
        &alias(f.household_id, "Coles LDL casa", "ldl_c", Some("18262-6")),
    )
    .await?;
    let q = ResolveQuery {
        lang: "es",
        unit: Some("mg/dL (calc)"),
        household_id: Some(f.household_id),
        ..Default::default()
    };
    let r = resolve_analyte(Some(&mut *tx), "Coles LDL casa", &q).await?;
    assert_eq!(
        (r.alias_group.as_str(), r.loinc.as_deref(), r.method.as_deref()),
        ("ldl_c", Some("18262-6"), Some("direct"))
    );
    Ok(())
}

/// A method the unit note implied is not the source's method. Re-derivation reads the note again as
/// the last choice, so a household alias saved later governs stored rows as it governs a new import.
#[tokio::test]
async fn rederive_reads_a_noted_method_after_an_alias_saved_since() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let alex = f.profile("alex");
    let old = commit_row(&mut tx, &f, "LDL", "97", "mg/dL (calc)", "< 130").await?;
    let code_and_method =
        "select loinc, method from observation where status = 'current' and (id = $1 or supersedes = $1)";
    let stored = observation(&mut tx, code_and_method, old.id).await?;
    assert_eq!(
        (
            stored.try_get::<Option<String>, _>("loinc")?,
            stored.try_get::<Option<String>, _>("method")?
        ),
        (Some("13457-7".into()), Some("calculated".into()))
    );
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 0);
    // No language on the alias: re-derivation reads a row with no document in English, so an alias
    // saved for one language would lose to the curated `LDL` row of the other.
    let saved = AliasIn {
        lang: None,
        ..alias(f.household_id, "LDL", "ldl_c", Some("18262-6"))
    };
    add_alias(&mut tx, &saved).await?;
    let fresh = resolve_analyte(
        Some(&mut *tx),
        "LDL",
        &ResolveQuery {
            lang: "es",
            unit: Some("mg/dL (calc)"),
            household_id: Some(f.household_id),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        (fresh.loinc.as_deref(), fresh.method.as_deref()),
        (Some("18262-6"), Some("direct"))
    );
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 1);
    let replayed = observation(&mut tx, code_and_method, old.id).await?;
    assert_eq!(
        (
            replayed.try_get::<Option<String>, _>("loinc")?,
            replayed.try_get::<Option<String>, _>("method")?
        ),
        (Some("18262-6".into()), Some("direct".into()))
    );
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 0);
    Ok(())
}

/// core-data-10: an alias saved for a unit or a specimen applies only to rows on that unit and
/// specimen, whatever order the aliases were saved in.
#[tokio::test]
async fn a_household_alias_keeps_its_unit_and_specimen() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let other = create_household(&mut tx, "Ortega (synthetic)").await?;
    let constrained = |household_id, group, unit| AliasIn {
        unit: Some(unit),
        ..alias(household_id, "Synth ABX", group, None)
    };
    // the same abbreviation, two groups of one dimension, saved in both orders
    for (hh, order) in [(f.household_id, ["mg/dL", "g/L"]), (other, ["g/L", "mg/dL"])] {
        for unit in order {
            let group = if unit == "mg/dL" { "glucose" } else { "total_protein" };
            add_alias(&mut tx, &constrained(hh, group, unit)).await?;
        }
        assert_eq!(resolve(&mut tx, "Synth ABX", "mg/dL", Some(hh)).await?.0, "glucose");
        assert_eq!(resolve(&mut tx, "Synth ABX", "g/L", Some(hh)).await?.0, "total_protein");
        let (group, _) = resolve(&mut tx, "Synth ABX", "mmol/L", Some(hh)).await?;
        assert!(group != "glucose" && group != "total_protein", "{group}");
    }
    // a specimen constraint: a row on another specimen, or one that names none, is not covered
    add_alias(
        &mut tx,
        &AliasIn {
            specimen: Some("Ser/Plas"),
            ..alias(f.household_id, "Synth SPX", "glucose", None)
        },
    )
    .await?;
    let on = |specimen| ResolveQuery {
        lang: "es",
        unit: Some("mg/dL"),
        specimen,
        household_id: Some(f.household_id),
        ..Default::default()
    };
    assert_eq!(
        resolve_analyte(Some(&mut tx), "Synth SPX", &on(Some("suero")))
            .await?
            .alias_group,
        "glucose"
    );
    assert_ne!(
        resolve_analyte(Some(&mut tx), "Synth SPX", &on(Some("orina")))
            .await?
            .alias_group,
        "glucose"
    );
    assert_ne!(
        resolve_analyte(Some(&mut tx), "Synth SPX", &on(None))
            .await?
            .alias_group,
        "glucose"
    );
    Ok(())
}

/// The query's language picks between household aliases that tie on everything else; aliases that
/// still tie after it name no group.
#[tokio::test]
async fn the_query_language_breaks_an_alias_tie() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let in_lang = |lang, group| AliasIn {
        lang,
        ..alias(f.household_id, "Synth LGX", group, None)
    };
    add_alias(&mut tx, &in_lang(Some("en"), "glucose")).await?;
    add_alias(&mut tx, &in_lang(Some("es"), "total_protein")).await?;
    let query = |lang| ResolveQuery {
        lang,
        unit: Some("mg/dL"),
        household_id: Some(f.household_id),
        ..Default::default()
    };
    let en = resolve_analyte(Some(&mut tx), "Synth LGX", &query("en")).await?;
    assert_eq!(en.alias_group, "glucose");
    let es = resolve_analyte(Some(&mut tx), "Synth LGX", &query("es")).await?;
    assert_eq!(es.alias_group, "total_protein");
    // an alias with no language fits every query: it ties with the English one
    add_alias(&mut tx, &in_lang(None, "albumin")).await?;
    let en = resolve_analyte(Some(&mut tx), "Synth LGX", &query("en")).await?;
    assert!(en.candidates.is_empty(), "{:?}", en.candidates);
    Ok(())
}

/// core-data-23: an alias saved for one profile resolves only for that profile; a shared one
/// resolves for every profile of the household.
#[tokio::test]
async fn a_profile_alias_stays_with_its_profile() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let for_profile = |who| ResolveQuery {
        lang: "es",
        unit: Some("mg/dL"),
        household_id: Some(f.household_id),
        profile_id: Some(f.profile(who)),
        ..Default::default()
    };
    add_alias(
        &mut tx,
        &AliasIn {
            profile_id: Some(f.profile("lucia")),
            ..alias(f.household_id, "Synth KDX", "glucose", None)
        },
    )
    .await?;
    let lucia = resolve_analyte(Some(&mut tx), "Synth KDX", &for_profile("lucia")).await?;
    assert_eq!(lucia.alias_group, "glucose");
    let alex = resolve_analyte(Some(&mut tx), "Synth KDX", &for_profile("alex")).await?;
    assert_ne!(alex.alias_group, "glucose");
    // the profile's own alias wins over a shared one with the same constraints
    add_alias(&mut tx, &alias(f.household_id, "Synth KDX", "total_protein", None)).await?;
    let lucia = resolve_analyte(Some(&mut tx), "Synth KDX", &for_profile("lucia")).await?;
    assert_eq!(lucia.alias_group, "glucose");
    let alex = resolve_analyte(Some(&mut tx), "Synth KDX", &for_profile("alex")).await?;
    assert_eq!(alex.alias_group, "total_protein");
    Ok(())
}

#[tokio::test]
async fn test_add_alias_validates() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let hh = f.household_id;
    for a in [
        alias(hh, "x", "no_such_group", None),
        alias(hh, "Perfil lipídico", "ldl_c", None),
        alias(hh, "x", "ldl_c", Some("2345-7")),
    ] {
        let e = add_alias(&mut tx, &a).await;
        assert!(matches!(e, Err(Error::Invalid(_))), "{}: {e:?}", a.alias);
    }
    Ok(())
}

// ---------------------------------------------------------- test_norm_rederive ----

async fn commit_row(
    c: &mut PgConnection,
    f: &Family,
    name: &str,
    value: &str,
    unit: &str,
    rng: &str,
) -> anyhow::Result<Committed> {
    let n = row(c, f, name, value, unit, Some(rng)).await?;
    commit(c, &n, None).await
}

async fn observation(c: &mut PgConnection, sql: &str, id: Uuid) -> anyhow::Result<sqlx::postgres::PgRow> {
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql)).bind(id).fetch_one(c).await?)
}

#[tokio::test]
async fn test_new_alias_relinks_history_once() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let alex = f.profile("alex");
    let old = commit_row(&mut tx, &f, "Coles LDL calc.", "97", "mg/dL", "< 130").await?;
    let keep = commit_row(&mut tx, &f, "Ferritina", "120", "ng/mL", "30 - 400").await?;
    let r = observation(
        &mut tx,
        "select alias_group, loinc from observation where id = $1",
        old.id,
    )
    .await?;
    assert_eq!(r.try_get::<Option<String>, _>("loinc")?, None);
    assert_eq!(r.try_get::<String, _>("alias_group")?, "coles_ldl_calc");
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 0); // nothing changed yet

    add_alias(
        &mut tx,
        &alias(f.household_id, "Coles LDL calc.", "ldl_c", Some("13457-7")),
    )
    .await?;
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 1);

    let cols = "status, printed_name, printed_value, printed_unit, printed_ref_range, value_num, src_id, accepted_by, \
                effective_at, alias_group, loinc, value_canonical, derivation_version";
    let before = observation(
        &mut tx,
        &format!("select {cols} from observation where id = $1"),
        old.id,
    )
    .await?;
    let after = observation(
        &mut tx,
        &format!("select {cols} from observation where supersedes = $1"),
        old.id,
    )
    .await?;
    assert_eq!(before.try_get::<String, _>("status")?, "superseded");
    assert_eq!(after.try_get::<String, _>("status")?, "current");
    assert_eq!(after.try_get::<String, _>("alias_group")?, "ldl_c");
    assert_eq!(after.try_get::<Option<String>, _>("loinc")?.as_deref(), Some("13457-7"));
    assert_eq!(after.try_get::<Option<Decimal>, _>("value_canonical")?, Some(d("97")));
    for col in ["printed_name", "printed_value", "src_id", "accepted_by"] {
        assert_eq!(
            after.try_get::<String, _>(col)?,
            before.try_get::<String, _>(col)?,
            "{col}"
        );
    }
    for col in ["printed_unit", "printed_ref_range"] {
        assert_eq!(
            after.try_get::<Option<String>, _>(col)?,
            before.try_get::<Option<String>, _>(col)?,
            "{col}"
        );
    }
    assert_eq!(
        after.try_get::<Option<Decimal>, _>("value_num")?,
        before.try_get::<Option<Decimal>, _>("value_num")?
    );
    assert_eq!(
        after.try_get::<DateTime<Utc>, _>("effective_at")?,
        before.try_get::<DateTime<Utc>, _>("effective_at")?
    );
    assert_eq!(after.try_get::<String, _>("derivation_version")?, derivation_version());
    let kept = observation(&mut tx, "select status from observation where id = $1", keep.id).await?;
    assert_eq!(kept.try_get::<String, _>("status")?, "current");

    let payload: Value =
        sqlx::query_scalar("select payload from review_item where kind = 'rederive_diff' and profile_id = $1")
            .bind(alex)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(payload["rows"][0]["changed"]["loinc"], json!([null, "13457-7"]));
    assert_eq!(payload["derivation_version"], json!(derivation_version()));
    let jobs: i64 =
        sqlx::query_scalar("select count(*) from job where kind = 'state.rebuild' and payload->>'profile_id' = $1")
            .bind(alex.to_string())
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(jobs, 1);
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 0); // idempotent
    Ok(())
}

/// A row written with an older normalizer (no canonical value) gets one.
#[tokio::test]
async fn test_rederive_fills_a_stale_derived_layer() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let alex = f.profile("alex");
    let o = ObservationIn::from_json(json!({
        "profile_id": alex,
        "printed_name": "Colesterol LDL",
        "printed_value": "3,4",
        "printed_unit": "mmol/L",
        "value_num": "3.4",
        "alias_group": "ldl_c",
        "derivation_version": "test",
        "effective_at": "2026-09-14T08:00:00+00:00",
    }))?;
    let c = commit_observation(
        &mut tx,
        &o,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 1);
    let new = observation(
        &mut tx,
        "select loinc, unit_ucum, unit_canonical, value_canonical from observation where supersedes = $1",
        c.id,
    )
    .await?;
    assert_eq!(
        (
            new.try_get::<Option<String>, _>("loinc")?,
            new.try_get::<Option<String>, _>("unit_ucum")?,
            new.try_get::<Option<String>, _>("unit_canonical")?
        ),
        (Some("39469-2".into()), Some("mmol/L".into()), Some("mg/dL".into()))
    );
    let v: Option<Decimal> = new.try_get("value_canonical")?;
    assert_eq!(v.map(|v| v.round_dp(1)), Some(d("131.5")));
    Ok(())
}

/// The job runs rederive for one profile in its own transaction and reports the count.
#[tokio::test]
async fn test_rederive_job() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    commit_row(&mut c, &f, "Coles LDL calc.", "97", "mg/dL", "< 130").await?;
    add_alias(
        &mut c,
        &alias(f.household_id, "Coles LDL calc.", "ldl_c", Some("13457-7")),
    )
    .await?;
    drop(c);
    ownhealth_normalize::register();
    let handler =
        ownhealth_core::jobs::handler_for("normalize.rederive").ok_or_else(|| anyhow::anyhow!("no handler"))?;
    let dir = std::env::temp_dir().join(format!("oh-norm-{}", ownhealth_core::ids::token_hex(4)));
    let settings = std::sync::Arc::new(db.settings(&dir)?);
    let ctx = ownhealth_core::jobs::JobContext::new(
        db.pool.clone(),
        settings,
        ownhealth_core::blobs::BlobStore::new(dir.join("blobs"))?,
    );
    let job = |payload: Value| ownhealth_core::jobs::Job {
        id: 1,
        queue: "core".into(),
        kind: "normalize.rederive".into(),
        payload,
        attempts: 0,
        max_attempts: 5,
        dedupe_key: None,
    };
    let out = handler(ctx.clone(), job(json!({"profile_id": f.profile("alex").to_string()}))).await;
    assert_eq!(out.map_err(|e| anyhow::anyhow!("{e}"))?, Some(json!({"changed": 1})));
    let out = handler(ctx.clone(), job(json!({}))).await;
    assert_eq!(out.map_err(|e| anyhow::anyhow!("{e}"))?, Some(json!({"changed": 0})));
    let bad = handler(ctx, job(json!({"profile_id": "nope"}))).await;
    assert!(bad.is_err());
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn result_qualified_titre_cutoffs_require_review() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let mut unsafe_rows = Vec::new();
    for (value, range) in [
        ("1/320", "≥1/160 (positivo)"),
        ("1/40", ">1/80 (positivo)"),
        ("1/320", "Positivo ≥ 1/160"),
        ("1/40", "Positivo ≥ 1/160"),
    ] {
        let row = row_with(
            &mut tx,
            &f,
            "Ac. Anti-Nucleares (Hep-2) IFA",
            value,
            None,
            Some(range),
            Opt {
                pdf: true,
                ..Opt::default()
            },
        )
        .await?;
        if !has(&row, "range_parse") || row.observation.interpretation.is_some() {
            unsafe_rows.push((value, range, row.observation.interpretation, row.checks));
        }
    }
    assert!(unsafe_rows.is_empty(), "{unsafe_rows:?}");
    Ok(())
}

#[tokio::test]
async fn contradictory_ana_patterns_require_review() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let mut unsafe_rows = Vec::new();
    for value in [
        "Negativo (AC-4)",
        "Negativo (RS-7)",
        "Negativo (moteado)",
        "No detectable (patrón homogéneo)",
        "Positivo 1/320 (AC-0)",
        "<1/80 (AC-4)",
        "1/320 (AC-0)",
        "Patrón homogéneo (AC-0)",
        "Moteado (AC-0)",
        "AC-0 (patrón moteado)",
        "Patrón moteado (homogéneo)",
        "Patrón homogéneo (AC-4)",
        "AC-3 (moteado)",
        "AC-4 (AC-5)",
    ] {
        let row = row_with(
            &mut tx,
            &f,
            "Ac. Anti-Nucleares (Hep-2) IFA",
            value,
            None,
            Some("Negativo"),
            Opt {
                pdf: true,
                ..Opt::default()
            },
        )
        .await?;
        if !has(&row, "flag_mismatch") || row.observation.interpretation.is_some() {
            unsafe_rows.push((value, row.observation.interpretation, row.checks));
        }
        assert_eq!(row.observation.value_text.as_deref(), Some(value));
    }
    assert!(unsafe_rows.is_empty(), "{unsafe_rows:?}");
    for value in [
        "Patrón homogéneo (AC-1)",
        "AC-4 (patrón moteado)",
        "Patrón nucleolar (AC-8)",
    ] {
        let row = row_with(
            &mut tx,
            &f,
            "Ac. Anti-Nucleares (Hep-2) IFA",
            value,
            None,
            Some("Negativo"),
            Opt {
                pdf: true,
                ..Opt::default()
            },
        )
        .await?;
        assert!(failed(&row).is_empty(), "{value}: {:?}", row.checks);
    }
    Ok(())
}

#[tokio::test]
async fn hospital_immunology_uses_the_printed_analyte_and_text_result() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    for (value, code, interpretation) in [
        ("Negativo (AC-0)", "negative", "N"),
        ("Positivo 1/320 (AC-4)", "positive", "A"),
        ("Positivo 1/320 (patrón moteado)", "positive", "A"),
    ] {
        let row = row_with(
            &mut tx,
            &f,
            "Ac. Anti-Nucleares (Hep-2) IFA",
            value,
            None,
            None,
            Opt {
                pdf: true,
                ..Opt::default()
            },
        )
        .await?;
        assert_eq!(row.observation.alias_group, "ana_hep2");
        assert_eq!(row.observation.loinc.as_deref(), Some("59069-5"));
        assert_eq!(row.observation.method.as_deref(), Some("hep2-ifa"));
        assert_eq!(row.observation.printed_value, value);
        assert_eq!(row.observation.value_text.as_deref(), Some(value));
        assert_eq!(row.observation.value_code.as_deref(), Some(code), "{value}");
        assert_eq!(
            row.observation.interpretation.as_deref(),
            Some(interpretation),
            "{value}"
        );
        assert_eq!(row.observation.value_num, None);
        assert!(failed(&row).is_empty(), "{value}: {:?}", row.checks);
    }
    let panel = row_with(
        &mut tx,
        &f,
        "Ac. asociados a Hepatopatías y Gastropatías (ANOES)",
        "Negativo",
        None,
        None,
        Opt {
            pdf: true,
            ..Opt::default()
        },
    )
    .await?;
    assert_eq!(panel.observation.alias_group, "anoes");
    assert_eq!(panel.observation.loinc, None);
    assert_eq!(panel.observation.value_code.as_deref(), Some("negative"));
    assert_eq!(panel.observation.value_num, None);
    Ok(())
}

#[tokio::test]
async fn a_negative_urine_strip_keeps_numeric_reference_as_printed_text() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let r = row_with(
        &mut tx,
        &f,
        "Glucosa en orina",
        "Negativo",
        None,
        Some("0 - 15"),
        Opt {
            pdf: true,
            ..Opt::default()
        },
    )
    .await?;
    assert_eq!(r.observation.value_code.as_deref(), Some("negative"));
    assert_eq!(r.observation.value_num, None);
    assert_eq!(r.observation.printed_ref_range.as_deref(), Some("0 - 15"));
    assert_eq!((r.observation.ref_low, r.observation.ref_high), (None, None));
    Ok(())
}

#[tokio::test]
async fn a_malformed_glucose_value_cannot_auto_accept() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let r = row(&mut tx, &f, "Glucosa", "12O", "mg/dL", Some("70 - 100")).await?;
    assert_eq!(r.observation.value_num, None);
    assert!(has(&r, "implausible"));
    Ok(())
}

#[tokio::test]
async fn unrecognized_ordinal_pdf_values_require_review() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    for (name, loinc) in [
        ("Anticuerpos anti-VHC", "16128-1"),
        ("Ac. Anti-Nucleares (Hep-2) IFA", "59069-5"),
    ] {
        for value in [
            "ver nota",
            "ilegible",
            "12/03/2025",
            "Muestra insuficiente",
            "Anulado",
            "Negativo (1/0)",
            "Negativo (muestra insuficiente)",
            "Patrón desconocido",
            "2",
        ] {
            let n = row_with(
                &mut tx,
                &f,
                name,
                value,
                None,
                None,
                Opt {
                    pdf: true,
                    loinc: Some(loinc),
                    ..Opt::default()
                },
            )
            .await?;
            assert_eq!(n.observation.printed_value, value);
            assert_eq!(n.observation.value_code, None, "{name}: {value}");
            assert_eq!(failed(&n), ["implausible"], "{name}: {value}");
            assert!(!auto_accept(1.0, &n.checks, "rules_text", "matched", MIN_THRESHOLD).auto);
        }
    }
    Ok(())
}

#[tokio::test]
async fn rederive_preserves_the_interpretation_of_annotated_pdf_results() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    for (file, value, range, code, interpretation) in [
        (b'3', "Positivo 1/320 (AC-4)", None, "positive", Some("A")),
        (b'4', "Negativo (AC-0)", Some("Positivo ≥ 1/160"), "negative", None),
    ] {
        let doc = document(&mut tx, &f, file).await?;
        let mut observation = row_with(
            &mut tx,
            &f,
            "Ac. Anti-Nucleares (Hep-2) IFA",
            value,
            None,
            range,
            Opt {
                document_id: Some(doc),
                pdf: true,
                ..Opt::default()
            },
        )
        .await?
        .observation;
        assert_eq!(observation.interpretation.as_deref(), interpretation);
        observation.document_id = Some(doc);
        // Simulate an older derivation with no method so rederive has a change to write.
        observation.method = None;
        let committed = commit_observation(
            &mut tx,
            &observation,
            &SrcRef::New(SrcIn {
                document_id: Some(doc),
                page_no: Some(1),
                bbox: Some([56.0, 100.0, 380.0, 110.0]),
                ..SrcIn::new("document_region")
            }),
            CommitOptions::new("person"),
        )
        .await?;
        assert_eq!(rederive(&mut tx, Some(f.profile("alex")), None).await?, 1);
        let current: (Option<String>, Option<String>, Option<String>) =
            sqlx::query_as("select interpretation, value_code, value_text from observation where supersedes = $1")
                .bind(committed.id)
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(
            current,
            (interpretation.map(String::from), Some(code.into()), Some(value.into())),
            "{value}"
        );
    }
    Ok(())
}

/// core-data-30: a recorded pregnancy is never read to choose a range. With a current pregnancy
/// covering the draw, a report that prints a pregnancy band still gets the band for her sex, and a
/// report that prints only a pregnancy band gets no range at all.
#[tokio::test]
async fn a_recorded_pregnancy_never_selects_a_pregnancy_range() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let sam = f.profile("sam");
    log::add(
        &mut tx,
        kinds::PREGNANCY_EPISODE,
        sam,
        json!({"start_on": "2026-04-01", "start_precision": "day", "estimated_due_on": "2027-01-06",
               "dating_source": "ultrasound"})
        .as_object()
        .unwrap_or_else(|| panic!("object")),
        &[],
        &SrcRef::New(SrcIn::manual(None)),
        &WriteOptions::new("person", true),
    )
    .await?;
    let sams = || Opt {
        profile: Some("sam"),
        ..Default::default()
    };
    let banded = row_with(
        &mut tx,
        &f,
        "Hemoglobina",
        "11,5",
        Some("g/dL"),
        Some("Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0"),
        sams(),
    )
    .await?
    .observation;
    assert_eq!(
        (banded.ref_low, banded.interpretation.as_deref(), banded.ref_applies),
        (Some(d("12.0")), Some("L"), Some(json!({"sex": "female"})))
    );
    let only = row_with(
        &mut tx,
        &f,
        "Hemoglobina",
        "11,5",
        Some("g/dL"),
        Some("Embarazo: 11,0-14,0"),
        sams(),
    )
    .await?
    .observation;
    assert_eq!((only.ref_low, only.ref_high), (None, None), "{:?}", only.ref_applies);
    // The control: that report does print a pregnancy band, which the selector leaves out.
    let printed = ownhealth_normalize::parse_range("Embarazo: 11,0-14,0", "es", Some("g/dL"))?;
    assert!(
        printed.iter().any(|r| r.applies_to["pregnancy"] == json!(true)),
        "{printed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn alias_rederivation_keeps_the_exact_collection_instant() -> R {
    use ownhealth_core::observations::EffectivePrecision;
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let at = DateTime::parse_from_rfc3339("2026-09-14T00:15:00+02:00")?;
    let observed = row_with(
        &mut tx,
        &f,
        "Synth ZR",
        "92",
        Some("mg/dL"),
        None,
        Opt {
            at: Some(at),
            precision: EffectivePrecision::Exact,
            ..Default::default()
        },
    )
    .await?;
    let mut options = CommitOptions::new("person");
    options.effective_precision = EffectivePrecision::Exact;
    let old = commit_observation(
        &mut tx,
        &observed.observation,
        &SrcRef::New(SrcIn::manual(None)),
        options,
    )
    .await?;
    let mut mapping = alias(f.household_id, "Synth ZR", "glucose", None);
    mapping.unit = Some("mg/dL");
    add_alias(&mut tx, &mapping).await?;
    assert_eq!(rederive(&mut tx, Some(f.profile("alex")), None).await?, 1);
    let now = observation(&mut tx, "select alias_group, effective_precision, effective_offset_minutes, effective_date from observation where supersedes = $1", old.id).await?;
    assert_eq!(now.try_get::<String, _>("alias_group")?, "glucose");
    assert_eq!(now.try_get::<String, _>("effective_precision")?, "exact");
    assert_eq!(now.try_get::<i16, _>("effective_offset_minutes")?, 120);
    assert_eq!(now.try_get::<chrono::NaiveDate, _>("effective_date")?, at.date_naive());
    Ok(())
}

#[tokio::test]
async fn contradictory_aliases_are_unmapped_even_for_a_familiar_name() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let hh = f.household_id;
    add_alias(&mut tx, &alias(hh, "Glucose", "total_protein", None)).await?;
    add_alias(
        &mut tx,
        &AliasIn {
            unit: Some("mg/dL"),
            ..alias(hh, "Glucose", "glucose", None)
        },
    )
    .await?;
    assert_eq!(resolve(&mut tx, "Glucose", "mg/dL", Some(hh)).await?.0, "glucose");
    add_alias(
        &mut tx,
        &AliasIn {
            specimen: Some("Ser/Plas"),
            ..alias(hh, "Glucose", "total_protein", None)
        },
    )
    .await?;
    let q = ResolveQuery {
        lang: "es",
        unit: Some("mg/dL"),
        specimen: Some("suero"),
        household_id: Some(hh),
        ..Default::default()
    };
    let tied = resolve_analyte(Some(&mut tx), "Glucose", &q).await?;
    assert_eq!(tied.loinc, None);
    assert_ne!(tied.alias_group, "glucose");
    assert_ne!(tied.alias_group, "total_protein");
    Ok(())
}

/// Globulin printed in g/L under a g/dL unit, or with a lost decimal point, is ten times too high:
/// the limits hold it for review. A usual value, and a usual albumin/globulin ratio, pass.
#[tokio::test]
async fn test_globulin_and_its_ratio_on_the_wrong_scale_wait_in_review() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let en = || Opt {
        lang: Some("en"),
        ..Opt::default()
    };
    for (name, value, unit, implausible) in [
        ("Globulin", "2.8", Some("g/dL"), false),
        ("Globulin", "28", Some("g/L"), false),
        ("Globulin", "28", Some("g/dL"), true),
        ("Globulin", "0.028", Some("g/dL"), true),
        ("Albumin/Globulin Ratio", "1.6", None, false),
        ("Albumin/Globulin Ratio", "16", None, true),
        ("Albumin/Globulin Ratio", "0.016", None, true),
    ] {
        let n = row_with(&mut tx, &f, name, value, unit, None, en()).await?;
        assert_eq!(has(&n, "implausible"), implausible, "{name} {value}: {:?}", failed(&n));
        assert_eq!(failed(&n).is_empty(), !implausible, "{name} {value}: {:?}", failed(&n));
    }
    Ok(())
}

/// Re-derivation reads unreadable unit text as the import does. A row an older build accepted with
/// its canonical unit loses that reading once, shows in the diff, and then stays as it is.
#[tokio::test]
async fn rederive_reads_unreadable_unit_text_on_a_unitless_test_as_the_import_does() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let en = || Opt {
        lang: Some("en"),
        ..Opt::default()
    };
    // As this build reads it: held, no canonical value. Accepted as it is, replay changes nothing.
    let held = row_with(&mut tx, &f, "INR", "1.1", Some("xyz"), None, en()).await?;
    assert!(has(&held, "unit_dimension_mismatch"));
    assert_eq!(held.observation.value_canonical, None);
    commit(&mut tx, &held, None).await?;
    assert_eq!(rederive(&mut tx, Some(f.profile("alex")), None).await?, 0);
    // As an older build stored it: the canonical unit and value, taken from text it could not read.
    let mut old = row_with(&mut tx, &f, "Cholesterol/HDL ratio", "3.5", Some("xyz"), None, en()).await?;
    old.observation.unit_ucum = Some("{ratio}".into());
    old.observation.unit_canonical = Some("{ratio}".into());
    old.observation.value_canonical = Some(Decimal::new(35, 1));
    commit(&mut tx, &old, None).await?;
    assert_eq!(rederive(&mut tx, Some(f.profile("alex")), None).await?, 1);
    assert_eq!(rederive(&mut tx, Some(f.profile("alex")), None).await?, 0);
    Ok(())
}
