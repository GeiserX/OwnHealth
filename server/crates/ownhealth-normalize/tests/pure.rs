//! The Python tests of `normalize/` that need no database (tests/normalize/test_norm_values.py,
//! test_norm_units.py, test_norm_tables.py, test_norm_molar.py and the table-only cases of
//! test_norm_resolve.py), with the same cases and expectations. Hypothesis tests are proptest here.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use ownhealth_normalize::{
    self as n, RefRange, Resolution, ResolveQuery, convert, interpret, parse_range, parse_value, pick_range, resolve,
    tables, to_ucum, units,
};
use proptest::prelude::*;
use rust_decimal::Decimal;
use serde_json::json;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn ranges(printed: &str, locale: &str, unit: Option<&str>) -> Vec<RefRange> {
    parse_range(printed, locale, unit).unwrap_or_else(|e| panic!("{e}"))
}

fn one(printed: &str, locale: &str, unit: Option<&str>) -> RefRange {
    let mut r = ranges(printed, locale, unit);
    assert_eq!(r.len(), 1, "{printed}: {r:?}");
    r.remove(0)
}

fn conv(v: Decimal, from: &str, to: &str, group: &str) -> Option<Decimal> {
    convert(v, from, to, group).unwrap_or_else(|e| panic!("{e}"))
}

// ------------------------------------------------------------ test_norm_values ----

#[test]
fn test_parse_value() {
    type Case<'a> = (
        &'a str,
        &'a str,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
    );
    let cases: [Case; 25] = [
        ("13,5", "es", None, Some("13.5"), None, None, None),
        ("13.5", "es", None, Some("13.5"), None, None, None),
        ("13.5", "en", None, Some("13.5"), None, None, None),
        ("1.234,5", "de", None, Some("1234.5"), None, None, None),
        ("1,234.5", "en", None, Some("1234.5"), None, None, None),
        ("1,200", "en", Some("mg/dL"), Some("1200"), None, None, None),
        ("6.800", "es", Some("/mm3"), Some("6800"), None, None, None),
        ("6.800", "es", Some("x10^3/µL"), Some("6800"), None, None, None),
        (
            "1.200",
            "es",
            Some("mg/dL"),
            Some("1.200"),
            None,
            None,
            Some("ambiguous_separator"),
        ),
        ("250.000", "fr", Some("/µL"), Some("250000"), None, None, None),
        ("1.234.567", "es", None, Some("1234567"), None, None, None),
        ("1,2,3", "es", None, None, None, None, Some("suspect_separator")),
        ("< 0,5", "es", None, Some("0.5"), Some("<"), None, None),
        ("≤5", "en", None, Some("5"), Some("<="), None, None),
        ("inferior a 5", "es", None, Some("5"), Some("<"), None, None),
        ("kleiner als 0,1", "de", None, Some("0.1"), Some("<"), None, None),
        ("> 90", "es", None, Some("90"), Some(">"), None, None),
        ("163 H", "es", None, Some("163"), None, None, None),
        ("24 *", "es", None, Some("24"), None, None, None),
        ("Negativo", "es", None, None, None, Some("negative"), None),
        ("nicht nachweisbar", "de", None, None, None, Some("not_detected"), None),
        ("Négatif", "fr", None, None, None, Some("negative"), None),
        ("Trazas", "es", None, None, None, Some("trace"), None),
        ("+++", "es", None, None, None, Some("positive"), None),
        ("ver nota", "es", None, None, None, None, None),
    ];
    for (printed, locale, unit, value, cmp, code, reason) in cases {
        let pv = parse_value(printed, locale, unit).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            (
                pv.value,
                pv.comparator.as_deref(),
                pv.text_code.as_deref(),
                pv.reason.as_deref()
            ),
            (value.map(d), cmp, code, reason),
            "{printed} {locale}"
        );
        assert_eq!(pv.printed, printed); // the printed string is kept as found
    }
    // "1.200" keeps its printed scale, as Decimal("1.200") does
    let pv = parse_value("1.200", "es", Some("mg/dL")).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(pv.value.map(|v| v.to_string()).as_deref(), Some("1.200"));
}

/// `f"{v:,.2f}"` in the locale's separators.
fn fmt(cents: u64, locale: &str) -> String {
    let int = (cents / 100).to_string();
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    let s = format!("{grouped}.{:02}", cents % 100);
    if locale == "en" {
        s
    } else {
        s.replace(',', "_").replace('.', ",").replace('_', ".")
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]
    /// Any number a lab prints with two decimals reads back exactly in its own locale.
    #[test]
    fn test_locale_round_trip(cents in 0u64..=999_999_900, locale in prop::sample::select(vec!["es", "en", "de", "fr"])) {
        let v = Decimal::new(cents as i64, 2);
        let pv = parse_value(&fmt(cents, locale), locale, None).unwrap_or_else(|e| panic!("{e}"));
        prop_assert_eq!(pv.value, Some(v));
        prop_assert_eq!(pv.reason, None);
    }
}

#[test]
fn test_ranges() {
    let r = one("13.5 - 17.5", "es", None);
    assert_eq!(
        (r.low, r.high, r.text.as_str()),
        (Some(d("13.5")), Some(d("17.5")), "13.5 - 17.5")
    );
    let r = one("0,70 - 1,20", "es", None);
    assert_eq!((r.low, r.high), (Some(d("0.70")), Some(d("1.20"))));
    let r = one("< 130", "es", None);
    assert_eq!((r.low, r.high, r.high_inclusive), (None, Some(d("130")), false));
    let r = one("Hasta 40", "es", None);
    assert_eq!((r.low, r.high, r.high_inclusive), (None, Some(d("40")), true));
    let r = one("> 90", "es", None);
    assert_eq!((r.low, r.high, r.low_inclusive), (Some(d("90")), None, false));
    let r = one("Negativo", "es", None);
    assert_eq!(r.text_code.as_deref(), Some("negative"));
    let r = one("150.000 - 450.000", "es", Some("/mm3"));
    assert_eq!((r.low, r.high), (Some(d("150000")), Some(d("450000"))));
    assert!(ranges("ver nota", "es", None).is_empty());
}

fn pick<'r>(r: &'r [RefRange], sex: Option<&str>, age: Option<i32>) -> Option<&'r RefRange> {
    pick_range(r, sex, age)
}

#[test]
fn test_conditioned_ranges_and_pick() {
    let rs = ranges("Hombres: 13.5-17.5 Mujeres: 12,0-16,0", "es", None);
    let got: Vec<_> = rs.iter().map(|r| (r.applies_to.clone(), r.low, r.high)).collect();
    assert_eq!(
        got,
        vec![
            (json!({"sex": "male"}), Some(d("13.5")), Some(d("17.5"))),
            (json!({"sex": "female"}), Some(d("12.0")), Some(d("16.0"))),
        ]
    );
    assert_eq!(pick(&rs, Some("female"), Some(40)).and_then(|r| r.low), Some(d("12.0")));
    assert_eq!(pick(&rs, Some("male"), Some(40)).and_then(|r| r.low), Some(d("13.5")));
    assert!(pick(&rs, None, Some(40)).is_none()); // never guess the sex

    let de = ranges("Männer: 0,7-1,2; Frauen: 0,5-0,9", "de", None);
    assert_eq!(pick(&de, Some("female"), Some(30)).and_then(|r| r.high), Some(d("0.9")));

    let ages = ranges("18-49 años: 1.0-2.0; 50-99 años: 2.0-3.0", "es", None);
    assert_eq!(pick(&ages, Some("male"), Some(47)).and_then(|r| r.high), Some(d("2.0")));
    assert_eq!(pick(&ages, Some("male"), Some(71)).and_then(|r| r.high), Some(d("3.0")));
    assert!(pick(&ages, Some("male"), None).is_none());

    let preg = ranges("Mujeres: 12-16; 3er trimestre: 11-14", "es", None);
    // a trimester range is never picked
    assert_eq!(
        pick(&preg, Some("female"), Some(30)).and_then(|r| r.high),
        Some(d("16"))
    );
}

#[test]
fn test_two_equal_ranges_that_disagree_pick_none() {
    let rs = ranges("13-17; 12-16", "es", None);
    assert!(pick(&rs, Some("male"), Some(40)).is_none());
}

#[test]
fn test_interpret_from_the_printed_range_only() {
    let r = one("13.5 - 17.5", "es", None);
    assert_eq!(interpret(Some(d("12")), None, Some(&r), None), Some("L"));
    assert_eq!(interpret(Some(d("13.5")), None, Some(&r), None), Some("N"));
    assert_eq!(interpret(Some(d("18")), None, Some(&r), None), Some("H"));
    assert_eq!(interpret(Some(d("18")), None, None, None), None); // no printed range, no flag
    let lt = one("< 130", "es", None);
    assert_eq!(interpret(Some(d("129")), None, Some(&lt), None), Some("N"));
    assert_eq!(interpret(Some(d("130")), None, Some(&lt), None), Some("H")); // "< 130" excludes 130
    let gt = one("> 90", "es", None);
    assert_eq!(interpret(Some(d("90")), None, Some(&gt), None), Some("L"));
    assert_eq!(interpret(Some(d("0.5")), None, Some(&lt), Some("<")), Some("N"));
    let rr = one("1 - 3", "es", None);
    assert_eq!(interpret(Some(d("0.5")), None, Some(&rr), Some("<")), Some("L"));
    assert_eq!(interpret(Some(d("2")), None, Some(&rr), Some("<")), None); // "<2" could be below 1
    let neg = one("Negativo", "es", None);
    assert_eq!(interpret(None, Some("negative"), Some(&neg), None), Some("N"));
    assert_eq!(interpret(None, Some("not_detected"), Some(&neg), None), Some("N"));
    assert_eq!(interpret(None, Some("positive"), Some(&neg), None), Some("A"));
}

#[test]
fn test_line_breaks_separate_range_entries() {
    let by_age = ranges("0-17 años: 5-10\n18-99 años: 3-8", "es", None);
    let got: Vec<_> = by_age.iter().map(|r| (r.low, r.high)).collect();
    assert_eq!(got, vec![(Some(d("5")), Some(d("10"))), (Some(d("3")), Some(d("8")))]);
    // an adult gets the adult range
    assert_eq!(pick(&by_age, Some("male"), Some(40)).and_then(|r| r.high), Some(d("8")));
    let two = ranges("10-20\n30-40", "es", None);
    assert!(two.len() == 2 && pick(&two, Some("male"), Some(40)).is_none()); // disagreement seen
    let wrapped = ranges("Hombres:\n13-17\nMujeres:\n12-16", "es", None); // a label continues below
    let got: Vec<_> = wrapped.iter().map(|r| (r.applies_to.clone(), r.high)).collect();
    assert_eq!(
        got,
        vec![
            (json!({"sex": "male"}), Some(d("17"))),
            (json!({"sex": "female"}), Some(d("16")))
        ]
    );
    let age = one("0-17 años:\n5-10", "es", None);
    assert!(age.applies_to == json!({"age_min": 0, "age_max": 17}) && age.high == Some(d("10")));
}

#[test]
fn test_a_censored_value_at_an_exclusive_bound_is_inside() {
    let lt = one("< 5", "es", None);
    assert_eq!(interpret(Some(d("5")), None, Some(&lt), Some("<")), Some("N")); // "<5" against "<5": below 5
    assert_eq!(interpret(Some(d("5")), None, Some(&lt), Some("<=")), None); // "<=5" may be 5, which "<5" excludes
    let gt = one("> 60", "es", None);
    assert_eq!(interpret(Some(d("60")), None, Some(&gt), Some(">")), Some("N"));
    assert_eq!(interpret(Some(d("60")), None, Some(&gt), Some(">=")), None);
    let le = one("<= 5", "es", None);
    assert_eq!(interpret(Some(d("5")), None, Some(&le), Some("<=")), Some("N"));
}

// ------------------------------------------------------------- test_norm_units ----

const PRINTED: [(&str, &str); 37] = [
    ("mg/dl", "mg/dL"),
    ("mg%", "mg/dL"),
    ("MG/DL", "mg/dL"),
    ("x10^3/µL", "10*3/uL"),
    ("x10E3/uL", "10*3/uL"),
    ("10^9/L", "10*9/L"),
    ("x 10⁹/l", "10*9/L"),
    ("miles/µL", "10*3/uL"),
    ("/mm3", "/mm3"),
    ("UI/L", "[IU]/L"),
    ("IE/l", "[IU]/L"),
    ("U/l", "U/L"),
    ("mUI/mL", "m[IU]/mL"),
    ("µUI/mL", "u[IU]/mL"),
    ("μIU/mL", "u[IU]/mL"),
    ("mU/L", "mU/L"),
    ("mL/min/1.73m2", "mL/min/{1.73_m2}"),
    ("mL/min/1,73 m²", "mL/min/{1.73_m2}"),
    ("mmol/l", "mmol/L"),
    ("µmol/L", "umol/L"),
    ("mcg/dL", "ug/dL"),
    ("fl", "fL"),
    ("pg", "pg"),
    ("%", "%"),
    ("mmol/mol", "mmol/mol"),
    ("mEq/L", "meq/L"),
    ("mOsm/kg", "mosm/kg"),
    ("seg", "s"),
    ("mm/1ªh", "mm/h"),
    ("mmHg", "mm[Hg]"),
    ("mg/g creat", "mg/g"),
    ("mg/mmol", "mg/mmol"),
    ("g/24h", "g/(24.h)"),
    ("cel/campo", "/[HPF]"),
    ("ng/ml", "ng/mL"),
    ("10*3/uL", "10*3/uL"),
    ("m[IU]/L", "m[IU]/L"),
];

#[test]
fn test_printed_units_map_to_ucum() {
    for (printed, ucum) in PRINTED {
        assert_eq!(to_ucum(printed).as_deref(), Some(ucum), "{printed}");
        assert!(units::parse_ucum(ucum).is_ok(), "{ucum}"); // and the result is valid in our UCUM subset
    }
}

#[test]
fn test_unreadable_units_are_none() {
    for printed in ["", "-", "xyz", "mg/xyz", "ver nota"] {
        assert_eq!(to_ucum(printed), None, "{printed}");
    }
}

#[test]
fn test_parse_rejects_unknown_atoms() {
    assert!(units::parse_ucum("mg/foo").is_err());
}

#[test]
fn test_iu_and_enzyme_units_never_convert() {
    assert_eq!(conv(d("1"), "[IU]/L", "U/L", "alt"), None);
    assert_eq!(conv(d("1"), "m[IU]/L", "mU/L", "tsh"), None);
    assert_ne!(units::dims_of(Some("[IU]/L")), units::dims_of(Some("U/L")));
}

#[test]
fn test_known_factors() {
    assert_eq!(conv(d("1"), "U/L", "ukat/L", "alt"), Some(d("0.0166666666667")));
    assert_eq!(conv(d("6.8"), "10*3/uL", "10*9/L", "wbc"), Some(d("6.8")));
    assert_eq!(conv(d("6800"), "/uL", "10*3/uL", "wbc"), Some(d("6.8")));
    assert_eq!(
        conv(d("1"), "mL/s/{1.73_m2}", "mL/min/{1.73_m2}", "egfr"),
        Some(d("60"))
    );
    assert_eq!(conv(d("30"), "ng/mL", "ug/L", "ferritin"), Some(d("30")));
    assert_eq!(conv(d("2.5"), "m[IU]/L", "u[IU]/mL", "tsh"), Some(d("2.5")));
}

#[test]
fn test_mass_and_molar_need_the_molar_mass() {
    assert_eq!(conv(d("100"), "mg/dL", "mmol/L", "glucose"), Some(d("5.55074490997"))); // 1000/180.156
    // Lp(a): mass and molar measure different things, never converted
    assert_eq!(conv(d("100"), "mg/dL", "nmol/L", "lpa"), None);
    // a group with no molar entry does not borrow one
    assert_eq!(conv(d("100"), "mg/dL", "mmol/L", "ferritin"), None);
}

#[test]
fn test_eq_converts_only_with_valence() {
    assert_eq!(conv(d("140"), "meq/L", "mmol/L", "sodium"), Some(d("140")));
    assert_eq!(conv(d("5"), "meq/L", "mmol/L", "calcium"), Some(d("2.5")));
    assert_eq!(conv(d("5"), "meq/L", "mmol/L", "glucose"), None);
}

#[test]
fn test_hba1c_master_equation_not_a_factor_of_ten() {
    assert_eq!(conv(d("6.5"), "%", "mmol/mol", "hba1c"), Some(d("47.54115"))); // 10.929 x 4.35
    let back = conv(d("48"), "mmol/mol", "%", "hba1c").map(|v| v.round_dp(2));
    assert_eq!(back, Some(d("6.54")));
    // outside hba1c the same pair is a plain scale (and nothing in the tables uses it)
    assert_eq!(conv(d("6.5"), "%", "mmol/mol", "hematocrit"), Some(d("65")));
}

#[test]
fn test_urine_acr_converts_through_the_creatinine_in_the_denominator() {
    // 3 mg/mmol is about 26.5 mg/g (KDIGO: A2 starts at 3 mg/mmol = 30 mg/g, rounded)
    let v = conv(d("3"), "mg/mmol", "mg/g", "urine_acr").map(|v| v.round_dp(1));
    assert_eq!(v, Some(d("26.5")));
}

const SAME_DIMENSION: [(&str, &[&str]); 6] = [
    ("mg/dL", &["g/L", "mg/L", "ug/mL", "ng/mL", "ug/dL", "g/dL", "kg/m3"]),
    ("mmol/L", &["umol/L", "nmol/L", "pmol/L", "mol/m3"]),
    ("10*3/uL", &["10*9/L", "/uL", "/mm3", "10*6/mL"]),
    ("U/L", &["ukat/L", "nkat/L", "kU/L", "mU/mL"]),
    ("m[IU]/mL", &["[IU]/L", "u[IU]/mL", "m[IU]/L"]),
    ("s", &["min", "h", "ms"]),
];

fn pairs() -> Vec<(&'static str, &'static str)> {
    SAME_DIMENSION
        .iter()
        .flat_map(|(a, bs)| bs.iter().map(move |b| (*a, *b)))
        .collect()
}

fn close(a: Decimal, b: Decimal) -> bool {
    (a - b).abs() <= b.abs() * Decimal::new(1, 9) + Decimal::new(1, 12)
}

/// st.decimals(min_value=0.001, max_value=100000, places=3)
fn values() -> impl Strategy<Value = Decimal> {
    (1i64..=100_000_000).prop_map(|m| Decimal::new(m, 3))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn test_round_trip_within_a_dimension(v in values(), pair in prop::sample::select(pairs())) {
        let (a, b) = pair;
        let there = conv(v, a, b, "any");
        prop_assert!(there.is_some());
        let back = there.and_then(|t| conv(t, b, a, "any"));
        prop_assert!(back.is_some_and(|x| close(x, v)), "{v} {a}->{b}: {back:?}");
    }

    #[test]
    fn test_conversion_is_linear(v in values(), k in 2i64..=50, pair in prop::sample::select(pairs())) {
        let (a, b) = pair;
        let k = Decimal::from(k);
        let lhs = conv(v * k, a, b, "any");
        let rhs = conv(v, a, b, "any").map(|x| x * k);
        prop_assert!(matches!((lhs, rhs), (Some(l), Some(r)) if close(l, r)), "{lhs:?} {rhs:?}");
    }

    #[test]
    fn test_hba1c_round_trip(cents in 220i64..=2000) {
        let v = Decimal::new(cents, 2);
        let ifcc = conv(v, "%", "mmol/mol", "hba1c");
        let back = ifcc.and_then(|i| conv(i, "mmol/mol", "%", "hba1c"));
        prop_assert!(back.is_some_and(|x| close(x, v)), "{v}: {back:?}");
    }

    #[test]
    fn test_molar_round_trip_cholesterol(
        a in prop::sample::select(vec!["mg/dL", "g/L", "ug/dL"]),
        b in prop::sample::select(vec!["mmol/L", "umol/L"]),
        v in values(),
    ) {
        let there = conv(v, a, b, "ldl_c");
        prop_assert!(there.is_some());
        let back = there.and_then(|t| conv(t, b, a, "ldl_c"));
        prop_assert!(back.is_some_and(|x| close(x, v)), "{v} {a}->{b}: {back:?}");
    }
}

// ------------------------------------------------------------ test_norm_tables ----

#[test]
fn test_loinc_subset_size_and_notice() {
    let codes = tables::loinc_codes();
    assert!(codes.len() >= 200);
    assert!(codes.values().all(|c| !c.status.is_empty()));
    let notice = include_str!("../../../../data/terminology/loinc/NOTICE.md");
    assert!(notice.contains("Regenstrief") && notice.contains("loinc.org/license"));
}

#[test]
fn test_every_alias_and_code_points_at_a_group() {
    let groups = tables::groups();
    assert!(
        tables::aliases()
            .values()
            .flatten()
            .all(|a| groups.contains_key(&a.alias_group))
    );
    let mut by_group: Vec<_> = tables::codes_by_group().keys().collect();
    let mut all: Vec<_> = groups
        .iter()
        .filter(|(_, group)| !group.local)
        .map(|(key, _)| key)
        .collect();
    by_group.sort();
    all.sort();
    assert_eq!(by_group, all);
    assert!(tables::molar().keys().all(|g| groups.contains_key(g)));
    assert!(tables::specimen_twins().values().all(|t| groups.contains_key(t)));
}

#[test]
fn test_every_quantitative_property_has_a_dimension_rule() {
    for c in tables::loinc_codes().values() {
        if matches!(c.scale.as_str(), "Qn" | "SemiQn") {
            assert!(resolve::property_dims(&c.property).is_some(), "{c:?}");
        }
    }
}

#[test]
fn test_group_units_parse_fit_a_code_and_convert() {
    for (group, g) in tables::groups().iter().filter(|(_, g)| !g.canonical.is_empty()) {
        for u in [&g.canonical, &g.si, &g.conventional] {
            assert!(units::parse_ucum(u).is_ok(), "{group} {u}");
            assert!(conv(d("1"), u, &g.canonical, group).is_some(), "{group} {u}");
        }
        assert!(
            tables::codes_by_group()[group.as_str()]
                .iter()
                .filter(|c| c.scale != "Ord")
                .any(|c| resolve::unit_fits(&c.property, Some(&g.canonical))),
            "{group}"
        );
    }
}

#[test]
fn test_every_language_has_aliases_for_the_core_panel() {
    let core = [
        "hemoglobin",
        "glucose",
        "creatinine",
        "ldl_c",
        "hdl_c",
        "triglycerides",
        "tsh",
        "hba1c",
        "ferritin",
    ];
    for lang in tables::LANGS {
        let have: Vec<&str> = tables::aliases()
            .values()
            .flatten()
            .filter(|a| a.lang == lang)
            .map(|a| a.alias_group.as_str())
            .collect();
        for g in core {
            assert!(have.contains(&g), "{lang} misses {g}");
        }
    }
}

/// A limit written in words reads as the same limit in symbols, in every report language.
#[test]
fn a_limit_in_words_reads_as_its_symbol() {
    for (words, symbol) in [
        ("Inferior a 0,5", "< 0,5"),
        ("INFERIOR A 0,5", "< 0,5"),
        ("Menor de 0,5", "< 0,5"),
        ("menor que 0,5", "< 0,5"),
        ("menor a 0,5", "< 0,5"),
        ("menos de 0,5", "< 0,5"),
        ("Inferior o igual a 0,5", "≤ 0,5"),
        ("menor o igual que 0,5", "≤ 0,5"),
        ("menor o igual a 0,5", "≤ 0,5"),
        ("Superior a 90", "> 90"),
        ("mayor de 90", "> 90"),
        ("mayor a 90", "> 90"),
        ("más de 90", "> 90"),
        ("Superior o igual a 90", "≥ 90"),
        ("mayor o igual que 90", "≥ 90"),
        ("less than 0.5", "< 0.5"),
        ("Less than or equal to 0.5", "<= 0.5"),
        ("below 0.5", "< 0.5"),
        ("greater than 90", "> 90"),
        ("more than 90", "> 90"),
        ("above 90", "> 90"),
        ("Greater than or equal to 90", ">= 90"),
        ("kleiner oder gleich 90", "≤ 90"),
        ("größer oder gleich 90", "≥ 90"),
        ("inférieur ou égal à 90", "≤ 90"),
        ("supérieur ou égal à 90", "≥ 90"),
    ] {
        let read = parse_value(words, "es", None).unwrap_or_else(|e| panic!("{e}"));
        let expected = parse_value(symbol, "es", None).unwrap_or_else(|e| panic!("{e}"));
        assert!(read.value.is_some() && read.comparator.is_some(), "{words}: {read:?}");
        assert_eq!(
            (read.value, read.comparator, read.reason),
            (expected.value, expected.comparator, expected.reason),
            "{words}"
        );
        assert_eq!(read.printed, words);
    }
}

/// A capital ß in a limit reads as ss, as the small one does.
#[test]
fn a_limit_with_a_capital_eszett_reads_as_its_symbol() {
    for (words, symbol) in [
        ("GRÖẞER ALS 90", ">"),
        ("Größer als 90", ">"),
        ("GRÖẞER ODER GLEICH 90", ">="),
    ] {
        let read = parse_value(words, "de", None).unwrap_or_else(|e| panic!("{e}"));
        let value = read.value.map(|v| v.to_string());
        assert_eq!(
            (value.as_deref(), read.comparator.as_deref()),
            (Some("90"), Some(symbol)),
            "{words}"
        );
    }
}

#[test]
fn a_colon_between_a_limit_and_its_number_is_read() {
    for (words, symbol) in [
        ("Inferior a: 5", "<"),
        ("Superior o igual a : 5", ">="),
        ("Less than:5", "<"),
    ] {
        let read = parse_value(words, "es", None).unwrap_or_else(|e| panic!("{e}"));
        let value = read.value.map(|v| v.to_string());
        assert_eq!(
            (value.as_deref(), read.comparator.as_deref()),
            (Some("5"), Some(symbol)),
            "{words}"
        );
    }
}

/// Words that do not name one limit leave the number unread. They never make an exact result.
#[test]
fn an_unclear_limit_is_not_a_value() {
    for printed in [
        "no superior a 5",
        "no inferior a 5",
        "hasta 5",
        "entre 5 y 10",
        "aprox. 5",
        "igual a 5",
        "inferior 5",
        "inferior a",
        "inferior a 1/80",
        "inferior a: 1/80",
        "(inferior a) 5",
        "5 (o menos)",
        "0,5 o menos",
        "non inférieur à 5",
        "not less than 5",
        "less thanks 5",
    ] {
        let read = parse_value(printed, "es", None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((read.value, read.comparator), (None, None), "{printed}");
    }
}

#[test]
fn test_derivation_version_names_code_and_tables() {
    let v = n::derivation_version();
    assert!(
        v.starts_with("norm-0.1.11+t") && v.split("+t").nth(1).map(str::len) == Some(8),
        "{v}"
    );
    // a table edit changes the version, so rederive runs
    let before = tables::hash_files(tables::FILES.iter().map(|(p, c)| (*p, c.as_bytes())));
    assert_eq!(before, tables::tables_hash());
    let edited: Vec<(&str, String)> = tables::FILES
        .iter()
        .map(|(p, c)| {
            let c = if *p == "aliases/es.tsv" {
                format!("{c}Ferritina sérica\tferritin\t\tcurated\t2026-11-08\n")
            } else {
                c.to_string()
            };
            (*p, c)
        })
        .collect();
    let after = tables::hash_files(edited.iter().map(|(p, c)| (*p, c.as_bytes())));
    assert_ne!(after, before);
}

/// The embedded list is every `*.tsv` under terminology/, in Python's sorted(rglob) order, and the
/// embedded bytes are the files' bytes: a new or moved table cannot be left out of the hash.
#[test]
fn test_embedded_tables_are_the_shipped_files() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/terminology");
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<Vec<String>>) {
        for e in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{e}")).flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, root, out);
            } else if p.extension().is_some_and(|x| x == "tsv") {
                let rel = p.strip_prefix(root).unwrap_or_else(|e| panic!("{e}"));
                out.push(rel.iter().map(|c| c.to_string_lossy().into_owned()).collect());
            }
        }
    }
    let mut found = Vec::new();
    walk(&root, &root, &mut found);
    found.sort(); // component by component, as PurePath compares
    let found: Vec<String> = found.iter().map(|parts| parts.join("/")).collect();
    let embedded: Vec<&str> = tables::FILES.iter().map(|(p, _)| *p).collect();
    assert_eq!(found, embedded);
    for (p, c) in tables::FILES {
        assert_eq!(std::fs::read_to_string(root.join(p)).unwrap_or_default(), c, "{p}");
    }
}

// ------------------------------------------------------------- test_norm_molar ----

const PUBLISHED: [(&str, &str, &str, &str); 24] = [
    ("glucose", "mg/dL", "mmol/L", "0.05551"),
    ("total_cholesterol", "mg/dL", "mmol/L", "0.02586"),
    ("ldl_c", "mg/dL", "mmol/L", "0.02586"),
    ("hdl_c", "mg/dL", "mmol/L", "0.02586"),
    ("triglycerides", "mg/dL", "mmol/L", "0.01129"),
    ("creatinine", "mg/dL", "umol/L", "88.40"),
    ("urea", "mg/dL", "mmol/L", "0.1665"),
    ("bun", "mg/dL", "mmol/L", "0.357"),
    ("uric_acid", "mg/dL", "umol/L", "59.48"),
    ("bilirubin_total", "mg/dL", "umol/L", "17.10"),
    ("calcium", "mg/dL", "mmol/L", "0.2495"),
    ("phosphate", "mg/dL", "mmol/L", "0.3229"),
    ("magnesium", "mg/dL", "mmol/L", "0.4114"),
    ("iron", "ug/dL", "umol/L", "0.1791"),
    ("vitamin_d_25oh", "ng/mL", "nmol/L", "2.496"),
    ("vitamin_b12", "pg/mL", "pmol/L", "0.7378"),
    ("folate", "ng/mL", "nmol/L", "2.266"),
    ("testosterone", "ng/dL", "nmol/L", "0.03467"),
    ("cortisol", "ug/dL", "nmol/L", "27.59"),
    ("ft4", "ng/dL", "pmol/L", "12.87"),
    ("ft3", "pg/mL", "pmol/L", "1.536"),
    ("estradiol", "pg/mL", "pmol/L", "3.671"),
    ("progesterone", "ng/mL", "nmol/L", "3.180"),
    ("dhea_s", "ug/dL", "umol/L", "0.02714"),
];

#[test]
fn test_published_factor() {
    for (group, src, dst, factor) in PUBLISHED {
        let got = conv(d("1"), src, dst, group).unwrap_or_else(|| panic!("{group}"));
        let f = d(factor);
        assert!((got - f).abs() / f < d("0.001"), "{group} {got} {factor}");
    }
}

#[test]
fn test_every_row_is_cited_and_converts() {
    for (group, m) in tables::molar() {
        assert!(m.citation.starts_with("https://"), "{group}");
        assert!(m.g_per_mol.is_some() || m.valence.is_some(), "{group}");
        if let Some(mm) = &m.g_per_mol {
            let got = conv(d("1"), "g/L", "mol/L", group).unwrap_or_else(|| panic!("{group}"));
            let mm = Decimal::from_str(&mm.numer().to_string()).unwrap_or_default()
                / Decimal::from_str(&mm.denom().to_string()).unwrap_or_default();
            assert!((got * mm - Decimal::ONE).abs() < Decimal::new(1, 9), "{group}");
        }
    }
}

#[test]
fn test_bun_is_not_urea() {
    // Urea and urea nitrogen differ by 60.06 / 28.01 = 2.14: the trap the table names.
    let urea = conv(d("1"), "mg/dL", "mmol/L", "urea").unwrap_or_default();
    let bun = conv(d("1"), "mg/dL", "mmol/L", "bun").unwrap_or_default();
    assert_eq!((bun / urea).round_dp(2), d("2.14"));
}

#[test]
fn test_phosphate_is_phosphorus_not_po4() {
    let v = conv(d("1"), "mg/dL", "mmol/L", "phosphate").map(|v| v.round_dp(4));
    assert_eq!(v, Some(d("0.3229")));
}

// ---------------------------------------------- test_norm_resolve (no database) ----

async fn res(name: &str, lang: &str, unit: Option<&str>, specimen: Option<&str>) -> Resolution {
    let q = ResolveQuery {
        lang,
        unit,
        specimen,
        ..Default::default()
    };
    n::resolve_analyte(None, name, &q)
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

#[tokio::test]
async fn test_resolve() {
    type Case<'a> = (&'a str, &'a str, Option<&'a str>, Option<&'a str>, &'a str, &'a str);
    let cases: [Case; 32] = [
        ("Colesterol LDL", "es", Some("mg/dL"), None, "ldl_c", "13457-7"),
        ("Colesterol LDL", "es", Some("mmol/L"), None, "ldl_c", "39469-2"),
        ("Colesterol LDL directo", "es", Some("mg/dL"), None, "ldl_c", "18262-6"),
        ("LDL-Cholesterin", "de", Some("mg/dL"), None, "ldl_c", "2089-1"),
        ("Cholestérol LDL", "fr", Some("mmol/L"), None, "ldl_c", "39469-2"),
        (
            "Colesterol total",
            "es",
            Some("mg/dL"),
            None,
            "total_cholesterol",
            "2093-3",
        ),
        (
            "Colesterol total",
            "es",
            Some("mmol/L"),
            None,
            "total_cholesterol",
            "14647-2",
        ),
        (
            "Hemoglobina glicada (HbA1c)",
            "es",
            Some("%"),
            Some("blood"),
            "hba1c",
            "4548-4",
        ),
        ("HbA1c", "de", Some("mmol/mol"), None, "hba1c", "59261-8"),
        ("Hémoglobine glyquée", "fr", Some("%"), None, "hba1c", "4548-4"),
        ("TSH", "es", Some("µUI/mL"), None, "tsh", "3016-3"),
        ("Thyreotropin", "de", Some("mIU/L"), None, "tsh", "3016-3"),
        ("Ferritina", "es", Some("ng/mL"), None, "ferritin", "2276-4"),
        ("Creatinina", "es", Some("mg/dL"), None, "creatinine", "2160-0"),
        ("Creatinine", "en", Some("µmol/L"), None, "creatinine", "14682-9"),
        ("Créatinine", "fr", Some("µmol/L"), None, "creatinine", "14682-9"),
        (
            "Creatinina",
            "es",
            Some("mg/dL"),
            Some("orina"),
            "urine_creatinine",
            "2161-8",
        ),
        (
            "Creatinina en orina",
            "es",
            Some("mg/dL"),
            None,
            "urine_creatinine",
            "2161-8",
        ),
        ("Neutrófilos", "es", Some("%"), None, "neutrophils_pct", "770-8"),
        ("Neutrófilos", "es", Some("x10^3/µL"), None, "neutrophils_abs", "751-8"),
        ("Plaquetas", "es", Some("x10^9/L"), Some("blood"), "platelets", "777-3"),
        ("S-Glucosa", "es", Some("mg/dl"), None, "glucose", "2345-7"),
        ("Glucosa basal", "es", Some("mg/dL"), None, "glucose", "1558-6"),
        ("Glucosa", "es", Some("mmol/L"), None, "glucose", "14749-6"),
        (
            "Cociente albúmina/creatinina",
            "es",
            Some("mg/g"),
            Some("urine"),
            "urine_acr",
            "9318-7",
        ),
        (
            "Albumin/creatinine ratio",
            "en",
            Some("mg/mmol"),
            None,
            "urine_acr",
            "32294-1",
        ),
        ("CA 125", "es", Some("U/mL"), None, "ca125", "10334-1"),
        ("INR", "es", None, None, "inr", "6301-6"),
        ("ALT (GPT)", "es", Some("U/L"), Some("serum"), "alt", "1742-6"),
        ("GPT (ALAT)", "de", Some("U/l"), None, "alt", "1742-6"),
        (
            "Vitamina D (25-OH)",
            "es",
            Some("ng/mL"),
            None,
            "vitamin_d_25oh",
            "62292-8",
        ),
        (
            "25-OH-Vitamin D3",
            "de",
            Some("nmol/L"),
            None,
            "vitamin_d_25oh",
            "14635-7",
        ),
    ];
    for (name, lang, unit, specimen, group, loinc) in cases {
        let r = res(name, lang, unit, specimen).await;
        assert_eq!(
            (r.alias_group.as_str(), r.loinc.as_deref()),
            (group, Some(loinc)),
            "{name}: {r:?}"
        );
        assert!(
            r.reasons.is_empty() || r.reasons == ["method_uncertain"],
            "{name}: {r:?}"
        );
        assert!((0.8..=1.0).contains(&r.confidence), "{name}: {r:?}");
    }
}

#[tokio::test]
async fn test_same_name_different_unit_is_a_different_code() {
    // Never name alone: total cholesterol in mg/dL and in mmol/L are different LOINC codes.
    let mass = res("Colesterol total", "es", Some("mg/dL"), None).await;
    let molar = res("Colesterol total", "es", Some("mmol/L"), None).await;
    assert_eq!(mass.alias_group, molar.alias_group);
    assert_eq!(
        (mass.property.as_deref(), molar.property.as_deref()),
        (Some("MCnc"), Some("SCnc"))
    );
}

#[tokio::test]
async fn test_panel_names_are_refused() {
    for (name, lang) in [
        ("Perfil lipídico", "es"),
        ("Hemograma completo", "es"),
        ("Blutbild", "de"),
        ("Lipid panel", "en"),
        ("Bilan lipidique", "fr"),
    ] {
        let r = res(name, lang, None, None).await;
        assert!(r.refused && r.loinc.is_none(), "{name}");
    }
}

#[tokio::test]
async fn test_unknown_name_is_unmapped_and_scoped_to_the_provider() {
    let q = ResolveQuery {
        lang: "es",
        provider: Some("LabNorte"),
        ..Default::default()
    };
    let r = n::resolve_analyte(None, "Índice aterogénico", &q)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(r.loinc.is_none() && r.reasons == ["unmapped"]);
    assert_eq!(r.alias_group, "indice_aterogenico@labnorte");
}

#[tokio::test]
async fn test_wrong_unit_keeps_the_group_and_flags_the_dimension() {
    let r = res("Hemoglobina glicada (HbA1c)", "es", Some("mg/dL"), None).await;
    assert!(r.alias_group == "hba1c" && r.reasons.iter().any(|x| x == "unit_dimension_mismatch"));
    assert!(r.confidence < 0.6);
}

#[tokio::test]
async fn test_a_printed_u_is_read_by_the_code_property() {
    let tsh = res("TSH", "de", Some("mU/l"), None).await; // an ACnc code in [IU]: mU/l is mIU/L
    assert_eq!((tsh.loinc.as_deref(), tsh.reasons.len()), (Some("3016-3"), 0));
    let alt = res("ALAT", "fr", Some("UI/L"), None).await; // a CCnc enzyme: UI/L is U/L
    assert!(alt.alias_group == "alt" && alt.reasons.is_empty());
    let gram = res("TSH", "es", Some("mg/L"), None).await; // a mass unit is still wrong
    assert!(gram.reasons.iter().any(|x| x == "unit_dimension_mismatch"));
}

#[tokio::test]
async fn test_giga_and_tera_per_litre_are_counts_not_grams() {
    let wbc = res("Leucocytes", "fr", Some("G/L"), None).await;
    assert!(wbc.alias_group == "wbc" && wbc.reasons.is_empty());
    let rbc = res("Hématies", "fr", Some("T/L"), None).await;
    assert!(rbc.alias_group == "rbc" && rbc.reasons.is_empty());
    let grams = res("Leucocytes", "fr", Some("g/L"), None).await;
    assert!(grams.reasons.iter().any(|x| x == "unit_dimension_mismatch"));
}

/// Some US labs spell the multiplier of a cell count out (short scale: a billion is 10^9, a trillion
/// 10^12), write micro as `mc`, put the exponent in parentheses, write gram as `gm` or print HbA1c
/// as `% of total Hgb`. Each is the scale the result is on, not a unit we cannot read.
#[tokio::test]
async fn test_us_unit_spellings_are_read_on_their_scale() {
    for (printed, ucum) in [
        ("bil/L", "10*9/L"),
        ("tril/L", "10*12/L"),
        ("Thousand/uL", "10*3/uL"),
        ("Thous/mcL", "10*3/uL"),
        ("x10(3)/uL", "10*3/uL"),
        ("Million/uL", "10*6/uL"),
        ("Mill/mcL", "10*6/uL"),
        ("x10(6)/uL", "10*6/uL"),
        ("Cells/mcL", "/uL"),
        ("gm/dL", "g/dL"),
        ("% of total Hgb", "%"),
    ] {
        assert_eq!(to_ucum(printed).as_deref(), Some(ucum), "{printed}");
    }
    for (name, unit, group) in [
        ("WBC", "bil/L", "wbc"),
        ("RBC", "tril/L", "rbc"),
        ("Platelet count", "Thousand/uL", "platelets"),
        ("Red blood cells", "Mill/mcL", "rbc"),
        ("Absolute neutrophils", "Cells/mcL", "neutrophils_abs"),
        ("Hemoglobin", "gm/dL", "hemoglobin"),
        ("Hemoglobin A1c", "% of total Hgb", "hba1c"),
    ] {
        let r = res(name, "en", Some(unit), None).await;
        assert!(
            r.alias_group == group && r.reasons.is_empty(),
            "{name} in {unit}: {r:?}"
        );
    }
}

/// Micro written `mc` and an exponent in parentheses are read as rules, not one spelling at a time:
/// every multiplier pairs with `uL` and `mcL`, and every exponent with any unit. `M/mcL` is millions
/// per microlitre, not metres. A long-scale `billón`, the ambiguous `Mil/mcL` (US millions, Spanish
/// `mil` thousands) and a code that is not UCUM after the exponent is read stay unread.
#[tokio::test]
async fn test_mc_micro_and_parenthesised_exponents_read_in_any_combination() {
    for (printed, ucum) in [
        ("Thous/uL", "10*3/uL"),
        ("Thousand/mcL", "10*3/uL"),
        ("K/mcL", "10*3/uL"),
        ("x10(3)/mcL", "10*3/uL"),
        ("10(3)/uL", "10*3/uL"),
        ("Million/mcL", "10*6/uL"),
        ("M/mcL", "10*6/uL"),
        ("x10(9)/L", "10*9/L"),
        ("x10(12)/L", "10*12/L"),
        ("mg/mcL", "mg/uL"),
        // beside the None cases below: the Spanish lowercase mil and a single slash still read
        ("mil/uL", "10*3/uL"),
        ("10(3)/L", "10*3/L"),
    ] {
        assert_eq!(to_ucum(printed).as_deref(), Some(ucum), "{printed}");
    }
    for printed in ["billón/L", "x10()/uL", "x10(3/uL", "Mil/mcL", "10(3)//L", "x10^3//L"] {
        assert_eq!(to_ucum(printed), None, "{printed}");
    }
    let rbc = res("Red blood cells", "en", Some("M/mcL"), None).await;
    assert!(rbc.alias_group == "rbc" && rbc.reasons.is_empty(), "{rbc:?}");
}

#[tokio::test]
async fn test_a_method_word_is_kept_when_the_name_is_reduced() {
    for (name, lang, loinc) in [
        ("LDL-Cholesterin (berechnet)", "de", "13457-7"),
        ("Colesterol LDL (calculado)", "es", "13457-7"),
        ("LDL-Cholesterin (direkt)", "de", "18262-6"),
        ("LDL (berechnet)", "de", "13457-7"), // the alias "LDL" names no method: the name does
        ("LDL direkt", "de", "18262-6"),
    ] {
        let r = res(name, lang, Some("mg/dL"), None).await;
        assert_eq!((r.loinc.as_deref(), r.reasons.len()), (Some(loinc), 0), "{name}: {r:?}");
    }
}

/// Direct bilirubin is its own analyte, not a method of total bilirubin: a name read as total only
/// after dropping "direkt" is a partial match, never auto-accepted.
#[tokio::test]
async fn test_a_method_word_that_names_another_analyte_is_not_stripped_silently() {
    for (name, lang) in [("Bilirubin, direkt", "de"), ("Bilirubin direct", "en")] {
        let r = res(name, lang, Some("mg/dL"), None).await;
        assert!(
            r.alias_group != "bilirubin_total" || r.reasons.iter().any(|x| x == "name_partial"),
            "{name}"
        );
        let exact = res("Bilirubin direkt", "de", Some("mg/dL"), None).await;
        assert_eq!(
            (exact.alias_group.as_str(), exact.reasons.len(), exact.method),
            ("bilirubin_direct", 0, None)
        );
    }
}

#[tokio::test]
async fn test_a_name_matched_only_in_part_is_marked() {
    let r = res("Cortisol (tarde)", "es", Some("ug/dL"), None).await;
    assert!(r.alias_group == "cortisol" && r.reasons.iter().any(|x| x == "name_partial"));
    let gloss = res("GPT (ALT)", "de", Some("U/l"), None).await; // both halves name ALT
    assert!(gloss.alias_group == "alt" && gloss.reasons.is_empty());
}

#[tokio::test]
async fn test_a_text_result_picks_the_ordinal_code() {
    let text = |unit: Option<&'static str>| ResolveQuery {
        lang: "es",
        unit,
        text_result: true,
        ..Default::default()
    };
    let r = n::resolve_analyte(None, "Proteínas en orina", &text(None))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        (r.alias_group.as_str(), r.loinc.as_deref(), r.reasons.len()),
        ("urine_protein_strip", Some("20454-5"), 0)
    );
    let q = res("Proteínas en orina", "es", Some("mg/dL"), None).await;
    assert_ne!(q.loinc.as_deref(), Some("20454-5"));
    let g = n::resolve_analyte(None, "Glucosa en orina", &text(Some("mg/dL")))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(g.loinc.as_deref(), Some("25428-4")); // "Negativo mg/dL": the unit beside a text result names no quantity
}

#[tokio::test]
async fn test_egfr_without_a_year_is_the_older_code_and_marked() {
    let r = res("Filtrado glomerular estimado", "es", Some("mL/min/1.73m2"), None).await;
    assert_eq!(
        (r.loinc.as_deref(), r.reasons),
        (Some("62238-1"), vec!["method_uncertain".to_string()])
    );
    let r = res("Filtrado glomerular (CKD-EPI 2021)", "es", Some("mL/min/1.73m2"), None).await;
    assert_eq!((r.loinc.as_deref(), r.reasons.len()), (Some("98979-8"), 0));
}

#[tokio::test]
async fn test_candidates_are_scored() {
    let r = res("Creatinina", "es", Some("mg/dL"), None).await;
    assert!(!r.candidates.is_empty() && r.candidates[0].alias_group == "creatinine");
    assert!(r.candidates.windows(2).all(|w| w[0].confidence >= w[1].confidence));
}

/// An ignored table never reaches the image (the root .gitignore ignores data/).
#[test]
fn test_tables_are_not_git_ignored() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/terminology");
    let files: Vec<String> = tables::FILES
        .iter()
        .map(|(p, _)| p.to_string())
        .chain(["loinc/NOTICE.md".into()])
        .collect();
    let Ok(out) = std::process::Command::new("git")
        .arg("check-ignore")
        .args(&files)
        .current_dir(&root)
        .output()
    else {
        return; // git not installed
    };
    if out.status.code() == Some(128) {
        return; // not a git checkout
    }
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

/// core-data-09: a literal count multiplier is not a power of ten, a superscript exponent is, and a
/// bare `10` followed by digits that may be either is unreadable rather than guessed.
#[test]
fn test_count_multipliers_and_powers_of_ten() {
    let platelets = |printed: &str| {
        let ucum = to_ucum(printed)?;
        conv(d("250"), &ucum, "10*3/uL", "platelets")
    };
    // Each spelling means 250 thousand per µL.
    let misread: Vec<&str> = [
        "1000/µL",
        "×1000/µL",
        "x1000/ul",
        "10³/µL",
        "10^3/µL",
        "10*3/uL",
        "x10³/µL",
        "10 ³/µL",
        "１０³/µL",
    ]
    .into_iter()
    .filter(|printed| platelets(printed) != Some(d("250")))
    .collect();
    assert_eq!(misread, Vec::<&str>::new());
    assert_eq!(to_ucum("10³/µL").as_deref(), Some("10*3/uL"));
    assert_ne!(to_ucum("1000/µL").as_deref(), Some("10*0/uL"));
    // a literal 100 stays 100
    assert_eq!(
        conv(d("5"), &to_ucum("100/uL").expect("100/uL"), "/uL", "wbc"),
        Some(d("500"))
    );
    // `103` may be 103 or a lost 10³: refuse it
    for printed in ["103/uL", "x103/uL", "109/L", "x1012/L"] {
        assert_eq!(to_ucum(printed), None, "{printed}");
    }
}

/// A code received in a FHIR UCUM field is read as any printed unit is read and stored canonical.
/// A valid code outside our parser's subset reads to nothing and stays as received.
#[test]
fn test_a_received_ucum_code_is_stored_as_its_canonical_code() {
    use ownhealth_normalize::units::received_code;
    for (code, want) in [
        ("bil/L", "10*9/L"),
        ("K/uL", "10*3/uL"),
        ("Thous/uL", "10*3/uL"),
        ("mg/dl", "mg/dL"),
        ("mmol/l", "mmol/L"),
        ("10*9/L", "10*9/L"),
        ("mg/dL", "mg/dL"),
        ("Cel", "Cel"),
        ("[degF]", "[degF]"),
        ("[lb_av]", "[lb_av]"),
        ("[in_i]", "[in_i]"),
    ] {
        assert_eq!(received_code(code), want, "{code}");
    }
}

/// A received code our parser accepts keeps its own meaning. The siemens atom `S` is a conductance,
/// never a time, and `m/uL` is metres per microlitre, never millions. The only rewrite is the litre
/// spelled `l`, which UCUM defines beside `L`.
#[test]
fn test_a_valid_received_code_keeps_its_meaning() {
    use ownhealth_normalize::units::{parse_ucum, received_code};
    let read = |code: &str| parse_ucum(code).unwrap_or_else(|e| panic!("{code}: {e:?}"));
    let seconds = read("s");
    for code in ["uS", "mS", "kS", "S", "uS/cm"] {
        assert_ne!(read(code).dims, seconds.dims, "{code} is a conductance, not a time");
        assert_eq!(received_code(code), code, "{code}");
    }
    assert_eq!(read("mS").factor, read("uS").factor * read("10*3").factor);
    assert_eq!(read("m/uL").dims, read("/m2").dims, "m/uL is metres per microlitre");
    assert_eq!(received_code("m/uL"), "m/uL");
    for (code, want) in [
        ("l", "L"),
        ("dl", "dL"),
        ("fl", "fL"),
        ("mL/min", "mL/min"),
        ("ml/min", "mL/min"),
    ] {
        assert_eq!(received_code(code), want, "{code}");
        assert_eq!(read(code).factor, read(want).factor, "{code}");
    }
}

/// The siemens and lower-case litre atoms are read only in a received code. Every printed unit reads
/// as it did before they existed: an upper-case `S` on a report is still seconds, `m/uL` still
/// millions per microlitre, and a time still converts.
#[test]
fn test_printed_units_read_as_before_the_siemens_and_litre_atoms() {
    for (printed, ucum) in [
        ("S", "s"),
        ("s", "s"),
        ("sec", "s"),
        ("ms", "ms"),
        ("uS", "us"),
        ("mg/dl", "mg/dL"),
        ("mmol/l", "mmol/L"),
        ("U/l", "U/L"),
        ("fl", "fL"),
        ("m/uL", "10*6/uL"),
    ] {
        assert_eq!(to_ucum(printed).as_deref(), Some(ucum), "{printed}");
    }
    assert_eq!(conv(d("90"), "s", "min", "pt"), Some(d("1.5")));
    assert_eq!(
        conv(d("1"), "mS", "s", "pt"),
        None,
        "a conductance never converts to a time"
    );
}

/// Some US labs print how a value was obtained after its unit: `mg/dL (calc)` on a calculated LDL.
/// The note is not part of the unit. Parentheses that belong to a unit stay, and a note with no unit
/// before it is still no unit.
#[tokio::test]
async fn test_a_method_note_after_the_unit_is_not_part_of_the_unit() {
    for (printed, ucum) in [
        ("mg/dL (calc)", Some("mg/dL")),
        ("MG/DL (CALC)", Some("mg/dL")),
        ("mg/dL(calc)", Some("mg/dL")),
        ("mg/dL (calc.)", Some("mg/dL")),
        ("mg/dL (calculated)", Some("mg/dL")),
        ("mmol/L (calc)", Some("mmol/L")),
        ("(calc)", None),
        ("(CALC)", None),
        ("mg/dL calc", None),
        ("mg/dL (fasting)", None),
        ("g/(24.h)", Some("g/(24.h)")),
        ("x10(3)/uL", Some("10*3/uL")),
    ] {
        assert_eq!(to_ucum(printed).as_deref(), ucum, "{printed}");
    }
    let row = async |name: &'static str, value: &'static str, unit: Option<&'static str>| {
        let x = n::DeriveIn {
            printed_name: name,
            printed_unit: unit,
            unit_ucum: None,
            value: Some(d(value)),
            comparator: None,
            text_code: None,
            printed_value: Some(value),
            range: None,
            printed_flag: None,
            lang: "en",
            specimen: None,
            method: None,
            provider: None,
            loinc: None,
            household_id: None,
            profile_id: None,
        };
        let (derived, _, checks) = n::derive(None, &x).await.unwrap_or_else(|e| panic!("{e}"));
        let failed: Vec<String> = checks
            .iter()
            .filter(|c| !c.ok)
            .filter_map(|c| c.reason.clone())
            .collect();
        (derived.loinc, derived.value_canonical, failed)
    };
    for (name, value, unit, loinc) in [
        ("LDL Cholesterol", "100", Some("mg/dL (calc)"), "13457-7"),
        ("LDL Cholesterol", "100", Some("MG/DL (CALC)"), "13457-7"),
        ("Non-HDL cholesterol", "130", Some("mg/dL (calc)"), "43396-1"),
        ("Cholesterol/HDL ratio", "3.5", Some("(calc)"), "9830-1"),
    ] {
        assert_eq!(
            row(name, value, unit).await,
            (Some(loinc.to_string()), Some(d(value)), vec![]),
            "{name} {unit:?}"
        );
    }
    // A name that names a method keeps it: the note in the unit column is the last choice.
    for name in ["LDL cholesterol (direct)", "LDL cholesterol (calculated)", "LDL direct"] {
        assert_eq!(
            row(name, "100", Some("mg/dL (calc)")).await,
            row(name, "100", Some("mg/dL")).await,
            "{name}"
        );
    }
    // When nothing before it names a method the group tells apart (the source, the alias, the
    // name), the note does. A German `LDL` is the method-agnostic code on its own and the
    // calculated one with the note.
    for (unit, loinc, method) in [
        ("mg/dL", "2089-1", None),
        ("mg/dL (berechnet)", "13457-7", Some("calculated")),
        ("mg/dL (calc)", "13457-7", Some("calculated")),
    ] {
        let r = res("LDL", "de", Some(unit), None).await;
        assert_eq!(
            (r.loinc.as_deref(), r.method.as_deref(), r.reasons.len()),
            (Some(loinc), method, 0),
            "LDL {unit}"
        );
    }
    let direct = res("LDL direkt", "de", Some("mg/dL (calc)"), None).await;
    assert_eq!(
        (direct.loinc.as_deref(), direct.method.as_deref()),
        (Some("18262-6"), Some("direct"))
    );
    // A source that sends the calculated method with the note gets the calculated code.
    let noted = ResolveQuery {
        lang: "de",
        unit: Some("mg/dL (calc)"),
        method: Some("calculated"),
        ..Default::default()
    };
    let again = n::resolve_analyte(None, "LDL", &noted)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(again.loinc.as_deref(), Some("13457-7"));
    assert_eq!(units::method_note("(CALC)"), Some("calculated"));
    assert_eq!(units::method_note("mg/dL"), None);
    assert_eq!(units::method_note("mg/dL (fasting)"), None);
    // A note alone is no unit: a test that needs one still waits in review.
    let (_, canonical, failed) = row("Glucose", "90", Some("(calc)")).await;
    assert!(canonical.is_none() && failed.iter().any(|r| r == "unit_dimension_mismatch"));
}

/// The note in the unit column is the last choice for the method, after the source's method, the
/// alias's own method and a method word in the name. A method the source sends that the group does
/// not tell apart is skipped, and the note still applies.
#[tokio::test]
async fn test_a_method_note_comes_after_every_other_method() {
    let q = ResolveQuery {
        lang: "de",
        unit: Some("mg/dL (calc)"),
        method: Some("enzymatic"),
        ..Default::default()
    };
    let r = n::resolve_analyte(None, "LDL", &q)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        (r.loinc.as_deref(), r.method.as_deref()),
        (Some("13457-7"), Some("calculated")),
        "{r:?}"
    );
    // Globulin tells calculated apart too: the note files it under the calculated code.
    let r = res("Globulin", "en", Some("g/dL (calc)"), None).await;
    assert_eq!(
        (r.alias_group.as_str(), r.loinc.as_deref(), r.reasons.len()),
        ("globulin", Some("10834-0"), 0),
        "{r:?}"
    );
}

/// Some US labs print globulin and the albumin/globulin ratio on every metabolic panel. They are
/// tests of their own: globulin is total protein minus albumin, and the ratio has no unit. A name
/// that only contains "globulin" (SHBG, thyroglobulin, an immunoglobulin) stays where it was.
#[tokio::test]
async fn test_globulin_and_the_albumin_globulin_ratio_are_their_own_tests() {
    for (name, unit, group, loinc) in [
        ("Globulin", Some("g/dL"), "globulin", "2336-6"),
        ("GLOBULIN", Some("g/dL"), "globulin", "2336-6"),
        ("Globulin, Total", Some("g/dL"), "globulin", "2336-6"),
        ("Globulin, Calculated", Some("g/dL"), "globulin", "10834-0"),
        ("Globulin", Some("g/L"), "globulin", "2336-6"),
        ("Albumin/Globulin Ratio", None, "albumin_globulin_ratio", "1759-0"),
        ("A/G Ratio", None, "albumin_globulin_ratio", "1759-0"),
        ("A/G Ratio", Some("ratio"), "albumin_globulin_ratio", "1759-0"),
    ] {
        let r = res(name, "en", unit, None).await;
        assert_eq!(
            (r.alias_group.as_str(), r.loinc.as_deref(), r.reasons.len()),
            (group, Some(loinc), 0),
            "{name} {unit:?}: {r:?}"
        );
    }
    for (name, unit, group) in [
        ("Sex hormone binding globulin", "nmol/L", "shbg"),
        ("Thyroglobulin", "ng/mL", "thyroglobulin"),
        ("Immunoglobulin G", "mg/dL", "igg"),
        ("Albumin", "g/dL", "albumin"),
        ("Total protein", "g/dL", "total_protein"),
        ("Albumin/creatinine ratio", "mg/g", "urine_acr"),
    ] {
        let r = res(name, "en", Some(unit), None).await;
        assert!(r.alias_group == group && r.reasons.is_empty(), "{name}: {r:?}");
    }
    assert_eq!(conv(d("2.8"), "g/dL", "g/L", "globulin"), Some(d("28")));
}

/// Names as some US labs print them: the abbreviation after the full name (`Alanine Aminotransferase
/// -ALT`), the qualifier without its comma (`Bilirubin Total`), and short forms (`CREAT`, `TOT BILI`,
/// `EOS`). Each is a second spelling of a test we already know, and the unit still picks between a
/// percentage and a count.
#[tokio::test]
async fn test_us_lab_names_resolve_to_the_tests_they_name() {
    for (name, unit, group) in [
        ("Alanine Aminotransferase -ALT", Some("U/L"), "alt"),
        ("Aspartate Aminotransferase -AST", Some("U/L"), "ast"),
        ("Alkaline Phosphatase -ALP", Some("U/L"), "alp"),
        ("Blood Urea Nitrogen -BUN", Some("mg/dL"), "bun"),
        ("Carbon Dioxide -CO2", Some("mmol/L"), "co2_total"),
        ("CARBON DIOXIDE", Some("mmol/L"), "co2_total"),
        ("Bilirubin Total", Some("mg/dL"), "bilirubin_total"),
        ("TOT BILI", Some("mg/dL"), "bilirubin_total"),
        ("Protein Total", Some("g/dL"), "total_protein"),
        ("T PROT", Some("g/dL"), "total_protein"),
        ("CREAT", Some("mg/dL"), "creatinine"),
        ("GLUC", Some("mg/dL"), "glucose"),
        ("Insulin Level", Some("u[IU]/mL"), "insulin"),
        ("C Reactive Protein, High Sensitivity", Some("mg/L"), "crp_hs"),
        ("Vit D-25 OH", Some("ng/mL"), "vitamin_d_25oh"),
        ("Vitamin D, 25 Hydroxy", Some("ng/mL"), "vitamin_d_25oh"),
        ("CHOL", Some("mg/dL"), "total_cholesterol"),
        ("HDL CHOL", Some("mg/dL"), "hdl_c"),
        ("LDL CHOL", Some("mg/dL"), "ldl_c"),
        ("Non-HDL Cholesterol, Calculated", Some("mg/dL"), "non_hdl_c"),
        ("TRIG", Some("mg/dL"), "triglycerides"),
        ("Triglycerides by NMR", Some("mg/dL"), "triglycerides"),
        ("CHOL/HDL RATIO", None, "chol_hdl_ratio"),
        ("CHOL/HDL C RATIO", None, "chol_hdl_ratio"),
        ("RDW CV", Some("%"), "rdw"),
        ("SP GRAVITY", None, "urine_sg"),
        ("BASOS", Some("%"), "basophils_pct"),
        ("EOS", Some("%"), "eosinophils_pct"),
        ("LYMPHS", Some("%"), "lymphocytes_pct"),
        ("MONOS", Some("%"), "monocytes_pct"),
        ("POLYS", Some("%"), "neutrophils_pct"),
        ("EOS", Some("10*3/uL"), "eosinophils_abs"),
        ("POLYS", Some("10*3/uL"), "neutrophils_abs"),
        ("Basophil %", Some("%"), "basophils_pct"),
        ("Eosinophil %", Some("%"), "eosinophils_pct"),
        ("Lymphocyte %", Some("%"), "lymphocytes_pct"),
        ("Monocyte %", Some("%"), "monocytes_pct"),
        ("Neutrophil %", Some("%"), "neutrophils_pct"),
        ("BASOPHILS,%", Some("%"), "basophils_pct"),
        ("EOSINOPHILS,%", Some("%"), "eosinophils_pct"),
        ("MONOCYTES,%", Some("%"), "monocytes_pct"),
        ("TOTAL LYMPHOCYTES,%", Some("%"), "lymphocytes_pct"),
        ("TOTAL NEUTROPHILS,%", Some("%"), "neutrophils_pct"),
    ] {
        let r = res(name, "en", unit, None).await;
        assert!(
            r.alias_group == group && r.loinc.is_some() && r.reasons.is_empty(),
            "{name} {unit:?}: {r:?}"
        );
    }
    // A neighbour keeps its own test.
    for (name, unit, group) in [
        ("Direct bilirubin", "mg/dL", "bilirubin_direct"),
        ("Creatine kinase", "U/L", "ck"),
        ("Creatinine clearance", "mL/min", "creatinine_clearance"),
        ("Bicarbonate", "mmol/L", "bicarbonate"),
    ] {
        let r = res(name, "en", Some(unit), None).await;
        assert_eq!(r.alias_group, group, "{name}: {r:?}");
    }
    // `LDL CHOL` does not say how the value was obtained, so it takes the LOINC code with no method.
    // A method word printed in the name still decides.
    for (name, method, loinc) in [
        ("LDL CHOL", None, "2089-1"),
        ("LDL CHOL DIRECT", Some("direct"), "18262-6"),
        ("LDL Chol, Direct", Some("direct"), "18262-6"),
    ] {
        let r = res(name, "en", Some("mg/dL"), None).await;
        assert!(
            r.alias_group == "ldl_c"
                && r.method.as_deref() == method
                && r.loinc.as_deref() == Some(loinc)
                && r.reasons.is_empty(),
            "{name}: {r:?}"
        );
    }
    // A blood-gas pressure printed as `Carbon dioxide` is not a total CO2: it waits in review.
    let r = res("Carbon dioxide", "en", Some("mm[Hg]"), None).await;
    assert!(r.reasons.iter().any(|x| x == "unit_dimension_mismatch"), "{r:?}");
    // An English short form also reads on a report in another language.
    for lang in ["es", "de", "fr"] {
        let r = res("EOS", lang, Some("%"), None).await;
        assert!(
            r.alias_group == "eosinophils_pct" && r.reasons.is_empty(),
            "{lang}: {r:?}"
        );
    }
}

/// A test with no unit of its own (a ratio, an INR, a pH, a specific gravity) takes its canonical unit
/// when nothing is printed in the unit cell. Text we cannot read is not nothing: it may be a flag, part
/// of a range or a unit we do not know yet, so the row waits in review like any other test's would.
#[tokio::test]
async fn test_unreadable_unit_text_on_a_unitless_test_waits_in_review() {
    let row =
        async |name: &'static str, value: &'static str, unit: Option<&'static str>, code: Option<&'static str>| {
            let x = n::DeriveIn {
                printed_name: name,
                printed_unit: unit,
                unit_ucum: code,
                value: Some(d(value)),
                comparator: None,
                text_code: None,
                printed_value: Some(value),
                range: None,
                printed_flag: None,
                lang: "en",
                specimen: None,
                method: None,
                provider: None,
                loinc: None,
                household_id: None,
                profile_id: None,
            };
            let (derived, _, checks) = n::derive(None, &x).await.unwrap_or_else(|e| panic!("{e}"));
            let failed: Vec<String> = checks
                .iter()
                .filter(|c| !c.ok)
                .filter_map(|c| c.reason.clone())
                .collect();
            (derived.unit_ucum, derived.value_canonical, failed)
        };
    for (name, value, canonical) in [
        ("Cholesterol/HDL ratio", "3.5", "{ratio}"),
        ("INR", "1.1", "{INR}"),
        ("Urine specific gravity", "1.015", "{Spec_grav}"),
        ("Urine pH", "6.0", "[pH]"),
        ("pH (arterial)", "7.40", "[pH]"),
    ] {
        // Nothing printed: no cell, an empty cell, a placeholder dash, a method note alone.
        for unit in [None, Some(""), Some("-"), Some("--"), Some("."), Some("(calc)")] {
            assert_eq!(
                row(name, value, unit, None).await,
                (Some(canonical.to_string()), Some(d(value)), vec![]),
                "{name} {unit:?}"
            );
        }
        // Text we cannot read: held, with no canonical value.
        for unit in ["xyz", "0.8-1.2", "units", "n/a", "calc"] {
            let (ucum, value_canonical, failed) = row(name, value, Some(unit), None).await;
            assert!(
                ucum.is_none() && value_canonical.is_none() && failed.iter().any(|r| r == "unit_dimension_mismatch"),
                "{name} {unit}: {ucum:?} {value_canonical:?} {failed:?}"
            );
        }
    }
    // A unit we can read is judged as before.
    assert_eq!(row("INR", "1.1", Some("INR"), None).await.2, Vec::<String>::new());
    assert_eq!(
        row("Cholesterol/HDL ratio", "3.5", Some("ratio"), None).await.2,
        Vec::<String>::new()
    );
    assert_eq!(row("Urine pH", "6.0", Some("pH"), None).await.2, Vec::<String>::new());
    assert!(
        row("INR", "1.1", Some("mg/dL"), None)
            .await
            .2
            .iter()
            .any(|r| r == "unit_dimension_mismatch")
    );
    // A received unit code is the unit: display text beside it does not hold the row.
    assert_eq!(
        row("Cholesterol/HDL ratio", "3.5", Some("xyz"), Some("{ratio}")).await,
        (Some("{ratio}".to_string()), Some(d("3.5")), vec![])
    );
    for (printed, unread) in [
        ("xyz", true),
        ("0.8-1.2", true),
        ("103/uL", true),
        ("", false),
        (" ", false),
        ("-", false),
        ("(calc)", false),
        ("ratio", false),
        ("mg/dL", false),
        ("mg/dL (calc)", false),
    ] {
        assert_eq!(units::is_unread(printed), unread, "{printed:?}");
    }
}

/// An INR of 1.1 with this unit cell and received code -> (unit_ucum, value_canonical, failed checks).
async fn inr_row(unit: Option<&str>, code: Option<&str>) -> (Option<String>, Option<Decimal>, Vec<String>) {
    let x = n::DeriveIn {
        printed_name: "INR",
        printed_unit: unit,
        unit_ucum: code,
        value: Some(d("1.1")),
        comparator: None,
        text_code: None,
        printed_value: Some("1.1"),
        range: None,
        printed_flag: None,
        lang: "en",
        specimen: None,
        method: None,
        provider: None,
        loinc: None,
        household_id: None,
        profile_id: None,
    };
    let (derived, _, checks) = n::derive(None, &x).await.unwrap_or_else(|e| panic!("{e}"));
    let failed = checks
        .iter()
        .filter(|c| !c.ok)
        .filter_map(|c| c.reason.clone())
        .collect();
    (derived.unit_ucum, derived.value_canonical, failed)
}

/// Issue 383 through a received code: a code we can read is the unit, one nothing can read holds the
/// row as unread printed text does.
#[tokio::test]
async fn test_a_received_code_nothing_can_read_waits_in_review() {
    assert_eq!(
        inr_row(None, Some("{INR}")).await,
        (Some("{INR}".to_string()), Some(d("1.1")), vec![])
    );
    for code in ["0.8-1.2", "xyz!"] {
        assert_eq!(units::read_code(code), None, "{code}");
        let (ucum, value_canonical, failed) = inr_row(Some("xyz"), Some(code)).await;
        assert!(
            ucum.is_none() && value_canonical.is_none() && failed.iter().any(|r| r == "unit_dimension_mismatch"),
            "{code}: {ucum:?} {value_canonical:?} {failed:?}"
        );
    }
}

/// An em dash or a longer run of dashes in the unit cell is a placeholder, as `-` and `--` are.
#[tokio::test]
async fn test_a_run_of_dashes_is_nothing_printed() {
    for unit in [
        "\u{2014}",
        "---",
        "\u{2013}\u{2013}",
        "\u{2015}",
        "\u{2012}",
        "\u{2010}",
        "\u{2011}",
    ] {
        assert!(!units::is_unread(unit), "{unit:?}");
        assert_eq!(
            inr_row(Some(unit), None).await,
            (Some("{INR}".to_string()), Some(d("1.1")), vec![]),
            "{unit:?}"
        );
    }
}

/// Name resolution scores the unit as the derivation judges it: unread text in the unit cell of a
/// test with no unit of its own does not fit, while nothing printed and a unit we read do.
#[tokio::test]
async fn test_resolution_judges_an_unread_unit_as_the_derivation_does() {
    for (unit, fits) in [
        (None, true),
        (Some("(calc)"), true),
        (Some("INR"), true),
        (Some("xyz"), false),
        (Some("0.8-1.2"), false),
    ] {
        let r = res("INR", "en", unit, None).await;
        assert_eq!(r.candidates.first().map(|c| c.unit_ok), Some(fits), "{unit:?} {r:?}");
    }
}

/// A method note after a per-creatinine unit (`mg/g creat (calc)`) leaves the unit as `mg/g creat`
/// reads: the suffix goes once the note is gone.
#[test]
fn test_a_note_after_a_creatinine_suffix_reads_the_unit() {
    for printed in ["mg/g creat (calc)", "mg/g creat(calc)", "mg/g de creatinina (calc)"] {
        assert_eq!(n::units::to_ucum(Some(printed)).as_deref(), Some("mg/g"), "{printed}");
        assert!(!units::is_unread(printed), "{printed}");
    }
}

/// Only a creatinine spelling is a per-creatinine suffix, and a bare `creat` or `crea` needs
/// whitespace before it: a garbled cell (`mg/dLdecreat`) or another word (`mg/dL creative`) stays
/// unread, so a test whose unit is `mg/dL` waits in review instead of reading it as `mg/dL`.
#[test]
fn test_the_creatinine_suffix_strips_only_creatinine() {
    for printed in [
        "mg/g creat",
        "mg/g de creat",
        "mg/g crea",
        "mg/g creatinina",
        "mg/g decreatinina",
        "mg/g de creatinina (calc)",
        "mg/g Creat.",
    ] {
        assert_eq!(n::units::to_ucum(Some(printed)).as_deref(), Some("mg/g"), "{printed}");
        assert!(!units::is_unread(printed), "{printed}");
    }
    for printed in ["mg/dL creative", "mg/dLdecreat", "mg/dL creatures"] {
        assert_eq!(n::units::to_ucum(Some(printed)), None, "{printed}");
        assert!(units::is_unread(printed), "{printed}");
    }
    // the note after the suffix still names the method
    assert_eq!(units::method_note("mg/g creat (calc)"), Some("calculated"));
}

/// An absolute differential count of `value` in `unit` -> the reasons its derivation fails.
async fn count_reasons(name: &str, value: &str, unit: &str) -> Vec<String> {
    let x = n::DeriveIn {
        printed_name: name,
        printed_unit: Some(unit),
        unit_ucum: None,
        value: Some(d(value)),
        comparator: None,
        text_code: None,
        printed_value: Some(value),
        range: None,
        printed_flag: None,
        lang: "en",
        specimen: None,
        method: None,
        provider: None,
        loinc: None,
        household_id: None,
        profile_id: None,
    };
    let (_, _, checks) = n::derive(None, &x).await.unwrap_or_else(|e| panic!("{e}"));
    checks
        .iter()
        .filter(|c| !c.ok)
        .filter_map(|c| c.reason.clone())
        .collect()
}

/// Issue 379: an absolute differential count is reported to 0.01 x10^3/uL, so `4.2 Cells/mcL` read as
/// 0.0042 x10^3/uL is a scale error and waits in review, while `4200 Cells/mcL` and an exact 0 (no
/// basophils at all) are counts.
#[tokio::test]
async fn test_an_absolute_count_below_its_resolution_is_implausible() {
    for name in [
        "Absolute neutrophils",
        "Absolute lymphocytes",
        "Absolute monocytes",
        "Absolute eosinophils",
        "Absolute basophils",
    ] {
        let low = count_reasons(name, "4.2", "Cells/mcL").await;
        assert!(low.iter().any(|r| r == "implausible"), "{name}: {low:?}");
        assert!(low.iter().any(|r| r == "suspect_separator"), "{name}: {low:?}");
        assert_eq!(
            count_reasons(name, "4200", "Cells/mcL").await,
            Vec::<String>::new(),
            "{name}"
        );
        assert_eq!(
            count_reasons(name, "0", "10*3/uL").await,
            Vec::<String>::new(),
            "{name}"
        );
        assert_eq!(
            count_reasons(name, "0.01", "10*3/uL").await,
            Vec::<String>::new(),
            "{name}"
        );
    }
}

/// Issue 404: one analyte printed under another lab's name joins its series. A systematic (NPU)
/// name reads as its analyte, with its specimen prefix as the specimen, and a total 25-OH vitamin D
/// printed as `(D3+D2)` is the same vitamin D. A `B-` that is not an NPU prefix is not blood.
#[tokio::test]
async fn test_another_labs_name_for_an_analyte_joins_its_series() {
    for (name, unit, group, loinc) in [
        ("Srm-Ferritina; c.masa", "ng/mL", "ferritin", "2276-4"),
        ("Srm—Ferritina; c.masa", "µg/L", "ferritin", "2276-4"),
        ("U-Creatinina; c.sust.", "mg/dL", "urine_creatinine", "2161-8"),
        ("25-hidroxi vitamina D (D3+D2)", "µg/L", "vitamin_d_25oh", ""),
        ("25-OH Vitamina D", "ng/mL", "vitamin_d_25oh", ""),
    ] {
        let r = res(name, "es", Some(unit), None).await;
        assert_eq!(r.alias_group, group, "{name}: {r:?}");
        assert!(r.reasons.is_empty(), "{name}: {r:?}");
        if !loinc.is_empty() {
            assert_eq!(r.loinc.as_deref(), Some(loinc), "{name}: {r:?}");
        }
    }
    let d2d3 = res("25-hidroxi vitamina D (D3+D2)", "es", Some("µg/L"), None).await;
    let plain = res("25-OH Vitamina D", "es", Some("ng/mL"), None).await;
    assert_eq!(d2d3.loinc, plain.loinc, "one code for both names");
    assert_eq!(n::resolve::specimen_from_name("b-hcg"), None);
    assert_eq!(
        n::resolve::specimen_from_name("srm-ferritina; c.masa"),
        Some("Ser/Plas")
    );
}

/// Issue 404: analytes labs print that had no group of their own now join one, with the LOINC code
/// the shipped subset has for them, and DHEA is not DHEA-S.
#[tokio::test]
async fn test_analytes_without_a_group_now_have_one() {
    for (name, lang, unit, group, loinc) in [
        ("Haptoglobina", "es", Some("mg/dL"), "haptoglobin", "4542-7"),
        ("Haptoglobin", "en", Some("g/L"), "haptoglobin", "4542-7"),
        ("Amilasa pancreática", "es", Some("U/L"), "amylase_pancreatic", "1805-1"),
        ("Anti-HBs", "es", Some("mUI/mL"), "anti_hbs", "16935-9"),
        ("Ratio TTPA", "es", None, "aptt_ratio", "63561-5"),
        ("DHEA", "en", Some("ng/mL"), "dhea", "2193-1"),
        ("DHEA-S", "en", Some("ug/dL"), "dhea_s", "2191-5"),
    ] {
        let r = res(name, lang, unit, None).await;
        assert_eq!(r.alias_group, group, "{name}: {r:?}");
        if loinc.is_empty() {
            assert_eq!(r.loinc, None, "{name}: {r:?}");
        } else {
            assert_eq!(r.loinc.as_deref(), Some(loinc), "{name}: {r:?}");
        }
    }
    let core = res("Anti-HBc", "es", None, None).await;
    assert_eq!(core.alias_group, "anti_hbc", "{core:?}");
}

/// Issue 448: a placeholder received code beside a display that carries a method note reads the
/// note, so a calculated LDL keeps the calculated code (13457-7), not the method-agnostic 2089-1.
/// A German `LDL` names no method on its own (2089-1 with a plain `mg/dL`), so only the note can
/// make it the calculated code.
#[tokio::test]
async fn test_a_placeholder_code_does_not_hide_the_method_note_in_the_display() {
    for ((name, lang), code) in [("LDL Cholesterol", "en"), ("LDL", "de")]
        .into_iter()
        .flat_map(|named| [None, Some("-"), Some("--"), Some(".")].map(|code| (named, code)))
    {
        let x = n::DeriveIn {
            printed_name: name,
            printed_unit: Some("mg/dL (calc)"),
            unit_ucum: code,
            value: Some(d("100")),
            comparator: None,
            text_code: None,
            printed_value: Some("100"),
            range: None,
            printed_flag: None,
            lang,
            specimen: None,
            method: None,
            provider: None,
            loinc: None,
            household_id: None,
            profile_id: None,
        };
        let (derived, _, checks) = n::derive(None, &x).await.unwrap_or_else(|e| panic!("{e}"));
        let failed: Vec<String> = checks
            .iter()
            .filter(|c| !c.ok)
            .filter_map(|c| c.reason.clone())
            .collect();
        assert_eq!(
            (
                derived.loinc.as_deref(),
                derived.method.as_deref(),
                derived.unit_ucum.as_deref(),
                failed
            ),
            (Some("13457-7"), Some("calculated"), Some("mg/dL"), vec![]),
            "{name} {code:?}"
        );
    }
}

/// Issue 431: a placeholder received code (`-`, `--`, `.`) is no code on import, as replay reads it,
/// so an INR of 1.1 with display `INR` reads `{INR}` on both paths.
#[tokio::test]
async fn test_a_placeholder_code_is_no_code_on_import_and_on_replay() {
    for code in ["-", "--", "."] {
        assert_eq!(
            inr_row(Some("INR"), Some(code)).await,
            (Some("{INR}".to_string()), Some(d("1.1")), vec![]),
            "{code}"
        );
        assert_eq!(
            units::read_unit_cell(Some(code), Some("INR")),
            (Some("{INR}".to_string()), false),
            "{code}"
        );
        assert_eq!(
            n::UnitInput::from_pair(Some(code), Some("INR"))
                .and_then(n::UnitInput::as_ucum)
                .as_deref(),
            Some("{INR}"),
            "{code}"
        );
    }
}

/// Issue 432: whether a band for pregnancy could judge a row reads only the row's printed range, its
/// source's bit and the profile's sex, never a pregnancy record: a Spanish report's trimester band
/// for a woman or an unknown sex, a range a FHIR source sent beside one for pregnancy; never for a
/// man, a typed range or a range with no such band. A row stored before its basis is read by its
/// printed range, whatever its language.
#[test]
fn a_pregnancy_band_could_judge_only_what_the_row_and_the_sex_say() {
    let printed = n::read_basis(
        n::BoundsSource::Printed,
        units::UnitInput::from_stored(Some("g/dL")),
        "es",
    );
    let banded = Some("Mujeres: 12,0-16,0; 3er trimestre: 11,0-14,0");
    assert!(n::pregnancy_band_could_judge(banded, Some(&printed), Some("female")));
    assert!(n::pregnancy_band_could_judge(banded, Some(&printed), None));
    assert!(n::pregnancy_band_could_judge(banded, Some(&printed), Some("unknown")));
    assert!(!n::pregnancy_band_could_judge(banded, Some(&printed), Some("male")));
    assert!(!n::pregnancy_band_could_judge(
        Some("Mujeres: 12,0-16,0"),
        Some(&printed),
        Some("female")
    ));
    assert!(n::pregnancy_band_could_judge(banded, None, Some("female")));
    assert!(!n::pregnancy_band_could_judge(banded, None, Some("male")));
    assert!(!n::pregnancy_band_could_judge(
        Some("Mujeres: 12,0-16,0"),
        None,
        Some("female")
    ));
    let english = n::read_basis(
        n::BoundsSource::Printed,
        units::UnitInput::from_stored(Some("mg/dL")),
        "en",
    );
    assert!(n::pregnancy_band_could_judge(
        Some("Women: 15 - 25; Pregnancy: 12 - 20"),
        Some(&english),
        Some("female")
    ));
    let typed = n::read_basis(
        n::BoundsSource::Typed,
        units::UnitInput::from_stored(Some("mg/dL")),
        "en",
    );
    assert!(!n::pregnancy_band_could_judge(
        Some("15 - 25"),
        Some(&typed),
        Some("female")
    ));
    let mut received = n::read_basis(
        n::BoundsSource::Received,
        units::UnitInput::from_stored(Some("g/dL")),
        "en",
    );
    assert!(!n::pregnancy_band_could_judge(None, Some(&received), Some("female")));
    received.pregnancy_range_sent = true;
    assert!(n::pregnancy_band_could_judge(None, Some(&received), Some("female")));
    assert!(!n::pregnancy_band_could_judge(None, Some(&received), Some("male")));
    // the judgement a pregnancy made is not read: a row that assumed none reads as one that did not
    let mut assumed = printed.clone();
    assumed.assumed_not_pregnant = true;
    assert_eq!(
        n::pregnancy_band_could_judge(banded, Some(&assumed), Some("female")),
        n::pregnancy_band_could_judge(banded, Some(&printed), Some("female"))
    );
}

/// A specimen, a code, and the code a second reading gives.
type Moved = BTreeSet<(String, String, String)>;

/// Every curated name, read under each specimen heading and in each unit its codes are printed in: what a
/// second reading makes of the row as it was stored. Gives how many rows each specimen had, and the codes that
/// changed.
async fn read_twice() -> (BTreeMap<String, usize>, Moved) {
    let mut rows = BTreeMap::new();
    let mut moved = BTreeSet::new();
    for alias in tables::aliases().values().flatten() {
        let mut units: BTreeSet<Option<&str>> = BTreeSet::from([None, Some("/campo"), Some("/µL")]);
        for heading in [None, Some("Urine"), Some("Bld"), Some("Ser/Plas")] {
            let group = n::resolve::twin(&alias.alias_group, heading, None, false);
            for code in tables::codes_by_group().get(&group).into_iter().flatten() {
                units.extend(code.example_ucum.split(';').filter(|u| !u.is_empty()).map(Some));
            }
        }
        for heading in [None, Some("Urine"), Some("Bld"), Some("Ser/Plas")] {
            for unit in &units {
                let row = |specimen| n::DeriveIn {
                    printed_name: &alias.alias,
                    printed_unit: *unit,
                    unit_ucum: None,
                    value: Some(d("1")),
                    comparator: None,
                    text_code: None,
                    printed_value: Some("1"),
                    range: None,
                    printed_flag: None,
                    lang: &alias.lang,
                    specimen,
                    method: None,
                    provider: None,
                    loinc: None,
                    household_id: None,
                    profile_id: None,
                };
                let (first, res, _) = n::derive(None, &row(heading)).await.unwrap_or_else(|e| panic!("{e}"));
                let wrong = |r: &String| r == "name_partial" || r == "unit_dimension_mismatch";
                let (Some(specimen), Some(code)) = (first.specimen, first.loinc) else {
                    continue;
                };
                if res.reasons.iter().any(wrong) {
                    continue; // waits for a person
                }
                *rows.entry(specimen.clone()).or_insert(0) += 1;
                let (again, _, _) = n::derive(None, &row(Some(specimen.as_str())))
                    .await
                    .unwrap_or_else(|e| panic!("{e}"));
                let again = again.loinc.unwrap_or_default();
                if again != code && !n::resolve::leaves_specimen(Some(&specimen), Some(&code), Some(&again), None) {
                    moved.insert((specimen, code, again));
                }
            }
        }
    }
    (rows, moved)
}

/// A stored result is read again by the specimen of its code, which for a urine sediment is no specimen a
/// report names. It keeps its code all the same.
#[tokio::test]
async fn a_second_reading_keeps_the_code_of_a_urine_sediment() {
    let (rows, moved) = read_twice().await;
    assert!(rows.get("Urine sed").is_some_and(|n| *n > 0), "{rows:?}");
    let moved: Vec<_> = moved.iter().filter(|(s, _, _)| s == "Urine sed").collect();
    assert!(moved.is_empty(), "{moved:?}");
}

/// The same for every other specimen of the code table.
#[tokio::test]
async fn a_second_reading_keeps_the_code_of_every_other_specimen() {
    let (rows, moved) = read_twice().await;
    let specimens: BTreeSet<&str> = tables::loinc_codes().values().map(|c| c.system.as_str()).collect();
    let read: BTreeSet<&str> = rows.keys().map(String::as_str).collect();
    assert_eq!(read, specimens, "a specimen no name was read for");
    let moved: Vec<_> = moved.iter().filter(|(s, _, _)| s != "Urine sed").collect();
    assert!(moved.is_empty(), "{moved:?}");
}

/// The specimens of the code table that no report names are listed here. A new one in the table has to be looked
/// at: a result stored with it keeps its code.
#[test]
fn the_specimens_no_report_names_are_known() {
    let specimens: BTreeSet<&str> = tables::loinc_codes().values().map(|c| c.system.as_str()).collect();
    let unnamed: Vec<&str> = specimens
        .into_iter()
        .filter(|s| n::resolve::specimen_code(Some(s)).is_none())
        .collect();
    assert_eq!(
        unnamed,
        [
            "Arterial system",
            "BldA",
            "RBC",
            "Ser/Plas/Bld",
            "Urine sed",
            "Urine+Ser/Plas",
            "^Patient"
        ]
    );
}

/// Such a result takes only a code whose specimen goes together with its own.
#[test]
fn a_result_whose_specimen_no_report_names_takes_no_code_of_another_specimen() {
    let leaves = |stored, old, new| n::resolve::leaves_specimen(Some(stored), Some(old), Some(new), None);
    assert!(leaves("Urine sed", "5821-4", "6690-2"));
    assert!(!leaves("Urine sed", "5821-4", "13945-1"));
    // a blood count that carries the specimen of a urine card: nothing here holds it back from urine
    assert!(!leaves("Urine sed", "6690-2", "5821-4"));
    // eGFR (98979-8) against a urine code, against creatinine in serum, and against another formula
    assert!(leaves("Ser/Plas/Bld", "98979-8", "5821-4"));
    assert!(!leaves("Ser/Plas/Bld", "98979-8", "2160-0"));
    assert!(!leaves("Ser/Plas/Bld", "98979-8", "62238-1"));
    assert!(leaves("Arterial system", "8480-6", "6690-2"));
    assert!(!n::resolve::leaves_specimen(
        None,
        Some("98979-8"),
        Some("5821-4"),
        None
    ));
}

/// A name a person gives to cells counted in urine sediment moves them only where it says blood, or where it is the
/// name of another test.
#[test]
fn a_new_name_moves_a_urine_sediment_only_where_it_says_so() {
    for (name, new, stays) in [
        ("WBC", "6690-2", true),
        ("Glóbulos blancos", "6690-2", true),
        // the word is part of the name here
        ("White blood cells", "6690-2", true),
        ("Leucocitos en orina", "6690-2", true),
        ("Leucocitos en sangre", "6690-2", false),
        ("Leukozyten (Blut)", "6690-2", false),
        ("White blood cells in blood", "6690-2", false),
        ("Leucocitos en sangre total", "6690-2", false),
        // another test than the white cells: the name decides
        ("Glucosa", "2345-7", false),
    ] {
        let leaves = n::resolve::leaves_specimen(Some("Urine sed"), Some("5821-4"), Some(new), Some(name));
        assert_eq!(leaves, stays, "{name}");
    }
}

/// A word for blood counts wherever it stands in the new name, in each language, but not inside the name of a cell.
#[tokio::test]
async fn a_word_for_blood_in_a_new_name_says_blood() {
    let leaves = |name| n::resolve::leaves_specimen(Some("Urine sed"), Some("5821-4"), Some("6690-2"), Some(name));
    for (lang, name) in [
        ("es", "Leucocitos en sangre"),
        ("es", "Leucocitos, sangre"),
        ("es", "Leucocitos (sangre)"),
        ("es", "Leucocitos, (sangre)"),
        ("en", "WBC, blood"),
        ("en", "WBC - blood"),
        ("en", "Blood WBC"),
        ("de", "Leukozyten, Blut"),
        ("de", "(Blut) Leukozyten"),
        ("fr", "Leucocytes, sang"),
    ] {
        let row = n::DeriveIn {
            printed_name: name,
            printed_unit: Some("x10^3/µL"),
            unit_ucum: None,
            value: Some(d("15")),
            comparator: None,
            text_code: None,
            printed_value: Some("15"),
            range: None,
            printed_flag: None,
            lang,
            specimen: Some("Urine sed"),
            method: None,
            provider: None,
            loinc: None,
            household_id: None,
            profile_id: None,
        };
        let (found, _, _) = n::derive(None, &row).await.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(found.loinc.as_deref(), Some("6690-2"), "{name}: what the name finds");
        assert!(!leaves(name), "{name}");
    }
    for name in [
        "Leucocitos",
        "Glóbulos blancos",
        "WBC",
        "White blood cells",
        "White blood cell count",
        "WBC (white-blood-cell count)",
        "Blood cells",
        "Leukozyten",
        "Weisse Blutkörperchen",
        "Leucocytes",
        "Globules blancs",
    ] {
        assert!(leaves(name), "{name}");
    }
}

/// A count that is wrongly stored as blood gets its urine code back by a name that says so, as before.
#[tokio::test]
async fn a_name_of_the_sediment_takes_a_wrong_blood_count_to_urine() {
    let name = "Leucocitos (sedimento)";
    let row = n::DeriveIn {
        printed_name: name,
        printed_unit: None,
        unit_ucum: None,
        value: Some(d("12")),
        comparator: None,
        text_code: None,
        printed_value: Some("12"),
        range: None,
        printed_flag: None,
        lang: "es",
        specimen: Some("Urine sed"),
        method: None,
        provider: None,
        loinc: None,
        household_id: None,
        profile_id: None,
    };
    let (found, _, _) = n::derive(None, &row).await.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(found.loinc.as_deref(), Some("5821-4"));
    let leaves = n::resolve::leaves_specimen(Some("Urine sed"), Some("6690-2"), Some("5821-4"), Some(name));
    assert!(!leaves);
}
