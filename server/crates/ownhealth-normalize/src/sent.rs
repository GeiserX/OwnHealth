//! FHIR range evidence. Decode numbers and JSON fields exactly as the structured importer does.
use crate::{JudgingContext, RefRange, text, units};
use ownhealth_core::pyjson::py_decimal_str;
const UCUM: &str = "http://unitsofmeasure.org";
fn text_of(v: &Value) -> String {
    py_str(Some(v))
}

use std::str::FromStr;

use rust_decimal::Decimal;
use serde_json::{Map, Value};

/// Python truthiness of a JSON value.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `d.get(key)` when the value is truthy (`d.get(key) or ...`).
pub fn get_truthy<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    let x = v?.get(key)?;
    truthy(Some(x)).then_some(x)
}

/// `(d.get(key) or {})` as an object.
pub fn obj<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Map<String, Value>> {
    v?.get(key)?.as_object()
}

/// `(d.get(key) or [])` as a list.
pub fn list<'a>(v: Option<&'a Value>, key: &str) -> &'a [Value] {
    v.and_then(|x| x.get(key))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// A truthy string field.
pub fn s<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a str> {
    v?.get(key)?.as_str().filter(|x| !x.is_empty())
}

/// `repr(float)` (and `str(float)`): the shortest round-trip digits, fixed notation for decimal
/// exponents in [-4, 16), else `d.ddde±XX`.
pub fn float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if (-4..16).contains(&exp) {
        let fixed = format!("{f}");
        if fixed.contains('.') {
            fixed
        } else {
            format!("{fixed}.0")
        }
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{mantissa}e{sign}{:02}", exp.abs())
    }
}

/// `str(v)` of a JSON value as Python printed the loaded object.
pub fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => number_str(n),
        Some(other) => other.to_string(),
    }
}

fn number_str(n: &serde_json::Number) -> String {
    if n.is_i64() || n.is_u64() {
        n.to_string()
    } else {
        float_repr(n.as_f64().unwrap_or(f64::NAN))
    }
}

fn decimal_from_text(t: &str) -> Option<Decimal> {
    let t = t.trim();
    Decimal::from_str(t).ok().or_else(|| Decimal::from_scientific(t).ok())
}

/// `Decimal(str(v))` for a number or a string; None for None, a bool, or text that is not a number
/// (the `_dec` helper of the FHIR mapping).
pub fn dec(v: Option<&Value>) -> Option<Decimal> {
    match v? {
        Value::Number(n) => decimal_from_text(&number_str(n)),
        Value::String(s) => decimal_from_text(s),
        _ => None,
    }
}

/// An age (`Age`: UCUM units `a`, `mo`, `wk`, `d`, `h`, `min`) in years, and whether its unit is
/// years. Negative values are rejected.
pub fn age_years(v: Option<&Value>) -> Option<(f64, bool)> {
    let v = v?;
    let n = v.get("value")?.as_f64()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let unit = v
        .get("code")
        .or_else(|| v.get("unit"))
        .and_then(Value::as_str)
        .unwrap_or("a");
    let (years, in_years) = match unit {
        "a" | "yr" | "year" | "years" => (n, true),
        "mo" | "month" | "months" => (n / 12.0, false),
        "wk" | "week" | "weeks" => (n * 7.0 / 365.25, false),
        "d" | "day" | "days" => (n / 365.25, false),
        "h" | "hour" | "hours" => (n / (24.0 * 365.25), false),
        "min" | "minute" | "minutes" => (n / (1440.0 * 365.25), false),
        _ => return None,
    };
    (0.0..=130.0).contains(&years).then_some((years, in_years))
}

/// One end of a range's `age`, as a `ref_applies` key and the exact number it stores
/// (`crate::pick_range_at` compares it in that key's unit). Each bound keeps its own unit, read
/// as the decimal it is written as: whole years as `age_min`/`age_max`, months as `_months`, days
/// as `_days` (a week is 7 days), hours as `_hours`, minutes as `_minutes`. A fraction of a year is
/// counted in months when it is a whole number of months, else in days (a UCUM year is 365.25 d).
/// None for an age it cannot read.
fn age_bound(key: &str, q: &Value) -> Option<(String, Value)> {
    use crate::AgeUnit;
    // the same checks as every other age: a known unit, not negative, at most 130 years
    age_years(Some(q))?;
    let n = crate::exact_decimal(q.get("value")?)?;
    let unit = q
        .get("code")
        .or_else(|| q.get("unit"))
        .and_then(Value::as_str)
        .unwrap_or("a");
    let (n, unit) = match unit {
        "a" | "yr" | "year" | "years" if n.fract().is_zero() => (n, AgeUnit::Years),
        "a" | "yr" | "year" | "years" if (n * Decimal::from(12)).fract().is_zero() => {
            (n * Decimal::from(12), AgeUnit::Months)
        }
        "a" | "yr" | "year" | "years" => (n * Decimal::new(36525, 2), AgeUnit::Days),
        "mo" | "month" | "months" => (n, AgeUnit::Months),
        "wk" | "week" | "weeks" => (n * Decimal::from(7), AgeUnit::Days),
        "d" | "day" | "days" => (n, AgeUnit::Days),
        "h" | "hour" | "hours" => (n, AgeUnit::Hours),
        "min" | "minute" | "minutes" => (n, AgeUnit::Minutes),
        _ => return None,
    };
    Some((format!("{key}{}", unit.suffix()), exact_number(n)?))
}

/// A decimal as the JSON number written with the same digits, so it reads back as the same
/// decimal (`crate::exact_decimal`).
fn exact_number(n: Decimal) -> Option<Value> {
    serde_json::from_str(&n.normalize().to_string()).ok()
}

/// The unit of a range endpoint: its UCUM code when `system` is UCUM, else its display unit
/// (`unit`, else `code`), as `crate::units::unit_of` reads them.
fn quantity_unit(q: Option<&Value>) -> Option<String> {
    let q = q?;
    let code = (q.get("system").and_then(Value::as_str) == Some(UCUM))
        .then(|| get_truthy(Some(q), "code").map(text_of))
        .flatten();
    let display = get_truthy(Some(q), "unit")
        .or_else(|| get_truthy(Some(q), "code"))
        .map(text_of);
    crate::units::unit_of(code.as_deref(), display.as_deref())
}

fn sent_applies(rr: &Value) -> Option<serde_json::Map<String, Value>> {
    let mut applies = serde_json::Map::new();
    if let Some(age) = rr.get("age").filter(|a| truthy(Some(a))) {
        for (end, key) in [("low", "age_min"), ("high", "age_max")] {
            // an age the importer cannot read (an unknown unit) makes the range one it cannot pick
            if let Some(q) = age.get(end).filter(|q| truthy(Some(q))) {
                let (key, n) = age_bound(key, q)?;
                applies.insert(key, n);
            }
        }
    }
    for cc in list(Some(rr), "appliesTo") {
        let codes: Vec<String> = list(Some(cc), "coding")
            .iter()
            .filter_map(|c| c.get("code").and_then(Value::as_str))
            .map(str::to_lowercase)
            .chain(get_truthy(Some(cc), "text").map(|t| text_of(t).to_lowercase()))
            .collect();
        let sex = if codes.iter().any(|c| c == "248153007" || c == "male") {
            "male"
        } else if codes.iter().any(|c| c == "248152002" || c == "female") {
            "female"
        } else {
            return None;
        };
        if applies.insert("sex".into(), serde_json::json!(sex)).is_some() {
            return None;
        }
    }
    Some(applies)
}

/// Read the value unit before applying any edit. Both range selection and
/// recovery of a historical decision consume these same effective units.
pub(crate) fn ranges(src: &Map<String, Value>) -> (Option<String>, Vec<SentRange>) {
    let value_unit = quantity_unit(src.get("valueQuantity"));
    let ranges = src
        .get("referenceRange")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|r| truthy(Some(r)))
        .map(|rr| {
            let low_unit = quantity_unit(rr.get("low").filter(|q| truthy(Some(q))));
            let high_unit = quantity_unit(rr.get("high").filter(|q| truthy(Some(q))));
            // endpoints on two scales (70 mg/dL and 5.6 mmol/L) are no range of one scale: no
            // numeric bounds are read from them
            let one_scale = match (&low_unit, &high_unit) {
                (Some(l), Some(h)) => crate::units::same_scale(Some(l), Some(h)),
                _ => true,
            };
            let (low, high) = if one_scale {
                (
                    dec(rr.get("low").and_then(|l| l.get("value"))),
                    dec(rr.get("high").and_then(|h| h.get("value"))),
                )
            } else {
                (None, None)
            };
            let mut text = get_truthy(Some(rr), "text").map(text_of);
            if text.is_none() {
                text = match (&low, &high) {
                    (Some(l), Some(h)) => Some(format!("{} - {}", py_decimal_str(l), py_decimal_str(h))),
                    (None, Some(h)) => Some(format!("< {}", py_decimal_str(h))),
                    (Some(l), None) => Some(format!("> {}", py_decimal_str(l))),
                    (None, None) => None,
                };
            }
            let unit = low_unit
                .or(high_unit)
                .filter(|_| one_scale)
                .or_else(|| value_unit.clone());
            let normal = rr.get("type").filter(|t| truthy(Some(t))).is_none_or(|t| {
                list(Some(t), "coding")
                    .iter()
                    .any(|c| c.get("code").and_then(Value::as_str) == Some("normal"))
            });
            SentRange {
                text,
                low,
                high,
                unit,
                applies: sent_applies(rr),
                normal,
            }
        })
        .collect();
    (value_unit, ranges)
}

/// A normal or alternate reference range on the selected part.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct SentRange {
    /// The range text, else one written from the bounds.
    pub text: Option<String>,
    pub low: Option<Decimal>,
    pub high: Option<Decimal>,
    /// The unit of the bounds as the scale rule reads it ([`units::unit_of`] of each endpoint's
    /// UCUM code and display unit). The two endpoints share it: a pair on two scales is sent no
    /// numeric bounds here (they stay in the stored resource).
    pub unit: Option<String>,
    /// What the range applies to, as `ref_applies` keys (`sex`, `age_min`, `age_max` in years);
    /// empty for everyone. None when it applies to something the importer cannot read (an
    /// `appliesTo` other than a sex, an age in an unknown unit), so it can never be picked.
    pub applies: Option<serde_json::Map<String, Value>>,
    /// The range is a normal range: it has no `type`, or the type `normal`.
    pub normal: bool,
}

/// The range a FHIR row is judged and stored with, of the ranges its part of the resource sent
/// (`sent`): the one picker of a sent range, for the importer and for a review accept that moves the
/// row's date. A single range for everyone is that range. When the source sent several normal
/// ranges, or a range for a sex or an age, the one that applies to the profile on the row's date
/// (`ctx`) is picked, with what it applies to; the rule is the one printed bands are picked with
/// ([`pick_range_at`]), and two equally specific ranges in units on two scales disagree. When none
/// applies, or one applies to something we cannot read, the row stores no range and the flag the
/// source sent stands. The ranges as sent stay in the stored resource.
pub(crate) fn pick_sent_range(
    sent: &[SentRange],
    ctx: &JudgingContext,
    lang: &str,
    unit_sent: Option<&str>,
) -> SentRange {
    let normal: Vec<&SentRange> = sent.iter().filter(|r| r.normal).collect();
    let candidates: Vec<&SentRange> = if normal.is_empty() && sent.len() == 1 {
        sent.iter().collect()
    } else {
        normal
    };
    if let [only] = candidates.as_slice()
        && only.applies.as_ref().is_some_and(serde_json::Map::is_empty)
    {
        return (*only).clone();
    }
    if candidates.iter().any(|r| r.applies.is_none()) {
        return SentRange::default();
    }
    let bands: Vec<RefRange> = candidates
        .iter()
        .map(|r| RefRange {
            low: r.low,
            high: r.high,
            text: r.text.clone().unwrap_or_default(),
            applies_to: Value::Object(r.applies.clone().unwrap_or_default()),
            low_inclusive: true,
            high_inclusive: true,
            text_code: None,
        })
        .collect();
    let index = |band: &RefRange| bands.iter().position(|b| std::ptr::eq(b, band));
    let unit = |band: &RefRange| index(band).and_then(|i| candidates[i].unit.as_deref());
    // placed by the age at the precision each range gives its ages in (years, months or days)
    text::pick_range_by(
        &bands,
        ctx.sex(),
        ctx.age_at_precision(),
        Some((lang, unit_sent)),
        |a, b| units::same_scale(unit(a), unit(b)),
    )
    .and_then(index)
    .map_or_else(SentRange::default, |i| candidates[i].clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use serde_json::json;
    #[test]
    fn synthesized_range_preserves_decimal_places() {
        let src = json!({"referenceRange":[{"low":{"value":4.0},"high":{"value":5.6}}]});
        let (_, bands) = ranges(src.as_object().expect("object"));
        assert_eq!(bands[0].text.as_deref(), Some("4.0 - 5.6"));
    }
    fn sent(low: i64, high: i64, unit: &str) -> SentRange {
        SentRange {
            text: Some(format!("{low} - {high}")),
            low: Some(Decimal::from(low)),
            high: Some(Decimal::from(high)),
            unit: Some(unit.into()),
            applies: Some(serde_json::Map::new()),
            normal: true,
        }
    }

    /// Two ranges for everyone with the same numbers in units on two scales disagree, whatever
    /// order they come in: none judges the row. The same range sent twice in one unit is that range.
    #[test]
    fn equally_applicable_sent_ranges_in_two_units_disagree() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-05-12T09:00:00+02:00").expect("instant");
        let ctx = JudgingContext::new(ownhealth_core::observations::EffectiveTiming::exact(at), None, None);
        let mmol = sent(70, 100, "mmol/L");
        let mgdl = sent(70, 100, "mg/dL");
        for ranges in [[mmol.clone(), mgdl.clone()], [mgdl.clone(), mmol.clone()]] {
            assert_eq!(
                pick_sent_range(&ranges, &ctx, "en", None),
                SentRange::default(),
                "{ranges:?}"
            );
        }
        assert_eq!(pick_sent_range(&[mgdl.clone(), mgdl.clone()], &ctx, "en", None), mgdl);
    }

    /// Neonatal bands sent in days, weeks, hours and fractional years land each of the first 60 days
    /// of life in the band its count says: `28 d` and `4 wk` both hold on day 28 and not on day 29,
    /// `1 wk` on day 7, `2 wk` on day 14. The bounds are stored exactly, never through years.
    #[test]
    fn neonatal_age_bands_place_every_day_of_the_first_sixty_exactly() {
        use chrono::Days;
        let q = |value: Value, code: &str| json!({"value": value, "unit": code, "system": "http://unitsofmeasure.org", "code": code});
        let band = |low: Option<Value>, high: Option<Value>, n: i64| {
            let mut age = json!({});
            if let Some(l) = low {
                age["low"] = l;
            }
            if let Some(h) = high {
                age["high"] = h;
            }
            let applies = sent_applies(&json!({"age": age})).expect("readable ages");
            crate::RefRange {
                low: None,
                high: Some(Decimal::from(n)),
                text: String::new(),
                applies_to: Value::Object(applies),
                low_inclusive: true,
                high_inclusive: true,
                text_code: None,
            }
        };
        // a named set of bands, and the band each day of life falls in
        type Set = (&'static str, Vec<crate::RefRange>, fn(u64) -> i64);
        let sets: [Set; 4] = [
            (
                "days",
                vec![
                    band(None, Some(q(json!(28), "d")), 1),
                    band(Some(q(json!(29), "d")), None, 2),
                ],
                |n| if n <= 28 { 1 } else { 2 },
            ),
            (
                "weeks",
                vec![
                    band(None, Some(q(json!(1), "wk")), 1),
                    band(Some(q(json!(8), "d")), Some(q(json!(2), "wk")), 2),
                    band(Some(q(json!(15), "d")), Some(q(json!(4), "wk")), 3),
                    band(Some(q(json!(29), "d")), Some(q(json!(9), "wk")), 4),
                ],
                |n| match n {
                    0..=7 => 1,
                    8..=14 => 2,
                    15..=28 => 3,
                    _ => 4,
                },
            ),
            (
                "hours",
                vec![
                    band(None, Some(q(json!(48), "h")), 1),
                    band(Some(q(json!(49), "h")), None, 2),
                ],
                |n| if n <= 2 { 1 } else { 2 },
            ),
            (
                // 0.1 a is 36.525 days
                "fraction of a year",
                vec![
                    band(None, Some(q(json!(0.1), "a")), 1),
                    band(Some(q(json!(37), "d")), None, 2),
                ],
                |n| if n <= 36 { 1 } else { 2 },
            ),
        ];
        let born = NaiveDate::from_ymd_opt(2026, 1, 31).expect("date");
        for (name, bands, want) in &sets {
            for n in 0..=60u64 {
                let age = crate::Age::on(born, born + Days::new(n)).expect("born before the date");
                let picked = crate::pick_range_at(bands, None, Some(&age)).and_then(|r| r.high);
                assert_eq!(picked, Some(Decimal::from(want(n))), "{name} band on day {n}");
            }
        }
        // the stored keys and numbers, exactly as sent
        let applies = sent_applies(&json!({"age": {"low": q(json!(29), "d"), "high": q(json!(4), "wk")}}))
            .expect("readable ages");
        assert_eq!(Value::Object(applies), json!({"age_min_days": 29, "age_max_days": 28}));
    }
}
