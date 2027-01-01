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
    AliasIn, Normalized, ResolveQuery, RowIn, add_alias, derivation_version, enqueue_outdated, normalize_row, rederive,
    resolve_analyte,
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
        // an exact `when()` unless the test names its own instant or precision
        timing: match (o.at, o.precision) {
            (None, ownhealth_core::observations::EffectivePrecision::Unspecified) => {
                ownhealth_core::observations::EffectiveTiming::exact(when())
            }
            (at, precision) => ownhealth_core::observations::EffectiveTiming::new(at.unwrap_or_else(when), precision),
        },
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

/// The judging context of a profile of unknown sex aged `age` on a fixed date-only day.
fn aged(age: i32) -> ownhealth_normalize::JudgingContext {
    let on = chrono::NaiveDate::from_ymd_opt(2026, 6, 1).expect("date");
    let birth = chrono::NaiveDate::from_ymd_opt(2026 - age, 1, 1).expect("birth");
    let noon = on.and_hms_opt(12, 0, 0).expect("noon").and_utc().fixed_offset();
    ownhealth_normalize::JudgingContext::new(
        ownhealth_core::observations::EffectiveTiming::date_only(noon, on),
        None,
        Some(birth),
    )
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

/// A row an agent proposes gets the checks of any other row when the agent may read what it matches: the
/// same duplicate or conflict, also when only the units say whether two values compare (issue 550).
#[tokio::test]
async fn a_proposed_row_has_the_checks_of_any_other_row() -> R {
    use ownhealth_core::access::{Principal, effective_permission};
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let principal = Principal::session(f.user("alex"), f.household_id);
    let reader = effective_permission(&mut tx, &principal, f.profile("alex")).await?;
    for (name, value, unit) in [("Colesterol LDL", "97", "mg/dL"), ("Lp(a)", "45", "nmol/L")] {
        let stored = row(&mut tx, &f, name, value, unit, None).await?;
        commit(&mut tx, &stored, None).await?;
    }
    for (name, value, unit, expected) in [
        (
            "Colesterol LDL",
            "97",
            "mg/dL",
            Some("the same value is already accepted"),
        ),
        (
            "Colesterol LDL",
            "120",
            "mg/dL",
            Some("another value for this analyte and day is accepted ("),
        ),
        // 97.05 mg/dL
        (
            "Colesterol LDL",
            "2,51",
            "mmol/L",
            Some("another value for this analyte and day is accepted ("),
        ),
        ("Lp(a)", "45", "nmol/L", Some("the same value is already accepted")),
        (
            "Lp(a)",
            "45",
            "mg/dL",
            Some("in a unit this one cannot be compared with"),
        ),
        ("Sodio", "141", "mmol/L", None),
    ] {
        let any = row(&mut tx, &f, name, value, unit, None).await?;
        let input = RowIn {
            profile_id: f.profile("alex"),
            printed_name: name,
            printed_value: value,
            printed_unit: Some(unit),
            printed_range: None,
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::exact(when()),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        };
        let (proposed, for_reviewer) = ownhealth_normalize::normalize_proposed_row(&mut tx, &input, &reader).await?;
        assert_eq!(proposed.checks, any.checks, "{name} {value} {unit}");
        assert!(for_reviewer.is_empty(), "{name} {value} {unit}: {for_reviewer:?}");
        let found: Vec<&str> = proposed
            .checks
            .iter()
            .filter(|check| ["duplicate", "conflict"].contains(&check.name.as_str()))
            .filter_map(|check| check.detail.as_deref())
            .collect();
        assert_eq!(
            found.len(),
            usize::from(expected.is_some()),
            "{name} {value} {unit}: {found:?}"
        );
        assert!(
            found.iter().all(|detail| detail.contains(expected.unwrap_or_default())),
            "{found:?}"
        );
    }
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

/// #397: a method an alias supplied is not the source's method. When the household changes the
/// alias, re-derivation must read the new alias, not pass the old alias's method back as received.
#[tokio::test]
async fn rederive_follows_an_alias_that_changed_the_method_it_supplied() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let alex = f.profile("alex");
    let direct = AliasIn {
        lang: None,
        ..alias(f.household_id, "LDL casa", "ldl_c", Some("18262-6"))
    };
    add_alias(&mut tx, &direct).await?;
    let old = commit_row(&mut tx, &f, "LDL casa", "97", "mg/dL", "< 130").await?;
    let code_and_method =
        "select loinc, method from observation where status = 'current' and (id = $1 or supersedes = $1)";
    let stored = observation(&mut tx, code_and_method, old.id).await?;
    assert_eq!(
        (
            stored.try_get::<Option<String>, _>("loinc")?,
            stored.try_get::<Option<String>, _>("method")?
        ),
        (Some("18262-6".into()), Some("direct".into()))
    );
    let calculated = AliasIn {
        lang: None,
        ..alias(f.household_id, "LDL casa", "ldl_c", Some("13457-7"))
    };
    add_alias(&mut tx, &calculated).await?;
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 1);
    let replayed = observation(&mut tx, code_and_method, old.id).await?;
    assert_eq!(
        (
            replayed.try_get::<Option<String>, _>("loinc")?,
            replayed.try_get::<Option<String>, _>("method")?
        ),
        (Some("13457-7".into()), Some("calculated".into()))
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
    assert_eq!(
        out.map_err(|e| anyhow::anyhow!("{e}"))?,
        Some(
            json!({"changed": 1, "derivation_version": ownhealth_normalize::derivation_version(), "archive_rows": "refreshed"})
        )
    );
    let out = handler(ctx.clone(), job(json!({}))).await;
    assert_eq!(
        out.map_err(|e| anyhow::anyhow!("{e}"))?,
        Some(
            json!({"changed": 0, "derivation_version": ownhealth_normalize::derivation_version(), "archive_rows": "refreshed"})
        )
    );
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
        // a re-derivation holds its documents until its transaction ends, so the next file gets its own
        tx.commit().await?;
        tx = db.pool.begin().await?;
    }
    Ok(())
}

/// Issue 517: a stored judgement never depends on a recorded pregnancy, so a report that prints a band
/// for pregnancy is judged on the band for her sex and says what it assumed. A reader is shown it
/// unassessed (`show_judgements`). No trimester is known here, so a band for pregnancy never judges.
#[tokio::test]
async fn a_recorded_pregnancy_changes_no_stored_judgement() -> R {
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
        (
            banded.ref_low,
            banded.interpretation.as_deref(),
            banded.ref_basis.as_ref().map(|b| b.assumed_not_pregnant)
        ),
        (Some(d("12.0")), Some("L"), Some(true)),
        "{:?}",
        banded.ref_applies
    );
    // the control: a report with no pregnancy band is judged on the band for her sex
    let general = row_with(
        &mut tx,
        &f,
        "Hemoglobina",
        "11,5",
        Some("g/dL"),
        Some("Mujeres: 12,0-16,0"),
        sams(),
    )
    .await?
    .observation;
    assert_eq!(
        (general.ref_low, general.interpretation.as_deref()),
        (Some(d("12.0")), Some("L"))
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

/// Issue 432, science review: with no pregnancy recorded, a report that prints a pregnancy band
/// beside the general one is judged on the general band, and the check says it assumed she is not
/// pregnant. A man is known not pregnant: nothing is assumed.
#[tokio::test]
async fn no_recorded_pregnancy_judges_on_the_general_band_and_says_so() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let banded = "Mujeres: 12,0-16,0; Hombres: 13,5-17,5; 3er trimestre: 11,0-14,0";
    let range_check = |n: &Normalized| n.checks.iter().find(|c| c.name == "range").cloned();
    let sam = row_with(
        &mut tx,
        &f,
        "Hemoglobina",
        "11,5",
        Some("g/dL"),
        Some(banded),
        Opt {
            profile: Some("sam"),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        (sam.observation.ref_low, sam.observation.interpretation.as_deref()),
        (Some(d("12.0")), Some("L"))
    );
    let check = range_check(&sam).unwrap_or_else(|| panic!("a range check"));
    assert!(check.ok, "{check:?}");
    assert_eq!(check.reason.as_deref(), Some("assumed_not_pregnant"));
    assert!(
        check
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("record a pregnancy")),
        "{check:?}"
    );

    let alex = row_with(
        &mut tx,
        &f,
        "Hemoglobina",
        "13,0",
        Some("g/dL"),
        Some(banded),
        Opt::default(),
    )
    .await?;
    assert_eq!(
        (alex.observation.ref_low, alex.observation.interpretation.as_deref()),
        (Some(d("13.5")), Some("L"))
    );
    assert_eq!(range_check(&alex).and_then(|c| c.reason), None);
    Ok(())
}

/// Issue 517: recording, correcting or retracting a pregnancy changes no stored result and queues no
/// re-derivation: the row keeps its id, its time and its judgement.
#[tokio::test]
async fn a_pregnancy_changes_no_stored_result_and_queues_nothing() -> R {
    use ownhealth_core::health_log::{self as log, WriteOptions, kinds};
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let sam = f.profile("sam");
    let n = row_with(
        &mut tx,
        &f,
        "Hemoglobina",
        "11,5",
        Some("g/dL"),
        Some("Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0"),
        Opt {
            profile: Some("sam"),
            ..Default::default()
        },
    )
    .await?;
    commit(&mut tx, &n, None).await?;
    async fn stored(c: &mut PgConnection, sam: Uuid) -> anyhow::Result<(Vec<Value>, i64)> {
        let rows = sqlx::query_scalar("select to_jsonb(o) from observation o where profile_id = $1 order by id")
            .bind(sam)
            .fetch_all(&mut *c)
            .await?;
        let jobs = sqlx::query_scalar("select count(*) from job where kind = 'normalize.rederive'")
            .fetch_one(c)
            .await?;
        Ok((rows, jobs))
    }
    let before = stored(&mut tx, sam).await?;
    assert_eq!(before.0.len(), 1);
    assert_eq!(before.0[0]["interpretation"], json!("L"));

    let src = SrcRef::New(SrcIn::manual(None));
    let opts = WriteOptions::new("person", true);
    let episode = log::add(
        &mut tx,
        kinds::PREGNANCY_EPISODE,
        sam,
        json!({"start_on": "2026-04-01", "start_precision": "day", "estimated_due_on": "2027-01-06"})
            .as_object()
            .unwrap_or_else(|| panic!("object")),
        &[],
        &src,
        &opts,
    )
    .await?;
    assert_eq!(rederive(&mut tx, Some(sam), None).await?, 0, "recorded");
    assert_eq!(stored(&mut tx, sam).await?, before, "recorded");
    let corrected = log::correct(
        &mut tx,
        kinds::PREGNANCY_EPISODE,
        sam,
        episode.id,
        json!({"estimated_due_on": "2027-01-08"})
            .as_object()
            .unwrap_or_else(|| panic!("object")),
        None,
        &src,
        &opts,
        "synthetic",
    )
    .await?;
    assert_eq!(rederive(&mut tx, Some(sam), None).await?, 0, "corrected");
    assert_eq!(stored(&mut tx, sam).await?, before, "corrected");
    log::retract(&mut tx, kinds::PREGNANCY_EPISODE, sam, corrected.id, "synthetic").await?;
    assert_eq!(rederive(&mut tx, Some(sam), None).await?, 0, "retracted");
    assert_eq!(stored(&mut tx, sam).await?, before, "retracted");
    Ok(())
}

/// Issue 517: an earlier build stored a result unjudged because a pregnancy covered it. The new
/// derivation version queues its profile once at start, and the result is stored as if none were.
#[tokio::test]
async fn a_result_an_earlier_build_left_unjudged_for_a_pregnancy_is_judged_again() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let sam = f.profile("sam");
    let mut n = row_with(
        &mut tx,
        &f,
        "Hemoglobina",
        "11,5",
        Some("g/dL"),
        Some("Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0"),
        Opt {
            profile: Some("sam"),
            ..Default::default()
        },
    )
    .await?;
    n.observation.interpretation = None;
    n.observation.ref_low = None;
    n.observation.ref_high = None;
    n.observation.ref_applies = None;
    n.observation.derivation_version = "norm-0.1.8+t00000000".into();
    if let Some(basis) = n.observation.ref_basis.as_mut() {
        basis.assumed_not_pregnant = false;
    }
    commit(&mut tx, &n, None).await?;
    assert_eq!(enqueue_outdated(&mut tx).await?, 1);
    assert_eq!(rederive(&mut tx, Some(sam), None).await?, 1);
    let (flag, assumed): (Option<String>, Option<bool>) = sqlx::query_as(
        "select interpretation, (ref_basis->>'assumed_not_pregnant')::boolean from observation \
         where profile_id = $1 and status = 'current'",
    )
    .bind(sam)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!((flag.as_deref(), assumed), (Some("L"), Some(true)));
    Ok(())
}

/// Issue 432: a text result is not judged by a range of numbers, so it says no assumption about a
/// pregnancy.
#[tokio::test]
async fn a_text_result_beside_a_range_of_numbers_assumes_nothing_about_a_pregnancy() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let n = row_with(
        &mut tx,
        &f,
        "Hemoglobina",
        "Pendiente",
        Some("g/dL"),
        Some("Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0"),
        Opt {
            profile: Some("sam"),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        (n.observation.value_num, n.observation.interpretation.as_deref()),
        (None, None)
    );
    assert_eq!(
        n.observation.ref_basis.as_ref().map(|b| b.assumed_not_pregnant),
        Some(false)
    );
    assert!(
        !n.checks
            .iter()
            .any(|c| c.reason.as_deref() == Some("assumed_not_pregnant")),
        "{:?}",
        n.checks
    );
    Ok(())
}

#[tokio::test]
async fn titre_on_shipped_titr_code_is_accepted_without_review() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    // the import path's routing inputs for a matched structured row (FHIR import: confidence 1.0)
    let src = SrcIn::manual(None);
    // one profile per row, so the second row is not judged a conflict with the first
    for (name, lang, who) in [("ANA titre", "en", "alex"), ("Título ANA", "es", "sam")] {
        let out = normalize_row(
            &mut tx,
            &RowIn {
                profile_id: f.profile(who),
                printed_name: name,
                printed_value: "1/160",
                printed_unit: None,
                printed_range: Some("<1/80"),
                printed_flag: None,
                timing: ownhealth_core::observations::EffectiveTiming::exact(when()),
                lang,
                specimen: None,
                provider: None,
                loinc: None,
                method: None,
                document_id: None,
            },
        )
        .await?;
        assert_eq!(
            out.observation.loinc.as_deref(),
            Some("5048-4"),
            "{name}: {:?}",
            out.checks
        );
        assert_eq!(out.observation.interpretation.as_deref(), Some("A"), "{name}");
        assert!(
            out.checks.iter().all(|c| c.ok),
            "{name}: titre on Titr LOINC must pass without review: {:?}",
            out.checks
        );
        let res = route_fact(
            &mut tx,
            RouteFact::new(
                &out.observation,
                ownhealth_core::observations::EffectivePrecision::Unspecified,
                &src,
                &out.checks,
                1.0,
                "structured_valid",
                "matched",
            ),
        )
        .await?;
        assert_eq!(res.state, "auto_accepted", "{name}: {:?}", res.reasons);
    }
    assert_eq!(
        ownhealth_normalize::tables::loinc_codes()
            .get("5371-0")
            .map(|c| c.scale.as_str()),
        Some("Qn"),
        "LOINC 5371-0 scale must be Qn"
    );
    Ok(())
}

#[tokio::test]
async fn repick_missing_sex_keeps_stored_bounds_and_surfaces_check() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation, get_observation};
    use ownhealth_normalize::{RowIn, normalize_correction};

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");
    let doc_id = document(&mut tx, &f, b'9').await?;
    sqlx::query("update document set language = 'es' where id = $1")
        .bind(doc_id)
        .execute(&mut *tx)
        .await?;

    let committed = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Leucocitos".into(),
            printed_value: "2000".into(),
            printed_unit: Some("/uL".into()),
            printed_ref_range: Some("Hombres: <1.234\nMujeres: <2.234".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(2000)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: Some(Decimal::from(1234)),
            ref_applies: Some(json!({"sex": "male"})),
            ref_basis: None,
            specimen: None,
            loinc: Some("6690-2".into()),
            alias_group: "wbc".into(),
            unit_ucum: Some("/uL".into()),
            value_canonical: Some(Decimal::from(2)),
            unit_canonical: Some("10*3/uL".into()),
            interpretation: Some("H".into()),
            derivation_version: "test".into(),
            effective_at: when(),
            document_id: Some(doc_id),
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions::new("person"),
    )
    .await?;

    sqlx::query("update profile set sex_at_birth = null where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;

    let changed = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(changed, 0, "rederive must keep stored bounds and H when sex is unknown");
    let after = get_observation(&mut tx, committed.id).await?.expect("row");
    assert_eq!(after.ref_high, Some(Decimal::from(1234)));
    assert_eq!(after.ref_applies, Some(json!({"sex": "male"})));
    assert_eq!(after.interpretation.as_deref(), Some("H"));

    let corrected = normalize_correction(
        &mut tx,
        &RowIn {
            profile_id: pid,
            printed_name: "Leucocitos",
            printed_value: "2000",
            printed_unit: Some("/uL"),
            printed_range: after.printed_ref_range.as_deref(),
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::exact(when()),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: after.loinc.as_deref(),
            method: None,
            document_id: Some(doc_id),
        },
        &after,
        None,
    )
    .await?;
    assert_eq!(corrected.observation.ref_high, Some(Decimal::from(1234)));
    assert_eq!(corrected.observation.ref_applies, Some(json!({"sex": "male"})));
    assert_eq!(corrected.observation.interpretation.as_deref(), Some("H"));
    assert!(
        corrected
            .checks
            .iter()
            .any(|c| !c.ok && c.name == "range" && c.reason.as_deref() == Some("range_parse")),
        "correction path must surface the failing range_parse check: {:?}",
        corrected.checks
    );

    // Also verify a new band with low >= high keeps stored bounds and H and surfaces range_parse.
    sqlx::query("update profile set birth_date = date '2006-03-03' where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;
    let inverted = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic inverted".into(),
            printed_value: "60".into(),
            printed_unit: None,
            printed_ref_range: Some("Children: 20 - 50; Adults: 80 - 30".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(60)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: Some(Decimal::from(20)),
            ref_high: Some(Decimal::from(50)),
            ref_applies: Some(json!({"age_max": 17})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_inverted".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("H".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2024-03-03T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions::new("person"),
    )
    .await?;
    let changed2 = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(
        changed2, 0,
        "rederive must keep stored bounds and H when new band has low >= high"
    );
    let inv_after = get_observation(&mut tx, inverted.id).await?.expect("inverted row");
    assert_eq!(inv_after.ref_low, Some(Decimal::from(20)));
    assert_eq!(inv_after.ref_high, Some(Decimal::from(50)));
    assert_eq!(inv_after.ref_applies, Some(json!({"age_max": 17})));
    assert_eq!(inv_after.interpretation.as_deref(), Some("H"));

    let inv_corr = normalize_correction(
        &mut tx,
        &RowIn {
            profile_id: pid,
            printed_name: "Synthetic inverted",
            printed_value: "60",
            printed_unit: None,
            printed_range: inv_after.printed_ref_range.as_deref(),
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::exact(chrono::DateTime::parse_from_rfc3339(
                "2024-03-03T12:00:00Z",
            )?),
            lang: "en",
            specimen: None,
            provider: None,
            loinc: None,
            method: None,
            document_id: None,
        },
        &inv_after,
        None,
    )
    .await?;
    assert_eq!(inv_corr.observation.ref_low, Some(Decimal::from(20)));
    assert_eq!(inv_corr.observation.ref_high, Some(Decimal::from(50)));
    assert_eq!(inv_corr.observation.ref_applies, Some(json!({"age_max": 17})));
    assert_eq!(inv_corr.observation.interpretation.as_deref(), Some("H"));
    assert!(
        inv_corr
            .checks
            .iter()
            .any(|c| !c.ok && c.name == "range" && c.reason.as_deref() == Some("range_parse")),
        "correction path must surface failing range_parse check for inverted band: {:?}",
        inv_corr.checks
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
async fn rederive_band_only_change_records_ref_columns_in_diff() -> R {
    use ownhealth_core::observations::{CommitOptions, ObservationIn, commit_observation};

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");
    sqlx::query("update profile set birth_date = date '2006-03-03' where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;

    // Value 40 is N in both <18 (20-50) and >=18 (30-80), so only ref_low/ref_high/ref_applies change.
    let committed = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic banddiff".into(),
            printed_value: "40".into(),
            printed_unit: None,
            printed_ref_range: Some("Children: 20 - 50; Adults: 30 - 80".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(40)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: Some(Decimal::from(20)),
            ref_high: Some(Decimal::from(50)),
            ref_applies: Some(json!({"age_max": 17})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_banddiff".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("N".into()),
            derivation_version: "test".into(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2024-03-03T12:00:00Z")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions::new("person"),
    )
    .await?;

    let changed = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(changed, 1);

    let payload: serde_json::Value = sqlx::query_scalar(
        "select payload from review_item where kind = 'rederive_diff' and profile_id = $1 order by created_at desc limit 1",
    )
    .bind(pid)
    .fetch_one(&mut *tx)
    .await?;
    let row_diff = payload["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["old"] == committed.id.to_string()))
        .expect("diff row for band-only rewrite");
    let ch = &row_diff["changed"];
    assert_eq!(ch["ref_low"], json!(["20", "30"]), "{payload}");
    assert_eq!(ch["ref_high"], json!(["50", "80"]), "{payload}");
    assert_eq!(
        ch["ref_applies"],
        json!([{"age_max": 17}, {"age_min": 18}]),
        "{payload}"
    );
    Ok(())
}

#[tokio::test]
async fn unlabelled_band_repicks_in_both_directions() -> R {
    use ownhealth_core::observations::{get_observation, supersede_observation};
    use ownhealth_normalize::{BoundsSource, RangeInput, normalize_correction, read_basis, resolve_stored_range};

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");
    let doc_id = document(&mut tx, &f, 0x75u8).await?;
    sqlx::query("update document set language = 'es' where id = $1")
        .bind(doc_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update profile set birth_date = '2008-06-01' where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;

    let printed = "< 200; 0-17 años: < 170";
    // Entered at age 18: unlabelled band (< 200) stores ref_applies = None, flag N.
    let at_18 = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Colesterol total".into(),
            printed_value: "185".into(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: Some(printed.into()),
            printed_flag: None,
            value_num: Some(Decimal::from(185)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: Some(Decimal::from(200)),
            ref_applies: None,
            ref_basis: None,
            specimen: None,
            loinc: Some("2093-3".into()),
            alias_group: "total_cholesterol".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: Some(Decimal::from(185)),
            unit_canonical: Some("mg/dL".into()),
            interpretation: Some("N".into()),
            derivation_version: derivation_version(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-06-15T10:00:00Z")?,
            document_id: Some(doc_id),
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions::new("person"),
    )
    .await?;

    // 18 -> 17: must re-pick child band (< 170) and flag H.
    let prev_18 = get_observation(&mut tx, at_18.id).await?.expect("row at 18");
    let eff_17 = chrono::DateTime::parse_from_rfc3339("2026-05-01T10:00:00Z")?;
    let corr_17 = normalize_correction(
        &mut tx,
        &RowIn {
            profile_id: pid,
            printed_name: "Colesterol total",
            printed_value: "185",
            printed_unit: Some("mg/dL"),
            printed_range: Some(printed),
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::exact(eff_17),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: Some("2093-3"),
            method: None,
            document_id: Some(doc_id),
        },
        &prev_18,
        None,
    )
    .await?;
    assert_eq!(
        corr_17.observation.ref_high,
        Some(Decimal::from(170)),
        "18 -> 17 must pick < 170"
    );
    assert_eq!(
        corr_17.observation.ref_applies,
        Some(json!({"age_min": 0, "age_max": 17}))
    );
    assert_eq!(corr_17.observation.interpretation.as_deref(), Some("H"));

    let at_17 = supersede_observation(
        &mut tx,
        at_18.id,
        &corr_17.observation,
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        "person",
        "correction",
        Some(f.user("alex")),
    )
    .await?;

    // 17 -> 18: must re-pick unlabelled adult band (< 200) and flag N.
    let prev_17 = get_observation(&mut tx, at_17.id).await?.expect("row at 17");
    let eff_18 = chrono::DateTime::parse_from_rfc3339("2026-06-15T10:00:00Z")?;
    let corr_18 = normalize_correction(
        &mut tx,
        &RowIn {
            profile_id: pid,
            printed_name: "Colesterol total",
            printed_value: "185",
            printed_unit: Some("mg/dL"),
            printed_range: Some(printed),
            printed_flag: None,
            timing: ownhealth_core::observations::EffectiveTiming::exact(eff_18),
            lang: "es",
            specimen: None,
            provider: None,
            loinc: Some("2093-3"),
            method: None,
            document_id: Some(doc_id),
        },
        &prev_17,
        None,
    )
    .await?;
    assert_eq!(
        corr_18.observation.ref_high,
        Some(Decimal::from(200)),
        "17 -> 18 must pick < 200"
    );
    assert_eq!(corr_18.observation.ref_applies, None);
    assert_eq!(corr_18.observation.interpretation.as_deref(), Some("N"));

    // 18 -> 17 again (no one-way ratchet): must still re-pick < 170 / H.
    let back_18 = supersede_observation(
        &mut tx,
        at_17.id,
        &corr_18.observation,
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        "person",
        "correction",
        Some(f.user("alex")),
    )
    .await?;
    let prev_back_18 = get_observation(&mut tx, back_18.id).await?.expect("row back at 18");
    let printed_basis = read_basis(
        BoundsSource::Printed,
        Some(ownhealth_normalize::UnitInput::Display("mg/dL")),
        "es",
    );
    let received_basis = read_basis(
        BoundsSource::Received,
        Some(ownhealth_normalize::UnitInput::Ucum("mg/dL")),
        "es",
    );
    let res_again = resolve_stored_range(&RangeInput::stored(&prev_back_18, &printed_basis, None), &aged(17))?;
    assert_eq!(res_again.ref_high(), Some(Decimal::from(170)), "no one-way ratchet");
    assert_eq!(res_again.ref_applies(), Some(json!({"age_min": 0, "age_max": 17})));

    // Negative controls: FHIR received bounds never re-pick; a row with no bounds never gains
    // bounds, and a printed one is judged by the band its printed range gives.
    let res_fhir = resolve_stored_range(&RangeInput::stored(&prev_back_18, &received_basis, None), &aged(17))?;
    assert_eq!(
        res_fhir.ref_high(),
        Some(Decimal::from(200)),
        "FHIR bounds stay untouched"
    );
    assert_eq!(res_fhir.ref_applies(), None);

    let mut no_bounds = prev_back_18.clone();
    no_bounds.ref_low = None;
    no_bounds.ref_high = None;
    no_bounds.ref_applies = None;
    let res_none = resolve_stored_range(&RangeInput::stored(&no_bounds, &received_basis, None), &aged(17))?;
    assert_eq!(res_none.ref_low(), None);
    assert_eq!(res_none.ref_high(), None);
    let res_printed = resolve_stored_range(&RangeInput::stored(&no_bounds, &printed_basis, None), &aged(17))?;
    assert_eq!(res_printed.ref_high(), None, "never gains a bound");
    assert_eq!(res_printed.range().and_then(|r| r.high), Some(Decimal::from(170)));
    Ok(())
}

#[tokio::test]
async fn rederive_computes_age_from_local_date_not_utc_date() -> R {
    use ownhealth_core::observations::{EffectivePrecision, get_observation};

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");
    sqlx::query("update profile set birth_date = '2008-12-07' where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;

    // 2026-12-07T00:30+01:00 is 2026-12-06T23:30Z in UTC: local date is 18th birthday (Adults),
    // while UTC date is still age 17 (Children).
    let committed = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic tzband".into(),
            printed_value: "60".into(),
            printed_unit: None,
            printed_ref_range: Some("Children: 20 - 50; Adults: 30 - 80".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(60)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: Some(Decimal::from(30)),
            ref_high: Some(Decimal::from(80)),
            ref_applies: Some(json!({"age_min": 18})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_tzband".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("N".into()),
            derivation_version: derivation_version(),
            effective_at: chrono::DateTime::parse_from_rfc3339("2026-12-07T00:30:00+01:00")?,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Exact,
            ..CommitOptions::new("person")
        },
    )
    .await?;

    let changed = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(
        changed, 0,
        "rederive must use entered local_date (age 18), not UTC date (age 17)"
    );
    let after = get_observation(&mut tx, committed.id)
        .await?
        .expect("row after rederive");
    assert_eq!(after.ref_low, Some(Decimal::from(30)));
    assert_eq!(after.ref_high, Some(Decimal::from(80)));
    assert_eq!(after.ref_applies, Some(json!({"age_min": 18})));
    assert_eq!(after.interpretation.as_deref(), Some("N"));
    Ok(())
}

#[tokio::test]
async fn rederive_twice_keeps_precision_offset_and_local_date() -> R {
    use ownhealth_core::observations::{EffectivePrecision, get_observation};

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");
    sqlx::query("update profile set birth_date = '2008-12-07' where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;

    let expected_date = chrono::NaiveDate::from_ymd_opt(2026, 12, 7).expect("date");
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-07T00:30:00+01:00")?;
    let make_obs = |name: &str, group: &str| ObservationIn {
        profile_id: pid,
        category: "laboratory".into(),
        source_kind: "clinical".into(),
        printed_name: name.into(),
        printed_value: "60".into(),
        printed_unit: None,
        printed_ref_range: Some("Children: 20 - 50; Adults: 30 - 80".into()),
        printed_flag: None,
        value_num: Some(Decimal::from(60)),
        value_cmp: None,
        value_text: None,
        value_code: None,
        method: None,
        ref_low: Some(Decimal::from(30)),
        ref_high: Some(Decimal::from(80)),
        ref_applies: Some(json!({"age_min": 18})),
        ref_basis: None,
        specimen: None,
        loinc: None,
        alias_group: group.into(),
        unit_ucum: None,
        value_canonical: None,
        unit_canonical: None,
        // Stale flag gives pass 1 a reason to supersede both rows.
        interpretation: Some("H".into()),
        derivation_version: derivation_version(),
        effective_at: at,
        document_id: None,
        candidate_row_id: None,
        report_key: None,
        sensitivity: Vec::new(),
        fhir: None,
    };

    let exact_orig = commit_observation(
        &mut tx,
        &make_obs("Synthetic tz exact", "synthetic_tz_exact"),
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Exact,
            ..CommitOptions::new("person")
        },
    )
    .await?;
    let date_orig = commit_observation(
        &mut tx,
        &make_obs("Synthetic tz date", "synthetic_tz_date"),
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;

    let changed1 = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(changed1, 2, "pass 1 should supersede both stale-flag rows");

    let exact_v2_id: uuid::Uuid = sqlx::query_scalar("select id from observation where supersedes = $1")
        .bind(exact_orig.id)
        .fetch_one(&mut *tx)
        .await?;
    let date_v2_id: uuid::Uuid = sqlx::query_scalar("select id from observation where supersedes = $1")
        .bind(date_orig.id)
        .fetch_one(&mut *tx)
        .await?;

    let exact_v2 = get_observation(&mut tx, exact_v2_id).await?.expect("exact v2");
    assert_eq!(exact_v2.precision(), EffectivePrecision::Exact);
    assert_eq!(exact_v2.effective_date, Some(expected_date));
    assert_eq!(exact_v2.effective_offset_minutes, Some(60));
    assert_eq!(exact_v2.ref_low, Some(Decimal::from(30)));
    assert_eq!(exact_v2.ref_high, Some(Decimal::from(80)));
    assert_eq!(exact_v2.ref_applies, Some(json!({"age_min": 18})));
    assert_eq!(exact_v2.interpretation.as_deref(), Some("N"));

    let date_v2 = get_observation(&mut tx, date_v2_id).await?.expect("date v2");
    assert_eq!(date_v2.precision(), EffectivePrecision::Date);
    assert_eq!(date_v2.effective_date, Some(expected_date));
    assert_eq!(date_v2.effective_at, at.with_timezone(&chrono::Utc));
    assert_eq!(date_v2.effective_offset_minutes, None);
    assert_eq!(date_v2.ref_low, Some(Decimal::from(30)));
    assert_eq!(date_v2.ref_high, Some(Decimal::from(80)));
    assert_eq!(date_v2.ref_applies, Some(json!({"age_min": 18})));
    assert_eq!(date_v2.interpretation.as_deref(), Some("N"));

    // Pass 2 must be a no-op with identical bounds, flag, and date metadata.
    let changed2 = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(changed2, 0, "second rederive must keep local date and make no changes");
    Ok(())
}

#[tokio::test]
async fn rederive_keeps_stored_bounds_when_sex_or_age_cleared() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, ObservationIn, commit_observation, get_observation,
    };
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::rederive;

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");

    let at = chrono::DateTime::parse_from_rfc3339("2025-05-10T12:00:00Z")?;
    let sex_orig = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Syntheticsexband".into(),
            printed_value: "185".into(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: Some("<200; Men: <170".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(185)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: Some(Decimal::from(170)),
            ref_applies: Some(json!({"sex": "male"})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "syntheticsexband".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("H".into()),
            derivation_version: "v".into(),
            effective_at: at,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;

    let age_orig = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Syntheticageband".into(),
            printed_value: "185".into(),
            printed_unit: Some("mg/dL".into()),
            printed_ref_range: Some("<200; 0-17 años: <170".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(185)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: Some(Decimal::from(170)),
            ref_applies: Some(json!({"age_min": 0, "age_max": 17})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "syntheticageband".into(),
            unit_ucum: Some("mg/dL".into()),
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("H".into()),
            derivation_version: "v".into(),
            effective_at: at,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;

    // Clear both sex and birth_date: rederive must keep stored bounds and H flag on both rows.
    sqlx::query("update profile set sex_at_birth = null, birth_date = null where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;
    let changed = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(changed, 0, "clearing sex/birth_date must not fall back to default band");
    let s_row = get_observation(&mut tx, sex_orig.id).await?.expect("sex row");
    assert_eq!(s_row.ref_high, Some(Decimal::from(170)));
    assert_eq!(s_row.ref_applies, Some(json!({"sex": "male"})));
    assert_eq!(s_row.interpretation.as_deref(), Some("H"));
    let a_row = get_observation(&mut tx, age_orig.id).await?.expect("age row");
    assert_eq!(a_row.ref_high, Some(Decimal::from(170)));
    assert_eq!(a_row.ref_applies, Some(json!({"age_min": 0, "age_max": 17})));
    assert_eq!(a_row.interpretation.as_deref(), Some("H"));

    // Known non-matching sex (F) must still allow picking the unlabelled default <200.
    sqlx::query("update profile set sex_at_birth = 'female' where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;
    let changed_f = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(changed_f, 1, "known sex F should pick default <200 band");
    let s_v2_id: uuid::Uuid = sqlx::query_scalar("select id from observation where supersedes = $1")
        .bind(sex_orig.id)
        .fetch_one(&mut *tx)
        .await?;
    let s_v2 = get_observation(&mut tx, s_v2_id).await?.expect("sex v2");
    assert_eq!(s_v2.ref_high, Some(Decimal::from(200)));
    assert_eq!(s_v2.ref_applies, None);
    assert_eq!(s_v2.interpretation.as_deref(), Some("N"));
    Ok(())
}

#[tokio::test]
async fn date_correction_to_non_numeric_band_keeps_stored_numeric_bounds() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, ObservationIn, commit_observation, get_observation,
    };
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::{BoundsSource, RangeInput, read_basis, resolve_stored_range};

    let printed = read_basis(
        BoundsSource::Printed,
        Some(ownhealth_normalize::UnitInput::Display("U/mL")),
        "en",
    );
    let received = read_basis(
        BoundsSource::Received,
        Some(ownhealth_normalize::UnitInput::Ucum("U/mL")),
        "en",
    );
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");
    let at = chrono::DateTime::parse_from_rfc3339("2025-05-10T12:00:00Z")?;
    let orig = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic mixed band".into(),
            printed_value: "50".into(),
            printed_unit: Some("U/mL".into()),
            printed_ref_range: Some("Children: <40; Adults: Negative".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(50)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: Some(Decimal::from(40)),
            ref_applies: Some(json!({"age_max": 17})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_mixed_band".into(),
            unit_ucum: Some("U/mL".into()),
            value_canonical: Some(Decimal::from(50)),
            unit_canonical: Some("U/mL".into()),
            interpretation: Some("H".into()),
            derivation_version: "v".into(),
            effective_at: at,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        },
    )
    .await?;
    let mut row = get_observation(&mut tx, orig.id).await?.expect("orig");

    // At 18 the picked band is the text-only Adults: Negative, which cannot judge the number 50:
    // the stored numeric bound 40 is kept and is also the range that judges the value.
    let at_18 = resolve_stored_range(&RangeInput::stored(&row, &printed, None), &aged(18))?;
    assert!(matches!(
        at_18.outcome(),
        ownhealth_normalize::RangeOutcome::KeptStored(_)
    ));
    assert_eq!(at_18.range().and_then(|r| r.high), Some(Decimal::from(40)));
    assert_eq!(at_18.range().and_then(|r| r.text_code.as_deref()), None);
    assert_eq!(at_18.ref_high(), Some(Decimal::from(40)));
    assert_eq!(at_18.ref_applies(), Some(json!({"age_max": 17})));

    // A correction is judged on the value it stores, never the one it replaces. The number 50
    // corrected to `Negative` at 18 drops the number's bound and is judged by Adults: Negative.
    let to_text = resolve_stored_range(&RangeInput::replacing(&row, &printed, None, None), &aged(18))?;
    assert!(matches!(
        to_text.outcome(),
        ownhealth_normalize::RangeOutcome::PrintedBand(_)
    ));
    assert_eq!(to_text.range().and_then(|r| r.text_code.as_deref()), Some("negative"));
    assert_eq!((to_text.ref_low(), to_text.ref_high()), (None, None));
    assert_eq!(to_text.ref_applies(), Some(json!({"age_min": 18})));
    // Received bounds are the source's: the same number corrected to `Negative` keeps them as
    // received, and only the text band picked now judges the text.
    let received_text = resolve_stored_range(&RangeInput::replacing(&row, &received, None, None), &aged(18))?;
    assert!(matches!(
        received_text.outcome(),
        ownhealth_normalize::RangeOutcome::Received { .. }
    ));
    assert_eq!(
        received_text.range().and_then(|r| r.text_code.as_deref()),
        Some("negative")
    );
    assert_eq!(
        (received_text.ref_low(), received_text.ref_high()),
        (None, Some(Decimal::from(40)))
    );
    assert_eq!(received_text.ref_applies(), Some(json!({"age_max": 17})));
    // A text row that kept the bound, corrected to the number 50, is judged by that bound.
    let mut text_row = row.clone();
    text_row.value_num = None;
    let to_number = resolve_stored_range(
        &RangeInput::replacing(&text_row, &printed, Some(Decimal::from(50)), Some("U/mL")),
        &aged(18),
    )?;
    assert!(matches!(
        to_number.outcome(),
        ownhealth_normalize::RangeOutcome::KeptStored(_)
    ));
    assert_eq!(to_number.range().and_then(|r| r.high), Some(Decimal::from(40)));
    assert_eq!(to_number.ref_applies(), Some(json!({"age_max": 17})));

    // The persisted judgement agrees: rederive at age 18 keeps the bound and the H flag.
    sqlx::query("update profile set birth_date = '2007-05-10' where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;
    ownhealth_normalize::rederive(&mut tx, Some(pid), None).await?;
    let current: (Option<Decimal>, Option<String>) = sqlx::query_as(
        "select ref_high, interpretation from observation where profile_id = $1 \
         and printed_name = 'Synthetic mixed band' and superseded_at is null",
    )
    .bind(pid)
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(current, (Some(Decimal::from(40)), Some("H".into())));

    // Moving back to age 17 still sees the stored numeric bound and restores Children: <40.
    row.ref_low = at_18.ref_low();
    row.ref_high = at_18.ref_high();
    row.ref_applies = at_18.ref_applies();
    let back_17 = resolve_stored_range(&RangeInput::stored(&row, &printed, None), &aged(17))?;
    assert_eq!(back_17.range().and_then(|r| r.high), Some(Decimal::from(40)));
    assert_eq!(back_17.ref_high(), Some(Decimal::from(40)));
    assert_eq!(back_17.ref_applies(), Some(json!({"age_max": 17})));
    Ok(())
}

#[tokio::test]
async fn rederive_keeps_titre_flag_and_applies_when_birth_date_removed() -> R {
    use ownhealth_core::observations::{
        CommitOptions, EffectivePrecision, ObservationIn, commit_observation, get_observation,
    };
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    use ownhealth_normalize::rederive;

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");
    let at = chrono::DateTime::parse_from_rfc3339("2025-05-10T12:00:00Z")?;

    let orig = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "ANA titer".into(),
            printed_value: "1/60".into(),
            printed_unit: None,
            printed_ref_range: Some("Children: <1/40; Adults: <1/80".into()),
            printed_flag: None,
            value_num: None,
            value_cmp: None,
            value_text: Some("1/60".into()),
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: None,
            ref_applies: Some(json!({"age_max": 17})),
            ref_basis: None,
            specimen: None,
            loinc: Some("5048-4".into()),
            alias_group: "ana_titre".into(),
            unit_ucum: None,
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("A".into()),
            derivation_version: "v".into(),
            effective_at: at,
            document_id: None,
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("import")
        },
    )
    .await?;

    sqlx::query("update profile set birth_date = null where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;
    let changed = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(changed, 0, "removing birth_date must keep titre flag and ref_applies");
    let kept = get_observation(&mut tx, orig.id).await?.expect("kept");
    assert_eq!(kept.ref_applies, Some(json!({"age_max": 17})));
    assert_eq!(kept.interpretation.as_deref(), Some("A"));

    // Setting birth_date to an adult (30y old) must update both ref_applies and interpretation.
    sqlx::query("update profile set birth_date = '1995-01-01' where id = $1")
        .bind(pid)
        .execute(&mut *tx)
        .await?;
    let changed_adult = rederive(&mut tx, Some(pid), None).await?;
    assert_eq!(
        changed_adult, 1,
        "known adult birth_date must update titre band and flag"
    );
    let v2_id: uuid::Uuid = sqlx::query_scalar("select id from observation where supersedes = $1")
        .bind(orig.id)
        .fetch_one(&mut *tx)
        .await?;
    let v2 = get_observation(&mut tx, v2_id).await?.expect("v2");
    assert_eq!(v2.ref_applies, Some(json!({"age_min": 18})));
    assert_eq!(v2.interpretation.as_deref(), Some("N"));
    Ok(())
}

#[tokio::test]
async fn parsed_titre_rejects_incompatible_unit_and_accepts_unitless() -> R {
    use ownhealth_normalize::{DeriveIn, derive};

    // (printed value, printed unit, unit check fails): an annotated titre is a titre for the unit
    // check too, a substance fraction (including annotated UCUM `mmol/mol{ratio}`) is never a
    // titre unit, and a placeholder cell or dimensionless `"1"` passes
    let cases = [
        ("1/160", Some("mg/dL"), true),
        ("1/320 (AC-4)", Some("mg/dL"), true),
        ("1/160", Some("mmol/mol"), true),
        ("1/320 (AC-4)", Some("mmol/mol"), true),
        ("1/160", Some("mmol/mol{ratio}"), true),
        ("1/320 (AC-4)", Some("mmol/mol{ratio}"), true),
        ("1/160", Some("1"), false),
        ("1/160", None, false),
        ("1/160", Some("-"), false),
        ("1/320 (AC-4)", None, false),
        ("1/320 (AC-4)", Some("-"), false),
    ];
    for (printed, unit, fails) in cases {
        let (_d, _r, checks) = derive(
            None,
            &DeriveIn {
                printed_name: "ANA",
                printed_unit: unit,
                unit_ucum: None,
                value: None,
                comparator: None,
                text_code: None,
                printed_value: Some(printed),
                range: None,
                printed_flag: None,
                lang: "en",
                specimen: None,
                method: None,
                provider: None,
                loinc: Some("5048-4"),
                household_id: None,
                profile_id: None,
            },
        )
        .await?;
        let mismatch = checks
            .iter()
            .any(|c| !c.ok && c.reason.as_deref() == Some("unit_dimension_mismatch"));
        assert_eq!(mismatch, fails, "{printed} in {unit:?}: {checks:?}");
        if !fails {
            assert!(
                checks.iter().any(|c| c.ok && c.name == "unit_dimension"),
                "{printed} in {unit:?} is checked and passes: {checks:?}"
            );
        }
        if !fails && printed == "1/160" {
            assert!(
                checks.iter().all(|c| c.ok),
                "{printed} in {unit:?} stays valid: {checks:?}"
            );
        }
    }
    Ok(())
}

/// A range judges only a number on its own scale. A Spanish `/uL` report prints `2.234` for 2234,
/// and with no unit the same text reads 2.234: a correction that clears the unit reads the range
/// again without it and stores that unit as the basis, so the cutoff of the old scale never stays.
/// A value on the `10^3/uL` scale reads the text the same as `/uL`, so no cutoff judges it.
/// Restoring `/uL` reads the range again, and rederive reads it on the stored basis the same way.
#[tokio::test]
async fn a_cleared_unit_reads_the_range_again_never_on_another_scale() -> R {
    use ownhealth_core::observations::get_observation;
    use ownhealth_normalize::{BoundsSource, RangeInput, RangeOutcome, read_basis, resolve_stored_range};

    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");
    let doc_id = document(&mut tx, &f, 0x76u8).await?;
    let committed = commit_observation(
        &mut tx,
        &ObservationIn {
            profile_id: pid,
            category: "laboratory".into(),
            source_kind: "clinical".into(),
            printed_name: "Synthetic recuento".into(),
            printed_value: "1000".into(),
            printed_unit: Some("/uL".into()),
            printed_ref_range: Some("Niños: <1234; Adultos: <2.234".into()),
            printed_flag: None,
            value_num: Some(Decimal::from(1000)),
            value_cmp: None,
            value_text: None,
            value_code: None,
            method: None,
            ref_low: None,
            ref_high: Some(Decimal::from(1234)),
            ref_applies: Some(json!({"age_max": 17})),
            ref_basis: None,
            specimen: None,
            loinc: None,
            alias_group: "synthetic_recuento".into(),
            unit_ucum: Some("/uL".into()),
            value_canonical: None,
            unit_canonical: None,
            interpretation: Some("N".into()),
            derivation_version: "test".into(),
            effective_at: when(),
            document_id: Some(doc_id),
            candidate_row_id: None,
            report_key: None,
            sensitivity: Vec::new(),
            fhir: None,
        },
        &SrcRef::New(SrcIn::manual(Some(f.user("alex")))),
        CommitOptions::new("person"),
    )
    .await?;
    let row = get_observation(&mut tx, committed.id).await?.expect("row");
    let value = Some(Decimal::from(1001));
    let basis = read_basis(
        BoundsSource::Printed,
        Some(ownhealth_normalize::UnitInput::Display("/uL")),
        "es",
    );

    // unit cleared at 18: the adult band read with no unit replaces the `/uL` cutoff
    let cleared = resolve_stored_range(&RangeInput::replacing(&row, &basis, value, None), &aged(18))?;
    assert!(
        matches!(cleared.outcome(), RangeOutcome::Band(_)),
        "{:?}",
        cleared.outcome()
    );
    assert_eq!(cleared.ref_high(), Some(Decimal::new(2234, 3)));
    assert_eq!(cleared.ref_applies(), Some(json!({"age_min": 18})));
    assert_eq!(cleared.basis().unit, None);
    // a value on the 10^3 scale reads the text as `/uL` does: no per-µL cutoff judges it
    let thousands = resolve_stored_range(
        &RangeInput::replacing(&row, &basis, Some(Decimal::from(3)), Some("10^3/uL")),
        &aged(18),
    )?;
    assert_eq!(thousands.outcome(), &RangeOutcome::None);
    assert_eq!(thousands.basis(), &basis);

    // unit kept at 18: same reading, so the adult band re-picks at 2234
    let kept = resolve_stored_range(&RangeInput::replacing(&row, &basis, value, Some("/uL")), &aged(18))?;
    assert!(matches!(kept.outcome(), RangeOutcome::Band(_)), "{:?}", kept.outcome());
    assert_eq!(kept.ref_high(), Some(Decimal::from(2234)));
    assert_eq!(kept.ref_applies(), Some(json!({"age_min": 18})));

    // the row as the cleared correction stored it: rederive reads it on its new basis and agrees,
    // and `/uL` restored reads the adult band at 2234 again
    let mut stored = row.clone();
    stored.printed_unit = None;
    stored.ref_high = cleared.ref_high();
    stored.ref_applies = cleared.ref_applies();
    let again = resolve_stored_range(&RangeInput::stored(&stored, cleared.basis(), None), &aged(18))?;
    assert_eq!(again.ref_high(), cleared.ref_high());
    assert_eq!(again.basis(), cleared.basis());
    let restored = resolve_stored_range(
        &RangeInput::replacing(&stored, cleared.basis(), value, Some("/uL")),
        &aged(18),
    )?;
    assert_eq!(restored.ref_high(), Some(Decimal::from(2234)));
    assert_eq!(restored.basis(), &basis);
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

/// #397: a method the LOINC the source sent implies is as explicit as a printed method, never
/// alias-derived; the same method an alias gave is.
#[tokio::test]
async fn a_method_from_an_explicit_code_is_not_alias_derived() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let direct = AliasIn {
        lang: None,
        ..alias(f.household_id, "LDL casa", "ldl_c", Some("18262-6"))
    };
    add_alias(&mut tx, &direct).await?;
    let derived = |n: &Normalized| n.observation.ref_basis.as_ref().map(|b| b.method_derived);
    let coded = row_with(
        &mut tx,
        &f,
        "LDL colesterol",
        "97",
        Some("mg/dL"),
        Some("< 130"),
        Opt {
            loinc: Some("18262-6"),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(coded.observation.method.as_deref(), Some("direct"));
    assert_eq!(derived(&coded), Some(false));
    let aliased = row_with(
        &mut tx,
        &f,
        "LDL casa",
        "97",
        Some("mg/dL"),
        Some("< 130"),
        Opt::default(),
    )
    .await?;
    assert_eq!(aliased.observation.method.as_deref(), Some("direct"));
    assert_eq!(derived(&aliased), Some(true));
    // a row stored with the origin read the old way is rewritten for its origin alone: nothing
    // else about it changes, and a later alias change must not find its method pinned wrong.
    // It is stored as the import it is: its code is the source's (`received`), which is what
    // tells it apart from the same code an alias gave.
    let mut stale = coded.clone();
    if let Some(b) = stale.observation.ref_basis.as_mut() {
        b.method_derived = true;
    }
    let stored = commit_observation(
        &mut tx,
        &stale.observation,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("import"),
    )
    .await?;
    assert_eq!(rederive(&mut tx, Some(f.profile("alex")), None).await?, 1);
    let now: Option<bool> = sqlx::query_scalar(
        "select (ref_basis->>'method_derived')::boolean from observation where supersedes = $1 and status = 'current'",
    )
    .bind(stored.id)
    .fetch_one(&mut *tx)
    .await?;
    assert_ne!(now, Some(true), "the explicit code's method is not alias-derived");
    Ok(())
}

/// A `normalize.rederive` job for `profile`, created and finished the given minutes ago.
async fn past_job(
    c: &mut PgConnection,
    profile: Uuid,
    key: Option<&str>,
    state: &str,
    created: i32,
    finished: Option<i32>,
) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "insert into job (queue, kind, payload, dedupe_key, state, created_at, finished_at) \
         values ('core', 'normalize.rederive', jsonb_build_object('profile_id', $1::text), $2, $3, \
                 now() - make_interval(mins => $4), now() - make_interval(mins => $5)) returning id",
    )
    .bind(profile)
    .bind(key)
    .bind(state)
    .bind(created)
    .bind(finished)
    .fetch_one(c)
    .await?)
}

/// Issue 532: a start re-derives the results an older build stored before it knew whom a range is for,
/// also when that build finished its own pass: release 1.0.6 (0.1.4), and a build of main between
/// releases (0.1.9) with the same tables as this one. A result this version stored is left alone.
#[tokio::test]
async fn results_an_older_build_already_passed_are_queued_again_at_start() -> R {
    let now = derivation_version();
    let (_, tables) = now.split_once("+t").ok_or_else(|| anyhow::anyhow!("{now}"))?;
    let main = format!("norm-0.1.9+t{tables}");
    for (stored, done, expected) in [
        ("norm-0.1.4+t00000000", false, 1),
        ("norm-0.1.4+t00000000", true, 1),
        (main.as_str(), false, 1),
        (main.as_str(), true, 1),
        (now.as_str(), false, 0),
    ] {
        let db = TestDb::new().await?;
        let mut tx = db.pool.begin().await?;
        let f = family(&mut tx).await?;
        let mut n = row(&mut tx, &f, "Glucosa", "95", "mg/dL", Some("70 - 100")).await?;
        n.observation.derivation_version = stored.into();
        commit(&mut tx, &n, None).await?;
        if done {
            let alex = f.profile("alex");
            let key = format!("normalize.rederive:{stored}:{alex}");
            let job = past_job(&mut tx, alex, Some(&key), "done", 30, Some(20)).await?;
            sqlx::query("update job set result = jsonb_build_object('derivation_version', $2::text) where id = $1")
                .bind(job)
                .bind(stored)
                .execute(&mut *tx)
                .await?;
        }
        let queued = enqueue_outdated(&mut tx).await?;
        assert_eq!(queued, expected, "stored by {stored}, its own pass done: {done}");
        assert_eq!(enqueue_outdated(&mut tx).await?, 0, "queued twice for {stored}");
    }
    Ok(())
}

/// Issue 531: the re-derivation of a corrected sex at birth ran out of retries. The result keeps the
/// flag of the old sex, under the current version, until a start queues the profile again. A repair
/// that is lost too is queued again by the next start, and one that ran is not.
#[tokio::test]
async fn a_lost_rederivation_of_a_corrected_sex_is_queued_again_at_start() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let alex = f.profile("alex");
    let sex = "update profile set sex_at_birth = $2 where id = $1";
    sqlx::query(sex).bind(alex).bind("male").execute(&mut *tx).await?;
    let range = "Hombres: 13,5 - 17,5; Mujeres: 12,0 - 16,0";
    commit_row(&mut tx, &f, "Hemoglobina", "13,0", "g/dL", range).await?;
    let flag = "select interpretation from observation where profile_id = $1 and status = 'current' \
                and superseded_at is null";
    let before: Option<String> = sqlx::query_scalar(flag).bind(alex).fetch_one(&mut *tx).await?;
    assert_eq!(before.as_deref(), Some("L"));

    sqlx::query(sex).bind(alex).bind("female").execute(&mut *tx).await?;
    let key = format!("normalize.rederive:identity:{alex}");
    let lost = past_job(&mut tx, alex, Some(&key), "dead", 30, Some(10)).await?;
    assert_eq!(enqueue_outdated(&mut tx).await?, 1);
    assert_eq!(enqueue_outdated(&mut tx).await?, 0, "a second start queued another");
    let (repair, payload): (i64, Value) =
        sqlx::query_as("select id, payload from job where state = 'queued' and dedupe_key = $1")
            .bind(format!("{key}:repair:{lost}"))
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(payload, json!({"profile_id": alex.to_string()}));

    let end = "update job set state = $2, finished_at = now() where id = $1";
    sqlx::query(end).bind(repair).bind("dead").execute(&mut *tx).await?;
    assert_eq!(
        enqueue_outdated(&mut tx).await?,
        1,
        "the lost repair was not queued again"
    );
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 1);
    let after: Option<String> = sqlx::query_scalar(flag).bind(alex).fetch_one(&mut *tx).await?;
    assert_eq!(after.as_deref(), Some("N"));
    sqlx::query("update job set state = 'done', finished_at = now() where state = 'queued'")
        .execute(&mut *tx)
        .await?;
    assert_eq!(
        enqueue_outdated(&mut tx).await?,
        0,
        "a repair that ran was queued again"
    );
    Ok(())
}

/// Issue 531: which lost job is queued again. One for a corrected identity is, under each key it can
/// have, unless a later re-derivation of the same profile read the corrected values.
#[tokio::test]
async fn only_a_rederivation_created_after_a_lost_one_ended_replaces_it() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let (alex, sam) = (f.profile("alex"), f.profile("sam"));
    let identity = format!("normalize.rederive:identity:{sam}");
    let next = format!("{identity}:next");
    let version = format!("normalize.rederive:{}:{sam}", derivation_version());
    let mut queued = Vec::new();
    // each lost job ended 10 minutes ago
    for (case, key, other) in [
        ("alone", Some(&identity), None),
        ("follow-up", Some(&next), None),
        ("no key", None, None),
        ("of a version", Some(&version), None),
        (
            "done, created before",
            Some(&identity),
            Some((sam, "done", 20, Some(5))),
        ),
        (
            "running, created before",
            Some(&identity),
            Some((sam, "running", 20, None)),
        ),
        ("done, created after", Some(&identity), Some((sam, "done", 5, Some(2)))),
        (
            "running, created after",
            Some(&identity),
            Some((sam, "running", 5, None)),
        ),
        ("queued", Some(&identity), Some((sam, "queued", 20, None))),
        ("another profile", Some(&identity), Some((alex, "done", 5, Some(2)))),
    ] {
        sqlx::query("delete from job").execute(&mut *tx).await?;
        past_job(&mut tx, sam, key.map(String::as_str), "dead", 30, Some(10)).await?;
        if let Some((profile, state, created, finished)) = other {
            let key = format!("normalize.rederive:other:{profile}");
            past_job(&mut tx, profile, Some(&key), state, created, finished).await?;
        }
        queued.push((case, enqueue_outdated(&mut tx).await?));
    }
    assert_eq!(
        queued,
        [
            ("alone", 1),
            ("follow-up", 1),
            ("no key", 1),
            ("of a version", 0),
            ("done, created before", 1),
            ("running, created before", 1),
            ("done, created after", 0),
            ("running, created after", 0),
            ("queued", 0),
            ("another profile", 1),
        ]
    );
    Ok(())
}

/// Issue 531: a lost job whose payload names no profile on file neither fails the start nor queues
/// anything, and one with no end time is queued again once, not at every start.
#[tokio::test]
async fn a_malformed_lost_rederivation_does_not_stop_the_others() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let (alex, sam) = (f.profile("alex"), f.profile("sam"));
    for payload in [
        json!({"profile_id": "not-a-uuid"}),
        json!({"profile_id": 7}),
        json!({"profile_id": Uuid::new_v4().to_string()}),
    ] {
        let key = format!("normalize.rederive:identity:{alex}");
        let bad = past_job(&mut tx, alex, Some(&key), "dead", 30, Some(10)).await?;
        sqlx::query("update job set payload = $2 where id = $1")
            .bind(bad)
            .bind(payload)
            .execute(&mut *tx)
            .await?;
    }
    let key = format!("normalize.rederive:identity:{sam}");
    let lost = past_job(&mut tx, sam, Some(&key), "dead", 30, None).await?;
    // it can be older than a correction that joined the lost job, so it replaces nothing
    past_job(&mut tx, sam, None, "done", 20, Some(15)).await?;
    let first = enqueue_outdated(&mut tx).await.map_err(|e| e.to_string());
    assert_eq!(first, Ok(1));
    let queued: Vec<String> = sqlx::query_scalar("select dedupe_key from job where state = 'queued'")
        .fetch_all(&mut *tx)
        .await?;
    assert_eq!(queued, [format!("{key}:repair:{lost}")]);
    sqlx::query("update job set state = 'done', finished_at = now() where state = 'queued'")
        .execute(&mut *tx)
        .await?;
    assert_eq!(enqueue_outdated(&mut tx).await?, 0, "it is queued at every start");
    Ok(())
}

/// Issue 584: the server stopped while a re-derivation ran for the last time. The start finds the job
/// still running and queues the profile again; the reaper marks it dead only later. No later start
/// queues it once more, and a job with attempts left needs no other.
#[tokio::test]
async fn a_rederivation_left_running_on_its_last_attempt_is_queued_again_at_start() -> R {
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let sam = family(&mut c).await?.profile("sam");
    let identity = format!("normalize.rederive:identity:{sam}");
    let version = format!("normalize.rederive:{}:{sam}", derivation_version());
    let mut queued = Vec::new();
    for (case, key, attempts, lease) in [
        ("lease over", Some(&identity), 5, -60),
        ("lease not over", Some(&identity), 5, 240),
        ("no key", None, 5, 240),
        ("of a version", Some(&version), 5, 240),
        ("attempts left", Some(&identity), 4, 240),
    ] {
        sqlx::query("delete from job").execute(&mut *c).await?;
        let job = past_job(&mut c, sam, key.map(String::as_str), "running", 30, None).await?;
        let lock = "update job set attempts = $2, max_attempts = 5, locked_by = 'stopped', \
                    locked_until = now() + make_interval(secs => $3) where id = $1";
        sqlx::query(lock)
            .bind(job)
            .bind(attempts)
            .bind(f64::from(lease))
            .execute(&mut *c)
            .await?;
        let start = enqueue_outdated(&mut c).await?;
        sqlx::query(lock)
            .bind(job)
            .bind(attempts)
            .bind(-1.0)
            .execute(&mut *c)
            .await?;
        assert_eq!(ownhealth_core::jobs::reap_expired(&db.pool).await?, 1, "{case}");
        let state: String = sqlx::query_scalar("select state from job where id = $1")
            .bind(job)
            .fetch_one(&mut *c)
            .await?;
        let waiting = enqueue_outdated(&mut c).await?;
        sqlx::query("update job set state = 'done', finished_at = now() where state = 'queued'")
            .execute(&mut *c)
            .await?;
        let ran = enqueue_outdated(&mut c).await?;
        queued.push((case, start, state, waiting, ran));
    }
    let dead = || "dead".to_string();
    assert_eq!(
        queued,
        [
            ("lease over", 1, dead(), 0, 0),
            ("lease not over", 1, dead(), 0, 0),
            ("no key", 1, dead(), 0, 0),
            ("of a version", 1, dead(), 0, 0),
            ("attempts left", 0, "queued".to_string(), 0, 0),
        ]
    );
    Ok(())
}

/// Leaves `job` running on try `attempts` of 5, for a worker whose lease ended.
async fn worker_died(c: &mut PgConnection, job: i64, attempts: i32) -> R {
    sqlx::query(
        "update job set state = 'running', attempts = $2, max_attempts = 5, locked_by = 'stopped', \
         finished_at = null, locked_until = now() - interval '1 minute' where id = $1",
    )
    .bind(job)
    .bind(attempts)
    .execute(c)
    .await?;
    Ok(())
}

/// The state and key of every job but `lost`, oldest first.
async fn jobs_after(c: &mut PgConnection, lost: i64) -> anyhow::Result<Vec<(String, Option<String>)>> {
    Ok(
        sqlx::query_as("select state, dedupe_key from job where id <> $1 order by id")
            .bind(lost)
            .fetch_all(c)
            .await?,
    )
}

/// Issue 584: a worker dies on the last attempt while the service runs. No start comes, so the reaper that
/// marks the job dead queues the profile again, once, and a job that is a repair itself gets no other.
#[tokio::test]
async fn i584_the_reaper_queues_a_rederivation_that_lost_its_last_worker() -> R {
    use ownhealth_core::jobs::reap_expired;
    ownhealth_normalize::register();
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let sam = family(&mut c).await?.profile("sam");
    let identity = format!("normalize.rederive:identity:{sam}");
    let next = format!("{identity}:next");
    let version = format!("normalize.rederive:{}:{sam}", derivation_version());
    let repair = format!("{identity}:repair:1");
    for (case, key, attempts, repaired) in [
        ("identity", Some(&identity), 5, true),
        ("follow-up", Some(&next), 5, true),
        ("no key", None, 5, true),
        ("of a version", Some(&version), 5, true),
        ("a repair", Some(&repair), 5, false),
        ("attempts left", Some(&identity), 4, false),
    ] {
        sqlx::query("delete from job").execute(&mut *c).await?;
        let lost = past_job(&mut c, sam, key.map(String::as_str), "running", 30, None).await?;
        worker_died(&mut c, lost, attempts).await?;
        assert_eq!(reap_expired(&db.pool).await?, 1, "{case}");
        let expected = if repaired {
            vec![("queued".to_string(), Some(format!("{identity}:repair:{lost}")))]
        } else {
            Vec::new()
        };
        assert_eq!(jobs_after(&mut c, lost).await?, expected, "{case}");
        assert_eq!(reap_expired(&db.pool).await?, 0, "{case}");
        assert_eq!(jobs_after(&mut c, lost).await?, expected, "{case}: reaped twice");
    }

    // another kind of job, and one that names no profile on file, get nothing
    sqlx::query("delete from job").execute(&mut *c).await?;
    let other = past_job(&mut c, sam, None, "running", 30, None).await?;
    worker_died(&mut c, other, 5).await?;
    sqlx::query("update job set kind = 'synthetic.other' where id = $1")
        .bind(other)
        .execute(&mut *c)
        .await?;
    assert_eq!(reap_expired(&db.pool).await?, 1);
    assert!(jobs_after(&mut c, other).await?.is_empty());
    for payload in [
        json!({}),
        json!({"profile_id": "not-a-uuid"}),
        json!({"profile_id": Uuid::new_v4().to_string()}),
    ] {
        sqlx::query("delete from job").execute(&mut *c).await?;
        let bad = past_job(&mut c, sam, None, "running", 30, None).await?;
        worker_died(&mut c, bad, 5).await?;
        sqlx::query("update job set payload = $2 where id = $1")
            .bind(bad)
            .bind(&payload)
            .execute(&mut *c)
            .await?;
        assert_eq!(reap_expired(&db.pool).await?, 1, "{payload}");
        assert!(jobs_after(&mut c, bad).await?.is_empty(), "{payload}");
    }
    Ok(())
}

/// Issue 584: a re-derivation that kills every worker ends. Its repair is not repaired by the reaper; the
/// next start queues one more, as it always did.
#[tokio::test]
async fn i584_a_rederivation_that_kills_every_worker_ends() -> R {
    use ownhealth_core::jobs::reap_expired;
    ownhealth_normalize::register();
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let sam = family(&mut c).await?.profile("sam");
    let key = format!("normalize.rederive:identity:{sam}");
    past_job(&mut c, sam, Some(&key), "running", 30, None).await?;
    let mut rounds = 0;
    loop {
        // every job left dies on its last attempt
        let left: Vec<i64> = sqlx::query_scalar("select id from job where state in ('queued', 'running') order by id")
            .fetch_all(&mut *c)
            .await?;
        if left.is_empty() {
            break;
        }
        rounds += 1;
        assert!(rounds <= 2, "the reaper queues a re-derivation without end");
        for job in left {
            worker_died(&mut c, job, 5).await?;
        }
        reap_expired(&db.pool).await?;
    }
    assert_eq!(rounds, 2, "the lost job, then its one repair");
    assert_eq!(enqueue_outdated(&mut c).await?, 1);
    Ok(())
}

/// Issue 584: the start and the reaper both see the lost job. Whichever is first queues the repair, and the
/// other adds none, whatever became of the repair meanwhile.
#[tokio::test]
async fn i584_a_start_and_the_reaper_queue_one_repair_in_either_order() -> R {
    use ownhealth_core::jobs::reap_expired;
    ownhealth_normalize::register();
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let sam = family(&mut c).await?.profile("sam");
    let key = format!("normalize.rederive:identity:{sam}");
    for state in ["queued", "running", "done", "dead"] {
        sqlx::query("delete from job").execute(&mut *c).await?;
        let lost = past_job(&mut c, sam, Some(&key), "running", 30, None).await?;
        worker_died(&mut c, lost, 5).await?;
        assert_eq!(enqueue_outdated(&mut c).await?, 1, "{state}");
        sqlx::query(
            "update job set state = $2, finished_at = case when $2 in ('done', 'dead') then now() end, \
             locked_until = case when $2 = 'running' then now() + interval '4 minutes' end where id <> $1",
        )
        .bind(lost)
        .bind(state)
        .execute(&mut *c)
        .await?;
        assert_eq!(reap_expired(&db.pool).await?, 1, "{state}");
        let after = jobs_after(&mut c, lost).await?;
        assert_eq!(after, [(state.to_string(), Some(format!("{key}:repair:{lost}")))]);
    }
    // the reaper first
    sqlx::query("delete from job").execute(&mut *c).await?;
    let lost = past_job(&mut c, sam, Some(&key), "running", 30, None).await?;
    worker_died(&mut c, lost, 5).await?;
    assert_eq!(reap_expired(&db.pool).await?, 1);
    assert_eq!(enqueue_outdated(&mut c).await?, 0, "the start queued a second repair");
    sqlx::query("update job set state = 'done', finished_at = now() where state = 'queued'")
        .execute(&mut *c)
        .await?;
    assert_eq!(
        enqueue_outdated(&mut c).await?,
        0,
        "the start repeats a repair that ran"
    );
    assert_eq!(jobs_after(&mut c, lost).await?.len(), 1);
    Ok(())
}

/// Issue 584: the reaper meets a start whose repair is queued, and even over, before the start commits. It
/// waits for the start and finds that repair.
#[tokio::test]
async fn i584_the_reaper_waits_for_a_start_that_repairs_the_same_job() -> R {
    use ownhealth_core::jobs::reap_expired;
    ownhealth_normalize::register();
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let sam = family(&mut c).await?.profile("sam");
    let key = format!("normalize.rederive:identity:{sam}");
    let lost = past_job(&mut c, sam, Some(&key), "running", 30, None).await?;
    worker_died(&mut c, lost, 5).await?;

    let mut start = db.pool.begin().await?;
    let starter: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *start)
        .await?;
    assert_eq!(enqueue_outdated(&mut start).await?, 1);
    sqlx::query("update job set state = 'done', finished_at = now() where id <> $1")
        .bind(lost)
        .execute(&mut *start)
        .await?;
    let committing = async {
        let mut waited = false;
        for _ in 0..200 {
            waited = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity where datname = current_database() \
                 and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(starter)
            .fetch_one(&mut *c)
            .await?;
            if waited {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        start.commit().await?;
        Ok::<_, anyhow::Error>(waited)
    };
    let (reaped, waited) = tokio::join!(reap_expired(&db.pool), committing);
    assert_eq!(reaped?, 1);
    assert_eq!(
        jobs_after(&mut c, lost).await?,
        [("done".to_string(), Some(format!("{key}:repair:{lost}")))],
        "the lost job was repaired twice"
    );
    assert!(waited?, "the reaper did not wait for the start");
    Ok(())
}

/// Issue 584: two reapers and a start at once queue one repair for each lost job.
#[tokio::test]
async fn i584_two_reapers_and_a_start_at_once_queue_one_repair_each() -> R {
    use ownhealth_core::jobs::reap_expired;
    ownhealth_normalize::register();
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let f = family(&mut c).await?;
    for round in 0..10 {
        sqlx::query("delete from job").execute(&mut *c).await?;
        let (mut jobs, mut expected) = (Vec::new(), Vec::new());
        for slug in ["alex", "sam", "carmen"] {
            let profile = f.profile(slug);
            let key = format!("normalize.rederive:identity:{profile}");
            let lost = past_job(&mut c, profile, Some(&key), "running", 30, None).await?;
            worker_died(&mut c, lost, 5).await?;
            jobs.push(lost);
            expected.push(format!("{key}:repair:{lost}"));
        }
        let mut start = db.pool.acquire().await?;
        let (one, two, started) = tokio::join!(
            reap_expired(&db.pool),
            reap_expired(&db.pool),
            enqueue_outdated(&mut start)
        );
        started?;
        let (one, two) = (one?, two?);
        // a pass can end a job that the other one has just recorded as lost, and then each of them counts it
        assert!((3..=6).contains(&(one + two)), "round {round}: {one} and {two}");
        // each lost job was recorded by one of the two. Asked here, because the pass below would end one they left
        let running: Vec<i64> =
            sqlx::query_scalar("select id from job where id = any($1) and state = 'running' order by id")
                .bind(&jobs)
                .fetch_all(&mut *c)
                .await?;
        assert!(running.is_empty(), "round {round}: {running:?} left running");
        // a pass leaves a job whose row the other one holds at that moment to the next pass
        reap_expired(&db.pool).await?;
        let ended: Vec<(String, i64)> = sqlx::query_as(
            "select state, (select count(*) from review_item where kind = 'job_failed' \
               and payload->>'job_id' = job.id::text) from job where id = any($1) order by id",
        )
        .bind(&jobs)
        .fetch_all(&mut *c)
        .await?;
        assert_eq!(ended, vec![("dead".to_string(), 1); 3], "round {round}");
        let queued: Vec<String> = sqlx::query_scalar("select dedupe_key from job where state <> 'dead' order by id")
            .fetch_all(&mut *c)
            .await?;
        let sorted = |mut keys: Vec<String>| {
            keys.sort();
            keys
        };
        assert_eq!(sorted(queued), sorted(expected), "round {round}");
    }
    Ok(())
}

/// Issue 630: a server with other rules starts while this one, a start or the reaper, has found the lost job and is
/// about to queue its repair. The other one queues the same repair and a worker finishes it, or it waits and finds
/// the repair of this one. Either way the lost job gets one repair.
#[tokio::test]
async fn i630_servers_with_different_rules_queue_one_repair() -> R {
    use ownhealth_core::jobs::reap_expired;
    ownhealth_normalize::register();
    // the lock that a server with other rules takes before it looks for a repair: it is the same for all rules
    let lock = "normalize.rederive:repair";
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let sam = family(&mut c).await?.profile("sam");
    let key = format!("normalize.rederive:identity:{sam}");
    // every insert into the queue waits while lock 630 is held, but for the other server
    sqlx::raw_sql(
        "create function wait_630() returns trigger language plpgsql as $$ begin \
           if coalesce(current_setting('test.other', true), '') <> 'on' then \
             perform pg_advisory_xact_lock(630); end if; return new; end $$; \
         create trigger wait_630 before insert on job for each row execute function wait_630();",
    )
    .execute(&mut *c)
    .await?;
    let mut repairs = Vec::new();
    for case in ["a start", "the reaper"] {
        sqlx::query("delete from job").execute(&mut *c).await?;
        let lost = past_job(&mut c, sam, Some(&key), "running", 30, None).await?;
        worker_died(&mut c, lost, 5).await?;
        let repair = format!("{key}:repair:{lost}");

        let mut gate = db.pool.begin().await?;
        let gate_pid: i32 = sqlx::query_scalar("select pg_backend_pid() from pg_advisory_xact_lock(630)")
            .fetch_one(&mut *gate)
            .await?;
        let mut other = db.pool.begin().await?;
        let other_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *other)
            .await?;

        let first = async {
            if case == "a start" {
                enqueue_outdated(&mut *db.pool.acquire().await?).await?;
            } else {
                reap_expired(&db.pool).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let ended = std::cell::Cell::new(false);
        let second = async {
            sqlx::query("set local test.other = 'on'").execute(&mut *other).await?;
            sqlx::query("select pg_advisory_xact_lock(hashtext($1))")
                .bind(lock)
                .execute(&mut *other)
                .await?;
            sqlx::query(
                "insert into job (queue, kind, payload, dedupe_key, state, finished_at) \
                 select 'core', 'normalize.rederive', jsonb_build_object('profile_id', $1::text), $2, 'done', now() \
                 where not exists (select 1 from job where dedupe_key = $2)",
            )
            .bind(sam)
            .bind(&repair)
            .execute(&mut *other)
            .await?;
            other.commit().await?;
            ended.set(true);
            Ok::<_, anyhow::Error>(())
        };
        let between = async {
            let held = waits(&mut c, "$1 = any(pg_blocking_pids(pid))", gate_pid, || false).await?;
            let (second, open) = tokio::join!(second, async {
                // until the other server has ended, or waits for this one
                let it_waits = waits(
                    &mut c,
                    "pid = $1 and cardinality(pg_blocking_pids(pid)) > 0",
                    other_pid,
                    || ended.get(),
                )
                .await?;
                anyhow::ensure!(
                    it_waits || ended.get(),
                    "{case}: within ten seconds the other server neither waited nor ended"
                );
                gate.commit().await?;
                Ok::<_, anyhow::Error>(())
            });
            second?;
            open?;
            Ok::<_, anyhow::Error>(held)
        };
        let (first, held) = tokio::join!(first, between);
        first?;
        let count: i64 = sqlx::query_scalar("select count(*) from job where dedupe_key = $1")
            .bind(&repair)
            .fetch_one(&mut *c)
            .await?;
        repairs.push((case, held?, count));
    }
    assert_eq!(
        repairs,
        [("a start", true, 1), ("the reaper", true, 1)],
        "(case, it was held before its insert, repairs of the lost job)"
    );
    Ok(())
}

/// Looks for a connection of this database that meets `condition` for `pid` until there is one, `stop` says so, or
/// ten seconds have passed. True when there was one.
async fn waits(c: &mut PgConnection, condition: &str, pid: i32, stop: impl Fn() -> bool) -> anyhow::Result<bool> {
    let sql =
        format!("select exists (select 1 from pg_stat_activity where datname = current_database() and {condition})");
    for _ in 0..500 {
        if stop() {
            return Ok(false);
        }
        let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(pid)
            .fetch_one(&mut *c)
            .await?;
        if found {
            return Ok(true);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Ok(false)
}

/// Issue 584: the job is dead and its repair queued, or neither. A repair that cannot be stored leaves the job
/// expired for the next pass.
#[tokio::test]
async fn i584_a_lost_rederivation_is_marked_dead_only_with_its_repair() -> R {
    use ownhealth_core::jobs::reap_expired;
    ownhealth_normalize::register();
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let sam = family(&mut c).await?.profile("sam");
    let key = format!("normalize.rederive:identity:{sam}");
    let lost = past_job(&mut c, sam, Some(&key), "running", 30, None).await?;
    worker_died(&mut c, lost, 5).await?;
    sqlx::query("alter table job add constraint no_repair check (dedupe_key not like '%:repair:%')")
        .execute(&mut *c)
        .await?;
    let state = "select state from job where id = $1";
    assert_eq!(reap_expired(&db.pool).await?, 0);
    let left: String = sqlx::query_scalar(state).bind(lost).fetch_one(&mut *c).await?;
    assert_eq!(left, "running", "dead without its repair");
    sqlx::query("alter table job drop constraint no_repair")
        .execute(&mut *c)
        .await?;
    assert_eq!(reap_expired(&db.pool).await?, 1);
    let left: String = sqlx::query_scalar(state).bind(lost).fetch_one(&mut *c).await?;
    assert_eq!(left, "dead");
    assert_eq!(jobs_after(&mut c, lost).await?.len(), 1);
    Ok(())
}

/// The job is over although its review item cannot be filed, and stays `failed` until it is. The reaper still
/// queues its repair, once, and a start finds such a job too.
#[tokio::test]
async fn a_lost_rederivation_without_its_review_item_is_repaired_once() -> R {
    use ownhealth_core::jobs::reap_expired;
    ownhealth_normalize::register();
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let sam = family(&mut c).await?.profile("sam");
    let key = format!("normalize.rederive:identity:{sam}");
    let lost = past_job(&mut c, sam, Some(&key), "running", 30, None).await?;
    worker_died(&mut c, lost, 5).await?;
    sqlx::query("alter table review_item add constraint no_item check (kind <> 'job_failed')")
        .execute(&mut *c)
        .await?;
    let state = "select state from job where id = $1";
    let repair = [("queued".to_string(), Some(format!("{key}:repair:{lost}")))];
    assert_eq!(reap_expired(&db.pool).await?, 1);
    let left: String = sqlx::query_scalar(state).bind(lost).fetch_one(&mut *c).await?;
    assert_eq!(left, "failed");
    assert_eq!(jobs_after(&mut c, lost).await?, repair, "the reaper");
    sqlx::query("alter table review_item drop constraint no_item")
        .execute(&mut *c)
        .await?;
    assert_eq!(reap_expired(&db.pool).await?, 1);
    let left: String = sqlx::query_scalar(state).bind(lost).fetch_one(&mut *c).await?;
    assert_eq!(left, "dead");
    assert_eq!(jobs_after(&mut c, lost).await?, repair, "a second repair");

    // the job ended in its worker, which queues no repair, and the server starts before the item is filed
    for ended in ["dead", "failed"] {
        sqlx::query("delete from job").execute(&mut *c).await?;
        past_job(&mut c, sam, Some(&key), ended, 30, Some(10)).await?;
        assert_eq!(enqueue_outdated(&mut c).await?, 1, "a start: {ended}");
    }
    Ok(())
}

/// Issue 520: a newer version upgraded the database while this process ran. Its reaper still queues the repair
/// of a lost re-derivation, but none of its workers takes it: a worker of the current version does.
#[tokio::test]
async fn i520_the_repair_an_older_reaper_queued_waits_for_a_current_worker() -> R {
    use ownhealth_core::jobs::{claim, reap_expired};
    ownhealth_normalize::register();
    let db = TestDb::new().await?;
    let mut c = db.pool.acquire().await?;
    let sam = family(&mut c).await?.profile("sam");
    let key = format!("normalize.rederive:identity:{sam}");
    let lost = past_job(&mut c, sam, Some(&key), "running", 30, None).await?;
    worker_died(&mut c, lost, 5).await?;
    sqlx::query("insert into schema_migrations (version, name, checksum) values (9999, 'future', 'synthetic')")
        .execute(&mut *c)
        .await?;
    assert_eq!(reap_expired(&db.pool).await?, 1);
    let repair = [("queued".to_string(), Some(format!("{key}:repair:{lost}")))];
    assert_eq!(jobs_after(&mut c, lost).await?, repair);
    let kinds = ["normalize.rederive".to_string()];
    let taken = claim(&db.pool, "core", "older", Some(&kinds)).await?;
    assert!(taken.is_none(), "an older worker took the repair: {taken:?}");
    assert_eq!(jobs_after(&mut c, lost).await?, repair);

    // control: a worker that knows every migration takes it
    sqlx::query("delete from schema_migrations where version = 9999")
        .execute(&mut *c)
        .await?;
    let taken = claim(&db.pool, "core", "current", Some(&kinds)).await?;
    assert_eq!(
        taken.map(|job| (job.dedupe_key, job.attempts)),
        Some((repair[0].1.clone(), 1))
    );
    Ok(())
}

/// Issue 391: a start after an upgrade queues one re-derivation per profile whose rows an earlier
/// version derived, and only once per version: a row the job leaves unchanged keeps its old
/// version, and its job keeps later starts from queueing the profile again.
#[tokio::test]
async fn test_rows_an_earlier_version_derived_are_queued_once_for_rederivation() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let alex = f.profile("alex");
    // a current row: nothing to do
    commit_row(&mut tx, &f, "Ferritina", "120", "ng/mL", "30 - 400").await?;
    assert_eq!(enqueue_outdated(&mut tx).await?, 0);
    let o = ObservationIn::from_json(json!({
        "profile_id": alex,
        "printed_name": "Colesterol LDL",
        "printed_value": "3,4",
        "printed_unit": "mmol/L",
        "value_num": "3.4",
        "alias_group": "ldl_c",
        "derivation_version": "norm-0.0.1+told",
        "effective_at": "2026-09-14T08:00:00+00:00",
    }))?;
    commit_observation(
        &mut tx,
        &o,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    assert_eq!(enqueue_outdated(&mut tx).await?, 1);
    let key = format!("normalize.rederive:{}:{alex}", derivation_version());
    let payload: Value = sqlx::query_scalar("select payload from job where dedupe_key = $1")
        .bind(&key)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(payload, json!({"profile_id": alex.to_string()}));
    // queued: a later start queues nothing more for this version
    assert_eq!(enqueue_outdated(&mut tx).await?, 0);
    // done by a worker that does not say it applied this version: queued again
    sqlx::query(
        "update job set state = 'done', finished_at = now(), result = '{\"pregnancy\": \"judged\"}' \
         where dedupe_key = $1",
    )
    .bind(&key)
    .execute(&mut *tx)
    .await?;
    assert_eq!(enqueue_outdated(&mut tx).await?, 1);
    // done by a worker of this version: a later start queues nothing more
    sqlx::query(
        "update job set state = 'done', finished_at = now(), \
         result = jsonb_build_object('changed', 0, 'derivation_version', $2::text, 'pregnancy', 'judged') \
         where dedupe_key = $1",
    )
    .bind(&key)
    .bind(derivation_version())
    .execute(&mut *tx)
    .await?;
    assert_eq!(enqueue_outdated(&mut tx).await?, 0);
    // the job the start queued re-derives the row
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 1);
    let left: i64 = sqlx::query_scalar(
        "select count(*) from observation where profile_id = $1 and status = 'current' \
         and superseded_at is null and derivation_version <> $2",
    )
    .bind(alex)
    .bind(derivation_version())
    .fetch_one(&mut *tx)
    .await?;
    assert_eq!(left, 0);
    Ok(())
}

/// Issue 378: re-derivation never publishes a value the plausibility check fails over the stored
/// one. A hemoglobin stored as 14 g/dL whose printed unit reads `g/L` would become 1.4 g/dL, below
/// any living person's; the row keeps its value until a person reviews it.
#[tokio::test]
async fn test_rederive_never_publishes_an_implausible_value() -> R {
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let alex = f.profile("alex");
    let o = ObservationIn::from_json(json!({
        "profile_id": alex,
        "printed_name": "Hemoglobina",
        "printed_value": "14",
        "printed_unit": "g/L",
        "value_num": "14",
        "alias_group": "hemoglobin",
        "unit_ucum": "g/dL",
        "value_canonical": "14",
        "unit_canonical": "g/dL",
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
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 0);
    let kept = observation(
        &mut tx,
        "select status, value_canonical from observation where id = $1",
        c.id,
    )
    .await?;
    assert_eq!(kept.try_get::<String, _>("status")?, "current");
    assert_eq!(kept.try_get::<Option<Decimal>, _>("value_canonical")?, Some(d("14")));
    // the refusal waits for a person: the profile's re-derivation item names the kept row, and no
    // value of it: a reader that does not filter the item has no lab value to show
    let held: Value =
        sqlx::query_scalar("select payload->'held' from review_item where kind = 'rederive_diff' and profile_id = $1")
            .bind(alex)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(
        held,
        json!([{"old": c.id.to_string(), "reason": "implausible"}]),
        "a held notice keeps no lab value"
    );

    // a row whose analyte a reviewer pinned keeps its identity, never an unchecked value
    let mut pinned = o.clone();
    pinned.printed_name = "Hb pinned".into();
    pinned.ref_basis = Some(serde_json::from_value(
        json!({"source": "printed", "lang": "es", "keep_identity": true}),
    )?);
    let p = commit_observation(
        &mut tx,
        &pinned,
        &SrcRef::New(SrcIn::manual(None)),
        CommitOptions::new("person"),
    )
    .await?;
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 0);
    let kept = observation(
        &mut tx,
        "select status, value_canonical from observation where id = $1",
        p.id,
    )
    .await?;
    assert_eq!(kept.try_get::<String, _>("status")?, "current");
    assert_eq!(kept.try_get::<Option<Decimal>, _>("value_canonical")?, Some(d("14")));
    // the second run held the first row again: a run again, as after a crash, adds no second notice
    // for a row and version already listed
    let notices: Vec<String> = sqlx::query_scalar(
        "select h->>'old' from review_item ri cross join lateral jsonb_array_elements(ri.payload->'held') h \
         where ri.kind = 'rederive_diff' and ri.profile_id = $1 order by ri.created_at, h->>'old'",
    )
    .bind(alex)
    .fetch_all(&mut *tx)
    .await?;
    let mut want = vec![c.id.to_string(), p.id.to_string()];
    want.sort();
    let mut got = notices.clone();
    got.sort();
    assert_eq!(got, want, "one notice per held row: {notices:?}");
    assert_eq!(rederive(&mut tx, Some(alex), None).await?, 0);
    let items: i64 =
        sqlx::query_scalar("select count(*) from review_item where kind = 'rederive_diff' and profile_id = $1")
            .bind(alex)
            .fetch_one(&mut *tx)
            .await?;
    assert_eq!(items, 2, "a run that holds only rows already listed adds no item");
    Ok(())
}

/// Issue 532 for a printed range: a report that prints one for men only judges a man's result. Once the
/// profile says female the limits stay and judge nothing; correcting it back judges the result again.
#[tokio::test]
async fn a_printed_range_for_another_sex_or_age_stays_and_judges_nothing() -> R {
    use ownhealth_core::observations::{CommitOptions, EffectivePrecision, commit_observation};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let db = TestDb::new().await?;
    let mut tx = db.pool.begin().await?;
    let f = family(&mut tx).await?;
    let pid = f.profile("alex");
    let mut ids = Vec::new();
    for (name, range, applies, sent_flag) in [
        ("syntheticmenonly", "Men: <170", json!({"sex": "male"}), None),
        (
            "syntheticadultsonly",
            "18-99 años: <170",
            json!({"age_min": 18, "age_max": 99}),
            None,
        ),
        // the report prints its own flag, which stands whether or not the range judges
        ("syntheticflagged", "Men: <170", json!({"sex": "male"}), Some("H")),
    ] {
        let obs = ownhealth_core::observations::ObservationIn::from_json(json!({
            "profile_id": pid, "printed_name": name, "printed_value": "185", "printed_unit": "mg/dL",
            "printed_ref_range": range, "value_num": "185", "ref_high": "170", "ref_applies": applies,
            "alias_group": name, "unit_ucum": "mg/dL", "interpretation": "H", "derivation_version": "v",
            "effective_at": "2025-05-10T12:00:00Z", "printed_flag": sent_flag,
        }))?;
        let options = CommitOptions {
            effective_precision: EffectivePrecision::Date,
            ..CommitOptions::new("person")
        };
        let src = SrcRef::New(SrcIn::manual(Some(f.user("alex"))));
        commit_observation(&mut tx, &obs, &src, options).await?;
        ids.push((name, sent_flag));
    }
    for (sex, born, expected) in [
        ("female", "2015-05-14", (None, true)),
        ("male", "1979-05-14", (Some("H"), false)),
        ("female", "2015-05-14", (None, true)),
    ] {
        sqlx::query("update profile set sex_at_birth = $2, birth_date = $3::date where id = $1")
            .bind(pid)
            .bind(sex)
            .bind(born)
            .execute(&mut *tx)
            .await?;
        for pass in ["first", "second"] {
            ownhealth_normalize::rederive(&mut tx, Some(pid), None).await?;
            for (name, sent_flag) in &ids {
                let (flag, high, unfit): (Option<String>, Option<f64>, bool) = sqlx::query_as(
                    "select interpretation, ref_high::float8, coalesce(ref_basis->'unfit' = 'true', false) \
                     from observation where profile_id = $1 and printed_name = $2 and status = 'current'",
                )
                .bind(pid)
                .bind(name)
                .fetch_one(&mut *tx)
                .await?;
                assert_eq!(high, Some(170.0), "{name} as {sex}, {pass} pass: the limit is stored");
                let expected = (expected.0.or(*sent_flag), expected.1);
                assert_eq!((flag.as_deref(), unfit), expected, "{name} as {sex}, {pass} pass");
            }
        }
    }
    Ok(())
}
