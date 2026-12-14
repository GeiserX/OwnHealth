//! Grounding for `propose` (ingestion.md 7.2, ROADMAP v0.2): a proposed value counts only where the
//! agent says it is. The line must show the analyte's name words before the value,
//! and, when the agent gives a `bbox`, also inside that box (`ownhealth_ocr::grounding`). A box never
//! replaces the name: the same number printed under another analyte grounds nothing, however large
//! the box, and neither does the right row outside the claimed box.

use ownhealth_ingest_pdf::Word;
use ownhealth_ingest_pdf::classify::fold;
use ownhealth_ocr::grounding::{Grounding, ground};

/// Where a proposed value sits on the page, and whether the row there reads as proposed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Located {
    /// The value's words, widened to the name words on its line.
    pub bbox: [f64; 4],
    /// None when the row on the page reads as proposed. Otherwise what differs: `name` (the line
    /// misses a word of the proposed name: LDL against HDL), `comparator` (`<0,5` against 0.5) or
    /// `unit` (mg/dL against mmol/L). The location stays, for a person to compare by hand.
    pub mismatch: Option<&'static str>,
}

/// The box of `value` on this page's words, widened to the name words on its line; None when the
/// page does not show it under that name as proposed, or not inside `near` when a box is claimed.
pub fn ground_row(
    words: &[Word],
    name: &str,
    value: &str,
    unit: Option<&str>,
    near: Option<[f64; 4]>,
) -> Option<[f64; 4]> {
    locate_row(words, name, value, unit, near)
        .filter(|l| l.mismatch.is_none())
        .map(|l| l.bbox)
}

/// Locating a number is not verifying a result: this finds where `value` is printed on a line that
/// names the analyte (inside `near` when a box is claimed), then checks that the row there reads as
/// proposed. Every word of the proposed name is on the line before the value, the comparator is the
/// same, and a unit printed beside the value is the proposed one. The best location wins: one that
/// reads as proposed, then the one sharing the most name words.
pub fn locate_row(
    words: &[Word],
    name: &str,
    value: &str,
    unit: Option<&str>,
    near: Option<[f64; 4]>,
) -> Option<Located> {
    let want = name_tokens(name);
    let named = |w: &&Word| w.hidden.is_none() && tokens(&w.text).iter().any(|t| want.contains(t));
    let mut best: Option<(Located, usize)> = None;
    for anchor in words.iter().filter(named) {
        // the rest of the anchor's line, to its right
        let mut rest = [anchor.bbox[2], anchor.bbox[1], f64::INFINITY, anchor.bbox[3]];
        if let Some(b) = near {
            // and inside the claimed box (`ground` pads it, so a box a little off still counts)
            rest = [
                rest[0].max(b[0]),
                rest[1].max(b[1]),
                rest[2].min(b[2]),
                rest[3].min(b[3]),
            ];
        }
        let Some(hit) = bbox_of(ground(words, value, unit, Some(rest))) else {
            continue;
        };
        let names: Vec<&Word> = words
            .iter()
            .filter(named)
            .filter(|w| same_line(&w.bbox, &hit) && w.bbox[2] <= hit[0])
            .collect();
        let mut seen: Vec<String> = names
            .iter()
            .flat_map(|w| tokens(&w.text))
            .filter(|t| want.contains(t))
            .collect();
        seen.sort();
        seen.dedup();
        let mismatch = if seen.len() < unique(&want) {
            Some("name")
        } else {
            reads_as_proposed(words, &hit, value, unit)
        };
        let b = names.iter().fold(hit, |b, w| {
            [
                b[0].min(w.bbox[0]),
                b[1].min(w.bbox[1]),
                b[2].max(w.bbox[2]),
                b[3].max(w.bbox[3]),
            ]
        });
        let better = best.is_none_or(|(l, s)| (mismatch.is_none(), seen.len()) > (l.mismatch.is_none(), s));
        if better {
            best = Some((Located { bbox: b, mismatch }, seen.len()));
        }
    }
    best.map(|(l, _)| l)
}

fn unique(tokens: &[String]) -> usize {
    let mut t = tokens.to_vec();
    t.sort();
    t.dedup();
    t.len()
}

/// The comparator a printed or proposed value starts with, spelled one way: the leading symbols read
/// by the shared rules (`=<` is `<=`, `≥` is `>=`), so a lab's spelling never counts as a difference.
fn comparator(text: &str) -> Option<&'static str> {
    let t = text.trim();
    let end = t.find(|c: char| !"<>=≤≥".contains(c)).unwrap_or(t.len());
    ownhealth_core::titre::normalize_comparator(&t[..end])
}

/// Whether the words at `hit` read as `value` and `unit`: None when they do, else what differs.
fn reads_as_proposed(words: &[Word], hit: &[f64; 4], value: &str, unit: Option<&str>) -> Option<&'static str> {
    let mut line: Vec<&Word> = words
        .iter()
        .filter(|w| w.hidden.is_none() && same_line(&w.bbox, hit))
        .collect();
    line.sort_by(|a, b| a.bbox[0].total_cmp(&b.bbox[0]));
    let first = line.iter().position(|w| w.bbox[0] >= hit[0] - 0.01)?;
    let printed = line[first];
    // a comparator printed apart (`< 0,5`) sits just left of the value
    let before = first
        .checked_sub(1)
        .map(|i| line[i])
        .filter(|w| comparator(&w.text).is_some_and(|_| w.text.trim().chars().all(|c| "<>=≤≥".contains(c))));
    let shown = before
        .and_then(|w| comparator(&w.text))
        .or_else(|| comparator(&printed.text));
    if shown != comparator(value) {
        return Some("comparator");
    }
    let unit = unit.map(str::trim).filter(|u| !u.is_empty())?;
    let n = value.split_whitespace().count().max(1);
    // Include the suffix of a numeric value (92H, 92g) in the same scan as separate words.
    let glued = printed.text.trim_start_matches(|c: char| "<>=≤≥+-~ ".contains(c));
    let suffix = glued.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ',');
    let tokens: Vec<&str> = std::iter::once(suffix)
        .filter(|s| !s.is_empty() && s.len() < glued.len())
        .chain(line.iter().skip(first + n).map(|w| w.text.trim()))
        .collect();
    printed_unit_mismatch(&tokens, unit)
}

/// Whether the words printed after a value show another unit than `unit`: None when they show it
/// or show none. OCR keeps the words a lab spaced apart (`mg / dL`), so a unit is put back together
/// first: a `/` joins the words on both sides of it. A range or a flag is no unit part, so a
/// per-volume unit printed after one (`4000-10000 /µL`, `H /µL`) stands alone. `L` stays
/// joinable: it can be litre (`L / min`).
fn printed_unit_mismatch(tokens: &[&str], unit: &str) -> Option<&'static str> {
    let unit_part = |w: &str| w == "L" || !matches!(printed_token(w), PrintedToken::Range | PrintedToken::Flag);
    let mut words: Vec<String> = Vec::new();
    for token in tokens.iter().copied().filter(|t| !t.is_empty()) {
        match words.last_mut() {
            Some(last) if last.ends_with('/') || (token.starts_with('/') && unit_part(last)) => last.push_str(token),
            _ => words.push(token.to_string()),
        }
    }
    let mut candidate = None;
    for token in words.iter().map(String::as_str) {
        match printed_token(token) {
            // L can mean low or litre. A following unit resolves it as a flag.
            PrintedToken::Flag if token == "L" => candidate = Some(token),
            PrintedToken::Flag | PrintedToken::Range => continue,
            PrintedToken::Unit => {
                candidate = Some(token);
                break;
            }
            PrintedToken::Other => break,
        }
    }
    candidate.filter(|shown| !same_unit(shown, unit)).map(|_| "unit")
}

enum PrintedToken {
    Flag,
    Range,
    Unit,
    Other,
}

fn printed_token(text: &str) -> PrintedToken {
    use ownhealth_normalize::text::{looks_like_range, printed_flag_code};

    if looks_like_range(text)
        || comparator(text).is_some()
        || matches!(text, "-" | "–" | "—")
        || (!text.is_empty() && text.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | ',')))
    {
        PrintedToken::Range
    } else if !matches!(text, "h" | "l") && printed_flag_code(Some(text)).is_some() {
        PrintedToken::Flag
    } else if ownhealth_normalize::to_ucum(text).is_some() || text.contains(['/', '%']) {
        PrintedToken::Unit
    } else {
        PrintedToken::Other
    }
}

/// Two spellings of one unit: the same UCUM code, or the same letters once folded.
fn same_unit(a: &str, b: &str) -> bool {
    let fold_unit = |s: &str| -> String {
        fold(s)
            .replace(['µ', 'μ'], "u")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    };
    match (ownhealth_normalize::to_ucum(a), ownhealth_normalize::to_ucum(b)) {
        (Some(x), Some(y)) => x == y,
        _ => fold_unit(a) == fold_unit(b),
    }
}

fn bbox_of(g: Grounding) -> Option<[f64; 4]> {
    match g {
        Grounding::Grounded { bbox } => Some(bbox),
        Grounding::Ungrounded | Grounding::UngroundedNoWordLayer => None,
    }
}

fn tokens(s: &str) -> Vec<String> {
    fold(s)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(String::from)
        .collect()
}

/// The name's words; one-letter ones only when that is all the name has (`K`, `Na`, `Hb A1c`).
fn name_tokens(name: &str) -> Vec<String> {
    let all = tokens(name);
    let long: Vec<String> = all.iter().filter(|t| t.chars().count() > 1).cloned().collect();
    if long.is_empty() { all } else { long }
}

fn same_line(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[3].min(b[3]) - a[1].max(b[1]) > 0.5 * (a[3] - a[1]).min(b[3] - b[1])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str, x0: f64, y0: f64, x1: f64) -> Word {
        Word {
            text: text.into(),
            bbox: [x0, y0, x1, y0 + 10.0],
            font: String::new(),
            size: 9.0,
            bold: false,
            hidden: None,
        }
    }

    fn page() -> Vec<Word> {
        vec![
            w("Glucosa", 56.0, 150.0, 100.0),
            w("92", 300.0, 150.0, 312.0),
            w("mg/dL", 330.0, 150.0, 360.0),
            w("Leucocitos", 56.0, 166.0, 110.0),
            w("5,8", 300.0, 166.0, 315.0),
        ]
    }

    #[test]
    fn a_value_needs_its_name_on_the_line_before_it() {
        let p = page();
        assert_eq!(
            ground_row(&p, "Leucocitos", "5.8", None, None),
            Some([56.0, 166.0, 315.0, 176.0])
        );
        assert_eq!(ground_row(&p, "Glucosa", "5,8", None, None), None);
        assert_eq!(ground_row(&p, "Hemoglobina", "92", None, None), None);
    }

    #[test]
    fn a_claimed_box_must_hold_the_value() {
        let p = page();
        assert_eq!(
            ground_row(&p, "Leucocitos", "5,8", None, Some([50.0, 164.0, 380.0, 178.0])),
            Some([56.0, 166.0, 315.0, 176.0])
        );
        // a box drawn tight around the value cell alone still grounds: the name is found on its line
        assert_eq!(
            ground_row(&p, "Leucocitos", "5,8", None, Some([298.0, 165.0, 317.0, 177.0])),
            Some([56.0, 166.0, 315.0, 176.0])
        );
        assert_eq!(
            ground_row(&p, "Leucocitos", "5,8", None, Some([50.0, 148.0, 380.0, 162.0])),
            None
        );
    }

    #[test]
    fn a_box_never_stands_in_for_the_name() {
        let p = page();
        let whole_page = Some([0.0, 0.0, 10_000.0, 10_000.0]);
        assert_eq!(ground_row(&p, "Hemoglobina", "92", None, whole_page), None);
        assert_eq!(ground_row(&p, "Glucosa", "5,8", None, whole_page), None);
        assert_eq!(
            ground_row(&p, "Glucosa", "92", Some("mg/dL"), whole_page),
            Some([56.0, 150.0, 360.0, 160.0])
        );
    }

    fn line(text: &[(&str, f64, f64)], y: f64) -> Vec<Word> {
        text.iter().map(|(t, x0, x1)| w(t, *x0, y, *x1)).collect()
    }

    #[test]
    fn a_shared_word_does_not_certify_another_analyte() {
        let p = line(
            &[
                ("HDL", 56.0, 80.0),
                ("cholesterol", 84.0, 140.0),
                ("50", 300.0, 312.0),
                ("mg/dL", 330.0, 360.0),
            ],
            150.0,
        );
        let at = locate_row(&p, "LDL cholesterol", "50", Some("mg/dL"), None).expect("printed 50");
        // the location is kept for a person to compare, but it is not a match
        assert_eq!(at.mismatch, Some("name"));
        assert_eq!(ground_row(&p, "LDL cholesterol", "50", Some("mg/dL"), None), None);
        assert!(ground_row(&p, "HDL cholesterol", "50", Some("mg/dL"), None).is_some());
    }

    #[test]
    fn a_bound_is_not_a_measured_value() {
        let p = line(&[("Glucosa", 56.0, 100.0), ("<0,5H", 300.0, 330.0)], 150.0);
        let at = locate_row(&p, "Glucosa", "0.5", None, None).expect("printed bound");
        assert_eq!(at.mismatch, Some("comparator"));
        assert!(ground_row(&p, "Glucosa", "<0.5", None, None).is_some());
        // a comparator printed apart counts the same
        let apart = line(
            &[("Glucosa", 56.0, 100.0), ("<", 290.0, 296.0), ("0,5", 300.0, 315.0)],
            150.0,
        );
        let at = locate_row(&apart, "Glucosa", "0.5", None, None).expect("separate comparator");
        assert_eq!(at.mismatch, Some("comparator"));
        assert!(ground_row(&apart, "Glucosa", "<0,5", None, None).is_some());
    }

    #[test]
    fn a_unit_printed_beside_the_value_must_be_the_proposed_one() {
        let p = page();
        let at = locate_row(&p, "Glucosa", "92", Some("mmol/L"), None).expect("printed 92");
        assert_eq!(at.mismatch, Some("unit"));
        // a localized decimal with the same unit in another spelling still matches
        let cells = line(
            &[
                ("Leucocitos", 56.0, 110.0),
                ("5,8", 300.0, 315.0),
                ("x10^3/µL", 330.0, 370.0),
            ],
            166.0,
        );
        assert!(ground_row(&cells, "Leucocitos", "5.8", Some("10*3/uL"), None).is_some());
        // a flag beside the value is no unit
        let flagged = line(
            &[("Glucosa", 56.0, 100.0), ("92", 300.0, 312.0), ("H", 316.0, 322.0)],
            150.0,
        );
        assert!(ground_row(&flagged, "Glucosa", "92", Some("mg/dL"), None).is_some());
    }

    fn unit_mismatch(tail: &str, proposed: &str) -> Option<&'static str> {
        let mut words = page();
        words.truncate(2);
        for (i, token) in tail.split_whitespace().enumerate() {
            let x = 330.0 + 50.0 * i as f64;
            words.push(w(token, x, 150.0, x + 40.0));
        }
        locate_row(&words, "Glucosa", "92", Some(proposed), None)
            .expect("printed 92")
            .mismatch
    }

    #[test]
    fn printed_flags_do_not_hide_the_unit() {
        for tail in ["H mmol/L", "L mmol/L", "* mmol/L", "↑ mmol/L", "mmol/L H"] {
            assert_eq!(unit_mismatch(tail, "mg/dL"), Some("unit"), "{tail}");
            assert_eq!(unit_mismatch(tail, "mmol/L"), None, "{tail}");
        }
        assert_eq!(unit_mismatch("H comment mmol/L", "mg/dL"), None);
        let mut p = page();
        p[1].text = "92H".into();
        assert!(ground_row(&p, "Glucosa", "92", Some("mmol/L"), None).is_none());
    }

    #[test]
    fn printed_ranges_do_not_become_units() {
        for tail in [
            "70-100 mg/dL",
            "70 – 100 mg/dL",
            "<100 mg/dL",
            "mg/dL 70-100",
            "H 70-100 mg/dL",
        ] {
            assert_eq!(unit_mismatch(tail, "mg/dL"), None, "{tail}");
            assert_eq!(unit_mismatch(tail, "mmol/L"), Some("unit"), "{tail}");
        }
        assert_eq!(unit_mismatch("70-100", "mg/dL"), None);
        assert_eq!(unit_mismatch("mm3", "mg/dL"), Some("unit"));
    }

    #[test]
    fn printed_single_letter_units_are_checked() {
        for (shown, wrong) in [("g", "kg"), ("L", "mL"), ("U", "mg"), ("h", "s")] {
            assert_eq!(unit_mismatch(shown, wrong), Some("unit"), "{shown}");
            assert_eq!(unit_mismatch(shown, shown), None, "{shown}");
        }
    }

    #[test]
    fn comparator_aliases_match_normalizer() {
        let le = line(
            &[
                ("Glucosa", 56.0, 100.0),
                ("=<0,5", 300.0, 330.0),
                ("mg/dL", 340.0, 370.0),
            ],
            150.0,
        );
        assert!(ground_row(&le, "Glucosa", "<=0,5", Some("mg/dL"), None).is_some());
        let at = locate_row(&le, "Glucosa", "<0,5", Some("mg/dL"), None).expect("printed =<0,5");
        assert_eq!(at.mismatch, Some("comparator"));
        assert!(ground_row(&le, "Glucosa", "0,5", Some("mg/dL"), None).is_none());

        let ge = line(
            &[
                ("Glucosa", 56.0, 100.0),
                ("=>10", 300.0, 325.0),
                ("mg/dL", 340.0, 370.0),
            ],
            150.0,
        );
        assert!(ground_row(&ge, "Glucosa", ">=10", Some("mg/dL"), None).is_some());
        let at = locate_row(&ge, "Glucosa", ">10", Some("mg/dL"), None).expect("printed =>10");
        assert_eq!(at.mismatch, Some("comparator"));

        let apart = line(
            &[
                ("Glucosa", 56.0, 100.0),
                ("=<", 285.0, 296.0),
                ("0,5", 300.0, 315.0),
                ("mg/dL", 340.0, 370.0),
            ],
            150.0,
        );
        assert!(ground_row(&apart, "Glucosa", "<=0.5", Some("mg/dL"), None).is_some());
    }

    #[test]
    fn split_printed_units_are_assembled_before_comparison() {
        for (tail, proposed) in [
            ("mg / dL", "mg/dL"),
            ("mg/ dL", "mg/dL"),
            ("mg /dL", "mg/dL"),
            ("mmol / L", "mmol/L"),
            ("H mg / dL 70-100", "mg/dL"),
            ("70-100 mg / dL", "mg/dL"),
            ("L / min", "L/min"),
            ("x10^3 / µL", "10*3/uL"),
            ("4000-10000 /µL", "/µL"),
            ("4000-10000 / µL", "/µL"),
            ("H /µL", "/µL"),
            ("H / µL 4000-10000", "/µL"),
        ] {
            assert_eq!(unit_mismatch(tail, proposed), None, "{tail} vs {proposed}");
        }
        for (tail, wrong) in [
            ("mg / dL", "mg"),
            ("mg / dL", "mmol/L"),
            ("mmol / L", "mg/dL"),
            ("H mg / dL 70-100", "mmol/L"),
            ("L / min", "mL/min"),
            ("4000-10000 /µL", "/mL"),
            ("H /µL", "mg/dL"),
        ] {
            assert_eq!(unit_mismatch(tail, wrong), Some("unit"), "{tail} vs {wrong}");
        }
    }

    #[test]
    fn hidden_words_never_name_or_ground() {
        let mut p = page();
        p[3].hidden = Some("white".into());
        assert_eq!(ground_row(&p, "Leucocitos", "5,8", None, None), None);
    }
}
